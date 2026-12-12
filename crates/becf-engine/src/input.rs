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
    pub mouse_delta: Vec2,
    pub mouse_down: [bool; 3],
    pub mouse_pressed: [bool; 3],
    pub wheel: f32,
    /// 一帧内的文本输入（脚本编辑器用）
    pub text: String,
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
        self.wheel = 0.0;
        self.text.clear();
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
    }
}
