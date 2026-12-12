//! B 组编辑器面板拖拽：默认比例、最小/最大尺寸、拖拽 clamp 与状态机。

use becf_core::math::Vec2;
use becf_engine::editor::{
    dragged_panel_size, layout_with_sizes, PanelDrag, PanelDragState, PanelSizes,
    BOTTOM_PANEL_MAX_H, BOTTOM_PANEL_MIN_H, LEFT_PANEL_MAX_W, LEFT_PANEL_MIN_W,
    RIGHT_PANEL_MAX_W, RIGHT_PANEL_MIN_W,
};

#[test]
fn default_layout_keeps_original_proportions() {
    let l = layout_with_sizes(1280.0, 800.0, PanelSizes::default());

    assert!((l.left.w - 268.8).abs() < 0.01);
    assert!((l.right.w - 307.2).abs() < 0.01);
    assert!((l.bottom.h - 208.0).abs() < 0.01);
    assert!(l.center.w > 100.0);
}

#[test]
fn explicit_sizes_are_clamped_to_existing_minimums() {
    let l = layout_with_sizes(
        1280.0,
        800.0,
        PanelSizes {
            left_w: Some(10.0),
            right_w: Some(10.0),
            bottom_h: Some(10.0),
        },
    );

    assert_eq!(l.left.w, LEFT_PANEL_MIN_W);
    assert_eq!(l.right.w, RIGHT_PANEL_MIN_W);
    assert_eq!(l.bottom.h, BOTTOM_PANEL_MIN_H);
}

#[test]
fn explicit_sizes_are_clamped_to_existing_maximums() {
    let l = layout_with_sizes(
        1920.0,
        1080.0,
        PanelSizes {
            left_w: Some(9999.0),
            right_w: Some(9999.0),
            bottom_h: Some(9999.0),
        },
    );

    assert_eq!(l.left.w, LEFT_PANEL_MAX_W);
    assert_eq!(l.right.w, RIGHT_PANEL_MAX_W);
    assert_eq!(l.bottom.h, BOTTOM_PANEL_MAX_H);
}

#[test]
fn dragged_left_width_follows_mouse_and_clamps() {
    let within = dragged_panel_size(
        PanelDrag::Left,
        Vec2::new(250.0, 100.0),
        1280.0,
        800.0,
        268.8,
        307.2,
    );
    assert!((within - 246.0).abs() < 0.01);

    let too_small = dragged_panel_size(
        PanelDrag::Left,
        Vec2::new(10.0, 100.0),
        1280.0,
        800.0,
        268.8,
        307.2,
    );
    assert_eq!(too_small, LEFT_PANEL_MIN_W);

    let too_large = dragged_panel_size(
        PanelDrag::Left,
        Vec2::new(900.0, 100.0),
        1280.0,
        800.0,
        268.8,
        307.2,
    );
    assert_eq!(too_large, LEFT_PANEL_MAX_W);
}

#[test]
fn dragged_right_width_follows_mouse_and_clamps() {
    let within = dragged_panel_size(
        PanelDrag::Right,
        Vec2::new(1000.0, 100.0),
        1280.0,
        800.0,
        268.8,
        307.2,
    );
    assert!((within - 276.0).abs() < 0.01);

    let too_small = dragged_panel_size(
        PanelDrag::Right,
        Vec2::new(1270.0, 100.0),
        1280.0,
        800.0,
        268.8,
        307.2,
    );
    assert_eq!(too_small, RIGHT_PANEL_MIN_W);

    let too_large = dragged_panel_size(
        PanelDrag::Right,
        Vec2::new(700.0, 100.0),
        1280.0,
        800.0,
        268.8,
        307.2,
    );
    assert_eq!(too_large, RIGHT_PANEL_MAX_W);
}

#[test]
fn dragged_bottom_height_follows_mouse_and_clamps() {
    let within = dragged_panel_size(
        PanelDrag::Bottom,
        Vec2::new(640.0, 650.0),
        1280.0,
        800.0,
        268.8,
        307.2,
    );
    assert!((within - 122.0).abs() < 0.01);

    let too_small = dragged_panel_size(
        PanelDrag::Bottom,
        Vec2::new(640.0, 700.0),
        1280.0,
        800.0,
        268.8,
        307.2,
    );
    assert_eq!(too_small, BOTTOM_PANEL_MIN_H);

    let too_large = dragged_panel_size(
        PanelDrag::Bottom,
        Vec2::new(640.0, 300.0),
        1280.0,
        800.0,
        268.8,
        307.2,
    );
    assert_eq!(too_large, BOTTOM_PANEL_MAX_H);
}

#[test]
fn drag_state_begins_and_ends() {
    let mut state = PanelDragState::default();
    assert_eq!(state.active, None);

    state.begin(PanelDrag::Bottom);
    assert_eq!(state.active, Some(PanelDrag::Bottom));

    state.end();
    assert_eq!(state.active, None);
}

#[test]
fn minimum_window_keeps_center_viewport_positive() {
    let l = layout_with_sizes(880.0, 560.0, PanelSizes::default());
    assert!(l.center.w >= 100.0);
    assert!(l.center.h >= 80.0);
    assert!(l.left.right() <= l.right.x);
}
