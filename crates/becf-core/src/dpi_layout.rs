//! C18 高 DPI / HUD 锚点布局纯函数（G17）。
//!
//! 真机 `scale_factor` 由 `becf-engine` 在 `sync_size` 经 winit 探测并打印
//! `[dpi-probe]`；本模块只放可离线单测的换算/锚点逻辑，不读系统 API。
//! 禁止用 `--render-scale` 冒充系统 DPI：`render_scale` 是渲染超采样倍率，
//! 与显示器缩放是两个量（见 `app.rs::sync_size` 中 `scale = dpi / render_scale`）。

/// HUD 锚点统一缩放：`min(w/design_w, h/design_h)`（G17：不整体拉伸、贴边）。
///
/// 设计尺寸非正时回退 1.0，避免除零/负缩放。
#[inline]
pub fn hud_anchor_scale(w: f32, h: f32, design_w: f32, design_h: f32) -> f32 {
    if design_w <= 0.0 || design_h <= 0.0 {
        return 1.0;
    }
    (w / design_w).min(h / design_h)
}

/// engine HUD 原始 `unit()` 口径（`hud_ui.rs:42`，出处 style.js:262）：
/// `max(0.6, min(w/1280, h/720))`，只有下限 0.6、无上限。
#[inline]
pub fn engine_hud_unit(w: f32, h: f32) -> f32 {
    hud_anchor_scale(w, h, 1280.0, 720.0).max(0.6)
}

/// 物理像素 → 逻辑像素（除以 winit `scale_factor`）。scale<=0 时按 1.0 处理。
#[inline]
pub fn physical_to_logical(physical: u32, scale_factor: f32) -> f32 {
    let s = if scale_factor > 0.0 { scale_factor } else { 1.0 };
    physical as f32 / s
}

/// 逻辑像素 → 物理像素（四舍五入，至少 1）。
#[inline]
pub fn logical_to_physical(logical: f32, scale_factor: f32) -> u32 {
    let s = if scale_factor > 0.0 { scale_factor } else { 1.0 };
    (logical * s).round().max(1.0) as u32
}

/// 给定逻辑客户区与 scale，返回物理客户区宽高（winit `inner_size` 口径）。
#[inline]
pub fn logical_size_to_physical(lw: f32, lh: f32, scale_factor: f32) -> (u32, u32) {
    (
        logical_to_physical(lw, scale_factor),
        logical_to_physical(lh, scale_factor),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_scale_uses_min_and_never_stretches() {
        // 16:9 与设计一致 → 1.0。
        assert!((hud_anchor_scale(1280.0, 720.0, 1280.0, 720.0) - 1.0).abs() < 1e-6);
        // 更宽的 21:9：按高度缩放，宽度方向留边，不拉伸。
        let s = hud_anchor_scale(2560.0, 1080.0, 1280.0, 720.0);
        assert!((s - 1080.0 / 720.0).abs() < 1e-6);
        // 更窄的 4:3：按宽度缩放。
        let s2 = hud_anchor_scale(1024.0, 768.0, 1280.0, 720.0);
        assert!((s2 - 1024.0 / 1280.0).abs() < 1e-6);
        // 非法设计尺寸回退 1.0。
        assert_eq!(hud_anchor_scale(100.0, 100.0, 0.0, 720.0), 1.0);
    }

    #[test]
    fn engine_unit_floor_06_and_no_upper_cap() {
        // 极小窗口被下限 0.6 托住（style.js:262）。
        assert_eq!(engine_hud_unit(320.0, 180.0), 0.6);
        // 1280x720 为 1.0。
        assert!((engine_hud_unit(1280.0, 720.0) - 1.0).abs() < 1e-6);
        // 超大窗口不设上限（C17 已移除自加上界）。
        assert!((engine_hud_unit(3840.0, 2160.0) - 3.0).abs() < 1e-6);
    }

    #[test]
    fn physical_logical_roundtrip_at_common_scales() {
        for scale in [1.0_f32, 1.25, 1.5, 2.0] {
            for logical in [1280.0_f32, 720.0, 1920.0, 1080.0] {
                let phys = logical_to_physical(logical, scale);
                let back = physical_to_logical(phys, scale);
                // 四舍五入误差 ≤ 0.5 物理像素对应的逻辑量。
                assert!((back - logical).abs() <= 0.5 / scale + 1e-3);
            }
        }
        // 150% 缩放：1280 逻辑 → 1920 物理。
        assert_eq!(logical_to_physical(1280.0, 1.5), 1920);
        assert_eq!(physical_to_logical(1920, 1.5) as u32, 1280);
        // 200%。
        assert_eq!(logical_to_physical(1280.0, 2.0), 2560);
        // 非法 scale 不 panic，按 1.0。
        assert_eq!(logical_to_physical(1280.0, 0.0), 1280);
    }

    #[test]
    fn render_scale_does_not_shrink_displayed_hud() {
        // 物理客户区固定 1600x900、系统 dpi=1.0；--render-scale(rs) 只让帧缓冲
        // 超采样（editor_logical_size: fb=physical*rs/dpi）。HUD 按 fb 像素绘制，
        // 呈现时 fb 缩回物理窗口，因此 HUD 相对窗口的显示缩放 = unit(fb)/rs，
        // 必须与 rs=1 相同（HUD 不随超采样缩小）。
        // 注：engine 实际用 hud_ui::unit（hud_ui.rs:42-45），与本函数同公式。
        let (pw, ph) = (1600.0_f32, 900.0_f32);
        let base = engine_hud_unit(pw, ph);
        assert!((base - 1.25).abs() < 1e-6);
        for rs in [1.0_f32, 1.5, 2.0] {
            let fw = pw * rs;
            let fh = ph * rs;
            let unit_fb = engine_hud_unit(fw, fh);
            let displayed = unit_fb / rs;
            assert!(
                (displayed - base).abs() < 1e-4,
                "rs={rs} displayed={displayed} base={base}"
            );
            // fb 确实随 rs 放大（超采样），而不是固定 1280x720。
            assert!((fw - pw * rs).abs() < 1e-3);
        }
    }
}
