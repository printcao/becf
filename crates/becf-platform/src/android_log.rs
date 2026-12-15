//! Android 统一日志（仅 `target_os = "android"` 编译）。
//!
//! 目标（见 docs/android §12.8）：
//! 1. 所有关键里程碑同时写 logcat（tag 固定 `BECF`）与应用私有外部文件
//!    `/sdcard/Android/data/<pkg>/files/becf.log`（`adb pull` 可取证）；
//! 2. 把进程 stdout/stderr（Rust `eprintln!`/`println!`，含资源/脚本/GL 错误）
//!    tee 到同一文件，避免逐个调用点改造；
//! 3. 安装 SIGSEGV/SIGABRT/SIGBUS 处理器，best-effort 记录信号与当前 pass，
//!    随后恢复默认并重新抛出，保留 tombstone / `ndk-stack` 能力。
//!
//! 红线：本模块只做日志，不改变任何渲染/控制流；文件写入失败一律静默降级到 logcat。

use std::ffi::{c_char, c_int, CString};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

#[link(name = "log")]
extern "C" {
    fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

#[link(name = "c")]
extern "C" {
    fn signal(signum: c_int, handler: usize) -> usize;
    fn raise(sig: c_int) -> c_int;
    fn dup(fd: c_int) -> c_int;
    fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn write(fd: c_int, buf: *const u8, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn localtime_r(timep: *const i64, result: *mut CTm) -> *mut CTm;
}

/// libc `struct tm`（arm64 Android，字段顺序与标准一致）。
#[repr(C)]
struct CTm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
}

/// ANDROID_LOG_INFO=4 / ERROR=6（与 android/log.h 一致）。
const PRIO_INFO: c_int = 4;
const PRIO_ERROR: c_int = 6;
const TAG: &[u8] = b"BECF\0";

static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
/// 当前 pass 的原子编码（信号处理器可异步信号安全读取；不分配、不加锁）。
static CURRENT_PASS: AtomicU32 = AtomicU32::new(0);
static SIGNAL_INSTALLED: AtomicBool = AtomicBool::new(false);
static IN_SIGNAL: AtomicBool = AtomicBool::new(false);
/// 最近一次致命信号编号（信号处理器内仅做异步信号安全的原子写）。
static LAST_SIGNAL: AtomicU32 = AtomicU32::new(0);

/// 已知 pass 名 → 编码。未知名统一为 0（"unknown"）。
fn pass_code(name: &str) -> u32 {
    match name {
        "init" => 1,
        "assets" => 2,
        "level-load" => 3,
        "input" => 4,
        "update" => 5,
        "render" => 6,
        "present" => 7,
        "script" => 8,
        _ => 0,
    }
}

fn pass_name(code: u32) -> &'static str {
    match code {
        1 => "init",
        2 => "assets",
        3 => "level-load",
        4 => "input",
        5 => "update",
        6 => "render",
        7 => "present",
        8 => "script",
        _ => "unknown",
    }
}

/// 本地时间戳 `HH:MM:SS.mmm`（localtime_r，失败退化为 UTC 0 点）。
fn timestamp() -> String {
    let Ok(d) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return "00:00:00.000".to_string();
    };
    let secs = d.as_secs() as i64;
    let ms = d.subsec_millis();
    let mut tm = std::mem::MaybeUninit::<CTm>::uninit();
    let (h, m, s) = unsafe {
        let p = localtime_r(&secs, tm.as_mut_ptr());
        if p.is_null() {
            (0, 0, 0)
        } else {
            let t = tm.assume_init();
            (t.tm_hour, t.tm_min, t.tm_sec)
        }
    };
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

/// 设置日志文件路径（android_entry 在拿到 external/internal files 目录后调用）。
pub fn set_log_path(path: impl Into<PathBuf>) {
    let p = path.into();
    let _ = LOG_PATH.set(p.clone());
    // 启动时写一个分隔头，便于区分多次启动。
    info(&format!("==== BECF log start, path={} ====", p.display()));
}

/// 设置当前渲染 pass 名（供信号处理器 best-effort 记录；普通日志也可读取）。
/// 仅做一次原子存储，可每帧调用。
pub fn set_pass(name: &str) {
    CURRENT_PASS.store(pass_code(name), Ordering::Relaxed);
}

/// 当前 pass 名（非信号路径）。
pub fn current_pass_name() -> &'static str {
    pass_name(CURRENT_PASS.load(Ordering::Relaxed))
}

/// 写一条日志：logcat(tag=BECF) + 文件（带毫秒时间戳）。
pub fn log(level: c_int, msg: &str) {
    // 1) logcat。CString 失败（含 NUL）时退化为截断。
    let cmsg = CString::new(msg).unwrap_or_else(|_| CString::new("<nul>").unwrap());
    unsafe {
        __android_log_write(level, TAG.as_ptr(), cmsg.as_ptr());
    }

    // 2) 文件追加：`HH:MM:SS.mmm I/E BECF: msg`。
    if let Some(path) = LOG_PATH.get() {
        let lvl = if level >= PRIO_ERROR { "E" } else { "I" };
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{} {lvl}/BECF: {msg}", timestamp());
        }
    }
}

pub fn info(msg: &str) {
    log(PRIO_INFO, msg);
}

pub fn error(msg: &str) {
    log(PRIO_ERROR, msg);
}

/// 格式化便捷宏：`becf_info!("frame {}", n)`。
#[macro_export]
macro_rules! becf_info {
    ($($arg:tt)*) => {
        $crate::android_log::info(&format!($($arg)*))
    };
}
#[macro_export]
macro_rules! becf_error {
    ($($arg:tt)*) => {
        $crate::android_log::error(&format!($($arg)*))
    };
}

/// 安装 SIGSEGV/SIGABRT/SIGBUS 处理器（幂等）。
///
/// 处理器内只使用异步信号安全的 `write` 记录信号号与 pass 编号；随后恢复默认
/// 处理并重新抛出，让系统生成 tombstone，`ndk-stack -sym <dir>` 仍可解析原生栈。
/// 完整 Rust backtrace 由 panic hook 负责（panic 与原生 SIGSEGV 不同）。
pub fn install_signal_handlers() {
    if SIGNAL_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    // 初始 pass（原子码，信号处理器可直接读）。
    CURRENT_PASS.store(pass_code("init"), Ordering::Relaxed);

    unsafe {
        for sig in [11i32, 6, 7] {
            signal(sig, sig_handler as usize);
        }
    }
}

extern "C" fn sig_handler(sig: c_int) {
    // 防重入（信号可能在处理器内再次触发）。
    if IN_SIGNAL.swap(true, Ordering::SeqCst) {
        unsafe {
            raise(sig);
        }
        return;
    }
    LAST_SIGNAL.store(sig as u32, Ordering::SeqCst);

    // 异步信号安全：固定缓冲 + write。pass 名来自原子码表（无锁、无分配）。
    let mut buf = [0u8; 64];
    let prefix = b"\n[BECF-SIGNAL] fatal signal ";
    let mut n = 0usize;
    while n < prefix.len() {
        buf[n] = prefix[n];
        n += 1;
    }
    let mut v = sig as u32;
    let mut digits = [0u8; 10];
    let mut dn = 0;
    if v == 0 {
        digits[dn] = b'0';
        dn += 1;
    } else {
        while v > 0 {
            digits[dn] = b'0' + (v % 10) as u8;
            dn += 1;
            v /= 10;
        }
    }
    while dn > 0 {
        dn -= 1;
        if n < buf.len() {
            buf[n] = digits[dn];
            n += 1;
        }
    }

    // 追加 ` pass=<name>\n`（name 为静态字节串）。
    let name = pass_name(CURRENT_PASS.load(Ordering::Relaxed));
    let mut suffix = [0u8; 48];
    let sp = b" pass=";
    let mut sn = 0usize;
    for &b in sp {
        suffix[sn] = b;
        sn += 1;
    }
    for &b in name.as_bytes() {
        suffix[sn] = b;
        sn += 1;
    }
    suffix[sn] = b'\n';
    sn += 1;

    unsafe {
        write(2, buf.as_ptr(), n);
        write(2, suffix.as_ptr(), sn);
        // 同时尝试写文件（OpenOptions 非异步信号安全，best-effort；失败无妨）。
        if let Some(path) = LOG_PATH.get() {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
                let _ = f.write_all(&buf[..n]);
                let _ = f.write_all(&suffix[..sn]);
            }
        }
        // 恢复默认并重新抛出，保留 tombstone（ndk-stack 可解析原生栈）。
        signal(sig, 0); // SIG_DFL=0
        raise(sig);
    }
}

/// 把进程 stdout/stderr tee 到日志文件，同时保留原 logd fd（logcat 不丢）。
///
/// 必须在任何大量 eprintln 之前调用（android_entry 早期）。失败时静默返回，
/// 不影响启动。
pub fn tee_stdio_to_file() {
    let Some(path) = LOG_PATH.get() else {
        return;
    };
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };

    unsafe {
        // 保存原始 stderr（Android 上指向 logd）。
        let logd_fd = dup(2);
        if logd_fd < 0 {
            return;
        }
        let mut fds = [0i32; 2];
        if pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        // stderr -> pipe 写端。
        if dup2(write_fd, 2) != 2 {
            return;
        }
        // stdout 也并入同一管道（部分引擎日志走 println!）。
        let _ = dup2(write_fd, 1);
        // 写端在父进程不需要（dup2 已复制到 1/2），关闭原 fd。
        let _ = close(write_fd);

        // 读端交给后台线程：同时写 logd 与文件。
        let mut reader = std::fs::File::from_raw_fd(read_fd);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        unsafe {
                            let _ = write(logd_fd, buf.as_ptr(), n);
                        }
                        let _ = file.write_all(&buf[..n]);
                        let _ = file.flush();
                    }
                    Err(_) => break,
                }
            }
        });
    }
}
