//! Android EGL 上下文（becf-gpu 侧，仅 `target_os = "android"` 编译）。
//!
//! 这是把游戏 GL 绘制从 Win32/WGL 迁到 Android 直显的**上下文基座**：
//! `ANativeWindow*` → EGLDisplay/Config/Context/Surface → `eglMakeCurrent`，
//! GL 函数指针统一经 `eglGetProcAddress` 取得（不 dlsym libGLESv2 直连），
//! 帧交换走 `eglSwapBuffers`。
//!
//! # 当前状态（2026-12-15）
//! 本模块只负责“在 becf-gpu 内建立并持有 EGL 上下文 + 取证日志”。
//! `GlFixedRaster`（gl_fixed.rs）的建窗/像素格式/wglCreateContext/
//! wglGetProcAddress/SwapBuffers 仍为 Win32 路径，尚未改为复用本上下文，
//! 因此 `create_raster_with_aa` 在 Android 上仍会在 Win32 建窗处失败。
//! 出真实游戏帧的剩余接线见 `docs/android/安卓构建与部署.md` §12。
//!
//! 红线：本模块不提供任何 CPU 软光栅冒充 GPU 的回退；初始化失败即 Err，
//! 由 app.rs 按“GPU 初始化失败必须非 0 退出”处理。

#![allow(clippy::missing_safety_doc)]

use std::ffi::{c_char, c_void, CStr};
use std::sync::OnceLock;

use becf_platform::android_log;

type EGLBoolean = u32;
type EGLint = i32;
type EGLDisplay = *mut c_void;
type EGLConfig = *mut c_void;
type EGLContext = *mut c_void;
type EGLSurface = *mut c_void;
type EGLNativeWindowType = *mut c_void;
type EGLProcAddress = *const c_void;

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
    fn eglGetError() -> EGLint;
    fn eglGetProcAddress(procname: *const c_char) -> EGLProcAddress;
}

#[link(name = "GLESv2")]
extern "C" {
    fn glGetString(name: u32) -> *const u8;
    fn glGetIntegerv(name: u32, data: *mut i32);
    fn glGetError() -> u32;
    fn glCheckFramebufferStatus(target: u32) -> u32;
}

const GL_FRAMEBUFFER: u32 = 0x8D40;

const GL_VENDOR: u32 = 0x1F00;
const GL_RENDERER: u32 = 0x1F01;
const GL_SHADING_LANGUAGE_VERSION: u32 = 0x8B8C;
const GL_MAX_TEXTURE_SIZE: u32 = 0x0D33;
const GL_MAX_SAMPLES: u32 = 0x8D57;

/// 取当前 GL 错误（0=GL_NO_ERROR）。供每帧统计/排障。
pub fn gl_error() -> u32 {
    unsafe { glGetError() }
}

fn gl_string(name: u32) -> String {
    unsafe {
        let p = glGetString(name);
        if p.is_null() {
            "?".to_string()
        } else {
            CStr::from_ptr(p as *const c_char).to_string_lossy().into_owned()
        }
    }
}

fn gl_int(name: u32) -> i32 {
    let mut v = 0i32;
    unsafe { glGetIntegerv(name, &mut v) };
    v
}

// ANativeWindow 实际像素尺寸（libandroid）。
#[link(name = "android")]
extern "C" {
    fn ANativeWindow_getWidth(window: *mut c_void) -> i32;
    fn ANativeWindow_getHeight(window: *mut c_void) -> i32;
}

const GL_VERSION: u32 = 0x1F02;

/// becf-gpu 持有的 Android EGL 上下文（进程级单例，主线程使用）。
pub struct AndroidGpuEgl {
    dpy: EGLDisplay,
    config: EGLConfig,
    ctx: EGLContext,
    surface: EGLSurface,
    native_window: *mut c_void,
    pub width: i32,
    pub height: i32,
    pub egl_version: String,
    pub gl_version: Option<String>,
}

// EGL 对象线程亲和（仅主线程创建/使用）；跨线程只传引用，显式声明安全。
unsafe impl Send for AndroidGpuEgl {}
unsafe impl Sync for AndroidGpuEgl {}

impl AndroidGpuEgl {
    /// 用 `ANativeWindow*` 建立 RGBA8+DEPTH24、GLES3（失败回退 ES2）上下文。
    ///
    /// Display 用 `eglGetDisplay(EGL_DEFAULT_DISPLAY)`（Android 上等价于
    /// `eglGetPlatformDisplay(EGL_PLATFORM_ANDROID_KHR,...)`；后者 API29+ 才在
    /// NDK 桩导出，minSdk26 直接链接会 undefined，故不使用）。入口探针
    /// becf-engine/android_egl.rs 已用同一方式真机验证。
    pub unsafe fn create(
        anw: *mut c_void,
        width: i32,
        height: i32,
    ) -> Result<Self, String> {
        if anw.is_null() {
            return Err("ANativeWindow 为空".into());
        }

        // 以 ANativeWindow 实际像素尺寸为准（竖屏 1080x2400）；调用方传入的
        // 1920x1080 仅作查询失败时的兜底。横竖屏/旋转适配下一轮再处理。
        let real_w = unsafe { ANativeWindow_getWidth(anw) };
        let real_h = unsafe { ANativeWindow_getHeight(anw) };
        let (width, height) = if real_w > 0 && real_h > 0 {
            (real_w, real_h)
        } else {
            (width, height)
        };
        android_log::info(&format!(
            "[egl] ANativeWindow real={}x{} (caller fallback={}x{})",
            real_w, real_h, width, height
        ));

        // Android 上 eglGetDisplay(EGL_DEFAULT_DISPLAY) 即平台默认 display，
        // 与 eglGetPlatformDisplay(EGL_PLATFORM_ANDROID_KHR, ...) 等价。
        // 不直接链接 eglGetPlatformDisplay：它是 API29+ 符号，minSdk26 的 NDK
        // 桩在 -Wl,--no-undefined 下会报 undefined（若将来要用，需经
        // eglGetProcAddress 运行时解析 eglGetPlatformDisplayEXT）。
        let dpy = eglGetDisplay(EGL_DEFAULT_DISPLAY);
        if dpy.is_null() {
            android_log::error(&format!("[egl] eglGetDisplay FAIL err=0x{:x}", eglGetError()));
            return Err("eglGetDisplay 返回空".into());
        }
        android_log::info(&format!("[egl] eglGetDisplay ok dpy={:?}", dpy));
        let mut major = 0i32;
        let mut minor = 0i32;
        if eglInitialize(dpy, &mut major, &mut minor) == EGL_FALSE {
            android_log::error(&format!("[egl] eglInitialize FAIL err=0x{:x}", eglGetError()));
            return Err(format!("eglInitialize 失败: 0x{:x}", eglGetError()));
        }
        android_log::info(&format!("[egl] eglInitialize ok {major}.{minor}"));
        let egl_version = query_string(dpy, EGL_VERSION).unwrap_or_else(|| "?".into());
        android_log::info(&format!("[egl] EGL_VERSION={egl_version}"));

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
            android_log::error(&format!(
                "[egl] eglChooseConfig FAIL num={num} err=0x{:x}",
                eglGetError()
            ));
            return Err(format!(
                "eglChooseConfig 无匹配配置: 0x{:x}",
                eglGetError()
            ));
        }
        android_log::info(&format!("[egl] eglChooseConfig ok num={num} config={:?}", config));

        let ctx = eglCreateContext(
            dpy,
            config,
            EGL_NO_CONTEXT,
            [EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE].as_ptr(),
        );
        let ctx = if ctx.is_null() {
            android_log::info(&format!(
                "[egl] eglCreateContext(ES3) null err=0x{:x}，回退 ES2",
                eglGetError()
            ));
            // 部分设备 ES3 上下文创建失败，回退 ES2。
            let ctx2 = eglCreateContext(
                dpy,
                config,
                EGL_NO_CONTEXT,
                [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE].as_ptr(),
            );
            if ctx2.is_null() {
                android_log::error(&format!(
                    "[egl] eglCreateContext(ES2) FAIL err=0x{:x}",
                    eglGetError()
                ));
                return Err(format!(
                    "eglCreateContext(ES3/ES2) 均失败: 0x{:x}",
                    eglGetError()
                ));
            }
            android_log::info(&format!("[egl] eglCreateContext(ES2) ok {:?}", ctx2));
            ctx2
        } else {
            android_log::info(&format!("[egl] eglCreateContext(ES3) ok {:?}", ctx));
            ctx
        };

        let surface = eglCreateWindowSurface(dpy, config, anw, std::ptr::null());
        if surface.is_null() {
            android_log::error(&format!(
                "[egl] eglCreateWindowSurface FAIL err=0x{:x}",
                eglGetError()
            ));
            eglDestroyContext(dpy, ctx);
            eglTerminate(dpy);
            return Err(format!(
                "eglCreateWindowSurface 失败: 0x{:x}",
                eglGetError()
            ));
        }
        android_log::info(&format!("[egl] eglCreateWindowSurface ok {:?}", surface));
        if eglMakeCurrent(dpy, surface, surface, ctx) == EGL_FALSE {
            android_log::error(&format!("[egl] eglMakeCurrent FAIL err=0x{:x}", eglGetError()));
            eglDestroySurface(dpy, surface);
            eglDestroyContext(dpy, ctx);
            eglTerminate(dpy);
            return Err(format!("eglMakeCurrent 失败: 0x{:x}", eglGetError()));
        }
        android_log::info("[egl] eglMakeCurrent ok");

        // GL 能力串（makeCurrent 之后才可查询）。
        let gl_vendor = gl_string(GL_VENDOR);
        let gl_renderer = gl_string(GL_RENDERER);
        let gl_version = gl_string(GL_VERSION);
        let gl_sl = gl_string(GL_SHADING_LANGUAGE_VERSION);
        let max_tex = gl_int(GL_MAX_TEXTURE_SIZE);
        let max_samples = gl_int(GL_MAX_SAMPLES);
        android_log::info(&format!(
            "[gl] VENDOR={gl_vendor} RENDERER={gl_renderer} VERSION={gl_version} \
             SL={gl_sl} MAX_TEXTURE_SIZE={max_tex} MAX_SAMPLES={max_samples}"
        ));
        let gl_version = Some(gl_version);
        Ok(AndroidGpuEgl {
            dpy,
            config,
            ctx,
            surface,
            native_window: anw,
            width,
            height,
            egl_version,
            gl_version,
        })
    }

    /// 底层 `ANativeWindow*`（供 becf-platform 构造窗口句柄）。
    pub fn native_window(&self) -> *mut c_void {
        self.native_window
    }

    /// 确保当前线程持有本上下文（EGL 上下文线程亲和；帧渲染线程可能不同）。
    pub fn make_current(&self) -> bool {
        unsafe { eglMakeCurrent(self.dpy, self.surface, self.surface, self.ctx) == EGL_TRUE }
    }

    /// 经 eglGetProcAddress 取 GL/EGL 扩展函数指针（不 dlsym libGLESv2）。
    pub fn proc_address(name: &str) -> Option<EGLProcAddress> {
        let c = std::ffi::CString::new(name).ok()?;
        let p = unsafe { eglGetProcAddress(c.as_ptr()) };
        if p.is_null() {
            None
        } else {
            Some(p)
        }
    }

    /// 交换当前 window surface（游戏帧呈现的最终出口）。
    pub fn swap_buffers(&self) -> bool {
        let ok = unsafe { eglSwapBuffers(self.dpy, self.surface) == EGL_TRUE };
        if !ok {
            let err = unsafe { eglGetError() };
            android_log::error(&format!(
                "[egl] eglSwapBuffers FAIL err=0x{:x}",
                err
            ));
        }
        ok
    }

    /// 查询当前绑定 framebuffer 完整性（GLES2 核心）。默认 FB 通常返回
    /// GL_FRAMEBUFFER_COMPLETE=0x8CD5；未完成时返回具体
    /// GL_FRAMEBUFFER_INCOMPLETE_* 码（0x8CD6..0x8CDD）。
    pub fn framebuffer_status() -> u32 {
        unsafe { glCheckFramebufferStatus(GL_FRAMEBUFFER) }
    }
}

impl Drop for AndroidGpuEgl {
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

static CURRENT: OnceLock<AndroidGpuEgl> = OnceLock::new();

/// 用 `ANativeWindow*` 初始化进程级 EGL 上下文（幂等：已初始化则直接返回）。
///
/// 调用方应在主线程、且 `ANativeWindow` 已就绪后调用。返回的引用在进程
/// 生命周期内有效（上下文不销毁，供后续 GlFixedRaster 复用）。
pub fn init_current(
    anw: *mut c_void,
    width: i32,
    height: i32,
) -> Result<&'static AndroidGpuEgl, String> {
    if let Some(e) = CURRENT.get() {
        return Ok(e);
    }
    let e = unsafe { AndroidGpuEgl::create(anw, width, height) }?;
    let _ = CURRENT.set(e);
    Ok(CURRENT.get().expect("OnceLock set 后必存在"))
}

/// 已初始化的进程级 EGL 上下文（未初始化返回 None）。
pub fn current() -> Option<&'static AndroidGpuEgl> {
    CURRENT.get()
}
