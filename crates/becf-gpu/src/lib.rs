//! becf 的 GPU 渲染层。
//!
//! 平台层由引擎自带的 [`becf-platform`] 提供：
//! * Win32 隐藏窗口 / 原生句柄 / DC（GPU 上下文载体）；
//! * 仅依赖系统 user32/kernel32，不依赖任何外部私有 crate。
//!
//! 本 crate 自建 WGL 上下文与固定管线光栅，负责“屏幕空间三角形流 +
//! 逐三角 tint/深度”的扫描转换；后续 PBR / 阴影 / 后处理再升级到着色器管线。

pub mod aa;
// 近平面裁剪（clip-space w>=eps）：纯函数，Sutherland–Hodgman + 扇形三角化。
// Android EGL 上下文基座（仅 android 编译；Windows 路径不受影响）。
#[cfg(target_os = "android")]
pub mod android_egl;
// Android 逐阶段 GL 错误定位（首个错误 file:line + 节流计数）。
#[cfg(target_os = "android")]
pub mod android_gl_diag;
// Android GLES3 立即模式 shader 提交（VAO/VBO + u_mvp），路线 A。
#[cfg(target_os = "android")]
pub mod android_immediate;
// Android 固定管线调用拦截器（残留调用即 FATAL + file:line + 计数）。
// 正常 shader 路径下这些包装器不会被调用，dead_code 是预期的（安全网）。
#[cfg(target_os = "android")]
#[allow(dead_code)]
pub mod android_fixed_guard;
// Android 统一日志（tag BECF + 文件 + stderr tee + 信号），供 engine/mainstream 复用。
#[cfg(target_os = "android")]
pub use becf_platform::android_log;
pub mod clip;
pub mod gl_fixed;
pub mod grass_gpu;
// PC/Android 共用的唯一渲染日志（[gl]/[shader]/[frame-gl]，Android 走 logcat BECF）。
pub mod render_log;
// G0/G1：GPU 场景管线（着色器光照/阴影；CPU 只上传几何与灯光数组）。
pub mod scene_gl;
// 独立的沙滩/水面复刻场景（previewr.html 1:1），与 scene_gl 水面互不影响。
pub mod scene_ocean;
pub mod sdf_batch;
pub mod text_atlas;
pub mod ui_batch;
#[cfg(feature = "vk")]
pub mod vk_stream;

pub use aa::{AaActual, AaMode};
pub use gl_fixed::GlFixedRaster;
#[cfg(feature = "vk")]
pub use vk_stream::VkStream;
pub use scene_gl::{GpuLight, GpuMaterial, GpuMesh, SceneGl, SceneStats, ShadowQuality};
pub use scene_ocean::{AoParams, OceanParams, OceanScene, OceanStats, OceanToggles};
pub use render_log::{frame_stats, gl_info, shader_log};

// ── 环境光遮蔽 / 程序化表面 全局能力覆盖（`render.ao.*` / `render.surface.enabled`）──
//
// 由 `becf-engine::caps::apply_runtime_overrides` 每帧写入（能力面板值或配置文件值）；
// 未写入时取默认：AO 开、强度 1.0；程序化表面开。引擎侧 `scene_gpu::ocean_params`
// 把 AO 值填进 `OceanParams::ao`，`scene_gl` 在片元着色器里读表面能力位。
static AO_CAP_ENABLED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);
/// f32 位模式：0x3F80_0000 = 1.0。
static AO_CAP_STRENGTH_BITS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0x3F80_0000);
static SURFACE_CAP_ENABLED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);

/// `render.ao.enabled` / `render.ao.strength` 面板值 → GPU 运行时（强度钳到 [0,1]）。
pub fn set_ao_cap(enabled: bool, strength: f32) {
    AO_CAP_ENABLED.store(if enabled { 1 } else { 0 }, std::sync::atomic::Ordering::Relaxed);
    let s = if strength.is_nan() { 0.0 } else { strength.clamp(0.0, 1.0) };
    AO_CAP_STRENGTH_BITS.store(s.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

/// 当前 AO 能力值 `(enabled, strength)`。
pub fn ao_cap() -> (bool, f32) {
    let en = AO_CAP_ENABLED.load(std::sync::atomic::Ordering::Relaxed) != 0;
    let s = f32::from_bits(AO_CAP_STRENGTH_BITS.load(std::sync::atomic::Ordering::Relaxed));
    (en, s)
}

/// `render.surface.enabled` 面板值 → GPU 运行时（scene_gl 片元着色器按它决定是否做表面调制）。
pub fn set_surface_cap(enabled: bool) {
    SURFACE_CAP_ENABLED.store(if enabled { 1 } else { 0 }, std::sync::atomic::Ordering::Relaxed);
}

/// 当前程序化表面能力位（默认开）。
pub fn surface_cap() -> bool {
    SURFACE_CAP_ENABLED.load(std::sync::atomic::Ordering::Relaxed) != 0
}

// ── 纹理过滤全局覆盖（`render.tex_filter` 能力 → GPU 采样器闭环）──────────────
//
// 0 = 未覆盖（跟随纹理自身 FilterMode）
// 1 = 强制 nearest   2 = 强制 linear
static TEX_FILTER_OVERRIDE: std::sync::atomic::AtomicI8 =
    std::sync::atomic::AtomicI8::new(0);

/// `render.tex_filter` 能力 → GPU 采样器：`None`=跟随纹理自身 filter，
/// `Some(true)`=强制线性（linear），`Some(false)`=强制最近邻（nearest）。
///
/// 由引擎在能力面板值变化 / 启动时调用（`editor.rs` / `app.rs`）；
/// `gl_fixed`（软件/固定管线 2D+HUD）与 `scene_gl`（GPU 场景）都在上传与
/// 覆盖值变化时把采样器参数同步过去。
pub fn set_tex_filter_override(linear: Option<bool>) {
    TEX_FILTER_OVERRIDE.store(
        match linear {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// 当前全局覆盖值（与 [`set_tex_filter_override`] 同义）。
pub fn tex_filter_override() -> Option<bool> {
    match TEX_FILTER_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

/// 覆盖值的原始编码（供渲染器做“变了才重设采样器参数”的变更检测）。
pub fn tex_filter_override_raw() -> i8 {
    TEX_FILTER_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed)
}

/// 能力面板字符串 → 覆盖值：`"linear"`→`Some(true)`，`"nearest"`→`Some(false)`，
/// 其它/空 → `None`（未配置 = 跟随纹理自身 filter，与放行前行为一致）。
pub fn tex_filter_override_from_cap_str(s: Option<&str>) -> Option<bool> {
    match s.map(|x| x.trim().to_ascii_lowercase()).as_deref() {
        Some("linear") => Some(true),
        Some("nearest") => Some(false),
        _ => None,
    }
}

/// 逐阶段 GL 错误打点（`crate::gl_check!("pass-name")`）。
///
/// * Android：走 `android_gl_diag::checkpoint`，粘性错误一次取净，并记录
///   "首个错误的 file:line + 节流计数"，logcat tag `BECF` 可查；
/// * Windows：默认 no-op（固定管线自检已有自己的 `glGetError` 打点，这里只
///   保证调用点在两个平台都能编译——这也是 arm64 产物不再引用 WGL 符号的前提：
///   平台差异只允许出现在 `#[cfg]` 里，不允许出现"只在 Windows 存在的宏"）。
#[macro_export]
macro_rules! gl_check {
    ($tag:expr) => {{
        #[cfg(target_os = "android")]
        {
            $crate::android_gl_diag::checkpoint($tag, file!(), line!());
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = &$tag;
        }
    }};
}

/// 建一个 GPU 光栅后端；失败时返回原因（调用方回退 CPU 光栅）。
///
/// 等价于 `create_raster_with(width, height, None)`。
/// 2026-12-09 起默认（`None`）走稳定的 GL 固定管线；Vulkan 是实验后端，
/// 只有显式 `pick="vk"` 才尝试，且初始化失败直接返回错误，由应用层回退 GL。
pub fn create_raster(
    width: i32,
    height: i32,
) -> Result<Box<dyn becf_core::raster_ext::GpuRaster>, String> {
    create_raster_with(width, height, None)
}

/// 显式选择后端：`pick="vk"` 只建 Vulkan（失败返回 Err，不静默回退），
/// `pick="gl"` 只建 GL，`pick=None` 走默认 GL。未知取值返回错误。
///
/// 这是界面/应用对接的唯一入口；不要再用 `BECF_RENDER_PICK` 环境变量强塞。
pub fn create_raster_with(
    width: i32,
    height: i32,
    pick: Option<&str>,
) -> Result<Box<dyn becf_core::raster_ext::GpuRaster>, String> {
    create_raster_with_report(width, height, pick).map(|(r, _warn)| r)
}

/// 同 [`create_raster_with`]，额外返回非致命警告（当前默认 GL 路径无警告，
/// 保留 `Option<String>` 供未来“自动回退”场景写入 `fallback_reason`）。
pub fn create_raster_with_report(
    width: i32,
    height: i32,
    pick: Option<&str>,
) -> Result<
    (
        Box<dyn becf_core::raster_ext::GpuRaster>,
        Option<String>,
    ),
    String,
> {
    create_raster_with_aa(width, height, pick, AaMode::default(), 1.0)
        .map(|(r, w, _aa)| (r, w))
}

/// G16：同 [`create_raster_with_report`]，额外返回实际 AA 协商结果与渲染比例。
///
/// `aa` 为请求档（默认 msaa4）；`render_scale` 为 3D 超采样/渲染比例（≥1.0）。
/// 实际采样数可能因驱动降级或 MSAA→SSAA 兜底而与请求不同，以返回的 [`AaActual`] 为准。
pub fn create_raster_with_aa(
    width: i32,
    height: i32,
    pick: Option<&str>,
    aa: AaMode,
    render_scale: f32,
) -> Result<
    (
        Box<dyn becf_core::raster_ext::GpuRaster>,
        Option<String>,
        AaActual,
    ),
    String,
> {
    let pick = pick.map(|s| s.trim().to_ascii_lowercase());
    if let Some(p) = pick.as_deref() {
        if p != "vk" && p != "gl" {
            return Err(format!("未知 GPU 后端 pick={p:?}（只支持 \"vk\"/\"gl\"/None）"));
        }
    }

    // 仅显式 vk 尝试 Vulkan；初始化失败把具体 VkResult/原因交给调用方，
    // 由 app.rs 按 GPU-only 红线 fatal 退出（不在此静默回退）。
    if matches!(pick.as_deref(), Some("vk")) {
        #[cfg(feature = "vk")]
        {
            // G16：VK MSAA（多采样颜色/深度附件 + resolve）或 SSAA2（2× FBO + GPU blit）。
            let (vk, actual) =
                VkStream::new_with_aa(width as u32, height as u32, aa, render_scale)?;
            return Ok((Box::new(vk), None, actual));
        }
        #[cfg(not(feature = "vk"))]
        return Err("vk 后端未编入（本包为 gl-only 构建）".into());
    }

    // None 与显式 gl 都走 GL（默认安全后端）。
    let (gl, actual) = GlFixedRaster::new_with_aa(width, height, aa, render_scale)
        .map_err(|e| format!("gl 初始化失败: {e}"))?;
    Ok((Box::new(gl), None, actual))
}

/// 旧入口保留：读取 `BECF_RENDER_PICK`（仅兼容历史脚本/探针）。
/// 新代码请用 [`create_raster_with`]。
pub fn create_raster_from_env(
    width: i32,
    height: i32,
) -> Result<Box<dyn becf_core::raster_ext::GpuRaster>, String> {
    let pick = std::env::var("BECF_RENDER_PICK").ok();
    create_raster_with(width, height, pick.as_deref())
}

