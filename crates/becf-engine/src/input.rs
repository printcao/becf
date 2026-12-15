//! 输入状态：按键、鼠标、滚轮。游戏与编辑器共用一份。

use becf_core::math::Vec2;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    W,
    A,
    S,
    D,
    R,
    P,
    Q,
    E,
    F,
    /// Ctrl+Z（编辑器撤销）；映射需宿主把 `KeyCode::KeyZ` 转进来。
    Z,
    /// Ctrl+Y（编辑器重做）。
    Y,
    /// Delete：编辑器删除当前选中实体（Unity Delete 语义，无修饰键）。
    Delete,
    /// Backspace：Delete 的等价删除键（Unity 编辑器兼容 Backspace 删除）。
    Backspace,
    Space,
    Enter,
    Escape,
    Tab,
    Shift,
    Ctrl,
    Up,
    Down,
    Left,
    Right,
    F1,
    F2,
    F5,
    Digit1,
    Digit2,
    Digit3,
    Other,
}

#[derive(Clone, Default)]
pub struct Input {
    down: HashSet<Key>,
    pressed: HashSet<Key>,
    released: HashSet<Key>,
    pub mouse: Vec2,
    /// 帧内累计鼠标位移（逻辑像素，x 向右、y 向下）。
    ///
    /// 来源优先级：本帧若收到过**原始位移**（`DeviceEvent::MouseMotion`，见
    /// [`Input::raw_motion`]），以原始位移为准；否则退回绝对坐标差
    /// （[`Input::cursor_motion`]），后者在窗口抓取/回中时会跳变，故抓取态
    /// 下过滤大跳（[`suppress_warp`]）。脚本经 `mouse_delta/mouse_dx/mouse_dy`
    /// 读到的就是这里的值。
    pub mouse_delta: Vec2,
    /// 本帧原始位移累计（未除以 DPI 前的值由调用方换算后再传入）。
    pub raw_delta: Vec2,
    /// 本帧是否已收到原始位移；一旦收到，绝对坐标差不再计入 `mouse_delta`。
    pub raw_seen: bool,
    pub mouse_down: [bool; 3],
    pub mouse_pressed: [bool; 3],
    pub wheel: f32,
    /// 一帧内的文本输入（脚本编辑器用）
    pub text: String,
}

/// 抓取态"回中大跳"抑制：单次绝对坐标位移超过窗口短边 1/4 时判为
/// `SetCursorPos` 回中/切屏产生的伪位移，丢弃（返回零）。
///
/// 未抓取时不做过滤（窗口未锁定时大幅移动是用户真实操作）。
pub fn suppress_warp(delta: Vec2, window: (f32, f32), grabbed: bool) -> Vec2 {
    if !grabbed {
        return delta;
    }
    let short = window.0.min(window.1).max(1.0);
    if delta.x.abs() > short * 0.25 || delta.y.abs() > short * 0.25 {
        return Vec2::ZERO;
    }
    delta
}

impl Input {
    pub fn new() -> Self {
        Input::default()
    }

    pub fn begin_frame(&mut self) {
        self.pressed.clear();
        self.released.clear();
        self.mouse_pressed = [false; 3];
        self.mouse_delta = Vec2::ZERO;
        self.raw_delta = Vec2::ZERO;
        self.raw_seen = false;
        self.wheel = 0.0;
        self.text.clear();
    }

    /// 原始位移（`DeviceEvent::MouseMotion`，调用方已除以 DPI 缩放）。
    ///
    /// 本帧首次收到时先清掉此前由绝对坐标差累计的值——那部分可能是窗口
    /// 抓取回中造成的伪位移；此后本帧只认原始位移。
    pub fn raw_motion(&mut self, dx: f32, dy: f32) {
        if !self.raw_seen {
            self.mouse_delta = Vec2::ZERO;
            self.raw_seen = true;
        }
        self.raw_delta = self.raw_delta + Vec2::new(dx, dy);
        self.mouse_delta = self.raw_delta;
    }

    /// 绝对坐标差（`CursorMoved`）。`window` 为逻辑窗口尺寸，`grabbed` 为
    /// 当前是否抓取光标；抓取态下过滤回中大跳。
    ///
    /// 本帧已收到原始位移时忽略——避免同一段移动被计两次。
    pub fn cursor_motion(&mut self, delta: Vec2, window: (f32, f32), grabbed: bool) {
        if self.raw_seen {
            return;
        }
        self.mouse_delta = self.mouse_delta + suppress_warp(delta, window, grabbed);
    }

    pub fn press(&mut self, k: Key) {
        if self.down.insert(k) {
            self.pressed.insert(k);
        }
    }

    pub fn release(&mut self, k: Key) {
        if self.down.remove(&k) {
            self.released.insert(k);
        }
    }

    pub fn is_down(&self, k: Key) -> bool {
        self.down.contains(&k)
    }

    pub fn just_pressed(&self, k: Key) -> bool {
        self.pressed.contains(&k)
    }

    pub fn just_released(&self, k: Key) -> bool {
        self.released.contains(&k)
    }

    pub fn mouse_clicked(&self) -> bool {
        self.mouse_pressed[0]
    }

    pub fn mouse_right_clicked(&self) -> bool {
        self.mouse_pressed[1]
    }

    /// 轴：返回 (-1..1, -1..1)，支持 WASD 与方向键
    pub fn axis(&self) -> Vec2 {
        let mut x = 0.0;
        let mut y = 0.0;
        if self.is_down(Key::A) || self.is_down(Key::Left) {
            x -= 1.0;
        }
        if self.is_down(Key::D) || self.is_down(Key::Right) {
            x += 1.0;
        }
        if self.is_down(Key::W) || self.is_down(Key::Up) {
            y -= 1.0;
        }
        if self.is_down(Key::S) || self.is_down(Key::Down) {
            y += 1.0;
        }
        Vec2::new(x, y).normalized()
    }

    pub fn clear_all(&mut self) {
        self.down.clear();
        self.pressed.clear();
        self.released.clear();
        self.mouse_down = [false; 3];
        self.mouse_pressed = [false; 3];
        // 抓取切换/失焦时一并清位移，避免把切换瞬间的跳变带进下一帧。
        self.mouse_delta = Vec2::ZERO;
        self.raw_delta = Vec2::ZERO;
        self.raw_seen = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_motion_overrides_cursor_delta_in_same_frame() {
        let mut input = Input::new();
        input.begin_frame();
        // 先来一次绝对坐标差（可能是回中跳变）。
        input.cursor_motion(Vec2::new(300.0, -40.0), (1280.0, 760.0), true);
        // 再来原始位移：整帧只认原始值。
        input.raw_motion(4.0, -2.0);
        input.raw_motion(1.0, 1.0);
        assert_eq!(input.mouse_delta, Vec2::new(5.0, -1.0));
        // 原始位移之后的绝对坐标差不再叠加。
        input.cursor_motion(Vec2::new(10.0, 10.0), (1280.0, 760.0), true);
        assert_eq!(input.mouse_delta, Vec2::new(5.0, -1.0));
    }

    #[test]
    fn warp_jump_is_dropped_only_while_grabbed() {
        let win = (1280.0, 760.0);
        // 640px 远超窗口短边 1/4（190），判为回中伪位移。
        assert_eq!(
            suppress_warp(Vec2::new(640.0, 0.0), win, true),
            Vec2::ZERO
        );
        // 正常小幅位移保留。
        assert_eq!(
            suppress_warp(Vec2::new(7.0, -3.0), win, true),
            Vec2::new(7.0, -3.0)
        );
        // 未抓取时不过滤。
        assert_eq!(
            suppress_warp(Vec2::new(640.0, 0.0), win, false),
            Vec2::new(640.0, 0.0)
        );
    }

    #[test]
    fn cursor_only_path_accumulates_and_clears() {
        let mut input = Input::new();
        input.begin_frame();
        let win = (1280.0, 760.0);
        input.cursor_motion(Vec2::new(3.0, 4.0), win, true);
        input.cursor_motion(Vec2::new(-1.0, 2.0), win, true);
        assert_eq!(input.mouse_delta, Vec2::new(2.0, 6.0));
        input.begin_frame();
        assert_eq!(input.mouse_delta, Vec2::ZERO);
        assert!(!input.raw_seen);
    }
}
