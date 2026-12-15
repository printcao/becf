//! Android 事件循环桥（仅 `target_os = "android"` 编译）。
//!
//! mainstream 的 `android_main` 把 `android-activity` 的 `AndroidApp` 注入这里；
//! `play.rs` 的 `run()` 用它构造 winit `EventLoop`（`EventLoopBuilderExtAndroid`）。
//! Windows 构建不编译本文件，PC 事件循环路径零变化。

use std::sync::OnceLock;

pub use winit::platform::android::activity::AndroidApp;

static ANDROID_APP: OnceLock<AndroidApp> = OnceLock::new();

/// 由 mainstream 入口在 `becf_run` 之前调用一次。
pub fn set_android_app(app: AndroidApp) {
    let _ = ANDROID_APP.set(app);
}

/// `play.rs` 构造 EventLoop 时取出（AndroidApp 内部是可克隆句柄）。
pub fn take_android_app() -> Option<AndroidApp> {
    ANDROID_APP.get().cloned()
}

/// `ANativeWindow*` 以 usize 存储（OnceLock 要求 Send/Sync；裸指针不满足）。
///
/// 由 mainstream 入口在 EGL 探针前注入；becf-gpu 的 Android EGL 后端据此
/// 创建 window surface。引擎在 winit `resumed()` 之前就要建 raster，
/// 因此不能等 winit 窗口，直接复用 android_main 拿到的原生窗口。
static NATIVE_WINDOW: OnceLock<usize> = OnceLock::new();

/// 注入当前 `ANativeWindow*`（android_main 的 `app.native_window()`）。
pub fn set_android_native_window(ptr: *mut std::ffi::c_void) {
    let _ = NATIVE_WINDOW.set(ptr as usize);
}

/// 取出 `ANativeWindow*`；尚未注入时返回 None。
pub fn take_android_native_window() -> Option<*mut std::ffi::c_void> {
    NATIVE_WINDOW.get().copied().map(|p| p as *mut std::ffi::c_void)
}
