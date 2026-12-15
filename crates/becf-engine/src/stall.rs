//! 卡死看门狗 + 脚本回调慢调用计时（默认开启）。
//!
//! 设计约束（用户硬要求，2026-12-15）：
//! - 帧循环每帧只做进程内原子写（frame / 毫秒 / stage），**不刷盘**；
//! - 守护线程每 500ms 检查一次：距上次心跳超过 `BECF_STALL_MS`（默认 2000ms）
//!   就往当前 runlog 追加一行 `[stall]`（复用 `crate::runlog::event`，不另开文件）；
//! - 超过 8000ms 再追加 `still_hung` 并写 `<stem>.hang.flag`；
//! - 脚本 load/run_init/start/tick 四个回调默认计时：>200ms 打 `[stall]`，
//!   >1000ms 强打（`level=strong`）。
//!
//! 阶段串（`stage=` 取值）：
//! `input/update/scene/ui_text/present/misc/play_enter/level_load/
//!  script_load/script_init/script_start/script_tick/first_game_frame`。

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 与 [`STAGES`] 一一对应的阶段编号。
pub const STAGE_INPUT: u8 = 0;
pub const STAGE_UPDATE: u8 = 1;
pub const STAGE_SCENE: u8 = 2;
pub const STAGE_UI_TEXT: u8 = 3;
pub const STAGE_PRESENT: u8 = 4;
pub const STAGE_MISC: u8 = 5;
pub const STAGE_PLAY_ENTER: u8 = 6;
pub const STAGE_LEVEL_LOAD: u8 = 7;
pub const STAGE_SCRIPT_LOAD: u8 = 8;
pub const STAGE_SCRIPT_INIT: u8 = 9;
pub const STAGE_SCRIPT_START: u8 = 10;
pub const STAGE_SCRIPT_TICK: u8 = 11;
pub const STAGE_FIRST_GAME_FRAME: u8 = 12;

pub const STAGES: &[&str] = &[
    "input",
    "update",
    "scene",
    "ui_text",
    "present",
    "misc",
    "play_enter",
    "level_load",
    "script_load",
    "script_init",
    "script_start",
    "script_tick",
    "first_game_frame",
];

const MODE_EDITOR: u8 = 0;
const MODE_GAME: u8 = 1;

// 呈现模式（状态栏 fps 后缀 + runlog 自曝共用）。
// 0=未知/未初始化（无头、单测），1=swap（直显），2=softbuffer（CPU 回读），3=offscreen。
const PRESENT_UNKNOWN: u8 = 0;
const PRESENT_SWAP: u8 = 1;
const PRESENT_SOFTBUFFER: u8 = 2;
const PRESENT_OFFSCREEN: u8 = 3;

static START: OnceLock<Instant> = OnceLock::new();
static FRAME: AtomicU64 = AtomicU64::new(0);
static BEAT_MS: AtomicU64 = AtomicU64::new(0);
static STAGE: AtomicU8 = AtomicU8::new(STAGE_INPUT);
static MODE: AtomicU8 = AtomicU8::new(MODE_EDITOR);
static PRESENT: AtomicU8 = AtomicU8::new(PRESENT_UNKNOWN);
static LAST_EMIT_MS: AtomicU64 = AtomicU64::new(0);
static HANG_FLAG_WRITTEN: AtomicU8 = AtomicU8::new(0);
static WATCHER: OnceLock<()> = OnceLock::new();

struct ScriptCtx {
    entity: String,
    path: String,
}

static CTX: OnceLock<Mutex<ScriptCtx>> = OnceLock::new();

fn ctx() -> &'static Mutex<ScriptCtx> {
    CTX.get_or_init(|| {
        Mutex::new(ScriptCtx {
            entity: String::new(),
            path: String::new(),
        })
    })
}

fn now_ms() -> u64 {
    START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis() as u64
}

fn threshold_ms() -> u64 {
    std::env::var("BECF_STALL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(2000)
}

/// 切换编辑器/游戏外壳（仅影响 `mode=` 字段）。
pub fn set_mode(game: bool) {
    MODE.store(if game { MODE_GAME } else { MODE_EDITOR }, Ordering::Relaxed);
}

/// 记录本帧实际呈现路径（`swap`/`softbuffer`/`offscreen`），供状态栏与日志自曝。
/// 未知串按 unknown 处理（不覆盖已有的明确值）。
pub fn set_present(mode: &str) {
    let v = match mode {
        "swap" => PRESENT_SWAP,
        "softbuffer" => PRESENT_SOFTBUFFER,
        "offscreen" => PRESENT_OFFSCREEN,
        _ => return,
    };
    PRESENT.store(v, Ordering::Relaxed);
}

/// 状态栏 fps 后缀：`swap` / `softbuffer` / `offscreen`；未知时返回空串。
/// 空串保证无头/单测等未走帧尾呈现判定的场景不改变既有 fps 文本断言。
pub fn present_label() -> &'static str {
    match PRESENT.load(Ordering::Relaxed) {
        PRESENT_SWAP => "swap",
        PRESENT_SOFTBUFFER => "softbuffer",
        PRESENT_OFFSCREEN => "offscreen",
        _ => "",
    }
}

/// 设置当前阶段（未知串回退为 misc）。
pub fn set_stage(stage: &str) {
    let idx = STAGES
        .iter()
        .position(|s| *s == stage)
        .unwrap_or(STAGE_MISC as usize);
    STAGE.store(idx as u8, Ordering::Relaxed);
}

/// 记录当前正在执行的脚本实体/路径（看门狗卡顿行用）。
pub fn set_script_ctx(entity: &str, path: &str) {
    if let Ok(mut c) = ctx().lock() {
        c.entity = entity.to_string();
        c.path = path.to_string();
    }
}

/// 帧心跳：每帧调用一次。仅原子写，不刷盘；首次调用拉起看门狗线程。
pub fn beat(frame: u64, stage: &str) {
    FRAME.store(frame, Ordering::Relaxed);
    BEAT_MS.store(now_ms(), Ordering::Relaxed);
    set_stage(stage);
    WATCHER.get_or_init(|| {
        std::thread::Builder::new()
            .name("becf-stall-watch".into())
            .spawn(watch_loop)
            .ok();
        ()
    });
}

fn current_stage_name() -> &'static str {
    STAGES[STAGE.load(Ordering::Relaxed) as usize]
}

fn current_mode_name() -> &'static str {
    match MODE.load(Ordering::Relaxed) {
        MODE_GAME => "game",
        _ => "editor",
    }
}

fn watch_loop() {
    let thr = threshold_ms();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let now = now_ms();
        let last = BEAT_MS.load(Ordering::Relaxed);
        let idle = now.saturating_sub(last);
        if idle < thr {
            // 恢复：清掉本次挂死标记，允许下次再写 hang.flag。
            HANG_FLAG_WRITTEN.store(0, Ordering::Relaxed);
            continue;
        }
        // 基础 stall 行最多每 2s 一条，避免刷屏。
        let last_emit = LAST_EMIT_MS.load(Ordering::Relaxed);
        if now.saturating_sub(last_emit) < 2000 {
            continue;
        }
        LAST_EMIT_MS.store(now, Ordering::Relaxed);

        let frame = FRAME.load(Ordering::Relaxed);
        let stage = current_stage_name();
        let (entity, path) = ctx()
            .lock()
            .map(|c| (c.entity.clone(), c.path.clone()))
            .unwrap_or_default();
        let (mem_mb, threads) = proc_stats();

        let mut kv: Vec<(&str, String)> = vec![
            ("frame", frame.to_string()),
            ("mode", current_mode_name().to_string()),
            ("stage", stage.to_string()),
            ("entity", entity.clone()),
            ("path", path.clone()),
            ("ms", idle.to_string()),
            ("mem_mb", mem_mb.to_string()),
            ("threads", threads.to_string()),
        ];

        if idle >= 8000 {
            kv.push(("level", "still_hung".to_string()));
            kv.push(("advice", "建议 dump 进程堆栈".to_string()));
            if HANG_FLAG_WRITTEN
                .compare_exchange(0, 1, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                write_hang_flag(frame, stage, idle, &entity, &path);
            }
        }
        crate::runlog::event("stall", &kv);
    }
}

fn write_hang_flag(frame: u64, stage: &str, ms: u64, entity: &str, path: &str) {
    let Some(log_path) = crate::runlog::current_path() else {
        return;
    };
    let flag = log_path.with_extension("hang.flag");
    let body = format!(
        "frame={frame}\nstage={stage}\nms={ms}\nentity={entity}\npath={path}\n\
         time={}\nlog={}.log\n",
        crate::runlog::wall_now(),
        crate::runlog::current_stem().unwrap_or_default()
    );
    let _ = std::fs::write(flag, body);
}

/// 进程 WorkingSet(MB) 与线程数（Windows 低频诊断；非 Windows 返回 0）。
fn proc_stats() -> (u64, u64) {
    #[cfg(windows)]
    unsafe {
        #[repr(C)]
        struct Pmc {
            cb: u32,
            page_faults: u32,
            peak_ws: usize,
            ws: usize,
            peak_paged: usize,
            paged: usize,
            peak_nonpaged: usize,
            nonpaged: usize,
            pagefile: usize,
            peak_pagefile: usize,
        }
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessMemoryInfo(h: isize, pmc: *mut Pmc, cb: u32) -> i32;
        }
        let mut pmc: Pmc = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<Pmc>() as u32;
        let mut mem_mb = 0u64;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) != 0 {
            mem_mb = (pmc.ws / 1024 / 1024) as u64;
        }

        #[repr(C)]
        struct Te32 {
            dw_size: u32,
            cnt_usage: u32,
            th32_thread_id: u32,
            th32_owner_pid: u32,
            tp_base_pri: i32,
            tp_delta_pri: i32,
            dw_flags: u32,
        }
        extern "system" {
            fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> isize;
            fn Thread32First(h: isize, te: *mut Te32) -> i32;
            fn Thread32Next(h: isize, te: *mut Te32) -> i32;
            fn CloseHandle(h: isize) -> i32;
        }
        const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
        const INVALID_HANDLE: isize = -1;
        let pid = std::process::id();
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        let mut threads = 0u64;
        if snap != INVALID_HANDLE {
            let mut te: Te32 = std::mem::zeroed();
            te.dw_size = std::mem::size_of::<Te32>() as u32;
            if Thread32First(snap, &mut te) != 0 {
                loop {
                    if te.th32_owner_pid == pid {
                        threads += 1;
                    }
                    if Thread32Next(snap, &mut te) == 0 {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
        (mem_mb, threads)
    }
    #[cfg(not(windows))]
    {
        (0, 0)
    }
}

/// 脚本回调慢调用计时器（RAII，drop 时判定并写 `[stall]`）。
///
/// 用法：`let _t = stall::SlowTimer::new(entity, path, "start");`
pub struct SlowTimer {
    entity: String,
    path: String,
    callback: &'static str,
    start: Instant,
}

impl SlowTimer {
    pub fn new(entity: &str, path: &str, callback: &'static str) -> Self {
        set_script_ctx(entity, path);
        Self {
            entity: entity.to_string(),
            path: path.to_string(),
            callback,
            start: Instant::now(),
        }
    }
}

impl Drop for SlowTimer {
    fn drop(&mut self) {
        let ms = self.start.elapsed().as_millis() as u64;
        if ms <= 200 {
            return;
        }
        let strong = ms > 1000;
        let mut kv: Vec<(&str, String)> = vec![
            ("kind", "slow_callback".to_string()),
            ("entity", self.entity.clone()),
            ("path", self.path.clone()),
            ("callback", self.callback.to_string()),
            ("ms", ms.to_string()),
        ];
        if strong {
            kv.push(("level", "strong".to_string()));
        }
        crate::runlog::event("stall", &kv);
    }
}

/// Play 里程碑锚点（play_enter 时清零）。
static PLAY_ANCHOR_MS: AtomicU64 = AtomicU64::new(0);
/// 本轮 Play 是否已打 first_game_frame（play_enter 时复位）。
static FIRST_FRAME_DONE: AtomicU8 = AtomicU8::new(0);

/// 进入 Play：重置相对计时并打第一条里程碑。
pub fn play_enter() {
    PLAY_ANCHOR_MS.store(now_ms(), Ordering::Relaxed);
    FIRST_FRAME_DONE.store(0, Ordering::Relaxed);
    set_stage("play_enter");
    milestone("play_enter", &[]);
}

/// 打一条 Play 里程碑（带进程内 t_ms 与相对 play_enter 的 dt_ms）。
pub fn milestone(name: &str, extra: &[(&str, String)]) {
    let t = now_ms();
    let anchor = PLAY_ANCHOR_MS.load(Ordering::Relaxed);
    let dt = t.saturating_sub(anchor);
    let mut kv: Vec<(&str, String)> = vec![
        ("name", name.to_string()),
        ("t_ms", t.to_string()),
        ("dt_ms", dt.to_string()),
    ];
    for (k, v) in extra {
        kv.push((k, v.clone()));
    }
    crate::runlog::event("play_milestone", &kv);
}

/// 第一帧真正推进模拟时调用（每轮 Play 仅一次）。
pub fn first_game_frame() {
    if FIRST_FRAME_DONE
        .compare_exchange(0, 1, Ordering::SeqCst, Ordering::Relaxed)
        .is_ok()
    {
        set_stage("first_game_frame");
        milestone("first_game_frame", &[]);
    }
}
