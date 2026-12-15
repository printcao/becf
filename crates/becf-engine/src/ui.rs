//! 立即模式 UI：控件只描述"这一帧画什么"，交互状态存在 `UiState` 里。
//! 视觉规范见 theme.rs：圆角卡片 + 单强调色 + 左侧选中条。

use becf_core::color::Color;
use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Rect, Vec2};
use becf_core::text::FontSet;

use crate::focus::FocusNav;
use crate::input::Input;
use crate::theme::*;

fn is_numeric_value(value: &str) -> bool {
    let has_digit = value.chars().any(|c| c.is_ascii_digit());
    let has_cjk = value
        .chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
    has_digit && !has_cjk
}

#[derive(Default)]
pub struct UiState {
    hot: Option<u64>,
    active: Option<u64>,
    counter: u64,
    /// 帧序号（begin 递增），用于按压反馈动画。
    frame: u64,
    /// 稳定控件 ID → 最近一次点击所在帧（按压高亮/回弹动效）。
    press_flash: std::collections::HashMap<String, u64>,
    pub modal: bool,
    pub focus: FocusNav,
    /// 模态层打开时，底层控件不接收鼠标命中；模态内部通过 overlay_depth 放行。
    pub modal_blocking: bool,
    overlay_depth: u32,
}

impl UiState {
    pub fn new() -> Self {
        UiState::default()
    }

    fn next_id(&mut self) -> u64 {
        self.counter = self.counter.wrapping_add(1);
        self.counter
    }

    pub fn begin(&mut self) {
        self.counter = 0;
        self.frame = self.frame.wrapping_add(1);
        self.hot = None;
        self.focus.begin_frame();
        self.overlay_depth = 0;
        // 只保留最近 8 帧的按压记录，避免长期增长。
        if self.press_flash.len() > 64 {
            self.press_flash.clear();
        }
    }

    /// 记录一次按钮点击（供按压动效与测试断言）。
    pub fn note_press(&mut self, id: &str) {
        self.press_flash.insert(id.to_string(), self.frame);
    }

    /// 距上次点击的帧数；从未点击返回 None。
    pub fn press_age(&self, id: &str) -> Option<u64> {
        self.press_flash.get(id).map(|f| self.frame.wrapping_sub(*f))
    }

    pub fn begin_overlay(&mut self) {
        self.overlay_depth += 1;
    }

    pub fn end_overlay(&mut self) {
        self.overlay_depth = self.overlay_depth.saturating_sub(1);
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Btn {
    Primary,
    Ghost,
    Danger,
}

/// 按钮按压回弹动效的纯逻辑模型（无窗口/无字体也可断言）。
///
/// 前 2 帧压缩到 0.96，随后 6 帧 ease-out 回弹到 1.0；
/// 时长与曲线为引擎 UI 自有动效参数（原作对话框入场/位移曲线见
/// `refs/engine-main/src/ui/dialogue.js:61,68` 的 .16s/.3s，本模型用于编辑器控件）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PressAnim {
    pressed_at: Option<u64>,
}

impl Default for PressAnim {
    fn default() -> Self {
        Self::new()
    }
}

impl PressAnim {
    pub fn new() -> Self {
        Self { pressed_at: None }
    }

    pub fn press(&mut self, frame: u64) {
        self.pressed_at = Some(frame);
    }

    pub fn reset(&mut self) {
        self.pressed_at = None;
    }

    /// 当前帧的缩放系数；未按压为 1.0。
    pub fn scale_at(&self, frame: u64) -> f32 {
        let Some(at) = self.pressed_at else {
            return 1.0;
        };
        let age = frame.saturating_sub(at);
        if age <= 2 {
            0.96
        } else if age >= 8 {
            1.0
        } else {
            let t = (age - 2) as f32 / 6.0;
            // ease-out cubic
            0.96 + 0.04 * (1.0 - (1.0 - t).powi(3))
        }
    }
}

/// 按字符宽度贪心换行。`measure` 由调用方提供（实机为字体测量，测试可用确定性宽度）。
///
/// 行为从 `panel.rs` 原私有 `wrap_text` 提取：显式 `\n` 断行；空串返回空行集合；
/// 单个字符本身超宽时仍保留该字符，避免死循环或丢字。
pub fn wrap_text_by_width<F>(text: &str, max_width: f32, mut measure: F) -> Vec<String>
where
    F: FnMut(&str) -> f32,
{
    let mut lines = Vec::new();
    let mut current = String::new();

    for ch in text.chars() {
        if ch == '\n' {
            lines.push(std::mem::take(&mut current));
            continue;
        }

        let mut candidate = current.clone();
        candidate.push(ch);
        if !current.is_empty() && measure(&candidate) > max_width {
            lines.push(std::mem::take(&mut current));
            current.push(ch);
        } else {
            current = candidate;
        }
    }

    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// 按字符边界加省略号；不会把中文/多字节字符从中间截断。
///
/// 行为从 `Ui::text_ellipsis` 提取：原文放得下时原样返回；否则逐字符试探
/// “已保留字符 + …”的宽度，首个放不下的字符不写入结果。
pub fn ellipsize_text_by_width<F>(text: &str, max_width: f32, mut measure: F) -> String
where
    F: FnMut(&str) -> f32,
{
    if measure(text) <= max_width {
        return text.to_string();
    }

    let mut acc = String::new();
    for ch in text.chars() {
        let mut probe = acc.clone();
        probe.push(ch);
        probe.push('…');
        if measure(&probe) > max_width {
            break;
        }
        acc.push(ch);
    }

    if acc.is_empty() {
        "…".to_string()
    } else {
        format!("{acc}…")
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Icon {
    Select,
    Move,
    Rotate,
    Scale,
    Play,
    Pause,
    Step,
    Plus,
    Cube,
    Camera,
    Light,
    Script,
    Folder,
    Console,
    Grid,
}

pub struct Ui<'a> {
    pub fb: &'a mut Framebuffer,
    pub font: &'a mut FontSet,
    pub input: &'a Input,
    pub st: &'a mut UiState,
    /// 可选：接上 `UiBatch` 后，文字改由「图集 + 逐字四边形」出口绘制
    /// （GPU 侧一次批提交）。`None` 时保持旧的 `FontSet` 直接 blit 行为。
    pub atlas: Option<&'a mut becf_gpu::text_atlas::TextAtlas>,
    pub batch: Option<&'a mut becf_gpu::ui_batch::UiBatch>,
    /// 文字光晕层（`--halo` 的 HUD 版）。`Some(u)` 时 `text_ex` 在正身下垫
    /// `HALO_LAYERS` 三层暗色副本；`u` 是设计单位→像素比例。
    /// 默认 `None`（与旧行为一致），由 `BECF_UI_HALO=1` 打开。
    pub halo_u: Option<f32>,
}

impl<'a> Ui<'a> {
    /// `BECF_UI_HALO=1` → 文字光晕比例（只读一次环境变量）。
    ///
    /// 光晕是「HUD 文字可读性」的现行入口：`UiBatch::text_ex` 的 `halo_u`。
    fn halo_from_env() -> Option<f32> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let on = *ON.get_or_init(|| {
            std::env::var("BECF_UI_HALO")
                .map(|v| v != "0" && !v.is_empty())
                .unwrap_or(false)
        });
        if on {
            Some(1.0)
        } else {
            None
        }
    }

    pub fn new(
        fb: &'a mut Framebuffer,
        font: &'a mut FontSet,
        input: &'a Input,
        st: &'a mut UiState,
    ) -> Self {
        Ui {
            fb,
            font,
            input,
            st,
            atlas: None,
            batch: None,
            halo_u: Self::halo_from_env(),
        }
    }

    /// 接上文字四边形出口（`ui-text` 线的正式路径）：之后 [`Self::text`]/[`Self::text_a`]
    /// 走 `UiBatch::text_ex`，不再逐字 `FontSet::draw_alpha` 进主帧。
    ///
    /// 为什么还留 `None` 分支：编辑器 chrome 与 HUD 都在用 `Ui`，一次全切会让
    /// 「接线错」和「着色错」混在一起；先用等价性回归证明两条出口一致再切。
    pub fn with_glyph_quads(
        mut self,
        atlas: &'a mut becf_gpu::text_atlas::TextAtlas,
        batch: &'a mut becf_gpu::ui_batch::UiBatch,
    ) -> Self {
        self.atlas = Some(atlas);
        self.batch = Some(batch);
        self
    }

    /// 打开文字光晕（设计单位→像素比例 `u`）。只影响四边形出口；`fontset` 回落路径
    /// 没有光晕能力，保持原样。
    pub fn with_text_halo(mut self, u: f32) -> Self {
        self.halo_u = Some(u);
        self
    }

    /// 本帧走过的文字出口（日志用）：`"quads"` / `"fontset"`。
    pub fn text_path(&self) -> &'static str {
        if self.atlas.is_some() && self.batch.is_some() {
            "quads"
        } else {
            "fontset"
        }
    }

    /// 真正发文字：优先四边形出口，未接线时回落 `FontSet`。
    fn emit_text(&mut self, x: f32, y: f32, s: &str, px: f32, c: Color, a: u8) {
        if let (Some(atlas), Some(batch)) = (self.atlas.as_deref_mut(), self.batch.as_deref_mut()) {
            batch.text_ex(
                self.fb, atlas, self.font, x, y, s, px, c & 0x00FF_FFFF, a, false,
                self.halo_u, // 光晕比例：`with_text_halo` 给，默认 None（无光晕）
                true,
            );
            return;
        }
        self.font.draw_alpha(self.fb, x, y, s, px, c, a);
    }

    pub fn mouse(&self) -> Vec2 {
        self.input.mouse
    }

    pub fn hit(&mut self, r: Rect) -> (bool, bool) {
        if self.st.modal_blocking && self.st.overlay_depth == 0 {
            return (false, false);
        }
        let m = self.input.mouse;
        let hovered = r.contains(m);
        if hovered {
            let id = self.st.next_id();
            self.st.hot = Some(id);
            if self.input.mouse_pressed[0] {
                self.st.active = Some(id);
                return (true, true);
            }
        }
        (hovered, false)
    }

    /// 在绘制控件前处理 Tab/Shift+Tab。焦点顺序来自上一帧注册结果。
    pub fn process_focus_keys(&mut self) {
        if self.input.just_pressed(crate::input::Key::Tab) {
            self.st
                .focus
                .move_focus(self.input.is_down(crate::input::Key::Shift));
        }
    }

    pub fn begin_overlay(&mut self) {
        self.st.begin_overlay();
    }

    pub fn end_overlay(&mut self) {
        self.st.end_overlay();
    }

    // ---------- 基础绘制 ----------

    pub fn text(&mut self, x: f32, y: f32, s: &str, px: f32, c: Color) {
        self.emit_text(x, y, s, px, c, 255);
    }

    pub fn text_a(&mut self, x: f32, y: f32, s: &str, px: f32, c: Color, a: u8) {
        self.emit_text(x, y, s, px, c, a);
    }

    pub fn text_w(&mut self, s: &str, px: f32) -> f32 {
        self.font.measure(s, px)
    }

    pub fn text_center(&mut self, cx: f32, y: f32, s: &str, px: f32, c: Color) {
        let w = self.font.measure(s, px);
        self.emit_text(cx - w * 0.5, y, s, px, c, 255);
    }

    pub fn text_right(&mut self, rx: f32, y: f32, s: &str, px: f32, c: Color) {
        let w = self.font.measure(s, px);
        self.emit_text(rx - w, y, s, px, c, 255);
    }

    pub fn text_ellipsis(&mut self, x: f32, y: f32, max_w: f32, s: &str, px: f32, c: Color) {
        let fitted = ellipsize_text_by_width(s, max_w, |text| self.font.measure(text, px));
        self.emit_text(x, y, &fitted, px, c, 255);
    }

    /// 按实际字符宽度换行；中文按字符而不是 UTF-8 字节计算。
    pub fn wrap_text(&mut self, text: &str, max_width: f32, px: f32) -> Vec<String> {
        wrap_text_by_width(text, max_width, |s| self.font.measure(s, px))
    }

    // ---------- 容器 ----------

    /// 面板：圆角底 + 顶栏 + 返回内容区
    pub fn panel(&mut self, r: Rect, title: &str) -> Rect {
        self.fb.rounded_rect(r, RADIUS, BG_PANEL);
        self.fb.round_outline(r, RADIUS, 1.0, BORDER);
        let head = Rect::new(r.x, r.y, r.w, 26.0);
        self.fb.rounded_rect(head, RADIUS, BG_PANEL_HEAD);
        self.fb.rect_xywh(head.x, head.y + 14.0, head.w, 12.0, BG_PANEL_HEAD);
        self.fb.rect_xywh(r.x, head.bottom(), r.w, 1.0, BORDER);
        self.text(r.x + 12.0, r.y + 6.0, title, 13.0, TEXT_DIM);
        Rect::new(r.x, head.bottom() + 1.0, r.w, r.h - head.h - 1.0)
    }

    pub fn section_title(&mut self, x: f32, y: f32, s: &str) {
        self.text(x, y, s, 12.0, TEXT_FAINT);
    }

    pub fn hline(&mut self, r: Rect, y: f32) {
        self.fb.rect_xywh(r.x, y, r.w, 1.0, BORDER);
    }

    // ---------- 控件 ----------

    pub fn button(&mut self, r: Rect, label: &str, style: Btn) -> bool {
        self.button_named(r, label, style, &format!("button:{label}"), true)
    }

    /// 带稳定焦点 ID 的按钮。`enabled=false` 时不响应鼠标/键盘，并显示禁用态。
    pub fn button_named(
        &mut self,
        r: Rect,
        label: &str,
        style: Btn,
        id: &str,
        enabled: bool,
    ) -> bool {
        self.st.focus.register(id);
        self.st.focus.register_rect(id, r);
        let focused = self.st.focus.current() == Some(id);
        let hover = enabled && r.contains(self.input.mouse);
        let pressed = hover && self.input.mouse_down[0];
        let mouse_clicked = enabled && hover && self.input.mouse_pressed[0];
        // G-UI：聚焦按钮支持 Enter 与 Space 激活。
        let key_clicked = enabled
            && focused
            && (self.input.just_pressed(crate::input::Key::Enter)
                || self.input.just_pressed(crate::input::Key::Space));
        let clicked = mouse_clicked || key_clicked;

        if clicked {
            self.st.focus.set_current(Some(id.to_string()));
            self.st.note_press(id);
        }

        let (bg, fg, outline) = if !enabled {
            (BG_INPUT, TEXT_FAINT, BORDER)
        } else if pressed {
            match style {
                Btn::Primary => (ACCENT_DIM, ACCENT_TEXT, ACCENT),
                Btn::Ghost => (BG_ACTIVE, TEXT, BORDER_STRONG),
                Btn::Danger => (0x4A2628, ERR, ERR),
            }
        } else if hover {
            match style {
                Btn::Primary => (0x45DFCB, ACCENT_TEXT, ACCENT),
                Btn::Ghost => (BG_HOVER, TEXT, BORDER_STRONG),
                Btn::Danger => (0x4A2224, ERR, ERR),
            }
        } else {
            match style {
                Btn::Primary => (ACCENT, ACCENT_TEXT, ACCENT),
                Btn::Ghost => (BG_RAISED, TEXT_MUTED, BORDER),
                Btn::Danger => (0x3A2224, ERR, 0x5A2A2D),
            }
        };

        self.fb.rounded_rect(r, RADIUS_SM, bg);
        if style == Btn::Ghost || !enabled || focused {
            self.fb.round_outline(
                r,
                RADIUS_SM,
                1.0,
                if focused {
                    ACCENT
                } else {
                    outline
                },
            );
        }

        // 键盘/鼠标点击后的短暂高亮反馈（PressAnim 的帧内可视化）。
        if let Some(age) = self.st.press_age(id) {
            if age <= 2 {
                self.fb.rounded_rect_a(r, RADIUS_SM, ACCENT, 38);
            }
        }

        let w = self.font.measure(label, FS_MD);
        self.font.draw(
            self.fb,
            r.center().x - w * 0.5,
            r.y + (r.h - FS_MD) * 0.5 - 1.0,
            label,
            FS_MD,
            fg,
        );
        clicked
    }

    /// 带稳定 ID / 禁用态 / 焦点键盘的图标按钮（G-UI 四态）。
    pub fn icon_button_named(
        &mut self,
        r: Rect,
        icon: Icon,
        active: bool,
        id: &str,
        enabled: bool,
    ) -> bool {
        self.st.focus.register(id);
        self.st.focus.register_rect(id, r);
        let focused = self.st.focus.current() == Some(id);
        let hover = enabled && r.contains(self.input.mouse);
        let pressed = hover && self.input.mouse_down[0];
        let mouse_clicked = enabled && hover && self.input.mouse_pressed[0];
        let key_clicked = enabled
            && focused
            && (self.input.just_pressed(crate::input::Key::Enter)
                || self.input.just_pressed(crate::input::Key::Space));
        let clicked = mouse_clicked || key_clicked;
        if clicked {
            self.st.focus.set_current(Some(id.to_string()));
            self.st.note_press(id);
        }

        if !enabled {
            self.fb.rounded_rect(r, RADIUS_SM, BG_INPUT);
        } else if active {
            self.fb.rounded_rect(r, RADIUS_SM, ACCENT_DIM);
        } else if pressed {
            self.fb.rounded_rect(r, RADIUS_SM, BG_ACTIVE);
        } else if hover {
            self.fb.rounded_rect(r, RADIUS_SM, BG_HOVER);
        }
        if focused {
            self.fb.round_outline(r, RADIUS_SM, 1.0, ACCENT);
        }
        let c = if !enabled {
            TEXT_FAINT
        } else if active {
            ACCENT
        } else if pressed || hover {
            TEXT
        } else {
            TEXT_MUTED
        };
        self.draw_icon(r.center(), icon, c, 1.5);
        clicked
    }

    pub fn icon_button(&mut self, r: Rect, icon: Icon, active: bool) -> bool {
        let id = format!("icon:{}", self.st.next_id());
        self.icon_button_named(r, icon, active, &id, true)
    }

    pub fn draw_icon(&mut self, c: Vec2, icon: Icon, col: Color, w: f32) {
        match icon {
            Icon::Select => {
                let p = [
                    Vec2::new(c.x - 4.0, c.y - 8.0),
                    Vec2::new(c.x + 5.0, c.y + 1.0),
                    Vec2::new(c.x + 0.5, c.y + 2.0),
                    Vec2::new(c.x + 2.0, c.y + 8.0),
                ];
                self.fb.line(p[0], p[1], col);
                self.fb.line(p[1], p[2], col);
                self.fb.line(p[2], p[3], col);
                self.fb.line(p[3], p[0], col);
            }
            Icon::Move => {
                for d in [Vec2::new(0.0, -8.0), Vec2::new(0.0, 8.0), Vec2::new(-8.0, 0.0), Vec2::new(8.0, 0.0)] {
                    self.fb.line(c, c + d, col);
                    let t = d.normalized();
                    let n = t.perp();
                    self.fb.line(c + d, c + d - t * 3.0 + n * 2.5, col);
                    self.fb.line(c + d, c + d - t * 3.0 - n * 2.5, col);
                }
            }
            Icon::Rotate => {
                let r = 7.0;
                let mut prev: Option<Vec2> = None;
                for i in 0..=20 {
                    let a = -1.2 + i as f32 / 20.0 * 4.4;
                    let p = Vec2::new(c.x + a.cos() * r, c.y + a.sin() * r);
                    if let Some(q) = prev {
                        self.fb.line(q, p, col);
                    }
                    prev = Some(p);
                }
                let end = prev.unwrap();
                self.fb.line(end, end + Vec2::new(-3.0, -1.0), col);
                self.fb.line(end, end + Vec2::new(1.0, -3.5), col);
            }
            Icon::Scale => {
                self.fb.stroke_rect(Rect::new(c.x - 8.0, c.y - 8.0, 13.0, 13.0), w, col);
                self.fb.line(
                    Vec2::new(c.x + 3.0, c.y + 3.0),
                    Vec2::new(c.x + 8.0, c.y + 8.0),
                    col,
                );
                self.fb.rect_xywh(c.x + 4.0, c.y + 4.0, 4.0, 4.0, col);
            }
            Icon::Play => {
                let p = [
                    Vec2::new(c.x - 4.0, c.y - 7.0),
                    Vec2::new(c.x - 4.0, c.y + 7.0),
                    Vec2::new(c.x + 7.0, c.y),
                ];
                self.fill_tri(p, col);
            }
            Icon::Pause => {
                self.fb.rect_xywh(c.x - 5.0, c.y - 7.0, 3.5, 14.0, col);
                self.fb.rect_xywh(c.x + 1.5, c.y - 7.0, 3.5, 14.0, col);
            }
            Icon::Step => {
                self.fill_tri(
                    [
                        Vec2::new(c.x - 7.0, c.y - 7.0),
                        Vec2::new(c.x - 7.0, c.y + 7.0),
                        Vec2::new(c.x + 2.0, c.y),
                    ],
                    col,
                );
                self.fb.rect_xywh(c.x + 4.0, c.y - 7.0, 3.0, 14.0, col);
            }
            Icon::Plus => {
                self.fb.line(
                    Vec2::new(c.x - 5.0, c.y),
                    Vec2::new(c.x + 5.0, c.y),
                    col,
                );
                self.fb.line(
                    Vec2::new(c.x, c.y - 5.0),
                    Vec2::new(c.x, c.y + 5.0),
                    col,
                );
            }
            Icon::Cube => {
                let p = [
                    Vec2::new(c.x, c.y - 8.0),
                    Vec2::new(c.x + 7.0, c.y - 4.0),
                    Vec2::new(c.x + 7.0, c.y + 4.0),
                    Vec2::new(c.x, c.y + 8.0),
                    Vec2::new(c.x - 7.0, c.y + 4.0),
                    Vec2::new(c.x - 7.0, c.y - 4.0),
                ];
                for i in 0..6 {
                    self.fb.line(p[i], p[(i + 1) % 6], col);
                }
                self.fb.line(p[0], Vec2::new(c.x, c.y), col);
                self.fb.line(p[2], Vec2::new(c.x, c.y), col);
                self.fb.line(p[4], Vec2::new(c.x, c.y), col);
            }
            Icon::Camera => {
                self.fb.stroke_rect(Rect::new(c.x - 8.0, c.y - 5.0, 13.0, 9.0), w, col);
                let p = [
                    Vec2::new(c.x + 5.0, c.y - 2.0),
                    Vec2::new(c.x + 8.0, c.y - 5.0),
                    Vec2::new(c.x + 8.0, c.y + 5.0),
                    Vec2::new(c.x + 5.0, c.y + 2.0),
                ];
                self.fb.line(p[0], p[1], col);
                self.fb.line(p[1], p[2], col);
                self.fb.line(p[2], p[3], col);
                self.fb.line(p[3], p[0], col);
            }
            Icon::Light => {
                self.fb.circle_outline(c, 4.5, 1.5, col);
                for i in 0..8 {
                    let a = i as f32 * std::f32::consts::PI / 4.0;
                    let d = Vec2::new(a.cos(), a.sin());
                    self.fb.line(c + d * 6.0, c + d * 8.5, col);
                }
            }
            Icon::Script => {
                // 折角纸 + 语言字母（默认 BECF）
                self.script_file(c, 17.0, "B", ACCENT);
            }
            Icon::Folder => {
                let p = [
                    Vec2::new(c.x - 8.0, c.y - 5.0),
                    Vec2::new(c.x - 2.0, c.y - 5.0),
                    Vec2::new(c.x, c.y - 3.0),
                    Vec2::new(c.x + 8.0, c.y - 3.0),
                    Vec2::new(c.x + 8.0, c.y + 6.0),
                    Vec2::new(c.x - 8.0, c.y + 6.0),
                ];
                for i in 0..6 {
                    self.fb.line(p[i], p[(i + 1) % 6], col);
                }
            }
            Icon::Console => {
                self.fb.stroke_rect(Rect::new(c.x - 8.0, c.y - 6.0, 16.0, 12.0), w, col);
                self.fb.line(Vec2::new(c.x - 5.0, c.y - 1.5), Vec2::new(c.x - 1.5, c.y + 1.5), col);
                self.fb.line(Vec2::new(c.x - 5.0, c.y + 4.0), Vec2::new(c.x + 5.0, c.y + 4.0), col);
            }
            Icon::Grid => {
                for i in -1..=1 {
                    let f = i as f32 * 5.0;
                    self.fb.line(Vec2::new(c.x - 8.0, c.y + f), Vec2::new(c.x + 8.0, c.y + f), col);
                    self.fb.line(Vec2::new(c.x + f, c.y - 8.0), Vec2::new(c.x + f, c.y + 8.0), col);
                }
            }
        }
    }

    pub fn fill_tri(&mut self, p: [Vec2; 3], c: Color) {
        let min_y = p[0].y.min(p[1].y).min(p[2].y).floor() as i32;
        let max_y = p[0].y.max(p[1].y).max(p[2].y).ceil() as i32;
        for y in min_y..=max_y {
            let fy = y as f32 + 0.5;
            // 求与三条边的交点
            let mut xs: Vec<f32> = Vec::new();
            for i in 0..3 {
                let a = p[i];
                let b = p[(i + 1) % 3];
                if (a.y - fy).signum() != (b.y - fy).signum() {
                    let t = (fy - a.y) / (b.y - a.y);
                    xs.push(a.x + (b.x - a.x) * t);
                }
            }
            if xs.len() == 2 {
                let x0 = xs[0].min(xs[1]).ceil() as i32;
                let x1 = xs[0].max(xs[1]).floor() as i32;
                if x1 >= x0 {
                    self.fb.rect_xywh(x0 as f32, y as f32, (x1 - x0 + 1) as f32, 1.0, c);
                }
            }
        }
    }

    /// 脚本文件图标：圆角纸张 + 右上折角 + 语言字母。
    /// 字母随语言变化：BECF → B，Rust → R，C++ → C++。
    pub fn script_file(&mut self, c: Vec2, size: f32, letter: &str, tint: Color) {
        let h = size.max(10.0);
        let w = h * 0.8;
        let x0 = c.x - w * 0.5;
        let y0 = c.y - h * 0.5;
        let x1 = x0 + w;
        let y1 = y0 + h;
        let cut = h * 0.26;

        let paper = 0xEDF1F5;
        let fold = 0xBCC5CF;

        self.fill_convex(
            &[
                Vec2::new(x0 + 2.0, y0),
                Vec2::new(x1 - cut, y0),
                Vec2::new(x1, y0 + cut),
                Vec2::new(x1, y1 - 2.0),
                Vec2::new(x1 - 2.0, y1),
                Vec2::new(x0 + 2.0, y1),
                Vec2::new(x0, y1 - 2.0),
                Vec2::new(x0, y0 + 2.0),
            ],
            paper,
        );
        self.fill_convex(
            &[
                Vec2::new(x1 - cut, y0),
                Vec2::new(x1, y0 + cut),
                Vec2::new(x1 - cut, y0 + cut),
            ],
            fold,
        );

        // 语言字母，字号随图标缩放
        let px = (h * 0.50).max(7.0);
        let tw = self.font.measure(letter, px);
        let tx = c.x - tw * 0.5;
        let ty = c.y - px * 0.52;
        self.font.draw(self.fb, tx, ty, letter, px, tint);
    }

    fn fill_convex(&mut self, poly: &[Vec2], c: Color) {
        if poly.len() < 3 {
            return;
        }
        let mut min_y = f32::MAX;
        let mut max_y = f32::MIN;
        for p in poly {
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
        }
        let y0 = min_y.floor() as i32;
        let y1 = max_y.ceil() as i32;
        for y in y0..=y1 {
            let fy = y as f32 + 0.5;
            let mut xs: Vec<f32> = Vec::new();
            for i in 0..poly.len() {
                let a = poly[i];
                let b = poly[(i + 1) % poly.len()];
                if (a.y <= fy && b.y > fy) || (b.y <= fy && a.y > fy) {
                    let t = (fy - a.y) / (b.y - a.y);
                    xs.push(a.x + (b.x - a.x) * t);
                }
            }
            xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut i = 0;
            while i + 1 < xs.len() {
                let xa = xs[i].round() as i32;
                let xb = xs[i + 1].round() as i32;
                if xb > xa {
                    self.fb.rect_xywh(xa as f32, y as f32, (xb - xa) as f32, 1.0, c);
                }
                i += 2;
            }
        }
    }

    /// 分段控制器（带稳定 ID、焦点与左右方向键），返回选中索引。
    pub fn segmented_named(
        &mut self,
        r: Rect,
        items: &[&str],
        sel: usize,
        px: f32,
        id: &str,
        enabled: bool,
    ) -> usize {
        self.st.focus.register(id);
        self.st.focus.register_rect(id, r);
        let focused = self.st.focus.current() == Some(id);
        let n = items.len().max(1);
        let mut result = sel;

        // 键盘左右切换（G-UI 方向键）。
        if enabled && focused {
            if self.input.just_pressed(crate::input::Key::Left) {
                result = (sel + n - 1) % n;
            } else if self.input.just_pressed(crate::input::Key::Right) {
                result = (sel + 1) % n;
            }
        }

        self.fb.rounded_rect(r, r.h * 0.5, if enabled { BG_HOVER } else { BG_INPUT });
        let seg_w = (r.w - 4.0) / n as f32;
        for (i, item) in items.iter().enumerate() {
            let sr = Rect::new(r.x + 2.0 + i as f32 * seg_w, r.y + 2.0, seg_w, r.h - 4.0);
            let hover = enabled && sr.contains(self.input.mouse);
            let clicked = enabled && hover && self.input.mouse_pressed[0];
            if i == result {
                self.fb.rounded_rect(sr, sr.h * 0.5, ACCENT);
            } else if hover {
                self.fb.rounded_rect(sr, sr.h * 0.5, BG_ACTIVE);
            }
            let c = if !enabled {
                TEXT_FAINT
            } else if i == result {
                ACCENT_TEXT
            } else if hover {
                TEXT
            } else {
                TEXT_MUTED
            };
            let w = self.font.measure(item, px);
            self.font.draw(self.fb, sr.center().x - w * 0.5, sr.y + (sr.h - px) * 0.5 - 1.0, item, px, c);
            if clicked {
                result = i;
                self.st.focus.set_current(Some(id.to_string()));
                self.st.note_press(id);
            }
        }
        if focused {
            self.fb.round_outline(r, r.h * 0.5, 1.0, ACCENT);
        }
        result
    }

    /// 分段控制器，返回选中索引
    pub fn segmented(&mut self, r: Rect, items: &[&str], sel: usize, px: f32) -> usize {
        let id = format!("seg:{}", self.st.next_id());
        self.segmented_named(r, items, sel, px, &id, true)
    }

    /// 大纲树行。返回 (clicked, toggled)
    pub fn tree_row(
        &mut self,
        r: Rect,
        depth: f32,
        label: &str,
        dot: Color,
        selected: bool,
        expandable: bool,
        expanded: bool,
    ) -> (bool, bool) {
        let (hover, clicked) = self.hit(r);
        if selected {
            self.fb.rect_a(Rect::new(r.x + 2.0, r.y, r.w - 4.0, r.h), ACCENT, 22);
            self.fb.rect_xywh(r.x + 1.0, r.y + 1.0, 2.0, r.h - 2.0, ACCENT);
        } else if hover {
            self.fb.rect_a(Rect::new(r.x + 2.0, r.y, r.w - 4.0, r.h), BG_HOVER, 140);
        }
        let indent = depth * 14.0;
        let mut arrow_clicked = false;
        if expandable {
            let tr = Rect::new(r.x + 10.0 + indent, r.y, 14.0, r.h);
            let (ah, ac) = self.hit(tr);
            let c = if ah { TEXT_DIM } else { TEXT_FAINT };
            let cx = tr.x + 6.0;
            let cy = tr.center().y;
            if expanded {
                self.fb.line(Vec2::new(cx - 3.5, cy - 2.0), Vec2::new(cx, cy + 2.5), c);
                self.fb.line(Vec2::new(cx, cy + 2.5), Vec2::new(cx + 3.5, cy - 2.0), c);
            } else {
                self.fb.line(Vec2::new(cx - 2.0, cy - 3.5), Vec2::new(cx + 2.5, cy), c);
                self.fb.line(Vec2::new(cx + 2.5, cy), Vec2::new(cx - 2.0, cy + 3.5), c);
            }
            arrow_clicked = ac;
        }
        let dot_x = r.x + 26.0 + indent;
        self.fb.circle(Vec2::new(dot_x, r.center().y), 3.0, dot);
        let tx = dot_x + 9.0;
        let tc = if selected {
            TEXT
        } else if hover {
            TEXT_DIM
        } else {
            TEXT_MUTED
        };
        self.text_ellipsis(tx, r.y + (r.h - 13.0) * 0.5 - 1.0, r.right() - tx - 8.0, label, 13.0, tc);
        (clicked && !arrow_clicked, arrow_clicked)
    }

    /// 属性行：左标签 + 右值（只读展示）
    pub fn prop_row(&mut self, r: Rect, label: &str, value: &str) {
        self.text(r.x, r.y + (r.h - 12.0) * 0.5 - 1.0, label, 12.0, TEXT_FAINT);
        let vx = r.x + 74.0;
        let vr = Rect::new(vx, r.y + 3.0, r.right() - vx, r.h - 6.0);
        self.fb.rounded_rect(vr, RADIUS_SM, BG_INPUT);
        let numeric = is_numeric_value(value);
        let text_y = vr.y + (vr.h - 12.0) * 0.5 - 1.0;
        if numeric {
            // 固定值列右对齐，避免坐标/颜色/尺寸在不同位数下左右跳动。
            self.text_right(vr.right() - 7.0, text_y, value, 12.0, TEXT_DIM);
        } else {
            self.text_ellipsis(vx + 7.0, text_y, vr.w - 12.0, value, 12.0, TEXT_DIM);
        }
    }

    /// 数值滑条，返回是否被拖动
    pub fn slider(&mut self, r: Rect, label: &str, value: &mut f32, min: f32, max: f32) -> bool {
        self.text(r.x, r.y + (r.h - 12.0) * 0.5 - 1.0, label, 12.0, TEXT_FAINT);
        let tx = r.x + 74.0;
        let tr = Rect::new(tx, r.y + (r.h - 6.0) * 0.5, 62.0, 6.0);
        self.fb.rounded_rect(tr, 3.0, BG_INPUT);
        let t = ((*value - min) / (max - min).max(1e-6)).clamp(0.0, 1.0);
        self.fb.rounded_rect(Rect::new(tr.x, tr.y, (tr.w * t).max(4.0), tr.h), 3.0, ACCENT);
        self.fb.circle(Vec2::new(tr.x + tr.w * t, tr.center().y), 5.0, TEXT);

        let hr = Rect::new(tx, r.y, tr.w, r.h);
        let (hover, _) = self.hit(hr);
        let mut changed = false;
        if hover && self.input.mouse_down[0] {
            let nt = ((self.input.mouse.x - tr.x) / tr.w).clamp(0.0, 1.0);
            *value = min + nt * (max - min);
            changed = true;
        }
        let vr = Rect::new(tr.right() + 8.0, r.y + 3.0, (r.right() - tr.right() - 8.0).max(10.0), r.h - 6.0);
        self.text_right(vr.right() - 6.0, vr.y + (vr.h - 12.0) * 0.5 - 1.0, &format!("{:.0}", value), 12.0, TEXT_DIM);
        changed
    }

    /// 无标签数值滑条：轨道占左侧，数值显示在右侧。
    pub fn numeric_slider(
        &mut self,
        r: Rect,
        value: &mut f32,
        min: f32,
        max: f32,
        step: f32,
        decimals: usize,
    ) -> bool {
        let value_w = 46.0;
        let track = Rect::new(r.x, r.y + (r.h - 6.0) * 0.5, r.w - value_w - 6.0, 6.0);
        self.fb.rounded_rect(track, 3.0, BG_INPUT);

        let range = (max - min).max(f32::EPSILON);
        let t = ((*value - min) / range).clamp(0.0, 1.0);
        self.fb.rounded_rect(
            Rect::new(track.x, track.y, (track.w * t).max(4.0), track.h),
            3.0,
            ACCENT,
        );
        self.fb.circle(Vec2::new(track.x + track.w * t, track.center().y), 5.0, TEXT);

        let hit_r = Rect::new(track.x, r.y, track.w, r.h);
        let (hover, _) = self.hit(hit_r);
        let mut changed = false;
        if hover && self.input.mouse_down[0] {
            let raw = ((self.input.mouse.x - track.x) / track.w).clamp(0.0, 1.0);
            let mut v = min + raw * range;
            if step > 0.0 {
                v = min + ((v - min) / step).round() * step;
            }
            let next = v.clamp(min, max);
            changed = (next - *value).abs() > f32::EPSILON;
            *value = next;
        }

        let text = if decimals == 0 {
            format!("{:.0}", value.round())
        } else {
            format!("{value:.prec$}", prec = decimals)
        };
        self.text_right(r.right(), r.y + 3.0, &text, 11.0, TEXT_DIM);
        changed
    }

    /// 开关（带稳定 ID、禁用态、焦点与 Space/Enter 切换）。
    pub fn switch_named(&mut self, r: Rect, on: &mut bool, id: &str, enabled: bool) -> bool {
        self.st.focus.register(id);
        self.st.focus.register_rect(id, r);
        let focused = self.st.focus.current() == Some(id);
        let hover = enabled && r.contains(self.input.mouse);
        let mouse_clicked = enabled && hover && self.input.mouse_pressed[0];
        let key_clicked = enabled
            && focused
            && (self.input.just_pressed(crate::input::Key::Enter)
                || self.input.just_pressed(crate::input::Key::Space));
        let clicked = mouse_clicked || key_clicked;
        if clicked {
            self.st.focus.set_current(Some(id.to_string()));
            self.st.note_press(id);
            *on = !*on;
            return true;
        }
        let bg = if !enabled {
            BG_INPUT
        } else if *on {
            ACCENT
        } else if hover {
            BG_ACTIVE
        } else {
            BG_HOVER
        };
        self.fb.rounded_rect(r, r.h * 0.5, bg);
        if focused {
            self.fb.round_outline(r, r.h * 0.5, 1.0, ACCENT);
        }
        let knob_x = if *on {
            r.right() - r.h * 0.5
        } else {
            r.x + r.h * 0.5
        };
        self.fb.circle(
            Vec2::new(knob_x, r.center().y),
            r.h * 0.5 - 3.0,
            if !enabled {
                TEXT_FAINT
            } else if *on {
                0x0C1A18
            } else {
                TEXT_MUTED
            },
        );
        false
    }

    /// 开关
    pub fn switch(&mut self, r: Rect, on: &mut bool) -> bool {
        let id = format!("switch:{}", self.st.next_id());
        self.switch_named(r, on, &id, true)
    }

    /// 标签页（带稳定 ID、焦点与左右方向键），返回选中。
    pub fn tabs_named(
        &mut self,
        r: Rect,
        items: &[&str],
        sel: usize,
        px: f32,
        id: &str,
        enabled: bool,
    ) -> usize {
        self.st.focus.register(id);
        self.st.focus.register_rect(id, r);
        let focused = self.st.focus.current() == Some(id);
        let n = items.len().max(1);
        let mut result = sel;
        if enabled && focused {
            if self.input.just_pressed(crate::input::Key::Left) {
                result = (sel + n - 1) % n;
            } else if self.input.just_pressed(crate::input::Key::Right) {
                result = (sel + 1) % n;
            }
        }
        let mut x = r.x;
        for (i, item) in items.iter().enumerate() {
            let w = self.font.measure(item, px) + 16.0;
            let ir = Rect::new(x, r.y, w, r.h);
            let hover = enabled && ir.contains(self.input.mouse);
            let clicked = enabled && hover && self.input.mouse_pressed[0];
            let c = if !enabled {
                TEXT_FAINT
            } else if i == result {
                TEXT
            } else if hover {
                TEXT_DIM
            } else {
                TEXT_MUTED
            };
            let tw = self.font.measure(item, px);
            self.font.draw(self.fb, x + 8.0 + (w - tw) * 0.5 - 8.0, r.y + (r.h - px) * 0.5 - 1.0, item, px, c);
            if i == result {
                self.fb.rounded_rect(Rect::new(x + 8.0, r.bottom() - 3.0, w - 16.0, 2.0), 1.0, ACCENT);
            }
            if clicked {
                result = i;
                self.st.focus.set_current(Some(id.to_string()));
                self.st.note_press(id);
            }
            x += w + 4.0;
        }
        if focused {
            self.fb.round_outline(r, RADIUS_SM, 1.0, ACCENT);
        }
        result
    }

    /// 标签页，返回选中
    pub fn tabs(&mut self, r: Rect, items: &[&str], sel: usize, px: f32) -> usize {
        let id = format!("tabs:{}", self.st.next_id());
        self.tabs_named(r, items, sel, px, &id, true)
    }

    /// 卡片容器（检查器里的组件卡）
    pub fn card(&mut self, r: Rect) -> Rect {
        self.fb.rounded_rect(r, 5.0, BG_PANEL_HEAD);
        Rect::new(r.x, r.y, r.w, r.h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn press_anim_compresses_then_eases_back() {
        let mut a = PressAnim::new();
        assert_eq!(a.scale_at(0), 1.0);
        a.press(10);
        assert_eq!(a.scale_at(10), 0.96);
        assert_eq!(a.scale_at(11), 0.96);
        // 回弹区间单调不减，8 帧后回到 1.0。
        let mut prev = 0.96;
        for f in 12..=17 {
            let s = a.scale_at(f);
            assert!(s >= prev - 1e-6, "f={f} 回弹倒退 {s} < {prev}");
            prev = s;
        }
        assert_eq!(a.scale_at(18), 1.0);
    }

    #[test]
    fn numeric_property_values_are_detected_for_right_alignment() {
        assert!(is_numeric_value("0.00, 1.40, -3.10"));
        assert!(is_numeric_value("0x003A4658"));
        assert!(is_numeric_value("13 x 13 - 32px"));
        assert!(!is_numeric_value("wall_n"));
        assert!(!is_numeric_value("北墙"));
    }

    fn deterministic_char_width(s: &str) -> f32 {
        s.chars()
            .map(|c| if c.is_ascii() { 6.0 } else { 12.0 })
            .sum()
    }

    #[test]
    fn wrap_text_breaks_chinese_by_character_width() {
        let three_lines = "一二三四五六七八九";
        let lines = wrap_text_by_width(three_lines, 36.0, deterministic_char_width);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines.concat(), three_lines);
        for line in &lines {
            assert!(deterministic_char_width(line) <= 36.0);
        }

        let five_lines = "一二三四五六七八九十一二三四五";
        let lines = wrap_text_by_width(five_lines, 36.0, deterministic_char_width);
        assert_eq!(lines.len(), 5);
        assert_eq!(lines.concat(), five_lines);
    }

    #[test]
    fn wrap_text_breaks_long_english_without_ellipsis() {
        let text = "abcdefghijklmnopqrstuvwxyz";
        let lines = wrap_text_by_width(text, 60.0, deterministic_char_width);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines.concat(), text);
        for line in &lines {
            assert!(deterministic_char_width(line) <= 60.0);
        }
    }

    #[test]
    fn wrap_text_empty_and_narrow_width_do_not_lose_text() {
        assert!(wrap_text_by_width("", 120.0, deterministic_char_width).is_empty());

        let text = "中文错误信息需要在窄面板中完整换行显示";
        let lines = wrap_text_by_width(text, 120.0, deterministic_char_width);
        assert!(lines.len() >= 2);
        assert_eq!(lines.concat(), text);
        for line in &lines {
            assert!(deterministic_char_width(line) <= 120.0);
        }
    }
}


#[cfg(test)]
mod glyph_quad_equiv {
    //! 文字出口等价性回归：`FontSet` 直接 blit（旧）vs `UiBatch` 逐字四边形（新）。
    //!
    //! 判定口径（固定样本 + 三档字号）：
    //! - 平均像素差 ≤ 6（0–255 通道）
    //! - 差 >64 的像素占比 ≤ 1.5%
    //! 超了就是接线错（坐标/UV/alpha/预乘），不许放过。

    use super::*;
    use becf_core::color;
    use becf_core::framebuffer::Framebuffer;
    use becf_core::text::FontSet;
    use becf_gpu::text_atlas::TextAtlas;
    use becf_gpu::ui_batch::UiBatch;

    const SAMPLE: &str = "任务卡  击败 3 只野猫  Win 1200  中文混排 ABC xyz 坠星之子";

    struct Diff {
        mean: f64,
        max: u32,
        over64: usize,
        total: usize,
    }

    fn diff(a: &Framebuffer, b: &Framebuffer) -> Diff {
        let mut sum = 0u64;
        let mut max = 0u32;
        let mut over64 = 0usize;
        for i in 0..a.pixels.len().min(b.pixels.len()) {
            let (pa, pb) = (a.pixels[i], b.pixels[i]);
            let d = ((pa >> 16) & 0xFF).abs_diff((pb >> 16) & 0xFF)
                + ((pa >> 8) & 0xFF).abs_diff((pb >> 8) & 0xFF)
                + (pa & 0xFF).abs_diff(pb & 0xFF);
            let d = d / 3;
            sum += d as u64;
            max = max.max(d);
            if d > 64 {
                over64 += 1;
            }
        }
        Diff {
            mean: sum as f64 / a.pixels.len().max(1) as f64,
            max,
            over64,
            total: a.pixels.len(),
        }
    }

    // 2026-12-15：**接线已通、等价已逐像素对齐**。定位到两个独立原因：
    //   ① `UiBatch::quad_uv` 的顶点没 floor：字号 24 时 gy=29.68、12 时 29.84，
    //      四边形顶边落在 29.84 → 光栅化首个覆盖行是 30，整字纵向 +1px。
    //      改成 `gy = (baseline - ymin - h).floor()` 后 bbox 完全一致。
    //   ② 两三角共用斜边：像素中心恰好落在斜边上时两个三角都接受（容差 -1e-4），
    //      该像素被混合两次 → 斜线上一条孤立偏亮的“重影”。第二三角斜边内移亚像素后消失。
    // 两处修完后单字「任」12/24px 逐像素最大差 0；本用例整段样本同样 0。
    #[test]
    fn text_path_matches_fontset_within_threshold() {
        let mut font_old = FontSet::load_system();
        let mut font_new = FontSet::load_system();
        if !font_old.is_ok() {
            eprintln!("跳过：本机没有系统字体");
            return;
        }
        let (w, h) = (760usize, 300usize);
        let mut a = Framebuffer::new(w, h);
        a.clear(color::rgb(0x12, 0x14, 0x1A));
        let mut b = Framebuffer::new(w, h);
        b.clear(color::rgb(0x12, 0x14, 0x1A));

        let tiers = [(12.0f32, 10.0f32), (24.0, 40.0), (48.0, 80.0)];
        for (px, y) in tiers {
            font_old.draw(&mut a, 10.0, y, SAMPLE, px, color::WHITE);
        }

        let mut atlas = TextAtlas::new();
        let mut batch = UiBatch::new();
        let input = Input::default();
        let mut st = UiState::new();
        {
            let mut ui = Ui::new(&mut b, &mut font_new, &input, &mut st)
                .with_glyph_quads(&mut atlas, &mut batch);
            assert_eq!(ui.text_path(), "quads", "接上四边形出口后必须走 quads");
            for (px, y) in tiers {
                ui.text(10.0, y, SAMPLE, px, color::WHITE);
            }
            assert_eq!(batch.dropped, 0, "不允许有放不进图集的字形");
        }

        let d = diff(&a, &b);
        let ratio = d.over64 as f64 * 100.0 / d.total as f64;
        eprintln!(
            "[ui-equiv] mean={:.2} max={} over64={} ({:.3}%) quads={} glyphs={}",
            d.mean, d.max, d.over64, ratio, batch.quads, batch.glyphs
        );

        // 落盘证据（失败时也能看）
        let dir = r"E:\becf\docs\2d\shots\sdf\ui-equiv";
        let _ = a.save_png(&format!(r"{dir}\old-fontset.png"));
        let _ = b.save_png(&format!(r"{dir}\new-quads.png"));
        let mut dpx = Framebuffer::new(w, h);
        for i in 0..w * h {
            let (pa, pb) = (a.pixels[i], b.pixels[i]);
            let dr = ((pa >> 16) & 0xFF).abs_diff((pb >> 16) & 0xFF) as u32;
            let dg = ((pa >> 8) & 0xFF).abs_diff((pb >> 8) & 0xFF) as u32;
            let db = (pa & 0xFF).abs_diff(pb & 0xFF) as u32;
            let m = dr.max(dg).max(db);
            dpx.pixels[i] = if m > 64 {
                0x00FF_3030
            } else if m > 16 {
                0x00C0_8020
            } else if m > 0 {
                0x0040_4020
            } else {
                0x0000_0000
            };
        }
        let _ = dpx.save_png(&format!(r"{dir}\diff.png"));

        assert!(d.mean <= 0.0, "平均像素差 {:.2} 必须为 0（行为等价）", d.mean);
        assert_eq!(d.max, 0, "逐像素最大差必须为 0（残差只能是 0，有差即为接线错）");
        assert_eq!(d.over64, 0, "不允许存在大差像素");
    }
}

#[cfg(test)]
mod glyph_anatomy {
    use super::*;
    use becf_core::color;
    use becf_core::framebuffer::Framebuffer;
    use becf_core::text::FontSet;
    use becf_gpu::text_atlas::TextAtlas;
    use becf_gpu::ui_batch::UiBatch;
    /// 单字解剖：同一字、同一坐标、同一底色，旧 `FontSet::draw_alpha` vs 新 `UiBatch`。
    /// 只打印数字（bbox / 每行最大差 / 差量分桶），不写断言——先把原因定死。
    #[test]
    fn glyph_anatomy_12_and_24() {
        for px in [12.0f32, 24.0] {
            let mut fo = FontSet::load_system();
            let mut fn_ = FontSet::load_system();
            if !fo.is_ok() {
                return;
            }
            let (w, h) = (80usize, 80usize);
            let bg = color::rgb(0x12, 0x14, 0x1A);
            let mut a = Framebuffer::new(w, h);
            a.clear(bg);
            let mut b = Framebuffer::new(w, h);
            b.clear(bg);
            let (x, y) = (20.0f32, 30.0f32);
            fo.draw_alpha(&mut a, x, y, "任", px, color::WHITE, 255);
            // 口径直读：两条路径各自的 (xmin, ymin, h) 与算出来的 gy
            let ratio_o = fo.ascent_ratio;
            if let Some(g) = fo.glyph_bitmap('任', px) {
                let base = y + px * ratio_o;
                eprintln!(
                    "[anatomy{px}] old xmin={} ymin={} h={} ascent_ratio={} baseline={:.3} gy={:.3}",
                    g.xmin, g.ymin, g.h, ratio_o, base, base - g.ymin as f32 - g.h as f32
                );
            }
            let ratio_n = fn_.ascent_ratio;
            if let Some(g) = fn_.glyph_bitmap('任', px) {
                let base = y + px * ratio_n;
                eprintln!(
                    "[anatomy{px}] new(mirror) xmin={} ymin={} h={} ascent_ratio={} baseline={:.3} gy={:.3}",
                    g.xmin, g.ymin, g.h, ratio_n, base, base - g.ymin as f32 - g.h as f32
                );
            }
            let mut atlas = TextAtlas::new();
            let mut batch = UiBatch::new();
            if let Some(c) = atlas.glyph(&mut fn_, '任', px) {
                let base = y + px * ratio_n;
                eprintln!(
                    "[anatomy{px}] atlas xmin={} ymin={} h={} px={} advance={:.2} gy={:.3} v0={:.5}",
                    c.xmin, c.ymin, c.h, c.px, c.advance, base - c.ymin as f32 - c.h as f32, c.v0
                );
            }
            let input = Input::default();
            let mut st = UiState::new();
            {
                let mut ui = Ui::new(&mut b, &mut fn_, &input, &mut st)
                    .with_glyph_quads(&mut atlas, &mut batch);
                ui.text(x, y, "任", px, color::WHITE);
            }
            // bbox：非底色像素
            let bbox = |f: &Framebuffer| -> (i32, i32, i32, i32) {
                let (mut x0, mut y0, mut x1, mut y1) = (9999i32, 9999i32, -1i32, -1i32);
                for yy in 0..h {
                    for xx in 0..w {
                        if f.pixels[yy * w + xx] != bg {
                            x0 = x0.min(xx as i32);
                            x1 = x1.max(xx as i32);
                            y0 = y0.min(yy as i32);
                            y1 = y1.max(yy as i32);
                        }
                    }
                }
                (x0, y0, x1, y1)
            };
            let (ax0, ay0, ax1, ay1) = bbox(&a);
            let (bx0, by0, bx1, by1) = bbox(&b);
            eprintln!(
                "[anatomy{px}] bbox old=({ax0},{ay0})-({ax1},{ay1}) new=({bx0},{by0})-({bx1},{by1}) d=({},{},{},{})",
                bx0 - ax0, by0 - ay0, bx1 - ax1, by1 - ay1
            );
            // 每行最大差 + 分桶
            let mut buckets = [0usize; 5]; // 0,1-3,4-8,9-64,>64
            let mut rowmax = Vec::new();
            for yy in 0..h {
                let mut m = 0u32;
                for xx in 0..w {
                    let i = yy * w + xx;
                    let (pa, pb) = (a.pixels[i], b.pixels[i]);
                    let d = ((pa >> 16) & 0xFF)
                        .abs_diff((pb >> 16) & 0xFF)
                        .max(((pa >> 8) & 0xFF).abs_diff((pb >> 8) & 0xFF))
                        .max((pa & 0xFF).abs_diff(pb & 0xFF));
                    if d > 0 {
                        let k = if d == 0 {
                            0
                        } else if d <= 3 {
                            1
                        } else if d <= 8 {
                            2
                        } else if d <= 64 {
                            3
                        } else {
                            4
                        };
                        buckets[k] += 1;
                    }
                    m = m.max(d);
                }
                if m > 0 {
                    rowmax.push((yy, m));
                }
            }
            eprintln!(
                "[anatomy{px}] 差量分桶 1-3={} 4-8={} 9-64={} >64={} 受影响行={}/{} 最大={}",
                buckets[1],
                buckets[2],
                buckets[3],
                buckets[4],
                rowmax.len(),
                h,
                rowmax.iter().map(|r| r.1).max().unwrap_or(0)
            );
            // 打印受影响区域的行最大差（紧凑一行一个数）
            let mut s = String::new();
            for (yy, m) in &rowmax {
                if *m > 3 {
                    s.push_str(&format!("{yy}:{m} "));
                }
            }
            eprintln!("[anatomy{px}] 行最大差(>3) {s}");
            // 逐像素点名：差 >3 的像素坐标 + 两侧 RGB，判断是"少画/多画"还是"值偏了"
            let mut spots = 0;
            for yy in 0..h {
                for xx in 0..w {
                    let i = yy * w + xx;
                    let (pa, pb) = (a.pixels[i], b.pixels[i]);
                    let d = ((pa >> 16) & 0xFF)
                        .abs_diff((pb >> 16) & 0xFF)
                        .max(((pa >> 8) & 0xFF).abs_diff((pb >> 8) & 0xFF))
                        .max((pa & 0xFF).abs_diff(pb & 0xFF));
                    if d > 3 && spots < 24 {
                        let cov_note = {
                let mut fo2 = FontSet::load_system();
                fo2.glyph_bitmap('任', px).map(|g| {
                            let gx = 20i32 + g.xmin;
                            let gy = (y + px * ratio_o - g.ymin as f32 - g.h as f32).floor() as i32;
                            let (col, row) = (xx as i32 - gx, yy as i32 - gy);
                            if col >= 0 && row >= 0 && (col as usize) < g.w && (row as usize) < g.h {
                                g.alpha[row as usize * g.w + col as usize]
                            } else {
                                0
                            }
                        });
            };
                        eprintln!(
                            "[anatomy{px}]   px({xx},{yy}) old={:02X}{:02X}{:02X} new={:02X}{:02X}{:02X} d={d} src_cov={:?}",
                            (pa >> 16) & 0xFF,
                            (pa >> 8) & 0xFF,
                            pa & 0xFF,
                            (pb >> 16) & 0xFF,
                            (pb >> 8) & 0xFF,
                            pb & 0xFF,
                            cov_note
                        );
                        spots += 1;
                    }
                }
            }
            let dir = r"E:\becf\docs\2d\shots\sdf\ui-equiv";
            let _ = a.save_png(&format!(r"{dir}\anatomy-{px}-old.png"));
            let _ = b.save_png(&format!(r"{dir}\anatomy-{px}-new.png"));
        }
    }

}
