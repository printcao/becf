//! Android GLES3 固定管线调用拦截器（路线 A 硬边界）。
//!
//! GLES3 已移除 `glMatrixMode/glOrtho/glVertexPointer/glColorPointer/
//! glTexEnvi/glEnableClientState/...` 等入口；任何残留调用都会置
//! `GL_INVALID_ENUM(0x0500)` 且不产生像素。`gl_fixed.rs` 在 android 下不再
//! 从 `opengl32`/`GLESv2` 导入这些符号，而是把同名函数解析到本模块的
//! `#[track_caller]` 包装器：首次命中打一条带**调用点 file:line** 的 FATAL
//! 日志，之后只计数（见 [`crate::android_gl_diag::fixed_violations`]）。
//!
//! 验收要求 `fixed_violations == 0`；若 >0，说明有漏网的固定管线路径未改 shader。
//!
//! 仅 `target_os = "android"` 编译；PC 仍走 `gl_fixed.rs` 里的桌面 extern 声明。

use std::sync::atomic::{AtomicBool, Ordering};

static LOGGED: AtomicBool = AtomicBool::new(false);

fn hit(name: &str, file: &str, line: u32) {
    crate::android_gl_diag::record_fixed_violation(name);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        becf_platform::android_log::error(&format!(
            "[fixed-guard][FATAL] Android GLES3 禁止固定管线调用 `{name}` @ {file}:{line}；\
             该路径必须改走 GLES3 shader（VAO/VBO + u_mvp）。后续同类调用仅计数。"
        ));
    }
}

#[track_caller]
pub unsafe fn glColor4f(_r: f32, _g: f32, _b: f32, _a: f32) {
    let loc = std::panic::Location::caller();
    hit("glColor4f", loc.file(), loc.line());
}

#[track_caller]
pub unsafe fn glTexEnvi(_target: u32, _pname: u32, _param: i32) {
    let loc = std::panic::Location::caller();
    hit("glTexEnvi", loc.file(), loc.line());
}

#[track_caller]
pub unsafe fn glMatrixMode(_mode: u32) {
    let loc = std::panic::Location::caller();
    hit("glMatrixMode", loc.file(), loc.line());
}

#[track_caller]
pub unsafe fn glLoadIdentity() {
    let loc = std::panic::Location::caller();
    hit("glLoadIdentity", loc.file(), loc.line());
}

#[track_caller]
pub unsafe fn glOrtho(_l: f64, _r: f64, _b: f64, _t: f64, _n: f64, _f: f64) {
    let loc = std::panic::Location::caller();
    hit("glOrtho", loc.file(), loc.line());
}

#[track_caller]
pub unsafe fn glEnableClientState(_cap: u32) {
    let loc = std::panic::Location::caller();
    hit("glEnableClientState", loc.file(), loc.line());
}

#[track_caller]
pub unsafe fn glDisableClientState(_cap: u32) {
    let loc = std::panic::Location::caller();
    hit("glDisableClientState", loc.file(), loc.line());
}

#[track_caller]
pub unsafe fn glVertexPointer(
    _size: i32,
    _ty: u32,
    _stride: i32,
    _ptr: *const std::ffi::c_void,
) {
    let loc = std::panic::Location::caller();
    hit("glVertexPointer", loc.file(), loc.line());
}

#[track_caller]
pub unsafe fn glColorPointer(
    _size: i32,
    _ty: u32,
    _stride: i32,
    _ptr: *const std::ffi::c_void,
) {
    let loc = std::panic::Location::caller();
    hit("glColorPointer", loc.file(), loc.line());
}

#[track_caller]
pub unsafe fn glTexCoordPointer(
    _size: i32,
    _ty: u32,
    _stride: i32,
    _ptr: *const std::ffi::c_void,
) {
    let loc = std::panic::Location::caller();
    hit("glTexCoordPointer", loc.file(), loc.line());
}
