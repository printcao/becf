//! 渲染日志唯一实现（PC 与 Android 共用同一套格式化/字段）。
//!
//! * PC（windows/linux/macos）：`eprintln!`，前缀 `[gl]` / `[shader]` / `[frame-gl]`。
//! * Android：`__android_log_print`，logcat tag `BECF`。
//!
//! 场景模块（scene_gl / scene_ocean）只调用本模块的三个函数，不自行 `eprintln!`
//! 着色器日志或帧统计，保证 runlog 侧在 PC 与真机收到同构行。

use std::ffi::CString;

/// 日志级别（数值与 Android `<android/log.h>` 一致；PC 端仅用于区分，不影响输出）。
const LOG_INFO: i32 = 4;
const LOG_ERROR: i32 = 6;

#[cfg(target_os = "android")]
extern "C" {
    fn __android_log_print(prio: i32, tag: *const u8, fmt: *const u8, ...) -> i32;
}

/// 唯一的输出 sink：PC 走 stderr，Android 走 logcat。调用方已完成格式化。
fn sink(level: i32, line: &str) {
    #[cfg(target_os = "android")]
    unsafe {
        // %s 透传整行，避免日志正文里的 % 被当成格式符；tag 固定 BECF。
        let tag = b"BECF\0".as_ptr();
        let fmt = b"%s\0".as_ptr();
        if let Ok(cstr) = CString::new(line) {
            __android_log_print(level, tag, fmt, cstr.as_ptr());
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = level;
        eprintln!("{line}");
    }
}

/// GL 上下文信息（vendor/renderer/version/glsl）。
pub fn gl_info(vendor: &str, renderer: &str, version: &str, glsl: &str) {
    sink(
        LOG_INFO,
        &format!(
            "[gl] vendor={vendor:?} renderer={renderer:?} version={version:?} glsl={glsl:?}"
        ),
    );
}

/// 着色器编译/链接日志。`ok=false` 时按错误级别输出；`log` 为驱动原文，不裁剪。
pub fn shader_log(stage: &str, name: &str, ok: bool, log: &str) {
    let level = if ok { LOG_INFO } else { LOG_ERROR };
    // 原文保留：多行日志整体作为一个字段，不做截断/转义。
    sink(
        level,
        &format!(
            "[shader] stage={stage:?} name={name:?} ok={ok} log={log:?}"
        ),
    );
}

/// 每帧统计：passes（渲染 pass 数）、tris、draws、FBO 状态、GL 错误码。
/// `fbo_status`/`gl_err` 以十六进制输出（0 = 正常）。
pub fn frame_stats(passes: u32, tris: u64, draws: u32, fbo_status: u32, gl_err: u32) {
    sink(
        LOG_INFO,
        &format!(
            "[frame-gl] passes={passes} tris={tris} draws={draws} fbo_status=0x{fbo_status:04X} gl_err=0x{gl_err:04X}"
        ),
    );
}
