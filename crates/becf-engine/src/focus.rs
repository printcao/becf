//! G-UI：重叠层命中、UI 缩放坐标、键盘焦点与应用状态机。
//!
//! 这些类型不依赖 winit/softbuffer，可直接在集成测试中验证；
//! 实机 [`crate::app::App`] 只负责把输入和窗口缩放喂进来。

use becf_core::math::{Rect, Vec2};

/// 一个可命中的 UI 区域。`layer` 越大越靠上；禁用项不参与命中。
#[derive(Clone, Debug, PartialEq)]
pub struct HitTarget {
    pub id: String,
    pub rect: Rect,
    pub layer: u32,
    pub enabled: bool,
}

impl HitTarget {
    pub fn new(id: impl Into<String>, rect: Rect, layer: u32, enabled: bool) -> Self {
        Self {
            id: id.into(),
            rect,
            layer,
            enabled,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct HitTest {
    targets: Vec<HitTarget>,
}

impl HitTest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, target: HitTarget) {
        self.targets.push(target);
    }

    pub fn add_rect(
        &mut self,
        id: impl Into<String>,
        rect: Rect,
        layer: u32,
        enabled: bool,
    ) {
        self.add(HitTarget::new(id, rect, layer, enabled));
    }

    /// 逻辑坐标命中：同层后注册者优先，高层覆盖低层。
    pub fn top_at_logical(&self, point: Vec2) -> Option<&HitTarget> {
        self.targets
            .iter()
            .filter(|t| t.enabled && t.rect.contains(point))
            .max_by_key(|t| t.layer)
    }

    /// 物理像素坐标先除以 UI 缩放，再做逻辑命中。
    pub fn top_at_physical(&self, x: f32, y: f32, scale: f32) -> Option<&HitTarget> {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        self.top_at_logical(Vec2::new(x / scale, y / scale))
    }
}

/// 方向键导航方向（G-UI：Tab/方向/Enter/Esc）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavDir {
    Up,
    Down,
    Left,
    Right,
}

/// 键盘焦点顺序。每帧由即时控件重新注册，当前焦点按稳定 ID 保留。
#[derive(Clone, Debug, Default)]
pub struct FocusNav {
    order: Vec<String>,
    current: Option<String>,
    /// 上一帧各可聚焦控件的命中矩形（逻辑坐标），供方向键空间导航。
    rects: Vec<(String, Rect)>,
}

impl FocusNav {
    pub fn new() -> Self {
        Self::default()
    }

    /// 每帧重建可聚焦顺序，但保留当前焦点 ID。
    pub fn begin_frame(&mut self) {
        self.order.clear();
        self.rects.clear();
    }

    pub fn register(&mut self, id: &str) {
        if !self.order.iter().any(|x| x == id) {
            self.order.push(id.to_string());
        }
    }

    /// 注册控件矩形（与 [`FocusNav::register`] 同帧调用）。
    pub fn register_rect(&mut self, id: &str, rect: Rect) {
        if let Some(slot) = self.rects.iter_mut().find(|(x, _)| x == id) {
            slot.1 = rect;
        } else {
            self.rects.push((id.to_string(), rect));
        }
    }

    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }

    pub fn set_current(&mut self, id: Option<String>) {
        self.current = id;
    }

    /// 方向键空间导航：在当前焦点的上/下/左/右方向上，按“主轴距离优先、
    /// 垂直偏移次之”选最近的可聚焦控件。无矩形信息时回退到顺序导航。
    pub fn move_spatial(&mut self, dir: NavDir) -> Option<&str> {
        let Some(cur_id) = self.current.clone() else {
            return self.move_focus(false);
        };
        let Some(cur_rect) = self.rects.iter().find(|(id, _)| id == &cur_id).map(|(_, r)| *r) else {
            return self.move_focus(matches!(dir, NavDir::Up | NavDir::Left));
        };
        let c = cur_rect.center();
        let (axis, sign) = match dir {
            NavDir::Up => (1.0, -1.0),
            NavDir::Down => (1.0, 1.0),
            NavDir::Left => (0.0, -1.0),
            NavDir::Right => (0.0, 1.0),
        };
        let mut best: Option<(String, f32)> = None;
        for (id, r) in &self.rects {
            if id == &cur_id {
                continue;
            }
            let p = r.center();
            let (forward, lateral) = if axis == 1.0 {
                ((p.y - c.y) * sign, (p.x - c.x).abs())
            } else {
                ((p.x - c.x) * sign, (p.y - c.y).abs())
            };
            // 必须在目标方向上（允许 1px 容差，避免边界抖动）。
            if forward <= 1.0 {
                continue;
            }
            let score = forward + lateral * 0.35;
            // 2026-12-09 主控修复（E0382）：`best` 是 Option<(String,f32)>，
            // 不能按值 map 后再赋值给自身；改用 as_ref 只读比较。
            if best.as_ref().map(|(_, s)| score < *s).unwrap_or(true) {
                best = Some((id.clone(), score));
            }
        }
        if let Some((id, _)) = best {
            self.current = Some(id);
            self.current.as_deref()
        } else {
            None
        }
    }

    /// Tab 向前、Shift+Tab 向后；空列表不产生焦点。
    pub fn move_focus(&mut self, reverse: bool) -> Option<&str> {
        if self.order.is_empty() {
            self.current = None;
            return None;
        }

        let next_index = match &self.current {
            Some(current) => {
                let pos = self.order.iter().position(|x| x == current);
                match (pos, reverse) {
                    (Some(i), false) => (i + 1) % self.order.len(),
                    (Some(i), true) => (i + self.order.len() - 1) % self.order.len(),
                    (None, false) => 0,
                    (None, true) => self.order.len() - 1,
                }
            }
            None => if reverse {
                self.order.len() - 1
            } else {
                0
            },
        };

        self.current = Some(self.order[next_index].clone());
        self.current.as_deref()
    }

    pub fn activate(&self, enter_pressed: bool) -> bool {
        enter_pressed && self.current.is_some()
    }
}

/// 编辑器/游戏/暂停/结算状态机。
///
/// 结算页由游戏侧通过 `FrameCtx.request_settlement` 请求；当前 engine 尚未上报，
/// 因此该状态只提供宿主能力与测试，不宣称已有实机结算流程。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppMode {
    #[default]
    Editor,
    Playing,
    Paused,
    Settlement,
}

impl AppMode {
    pub fn is_editor(self) -> bool {
        matches!(self, AppMode::Editor)
    }

    pub fn is_game(self) -> bool {
        matches!(self, AppMode::Playing | AppMode::Paused | AppMode::Settlement)
    }

    pub fn enter_play(&mut self) {
        *self = AppMode::Playing;
    }

    pub fn pause(&mut self) {
        if matches!(self, AppMode::Playing) {
            *self = AppMode::Paused;
        }
    }

    pub fn resume(&mut self) {
        if matches!(self, AppMode::Paused) {
            *self = AppMode::Playing;
        }
    }

    pub fn settle(&mut self) {
        if matches!(self, AppMode::Playing | AppMode::Paused) {
            *self = AppMode::Settlement;
        }
    }

    pub fn exit_to_editor(&mut self) {
        *self = AppMode::Editor;
    }

    pub fn toggle_pause(&mut self) {
        match self {
            AppMode::Playing => *self = AppMode::Paused,
            AppMode::Paused => *self = AppMode::Playing,
            AppMode::Editor | AppMode::Settlement => {}
        }
    }

    /// Esc：游戏/暂停/结算都可回编辑器；编辑器内 Esc 不做状态跳转。
    pub fn escape_to_editor(&mut self) -> bool {
        if self.is_game() {
            self.exit_to_editor();
            true
        } else {
            false
        }
    }
}

/// 按钮回调计数模型：用于无窗口环境下验证“点击/键盘激活确实产生回调”。
#[derive(Clone, Debug, Default)]
pub struct ButtonCounter {
    pub clicks: u32,
    pub disabled_clicks: u32,
}

impl ButtonCounter {
    pub fn click(&mut self, enabled: bool) -> bool {
        if enabled {
            self.clicks += 1;
            true
        } else {
            self.disabled_clicks += 1;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_layers_and_scale_hit_topmost() {
        let mut hits = HitTest::new();
        hits.add_rect("back", Rect::new(0.0, 0.0, 100.0, 100.0), 0, true);
        hits.add_rect("modal", Rect::new(40.0, 40.0, 40.0, 40.0), 10, true);
        hits.add_rect("disabled", Rect::new(50.0, 50.0, 20.0, 20.0), 20, false);

        assert_eq!(
            hits.top_at_logical(Vec2::new(50.0, 50.0)).unwrap().id,
            "modal"
        );
        assert_eq!(
            hits.top_at_physical(62.5, 62.5, 1.25).unwrap().id,
            "modal"
        );
        assert_eq!(
            hits.top_at_logical(Vec2::new(10.0, 10.0)).unwrap().id,
            "back"
        );
    }

    #[test]
    fn tab_cycles_and_enter_activates_focus() {
        let mut nav = FocusNav::new();
        nav.register("play");
        nav.register("pause");
        nav.register("exit");

        assert_eq!(nav.move_focus(false), Some("play"));
        assert_eq!(nav.move_focus(false), Some("pause"));
        assert_eq!(nav.move_focus(false), Some("exit"));
        assert_eq!(nav.move_focus(false), Some("play"));
        assert_eq!(nav.move_focus(true), Some("exit"));
        assert!(nav.activate(true));
    }

    #[test]
    fn escape_from_pause_returns_editor_without_deadlock() {
        let mut mode = AppMode::Editor;
        mode.enter_play();
        mode.pause();
        assert_eq!(mode, AppMode::Paused);
        assert!(mode.escape_to_editor());
        assert_eq!(mode, AppMode::Editor);
        assert!(!mode.escape_to_editor());
    }

    #[test]
    fn pause_resume_and_settlement_transitions_are_valid() {
        let mut mode = AppMode::Playing;
        mode.toggle_pause();
        assert_eq!(mode, AppMode::Paused);
        mode.resume();
        assert_eq!(mode, AppMode::Playing);
        mode.settle();
        assert_eq!(mode, AppMode::Settlement);
        mode.exit_to_editor();
        assert_eq!(mode, AppMode::Editor);
    }

    #[test]
    fn spatial_arrow_navigation_picks_nearest_in_direction() {
        let mut nav = FocusNav::new();
        // 2×2 网格：A(0,0) B(100,0) C(0,100) D(100,100)。
        for (id, x, y) in [("a", 0.0, 0.0), ("b", 100.0, 0.0), ("c", 0.0, 100.0), ("d", 100.0, 100.0)] {
            nav.register(id);
            nav.register_rect(id, Rect::new(x, y, 40.0, 20.0));
        }
        nav.set_current(Some("a".into()));
        // 左上角：左/上无候选。
        assert_eq!(nav.move_spatial(NavDir::Left), None);
        assert_eq!(nav.move_spatial(NavDir::Up), None);
        assert_eq!(nav.move_spatial(NavDir::Right), Some("b"));
        assert_eq!(nav.move_spatial(NavDir::Down), Some("d"));
        // d 的左是 c；到 c 后上是 a。
        assert_eq!(nav.move_spatial(NavDir::Left), Some("c"));
        assert_eq!(nav.move_spatial(NavDir::Up), Some("a"));
    }

    #[test]
    fn disabled_button_does_not_increment_callback() {
        let mut counter = ButtonCounter::default();
        assert!(!counter.click(false));
        assert_eq!(counter.clicks, 0);
        assert_eq!(counter.disabled_clicks, 1);
        assert!(counter.click(true));
        assert_eq!(counter.clicks, 1);
    }
}
