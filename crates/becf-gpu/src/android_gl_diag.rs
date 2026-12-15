//! Android 专用：逐阶段 GL 错误定位（仅 `target_os = "android"` 编译）。
//!
//! 背景：GLES2/3 没有固定管线，`glMatrixMode/glLoadMatrixf/glVertexPointer/
//! glColorPointer/glBegin` 等调用会置 `GL_INVALID_ENUM(0x0500)` 且不产生像素，
//! 但 CPU 侧 draw/tris 计数照常累加，表现为“有计数、纯黑屏”。
//!
//! 用法：在关键 GL 调用块之后插入 `crate::gl_check!("stage-name");`。
//! 宏在**调用点**展开 `file!()/line!()`，因此能指出是哪一段调用之后首次出错。
//! 每个 (阶段, 错误码) 只在首次与每 100 次打一条，避免每帧刷屏；全局首个错误
//! 单独记录，便于一次性定位根因。

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

/// 全局首个 GL 错误：(错误码, 调用点文件, 行号)。
static FIRST: Mutex<Option<(u32, &'static str, u32)>> = Mutex::new(None);
/// 进程内被 `checkpoint` 排空的 GL 错误总数（验收“连续 300 帧 gl_err=0”以此为准，
/// 不能用排空之后的一次性 `glGetError`）。
static TOTAL_ERRORS: AtomicU64 = AtomicU64::new(0);
/// 固定管线拦截器命中次数（`glMatrixMode/glVertexPointer/...` 被调用）。
/// 路线 A 要求 android 分支一次都不调用；该计数必须为 0。
static FIXED_VIOLATIONS: AtomicU64 = AtomicU64::new(0);
/// 每个 (阶段, 错误码) 的累计次数与最近一次调用点。
static COUNTS: Mutex<Vec<(String, u32, u64, &'static str, u32)>> = Mutex::new(Vec::new());

/// 最近一次 present 的 letterbox 几何：(surface_w, surface_h, content_w, content_h)。
/// 由 `present_upload_frame` 每帧写入，app 侧据此把“逻辑内容区非黑比例”换算成
/// “整屏（含黑边）非黑比例”。
static LB_SW: AtomicU32 = AtomicU32::new(0);
static LB_SH: AtomicU32 = AtomicU32::new(0);
static LB_VW: AtomicU32 = AtomicU32::new(0);
static LB_VH: AtomicU32 = AtomicU32::new(0);

pub fn set_letterbox(sw: u32, sh: u32, vw: u32, vh: u32) {
    LB_SW.store(sw, Ordering::Relaxed);
    LB_SH.store(sh, Ordering::Relaxed);
    LB_VW.store(vw, Ordering::Relaxed);
    LB_VH.store(vh, Ordering::Relaxed);
}

/// 返回 (surface_w, surface_h, content_w, content_h)；尚未 present 时为 None。
pub fn letterbox() -> Option<(u32, u32, u32, u32)> {
    let sw = LB_SW.load(Ordering::Relaxed);
    let sh = LB_SH.load(Ordering::Relaxed);
    let vw = LB_VW.load(Ordering::Relaxed);
    let vh = LB_VH.load(Ordering::Relaxed);
    if sw > 0 && sh > 0 && vw > 0 && vh > 0 {
        Some((sw, sh, vw, vh))
    } else {
        None
    }
}

/// 常见 GLES 错误码 → 名称（未知码给十六进制）。
pub fn enum_name(code: u32) -> &'static str {
    match code {
        0x0500 => "GL_INVALID_ENUM",
        0x0501 => "GL_INVALID_VALUE",
        0x0502 => "GL_INVALID_OPERATION",
        0x0503 => "GL_STACK_OVERFLOW",
        0x0504 => "GL_STACK_UNDERFLOW",
        0x0505 => "GL_OUT_OF_MEMORY",
        0x0506 => "GL_INVALID_FRAMEBUFFER_OPERATION",
        0x0507 => "GL_CONTEXT_LOST",
        _ => "GL_UNKNOWN",
    }
}

/// 排空当前线程待处理的 GL 错误；首个错误与每阶段节流计数写入 BECF 日志。
///
/// `label` 是阶段名（如 `"begin-matrix"`），`file/line` 由 [`gl_check!`] 传入。
pub fn checkpoint(label: &str, file: &'static str, line: u32) {
    // glGetError 是粘性错误：循环取到 0 为止（一次调用可能累积多个错误）。
    loop {
        let code = crate::android_egl::gl_error();
        if code == 0 {
            break;
        }
        TOTAL_ERRORS.fetch_add(1, Ordering::Relaxed);

        if let Ok(mut first) = FIRST.lock() {
            if first.is_none() {
                *first = Some((code, file, line));
                becf_platform::android_log::error(&format!(
                    "[gl-check] ★首个错误 {code:#06x} {} @ {file}:{line} stage={label}",
                    enum_name(code)
                ));
            }
        }

        let mut should_log = false;
        if let Ok(mut counts) = COUNTS.lock() {
            if let Some(slot) = counts
                .iter_mut()
                .find(|(l, c, _, _, _)| l == label && *c == code)
            {
                slot.2 += 1;
                slot.3 = file;
                slot.4 = line;
                // 前 3 次每次都打，之后每 100 次汇总一次。
                if slot.2 <= 3 || slot.2 % 100 == 0 {
                    should_log = true;
                }
            } else {
                counts.push((label.to_string(), code, 1, file, line));
                should_log = true;
            }
        }

        if should_log {
            becf_platform::android_log::error(&format!(
                "[gl-check] {label}: {code:#06x} {} @ {file}:{line}",
                enum_name(code)
            ));
        }
    }
}

/// 取出进程内记录的首个 GL 错误（供验收/统计读取）。
pub fn first_error() -> Option<(u32, &'static str, u32)> {
    FIRST.lock().ok().and_then(|g| *g)
}

/// 各阶段错误计数快照（验收时可汇总：是否连续 300 帧无错误）。
pub fn snapshot() -> Vec<(String, u32, u64)> {
    COUNTS
        .lock()
        .map(|c| c.iter().map(|(l, code, n, _, _)| (l.clone(), *code, *n)).collect())
        .unwrap_or_default()
}

/// 进程内累计 GL 错误数（粘性错误被排空的总次数）。
/// 验收“连续 300 帧 gl_err=0”必须读这个累计值，而不是排空后的 `glGetError`。
pub fn total_errors() -> u64 {
    TOTAL_ERRORS.load(Ordering::Relaxed)
}

/// 固定管线拦截器累计命中次数（路线 A 要求恒为 0）。
pub fn fixed_violations() -> u64 {
    FIXED_VIOLATIONS.load(Ordering::Relaxed)
}

/// 固定管线函数被 android 侧调用时记录（首次由拦截器打 FATAL 日志，这里只计数）。
pub fn record_fixed_violation(name: &str) {
    let n = FIXED_VIOLATIONS.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 3 || n % 100 == 0 {
        becf_platform::android_log::error(&format!(
            "[fixed-guard] {name} 累计命中 {n} 次（GLES3 已移除该固定管线入口）"
        ));
    }
}

// 注：`gl_check!` 宏统一定义在 `becf-gpu/src/lib.rs`（android 调 checkpoint，
// PC 为空），此处不再重复 `#[macro_export]`，否则 E0428 重复定义。
