//! B 线第 12 轮：编辑器视口相机纯逻辑（滚轮缩放 / 中右键拖拽 / 点击阈值）。
//!
//! 这里只验证引擎侧状态机，不伪造世界变换。

use becf_core::math::Vec2;
use becf_engine::editor::ViewportCam;

#[test]
fn wheel_zooms_and_clamps() {
    let mut cam = ViewportCam::default();
    assert_eq!(cam.zoom, 1.0);

    // 连续向一个方向滚动，缩放单调变化且被钳在 [0.25, 4.0]。
    let mut prev = cam.zoom;
    for _ in 0..40 {
        cam.wheel(1.0);
        assert!(cam.zoom <= prev + 1e-6, "滚轮方向应单调");
        assert!(cam.zoom >= 0.25);
        prev = cam.zoom;
    }
    assert_eq!(cam.zoom, 0.25);

    for _ in 0..80 {
        cam.wheel(-1.0);
        assert!(cam.zoom <= 4.0);
    }
    assert_eq!(cam.zoom, 4.0);
}

#[test]
fn right_drag_in_3d_orbits_and_clamps_pitch() {
    let mut cam = ViewportCam::default();
    cam.begin_drag(1, Vec2::new(100.0, 100.0));
    // 向右下拖：yaw 减小、pitch 增大（game.rs:773-775 同口径）。
    cam.drag(Vec2::new(140.0, 130.0), 40.0, 30.0, true);
    assert!(cam.yaw < 0.0);
    assert!(cam.pitch > 0.6);

    // 俯仰钳制在 0.12..1.25。
    for _ in 0..50 {
        cam.drag(Vec2::new(140.0, 200.0), 0.0, 40.0, true);
    }
    assert!(cam.pitch <= 1.25 + 1e-6);
    assert!(cam.pitch >= 0.12 - 1e-6);
    // 位移超过阈值，结束时判定为拖拽而非单击。
    assert!(!cam.end_drag());
}

#[test]
fn middle_drag_pans_in_2d() {
    let mut cam = ViewportCam::default();
    cam.begin_drag(2, Vec2::new(50.0, 50.0));
    cam.drag(Vec2::new(80.0, 60.0), 30.0, 10.0, false);
    assert_eq!(cam.pan_x, 30.0);
    assert_eq!(cam.pan_y, 10.0);
    assert!(!cam.end_drag());
}

#[test]
fn tiny_press_is_a_click_not_a_drag() {
    let mut cam = ViewportCam::default();
    cam.begin_drag(0, Vec2::new(10.0, 10.0));
    cam.drag(Vec2::new(11.0, 10.0), 1.0, 0.0, false);
    assert!(cam.end_drag());
    assert_eq!(cam.drag_button, None);
}

#[test]
fn reset_restores_defaults() {
    let mut cam = ViewportCam::default();
    cam.wheel(-3.0);
    cam.begin_drag(1, Vec2::ZERO);
    cam.drag(Vec2::new(10.0, 10.0), 10.0, 10.0, true);
    cam.reset();
    assert_eq!(cam.zoom, 1.0);
    assert_eq!(cam.pan_x, 0.0);
    assert_eq!(cam.drag_button, None);
}
