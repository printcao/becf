//! G16 抗锯齿档位（`render.aa` / `--aa`）与实际协商结果。
//!
//! 口径（`docs/验收/00-验收总纲.md` G16）：
//! * `off`：不申请 MSAA，几何边缘为二元台阶（对照档）。
//! * `msaa4`（默认）/ `msaa8`：经 `WGL_ARB_pixel_format` 申请多重采样，
//!   覆盖 3D 几何 pass + 深度缓冲 + 反向壳描边；驱动可能降级到更低采样数。
//! * `ssaa2`：MSAA 不可用或显式选择时，按客户区 2× 渲到带深度的 FBO，
//!   再由 GPU 全屏 blit/线性下采样（**禁止 CPU 下采样**）。
//!
//! 本模块只放纯逻辑（解析/采样数/报告映射）；Win32/WGL 协商与 FBO 在
//! [`crate::gl_fixed`] 内，失败一律降级并把原因写进 `note`，不 panic、不伪造采样数。

use becf_core::render_report::AaReport;

/// 抗锯齿请求档。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AaMode {
    Off,
    Msaa4,
    Msaa8,
    Ssaa2,
}

impl AaMode {
    /// 解析配置/CLI 字符串。接受 `off|msaa4|msaa8|ssaa2` 与历史别名
    /// `none/0/4/8/2x/msaa`；未知值返回 `None`（调用方保留默认并告警）。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "0" | "false" => Some(Self::Off),
            "msaa4" | "4" | "msaa" | "msaa_4" => Some(Self::Msaa4),
            "msaa8" | "8" | "msaa_8" => Some(Self::Msaa8),
            "ssaa2" | "ssaa" | "2x" | "ssaa_2" => Some(Self::Ssaa2),
            _ => None,
        }
    }

    /// 规范字符串（写入日志/JSON）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Msaa4 => "msaa4",
            Self::Msaa8 => "msaa8",
            Self::Ssaa2 => "ssaa2",
        }
    }

    /// 申请的颜色/深度采样数（SSAA 与 off 不通过默认帧缓冲 MSAA，返回 0）。
    pub fn requested_samples(self) -> u32 {
        match self {
            Self::Msaa4 => 4,
            Self::Msaa8 => 8,
            Self::Off | Self::Ssaa2 => 0,
        }
    }

    /// 超采样倍数（仅 SSAA）。
    pub fn supersample(self) -> u32 {
        match self {
            Self::Ssaa2 => 2,
            _ => 1,
        }
    }

    /// 是否走 FBO 超采样路径。
    pub fn is_ssaa(self) -> bool {
        matches!(self, Self::Ssaa2)
    }
}

impl Default for AaMode {
    /// G16 默认 `msaa4`。
    fn default() -> Self {
        Self::Msaa4
    }
}

/// 后端实际协商结果（由 GL 上下文创建后填充）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AaActual {
    /// 实际生效档（可能因驱动降级/失败而与请求不同）。
    pub active: AaMode,
    /// 默认帧缓冲实际颜色采样数（0=无 MSAA）。
    pub samples: u32,
    /// 深度缓冲采样数（MSAA 时与颜色一致；非 MSAA 为 1）。
    pub depth_samples: u32,
    /// 是否使用 SSAA FBO。
    pub ssaa: bool,
    /// 协商/降级说明（可空）。
    pub note: Option<String>,
}

impl AaActual {
    /// 映射成抓帧 JSON 的 `render` 报告 DTO。
    pub fn to_report(&self, requested: AaMode, render_scale: f32) -> AaReport {
        AaReport {
            requested: Some(requested.as_str().to_string()),
            active: Some(self.active.as_str().to_string()),
            samples: Some(self.samples),
            render_scale: Some(render_scale),
            depth_samples: Some(self.depth_samples),
            ssaa: Some(self.ssaa),
            note: self.note.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_modes_and_aliases() {
        assert_eq!(AaMode::parse("off"), Some(AaMode::Off));
        assert_eq!(AaMode::parse("MSAA4"), Some(AaMode::Msaa4));
        assert_eq!(AaMode::parse(" msaa8 "), Some(AaMode::Msaa8));
        assert_eq!(AaMode::parse("ssaa2"), Some(AaMode::Ssaa2));
        assert_eq!(AaMode::parse("2x"), Some(AaMode::Ssaa2));
        assert_eq!(AaMode::parse("bogus"), None);
    }

    #[test]
    fn sample_and_supersample_numbers() {
        assert_eq!(AaMode::Msaa4.requested_samples(), 4);
        assert_eq!(AaMode::Msaa8.requested_samples(), 8);
        assert_eq!(AaMode::Off.requested_samples(), 0);
        assert_eq!(AaMode::Ssaa2.supersample(), 2);
        assert_eq!(AaMode::Msaa4.supersample(), 1);
        assert!(AaMode::Ssaa2.is_ssaa());
        assert!(!AaMode::Msaa4.is_ssaa());
    }

    #[test]
    fn default_is_msaa4() {
        assert_eq!(AaMode::default(), AaMode::Msaa4);
    }

    #[test]
    fn report_carries_actual_values() {
        let a = AaActual {
            active: AaMode::Msaa4,
            samples: 4,
            depth_samples: 4,
            ssaa: false,
            note: None,
        };
        let r = a.to_report(AaMode::Msaa8, 1.0);
        assert_eq!(r.requested.as_deref(), Some("msaa8"));
        assert_eq!(r.active.as_deref(), Some("msaa4"));
        assert_eq!(r.samples, Some(4));
        assert_eq!(r.depth_samples, Some(4));
        assert_eq!(r.render_scale, Some(1.0));
        assert_eq!(r.ssaa, Some(false));
    }
}
