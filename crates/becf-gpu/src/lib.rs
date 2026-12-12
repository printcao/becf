//! becf 的 GPU 渲染层。
//!
//! 平台层由引擎自带的 [`becf-platform`] 提供：
//! * Win32 隐藏窗口 / 原生句柄 / DC（GPU 上下文载体）；
//! * 仅依赖系统 user32/kernel32，不依赖任何外部私有 crate。
//!
//! 本 crate 自建 WGL 上下文与固定管线光栅，负责“屏幕空间三角形流 +
//! 逐三角 tint/深度”的扫描转换；后续 PBR / 阴影 / 后处理再升级到着色器管线。

pub mod aa;
pub mod gl_fixed;
pub mod grass_gpu;
pub mod text_atlas;
pub mod ui_batch;
#[cfg(feature = "vk")]
pub mod vk_stream;

pub use aa::{AaActual, AaMode};
pub use gl_fixed::GlFixedRaster;
#[cfg(feature = "vk")]
pub use vk_stream::VkStream;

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

