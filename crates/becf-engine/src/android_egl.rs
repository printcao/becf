//! Android EGL/GLES 直显后端（接线层，仅 `target_os = "android"`）。
//!
//! 职责边界（红线：不做 CPU 软光栅冒充 GPU 出图）：
//! - 用 `ANativeWindow` + EGL 建立 Display/Config/Context/Surface，并 `eglMakeCurrent`；
//! - 查询 EGL/GLES 版本，供启动日志与实机证据使用；
//! - 提供 `swap_buffers` 与清屏探针，证明 GPU surface 可交换。
//!
//! **已知 GAP**：现有游戏 GL 绘制（`becf-gpu/src/gl_fixed.rs` 等）的上下文建立走
//! Win32 WGL，尚未把绘制调用接到本 EGL 上下文；因此本模块当前只证明
//! "ANativeWindow→EGL surface→GLES context→swap" 链路，不代表游戏画面已渲染。
//! 要出真实游戏帧，需要在 becf-gpu 增加 EGL 上下文/Proc 地址接线（见 docs/android）。

#![allow(clippy::missing_safety_doc)]

use std::ffi::{c_char, c_void, CStr};

use winit::window::Window;

// ── EGL 类型与常量（EGL 1.4/1.5 子集）─────────────────────────────────────
type EGLBoolean = u32;
type EGLint = i32;
type EGLDisplay = *mut c_void;
type EGLConfig = *mut c_void;
type EGLContext = *mut c_void;
type EGLSurface = *mut c_void;
type EGLNativeWindowType = *mut c_void;

const EGL_FALSE: EGLBoolean = 0;
const EGL_TRUE: EGLBoolean = 1;
const EGL_DEFAULT_DISPLAY: EGLNativeWindowType = std::ptr::null_mut();
const EGL_NO_CONTEXT: EGLContext = std::ptr::null_mut();
const EGL_NO_SURFACE: EGLSurface = std::ptr::null_mut();
const EGL_NONE: EGLint = 0x3038;
const EGL_SURFACE_TYPE: EGLint = 0x3033;
const EGL_WINDOW_BIT: EGLint = 0x0004;
const EGL_RENDERABLE_TYPE: EGLint = 0x3040;
const EGL_OPENGL_ES2_BIT: EGLint = 0x0004;
const EGL_OPENGL_ES3_BIT: EGLint = 0x0040;
const EGL_RED_SIZE: EGLint = 0x3024;
const EGL_GREEN_SIZE: EGLint = 0x3023;
const EGL_BLUE_SIZE: EGLint = 0x3022;
const EGL_ALPHA_SIZE: EGLint = 0x3021;
const EGL_DEPTH_SIZE: EGLint = 0x3025;
const EGL_STENCIL_SIZE: EGLint = 0x3026;
const EGL_CONTEXT_CLIENT_VERSION: EGLint = 0x3098;
const EGL_VERSION: EGLint = 0x302D;
const EGL_EXTENSIONS: EGLint = 0x3055;
const EGL_SUCCESS: EGLint = 0x3000;

#[link(name = "EGL")]
extern "C" {
    fn eglGetDisplay(display_id: EGLNativeWindowType) -> EGLDisplay;
    fn eglInitialize(dpy: EGLDisplay, major: *mut EGLint, minor: *mut EGLint) -> EGLBoolean;
    fn eglChooseConfig(
        dpy: EGLDisplay,
        attrib_list: *const EGLint,
        configs: *mut EGLConfig,
        config_size: EGLint,
        num_config: *mut EGLint,
    ) -> EGLBoolean;
    fn eglCreateContext(
        dpy: EGLDisplay,
        config: EGLConfig,
        share_context: EGLContext,
        attrib_list: *const EGLint,
    ) -> EGLContext;
    fn eglCreateWindowSurface(
        dpy: EGLDisplay,
        config: EGLConfig,
        win: EGLNativeWindowType,
        attrib_list: *const EGLint,
    ) -> EGLSurface;
    fn eglMakeCurrent(
        dpy: EGLDisplay,
        draw: EGLSurface,
        read: EGLSurface,
        ctx: EGLContext,
    ) -> EGLBoolean;
    fn eglSwapBuffers(dpy: EGLDisplay, surface: EGLSurface) -> EGLBoolean;
    fn eglQueryString(dpy: EGLDisplay, name: EGLint) -> *const c_char;
    fn eglDestroySurface(dpy: EGLDisplay, surface: EGLSurface) -> EGLBoolean;
    fn eglDestroyContext(dpy: EGLDisplay, ctx: EGLContext) -> EGLBoolean;
    fn eglTerminate(dpy: EGLDisplay) -> EGLBoolean;
}

// GLES2/3 清屏（仅用于 GPU 链路探针，不是游戏画面）。
#[link(name = "GLESv2")]
extern "C" {
    fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    fn glClear(mask: u32);
    fn glGetString(name: u32) -> *const u8;
}

const GL_COLOR_BUFFER_BIT: u32 = 0x00004000;
const GL_VERSION: u32 = 0x1F02;

/// 已建立的 EGL 窗口上下文。
pub struct AndroidEgl {
    dpy: EGLDisplay,
    config: EGLConfig,
    ctx: EGLContext,
    surface: EGLSurface,
    pub width: i32,
    pub height: i32,
    pub egl_version: String,
    pub gl_version: Option<String>,
}

impl AndroidEgl {
    /// 从 winit 窗口取 `ANativeWindow*` 并建立 EGL。
    pub fn from_window(window: &Window) -> Result<Self, String> {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = window
            .window_handle()
            .map_err(|e| format!("window_handle: {e}"))?;
        let anw = match handle.as_raw() {
            RawWindowHandle::AndroidNdk(a) => a.a_native_window.as_ptr() as *mut c_void,
            other => return Err(format!("非 AndroidNdk 窗口句柄: {other:?}")),
        };
        let size = window.inner_size();
        Self::from_native_window(anw, size.width as i32, size.height as i32)
    }

    /// 直接用 `ANativeWindow*`（android_main 等待窗口后可调用）。
    pub fn from_native_window(
        anw: *mut c_void,
        width: i32,
        height: i32,
    ) -> Result<Self, String> {
        if anw.is_null() {
            return Err("ANativeWindow 为空".into());
        }
        unsafe {
            let dpy = eglGetDisplay(EGL_DEFAULT_DISPLAY);
            if dpy.is_null() {
                return Err("eglGetDisplay 返回空".into());
            }
            let mut major = 0i32;
            let mut minor = 0i32;
            if eglInitialize(dpy, &mut major, &mut minor) == EGL_FALSE {
                return Err(format!("eglInitialize 失败: 0x{:x}", eglGetError()));
            }
            let egl_version = query_string(dpy, EGL_VERSION).unwrap_or_else(|| "?".into());

            // RGBA8888 + 24bit depth，ES3 上下文（manifest 声明 GLES 3.2）。
            let attribs = [
                EGL_SURFACE_TYPE,
                EGL_WINDOW_BIT,
                EGL_RENDERABLE_TYPE,
                EGL_OPENGL_ES3_BIT | EGL_OPENGL_ES2_BIT,
                EGL_RED_SIZE,
                8,
                EGL_GREEN_SIZE,
                8,
                EGL_BLUE_SIZE,
                8,
                EGL_ALPHA_SIZE,
                8,
                EGL_DEPTH_SIZE,
                24,
                EGL_STENCIL_SIZE,
                0,
                EGL_NONE,
            ];
            let mut config: EGLConfig = std::ptr::null_mut();
            let mut num = 0i32;
            if eglChooseConfig(dpy, attribs.as_ptr(), &mut config, 1, &mut num) == EGL_FALSE
                || num == 0
            {
                return Err("eglChooseConfig 无匹配配置".into());
            }

            let ctx_attribs = [EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE];
            let ctx = eglCreateContext(
                dpy,
                config,
                EGL_NO_CONTEXT,
                ctx_attribs.as_ptr(),
            );
            if ctx.is_null() {
                // 退回 ES2（部分设备 ES3 上下文创建失败）。
                let ctx2 = eglCreateContext(
                    dpy,
                    config,
                    EGL_NO_CONTEXT,
                    [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE].as_ptr(),
                );
                if ctx2.is_null() {
                    return Err("eglCreateContext(ES3/ES2) 均失败".into());
                }
                return Self::finish(
                    dpy, config, ctx2, anw, width, height, egl_version,
                );
            }
            Self::finish(dpy, config, ctx, anw, width, height, egl_version)
        }
    }

    unsafe fn finish(
        dpy: EGLDisplay,
        config: EGLConfig,
        ctx: EGLContext,
        anw: *mut c_void,
        width: i32,
        height: i32,
        egl_version: String,
    ) -> Result<Self, String> {
        let surface = eglCreateWindowSurface(dpy, config, anw, std::ptr::null());
        if surface.is_null() {
            return Err(format!(
                "eglCreateWindowSurface 失败: 0x{:x}",
                eglGetError()
            ));
        }
        if eglMakeCurrent(dpy, surface, surface, ctx) == EGL_FALSE {
            return Err(format!("eglMakeCurrent 失败: 0x{:x}", eglGetError()));
        }
        let gl_version = query_gl_string(GL_VERSION);
        Ok(AndroidEgl {
            dpy,
            config,
            ctx,
            surface,
            width,
            height,
            egl_version,
            gl_version,
        })
    }

    /// 清屏并交换（GPU 探针；非游戏帧）。
    pub fn probe_clear_and_swap(&mut self, r: f32, g: f32, b: f32) -> bool {
        unsafe {
            glClearColor(r, g, b, 1.0);
            glClear(GL_COLOR_BUFFER_BIT);
            eglSwapBuffers(self.dpy, self.surface) == EGL_TRUE
        }
    }

    pub fn swap_buffers(&mut self) -> bool {
        unsafe { eglSwapBuffers(self.dpy, self.surface) == EGL_TRUE }
    }
}

impl Drop for AndroidEgl {
    fn drop(&mut self) {
        unsafe {
            if !self.surface.is_null() {
                eglDestroySurface(self.dpy, self.surface);
            }
            if !self.ctx.is_null() {
                eglDestroyContext(self.dpy, self.ctx);
            }
            eglTerminate(self.dpy);
        }
    }
}

fn query_string(dpy: EGLDisplay, name: EGLint) -> Option<String> {
    unsafe {
        let p = eglQueryString(dpy, name);
        if p.is_null() {
            None
        } else {
            Some(CStr::from_ptr(p).to_string_lossy().into_owned())
        }
    }
}

fn query_gl_string(name: u32) -> Option<String> {
    unsafe {
        let p = glGetString(name);
        if p.is_null() {
            None
        } else {
            Some(CStr::from_ptr(p as *const c_char).to_string_lossy().into_owned())
        }
    }
}

// eglGetError 未在上面声明（避免与 query 顺序耦合），这里补一个 extern。
#[link(name = "EGL")]
extern "C" {
    fn eglGetError() -> EGLint;
}
