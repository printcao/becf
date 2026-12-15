//! becf 的窗口/DC 适配层。
//!
//! 引擎只需要一个隐藏的原生窗口来承载 OpenGL 上下文，以及窗口 DC 的
//! 获取/释放。这里直接调用 Win32，不依赖任何外部平台 crate，保证公开仓库
//! 克隆后可以直接编译。

/// Android 统一日志（tag BECF + 文件 + stderr tee + 信号处理）。
#[cfg(target_os = "android")]
pub mod android_log;

/// Android `ANativeWindow*` 的 Send/Sync 包装。
///
/// 裸指针默认 `!Send + !Sync`，但 ANativeWindow 由 android-activity 持有、
/// 主线程使用，跨线程仅传递句柄（不解引用），因此显式声明安全。
#[derive(Clone, Copy, Debug)]
pub struct AndroidNativeWindow(pub *mut std::ffi::c_void);
unsafe impl Send for AndroidNativeWindow {}
unsafe impl Sync for AndroidNativeWindow {}

/// 原生窗口句柄。
///
/// * Windows：Win32 隐藏窗口（WGL 上下文载体）。
/// * Android：`ANativeWindow*`（由 android_main / winit 提供，EGL surface 载体）。
#[derive(Clone, Copy, Debug)]
pub enum NativeWindowHandle {
    Win32 { hwnd: isize, hinstance: isize },
    Android { native_window: AndroidNativeWindow },
}

pub trait Window {
    fn native(&self) -> NativeWindowHandle;
}

#[derive(Clone, Debug)]
pub struct WindowDesc {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub visible: bool,
    pub resizable: bool,
    pub vsync: bool,
}

#[cfg(windows)]
mod imp {
    use super::{NativeWindowHandle, Window, WindowDesc};
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::Once;

    type Hinstance = *mut c_void;
    type Hwnd = *mut c_void;
    type Hicon = *mut c_void;
    type Hcursor = *mut c_void;
    type Hbrush = *mut c_void;
    type Hmenu = *mut c_void;
    type Wndproc = Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>;

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: Wndproc,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Hinstance,
        h_icon: Hicon,
        h_cursor: Hcursor,
        hbr_background: Hbrush,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: Hwnd,
            menu: Hmenu,
            instance: Hinstance,
            param: *const c_void,
        ) -> Hwnd;
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn DestroyWindow(hwnd: Hwnd) -> i32;
        fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
        fn GetDC(hwnd: Hwnd) -> *mut c_void;
        fn ReleaseDC(hwnd: Hwnd, hdc: *mut c_void) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> Hinstance;
        fn GetLastError() -> u32;
    }

    const CS_OWNDC: u32 = 0x0020;
    const WS_POPUP: u32 = 0x8000_0000;
    const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
    const SW_SHOW: i32 = 5;
    const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;

    static REGISTER: Once = Once::new();
    static mut REGISTER_ERROR: u32 = 0;

    const CLASS_NAME: &[u16] = &[
        b'b' as u16, b'e' as u16, b'c' as u16, b'f' as u16, b'-' as u16, b'g' as u16,
        b'p' as u16, b'u' as u16, b'-' as u16, b'w' as u16, b'i' as u16, b'n' as u16,
        0,
    ];

    unsafe extern "system" fn wnd_proc(
        hwnd: Hwnd,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn ensure_class(instance: Hinstance) {
        REGISTER.call_once(|| unsafe {
            let wc = WndClassW {
                style: CS_OWNDC,
                lpfn_wnd_proc: Some(wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: instance,
                h_icon: ptr::null_mut(),
                h_cursor: ptr::null_mut(),
                hbr_background: ptr::null_mut(),
                lpsz_menu_name: ptr::null(),
                lpsz_class_name: CLASS_NAME.as_ptr(),
            };
            if RegisterClassW(&wc) == 0 {
                let err = GetLastError();
                if err != ERROR_CLASS_ALREADY_EXISTS {
                    REGISTER_ERROR = err;
                }
            }
        });
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct Win32Window {
        hwnd: Hwnd,
        instance: Hinstance,
    }

    impl Window for Win32Window {
        fn native(&self) -> NativeWindowHandle {
            NativeWindowHandle::Win32 {
                hwnd: self.hwnd as isize,
                hinstance: self.instance as isize,
            }
        }
    }

    impl Drop for Win32Window {
        fn drop(&mut self) {
            if !self.hwnd.is_null() {
                unsafe {
                    DestroyWindow(self.hwnd);
                }
            }
        }
    }

    pub fn create_window(desc: &WindowDesc) -> Result<Box<dyn Window>, String> {
        unsafe {
            let instance = GetModuleHandleW(ptr::null());
            if instance.is_null() {
                return Err("GetModuleHandleW 返回空".to_string());
            }
            ensure_class(instance);
            let reg_err = REGISTER_ERROR;
            if reg_err != 0 {
                return Err(format!("RegisterClassW 失败（Win32 错误 {reg_err}）"));
            }

            let title = wide(&desc.title);
            let style = if desc.visible && desc.resizable {
                WS_OVERLAPPEDWINDOW
            } else {
                WS_POPUP
            };
            let hwnd = CreateWindowExW(
                0,
                CLASS_NAME.as_ptr(),
                title.as_ptr(),
                style,
                0,
                0,
                desc.width.max(1) as i32,
                desc.height.max(1) as i32,
                ptr::null_mut(),
                ptr::null_mut(),
                instance,
                ptr::null(),
            );
            if hwnd.is_null() {
                return Err(format!("CreateWindowExW 失败（Win32 错误 {}）", GetLastError()));
            }
            if desc.visible {
                ShowWindow(hwnd, SW_SHOW);
            }
            let _ = desc.vsync;
            Ok(Box::new(Win32Window { hwnd, instance }))
        }
    }

    pub fn window_dc(hwnd: isize) -> *mut c_void {
        unsafe { GetDC(hwnd as Hwnd) }
    }

    pub fn release_window_dc(hwnd: isize, hdc: *mut c_void) -> i32 {
        unsafe { ReleaseDC(hwnd as Hwnd, hdc) }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{AndroidNativeWindow, NativeWindowHandle, Window, WindowDesc};
    use std::ffi::c_void;

    /// 非 Windows 占位：GPU 后端当前只支持 Win32，返回明确错误。
    pub struct UnsupportedWindow;

    impl Window for UnsupportedWindow {
        fn native(&self) -> NativeWindowHandle {
            NativeWindowHandle::Win32 {
                hwnd: 0,
                hinstance: 0,
            }
        }
    }

    pub fn create_window(_desc: &WindowDesc) -> Result<Box<dyn Window>, String> {
        Err("becf GPU 后端当前仅支持 Windows（Win32）".to_string())
    }

    /// Android：用 `ANativeWindow*` 构造一个不建窗、只承载句柄的 Window。
    /// EGL surface 由 becf-gpu 的 android_egl 单例管理，这里仅满足 GlFixedRaster
    /// 对 `Box<dyn Window>`/`native()` 的结构要求。
    #[cfg(target_os = "android")]
    pub struct AndroidWindow {
        ptr: *mut c_void,
    }

    #[cfg(target_os = "android")]
    impl Window for AndroidWindow {
        fn native(&self) -> NativeWindowHandle {
            NativeWindowHandle::Android {
                native_window: AndroidNativeWindow(self.ptr),
            }
        }
    }

    #[cfg(target_os = "android")]
    pub fn create_android_window(ptr: *mut c_void) -> Box<dyn Window> {
        Box::new(AndroidWindow { ptr })
    }

    pub fn window_dc(_hwnd: isize) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub fn release_window_dc(_hwnd: isize, _hdc: *mut c_void) -> i32 {
        0
    }
}

pub mod window {
    pub use super::imp::create_window;
    #[cfg(target_os = "android")]
    pub use super::imp::create_android_window;
    pub use super::{NativeWindowHandle, Window, WindowDesc};
}

pub mod win32 {
    pub use super::imp::{release_window_dc, window_dc};
}
