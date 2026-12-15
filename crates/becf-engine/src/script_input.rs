//! 脚本可见的输入快照（2026-12-13）。
//!
//! 背景：`SceneRuntime` 的宿主函数只操作实体/UI，脚本拿不到键盘。C#/BECF 玩法
//! 需要读输入，所以由**游戏宿主**每帧在调用 `SceneRuntime::update` 之前把
//! `FrameCtx::input` 放进这里，脚本再通过宿主函数 `key_down` / `key_pressed` /
//! `key_axis` 读取。
//!
//! 语义（照 Unity）：`key_down` = 按住；`key_pressed` = 本帧刚按下。
//! 没有设置快照时一律返回 false / 0（不 panic，不假装有输入）。

use std::cell::RefCell;

use crate::input::{Input, Key};

thread_local! {
    static CURRENT: RefCell<Option<Input>> = const { RefCell::new(None) };
}

/// 由宿主每帧调用：把当前帧输入快照交给脚本层。
pub fn set(input: &Input) {
    CURRENT.with(|c| *c.borrow_mut() = Some(input.clone()));
}

/// 清空快照（离开 Play / 抓帧结束）。
pub fn clear() {
    CURRENT.with(|c| *c.borrow_mut() = None);
}

/// 是否有快照。
pub fn has_snapshot() -> bool {
    CURRENT.with(|c| c.borrow().is_some())
}

/// 按键名 → [`Key`]。大小写不敏感；支持 `w/a/s/d`、方向键、空格等。
pub fn key_from_name(name: &str) -> Option<Key> {
    let n = name.trim().to_ascii_lowercase();
    Some(match n.as_str() {
        "w" => Key::W,
        "a" => Key::A,
        "s" => Key::S,
        "d" => Key::D,
        "r" => Key::R,
        "p" => Key::P,
        "q" => Key::Q,
        "e" => Key::E,
        "f" => Key::F,
        "z" => Key::Z,
        "y" => Key::Y,
        "space" | " " => Key::Space,
        "enter" | "return" => Key::Enter,
        "escape" | "esc" => Key::Escape,
        "tab" => Key::Tab,
        "shift" => Key::Shift,
        "ctrl" | "control" => Key::Ctrl,
        "up" => Key::Up,
        "down" => Key::Down,
        "left" => Key::Left,
        "right" => Key::Right,
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f5" => Key::F5,
        "1" => Key::Digit1,
        "2" => Key::Digit2,
        "3" => Key::Digit3,
        "delete" => Key::Delete,
        "backspace" => Key::Backspace,
        _ => return None,
    })
}

/// 按住。
pub fn key_down(name: &str) -> bool {
    let Some(k) = key_from_name(name) else {
        return false;
    };
    CURRENT.with(|c| c.borrow().as_ref().map(|i| i.is_down(k)).unwrap_or(false))
}

/// 本帧刚按下。
pub fn key_pressed(name: &str) -> bool {
    let Some(k) = key_from_name(name) else {
        return false;
    };
    CURRENT.with(|c| c.borrow().as_ref().map(|i| i.just_pressed(k)).unwrap_or(false))
}

/// 鼠标按键名 → 下标（0=左键，1=右键，2=中键）。大小写不敏感。
///
/// 接受 `left`/`l`/`0`、`right`/`r`/`1`、`middle`/`m`/`2`。
pub fn mouse_button_from_name(name: &str) -> Option<usize> {
    match name.trim().to_ascii_lowercase().as_str() {
        "left" | "l" | "0" => Some(0),
        "right" | "r" | "1" => Some(1),
        "middle" | "m" | "2" => Some(2),
        _ => None,
    }
}

/// 鼠标按键按住（Unity `Input.GetMouseButton`）。`button`：0 左 / 1 右 / 2 中。
pub fn mouse_down(button: usize) -> bool {
    if button > 2 {
        return false;
    }
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .map(|i| i.mouse_down[button])
            .unwrap_or(false)
    })
}

/// 鼠标按键本帧刚按下（Unity `Input.GetMouseButtonDown`）。
pub fn mouse_pressed(button: usize) -> bool {
    if button > 2 {
        return false;
    }
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .map(|i| i.mouse_pressed[button])
            .unwrap_or(false)
    })
}

/// 左键本帧刚按下（管道小鸟扇翅最常用的入口）。
pub fn mouse_clicked() -> bool {
    mouse_pressed(0)
}

/// 鼠标在游戏视口中的坐标（像素，左上原点；与 UI 命中同一坐标系）。
pub fn mouse_position() -> [f64; 2] {
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .map(|i| [i.mouse.x as f64, i.mouse.y as f64])
            .unwrap_or([0.0, 0.0])
    })
}

/// 本帧鼠标位移 `[dx, dy]`（逻辑像素，x 向右 / y 向下）。
///
/// 来源由引擎决定：Play 抓取态优先 `DeviceEvent::MouseMotion` 原始位移
/// （不受窗口回中/裁剪影响），否则退回绝对坐标差并过滤回中大跳。FPS 的
/// 视角转向只用这个值，不要用 `mouse_pos` 的差值自己算——回中会跳一下。
pub fn mouse_delta() -> [f64; 2] {
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .map(|i| [i.mouse_delta.x as f64, i.mouse_delta.y as f64])
            .unwrap_or([0.0, 0.0])
    })
}

/// 轴：`x` → A/D 或 ←/→；`y` → W/S 或 ↑/↓。返回 -1/0/1。
pub fn key_axis(axis: &str) -> f64 {
    let (neg, pos) = match axis.trim().to_ascii_lowercase().as_str() {
        "x" => (Key::A, Key::D),
        "y" => (Key::S, Key::W),
        _ => return 0.0,
    };
    let (neg_alt, pos_alt) = match axis.trim().to_ascii_lowercase().as_str() {
        "x" => (Key::Left, Key::Right),
        "y" => (Key::Down, Key::Up),
        _ => return 0.0,
    };
    let mut v = 0.0;
    CURRENT.with(|c| {
        if let Some(i) = c.borrow().as_ref() {
            if i.is_down(neg) || i.is_down(neg_alt) {
                v -= 1.0;
            }
            if i.is_down(pos) || i.is_down(pos_alt) {
                v += 1.0;
            }
        }
    });
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_snapshot_everything_is_false() {
        clear();
        assert!(!key_down("w"));
        assert!(!key_pressed("space"));
        assert_eq!(key_axis("x"), 0.0);
        assert!(!has_snapshot());
    }

    #[test]
    fn snapshot_reads_down_and_pressed() {
        let mut input = Input::new();
        input.begin_frame();
        input.press(Key::D);
        set(&input);
        assert!(key_down("d"));
        assert!(key_pressed("d"));
        assert_eq!(key_axis("x"), 1.0);
        // 下一帧未再 press：仍按住，但不再是“刚按下”。
        let mut next = input.clone();
        next.begin_frame();
        set(&next);
        assert!(key_down("d"));
        assert!(!key_pressed("d"));
        clear();
    }

    #[test]
    fn unknown_key_is_false_not_panic() {
        set(&Input::new());
        assert!(!key_down("nope"));
        assert!(!key_pressed(""));
        clear();
    }

    #[test]
    fn mouse_left_down_and_pressed_are_readable() {
        let mut input = Input::new();
        input.begin_frame();
        input.mouse_down[0] = true;
        input.mouse_pressed[0] = true;
        input.mouse.x = 320.0;
        input.mouse.y = 240.0;
        set(&input);
        assert!(mouse_down(0));
        assert!(mouse_pressed(0));
        assert!(mouse_clicked());
        assert!(!mouse_down(1));
        assert_eq!(mouse_position(), [320.0, 240.0]);
        assert_eq!(mouse_button_from_name("left"), Some(0));
        assert_eq!(mouse_button_from_name("Right"), Some(1));
        assert_eq!(mouse_button_from_name("middle"), Some(2));
        assert_eq!(mouse_button_from_name("nope"), None);

        // 下一帧：仍按住，但不再是“刚按下”。
        let mut next = input.clone();
        next.begin_frame();
        set(&next);
        assert!(mouse_down(0));
        assert!(!mouse_pressed(0));
        clear();
    }

    #[test]
    fn mouse_without_snapshot_is_false() {
        clear();
        assert!(!mouse_down(0));
        assert!(!mouse_pressed(0));
        assert!(!mouse_clicked());
        assert_eq!(mouse_position(), [0.0, 0.0]);
        assert_eq!(mouse_delta(), [0.0, 0.0]);
    }

    #[test]
    fn mouse_delta_follows_snapshot() {
        clear();
        let mut input = Input::new();
        input.begin_frame();
        input.raw_motion(12.0, -7.5);
        set(&input);
        assert_eq!(mouse_delta(), [12.0, -7.5]);
        // 抓取态脚本只读位移：下次快照清零就是"这一帧没动"。
        let mut next = input.clone();
        next.begin_frame();
        set(&next);
        assert_eq!(mouse_delta(), [0.0, 0.0]);
        clear();
    }
}
