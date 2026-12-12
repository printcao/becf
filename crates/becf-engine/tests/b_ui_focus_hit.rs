//! B 线第 12 轮：G-UI 命中测试（重叠层/缩放/禁用）、键盘方向导航、Esc 返回。

use becf_core::math::{Rect, Vec2};
use becf_engine::focus::{AppMode, FocusNav, HitTest, NavDir};

#[test]
fn hit_test_uses_top_layer_and_skips_disabled() {
    let mut hits = HitTest::new();
    hits.add_rect("base", Rect::new(0.0, 0.0, 200.0, 200.0), 0, true);
    hits.add_rect("modal", Rect::new(50.0, 50.0, 100.0, 100.0), 10, true);
    // 高层但禁用：不得命中，应回落到 modal。
    hits.add_rect("disabled_top", Rect::new(60.0, 60.0, 40.0, 40.0), 20, false);

    let p = Vec2::new(70.0, 70.0);
    assert_eq!(hits.top_at_logical(p).unwrap().id, "modal");
    // 模态外的点命中 base。
    assert_eq!(hits.top_at_logical(Vec2::new(10.0, 10.0)).unwrap().id, "base");
    // 完全不在任何矩形内。
    assert!(hits.top_at_logical(Vec2::new(300.0, 300.0)).is_none());
}

#[test]
fn physical_coordinates_are_scaled_before_hit() {
    let mut hits = HitTest::new();
    hits.add_rect("btn", Rect::new(0.0, 0.0, 100.0, 40.0), 0, true);
    // 1.5x 缩放：物理 (120,30) → 逻辑 (80,20)，命中。
    assert_eq!(
        hits.top_at_physical(120.0, 30.0, 1.5).unwrap().id,
        "btn"
    );
    // 非法缩放回退 1.0，物理 (120,30) 超出逻辑宽 100，不命中。
    assert!(hits.top_at_physical(120.0, 30.0, 0.0).is_none());
}

#[test]
fn spatial_arrow_navigation_moves_between_controls() {
    let mut nav = FocusNav::new();
    // 横向一排三个按钮。
    for (id, x) in [("a", 0.0), ("b", 120.0), ("c", 240.0)] {
        nav.register(id);
        nav.register_rect(id, Rect::new(x, 0.0, 80.0, 32.0));
    }
    nav.set_current(Some("a".into()));
    assert_eq!(nav.move_spatial(NavDir::Right), Some("b"));
    assert_eq!(nav.move_spatial(NavDir::Right), Some("c"));
    assert_eq!(nav.move_spatial(NavDir::Right), None);
    assert_eq!(nav.move_spatial(NavDir::Left), Some("b"));
}

#[test]
fn tab_cycles_and_enter_activates() {
    let mut nav = FocusNav::new();
    nav.register("play");
    nav.register("caps");
    assert_eq!(nav.move_focus(false), Some("play"));
    assert_eq!(nav.move_focus(false), Some("caps"));
    assert_eq!(nav.move_focus(false), Some("play"));
    assert!(nav.activate(true));
    assert!(!nav.activate(false));
}

#[test]
fn esc_returns_from_game_modes_but_not_editor() {
    let mut mode = AppMode::Playing;
    assert!(mode.escape_to_editor());
    assert_eq!(mode, AppMode::Editor);

    let mut paused = AppMode::Paused;
    assert!(paused.escape_to_editor());
    assert_eq!(paused, AppMode::Editor);

    let mut editor = AppMode::Editor;
    assert!(!editor.escape_to_editor());
    assert_eq!(editor, AppMode::Editor);
}
