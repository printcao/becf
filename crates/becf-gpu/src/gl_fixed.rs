//! GPU 光栅后端：在隐藏 Win32 窗口上建 GL 上下文，用固定管线把
//! **已投影好的屏幕空间三角形**画进显存，再整帧回读到 CPU 帧缓冲。
//!
//! 为什么用固定管线而不是着色器：becf 的 3D 管线已经在 CPU 侧算好顶点色、
//! 顶点 UV、每三角 tint 与 1/w 深度，GPU 只需要做扫描转换 / 深度测试 /
//! 纹理采样 / 混合这四件事。GL 1.1 固定管线正好覆盖，且 opengl32.dll 直接
//! 导出，无需自建函数装载器；后续要做 PBR / 阴影时再升级到 VBO + 着色器。
//!
//! 坐标约定（与 becf CPU 光栅逐像素对齐）：
//! * CPU 像素坐标 y 向下、三角形顶点 `[x, y, inv]`；
//! * `glOrtho(0, w, h, 0, -8, 8)` 把 y 变成向下、把 inv 线性映射到深度；
//! * 深度比较 `GL_GREATER`（越大越近），清深度 0；半透明三角关掉深度写；
//! * 回读 `glReadPixels` 的第 0 行就是窗口底边，也就是 CPU 的 y=0。

use std::collections::HashMap;
use std::ffi::c_void;
use std::time::Instant;

use becf_core::raster_ext::{GpuRaster, RfStats};
use becf_core::texture::{FilterMode, Texture, WrapMode};
use becf_platform::window::{create_window, Window, WindowDesc};

use crate::clip::ClipVtx;

/// `0xRRGGBB` → 浮点通道（近平面裁剪要按 w 插值顶点色）。
fn col_f(v: u32) -> [f32; 4] {
    [
        ((v >> 16) & 0xFF) as f32,
        ((v >> 8) & 0xFF) as f32,
        (v & 0xFF) as f32,
        255.0,
    ]
}

/// 裁剪空间 → 深度（越大越近，GL_GREATER）。
///
/// **修复**：旧实现透视分支直接用 `1/w` 当深度。`1/w` 在 `w<1` 时 >1，
/// 超出 NDC 深度范围，GPU 会把「离相机 1 米内」的地面/武器整块裁掉——
/// 玩家移动或低头时表现为地面突然变黑（露出清屏底色）。透视投影的
/// NDC z 已经是非线性深度（近 -1、远 +1），这里统一映射成「近 1、远 0」。
fn screen_depth(p: [f32; 4], ortho: bool) -> f32 {
    let ndc = if p[3].abs() > 1e-6 { p[2] / p[3] } else { 0.0 };
    let _ = ortho;
    if ndc > 1.0 {
        // 相机背后（正交/透视同口径）：压到最远，避免把后续几何判掉。
        0.0
    } else {
        (0.5 - 0.5 * ndc).clamp(0.0, 1.0)
    }
}

/// 浮点通道 → `0xRRGGBB`（裁剪交点可能落在两色之间，四舍五入回 8bit）。
fn col_u(c: [f32; 4]) -> u32 {
    let ch = |i: usize| c[i].clamp(0.0, 255.0).round() as u32;
    (ch(0) << 16) | (ch(1) << 8) | ch(2)
}

// ---- Android 黑屏取证（run12）：FBO/视口/裁剪/深度/混合/剔除状态 + property 开关 ----
#[cfg(target_os = "android")]
#[link(name = "GLESv2")]
extern "C" {
    fn glGetIntegerv(pname: u32, params: *mut i32);
    fn glCheckFramebufferStatus(target: u32) -> u32;
    /// GLES 的清深度入口。桌面 `glClearDepth` 不在 GLESv2 导出，Android 侧
    /// 只有一个空桩（`win32_android_stubs.c`），调用等于没清 → 深度缓冲保持
    /// 默认 1.0，而本后端深度函数是 `GL_GREATER`，所有片元都会被判掉（黑屏）。
    fn glClearDepthf(d: f32);
}

#[cfg(target_os = "android")]
#[link(name = "c")]
extern "C" {
    fn __system_property_get(name: *const std::ffi::c_char, value: *mut std::ffi::c_char) -> i32;
}

/// 读一个 Android system property（如 `debug.becf.force_draw`）。
#[cfg(target_os = "android")]
fn android_prop(name: &str) -> Option<String> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut buf = [0u8; 92]; // PROP_VALUE_MAX
    let n = unsafe {
        __system_property_get(cname.as_ptr(), buf.as_mut_ptr() as *mut std::ffi::c_char)
    };
    if n <= 0 {
        return None;
    }
    let s = std::str::from_utf8(&buf[..n as usize]).ok()?.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// 打印当前 GL 帧缓冲/视口/裁剪/深度/混合/剔除状态。用于确认 draw 与 readback
/// 落在同一个 FBO、clear 未被空 scissor 跳过、以及混合/深度是否丢弃片元。
#[cfg(target_os = "android")]
fn dbg_gl_state(tag: &str) {
    unsafe {
        let mut fb = 0i32;
        glGetIntegerv(0x8CA6, &mut fb); // GL_FRAMEBUFFER_BINDING
        let mut vp = [0i32; 4];
        glGetIntegerv(0x0BA2, vp.as_mut_ptr()); // GL_VIEWPORT
        let mut sc = [0i32; 4];
        glGetIntegerv(0x0C10, sc.as_mut_ptr()); // GL_SCISSOR_BOX
        let mut sc_en = 0i32;
        glGetIntegerv(0x0C11, &mut sc_en); // GL_SCISSOR_TEST
        let mut depth_en = 0i32;
        glGetIntegerv(0x0B71, &mut depth_en); // GL_DEPTH_TEST
        let mut dfunc = 0i32;
        glGetIntegerv(0x0B74, &mut dfunc); // GL_DEPTH_FUNC
        let mut blend_en = 0i32;
        glGetIntegerv(0x0BE2, &mut blend_en); // GL_BLEND
        let mut bs = 0i32;
        glGetIntegerv(0x0BE1, &mut bs); // GL_BLEND_SRC
        let mut bd = 0i32;
        glGetIntegerv(0x0BE0, &mut bd); // GL_BLEND_DST
        let mut cull_en = 0i32;
        glGetIntegerv(0x0B44, &mut cull_en); // GL_CULL_FACE
        let mut front = 0i32;
        glGetIntegerv(0x0B46, &mut front); // GL_FRONT_FACE
        let status = glCheckFramebufferStatus(0x8D40); // GL_FRAMEBUFFER
        becf_platform::android_log::info(&format!(
            "[gl-state] {tag} fb={fb} fbo_status=0x{status:04X} vp=({},{}) {}x{} \
             scissor_en={sc_en} box=({},{}) {}x{} depth_en={depth_en} dfunc=0x{dfunc:X} \
             blend_en={blend_en} src=0x{bs:X} dst=0x{bd:X} cull_en={cull_en} front=0x{front:X}",
            vp[0], vp[1], vp[2], vp[3], sc[0], sc[1], sc[2], sc[3]
        ));
    }
}

/// 前 3 帧的第一个三角形：打印 CPU 投影后的屏幕坐标/深度与正交 NDC，
/// 用于判断几何是否被投影到屏幕外（相机/矩阵口径错误）。
#[cfg(target_os = "android")]
fn dbg_first_tri(
    tag: &str,
    frame: u32,
    tris: u64,
    w: i32,
    h: i32,
    sa: [f32; 3],
    sb: [f32; 3],
    sc: [f32; 3],
) {
    if frame > 2 || tris != 0 {
        return;
    }
    let (wf, hf) = (w.max(1) as f32, h.max(1) as f32);
    let f = |p: [f32; 3]| {
        format!(
            "({:.1},{:.1},z{:.3})ndc({:.2},{:.2})",
            p[0],
            p[1],
            p[2],
            2.0 * p[0] / wf - 1.0,
            1.0 - 2.0 * p[1] / hf
        )
    };
    becf_platform::android_log::info(&format!(
        "[first-tri] {tag} frame={frame} a={} b={} c={}",
        f(sa),
        f(sb),
        f(sc)
    ));
}

use crate::aa::{AaActual, AaMode};
use crate::grass_gpu::{GrassBatch, GrassFrame, GrassRenderer};

const GL_TRIANGLES: u32 = 0x0004;
const GL_TRIANGLE_STRIP: u32 = 0x0005;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_DEPTH_TEST: u32 = 0x0B71;
const GL_CULL_FACE: u32 = 0x0B44;
const GL_LIGHTING: u32 = 0x0B50;
const GL_FOG: u32 = 0x0B60;
const GL_FRONT: u32 = 0x0404;
const GL_BLEND: u32 = 0x0BE2;
const GL_SCISSOR_TEST: u32 = 0x0C11;
const GL_SRC_ALPHA: u32 = 0x0302;
const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
const GL_GREATER: u32 = 0x0204;
const GL_GEQUAL: u32 = 0x0206;
const GL_ONE: u32 = 1;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_DEPTH_BUFFER_BIT: u32 = 0x0100;
const GL_MODELVIEW: u32 = 0x1700;
const GL_PROJECTION: u32 = 0x1701;
const GL_TEXTURE_ENV: u32 = 0x2300;
const GL_TEXTURE_ENV_MODE: u32 = 0x2200;
const GL_MODULATE: u32 = 0x2100;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_LINEAR_MIPMAP_LINEAR: i32 = 0x2703;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_NEAREST: i32 = 0x2600;
const GL_LINEAR: i32 = 0x2601;
const GL_CLAMP_TO_EDGE: i32 = 0x812F;
const GL_REPEAT: i32 = 0x2901;
const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
const GL_FLOAT: u32 = 0x1406;
const GL_VERTEX_ARRAY: u32 = 0x8074;
const GL_COLOR_ARRAY: u32 = 0x8076;
const GL_TEXTURE_COORD_ARRAY: u32 = 0x8078;
const GL_PACK_ALIGNMENT: u32 = 0x0D05;
// G16 多重采样 / FBO（SSAA 兜底）。
const GL_MULTISAMPLE: u32 = 0x809D;
const GL_FRAMEBUFFER: u32 = 0x8D40;
// glBlitFramebuffer 的读/写目标必须分别绑定（EXT 与核心枚举值相同）。
const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_DEPTH_ATTACHMENT: u32 = 0x8D00;
const GL_RENDERBUFFER: u32 = 0x8D41;
const GL_DEPTH_COMPONENT24: u32 = 0x81A6;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_RGBA8: u32 = 0x8058;

/// `glTexImage2D` 的 internalformat。GLES3 不再接受 ES2 遗留的数值 `4`
/// （=GL_RGBA 的旧枚举值），否则 Adreno 报 GL_INVALID_ENUM(0x0500) 且纹理
/// 上传失败（首 3 帧懒上传期累计 15 个错误、模型贴图全黑）。Android 用 sized
/// RGBA8；桌面保留字面量 4（与 RGBA8 等价），PC 行为零变化。
#[cfg(target_os = "android")]
const TEX_INTERNAL_RGBA: i32 = GL_RGBA8 as i32;
#[cfg(not(target_os = "android"))]
const TEX_INTERNAL_RGBA: i32 = 4;

/// 隐藏 GL 上下文/默认帧缓冲的最小容量（物理像素）。
/// 应用在窗口创建前按 1920x1080 初始化，但 21:9（2560x1080）/原生（2560x1440）
/// 等更宽/更高的窗口会在 `set_frame_size` 被裁剪；隐藏窗不显示，故直接把容量
/// 提到 4K，覆盖本轮验收的全部档位。SSAA FBO 仍按请求逻辑尺寸 ×2 单独创建。
const MIN_CAP_W: i32 = 3840;
const MIN_CAP_H: i32 = 2160;

impl GlFixedRaster {
    /// GAP-GRASS-2：GLSL 草渲染器初始化失败的具体原因（函数缺失/编译链接日志）。
    pub fn grass_error(&self) -> Option<&str> {
        self.grass_error.as_deref()
    }

    /// GAP-GRASS-2：在固定管线批次之间插入实例化草绘制。
    ///
    /// 调用前必须已经 `begin()`（Framebuffer 会先上传 CPU 底图）。本方法先 flush
    /// 旧固定批次，避免草程序切换后旧顶点仍留在客户端数组；绘制后关闭草属性并
    /// 恢复不透明深度写，后续固定管线几何继续共用同一颜色/深度缓冲。
    pub fn draw_grass_batch(
        &mut self,
        batch: &GrassBatch,
        frame: &GrassFrame,
    ) -> Result<u32, String> {
        self.flush_batch();
        let renderer = self.grass.as_mut().ok_or_else(|| {
            self.grass_error
                .clone()
                .unwrap_or_else(|| "grass GLSL renderer 未初始化".to_string())
        })?;
        unsafe {
            glDisable(GL_BLEND);
            glDepthMask(1);
        }
        if std::env::var_os("BECF_GRASS_NODRAW").is_some() {
            // 临时诊断：保留 begin/mark/flush 时序，但不执行草 GL 绘制。
            let tris = (batch.instances.len() * (2 * batch.segs as usize - 1)) as u32;
            self.tris += tris as u64;
            self.drawn_v += (batch.instances.len() as u64) * 7;
            return Ok(tris);
        }
        let tris = renderer.draw_batch(batch, frame)?;
        unsafe {
            let err = glGetError();
            if err != 0 {
                eprintln!("[grass-dbg] glDrawElementsInstanced glErr=0x{err:04X}");
            }
        }
        self.tris += tris as u64;
        self.drawn_v += (batch.instances.len() as u64) * 7;
        Ok(tris)
    }
}

/// 固定管线 GPU 光栅后端。
pub struct GlFixedRaster {
    window: Box<dyn Window>,
    hwnd: isize,
    hdc: *mut c_void,
    hglrc: *mut c_void,
    /// 上下文容量（创建时的窗口尺寸，不能超过）。
    width: i32,
    height: i32,
    /// 本帧实际视口/回读尺寸（<= 容量）。
    cur_w: i32,
    cur_h: i32,
    /// 应用帧缓冲的逻辑尺寸（begin 传入，可能大于上下文容量；回读拷贝的目标行步长）。
    fb_w: i32,
    fb_h: i32,
    textures: HashMap<usize, u32>,
    /// 上次同步到 GL 采样器的 `render.tex_filter` 覆盖编码（0/1/2，见 becf_gpu）。
    tex_filter_applied: i8,
    /// 回读缓冲。
    read: Vec<u8>,
    /// 当前正在录制的批次状态：None=没开批次，Some((tex, depth_write))。
    open: Option<(usize, bool)>,
    depth_write: bool,
    /// 当前几何是否为正交投影（`clip.w` 恒为 1，见 `GpuRaster::set_ortho_projection`）。
    /// 正交下深度不能再取 `1/w`（每个顶点都是 1，深度全等 → 天空之后的几何被整块剔掉），
    /// 改用裁剪 z 映射成「近大远小」。
    ortho: bool,
    /// 顶点数组批次（位置 3f / 颜色 4ub / UV 2f），一次 glDrawArrays 提交。
    vpos: Vec<f32>,
    vcol: Vec<u8>,
    vuv: Vec<f32>,
    vcount: i32,
    drawn_v: u64,
    dbg_clip: (f32, f32, f32, f32),
    zmin: f32,
    zmax: f32,
    tris: u64,
    begin_ms: f32,
    draw_ms: f32,
    read_ms: f32,
    /// C20 P0 模型绘制剖析（BECF_MODEL_PROF=1 时统计，默认零开销）。
    /// 本帧实际 glDrawArrays 次数（含每批与描边批）。
    prof_flush_calls: u64,
    /// 本帧描边三角数（tri_flat3_outline 调用次数）。
    prof_outline_tris: u64,
    /// 本帧进入描边段的次数（应≈描边网格数，而非三角数）。
    prof_outline_segments: u64,
    /// 本帧 vcount==3 的 flush 次数（单三角 draw call）。
    prof_flush_v3: u64,
    /// 本帧 end_outline_pass 被调用次数。
    prof_end_outline: u64,
    /// 本帧 batch() 进入次数（含早退）。
    prof_batch_calls: u64,
    /// 累计纹理上传次数（纹理按 id 缓存，正常应只在首帧增长）。
    prof_tex_uploads: u64,
    /// 适配器信息（GL_VERSION / GL_RENDERER / GL_VENDOR），供运行日志记录。
    info_line: String,
    /// 描边批是否处于“正面剔除已开、顶点累积中”状态（整段批量，避免每三角一次 draw）。
    outline_cull: bool,
    frames: u32,
    frame_active: bool,
    failed: bool,
    /// G16：请求档与实际协商结果。
    aa_mode: AaMode,
    aa: AaActual,
    render_scale: f32,
    /// G16：SSAA FBO（2× 渲染后 GPU blit 下采样）。
    ssaa: bool,
    fbo: u32,
    fbo_color: u32,
    fbo_depth: u32,
    fbo_w: i32,
    fbo_h: i32,
    fbo_funcs: Option<FboFuncs>,
    /// G6.1：绑定到应用可见窗口后的 HWND/DC（0/null 表示仍用隐藏窗回读）。
    visible_hwnd: isize,
    visible_hdc: *mut c_void,
    /// 最近一次 SwapBuffers 是否成功（direct_present_active）。
    last_swap_ok: bool,
    /// G6.1 直显渲染开关：true 时 `begin()` 把 GL 上下文保持在【可见窗 DC】，
    /// 使整帧绘制落在可见默认 FB，帧末才能 SwapBuffers 出画面。
    /// 仅在 app 探测 attach 成功并开启直显后置 true；回退 CPU 路径必须置 false，
    /// 否则 begin 仍绑可见 DC、而 end_frame 回读/softbuffer 会与 GDI 同窗混用。
    direct_render: bool,
    /// G6.1：HUD 层纹理缓存（独立于 3D 纹理表）。
    hud_tex: u32,
    hud_w: u32,
    hud_h: u32,
    /// 下一帧 glClear 颜色（linear float RGBA）。直显由 Framebuffer 转发不透明
    /// 场景底色；回读路径为透明黑，保留 CPU 底图合成。默认 (0,0,0,0)。
    clear_rgba: [f32; 4],
    /// 上一帧是否真的执行了 SSAA FBO→默认 FB blit（帧尾置位，供 [fr] 上报）。
    last_ssaa_resolved: bool,
    /// 当前 GL 帧内实际执行 `glClear(COLOR|DEPTH)` 的次数。
    /// 正常每帧首次 `begin()` 为 1；若一帧内所有 `begin()` 都走“中间 flush”
    /// 分支（frame_active 未被 new_frame/帧尾复位），则为 0，意味着颜色/深度
    /// 残留上一帧——拖视角时表现为旧人物剪影。帧尾诊断后归零。
    clears_in_frame: u32,
    /// GAP-GRASS-2：GLSL 实例化草渲染器；None 时 `grass_error` 必须明确上报。
    grass: Option<GrassRenderer>,
    grass_error: Option<String>,
    /// Android 路线 A：GLES3 shader 立即模式提交器（VAO/VBO + u_mvp）。
    /// 仅 android 编译；PC 为 None 且不使用。
    #[cfg(target_os = "android")]
    android_imm: Option<crate::android_immediate::AndroidImmediate>,
    /// Android：本帧逻辑尺寸→真实 EGL surface 的视口缩放（用于把 1280x720
    /// 逻辑帧拉伸铺满 3048x1440 surface；PC 恒为 SSAA 倍数）。
    vp_sx: f32,
    vp_sy: f32,
}

/// FBO / blit 扩展函数指针（GL_EXT_framebuffer_object 或 ARB 版）。
#[derive(Clone, Copy)]
struct FboFuncs {
    gen_framebuffers: unsafe extern "system" fn(n: i32, ids: *mut u32),
    bind_framebuffer: unsafe extern "system" fn(target: u32, fbo: u32),
    framebuffer_texture_2d:
        unsafe extern "system" fn(target: u32, attachment: u32, textarget: u32, texture: u32, level: i32),
    gen_renderbuffers: unsafe extern "system" fn(n: i32, ids: *mut u32),
    bind_renderbuffer: unsafe extern "system" fn(target: u32, rb: u32),
    renderbuffer_storage:
        unsafe extern "system" fn(target: u32, internal: u32, w: i32, h: i32),
    framebuffer_renderbuffer:
        unsafe extern "system" fn(target: u32, attachment: u32, rbtarget: u32, rb: u32),
    check_framebuffer_status: unsafe extern "system" fn(target: u32) -> u32,
    blit_framebuffer: unsafe extern "system" fn(
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        x3: i32,
        y3: i32,
        mask: u32,
        filter: u32,
    ),
    /// G15：resize 重建 SSAA FBO 时删除旧 FBO / 渲染缓冲。
    delete_framebuffers: unsafe extern "system" fn(n: i32, ids: *const u32),
    delete_renderbuffers: unsafe extern "system" fn(n: i32, ids: *const u32),
}

impl GlFixedRaster {
    /// 建隐藏窗口 + GL 上下文（默认 msaa4，渲染比例 1.0）。失败返回可读原因。
    pub fn new(width: i32, height: i32) -> Result<Self, String> {
        Self::new_with_aa(width, height, AaMode::default(), 1.0).map(|(r, _)| r)
    }

    /// G16：按请求 AA 档与渲染比例建上下文。
    ///
    /// MSAA 经 `WGL_ARB_pixel_format` 协商（先建临时 dummy 上下文取扩展函数）；
    /// 显式 `ssaa2` 或 MSAA 申请失败时，建 2× FBO（带深度），帧末 GPU blit 下采样。
    /// 任何扩展缺失都不 panic：降级为无 MSAA 并把原因写入 [`AaActual::note`]。
    pub fn new_with_aa(
        width: i32,
        height: i32,
        aa_mode: AaMode,
        render_scale: f32,
    ) -> Result<(Self, AaActual), String> {
        // Android：EGL 上下文已由 app.rs 预初始化（android_egl 单例），容量按
        // ANativeWindow 实际像素（竖屏 1080x2400）。Windows 仍用请求尺寸+4K 下限。
        #[cfg(target_os = "android")]
        let (width, height) = crate::android_egl::current()
            .map(|e| (e.width, e.height))
            .unwrap_or((width, height));
        // 上下文容量取请求尺寸与 4K 下限的较大者（隐藏窗，不影响屏幕显示）。
        let cap_w = width.max(MIN_CAP_W);
        let cap_h = height.max(MIN_CAP_H);
        let desc = WindowDesc {
            title: "becf-gpu-raster".to_string(),
            width: cap_w as u32,
            height: cap_h as u32,
            visible: false,
            resizable: false,
            vsync: false,
        };
        // Android 不建 Win32 隐藏窗/DC/WGL；只保留一个承载 ANativeWindow 的
        // 占位 Window，hdc/hglrc 置空，真正的上下文是 android_egl 单例。
        #[cfg(target_os = "android")]
        let (window, hwnd, hdc, mut hglrc): (
            Box<dyn Window>,
            isize,
            *mut c_void,
            *mut c_void,
        ) = {
            let anw = crate::android_egl::current()
                .map(|e| e.native_window())
                .unwrap_or(std::ptr::null_mut());
            if anw.is_null() {
                return Err("Android EGL 单例未初始化（ANativeWindow 为空）".to_string());
            }
            let w = becf_platform::window::create_android_window(anw);
            (w, 0, std::ptr::null_mut(), std::ptr::null_mut())
        };
        #[cfg(not(target_os = "android"))]
        let (window, hwnd, hdc, mut hglrc): (
            Box<dyn Window>,
            isize,
            *mut c_void,
            *mut c_void,
        ) = {
            let window = create_window(&desc).map_err(|e| format!("创建 GPU 窗口失败: {e}"))?;
            let hwnd = match window.native() {
                becf_platform::window::NativeWindowHandle::Win32 { hwnd, .. } => hwnd,
                _ => return Err("GPU 后端仅支持 Win32 窗口".to_string()),
            };
            let hdc = unsafe { becf_platform::win32::window_dc(hwnd) };
            if hdc.is_null() {
                return Err("GetDC 失败".to_string());
            }
            (window, hwnd, hdc, std::ptr::null_mut())
        };

        // 决定是否走 SSAA FBO：显式 ssaa2，或 MSAA 请求但 ARB 协商不到采样。
        let want_msaa = aa_mode.requested_samples();
        let mut actual_samples = 0u32;
        let mut depth_samples = 1u32;
        let mut note: Option<String> = None;
        let mut use_ssaa = aa_mode.is_ssaa();
        // 运行日志（P1）：适配器信息在上下文建立后落一次，供 `[runlog] render` 记录。
        let mut gl_info = String::new();

        // Android：EGL config 已在 android_egl 协商（RGBA8+DEPTH24），没有 WGL
        // ARB/MSAA 像素格式概念；本轮先关闭 MSAA/SSAA FBO，保证默认帧缓冲直显。
        #[cfg(target_os = "android")]
        {
            let _ = want_msaa;
            use_ssaa = false;
            note = Some("Android EGL 直显：本轮不启用 WGL MSAA/SSAA FBO（默认 FB）".to_string());
        }
        // 1) 先在真实 DC 上用普通 PFD 占位会导致无法再选 ARB 格式，因此先用
        //    临时 dummy 窗口/上下文装载 wglChoosePixelFormatARB。
        #[cfg(not(target_os = "android"))]
        let mut chosen_fmt: Option<i32> = None;
        #[cfg(not(target_os = "android"))]
        if want_msaa > 0 {
            match arb_choose_msaa_format(hdc, want_msaa) {
                Some((fmt, samples)) => {
                    chosen_fmt = Some(fmt);
                    actual_samples = samples;
                    depth_samples = samples;
                }
                None => {
                    note = Some(format!(
                        "WGL_ARB_pixel_format/MSAA 不可用或驱动拒绝 {want_msaa}x；按 G16 退 2× SSAA FBO"
                    ));
                    use_ssaa = true;
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        if aa_mode.is_ssaa() {
            note = Some("显式 ssaa2：2× FBO 渲染 + GPU 线性下采样".to_string());
        }

        unsafe {
            // Windows：PFD + wgl 建上下文。Android：上下文已由 android_egl 建立并
            // current，跳过整段 WGL。
            #[cfg(not(target_os = "android"))]
            {
                let mut pfd: PIXELFORMATDESCRIPTOR = std::mem::zeroed();
                pfd.n_size = std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16;
                pfd.n_version = 1;
                pfd.dw_flags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER;
                pfd.i_pixel_type = PFD_TYPE_RGBA;
                pfd.c_color_bits = 32;
                pfd.c_alpha_bits = 8;
                pfd.c_depth_bits = 24;
                pfd.c_stencil_bits = 8;
                pfd.i_layer_type = PFD_MAIN_PLANE;
                let pf = chosen_fmt.unwrap_or_else(|| ChoosePixelFormat(hdc, &pfd));
                if pf == 0 {
                    return Err("ChoosePixelFormat 失败（无可用 GL 像素格式）".to_string());
                }
                if SetPixelFormat(hdc, pf, &pfd) == 0 {
                    return Err("SetPixelFormat 失败".to_string());
                }
                hglrc = wglCreateContext(hdc);
                if hglrc.is_null() {
                    return Err("wglCreateContext 失败".to_string());
                }
                if wglMakeCurrent(hdc, hglrc) == 0 {
                    return Err("wglMakeCurrent 失败".to_string());
                }
            }
            #[cfg(target_os = "android")]
            {
                // 确保当前线程持有 EGL 上下文（构造在主线程，通常已 current）。
                if let Some(e) = crate::android_egl::current() {
                    e.make_current();
                }
            }
            let ver = gl_get_string(0x1F02); // GL_VERSION
            gl_info = format!(
                "GL_VERSION={} GL_RENDERER={} GL_VENDOR={}",
                ver,
                gl_get_string(0x1F01),
                gl_get_string(0x1F00)
            );
            log_line(&format!(
                "[gpu] GL 上下文就绪 容量{}x{} (请求{}x{}) | aa={} samples={} ssaa={} | {}",
                cap_w,
                cap_h,
                width,
                height,
                aa_mode.as_str(),
                actual_samples,
                use_ssaa,
                ver
            ));
            // 固定管线全局状态。
            glDisable(GL_CULL_FACE);
            glEnable(GL_DEPTH_TEST);
            glDepthFunc(GL_GREATER);
            glEnable(GL_BLEND);
            glBlendFunc(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
            // GLES3 移除了固定纹理环境：glEnable(GL_TEXTURE_2D)/glTexEnvi 会置
            // GL_INVALID_ENUM。纹理采样改由 android_immediate shader 的 u_use_tex
            // 控制；桌面保留原固定管线状态。
            #[cfg(not(target_os = "android"))]
            {
                glEnable(GL_TEXTURE_2D);
                glTexEnvi(GL_TEXTURE_ENV, GL_TEXTURE_ENV_MODE, GL_MODULATE as i32);
            }
            glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
            glPixelStorei(GL_PACK_ALIGNMENT, 1);
            if actual_samples > 0 {
                glEnable(GL_MULTISAMPLE);
            }
        }
        crate::gl_check!("init-fixed-state");

        // GAP-GRASS-2：草的 GLSL 实例化路径必须在当前 GL 上下文上装载。
        // 失败只记录具体缺失 API/着色器日志；游戏层每帧显式上报，禁止静默退回
        // CPU 预烘焙摆动。
        // Android：GrassRenderer::load 内部对缺失 GL 函数/着色器用了 panic 路径，
        // 本轮 EGL 直显先跳过该可选效果（None + 明确错误），不影响主光栅出帧；
        // 后续把 load 的 panic 改成 Err 后再启用。
        #[cfg(target_os = "android")]
        let (grass, grass_error): (Option<GrassRenderer>, Option<String>) = (
            None,
            Some("Android EGL：GrassRenderer 未移植（load 会 panic），本轮跳过草效果".to_string()),
        );
        #[cfg(not(target_os = "android"))]
        let (grass, grass_error) = match GrassRenderer::load() {
            Ok(renderer) => (Some(renderer), None),
            Err(err) => {
                eprintln!("[grass-gpu] 初始化失败：{err}");
                (None, Some(err))
            }
        };

        // 2) SSAA FBO（带深度附件）。失败则如实降级为无 AA，不伪造。
        let mut fbo_funcs: Option<FboFuncs> = None;
        let (mut fbo, mut fbo_color, mut fbo_depth, mut fbo_w, mut fbo_h) =
            (0u32, 0u32, 0u32, 0, 0);
        if use_ssaa {
            match load_fbo_funcs() {
                Some(funcs) => {
                    let ss = aa_mode.supersample().max(2) as i32;
                    fbo_w = width * ss;
                    fbo_h = height * ss;
                    if let Err(e) = unsafe {
                    create_ssaa_fbo(
                        &funcs,
                        fbo_w,
                        fbo_h,
                        &mut fbo,
                        &mut fbo_color,
                        &mut fbo_depth,
                    )
                } {
                        note = Some(format!("SSAA FBO 创建失败（{e}）；本次以无多重采样运行"));
                        use_ssaa = false;
                        fbo_funcs = None;
                    } else {
                        fbo_funcs = Some(funcs);
                        depth_samples = 1; // FBO 本身非 MSAA，超采样提供边缘平滑
                    }
                }
                None => {
                    note = Some(
                        "FBO 扩展不可用（GL_EXT/ARB_framebuffer_object）；无法 SSAA，本次无 AA".to_string(),
                    );
                    use_ssaa = false;
                }
            }
        }

        let active = if use_ssaa {
            AaMode::Ssaa2
        } else if actual_samples >= 8 {
            AaMode::Msaa8
        } else if actual_samples >= 4 {
            AaMode::Msaa4
        } else {
            AaMode::Off
        };
        let aa = AaActual {
            active,
            samples: actual_samples,
            depth_samples,
            ssaa: use_ssaa,
            note,
        };

        let px = (width as usize) * (height as usize);
        Ok((
            Self {
                window,
                hwnd,
                hdc,
                hglrc,
                width: cap_w,
                height: cap_h,
                cur_w: width,
                cur_h: height,
                fb_w: width,
                fb_h: height,
                textures: HashMap::new(),
                tex_filter_applied: 0,
                read: vec![0u8; px * 4],
                open: None,
                depth_write: true,
            ortho: false,
                vpos: Vec::with_capacity(4096 * 3),
                vcol: Vec::with_capacity(4096 * 4),
                vuv: Vec::with_capacity(4096 * 2),
                vcount: 0,
                drawn_v: 0,
                dbg_clip: (0.0, 0.0, 0.0, 0.0),
                zmin: f32::MAX,
                zmax: f32::MIN,
                tris: 0,
                begin_ms: 0.0,
                draw_ms: 0.0,
                read_ms: 0.0,
                prof_flush_calls: 0,
                prof_outline_tris: 0,
                prof_outline_segments: 0,
                prof_flush_v3: 0,
                prof_end_outline: 0,
                prof_batch_calls: 0,
                prof_tex_uploads: 0,
                info_line: gl_info,
                outline_cull: false,
                frames: 0,
                frame_active: false,
                failed: false,
                aa_mode,
                aa: aa.clone(),
                render_scale,
                ssaa: use_ssaa,
                fbo,
                fbo_color,
                fbo_depth,
                fbo_w,
                fbo_h,
                fbo_funcs,
                visible_hwnd: 0,
                visible_hdc: std::ptr::null_mut(),
                last_swap_ok: false,
                direct_render: false,
                hud_tex: 0,
                hud_w: 0,
                hud_h: 0,
                clear_rgba: [0.0, 0.0, 0.0, 0.0],
                last_ssaa_resolved: false,
                clears_in_frame: 0,
                grass,
                grass_error,
                #[cfg(target_os = "android")]
                android_imm: None,
                vp_sx: 1.0,
                vp_sy: 1.0,
            },
            aa,
        ))
    }

    /// G16：实际 AA 协商结果（抓帧 JSON 用）。
    pub fn aa_actual(&self) -> &AaActual {
        &self.aa
    }

    /// G16：请求档。
    pub fn aa_mode(&self) -> AaMode {
        self.aa_mode
    }

    /// G16：3D 渲染比例（≥1.0）。
    pub fn render_scale(&self) -> f32 {
        self.render_scale
    }

    /// 设置本帧视口/回读尺寸。
    ///
    /// **不重建上下文**：上下文绑定在创建时的隐藏窗口上，换尺寸只改
    /// `glViewport` 与回读区域。之前"先建新上下文再 destroy 旧的"会把刚建好
    /// 的上下文从当前线程解绑（`wglMakeCurrent(null,null)`），导致后续所有
    /// GL 调用静默失败、回读全 0 —— 就是那次黑屏的直接原因。
    fn set_frame_size(&mut self, w: i32, h: i32) {
        // 应用帧缓冲逻辑尺寸（即使被容量裁剪，目标行步长也必须用它，否则回读行会错位重复）。
        self.fb_w = w.max(1);
        self.fb_h = h.max(1);
        let cw = w.min(self.width);
        let ch = h.min(self.height);
        if w > self.width || h > self.height {
            log_line(&format!(
                "[gpu] 请求 {}x{} 超过上下文容量 {}x{}，本帧按容量裁剪（右侧/下侧保留 CPU 背景）",
                w, h, self.width, self.height
            ));
        }
        self.cur_w = cw.max(1);
        self.cur_h = ch.max(1);
        // 回读缓冲按本帧实际视口扩容（glReadPixels 写入 cur_w*cur_h*4 字节）。
        let need = (self.cur_w as usize) * (self.cur_h as usize) * 4;
        if self.read.len() < need {
            self.read.resize(need, 0);
        }
    }

    /// 视口尺寸变化后按新逻辑尺寸重建 SSAA FBO。
    ///
    /// 必须在 `wglMakeCurrent` 成功之后调用（begin 已保证）。FBO 纹理尺寸不受
    /// 隐藏窗口/默认帧缓冲容量限制（通常上限 8192/16384），故 2560×1080 的
    /// 2× 目标 5120×2160 可建。重建失败时本帧降级为非 SSAA（`self.ssaa=false`，
    /// 视口回到逻辑尺寸），绝不渲染进过小 FBO 后静默裁切。
    fn ensure_ssaa_fbo(&mut self) {
        if !self.ssaa {
            return;
        }
        let (tw, th) = ssaa_target_size(self.cur_w, self.cur_h, SSAA_FACTOR);
        if self.fbo != 0 && self.fbo_w == tw && self.fbo_h == th {
            return;
        }
        let Some(f) = self.fbo_funcs else {
            self.ssaa = false;
            self.aa.ssaa = false;
            self.aa.note = Some("SSAA FBO 扩展不可用，本帧降级为无超采样".to_string());
            log_line("[gpu] SSAA FBO 扩展缺失，降级为非 SSAA");
            return;
        };
        unsafe {
            if self.fbo_color != 0 {
                glDeleteTextures(1, &self.fbo_color);
                self.fbo_color = 0;
            }
            if self.fbo_depth != 0 {
                (f.delete_renderbuffers)(1, &self.fbo_depth);
                self.fbo_depth = 0;
            }
            if self.fbo != 0 {
                (f.delete_framebuffers)(1, &self.fbo);
                self.fbo = 0;
            }
        }
        match unsafe {
            create_ssaa_fbo(&f, tw, th, &mut self.fbo, &mut self.fbo_color, &mut self.fbo_depth)
        } {
            Ok(()) => {
                self.fbo_w = tw;
                self.fbo_h = th;
                log_line(&format!(
                    "[gpu] SSAA FBO 重建为 {tw}x{th}（逻辑 {}x{}）",
                    self.cur_w, self.cur_h
                ));
            }
            Err(e) => {
                self.ssaa = false;
                self.fbo_funcs = None;
                self.aa.ssaa = false;
                self.aa.note = Some(format!("SSAA FBO 重建失败（{e}）；本帧降级为无超采样"));
                log_line(&format!("[gpu] SSAA FBO 重建失败：{e}；本帧降级为非 SSAA"));
            }
        }
    }

    fn destroy_gl(&mut self) {
        self.flush_batch();
        unsafe {
            for (_, id) in self.textures.drain() {
                glDeleteTextures(1, &id);
            }
            if self.fbo_color != 0 {
                glDeleteTextures(1, &self.fbo_color);
                self.fbo_color = 0;
            }
            if self.hud_tex != 0 {
                glDeleteTextures(1, &self.hud_tex);
                self.hud_tex = 0;
            }
            // FBO/渲染缓冲随上下文删除一并回收（未单独装载 delete 扩展）。
            // WGL/DC 回收仅 Windows；Android EGL 上下文由 android_egl 单例管理。
            #[cfg(windows)]
            {
                wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
                if !self.hglrc.is_null() {
                    wglDeleteContext(self.hglrc);
                    self.hglrc = std::ptr::null_mut();
                }
                if !self.hdc.is_null() {
                    becf_platform::win32::release_window_dc(self.hwnd, self.hdc);
                    self.hdc = std::ptr::null_mut();
                }
                // G6.1：可见窗 DC 是 GetDC 借来的，必须单独 ReleaseDC（与隐藏窗不同 HWND）。
                if !self.visible_hdc.is_null() && self.visible_hwnd != 0 {
                    becf_platform::win32::release_window_dc(self.visible_hwnd, self.visible_hdc);
                    self.visible_hdc = std::ptr::null_mut();
                    self.visible_hwnd = 0;
                }
            }
            #[cfg(not(windows))]
            {
                self.hglrc = std::ptr::null_mut();
                self.hdc = std::ptr::null_mut();
                self.visible_hdc = std::ptr::null_mut();
                self.visible_hwnd = 0;
            }
        }
    }

    /// 提交当前顶点数组批次（一次 `glDrawArrays`，避免逐顶点 FFI）。
    fn flush_batch(&mut self) {
        if self.vcount > 0 {
            let t0 = Instant::now();
            // Android 路线 A：客户端数组/固定纹理环境在 GLES3 已移除，改走
            // android_immediate 的 VAO/VBO shader 提交（几何仍是本函数累积的
            // 关卡真实顶点）。PC 分支保持原固定管线，行为零变化。
            #[cfg(target_os = "android")]
            self.android_submit_triangles();
            #[cfg(not(target_os = "android"))]
            unsafe {
                glEnableClientState(GL_VERTEX_ARRAY);
                glEnableClientState(GL_COLOR_ARRAY);
                glVertexPointer(3, GL_FLOAT, 0, self.vpos.as_ptr() as *const c_void);
                glColorPointer(4, GL_UNSIGNED_BYTE, 0, self.vcol.as_ptr() as *const c_void);
                if let Some((tex, _)) = self.open {
                    if tex != 0 {
                        glEnable(GL_TEXTURE_2D);
                        glBindTexture(GL_TEXTURE_2D, tex as u32);
                        glEnableClientState(GL_TEXTURE_COORD_ARRAY);
                        glTexCoordPointer(2, GL_FLOAT, 0, self.vuv.as_ptr() as *const c_void);
                    } else {
                        glDisable(GL_TEXTURE_2D);
                    }
                }
                glDrawArrays(GL_TRIANGLES, 0, self.vcount);
                glDisableClientState(GL_VERTEX_ARRAY);
                glDisableClientState(GL_COLOR_ARRAY);
                glDisableClientState(GL_TEXTURE_COORD_ARRAY);
            }
            self.drawn_v += self.vcount as u64;
            self.prof_flush_calls += 1;
            if self.vcount == 3 {
                self.prof_flush_v3 += 1;
            }
            // 描边段的最后一批提交后，恢复默认（关闭正面剔除），避免污染后续主几何。
            // CULL_FACE 在 GLES3 仍合法，两平台都保留。
            if self.outline_cull {
                unsafe {
                    glDisable(GL_CULL_FACE);
                }
                self.outline_cull = false;
            }
            self.draw_ms += t0.elapsed().as_secs_f32() * 1000.0;
            self.vpos.clear();
            self.vcol.clear();
            self.vuv.clear();
            self.vcount = 0;
        }
    }

    /// Android：把当前累积的三角形批通过 GLES3 shader（VAO/VBO + u_mvp）提交。
    /// 纹理批 key 即 GL 纹理 id（见 `batch()`/`texture()`）；无纹理时不启用 UV。
    #[cfg(target_os = "android")]
    fn android_submit_triangles(&mut self) {
        let count = self.vcount;
        if count <= 0 {
            return;
        }
        if self.android_imm.is_none() {
            match crate::android_immediate::AndroidImmediate::new() {
                Ok(imm) => self.android_imm = Some(imm),
                Err(e) => {
                    becf_platform::android_log::error(&format!(
                        "[gl-shader] 三角形批提交失败（program 不可用）: {e}"
                    ));
                    return;
                }
            }
        }
        let tex = match self.open {
            Some((t, _)) if t != 0 => t as u32,
            _ => 0,
        };
        // 仅当确实累积了 UV（纹理批）时才传；否则 shader 走纯色分支。
        let uv = if tex != 0 && self.vuv.len() == (count as usize) * 2 {
            Some(self.vuv.as_slice())
        } else {
            None
        };
        // run12：每个 draw 前记录 FBO/viewport/状态（仅前 3 帧），并支持
        // `setprop debug.becf.force_draw 1` 临时关闭混合/深度/颜色掩码，验证
        // “alpha=0 被混合丢弃”或“深度测试丢弃”假设。
        #[cfg(target_os = "android")]
        if self.frames <= 2 {
            dbg_gl_state("draw");
            static FORCE_LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if android_prop("debug.becf.force_draw").as_deref() == Some("1") {
                unsafe {
                    glDisable(GL_BLEND);
                    glDisable(GL_DEPTH_TEST);
                    glDepthMask(1);
                    glColorMask(1, 1, 1, 1);
                }
                if !FORCE_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    becf_platform::android_log::info(
                        "[force-draw] debug.becf.force_draw=1：已关 BLEND/DEPTH、colorMask=all",
                    );
                }
            }
        }
        if let Some(imm) = self.android_imm.as_mut() {
            imm.draw(
                self.vpos.as_slice(),
                self.vcol.as_slice(),
                uv,
                count,
                GL_TRIANGLES,
                tex,
                [1.0, 1.0, 1.0, 1.0],
            );
        }
        crate::gl_check!("android-flush-draw");
    }

    /// 结束反向壳描边段：把累积的描边顶点一次提交，并关闭正面剔除。
    /// 描边段内所有三角共享同一状态，可合并为一次 glDrawArrays（C20 P0：
    /// 旧实现每个描边三角都 flush+开关裁剪，12.6 万三角场景每帧约 10 万次 draw call）。
    fn end_outline_pass(&mut self) {
        if !self.outline_cull {
            return;
        }
        self.prof_end_outline += 1;
        self.flush_batch();
        unsafe {
            glDisable(GL_CULL_FACE);
        }
        self.outline_cull = false;
    }

    /// 切换批次状态（纹理 / 深度写）。状态变化时先提交上一批。
    fn batch(&mut self, tex_key: usize, depth_write: bool) {
        self.prof_batch_calls += 1;
        if self.open == Some((tex_key, depth_write)) {
            return;
        }
        // 主纹理批开始前，先把尚未提交的描边段定稿（否则正面剔除会污染主几何）。
        self.end_outline_pass();
        self.flush_batch();
        unsafe {
            glDepthMask(if depth_write { 1 } else { 0 });
            // GLES3 无纹理单元 enable/disable 开关（由 shader uniform 决定采样），
            // glDisable(GL_TEXTURE_2D) 会置 INVALID_ENUM，故仅桌面保留。
            #[cfg(not(target_os = "android"))]
            if tex_key == 0 {
                glDisable(GL_TEXTURE_2D);
            }
        }
        self.open = Some((tex_key, depth_write));
        self.depth_write = depth_write;
    }

    /// `render.tex_filter` 覆盖值变了才重设已上传纹理的采样器参数（O(n纹理)，仅变更帧）。
    fn sync_tex_filter_override(&mut self) {
        let cur = crate::tex_filter_override_raw();
        if self.tex_filter_applied == cur {
            return;
        }
        self.tex_filter_applied = cur;
        let Some(linear) = crate::tex_filter_override() else {
            return; // 回到“未覆盖”：已上传纹理保持现状，新纹理按自身 filter
        };
        let filter = if linear { GL_LINEAR } else { GL_NEAREST };
        let nomip = std::env::var_os("BECF_TEX_NOMIP").is_some();
        let min_filter = if linear {
            if nomip {
                GL_LINEAR
            } else {
                GL_LINEAR_MIPMAP_LINEAR
            }
        } else {
            GL_NEAREST
        };
        unsafe {
            for id in self.textures.values() {
                glBindTexture(GL_TEXTURE_2D, *id);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, min_filter);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
            }
            glBindTexture(GL_TEXTURE_2D, 0);
        }
    }

    /// 取得（或上传）纹理的 GL 对象；返回 GL id。
    fn texture(&mut self, tex: &Texture) -> u32 {
        // `render.tex_filter` 全局覆盖变了 → 先把已上传纹理的采样器参数同步过来。
        self.sync_tex_filter_override();
        // 按纹理稳定 id 缓存：指针会因容器搬移而失效，导致每帧重复上传。
        let key = tex.id as usize;
        if let Some(id) = self.textures.get(&key) {
            return *id;
        }
        let mut id: u32 = 0;
        unsafe {
            glGenTextures(1, &mut id);
            glBindTexture(GL_TEXTURE_2D, id);
            // 有效过滤：能力面板覆盖 > 纹理自身 filter。
            let effective = tex.filter;
            let linear = crate::tex_filter_override()
                .unwrap_or(matches!(effective, FilterMode::Linear));
            let filter = if linear { GL_LINEAR } else { GL_NEAREST };
            // 大平面贴图（地面 60×60m）在掠射角下没有 mip 会严重走样：细网格
            // 线与暗色格子被欠采样成游动的黑/蓝色带（实机"地面黑纹"）。
            // 线性过滤的纹理由下面 `glGenerateMipmap` 生成 mip 链并切三线性；
            // 生成失败（旧驱动/尺寸非法）则退回单层 `GL_LINEAR`。
            let nomip = std::env::var_os("BECF_TEX_NOMIP").is_some();
            let min_filter = if !linear {
                GL_NEAREST
            } else if nomip {
                GL_LINEAR
            } else {
                GL_LINEAR_MIPMAP_LINEAR
            };
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, min_filter);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
            let wrap = match tex.wrap {
                WrapMode::Clamp => GL_CLAMP_TO_EDGE,
                WrapMode::Repeat => GL_REPEAT,
            };
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, wrap);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, wrap);
            // 无 alpha 信息的贴图按不透明上传（2026-12-12 世界可见性修复）。
            //
            // 实机：bf 模型卷的 RGBA8 贴图段 alpha 通道**几乎全 0**（BECF_GPU_TEX_DIAG=1
            // 实测 12 张 1024×1024 贴图 alpha_mean=0.0）。固定管线 GL_MODULATE 下片元
            // alpha = 顶点 alpha(255) × 贴图 alpha(0) = 0：混合后不落色，且
            // `composite_readback` 只合成 alpha≠0 的像素 → 模型已提交 27776 三角却整帧
            // 不可见（只有 CPU 天空 + 2D HUD）。
            //
            // 规则：alpha 通道非零像素占比 < 0.1% 视为"无 alpha 信息"（这种贴图在任何
            // 渲染器里都不可见，不可能是有效覆盖度），上传时 alpha 补 255。
            // 正常带覆盖度的贴图（发丝/睫毛等 cutout）不受影响。
            // 长期修法：bfpack 对无 alpha 源图写 RGB8（format=2），见
            // docs/port/编辑器升级-世界可见性与UI绑定主相机-20261212.md。
            let px = tex.rgba.len() / 4;
            let mut repaired: Option<Vec<u8>> = None;
            if px > 0 {
                let mut nonzero = 0usize;
                for i in 0..px {
                    if tex.rgba[i * 4 + 3] != 0 {
                        nonzero += 1;
                    }
                }
                if nonzero * 1000 < px {
                    let mut v = tex.rgba.clone();
                    for i in 0..px {
                        v[i * 4 + 3] = 255;
                    }
                    repaired = Some(v);
                }
            }
            let data_ptr = match &repaired {
                Some(v) => v.as_ptr(),
                None => tex.rgba.as_ptr(),
            };
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                TEX_INTERNAL_RGBA,
                tex.width as i32,
                tex.height as i32,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                data_ptr as *const c_void,
            );
            // mip 链：软件生成后逐级 glTexImage2D 上传（核心 GL 1.1 接口，
            // 不依赖 glGenerateMipmap/扩展，任何驱动都能得到完整 mip）。
            // 地面是 60×60m 一整张 512 网格贴图：没有 mip 时低头/掠射角必然出现
            // 摩尔纹与游动的黑带，只靠驱动生成 mip 在部分卡上并不可靠。
            if matches!(tex.filter, FilterMode::Linear)
                && tex.width >= 2
                && tex.height >= 2
                && std::env::var_os("BECF_TEX_NOMIP").is_none()
            {
                let src: &[u8] = match &repaired {
                    Some(v) => v.as_slice(),
                    None => tex.rgba.as_slice(),
                };
                let mut cur: Vec<u8> = src.to_vec();
                let mut w = tex.width as usize;
                let mut h = tex.height as usize;
                let mut lvl = 1i32;
                while (w > 1 || h > 1) && lvl <= 12 {
                    let nw = (w / 2).max(1);
                    let nh = (h / 2).max(1);
                    let mut dst = vec![0u8; nw * nh * 4];
                    for y in 0..nh {
                        for x in 0..nw {
                            let mut acc = [0u32; 4];
                            for dy in 0..2usize {
                                let sy = (2 * y + dy).min(h - 1);
                                for dx in 0..2usize {
                                    let sx = (2 * x + dx).min(w - 1);
                                    let o = (sy * w + sx) * 4;
                                    for c in 0..4 {
                                        acc[c] += cur[o + c] as u32;
                                    }
                                }
                            }
                            let o = (y * nw + x) * 4;
                            for c in 0..4 {
                                dst[o + c] = (acc[c] / 4) as u8;
                            }
                        }
                    }
                    glTexImage2D(
                        GL_TEXTURE_2D,
                        lvl,
                        TEX_INTERNAL_RGBA,
                        nw as i32,
                        nh as i32,
                        0,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        dst.as_ptr() as *const c_void,
                    );
                    if glGetError() != 0 {
                        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                        break;
                    }
                    cur = dst;
                    w = nw;
                    h = nh;
                    lvl += 1;
                }
                if has_aniso_ext() {
                    // 掠射角只看 mip 仍会沿长轴欠采样，各向异性过滤把采样核拉长。
                    if let Some(p) = proc_addr("glTexParameterf") {
                        let f: unsafe extern "system" fn(u32, u32, f32) = std::mem::transmute(p);
                        f(GL_TEXTURE_2D, 0x84FE, 8.0);
                        glGetError();
                    }
                }
            }
            glBindTexture(GL_TEXTURE_2D, id);
        }
        self.textures.insert(key, id);
        // 诊断（BECF_GPU_TEX_DIAG=1）：前 12 张纹理统计 alpha，确认不透明贴图是否带 alpha。
        if std::env::var_os("BECF_GPU_TEX_DIAG").is_some() && self.textures.len() <= 12 {
            let (mut amin, mut amax, mut asum) = (255u8, 0u8, 0u64);
            let px = tex.rgba.len() / 4;
            for i in 0..px {
                let a = tex.rgba[i * 4 + 3];
                amin = amin.min(a);
                amax = amax.max(a);
                asum += a as u64;
            }
            let mean = if px > 0 { asum as f64 / px as f64 } else { 0.0 };
            eprintln!(
                "[tex-diag] id={} {}x{} px={} alpha_min={} alpha_max={} alpha_mean={:.1}",
                tex.id, tex.width, tex.height, px, amin, amax, mean
            );
        }
        self.prof_tex_uploads += 1;
        id
    }

    /// 纹理内容变了（表面瓦片重烘）时清空缓存。
    pub fn invalidate_textures(&mut self) {
        self.end_outline_pass();
        self.flush_batch();
        unsafe {
            for (_, id) in self.textures.drain() {
                glDeleteTextures(1, &id);
            }
        }
    }

    /// G6.1 直显原语：把当前后缓冲交换到【可见窗口】。
    ///
    /// 绑定可见 HWND 后用可见 DC；否则回退隐藏窗 DC（仅诊断）。
    /// 主帧接线仍需 L 组 framebuffer 暴露呈现钩子 + 独立 HUD 层，见
    /// `docs/port/C-第15轮-SSAA重建与直显钩子.md`。
    pub fn swap_buffers(&self) -> bool {
        // Android：EGL surface 已在 android_egl 单例，直接 eglSwapBuffers。
        #[cfg(target_os = "android")]
        {
            let ok = crate::android_egl::current()
                .map(|e| e.swap_buffers())
                .unwrap_or(false);
            crate::gl_check!("swap");
            return ok;
        }
        #[cfg(not(target_os = "android"))]
        {
            let hdc = if !self.visible_hdc.is_null() {
                self.visible_hdc
            } else {
                self.hdc
            };
            if hdc.is_null() {
                return false;
            }
            unsafe { SwapBuffers(hdc) != 0 }
        }
    }

    /// G6.1：把已建 WGL 上下文绑定到应用【可见窗口】HWND。
    ///
    /// 步骤：取可见窗 DC → 复用隐藏 DC 上已协商的像素格式索引（MSAA/ARB 格式
    /// 必须一致，否则 wglMakeCurrent 失败）→ SetPixelFormat → wglMakeCurrent。
    /// 成功后本线程的 GL 绘制/回读都落在可见窗默认帧缓冲；`--capture` 路径不得调用。
    /// 重复绑定同一 HWND 幂等；换 HWND 时释放旧可见 DC。
    pub fn bind_visible_hwnd(&mut self, hwnd: *mut c_void) -> bool {
        // Android：EGL window surface 在创建时已绑定到 ANativeWindow，无需
        // DC/PixelFormat/wglMakeCurrent；这里幂等返回成功并记录一个非零句柄。
        #[cfg(target_os = "android")]
        {
            let _ = hwnd;
            self.visible_hwnd = 1;
            self.visible_hdc = std::ptr::null_mut();
            self.last_swap_ok = false;
            return true;
        }
        #[cfg(not(target_os = "android"))]
        {
        if hwnd.is_null() {
            return false;
        }
        let new_hwnd = hwnd as isize;
        if new_hwnd == self.visible_hwnd && !self.visible_hdc.is_null() {
            // 已绑定：仅确保上下文 current（线程可能切换）。
            return unsafe { wglMakeCurrent(self.visible_hdc, self.hglrc) != 0 };
        }
        let hdc = unsafe { becf_platform::win32::window_dc(new_hwnd) };
        if hdc.is_null() {
            log_line("[present] attach_visible_hwnd: GetDC 失败");
            return false;
        }
        // 复用隐藏 DC 的像素格式（含 WGL_ARB 多采样格式索引）。
        let pf = unsafe { GetPixelFormat(self.hdc) };
        if pf <= 0 {
            log_line("[present] attach_visible_hwnd: 隐藏 DC 无像素格式");
            unsafe { becf_platform::win32::release_window_dc(new_hwnd, hdc) };
            return false;
        }
        let mut pfd: PIXELFORMATDESCRIPTOR = unsafe { std::mem::zeroed() };
        pfd.n_size = std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16;
        let described =
            unsafe { DescribePixelFormat(hdc, pf, std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u32, &mut pfd) };
        if described == 0 {
            let err = std::io::Error::last_os_error();
            log_line(&format!(
                "[present] attach_visible_hwnd: DescribePixelFormat 失败 hwnd={new_hwnd} hdc={hdc:p} pf={pf} \
                 GetLastError={:?}（{}）",
                err.raw_os_error(),
                err
            ));
            unsafe { becf_platform::win32::release_window_dc(new_hwnd, hdc) };
            return false;
        }
        if unsafe { SetPixelFormat(hdc, pf, &pfd) } == 0 {
            log_line(&format!("[present] attach_visible_hwnd: SetPixelFormat({pf}) 失败"));
            unsafe { becf_platform::win32::release_window_dc(new_hwnd, hdc) };
            return false;
        }
        if unsafe { wglMakeCurrent(hdc, self.hglrc) } == 0 {
            log_line("[present] attach_visible_hwnd: wglMakeCurrent 到可见 DC 失败");
            unsafe { becf_platform::win32::release_window_dc(new_hwnd, hdc) };
            return false;
        }
        // 成功：释放旧可见 DC（若有），记录新绑定。
        if !self.visible_hdc.is_null() && self.visible_hwnd != 0 && self.visible_hwnd != new_hwnd {
            unsafe {
                becf_platform::win32::release_window_dc(self.visible_hwnd, self.visible_hdc);
            }
        }
        self.visible_hwnd = new_hwnd;
        self.visible_hdc = hdc;
        self.last_swap_ok = false;
        log_line(&format!("[present] GL 上下文已绑定可见 HWND={new_hwnd} pf={pf}"));
        true
        } // #[cfg(not(target_os = "android"))]
    }

    /// G6.1：切换"整帧渲染到可见窗 DC"。app 在探测 attach 成功并开启直显时置 true；
    /// 直显失败回退 CPU 路径或 `--capture` 时必须置 false，使 `begin()` 回到隐藏 DC。
    pub fn set_direct_render(&mut self, on: bool) {
        self.direct_render = on;
        if !on {
            self.last_swap_ok = false;
        }
    }

    /// 上传 HUD RGBA 层到独立纹理（左上原点）。返回是否成功。
    pub fn upload_hud_rgba(&mut self, w: u32, h: u32, rgba: &[u8]) -> bool {
        if w == 0 || h == 0 {
            return false;
        }
        let need = (w as usize) * (h as usize) * 4;
        if rgba.len() < need {
            return false;
        }
        // C2 性能：BECF_MODEL_PROF=1 时量化 HUD 纹理上传（glTexImage2D）耗时。
        let t0 = if prof_enabled() {
            Some(std::time::Instant::now())
        } else {
            None
        };
        unsafe {
            if self.hud_tex == 0 {
                glGenTextures(1, &mut self.hud_tex);
            }
            if self.hud_tex == 0 {
                return false;
            }
            glBindTexture(GL_TEXTURE_2D, self.hud_tex);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                GL_RGBA8 as i32,
                w as i32,
                h as i32,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                rgba.as_ptr() as *const c_void,
            );
        }
        if let Some(t0) = t0 {
            hud_upload_record(t0.elapsed().as_nanos() as u64);
        }
        self.hud_w = w;
        self.hud_h = h;
        true
    }

    /// 用当前 HUD 纹理在指定逻辑矩形画一个 TRIANGLE_STRIP 四边形（y 向下）。
    ///
    /// 固定管线：关闭深度写、启用混合，UV 左上=(0,0)。几何由纯函数
    /// [`hud_quad_clip`] 给出。未真机验证（待 L 独立 HUD 层 + B 绘制接入）。
    pub fn draw_hud_quad_gl(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        screen_w: f32,
        screen_h: f32,
    ) -> bool {
        if self.hud_tex == 0 || w <= 0.0 || h <= 0.0 || screen_w <= 0.0 || screen_h <= 0.0 {
            return false;
        }
        let (pos, uv) = hud_quad_clip(x, y, w, h, screen_w, screen_h);
        let selftest = std::env::var_os("BECF_HUD_SELFTEST").is_some();
        unsafe {
            self.flush_batch();
            while glGetError() != 0 {}
            glDisable(GL_DEPTH_TEST);
            glDepthMask(0);
            glDisable(GL_CULL_FACE);
            // GL_LIGHTING/GL_FOG 在 GLES3 已移除（固定功能），android 不调用。
            #[cfg(not(target_os = "android"))]
            {
                glDisable(GL_LIGHTING);
                glDisable(GL_FOG);
            }
            glEnable(GL_BLEND);
            glBlendFunc(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
            // Android：HUD 走 GLES3 shader（4 顶点颜色 + UV + 纹理 uniform）。
            // 几何是 hud_quad_clip 输出的像素坐标，复用 begin 写入的正交 MVP。
            #[cfg(target_os = "android")]
            {
                let col: [u8; 16] = if selftest {
                    [255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255]
                } else {
                    [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]
                };
                if self.android_imm.is_none() {
                    match crate::android_immediate::AndroidImmediate::new() {
                        Ok(imm) => self.android_imm = Some(imm),
                        Err(e) => becf_platform::android_log::error(&format!(
                            "[gl-shader] HUD 提交失败: {e}"
                        )),
                    }
                }
                if let Some(imm) = self.android_imm.as_mut() {
                    imm.draw(
                        pos.as_slice(),
                        &col,
                        Some(uv.as_slice()),
                        4,
                        GL_TRIANGLE_STRIP,
                        if selftest { 0 } else { self.hud_tex },
                        [1.0, 1.0, 1.0, 1.0],
                    );
                }
                crate::gl_check!("android-hud-draw");
            }
            // 桌面：固定管线纹理片元 = current color × 纹理。
            #[cfg(not(target_os = "android"))]
            {
                glColor4f(1.0, 1.0, 1.0, 1.0);
                if selftest {
                    glDisable(GL_TEXTURE_2D);
                    glColor4f(1.0, 0.0, 0.0, 1.0);
                } else {
                    glEnable(GL_TEXTURE_2D);
                    glTexEnvi(GL_TEXTURE_ENV, GL_TEXTURE_ENV_MODE, GL_MODULATE as i32);
                    glBindTexture(GL_TEXTURE_2D, self.hud_tex);
                }
                glEnableClientState(GL_VERTEX_ARRAY);
                glEnableClientState(GL_TEXTURE_COORD_ARRAY);
                glVertexPointer(3, GL_FLOAT, 0, pos.as_ptr() as *const c_void);
                glTexCoordPointer(2, GL_FLOAT, 0, uv.as_ptr() as *const c_void);
                glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
                let err = glGetError();
                if err != 0 && std::env::var_os("BECF_PRESENT_LOG").is_some() {
                    eprintln!("[present] HUD quad glErr=0x{err:04X} selftest={selftest}");
                }
                glDisableClientState(GL_VERTEX_ARRAY);
                glDisableClientState(GL_TEXTURE_COORD_ARRAY);
            }
            glDepthMask(1);
            glEnable(GL_DEPTH_TEST);
        }
        true
    }
}

/// HUD 层纹理四边形几何契约（纯函数，不触碰 GL 状态）。
///
/// 输入逻辑像素矩形（左上原点、y 向下）与屏幕逻辑尺寸；输出 TRIANGLE_STRIP 的
/// 4 个顶点位置（xyz，共 12 f32）与对应 UV（共 8 f32，左上=(0,0)、右下=(1,1)）。
/// 纹理上传时需自行把 CPU 顶行翻转到 GL 底行（或等价翻转 UV），否则 HUD 上下颠倒。
///
/// 这是“只上传 HUD 层、作为纹理四边形叠加”的几何部分；字体图集上传与 HUD 绘制
/// 改道仍需 B 组（hud_ui/game UI 段）与 L 组（独立 HUD 缓冲/合成）配合。
/// HUD 层纹理四边形几何契约（纯函数，不触碰 GL 状态）。
///
/// 输入逻辑像素矩形（左上原点、y 向下）与屏幕逻辑尺寸；输出 TRIANGLE_STRIP 的
/// 4 个顶点位置（xyz，共 12 f32）与对应 UV（共 8 f32，左上=(0,0)、右下=(1,1)）。
///
/// C18 真机修正：`begin()` 已设置 `glOrtho(0,w,h,0,8,-8)` 的**像素**正交投影
/// （y 向下），因此这里必须直接输出像素坐标；早期版本输出 NDC(-1..1)，会被
/// ortho 二次变换到左上角外，导致直显时 HUD 完全不可见（capture 回贴正常）。
/// 纹理上传按顶行在前（UV 左上=(0,0)），无需垂直翻转；若真机上下颠倒再改上传。
/// C19 验收专用：`BECF_DISABLE_ADDITIVE=1` 时关闭全部加法混合三角
/// （`tri_flat3_add`/`tri_uv3_add`），用于同机位 on/off 量化编码空间加法贡献。
/// 进程内只读一次环境变量（OnceLock），避免热路径每三角查 env。默认 false。
fn additive_disabled() -> bool {
    static DISABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLE.get_or_init(|| std::env::var_os("BECF_DISABLE_ADDITIVE").is_some())
}

/// C20 P0：模型绘制剖析开关（BECF_MODEL_PROF=1）。默认关闭，热路径零额外开销。
fn prof_enabled() -> bool {
    static PROF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PROF.get_or_init(|| {
        std::env::var("BECF_MODEL_PROF")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

/// 累计 HUD 纹理上传耗时，每 60 次输出一次均值（仅 `BECF_MODEL_PROF=1` 时调用）。
fn hud_upload_record(ns: u64) {
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static SUM_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let c = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let s = SUM_NS.fetch_add(ns, std::sync::atomic::Ordering::Relaxed) + ns;
    if c % 60 == 0 {
        eprintln!(
            "[hudupload] calls={} avg_ms={:.3}",
            c,
            s as f64 / c as f64 / 1e6
        );
    }
}

pub fn hud_quad_clip(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    screen_w: f32,
    screen_h: f32,
) -> ([f32; 12], [f32; 8]) {
    let _ = (screen_w, screen_h);
    // TRIANGLE_STRIP 顺序：左上、右上、左下、右下（像素坐标，y 向下）。
    let pos = [
        x, y, 0.0, x + w, y, 0.0, x, y + h, 0.0, x + w, y + h, 0.0,
    ];
    let uv = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
    (pos, uv)
}

/// 把 GL 回读 RGBA（w×h，第 0 行是窗口底边）按 alpha 合成进 CPU u32 帧缓冲。
///
/// `dst` 顶行在前、行步长为 `dst_w`（应用帧缓冲宽，可能大于回读宽 w）。
/// 仅覆盖 alpha!=0 的像素；alpha=0 保留 CPU 已画好的 2D/背景。越界安全跳过。
/// 返回实际写入的像素数。
fn composite_readback(
    read: &[u8],
    w: usize,
    h: usize,
    dst: &mut [u32],
    dst_w: usize,
    dst_h: usize,
) -> usize {
    if w == 0 || h == 0 || dst_w == 0 || dst_h == 0 {
        return 0;
    }
    let mut written = 0usize;
    for y in 0..h {
        // GL 底行 → CPU 顶行。
        let dst_row = (h - 1 - y) * dst_w;
        let src_row = y * w;
        for x in 0..w {
            let si = (src_row + x) * 4;
            if si + 3 >= read.len() {
                break;
            }
            if read[si + 3] == 0 {
                continue; // 无 3D 覆盖：保留 CPU 背景。
            }
            let di = dst_row + x;
            if di >= dst.len() || di >= dst_w * dst_h {
                break;
            }
            let r = read[si] as u32;
            let g = read[si + 1] as u32;
            let b = read[si + 2] as u32;
            dst[di] = (r << 16) | (g << 8) | b;
            written += 1;
        }
    }
    written
}

/// 直显帧清屏色兜底（纯函数，便于无 GL 上下文单测）。
///
/// 直显（可见窗 swap）最终帧驻留显存、不回读，清屏 alpha 必须为 1：否则未被
/// HUD 四边形覆盖的区域以透明黑进入 DWM alpha 合成，表现为随帧闪烁。编辑器
/// GPU-chrome 路径整帧不调 `Framebuffer::clear`（中心视口要留透明给 3D），
/// 传入的可能仍是初始透明黑；RGB 全 0 时兜底场景底色 `0x0B0D10`（与 engine
/// `BG_DEEP` 一致；framebuffer.clear 的兜底是 `0x101826`，仅在 c 的 RGB=0
/// 且走 clear 时使用）。非直显（capture/CPU 回读）保持调用方给定的透明黑，
/// 供 CPU 天空/地面底图按 alpha 合成。
fn effective_clear_color(direct_render: bool, rgba: [f32; 4]) -> [f32; 4] {
    if !direct_render {
        return rgba;
    }
    let [r, g, b, a] = rgba;
    let alpha = a.max(1.0);
    let (r, g, b) = if r == 0.0 && g == 0.0 && b == 0.0 {
        (
            0x0B as f32 / 255.0,
            0x0D as f32 / 255.0,
            0x10 as f32 / 255.0,
        )
    } else {
        (r, g, b)
    };
    [r, g, b, alpha]
}

/// SSAA2 超采样倍数（与 VK `SSAA_FACTOR`、`AaMode::Ssaa2` 一致）。
const SSAA_FACTOR: i32 = 2;

/// SSAA 渲染目标尺寸：逻辑尺寸 × factor（下限 1）。纯函数，便于无设备单测。
fn ssaa_target_size(logical_w: i32, logical_h: i32, factor: i32) -> (i32, i32) {
    let f = factor.max(1);
    (logical_w.max(1) * f, logical_h.max(1) * f)
}

/// 逻辑视口变化后，现有 SSAA FBO 是否需要按新尺寸重建。
///
/// 仅在 `ssaa=true` 时判定；`fbo_w/fbo_h` 是当前 FBO 的物理（超采样）尺寸。
/// 初始 1920×1080 建的是 3840×2160，拖到 2560×1080 时需要 5120×2160，
/// 不重建会让视口超出 FBO、画面被裁/回读错位（C14 超宽同类问题）。
fn ssaa_fbo_needs_rebuild(
    cur_w: i32,
    cur_h: i32,
    fbo_w: i32,
    fbo_h: i32,
    ssaa: bool,
    factor: i32,
) -> bool {
    if !ssaa {
        return false;
    }
    let (tw, th) = ssaa_target_size(cur_w, cur_h, factor);
    fbo_w != tw || fbo_h != th
}

/// SSAA 直显/回读共用：把 2× FBO 线性 blit 到默认帧缓冲。
///
/// 关键：`glBlitFramebuffer` 从 **READ_FRAMEBUFFER** 取源、写入
/// **DRAW_FRAMEBUFFER**；若只 `glBindFramebuffer(GL_FRAMEBUFFER, 0)`，读/写
/// 同时切到默认 FB，等于从空默认 FB 自拷贝，随后 `glReadPixels` 只读到清屏
/// 底色（C16 ssaa2 空场景根因）。blit 后把 READ/DRAW 都切回 0，保证后续
/// glReadPixels / HUD 四边形 / SwapBuffers 作用在默认帧缓冲。
/// 非 SSAA、FBO 缺失或 FBO 函数未加载时为空操作。
fn resolve_ssaa_to_default(
    ssaa: bool,
    fbo: u32,
    fbo_funcs: Option<FboFuncs>,
    w: i32,
    h: i32,
) {
    if !ssaa || fbo == 0 {
        return;
    }
    let Some(f) = fbo_funcs else {
        return;
    };
    unsafe {
        (f.bind_framebuffer)(GL_READ_FRAMEBUFFER, fbo);
        (f.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, 0);
        glViewport(0, 0, w, h);
        (f.blit_framebuffer)(
            0,
            0,
            w * SSAA_FACTOR,
            h * SSAA_FACTOR,
            0,
            0,
            w,
            h,
            GL_COLOR_BUFFER_BIT,
            GL_LINEAR as u32,
        );
        let blit_err = glGetError();
        if blit_err != 0 {
            log_line(&format!(
                "[gpu] SSAA blit 失败 glErr=0x{blit_err:04X}（源 FBO={fbo} {}x{}）",
                w * SSAA_FACTOR,
                h * SSAA_FACTOR
            ));
        }
        // 切回默认 FB，避免后续 glReadPixels / HUD / swap 仍读 2× 源 FBO。
        (f.bind_framebuffer)(GL_READ_FRAMEBUFFER, 0);
        (f.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, 0);
    }

}

    /// 把 GL 上下文重新绑到本 raster 的 DC（`begin()` 同口径：直显且可见 DC 有效用
    /// 可见窗 DC，否则用隐藏 DC）。供 `end_frame` 等「可能在别的 GL 上下文被
    /// make_current 之后」调用的入口自愈：GPU 场景通道（ocean / SceneGl）有自己的
    /// WGL 上下文，画完不负责切回；若不重绑，后续 glReadPixels 会读错上下文/FBO
    /// （2026-12-16 海岸场景正式包实测：整帧黑 + gl_err=0x0502）。
    fn bind_own_context(r: &mut GlFixedRaster) -> bool {
        if r.failed {
            return false;
        }
        #[cfg(target_os = "android")]
        {
            if let Some(e) = crate::android_egl::current() {
                e.make_current();
            }
            true
        }
        #[cfg(not(target_os = "android"))]
        {
            let use_visible = should_use_visible_dc(r.direct_render, !r.visible_hdc.is_null());
            let frame_dc = if use_visible { r.visible_hdc } else { r.hdc };
            if unsafe { wglMakeCurrent(frame_dc, r.hglrc) } == 0 {
                log_line("[gpu] end_frame: wglMakeCurrent 失败，本帧禁用 GPU 路径");
                r.failed = true;
                return false;
            }
            true
        }
    }

/// 帧尾动作决策（纯函数，便于无 GL 上下文单测）。
///
/// * `resolve_ssaa`：是否需要把 2× FBO blit 到默认 FB（SSAA 且 FBO 有效）。
/// * `readback`/`composite`：是否 glReadPixels 并合成进 CPU 像素。
///   直显（`direct=true`）时两者都为 false；非直显保持 C16 前的回读行为。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FinishPlan {
    flush: bool,
    resolve_ssaa: bool,
    readback: bool,
    composite: bool,
}

fn plan_frame_finish(ssaa: bool, fbo_nonzero: bool, direct: bool) -> FinishPlan {
    FinishPlan {
        flush: true,
        resolve_ssaa: ssaa && fbo_nonzero,
        readback: !direct,
        composite: !direct,
    }
}

/// `begin()` 每帧应把 GL 上下文绑到哪个 DC：仅当直显开关打开且可见 DC 有效时
/// 用可见窗 DC；否则（含 `--capture`、回退 CPU、attach 失败）用隐藏 DC 离屏回读。
fn should_use_visible_dc(direct_render: bool, visible_dc_valid: bool) -> bool {
    direct_render && visible_dc_valid
}

impl GpuRaster for GlFixedRaster {
    fn name(&self) -> &str {
        "gpu-gl"
    }

    fn kind(&self) -> &'static str {
        "gl"
    }

    /// 运行日志：本帧实际 glDrawArrays 次数（含每批与描边批；每次帧首清零）。
    fn frame_draw_calls(&self) -> u64 {
        self.prof_flush_calls
    }

    /// 运行日志：本帧提交的三角形数（帧首清零，present 时仍为当前帧值）。
    fn frame_triangles(&self) -> u64 {
        self.tris
    }

    /// 运行日志：适配器信息（GL_VERSION / GL_RENDERER / GL_VENDOR）。
    fn info_line(&self) -> Option<&str> {
        (!self.info_line.is_empty()).then_some(self.info_line.as_str())
    }

    // ---- G6.1 可见窗口直显 / HUD 层（默认实现之外的 GL 真机能力）----

    fn attach_visible_hwnd(&mut self, hwnd: *mut c_void) -> bool {
        self.bind_visible_hwnd(hwnd)
    }

    fn set_direct_render(&mut self, on: bool) {
        self.set_direct_render(on);
    }

    fn set_clear_color(&mut self, rgba: u32) {
        self.clear_rgba = [
            ((rgba >> 16) & 0xFF) as f32 / 255.0,
            ((rgba >> 8) & 0xFF) as f32 / 255.0,
            (rgba & 0xFF) as f32 / 255.0,
            ((rgba >> 24) & 0xFF) as f32 / 255.0,
        ];
    }

    fn aa_resolve_mode(&self) -> &'static str {
        if self.ssaa && self.fbo != 0 {
            "ssaa2"
        } else if self.aa.samples >= 8 {
            "msaa8"
        } else if self.aa.samples >= 4 {
            "msaa4"
        } else {
            "off"
        }
    }

    fn last_frame_ssaa_resolved(&self) -> bool {
        self.last_ssaa_resolved
    }

    fn swap_present(&mut self) -> bool {
        let ok = self.swap_buffers();
        self.last_swap_ok = ok;
        ok
    }

    fn upload_hud_layer(&mut self, width: u32, height: u32, rgba: &[u8]) -> bool {
        self.upload_hud_rgba(width, height, rgba)
    }

    fn draw_hud_quad(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        screen_w: f32,
        screen_h: f32,
    ) -> bool {
        self.draw_hud_quad_gl(x, y, w, h, screen_w, screen_h)
    }

    /// Android 方案 2（仅 android）：把 softbuffer 回读 + CPU 合成后的最终帧上传到
    /// 默认 FB 并等比 letterbox 上屏。几何本身仍由 GPU shader 绘制（见
    /// `android_submit_triangles`），这里只是帧末上屏拷贝，不做 CPU 光栅化。
    #[cfg(target_os = "android")]
    fn present_upload_frame(&mut self, width: u32, height: u32, rgba: &[u8]) -> bool {
        let need = (width as usize) * (height as usize) * 4;
        if width == 0 || height == 0 || rgba.len() < need {
            return false;
        }
        let (sw, sh) = crate::android_egl::current()
            .map(|e| (e.width, e.height))
            .unwrap_or((0, 0));
        // 等比 letterbox：逻辑 16:9 居中到真实 surface，两侧/上下留黑边，避免横向拉伸。
        let (vw, vh, ox, oy) = if sw > 0 && sh > 0 {
            let scale = (sw as f32 / width as f32).min(sh as f32 / height as f32);
            let dw = (width as f32 * scale).round() as i32;
            let dh = (height as f32 * scale).round() as i32;
            (dw, dh, (sw - dw) / 2, (sh - dh) / 2)
        } else {
            (width as i32, height as i32, 0, 0)
        };
        crate::android_gl_diag::set_letterbox(
            sw.max(0) as u32,
            sh.max(0) as u32,
            vw.max(0) as u32,
            vh.max(0) as u32,
        );
        unsafe {
            // ssaa=false 时本就绑定默认 FB；显式绑 0 兜底，避免残留离屏 FBO。
            if let Some(f) = self.fbo_funcs {
                (f.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            }
            glDisable(GL_SCISSOR_TEST);
            glViewport(ox, oy, vw, vh);
            glClearColor(0.0, 0.0, 0.0, 1.0);
            glClear(GL_COLOR_BUFFER_BIT);

            let uploaded = self.upload_hud_rgba(width, height, rgba);
            if uploaded {
                // 复用 HUD 全屏 quad（android 走 GLES3 shader + 纹理）。MVP 仍是本帧
                // begin 写入的逻辑正交矩阵，quad 覆盖整个逻辑帧，viewport 负责 letterbox。
                self.draw_hud_quad_gl(
                    0.0,
                    0.0,
                    width as f32,
                    height as f32,
                    width as f32,
                    height as f32,
                );
            }
            crate::gl_check!("android-present-blit");
            if self.frames <= 3 || self.frames % 120 == 0 {
                becf_platform::android_log::info(&format!(
                    "[present-blit] frame={} logical={}x{} surface={}x{} viewport=({},{},{},{}) upload={}",
                    self.frames, width, height, sw, sh, ox, oy, vw, vh, uploaded
                ));
            }
            uploaded
        }
    }

    fn direct_present_active(&self) -> bool {
        self.last_swap_ok
    }

    fn as_any(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn new_frame(&mut self) {
        self.frame_active = false;
        self.clears_in_frame = 0;
        self.begin_ms = 0.0;
        self.draw_ms = 0.0;
        self.read_ms = 0.0;
        self.prof_flush_calls = 0;
        self.prof_outline_tris = 0;
        self.prof_outline_segments = 0;
        self.prof_flush_v3 = 0;
        self.prof_end_outline = 0;
        self.prof_batch_calls = 0;
        // 纹理上传是累计量，不在每帧清零。
    }

    /// 正交/透视切换：只影响深度构造（见各 `to_screen` 里的 `ortho` 分支）。
    fn set_ortho_projection(&mut self, on: bool) {
        self.ortho = on;
    }

    /// 深度测试开关：2D 精灵段关掉（画序即层级，见 `GpuRaster::set_depth_test`）。
    fn set_depth_test(&mut self, on: bool) {
        unsafe {
            if on {
                glEnable(GL_DEPTH_TEST);
            } else {
                glDisable(GL_DEPTH_TEST);
            }
        }
    }

    fn begin(&mut self, width: i32, height: i32, pixels: &[u32], clip: (f32, f32, f32, f32)) {
        if self.failed {
            return;
        }
        self.set_frame_size(width, height);
        unsafe {
            // 渲染线程可能与建上下文的线程不同：每帧显式绑定。
            // G6.1 直显：整帧必须画在【可见窗 DC】的默认 FB 上，帧末 SwapBuffers
            // 才有内容；若仍绑隐藏 DC，绘制全进隐藏窗后缓冲，可见窗 swap 出黑屏
            // （C17 真机：attach/swap 均成功但截屏全黑的根因）。
            // Android：EGL 上下文在主线程持续 current，没有 DC/wglMakeCurrent；
            // 若渲染线程切换，这里幂等 makeCurrent 一次。
            #[cfg(target_os = "android")]
            {
                if let Some(e) = crate::android_egl::current() {
                    e.make_current();
                }
            }
            #[cfg(not(target_os = "android"))]
            {
                let use_visible =
                    should_use_visible_dc(self.direct_render, !self.visible_hdc.is_null());
                let frame_dc = if use_visible {
                    self.visible_hdc
                } else {
                    self.hdc
                };

                if wglMakeCurrent(frame_dc, self.hglrc) == 0 {
                    log_line("[gpu] wglMakeCurrent 失败，本帧禁用 GPU 路径");
                    self.failed = true;
                    return;
                }
            }
        }
        // 上下文已 current：视口/逻辑尺寸变化时先按新尺寸重建 SSAA FBO。
        self.ensure_ssaa_fbo();
        let t0 = Instant::now();
        let (w, h) = (self.cur_w, self.cur_h);
        // G16 SSAA：逻辑坐标仍为 w/h（正交投影不变），实际视口与裁剪按 2× 设备像素。
        let ss = if self.ssaa { SSAA_FACTOR } else { 1 };
        let (mut vw, mut vh) = (w * ss, h * ss);
        // Android 视口策略（方案2）：渲染与 glReadPixels 回读都保持引擎逻辑分辨率
        // （如 1280x720），viewport/scissor 不拉伸到真实 EGL surface——否则 end_frame
        // 按 w×h 回读只会截到 surface 左下角。最终上屏由 present_upload_frame 把合成帧
        // 等比 letterbox 到 surface（3048x1440），黑边由该函数清黑。CPU 投影与正交 MVP
        // 始终在逻辑像素空间，不受 surface 尺寸影响。
        #[cfg(target_os = "android")]
        {
            self.vp_sx = 1.0;
            self.vp_sy = 1.0;
            if let Some(e) = crate::android_egl::current() {
                let (sw, sh) = (e.width, e.height);
                if sw > 0 && sh > 0 && self.frames <= 2 {
                    let scale = (sw as f32 / w.max(1) as f32)
                        .min(sh as f32 / h.max(1) as f32);
                    let dw = (w as f32 * scale).round() as i32;
                    let dh = (h as f32 * scale).round() as i32;
                    becf_platform::android_log::info(&format!(
                        "[viewport] 渲染/回读保持逻辑 {w}x{h}；EGL surface {sw}x{sh}；present 等比 letterbox 到 {dw}x{dh}（黑边，不拉伸）"
                    ));
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        {
            self.vp_sx = ss as f32;
            self.vp_sy = ss as f32;
        }
        let (sx, sy) = (self.vp_sx, self.vp_sy);
        if self.frame_active {
            // 同一游戏帧内的中间 flush 之后继续追加三角形（如世界批→模型批）。
            // end_frame 末尾一定会 glDisable(SCISSOR)；如果这里不恢复，模型批会
            // 从中心视口溢出画到编辑器面板上（2026-12-10 实机：人物踩面板）。
            // SSAA 还要恢复 2× FBO 和视口；非 SSAA 只恢复 scissor。
            unsafe {
                if self.ssaa {
                    if let Some(f) = self.fbo_funcs {
                        if self.fbo != 0 {
                            (f.bind_framebuffer)(GL_FRAMEBUFFER, self.fbo);
                        }
                    }
                    glViewport(0, 0, vw, vh);
                }
                if clip.2 > clip.0 && clip.3 > clip.1 {
                    let x0 = clip.0.max(0.0).round() as i32;
                    let y0 = clip.1.max(0.0).round() as i32;
                    let x1 = clip.2.min(w as f32).round() as i32;
                    let y1 = clip.3.min(h as f32).round() as i32;
                    if x1 > x0 && y1 > y0 {
                        let scx0 = (x0 as f32 * sx).round() as i32;
                        let scy0 = ((h - y1) as f32 * sy).round() as i32;
                        let scw = ((x1 - x0) as f32 * sx).round() as i32;
                        let sch = ((y1 - y0) as f32 * sy).round() as i32;
                        glScissor(scx0, scy0, scw, sch);
                        glEnable(GL_SCISSOR_TEST);
                    } else {
                        glDisable(GL_SCISSOR_TEST);
                    }
                } else {
                    glDisable(GL_SCISSOR_TEST);
                }
            }
            return;
        }
        self.frame_active = true;
        self.tris = 0;
        self.drawn_v = 0;
        self.dbg_clip = clip;
        self.zmin = f32::MAX;
        self.zmax = f32::MIN;
        self.last_ssaa_resolved = false;
        // 清屏色由 Framebuffer::clear 经 set_clear_color 下发：
        // - 直显：不透明场景底色（如 0x101826），CPU 背景矩形在直显下被跳过，
        //   必须由 GPU 清屏承担，否则透明黑经 DWM alpha 合成会闪；
        // - 回读：透明黑，CPU 天空/地面底图在 glReadPixels 后按 alpha 合成保留。
        let _ = pixels;
        // 直显会话清屏 alpha 必须为 255：编辑器 GPU-chrome 路径整帧不调
        // Framebuffer::clear（中心视口要留透明给 3D），clear_rgba 可能仍是初始
        // 透明黑；若直接上屏，未被 HUD 四边形覆盖的区域会以透明黑进入 DWM 合成，
        // 表现为随帧闪烁。RGB 全 0 时兜底场景底色（与 framebuffer.clear 一致）。
        let [cr, cg, cb, ca] = effective_clear_color(self.direct_render, self.clear_rgba);
        unsafe {
            if self.ssaa {
                if let Some(f) = self.fbo_funcs {
                    (f.bind_framebuffer)(GL_FRAMEBUFFER, self.fbo);
                }
            }
            glViewport(0, 0, vw, vh);
            glDisable(GL_SCISSOR_TEST);
            glDepthMask(1);
            glClearColor(cr, cg, cb, ca);
            // Android/GLES：`glClearDepth` 是桌面符号，Android 产物里只有空桩，
            // 调了等于没清；深度缓冲保持 1.0 时 `GL_GREATER` 会把所有几何判掉，
            // 表现就是"只看到清屏色、几何全不见"的黑屏。必须走 `glClearDepthf`。
            #[cfg(target_os = "android")]
            glClearDepthf(0.0);
            #[cfg(not(target_os = "android"))]
            glClearDepth(0.0);
            glClear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
            self.clears_in_frame += 1;
            // run12 取证：clear 后立刻查 FBO/状态并读中心点，确认 clear 作用在
            // 与后续 draw/readback 相同的目标上（softbuffer 下 clear 为透明黑）。
            #[cfg(target_os = "android")]
            if self.frames <= 2 {
                dbg_gl_state("begin-clear");
                let mut px = [0u8; 4];
                glReadPixels(
                    (w / 2) as i32,
                    (h / 2) as i32,
                    1,
                    1,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    px.as_mut_ptr() as *mut c_void,
                );
                becf_platform::android_log::info(&format!(
                    "[clear-px] frame={} center=({},{}) rgba={:?}",
                    self.frames,
                    w / 2,
                    h / 2,
                    px
                ));
            }
            // Android GLES3：无矩阵栈，CPU 已把顶点投影到像素坐标，只把同一
            // 正交矩阵写入 shader 的 u_mvp（与桌面 glOrtho 参数逐值一致）。
            #[cfg(target_os = "android")]
            {
                if self.android_imm.is_none() {
                    match crate::android_immediate::AndroidImmediate::new() {
                        Ok(imm) => self.android_imm = Some(imm),
                        Err(e) => becf_platform::android_log::error(&format!(
                            "[gl-shader] 初始化失败，本帧几何无法上屏: {e}"
                        )),
                    }
                }
                if let Some(imm) = self.android_imm.as_mut() {
                    imm.set_ortho(w as f32, h as f32);
                }
            }
            #[cfg(not(target_os = "android"))]
            {
                glMatrixMode(GL_PROJECTION);
                glLoadIdentity();
                glOrtho(0.0, w as f64, h as f64, 0.0, 8.0, -8.0);
                glMatrixMode(GL_MODELVIEW);
                glLoadIdentity();
                glDisable(GL_TEXTURE_2D);
            }
            glEnable(GL_DEPTH_TEST);
            glDepthFunc(GL_GREATER);
            glDepthMask(1);
            if std::env::var_os("BECF_GPU_NODEPTH").is_some() {
                glDisable(GL_DEPTH_TEST);
            }
            // 裁剪矩形（CPU 的 clip 是像素矩形，可负可超界）。
            if clip.2 > clip.0 && clip.3 > clip.1 {
                let x0 = clip.0.max(0.0).round() as i32;
                let y0 = clip.1.max(0.0).round() as i32;
                let x1 = clip.2.min(w as f32).round() as i32;
                let y1 = clip.3.min(h as f32).round() as i32;
                if x1 > x0 && y1 > y0 {
                    // GL 的 scissor 原点在左下：把 y 向下矩形翻成 y 向上；
                    // PC 乘 SSAA 倍数，Android 乘 surface/逻辑缩放（见 vp_sx/sy）。
                    let scx0 = (x0 as f32 * sx).round() as i32;
                    let scy0 = ((h - y1) as f32 * sy).round() as i32;
                    let scw = ((x1 - x0) as f32 * sx).round() as i32;
                    let sch = ((y1 - y0) as f32 * sy).round() as i32;
                    glScissor(scx0, scy0, scw, sch);
                    glEnable(GL_SCISSOR_TEST);
                }
            }
        }
        crate::gl_check!("begin-clear-matrix");
        self.begin_ms = t0.elapsed().as_secs_f32() * 1000.0;
        // 自检：画一个满屏红三角，用来区分“管线没出图”和“几何没进来”。
        if std::env::var_os("BECF_GPU_SELFTEST").is_some() {
            self.open = None;
            self.batch(0, true);
            self.vpos.extend_from_slice(&[
                0.0, 0.0, 0.5, w as f32, 0.0, 0.5, 0.0, h as f32, 0.5,
            ]);
            self.vcol.extend_from_slice(&[255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255]);
            self.vcount += 3;
            self.flush_batch();
            log_line(&format!("[gpu] 自检三角已提交 glErr={}", unsafe { glGetError() }));
        }
    }

    fn tri_flat3(
        &mut self,
        a: [f32; 4],
        b: [f32; 4],
        c: [f32; 4],
        c0: u32,
        c1: u32,
        c2: u32,
    ) {
        if self.failed {
            return;
        }
        // 近平面裁剪（M-F）：不再"任一顶点 w<eps 整颗丢"。20×20 地面两大三角在相机
        // 站上去时必有顶点落到背后，整颗丢会让地面整块消失；这里按 w>=eps 裁成 1~2 个
        // 三角形，属性沿边插值（顶点级运算，非逐像素）。
        let va = ClipVtx::new(a, [0.0, 0.0], col_f(c0));
        let vb = ClipVtx::new(b, [0.0, 0.0], col_f(c1));
        let vc = ClipVtx::new(c, [0.0, 0.0], col_f(c2));
        let clipped = crate::clip::clip_near([va, vb, vc]);
        if clipped.is_empty() {
            return;
        }
        let (w, h) = (self.cur_w as f32, self.cur_h as f32);
        let ortho = self.ortho;
        let to_screen = |p: [f32; 4]| -> [f32; 3] {
            let iw = 1.0 / p[3];
            // 深度：透视/正交统一用裁剪 z（近→1，远→0）。旧透视分支的
            // `1/w` 在 1 米内 >1 会被 GPU 裁掉，见 `screen_depth` 注释。
            let z = screen_depth(p, ortho);
            [
                (p[0] * iw * 0.5 + 0.5) * w,
                (1.0 - (p[1] * iw * 0.5 + 0.5)) * h,
                z,
            ]
        };
        self.batch(0, true);
        for t in clipped.iter() {
            let sa = to_screen(t[0].pos);
            let sb = to_screen(t[1].pos);
            let sc = to_screen(t[2].pos);
            #[cfg(target_os = "android")]
            dbg_first_tri("flat", self.frames, self.tris, self.cur_w, self.cur_h, sa, sb, sc);
            for (p, col) in [(sa, col_u(t[0].col)), (sb, col_u(t[1].col)), (sc, col_u(t[2].col))] {
                self.vpos.extend_from_slice(&[p[0], p[1], p[2]]);
                self.vcol.extend_from_slice(&[
                    ((col >> 16) & 0xFF) as u8,
                    ((col >> 8) & 0xFF) as u8,
                    (col & 0xFF) as u8,
                    255,
                ]);
            }
            self.vcount += 3;
            self.zmin = self.zmin.min(sa[2]).min(sb[2]).min(sc[2]);
            self.zmax = self.zmax.max(sa[2]).max(sb[2]).max(sc[2]);
            self.tris += 1;
        }
    }

    fn tri_uv(
        &mut self,
        a: [f32; 4],
        b: [f32; 4],
        c: [f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &Texture,
        tint: u32,
    ) {
        if self.failed {
            return;
        }
        // 近平面裁剪（M-F）：UV 沿边按 w 插值，与位置一致。
        let tint4 = col_f(tint);
        let va4 = ClipVtx::new(a, [ua, va], tint4);
        let vb4 = ClipVtx::new(b, [ub, vb], tint4);
        let vc4 = ClipVtx::new(c, [uc, vc], tint4);
        let clipped = crate::clip::clip_near([va4, vb4, vc4]);
        if clipped.is_empty() {
            return;
        }
        let (w, h) = (self.cur_w as f32, self.cur_h as f32);
        let ortho = self.ortho;
        let to_screen = |p: [f32; 4]| -> [f32; 3] {
            let iw = 1.0 / p[3];
            // 深度：透视/正交统一用裁剪 z（近→1，远→0）。旧透视分支的
            // `1/w` 在 1 米内 >1 会被 GPU 裁掉，见 `screen_depth` 注释。
            let z = screen_depth(p, ortho);
            [
                (p[0] * iw * 0.5 + 0.5) * w,
                (1.0 - (p[1] * iw * 0.5 + 0.5)) * h,
                z,
            ]
        };
        let id = self.texture(tex);
        let alpha = ((tint >> 24) & 0xFF) as u8;
        self.batch(id as usize, alpha == 255);
        let (tr, tg, tb) = (
            ((tint >> 16) & 0xFF) as u8,
            ((tint >> 8) & 0xFF) as u8,
            (tint & 0xFF) as u8,
        );
        for t in clipped.iter() {
            let pts = [
                (to_screen(t[0].pos), t[0].uv[0], t[0].uv[1]),
                (to_screen(t[1].pos), t[1].uv[0], t[1].uv[1]),
                (to_screen(t[2].pos), t[2].uv[0], t[2].uv[1]),
            ];
            for (p, u, v) in pts {
                self.vpos.extend_from_slice(&[p[0], p[1], p[2]]);
                self.vcol
                    .extend_from_slice(&[tr, tg, tb, if alpha == 0 { 255 } else { alpha }]);
                // 回读已统一成 CPU 的 y 向下，纹理 v 直接用 CPU 的 v（0=首行）。
                self.vuv.extend_from_slice(&[u, v]);
            }
            self.vcount += 3;
            let zs = [pts[0].0[2], pts[1].0[2], pts[2].0[2]];
            self.zmin = self.zmin.min(zs[0]).min(zs[1]).min(zs[2]);
            self.zmax = self.zmax.max(zs[0]).max(zs[1]).max(zs[2]);
            self.tris += 1;
        }
    }

    /// 贴图三角 + 逐顶点乘色（模型逐顶点法线光照）：固定管线顶点色插值即 Gouraud。
    fn tri_uv3(
        &mut self,
        a: [f32; 4],
        b: [f32; 4],
        c: [f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &Texture,
        c0: u32,
        c1: u32,
        c2: u32,
        depth_write: bool,
    ) {
        if self.failed {
            return;
        }
        // 近平面裁剪（M-F）：逐顶点色（Gouraud）与 UV 都沿边插值。
        let v0 = ClipVtx::new(a, [ua, va], col_f(c0));
        let v1 = ClipVtx::new(b, [ub, vb], col_f(c1));
        let v2 = ClipVtx::new(c, [uc, vc], col_f(c2));
        let clipped = crate::clip::clip_near([v0, v1, v2]);
        if clipped.is_empty() {
            return;
        }
        let (w, h) = (self.cur_w as f32, self.cur_h as f32);
        let ortho = self.ortho;
        let to_screen = |p: [f32; 4]| -> [f32; 3] {
            let iw = 1.0 / p[3];
            // 深度：透视/正交统一用裁剪 z（近→1，远→0）。旧透视分支的
            // `1/w` 在 1 米内 >1 会被 GPU 裁掉，见 `screen_depth` 注释。
            let z = screen_depth(p, ortho);
            [
                (p[0] * iw * 0.5 + 0.5) * w,
                (1.0 - (p[1] * iw * 0.5 + 0.5)) * h,
                z,
            ]
        };
        let id = self.texture(tex);
        self.batch(id as usize, depth_write);
        for t in clipped.iter() {
            let sa = to_screen(t[0].pos);
            let sb = to_screen(t[1].pos);
            let sc = to_screen(t[2].pos);
            #[cfg(target_os = "android")]
            dbg_first_tri("uv", self.frames, self.tris, self.cur_w, self.cur_h, sa, sb, sc);
            for (p, col, u, v) in [
                (sa, col_u(t[0].col), t[0].uv[0], t[0].uv[1]),
                (sb, col_u(t[1].col), t[1].uv[0], t[1].uv[1]),
                (sc, col_u(t[2].col), t[2].uv[0], t[2].uv[1]),
            ] {
                self.vpos.extend_from_slice(&[p[0], p[1], p[2]]);
                self.vcol.extend_from_slice(&[
                    ((col >> 16) & 0xFF) as u8,
                    ((col >> 8) & 0xFF) as u8,
                    (col & 0xFF) as u8,
                    255,
                ]);
                self.vuv.extend_from_slice(&[u, v]);
            }
            self.vcount += 3;
            self.zmin = self.zmin.min(sa[2]).min(sb[2]).min(sc[2]);
            self.zmax = self.zmax.max(sa[2]).max(sb[2]).max(sc[2]);
            self.tris += 1;
        }
    }

    /// 反向壳描边：只画背面（`glCullFace(GL_FRONT)`），先把已积累的批次按正常状态刷掉，
    /// 再在裁剪面开启的状态下定稿，避免后面的几何被误裁。
    fn tri_flat3_outline(&mut self, a: [f32; 4], b: [f32; 4], c: [f32; 4], color: u32) {
        if self.failed {
            return;
        }
        let eps = 1e-4f32;
        if a[3] < eps || b[3] < eps || c[3] < eps {
            return;
        }
        let (w, h) = (self.cur_w as f32, self.cur_h as f32);
        let ortho = self.ortho;
        let to_screen = |p: [f32; 4]| -> [f32; 3] {
            let iw = 1.0 / p[3];
            // 深度：透视/正交统一用裁剪 z（近→1，远→0）。旧透视分支的
            // `1/w` 在 1 米内 >1 会被 GPU 裁掉，见 `screen_depth` 注释。
            let z = screen_depth(p, ortho);
            [
                (p[0] * iw * 0.5 + 0.5) * w,
                (1.0 - (p[1] * iw * 0.5 + 0.5)) * h,
                z,
            ]
        };
        let sa = to_screen(a);
        let sb = to_screen(b);
        let sc = to_screen(c);
        // 首次进入描边段：先刷掉主几何批，再开正面剔除；同一段内后续描边三角只追加
        // 顶点，由下一个主纹理批（batch）或帧尾 end_outline_pass 统一提交。
        if !self.outline_cull {
            self.flush_batch();
            unsafe {
                glDepthMask(1);
                // GLES3 无纹理单元开关；描边为纯色，shader 走 u_use_tex=0。
                #[cfg(not(target_os = "android"))]
                glDisable(GL_TEXTURE_2D);
                glEnable(GL_CULL_FACE);
                glCullFace(GL_FRONT);
            }
            self.open = Some((0, true));
            self.depth_write = true;
            self.outline_cull = true;
            self.prof_outline_segments += 1;
        }
        for p in [sa, sb, sc] {
            self.vpos.extend_from_slice(&[p[0], p[1], p[2]]);
            self.vcol.extend_from_slice(&[
                ((color >> 16) & 0xFF) as u8,
                ((color >> 8) & 0xFF) as u8,
                (color & 0xFF) as u8,
                ((color >> 24) & 0xFF) as u8,
            ]);
        }
        self.vcount += 3;
        self.zmin = self.zmin.min(a[2]).min(b[2]).min(c[2]);
        self.zmax = self.zmax.max(a[2]).max(b[2]).max(c[2]);
        self.tris += 1;
        self.prof_outline_tris += 1;
    }

    /// 加光层：与已画像素相加（`glBlendFunc(GL_ONE, GL_ONE)`），深度用 GEQUAL 让同一几何的等深度像素也能过。
    fn tri_flat3_add(&mut self, a: [f32; 4], b: [f32; 4], c: [f32; 4], color: u32) {
        if self.failed {
            return;
        }
        // C19 验收专用：BECF_DISABLE_ADDITIVE=1 关闭全部加法混合三角，
        // 用于同帧 on/off 量化“编码空间加法”的像素贡献。默认关闭（正常绘制）。
        if additive_disabled() {
            return;
        }
        let eps = 1e-4f32;
        if a[3] < eps || b[3] < eps || c[3] < eps {
            return;
        }
        let (w, h) = (self.cur_w as f32, self.cur_h as f32);
        let ortho = self.ortho;
        let to_screen = |p: [f32; 4]| -> [f32; 3] {
            let iw = 1.0 / p[3];
            // 深度：透视/正交统一用裁剪 z（近→1，远→0）。旧透视分支的
            // `1/w` 在 1 米内 >1 会被 GPU 裁掉，见 `screen_depth` 注释。
            let z = screen_depth(p, ortho);
            [
                (p[0] * iw * 0.5 + 0.5) * w,
                (1.0 - (p[1] * iw * 0.5 + 0.5)) * h,
                z,
            ]
        };
        let sa = to_screen(a);
        let sb = to_screen(b);
        let sc = to_screen(c);
        self.batch(0, true);
        unsafe {
            glBlendFunc(GL_ONE, GL_ONE);
            glDepthMask(0);
            glDepthFunc(GL_GEQUAL);
        }
        for p in [sa, sb, sc] {
            self.vpos.extend_from_slice(&[p[0], p[1], p[2]]);
            self.vcol.extend_from_slice(&[
                ((color >> 16) & 0xFF) as u8,
                ((color >> 8) & 0xFF) as u8,
                (color & 0xFF) as u8,
                ((color >> 24) & 0xFF) as u8,
            ]);
        }
        self.vcount += 3;
        self.tris += 1;
        self.flush_batch();
        unsafe {
            glBlendFunc(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
            glDepthMask(1);
            glDepthFunc(GL_GREATER);
        }
    }

    /// 贴图加法三角（火焰/光晕 GLOW billboard）。
    ///
    /// 状态顺序（注意"刷批"边界，不能把混合/深度状态带进后续普通批次）：
    /// 1. `batch(id,false)` 先把上一批按其纹理/深度状态刷掉，并把深度写掩码置 0；
    /// 2. 切加法混合：本引擎的 Kenney 贴图是**直 alpha**（`docs/assets-catalogue.md:333-346`），
    ///    用 `GL_SRC_ALPHA, GL_ONE`（源色按 alpha 加权相加），与 CPU `add_bl` 同式；
    ///    原作预乘图集在纯 GLOW（alpha=0）时等价 `GL_ONE, GL_ONE`
    ///    （`refs/engine-main/src/fx/glsl.js:3-5,52`），若将来上传预乘纹理应改用该式；
    /// 3. 深度测试**保留**（原作 `fxMaterial` 为 `depthTest:true, depthWrite:false`，
    ///    `fx/glsl.js:69-78`），深度函数用 GEQUAL 让等深像素也能叠加；
    /// 4. 追加顶点后立即 `flush_batch`，再把混合/深度写/深度函数恢复成普通不透明批次状态，
    ///    避免污染同帧后续几何。
    ///
    /// 注：任务书曾写"关深度测试"，但源码 `fx/glsl.js:74` 明确 `depthTest:true`；
    /// 按红线①以源码为准，不关闭深度测试（否则火焰会穿透墙体）。
    fn tri_uv3_add(
        &mut self,
        a: [f32; 4],
        b: [f32; 4],
        c: [f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &Texture,
        c0: u32,
        c1: u32,
        c2: u32,
        _depth_write: bool,
    ) {
        if self.failed {
            return;
        }
        // C19 验收专用：与 tri_flat3_add 同一开关，关闭纹理加法 billboard（火焰/光晕）。
        if additive_disabled() {
            return;
        }
        let eps = 1e-4f32;
        if a[3] < eps || b[3] < eps || c[3] < eps {
            return;
        }
        let (w, h) = (self.cur_w as f32, self.cur_h as f32);
        let ortho = self.ortho;
        let to_screen = |p: [f32; 4]| -> [f32; 3] {
            let iw = 1.0 / p[3];
            // 深度：透视/正交统一用裁剪 z（近→1，远→0）。旧透视分支的
            // `1/w` 在 1 米内 >1 会被 GPU 裁掉，见 `screen_depth` 注释。
            let z = screen_depth(p, ortho);
            [
                (p[0] * iw * 0.5 + 0.5) * w,
                (1.0 - (p[1] * iw * 0.5 + 0.5)) * h,
                z,
            ]
        };
        let sa = to_screen(a);
        let sb = to_screen(b);
        let sc = to_screen(c);
        let id = self.texture(tex);
        // 先刷掉上一批并关闭深度写（open 记录为 (id,false)）。
        self.batch(id as usize, false);
        unsafe {
            glBlendFunc(GL_SRC_ALPHA, GL_ONE);
            glDepthMask(0);
            glDepthFunc(GL_GEQUAL);
        }
        for (p, col, u, v) in [
            (sa, c0, ua, va),
            (sb, c1, ub, vb),
            (sc, c2, uc, vc),
        ] {
            self.vpos.extend_from_slice(&[p[0], p[1], p[2]]);
            // 顶点 alpha 固定 255：覆盖度由纹理 alpha 经 GL_MODULATE 提供。
            self.vcol.extend_from_slice(&[
                ((col >> 16) & 0xFF) as u8,
                ((col >> 8) & 0xFF) as u8,
                (col & 0xFF) as u8,
                255,
            ]);
            self.vuv.extend_from_slice(&[u, v]);
        }
        self.vcount += 3;
        self.zmin = self.zmin.min(a[2]).min(b[2]).min(c[2]);
        self.zmax = self.zmax.max(a[2]).max(b[2]).max(c[2]);
        self.tris += 1;
        // 立即刷批并恢复普通状态，保证批次边界不串状态。
        self.flush_batch();
        unsafe {
            glBlendFunc(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
            glDepthMask(1);
            glDepthFunc(GL_GREATER);
        }
    }

    /// G6.1 直显帧尾：flush 剩余批次 + SSAA resolve 到默认 FB，**不回读、不合成**。
    ///
    /// 与 [`Self::end_frame`] 的唯一差别是跳过 `glReadPixels`/`composite_readback`
    /// （L 的 `set_direct_present(true)` 已让 `flush_gpu` 不调用 end_frame）。
    /// 调用方随后叠加 HUD 四边形并 `swap_present`。
    fn finish_frame_no_readback(&mut self) {
        if self.failed {
            return;
        }
        // 先定稿可能仍在累积的描边段（含 glDisable(CULL_FACE)），再刷普通批。
        self.end_outline_pass();
        self.flush_batch();
        let (w, h) = (self.cur_w, self.cur_h);
        unsafe {
            glDisable(GL_SCISSOR_TEST);
        }
        let resolved = self.ssaa && self.fbo != 0 && self.fbo_funcs.is_some();
        resolve_ssaa_to_default(self.ssaa, self.fbo, self.fbo_funcs, w, h);
        self.last_ssaa_resolved = resolved;
        // 编辑器 GPU-chrome 路径不调 Framebuffer::clear，new_frame() 不会复位
        // frame_active；若不在帧尾复位，下一帧 begin() 会走“同一帧中间 flush”
        // 分支（见 begin 的 frame_active 早返回），跳过 glClear，颜色/深度残留
        // 上一帧——拖视角时未被新几何覆盖的旧人物像素形成整块剪影（残影根因）。
        let clears_this_frame = self.clears_in_frame;
        if clears_this_frame == 0 {
            if self.frames <= 12 || self.frames % 120 == 0 {
                eprintln!(
                    "[gpu] 警告 frame={} 本帧未执行 glClear（begin 全走中间分支）；\
                     颜色/深度可能残留，拖视角会出现旧帧剪影",
                    self.frames
                );
            }
        }
        self.clears_in_frame = 0;
        self.frame_active = false;
        self.frames += 1;
        if std::env::var_os("BECF_GPU_LOG").is_some()
            && (self.frames <= 4 || self.frames % 60 == 0)
        {
            log_line(&format!(
                "[gpu] direct-finish#{} {}x{} ssaa={} clears={}（无 glReadPixels/CPU 合成）",
                self.frames, w, h, self.ssaa, clears_this_frame
            ));
        }
        if prof_enabled() && (self.frames <= 4 || self.frames % 30 == 0) {
            eprintln!(
                "[modelprof] frame={} tris={} outline_tris={} outline_seg={} end_outline={} batch_calls={} draw_calls={} flush_v3={} verts={} draw_gl={:.2}ms tex={} tex_uploads={}",
                self.frames,
                self.tris,
                self.prof_outline_tris,
                self.prof_outline_segments,
                self.prof_end_outline,
                self.prof_batch_calls,
                self.prof_flush_calls,
                self.prof_flush_v3,
                self.drawn_v,
                self.draw_ms,
                self.textures.len(),
                self.prof_tex_uploads,
            );
        }
    }

    fn end_frame(&mut self, pixels: &mut [u32]) -> RfStats {
        if self.failed {
            return RfStats::default();
        }
        // 上下文自愈：GPU 场景通道（ocean / SceneGl）在本线程 make_current 了自己的
        // WGL 上下文且不回切；这里重绑本 raster 的 DC，保证 glReadPixels 读的是本上下文。
        if !bind_own_context(self) {
            return RfStats::default();
        }
        let t0 = Instant::now();
        self.end_outline_pass();
        self.flush_batch();
        let (w, h) = (self.cur_w, self.cur_h);
        unsafe {
            glDisable(GL_SCISSOR_TEST);
            // G16 SSAA：把 2× FBO 用 GPU 线性 blit 下采样到默认帧缓冲。
            // 下采样发生在 GPU，禁止 CPU 缩放。resolve 细节见
            // [`Self::resolve_ssaa_to_default`]（C16 读/写缓冲分离修复）。
            let resolved = self.ssaa && self.fbo != 0 && self.fbo_funcs.is_some();
            resolve_ssaa_to_default(self.ssaa, self.fbo, self.fbo_funcs, w, h);
            self.last_ssaa_resolved = resolved;
            #[cfg(target_os = "android")]
            if self.frames <= 2 {
                dbg_gl_state("end-read");
            }
            glReadPixels(
                0,
                0,
                w,
                h,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                self.read.as_mut_ptr() as *mut c_void,
            );
            // Android 无条件回读直方图（前 4 帧 + 第 60 帧）：区分“GL 没画出来”
            // 与“画了但 alpha=0 被 composite 跳过”。
            #[cfg(target_os = "android")]
            if self.frames <= 3 || self.frames == 59 {
                // 只统计本次 glReadPixels 实际写入的 w*h（read 缓冲可能按更大的
                // surface 分配，尾部是未填充的 0，不能计入）。
                let n = (w as usize) * (h as usize);
                let (mut a0, mut amid, mut a255, mut rgb_nb, mut rmax) =
                    (0usize, 0usize, 0usize, 0usize, 0u32);
                let mut first_nz: Option<(usize, usize, [u8; 4])> = None;
                for i in 0..n {
                    let r = self.read[i * 4];
                    let g = self.read[i * 4 + 1];
                    let b = self.read[i * 4 + 2];
                    let a = self.read[i * 4 + 3];
                    if a == 0 {
                        a0 += 1;
                    } else if a == 255 {
                        a255 += 1;
                    } else {
                        amid += 1;
                    }
                    let m = r.max(g).max(b) as u32;
                    if m > 24 {
                        rgb_nb += 1;
                    }
                    if m > rmax {
                        rmax = m;
                    }
                    if first_nz.is_none() && (r != 0 || g != 0 || b != 0 || a != 0) {
                        let px = i as i32 % w;
                        let py_bottom = i as i32 / w;
                        first_nz = Some((px as usize, (h - 1 - py_bottom) as usize, [r, g, b, a]));
                    }
                }
                becf_platform::android_log::info(&format!(
                    "[readback-diag] frame={} {}x{} px={} alpha0={} amid={} alpha255={} rgb_nb={} rmax={} first_nz={:?} z=[{:.3},{:.3}] drawn_v={} clip={:?} fb_w={} fb_h={}",
                    self.frames, w, h, n, a0, amid, a255, rgb_nb, rmax, first_nz,
                    self.zmin, self.zmax, self.drawn_v, self.dbg_clip,
                    self.fb_w, self.fb_h
                ));
            }
            // 诊断（BECF_GPU_TEX_DIAG=1）：前 3 帧统计回读 alpha 分布，确认世界像素是否 alpha=0。
            if std::env::var_os("BECF_GPU_TEX_DIAG").is_some() && self.frames <= 3 {
                let (mut a0, mut amid, mut a255) = (0usize, 0usize, 0usize);
                let n = self.read.len() / 4;
                for i in 0..n {
                    match self.read[i * 4 + 3] {
                        0 => a0 += 1,
                        255 => a255 += 1,
                        _ => amid += 1,
                    }
                }
                eprintln!(
                    "[readback-diag] frame={} px={} alpha0={} alpha_mid={} alpha255={}",
                    self.frames, n, a0, amid, a255
                );
            }
            // glReadPixels 第 0 行是窗口底边；合成函数内部翻转行序，目标步长用 fb_w。
            composite_readback(
                &self.read,
                w as usize,
                h as usize,
                pixels,
                self.fb_w.max(w) as usize,
                self.fb_h.max(h) as usize,
            );
        }
        crate::gl_check!("end-draw-readback");
        let read_ms = t0.elapsed().as_secs_f32() * 1000.0;
        self.read_ms = read_ms;
        self.frames += 1;
        // 诊断：把 GPU 原始回读（未与 CPU 合成）落一张 BMP，用于确认 3D 是否真的画出来了。
        if self.frames == 3 {
            log_line(&format!(
                "[gpu] 诊断 clip={:?} 已提交顶点={} z=[{:.3},{:.3}] glErr={}",
                self.dbg_clip,
                self.drawn_v,
                self.zmin,
                self.zmax,
                unsafe { glGetError() }
            ));
            if let Ok(path) = std::env::var("BECF_GPU_DUMP") {
                let _ = dump_bmp(&path, &self.read, self.cur_w, self.cur_h);
            }
        }
        if std::env::var_os("BECF_GPU_LOG").is_some() && (self.frames <= 4 || self.frames % 60 == 0) {
            let n = pixels.len().max(1);
            let mut sum: u64 = 0;
            let mut nonblack = 0u64;
            for c in pixels.iter().take(n) {
                sum += ((c >> 16) & 0xFF) as u64 + ((c >> 8) & 0xFF) as u64 + (c & 0xFF) as u64;
                if *c != 0 {
                    nonblack += 1;
                }
            }
            log_line(&format!(
                "[gpu] flush#{} tris={} 均值色={:.1} 非黑像素={}/{} read={:.2}ms",
                self.frames,
                self.tris,
                sum as f64 / (n as f64 * 3.0),
                nonblack,
                n,
                read_ms
            ));
        }
        if self.frames % 120 == 0 || std::env::var_os("BECF_GPU_LOG").is_some() {
            log_line(&format!(
                "[gpu] flush#{} tris={} base={:.2}ms draw={:.2}ms read={:.2}ms tex={}",
                self.frames,
                self.tris,
                self.begin_ms,
                self.draw_ms,
                self.read_ms,
                self.textures.len()
            ));
        }
        RfStats {
            tris: self.tris,
            pixels: 0,
            us: ((self.begin_ms + self.draw_ms + self.read_ms) * 1000.0) as u64,
            threads: 1,
            _pad: 0,
        }
    }
}

impl Drop for GlFixedRaster {
    fn drop(&mut self) {
        self.destroy_gl();
    }
}

#[cfg(test)]
mod clear_color_tests {
    use super::effective_clear_color;

    #[test]
    fn direct_forces_opaque_and_falls_back_to_scene_base() {
        let c = effective_clear_color(true, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(c[3], 1.0);
        assert!((c[0] - 11.0 / 255.0).abs() < 1e-6, "r={}", c[0]);
        assert!((c[1] - 13.0 / 255.0).abs() < 1e-6, "g={}", c[1]);
        assert!((c[2] - 16.0 / 255.0).abs() < 1e-6, "b={}", c[2]);
    }

    #[test]
    fn direct_keeps_explicit_rgb_but_forces_alpha() {
        let c = effective_clear_color(true, [0.1, 0.2, 0.3, 0.5]);
        assert!((c[0] - 0.1).abs() < 1e-6);
        assert!((c[1] - 0.2).abs() < 1e-6);
        assert!((c[2] - 0.3).abs() < 1e-6);
        assert_eq!(c[3], 1.0);
    }

    #[test]
    fn nondirect_keeps_transparent_black_for_cpu_composite() {
        let c = effective_clear_color(false, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(c, [0.0, 0.0, 0.0, 0.0]);
    }
}

#[cfg(test)]
mod hud_quad_tests {
    use super::hud_quad_clip;

    #[test]
    fn fullscreen_maps_to_pixel_corners() {
        let (p, uv) = hud_quad_clip(0.0, 0.0, 1280.0, 720.0, 1280.0, 720.0);
        // 像素正交投影（y 向下）：左上(0,0) 右上(1280,0) 左下(0,720) 右下(1280,720)。
        assert_eq!(&p[..3], &[0.0, 0.0, 0.0]);
        assert_eq!(&p[3..6], &[1280.0, 0.0, 0.0]);
        assert_eq!(&p[6..9], &[0.0, 720.0, 0.0]);
        assert_eq!(&p[9..12], &[1280.0, 720.0, 0.0]);
        assert_eq!(uv, [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0]);
    }

    #[test]
    fn top_left_quarter_keeps_y_down() {
        // 左上角 640x360（1280x720）：y 向下，右下像素为 (640,360)。
        let (p, _) = hud_quad_clip(0.0, 0.0, 640.0, 360.0, 1280.0, 720.0);
        assert_eq!(&p[..3], &[0.0, 0.0, 0.0]);
        assert_eq!(&p[9..12], &[640.0, 360.0, 0.0]);
    }
}

#[cfg(test)]
mod composite_tests {
    use super::composite_readback;

    #[test]
    fn wider_destination_keeps_row_stride_and_flips_y() {
        // 回读 2x2（紧凑），目标 4x2（超宽，行步长 4）。
        // read 行0=GL底行，行1=GL顶行。把 GL 顶行左像素设为不透明红。
        let mut read = vec![0u8; 2 * 2 * 4];
        // y=1（GL 顶行）x=0：红
        let top_left = (1 * 2 + 0) * 4;
        read[top_left..top_left + 4].copy_from_slice(&[255, 0, 0, 255]);
        // y=0（GL 底行）x=1：绿
        let bot_right = (0 * 2 + 1) * 4;
        read[bot_right..bot_right + 4].copy_from_slice(&[0, 255, 0, 255]);

        let mut dst = vec![0x111111u32; 4 * 2];
        let n = composite_readback(&read, 2, 2, &mut dst, 4, 2);
        assert_eq!(n, 2);
        // GL 顶行 → CPU 第 0 行；左像素红，右像素保持背景（alpha=0 不写）。
        assert_eq!(dst[0], 0xFF0000);
        assert_eq!(dst[1], 0x111111);
        // GL 底行 → CPU 第 1 行（起始索引 4）；x=1 绿。
        assert_eq!(dst[4], 0x111111);
        assert_eq!(dst[5], 0x00FF00);
        // 关键回归：目标行步长为 4，不能按源宽 2 打包导致 dst[2] 被覆盖。
        assert_eq!(dst[2], 0x111111);
        assert_eq!(dst[3], 0x111111);
        assert_eq!(dst[6], 0x111111);
        assert_eq!(dst[7], 0x111111);
    }

    #[test]
    fn alpha_zero_preserves_background() {
        let read = [0u8, 0, 0, 0]; // 全透明
        let mut dst = vec![0xABCDEFu32; 1];
        let n = composite_readback(&read, 1, 1, &mut dst, 1, 1);
        assert_eq!(n, 0);
        assert_eq!(dst[0], 0xABCDEF);
    }
}

#[cfg(test)]
mod ssaa_resize_tests {
    use super::{ssaa_fbo_needs_rebuild, ssaa_target_size, SSAA_FACTOR};

    /// 初始 1920x1080 建 3840x2160 FBO；拖到 21:9 2560x1080 必须重建为 5120x2160。
    #[test]
    fn resize_2560x1080_wider_than_initial_fbo() {
        let (tw, th) = ssaa_target_size(2560, 1080, SSAA_FACTOR);
        assert_eq!((tw, th), (5120, 2160));
        assert!(ssaa_fbo_needs_rebuild(2560, 1080, 3840, 2160, true, SSAA_FACTOR));
        // 已按新尺寸建好后不再重复重建。
        assert!(!ssaa_fbo_needs_rebuild(2560, 1080, 5120, 2160, true, SSAA_FACTOR));
    }

    /// 4:3 1024x768：目标 2048x1536；旧的 16:9 FBO 高度 2160 不匹配，需重建。
    #[test]
    fn resize_1024x768_changes_aspect_and_size() {
        let (tw, th) = ssaa_target_size(1024, 768, SSAA_FACTOR);
        assert_eq!((tw, th), (2048, 1536));
        assert!(ssaa_fbo_needs_rebuild(1024, 768, 3840, 2160, true, SSAA_FACTOR));
        assert!(!ssaa_fbo_needs_rebuild(1024, 768, 2048, 1536, true, SSAA_FACTOR));
    }

    /// 非 SSAA 后端永远不触发 FBO 重建（MSAA/普通路径无此 FBO）。
    #[test]
    fn non_ssaa_never_rebuilds() {
        assert!(!ssaa_fbo_needs_rebuild(2560, 1080, 0, 0, false, SSAA_FACTOR));
    }
}

#[cfg(test)]
mod finish_plan_tests {
    use super::{plan_frame_finish, should_use_visible_dc, PIXELFORMATDESCRIPTOR};

    /// Win32 PIXELFORMATDESCRIPTOR 必须是 40 字节；C17 前字段顺序错且缺 4 个
    /// accum 字段（36B），导致 DescribePixelFormat 返回 87、可见窗直显绑定失败。
    #[test]
    fn pixel_format_descriptor_is_win32_40_bytes() {
        assert_eq!(std::mem::size_of::<PIXELFORMATDESCRIPTOR>(), 40);
    }

    /// MSAA 直显：无 SSAA resolve、无回读/合成，只 flush 后 swap。
    #[test]
    fn msaa_direct_skips_resolve_and_readback() {
        let p = plan_frame_finish(false, true, true);
        assert!(p.flush);
        assert!(!p.resolve_ssaa);
        assert!(!p.readback);
        assert!(!p.composite);
    }

    /// SSAA 直显：必须 resolve 一次到默认 FB，但不 glReadPixels/不 CPU 合成。
    #[test]
    fn ssaa_direct_resolves_without_readback() {
        let p = plan_frame_finish(true, true, true);
        assert!(p.flush);
        assert!(p.resolve_ssaa);
        assert!(!p.readback);
        assert!(!p.composite);
    }

    /// 非直显（capture/CPU 回读）行为不变：SSAA resolve 后仍回读+合成。
    #[test]
    fn non_direct_keeps_readback_and_composite() {
        let p = plan_frame_finish(true, true, false);
        assert!(p.resolve_ssaa);
        assert!(p.readback);
        assert!(p.composite);

        let msaa = plan_frame_finish(false, true, false);
        assert!(!msaa.resolve_ssaa);
        assert!(msaa.readback && msaa.composite);
    }

    /// SSAA 但 FBO 缺失（建 FBO 失败降级）：不 resolve，也不回读空 FBO。
    #[test]
    fn ssaa_without_fbo_skips_resolve() {
        let direct = plan_frame_finish(true, false, true);
        assert!(!direct.resolve_ssaa);
        assert!(!direct.readback);
        let capture = plan_frame_finish(true, false, false);
        assert!(!capture.resolve_ssaa);
        assert!(capture.readback);
    }

    /// C17 黑屏回归：只有"直显开关开 + 可见 DC 有效"才把 begin 绑到可见窗；
    /// 关闭直显（capture/回退）或 attach 失败时必须回到隐藏 DC 离屏回读。
    #[test]
    fn visible_dc_only_when_direct_and_bound() {
        assert!(should_use_visible_dc(true, true));
        assert!(!should_use_visible_dc(false, true));
        assert!(!should_use_visible_dc(true, false));
        assert!(!should_use_visible_dc(false, false));
    }
}

/// GPU 后端日志：默认静默，`BECF_GPU_LOG=1` 时输出（避免每帧刷屏）。
fn log_line(msg: &str) {
    if std::env::var_os("BECF_GPU_LOG").is_some() {
        eprintln!("{msg}");
    }
}

/// 诊断用：把 RGBA（GL 行序，自下而上）写成 32 位 BMP。
fn dump_bmp(path: &str, rgba: &[u8], w: i32, h: i32) -> std::io::Result<()> {
    use std::io::Write;
    let row = w as usize * 4;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let size = 54 + row * h as usize;
    f.write_all(b"BM")?;
    f.write_all(&(size as u32).to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&54u32.to_le_bytes())?;
    f.write_all(&40u32.to_le_bytes())?;
    f.write_all(&(w as i32).to_le_bytes())?;
    f.write_all(&h.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&((row * h as usize) as u32).to_le_bytes())?;
    f.write_all(&2835u32.to_le_bytes())?;
    f.write_all(&2835u32.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    let mut line = vec![0u8; row];
    for y in 0..h as usize {
        let src = &rgba[y * row..(y + 1) * row];
        for x in 0..w as usize {
            line[x * 4] = src[x * 4 + 2];
            line[x * 4 + 1] = src[x * 4 + 1];
            line[x * 4 + 2] = src[x * 4];
            line[x * 4 + 3] = 255;
        }
        f.write_all(&line)?;
    }
    f.flush()
}

// ---------------------------------------------------------------- Win32 / GL

#[repr(C)]
struct PIXELFORMATDESCRIPTOR {
    n_size: u16,
    n_version: u16,
    dw_flags: u32,
    i_pixel_type: u8,
    c_color_bits: u8,
    // Win32 顺序：先 bits 后 shift（C17 前写反，且缺 4 个 accum 字段，
    // 结构仅 36B，DescribePixelFormat 因 nSize≠40 返回 ERROR_INVALID_PARAMETER=87）。
    c_red_bits: u8,
    c_red_shift: u8,
    c_green_bits: u8,
    c_green_shift: u8,
    c_blue_bits: u8,
    c_blue_shift: u8,
    c_alpha_bits: u8,
    c_alpha_shift: u8,
    c_accum_bits: u8,
    c_accum_red_bits: u8,
    c_accum_green_bits: u8,
    c_accum_blue_bits: u8,
    c_accum_alpha_bits: u8,
    c_depth_bits: u8,
    c_stencil_bits: u8,
    c_aux_buffers: u8,
    i_layer_type: u8,
    b_reserved: u8,
    dw_layer_mask: u32,
    dw_visible_mask: u32,
    dw_damage_mask: u32,
}

const PFD_DRAW_TO_WINDOW: u32 = 0x0000_0004;
const PFD_SUPPORT_OPENGL: u32 = 0x0000_0020;
const PFD_DOUBLEBUFFER: u32 = 0x0000_0001;
const PFD_TYPE_RGBA: u8 = 0;
const PFD_MAIN_PLANE: u8 = 0;

// GDI/WGL 仅 Windows；Android 走 android_egl（EGL/GLES3），arm64 .so 不得出现
// ChoosePixelFormat/wgl*/SwapBuffers 等未解析符号（dlopen 失败红线）。
#[cfg(windows)]
#[link(name = "gdi32")]
extern "system" {
    fn ChoosePixelFormat(hdc: *mut c_void, pfd: *const PIXELFORMATDESCRIPTOR) -> i32;
    fn SetPixelFormat(hdc: *mut c_void, fmt: i32, pfd: *const PIXELFORMATDESCRIPTOR) -> i32;
    fn GetPixelFormat(hdc: *mut c_void) -> i32;
    fn DescribePixelFormat(
        hdc: *mut c_void,
        fmt: i32,
        n_bytes: u32,
        pfd: *mut PIXELFORMATDESCRIPTOR,
    ) -> i32;
    fn SwapBuffers(hdc: *mut c_void) -> i32;
}

#[cfg(windows)]
#[link(name = "opengl32")]
extern "system" {
    fn wglCreateContext(hdc: *mut c_void) -> *mut c_void;
    fn wglMakeCurrent(hdc: *mut c_void, hglrc: *mut c_void) -> i32;
    fn wglDeleteContext(hglrc: *mut c_void) -> i32;
    fn wglGetProcAddress(name: *const u8) -> *mut c_void;
}

// GL1.1 直接调用：Windows 由 opengl32 导出；Android 由 GLESv2 在最终链接期解析。
#[cfg_attr(windows, link(name = "opengl32"))]
extern "system" {
    fn glGetString(name: u32) -> *const u8;
    fn glViewport(x: i32, y: i32, w: i32, h: i32);
    fn glScissor(x: i32, y: i32, w: i32, h: i32);
    fn glCullFace(mode: u32);
    fn glEnable(cap: u32);
    fn glDisable(cap: u32);
    fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    fn glClearDepth(d: f64);
    fn glClear(mask: u32);
    fn glDepthFunc(f: u32);
    fn glDepthMask(flag: i32);
    fn glColorMask(r: i32, g: i32, b: i32, a: i32);
    fn glBlendFunc(s: u32, d: u32);
    fn glDrawArrays(mode: u32, first: i32, count: i32);
    fn glGenTextures(n: i32, out: *mut u32);
    fn glBindTexture(target: u32, id: u32);
    fn glDeleteTextures(n: i32, ids: *const u32);
    fn glTexParameteri(target: u32, pname: u32, param: i32);
    fn glTexImage2D(
        target: u32,
        level: i32,
        internal: i32,
        w: i32,
        h: i32,
        border: i32,
        format: u32,
        ty: u32,
        data: *const c_void,
    );
    fn glPixelStorei(pname: u32, param: i32);
    fn glRasterPos2i(x: i32, y: i32);
    fn glPixelZoom(x: f32, y: f32);
    fn glDrawPixels(w: i32, h: i32, format: u32, ty: u32, data: *const c_void);
    fn glReadPixels(x: i32, y: i32, w: i32, h: i32, format: u32, ty: u32, data: *mut c_void);
    fn glGetError() -> u32;
}

// 固定管线入口：桌面由 opengl32 导出；Android GLES3 已移除，改由
// `android_fixed_guard` 的 `#[track_caller]` 包装器提供（调用即 FATAL+计数）。
#[cfg(not(target_os = "android"))]
#[cfg_attr(windows, link(name = "opengl32"))]
extern "system" {
    fn glColor4f(r: f32, g: f32, b: f32, a: f32);
    fn glTexEnvi(target: u32, pname: u32, param: i32);
    fn glMatrixMode(m: u32);
    fn glLoadIdentity();
    fn glOrtho(l: f64, r: f64, b: f64, t: f64, n: f64, f: f64);
    fn glEnableClientState(cap: u32);
    fn glDisableClientState(cap: u32);
    fn glVertexPointer(size: i32, ty: u32, stride: i32, ptr: *const c_void);
    fn glColorPointer(size: i32, ty: u32, stride: i32, ptr: *const c_void);
    fn glTexCoordPointer(size: i32, ty: u32, stride: i32, ptr: *const c_void);
}

// 拦截器是安全网：正常 shader 路径下这些包装函数不会被引用，故允许未使用导入。
#[cfg(target_os = "android")]
#[allow(unused_imports)]
use crate::android_fixed_guard::*;

unsafe fn gl_get_string(name: u32) -> String {
    let p = glGetString(name);
    if p.is_null() {
        return "<null>".to_string();
    }
    let mut s = String::new();
    let mut i = 0isize;
    loop {
        let c = *p.offset(i);
        if c == 0 {
            break;
        }
        s.push(c as char);
        i += 1;
        if i > 256 {
            break;
        }
    }
    s
}

// ---------------------------------------------------------------- G16 WGL ARB

const WGL_DRAW_TO_WINDOW_ARB: i32 = 0x2001;
const WGL_SUPPORT_OPENGL_ARB: i32 = 0x2010;
const WGL_DOUBLE_BUFFER_ARB: i32 = 0x2011;
const WGL_PIXEL_TYPE_ARB: i32 = 0x2013;
const WGL_TYPE_RGBA_ARB: i32 = 0x202B;
const WGL_COLOR_BITS_ARB: i32 = 0x2014;
const WGL_DEPTH_BITS_ARB: i32 = 0x2022;
const WGL_STENCIL_BITS_ARB: i32 = 0x2023;
const WGL_SAMPLE_BUFFERS_ARB: i32 = 0x2041;
const WGL_SAMPLES_ARB: i32 = 0x2042;

// 真实 WGL 签名（6 参）：
// BOOL wglChoosePixelFormatARB(HDC, const int* piAttribIList,
//   const FLOAT* pfAttribFList, UINT nMaxFormats, int* piFormats, UINT* nNumFormats)
type FnChoosePixelFormatARB = unsafe extern "system" fn(
    hdc: *mut c_void,
    attribs: *const i32,
    float_attribs: *const f32,
    n_max_formats: u32,
    formats: *mut i32,
    num_formats: *mut u32,
) -> i32;
type FnGetExtensionsStringARB = unsafe extern "system" fn(hdc: *mut c_void) -> *const u8;
type FnGetPixelFormatAttribivARB = unsafe extern "system" fn(
    hdc: *mut c_void,
    fmt: i32,
    layer: i32,
    n: i32,
    attribs: *const i32,
    values: *mut i32,
) -> i32;

fn proc_addr(name: &str) -> Option<*mut c_void> {
    // Android：GL/扩展函数一律经 eglGetProcAddress（核心 GLES 函数也可解析），
    // 不使用 wglGetProcAddress（C 桩恒返回 0）。
    #[cfg(target_os = "android")]
    {
        return crate::android_egl::AndroidGpuEgl::proc_address(name)
            .map(|p| p as *mut c_void);
    }
    #[cfg(windows)]
    {
        let c = std::ffi::CString::new(name).ok()?;
        let p = unsafe { wglGetProcAddress(c.as_ptr() as *const u8) };
        if p.is_null() {
            None
        } else {
            Some(p)
        }
    }
    // 其它非 Windows/非 Android 平台：无 WGL/EGL 装载，返回空（桌面验收只在 Windows）。
    #[cfg(all(not(windows), not(target_os = "android")))]
    {
        let _ = name;
        None
    }
}

/// GL_EXT_texture_filter_anisotropic 是否可用（每进程只查一次扩展串）。
fn has_aniso_ext() -> bool {
    use std::sync::OnceLock;
    static HAS: OnceLock<bool> = OnceLock::new();
    *HAS.get_or_init(|| unsafe {
        const GL_EXTENSIONS: u32 = 0x1F03;
        let p = glGetString(GL_EXTENSIONS);
        if p.is_null() {
            return false;
        }
        cstr_to_string(p as *const u8).contains("GL_EXT_texture_filter_anisotropic")
    })
}

unsafe fn cstr_to_string(p: *const u8) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut s = String::new();
    let mut i = 0isize;
    loop {
        let c = *p.offset(i);
        if c == 0 {
            break;
        }
        s.push(c as char);
        i += 1;
        if i > 1024 {
            break;
        }
    }
    s
}

/// 在真实窗口 DC 上协商 MSAA 像素格式。
///
/// 经典 chicken-and-egg：`wglChoosePixelFormatARB` 需要一个当前 GL 上下文才能取到
/// 函数指针，而真实 DC 一旦 `SetPixelFormat` 就不能再改。因此先建一个临时隐藏
/// dummy 窗口/DC/上下文装载扩展，再对真实 DC 选格式。成功返回 `(format, samples)`。
#[cfg(windows)]
fn arb_choose_msaa_format(real_hdc: *mut c_void, want: u32) -> Option<(i32, u32)> {
    let desc = WindowDesc {
        title: "becf-arb-probe".to_string(),
        width: 64,
        height: 64,
        visible: false,
        resizable: false,
        vsync: false,
    };
    let win = create_window(&desc).ok()?;
    let hwnd = match win.native() {
        becf_platform::window::NativeWindowHandle::Win32 { hwnd, .. } => hwnd,
        _ => return None,
    };
    let dummy_dc = unsafe { becf_platform::win32::window_dc(hwnd) };
    if dummy_dc.is_null() {
        return None;
    }

    let mut pfd: PIXELFORMATDESCRIPTOR = unsafe { std::mem::zeroed() };
    pfd.n_size = std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16;
    pfd.n_version = 1;
    pfd.dw_flags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER;
    pfd.i_pixel_type = PFD_TYPE_RGBA;
    pfd.c_color_bits = 32;
    pfd.c_depth_bits = 24;
    pfd.i_layer_type = PFD_MAIN_PLANE;
    let pf = unsafe { ChoosePixelFormat(dummy_dc, &pfd) };
    if pf == 0 || unsafe { SetPixelFormat(dummy_dc, pf, &pfd) } == 0 {
        becf_platform::win32::release_window_dc(hwnd, dummy_dc);
        return None;
    }
    let ctx = unsafe { wglCreateContext(dummy_dc) };
    if ctx.is_null() || unsafe { wglMakeCurrent(dummy_dc, ctx) } == 0 {
        if !ctx.is_null() {
            unsafe { wglDeleteContext(ctx) };
        }
        becf_platform::win32::release_window_dc(hwnd, dummy_dc);
        return None;
    }

    let result = (|| {
        let ext_p = proc_addr("wglGetExtensionsStringARB")?;
        let choose_p = proc_addr("wglChoosePixelFormatARB")?;
        let query_p = proc_addr("wglGetPixelFormatAttribivARB");
        let ext_fn: FnGetExtensionsStringARB = unsafe { std::mem::transmute(ext_p) };
        let ext_str = unsafe { cstr_to_string(ext_fn(dummy_dc)) };
        if !ext_str.contains("WGL_ARB_pixel_format")
            || !ext_str.contains("WGL_ARB_multisample")
        {
            return None;
        }
        let choose_fn: FnChoosePixelFormatARB = unsafe { std::mem::transmute(choose_p) };
        let attribs = [
            WGL_DRAW_TO_WINDOW_ARB, 1,
            WGL_SUPPORT_OPENGL_ARB, 1,
            WGL_DOUBLE_BUFFER_ARB, 1,
            WGL_PIXEL_TYPE_ARB, WGL_TYPE_RGBA_ARB,
            WGL_COLOR_BITS_ARB, 32,
            WGL_DEPTH_BITS_ARB, 24,
            WGL_STENCIL_BITS_ARB, 8,
            WGL_SAMPLE_BUFFERS_ARB, 1,
            WGL_SAMPLES_ARB, want as i32,
            0,
        ];
        let mut fmt = 0i32;
        let mut num = 0u32;
        let ok = unsafe {
            choose_fn(
                real_hdc,
                attribs.as_ptr(),
                std::ptr::null(),
                1,
                &mut fmt,
                &mut num,
            )
        };
        if ok == 0 || num == 0 || fmt == 0 {
            return None;
        }
        // 查询实际采样数；查询扩展缺失时信任 choose 已按请求匹配。
        let mut samples = want;
        if let Some(qp) = query_p {
            let query_fn: FnGetPixelFormatAttribivARB = unsafe { std::mem::transmute(qp) };
            let attr = [WGL_SAMPLES_ARB];
            let mut val = [0i32];
            let qok = unsafe {
                query_fn(
                    real_hdc,
                    fmt,
                    PFD_MAIN_PLANE as i32,
                    1,
                    attr.as_ptr(),
                    val.as_mut_ptr(),
                )
            };
            if qok != 0 && val[0] > 0 {
                samples = val[0] as u32;
            }
        }
        Some((fmt, samples))
    })();

    unsafe {
        wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
        wglDeleteContext(ctx);
        becf_platform::win32::release_window_dc(hwnd, dummy_dc);
    }
    drop(win);
    result
}

/// 装载 FBO 扩展函数（EXT 与 ARB 命名都尝试）。必须在当前 GL 上下文下调用。
fn load_fbo_funcs() -> Option<FboFuncs> {
    macro_rules! addr {
        ($ext:literal, $arb:literal) => {
            proc_addr($ext).or_else(|| proc_addr($arb))
        };
    }
    Some(FboFuncs {
        gen_framebuffers: unsafe {
            std::mem::transmute(addr!("glGenFramebuffersEXT", "glGenFramebuffers")?)
        },
        bind_framebuffer: unsafe {
            std::mem::transmute(addr!("glBindFramebufferEXT", "glBindFramebuffer")?)
        },
        framebuffer_texture_2d: unsafe {
            std::mem::transmute(addr!(
                "glFramebufferTexture2DEXT",
                "glFramebufferTexture2D"
            )?)
        },
        gen_renderbuffers: unsafe {
            std::mem::transmute(addr!("glGenRenderbuffersEXT", "glGenRenderbuffers")?)
        },
        bind_renderbuffer: unsafe {
            std::mem::transmute(addr!("glBindRenderbufferEXT", "glBindRenderbuffer")?)
        },
        renderbuffer_storage: unsafe {
            std::mem::transmute(addr!(
                "glRenderbufferStorageEXT",
                "glRenderbufferStorage"
            )?)
        },
        framebuffer_renderbuffer: unsafe {
            std::mem::transmute(addr!(
                "glFramebufferRenderbufferEXT",
                "glFramebufferRenderbuffer"
            )?)
        },
        check_framebuffer_status: unsafe {
            std::mem::transmute(addr!(
                "glCheckFramebufferStatusEXT",
                "glCheckFramebufferStatus"
            )?)
        },
        blit_framebuffer: unsafe {
            std::mem::transmute(addr!("glBlitFramebufferEXT", "glBlitFramebuffer")?)
        },
        delete_framebuffers: unsafe {
            std::mem::transmute(addr!("glDeleteFramebuffersEXT", "glDeleteFramebuffers")?)
        },
        delete_renderbuffers: unsafe {
            std::mem::transmute(addr!("glDeleteRenderbuffersEXT", "glDeleteRenderbuffers")?)
        },
    })
}

/// 创建带颜色纹理 + 深度渲染缓冲的 SSAA FBO。失败返回可读原因。
unsafe fn create_ssaa_fbo(
    f: &FboFuncs,
    w: i32,
    h: i32,
    fbo: &mut u32,
    color: &mut u32,
    depth: &mut u32,
) -> Result<(), String> {
    glGenTextures(1, color);
    if *color == 0 {
        return Err("glGenTextures 失败".into());
    }
    glBindTexture(GL_TEXTURE_2D, *color);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
    glTexImage2D(
        GL_TEXTURE_2D,
        0,
        GL_RGBA8 as i32,
        w,
        h,
        0,
        GL_RGBA,
        GL_UNSIGNED_BYTE,
        std::ptr::null(),
    );

    (f.gen_framebuffers)(1, fbo);
    if *fbo == 0 {
        return Err("glGenFramebuffers 失败".into());
    }
    (f.bind_framebuffer)(GL_FRAMEBUFFER, *fbo);
    (f.framebuffer_texture_2d)(
        GL_FRAMEBUFFER,
        GL_COLOR_ATTACHMENT0,
        GL_TEXTURE_2D,
        *color,
        0,
    );

    (f.gen_renderbuffers)(1, depth);
    if *depth == 0 {
        return Err("glGenRenderbuffers 失败".into());
    }
    (f.bind_renderbuffer)(GL_RENDERBUFFER, *depth);
    (f.renderbuffer_storage)(GL_RENDERBUFFER, GL_DEPTH_COMPONENT24, w, h);
    (f.framebuffer_renderbuffer)(
        GL_FRAMEBUFFER,
        GL_DEPTH_ATTACHMENT,
        GL_RENDERBUFFER,
        *depth,
    );

    let status = (f.check_framebuffer_status)(GL_FRAMEBUFFER);
    (f.bind_framebuffer)(GL_FRAMEBUFFER, 0);
    if status != GL_FRAMEBUFFER_COMPLETE {
        return Err(format!("FBO 不完整 status=0x{status:04X}"));
    }
    Ok(())
}
