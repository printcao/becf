//! 可复用 UI 控件：九宫格面板/对话框、背包格位、按钮三态、列表行。
//!
//! 所有可调值都收在各自的 `Style` 结构体里，默认值来源见
//! `docs/2d/shots/ui-parity/becf/becf-params.md`（Godot 源码行号 / 皮肤像素 /
//! BECF 设计决定）。本模块只做 CPU `Framebuffer` + `FontSet` 绘制，不依赖窗口/GL；
//! 文字走 [`crate::ui::Ui`] 的统一出口（未接图集时回落 `FontSet::draw_alpha`）。
//!
//! ## 皮肤读取
//!
//! BECF 已有 PNG 解码器 `becf_assets::import::png_tex::decode_png`，因此
//! [`Skin::load_png`] 会真实读取 `Window.png`。九宫格源矩形取左上 `64×64`
//! （`0,0,64,64`）：整张 `128×128` 里其余三个象限是装饰菱形/噪声纹理/色板，
//! 不是窗口边框。像素扫描表明左上 64×64 是**对角渐变填充**（`(1,1)=#595959`
//! → `(62,62)=#141414`），在 x=15→16 处没有硬边框分界；`16px` 边距是 RMVX
//! 约定值（任务背景给定），不是从像素突变量到的。Godot 侧
//! `rmvx_message_window.gd:44` 实际用的是 `STRETCH_SCALE` 整图拉伸，并未做九宫格。
//!
//! 若运行时读不到皮肤（例如单测/无资源环境），[`NineSlice::draw`] 会回落为
//! 按实测端点色绘制的对角渐变；对话框则回落 Godot 源码 `:83` 的纯色半透明底。

use becf_core::framebuffer::Framebuffer;
use becf_core::math::Rect;

use crate::ui::Ui;

// ===========================================================================
// 皮肤（RGBA8）与 PNG 读取
// ===========================================================================

/// 一张已解码的 RGBA8 皮肤图（像素行优先，顶部在前）。
#[derive(Clone, Debug)]
pub struct Skin {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Skin {
    /// 用引擎现成的 PNG 解码器读皮肤。失败返回带路径的错误字符串。
    pub fn load_png(path: &str) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("读取皮肤失败 {path}: {e}"))?;
        let tex = becf_assets::import::png_tex::decode_png(&bytes, path)
            .map_err(|e| format!("PNG 解码失败 {path}: {e}"))?;
        Ok(Skin {
            width: tex.width,
            height: tex.height,
            rgba: tex.rgba,
        })
    }

    /// 取 (x,y) 的 RGBA；越界返回全透明。
    #[inline]
    pub fn px(&self, x: u32, y: u32) -> [u8; 4] {
        if x >= self.width || y >= self.height {
            return [0, 0, 0, 0];
        }
        let i = ((y * self.width + x) * 4) as usize;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
    }
}

// ===========================================================================
// 1) 九宫格面板 / 对话框
// ===========================================================================

/// 九宫格拉伸模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliceMode {
    /// 中心区域随目标矩形拉伸（RMVX 窗口的常规做法）。
    Stretch,
    /// 中心区域平铺（本模块当前只实现 Stretch；保留枚举供后续扩展）。
    Tile,
}

/// 九宫格参数：皮肤源矩形 + 四角/四边像素边距 + 拉伸模式。
///
/// 边距单位是**源皮肤像素**；在 2× 渲染时用 [`NineSlice::scaled`] 放大目标角尺寸。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NineSlice {
    /// 源矩形（皮肤内）。
    pub src: Rect,
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
    pub mode: SliceMode,
    /// 无皮肤时的程序化渐变端点（实测 Window.png 左上 64×64）。
    pub grad_top: u32,
    pub grad_bottom: u32,
}

impl Default for NineSlice {
    fn default() -> Self {
        // 实测：Window.png 128×128；窗口皮肤在左上 64×64。
        // 16px 为 RMVX 约定（像素上无硬分界，见模块文档）。
        Self {
            src: Rect::new(0.0, 0.0, 64.0, 64.0),
            left: 16,
            right: 16,
            top: 16,
            bottom: 16,
            mode: SliceMode::Stretch,
            grad_top: 0x595959,
            grad_bottom: 0x141414,
        }
    }
}

impl NineSlice {
    /// 按渲染缩放倍数放大目标侧边距（源矩形不变）。
    pub fn scaled(mut self, s: f32) -> Self {
        let r = |v: u32| ((v as f32) * s).round() as u32;
        self.left = r(self.left);
        self.right = r(self.right);
        self.top = r(self.top);
        self.bottom = r(self.bottom);
        self
    }

    /// 目标矩形的 3×3 九宫格（行优先 9 个 Rect）。
    pub fn dst_cells(&self, dst: Rect) -> [Rect; 9] {
        let l = (self.left as f32).min(dst.w * 0.5);
        let r = (self.right as f32).min(dst.w * 0.5);
        let t = (self.top as f32).min(dst.h * 0.5);
        let b = (self.bottom as f32).min(dst.h * 0.5);
        let cx = dst.x + l;
        let cy = dst.y + t;
        let cw = (dst.w - l - r).max(0.0);
        let ch = (dst.h - t - b).max(0.0);
        let rx = dst.right() - r;
        let by = dst.bottom() - b;
        [
            Rect::new(dst.x, dst.y, l, t),
            Rect::new(cx, dst.y, cw, t),
            Rect::new(rx, dst.y, r, t),
            Rect::new(dst.x, cy, l, ch),
            Rect::new(cx, cy, cw, ch),
            Rect::new(rx, cy, r, ch),
            Rect::new(dst.x, by, l, b),
            Rect::new(cx, by, cw, b),
            Rect::new(rx, by, r, b),
        ]
    }

    /// 源矩形的 3×3 九宫格（行优先 9 个 Rect）。
    pub fn src_cells(&self) -> [Rect; 9] {
        let s = self.src;
        let l = (self.left as f32).min(s.w * 0.5);
        let r = (self.right as f32).min(s.w * 0.5);
        let t = (self.top as f32).min(s.h * 0.5);
        let b = (self.bottom as f32).min(s.h * 0.5);
        let cx = s.x + l;
        let cy = s.y + t;
        let cw = (s.w - l - r).max(0.0);
        let ch = (s.h - t - b).max(0.0);
        let rx = s.right() - r;
        let by = s.bottom() - b;
        [
            Rect::new(s.x, s.y, l, t),
            Rect::new(cx, s.y, cw, t),
            Rect::new(rx, s.y, r, t),
            Rect::new(s.x, cy, l, ch),
            Rect::new(cx, cy, cw, ch),
            Rect::new(rx, cy, r, ch),
            Rect::new(s.x, by, l, b),
            Rect::new(cx, by, cw, b),
            Rect::new(rx, by, r, b),
        ]
    }

    /// 把九宫格画到 `dst`。`skin=None` 时画程序化渐变等价物。
    pub fn draw(&self, fb: &mut Framebuffer, dst: Rect, skin: Option<&Skin>) {
        match skin {
            Some(sk) => self.draw_skin(fb, dst, sk),
            None => self.draw_procedural(fb, dst),
        }
    }

    fn draw_skin(&self, fb: &mut Framebuffer, dst: Rect, skin: &Skin) {
        let src = self.src_cells();
        let dsts = self.dst_cells(dst);
        for i in 0..9 {
            blit_nearest(fb, skin, src[i], dsts[i]);
        }
    }

    /// 无皮肤时的程序化等价：对角渐变（端点为实测颜色）。
    pub fn draw_procedural(&self, fb: &mut Framebuffer, dst: Rect) {
        let x0 = dst.x.floor() as i32;
        let y0 = dst.y.floor() as i32;
        let w = dst.w.ceil() as u32;
        let h = dst.h.ceil() as u32;
        let span = (w + h).saturating_sub(2).max(1) as f32;
        for dy in 0..h {
            for dx in 0..w {
                let t = ((dx + dy) as f32) / span;
                let c = lerp_rgb(self.grad_top, self.grad_bottom, t);
                fb.blend(x0 + dx as i32, y0 + dy as i32, c, 255);
            }
        }
    }
}

/// 对话框全部可调值。默认值逐项对应 Godot 源码（见 becf-params.md）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DialogStyle {
    // —— 以下 8 项来自 rmvx_message_window.gd ——
    pub view_w: f32,
    pub view_h: f32,
    pub pad: f32,
    pub line_h: f32,
    pub box_h: f32,
    pub font_size: f32,
    pub text_color: u32,
    pub outline_color: u32,
    pub outline_size: f32,
    /// 皮肤缺失时的兜底底色（Godot :83 的 modulate）。
    pub fallback_fill: u32,
    pub fallback_alpha: u8,
    // —— 名字条：Godot 未实现，以下为 BECF 设计值 ——
    pub name_h: f32,
    pub name_gap: f32,
    pub name_pad_x: f32,
    pub name_font_size: f32,
    // —— 继续箭头：Godot 未实现，以下为 BECF 设计值 ——
    pub arrow_size: f32,
    pub arrow_pad: f32,
    pub arrow_color: u32,
    // —— 九宫格 ——
    pub skin: NineSlice,
}

impl Default for DialogStyle {
    fn default() -> Self {
        Self {
            // rmvx_message_window.gd:7-8
            view_w: 544.0,
            view_h: 416.0,
            // :9-12
            pad: 16.0,
            line_h: 24.0,
            box_h: 104.0,
            font_size: 20.0,
            // :56-58
            text_color: 0xFFFFFF,
            outline_color: 0x000000,
            outline_size: 2.0,
            // :83 Color(0.08,0.08,0.14,0.88)
            fallback_fill: 0x141424,
            fallback_alpha: 224,
            // BECF 设计（Godot 无名字条）
            name_h: 32.0,
            name_gap: 4.0,
            name_pad_x: 12.0,
            name_font_size: 20.0,
            // BECF 设计（Godot 无继续箭头）
            arrow_size: 12.0,
            arrow_pad: 12.0,
            arrow_color: 0xFFFFFF,
            skin: NineSlice::default(),
        }
    }
}

impl DialogStyle {
    /// 2×/DPI 缩放：所有几何与字号乘 `s`；九宫格边距同步放大。
    pub fn scaled(mut self, s: f32) -> Self {
        let m = |v: f32| v * s;
        self.view_w = m(self.view_w);
        self.view_h = m(self.view_h);
        self.pad = m(self.pad);
        self.line_h = m(self.line_h);
        self.box_h = m(self.box_h);
        self.font_size = m(self.font_size);
        self.outline_size = m(self.outline_size);
        self.name_h = m(self.name_h);
        self.name_gap = m(self.name_gap);
        self.name_pad_x = m(self.name_pad_x);
        self.name_font_size = m(self.name_font_size);
        self.arrow_size = m(self.arrow_size);
        self.arrow_pad = m(self.arrow_pad);
        self.skin = self.skin.scaled(s);
        self
    }

    /// 对话框外框（Godot :41-42：x=0, y=VIEW_H-BOX_H, w=VIEW_W, h=BOX_H）。
    pub fn box_rect(&self, view: Rect) -> Rect {
        Rect::new(view.x, view.bottom() - self.box_h, view.w, self.box_h)
    }

    /// 正文区（Godot :53-54：x=PAD, y=BOX_Y+PAD, w=VIEW_W-2PAD, h=BOX_H-2PAD）。
    pub fn text_rect(&self, box_rect: Rect) -> Rect {
        Rect::new(
            box_rect.x + self.pad,
            box_rect.y + self.pad,
            box_rect.w - 2.0 * self.pad,
            box_rect.h - 2.0 * self.pad,
        )
    }

    /// 名字条矩形。`name_w` 为名字文字实测宽度（不含左右内边距）。
    pub fn name_rect(&self, box_rect: Rect, name_w: f32) -> Rect {
        let w = name_w + 2.0 * self.name_pad_x;
        let x = box_rect.x + self.pad;
        let y = (box_rect.y - self.name_gap - self.name_h).max(0.0);
        Rect::new(x, y, w, self.name_h)
    }

    /// 各行文字顶部 y（`line_count` 行，行距 line_h）。
    pub fn line_tops(&self, text_rect: Rect, line_count: usize) -> Vec<f32> {
        (0..line_count)
            .map(|i| text_rect.y + i as f32 * self.line_h)
            .collect()
    }

    /// 继续箭头矩形（右下角）。
    pub fn arrow_rect(&self, text_rect: Rect) -> Rect {
        Rect::new(
            text_rect.right() - self.arrow_pad - self.arrow_size,
            text_rect.bottom() - self.arrow_pad - self.arrow_size,
            self.arrow_size,
            self.arrow_size,
        )
    }

    /// 绘制对话框。`text` 为原始文本（内部按正文宽度换行）；`name=None` 不画名字条。
    /// 返回布局（含实际换行行数与各行顶部）。
    pub fn draw(
        &self,
        ui: &mut Ui,
        view: Rect,
        text: &str,
        name: Option<&str>,
        show_arrow: bool,
        skin: Option<&Skin>,
    ) -> DialogLayout {
        let box_rect = self.box_rect(view);
        if let Some(sk) = skin {
            self.skin.draw(ui.fb, box_rect, Some(sk));
        } else {
            ui.fb
                .rect_a(box_rect, self.fallback_fill, self.fallback_alpha);
        }

        // 名字条（Godot 未实现；BECF 设计）。
        let mut name_rect = None;
        if let Some(nm) = name {
            let nw = ui.text_w(nm, self.name_font_size);
            let nr = self.name_rect(box_rect, nw);
            if let Some(sk) = skin {
                self.skin.draw(ui.fb, nr, Some(sk));
            } else {
                ui.fb.rect_a(nr, self.fallback_fill, self.fallback_alpha);
            }
            let ty = nr.y + (nr.h - self.name_font_size) * 0.5;
            draw_outlined_text(
                ui,
                nr.x + self.name_pad_x,
                ty,
                nm,
                self.name_font_size,
                self.text_color,
                self.outline_color,
                self.outline_size,
            );
            name_rect = Some(nr);
        }

        let tr = self.text_rect(box_rect);
        let lines = ui.wrap_text(text, tr.w, self.font_size);
        let tops = self.line_tops(tr, lines.len());
        for (line, y) in lines.iter().zip(tops.iter()) {
            draw_outlined_text(
                ui,
                tr.x,
                *y,
                line,
                self.font_size,
                self.text_color,
                self.outline_color,
                self.outline_size,
            );
        }

        let arrow = if show_arrow {
            let ar = self.arrow_rect(tr);
            ui.text_right(
                ar.right(),
                ar.y,
                "▼",
                self.arrow_size,
                self.arrow_color,
            );
            Some(ar)
        } else {
            None
        };

        DialogLayout {
            box_rect,
            text_rect: tr,
            name_rect,
            line_tops: tops,
            arrow_rect: arrow,
        }
    }
}

/// 对话框布局结果（供测试/外部命中判定）。
#[derive(Clone, Debug, PartialEq)]
pub struct DialogLayout {
    pub box_rect: Rect,
    pub text_rect: Rect,
    pub name_rect: Option<Rect>,
    pub line_tops: Vec<f32>,
    pub arrow_rect: Option<Rect>,
}

// ===========================================================================
// 2) 背包网格格位
// ===========================================================================

/// 背包网格样式。Godot 工程没有背包 UI，以下除特别注明外均为 BECF 设计值。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridStyle {
    pub cols: u32,
    pub rows: u32,
    /// 单个格位边长（BECF 设计 32；Godot 未实现背包）。
    pub cell: f32,
    /// 格间距（BECF 设计 4）。
    pub gap: f32,
    /// 网格相对原点的内缩（BECF 设计 12）。
    pub inset: f32,
    /// 普通格位边框宽度（任务指定 1px）。
    pub border_w: f32,
    pub cell_fill: u32,
    pub cell_border: u32,
    /// 选中态半透明叠加色。
    pub selected_fill: u32,
    pub selected_fill_alpha: u8,
    pub selected_border: u32,
    /// 选中高亮框宽度（BECF 设计 2）。
    pub selected_border_w: f32,
    /// 图标占位相对格位的内缩（BECF 设计 4）。
    pub icon_pad: f32,
    pub icon_fill: u32,
    pub icon_border: u32,
}

impl Default for GridStyle {
    fn default() -> Self {
        Self {
            cols: 6,
            rows: 4,
            cell: 32.0,
            gap: 4.0,
            inset: 12.0,
            border_w: 1.0,
            cell_fill: 0x1B1E2E,
            cell_border: 0x4A4F6A,
            selected_fill: 0xFFD24A,
            selected_fill_alpha: 70,
            selected_border: 0xFFD24A,
            selected_border_w: 2.0,
            icon_pad: 4.0,
            icon_fill: 0x3A4160,
            icon_border: 0x6B7290,
        }
    }
}

impl GridStyle {
    pub fn scaled(mut self, s: f32) -> Self {
        let m = |v: f32| v * s;
        self.cell = m(self.cell);
        self.gap = m(self.gap);
        self.inset = m(self.inset);
        self.border_w = m(self.border_w);
        self.selected_border_w = m(self.selected_border_w);
        self.icon_pad = m(self.icon_pad);
        self
    }

    /// 网格整体尺寸（含内缩）。
    pub fn grid_size(&self) -> (f32, f32) {
        let w = self.inset * 2.0
            + self.cols as f32 * self.cell
            + (self.cols.saturating_sub(1)) as f32 * self.gap;
        let h = self.inset * 2.0
            + self.rows as f32 * self.cell
            + (self.rows.saturating_sub(1)) as f32 * self.gap;
        (w, h)
    }

    /// 每个格位的矩形（行优先，共 cols*rows 个）。
    pub fn cell_rects(&self, origin: (f32, f32)) -> Vec<Rect> {
        let mut out = Vec::with_capacity((self.cols * self.rows) as usize);
        for row in 0..self.rows {
            for col in 0..self.cols {
                let x = origin.0 + self.inset + col as f32 * (self.cell + self.gap);
                let y = origin.1 + self.inset + row as f32 * (self.cell + self.gap);
                out.push(Rect::new(x, y, self.cell, self.cell));
            }
        }
        out
    }

    /// 绘制网格。
    ///
    /// - `selected`：选中格下标（None 不画高亮）。
    /// - `icons`：每个格位的图标占位色；`Some(color)` 用该色填充占位，
    ///   `None` 只画空占位框。长度不足时其余格位仍画空占位。
    pub fn draw(
        &self,
        fb: &mut Framebuffer,
        origin: (f32, f32),
        selected: Option<usize>,
        icons: &[Option<u32>],
    ) {
        let rects = self.cell_rects(origin);
        for (i, r) in rects.iter().enumerate() {
            fb.rect(*r, self.cell_fill);
            stroke_rect(fb, *r, self.border_w, self.cell_border);

            // 图标占位（先画，选中叠加在其上）。
            let ir = r.inset(self.icon_pad);
            if let Some(Some(color)) = icons.get(i) {
                fb.rect(ir, *color);
            } else {
                fb.rect(ir, self.icon_fill);
            }
            stroke_rect(fb, ir, self.border_w, self.icon_border);

            if selected == Some(i) {
                fb.rect_a(*r, self.selected_fill, self.selected_fill_alpha);
                stroke_rect(fb, *r, self.selected_border_w, self.selected_border);
            }
        }
    }
}

// ===========================================================================
// 3) 按钮三态
// ===========================================================================

/// 按钮视觉状态。Godot 默认主题本身有 normal/hover/pressed/disabled，
/// 但本工程未自定义颜色/圆角（project.godot 无 theme 覆盖），故具体色值为 BECF 设计。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BtnState {
    Normal,
    Hover,
    Pressed,
    Disabled,
}

/// 按钮样式。尺寸/字号来自 Godot 选项按钮（rmvx_message_window.gd:106-107），
/// 内边距/颜色/圆角为 BECF 设计（Godot 默认主题值未在工程内，见参数文档）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ButtonStyle {
    pub font_size: f32,
    /// 最小宽（Godot :107 custom_minimum_size.x=160）。
    pub min_w: f32,
    /// 最小高（Godot :107 custom_minimum_size.y=28）。
    pub min_h: f32,
    /// 文字左右内边距（BECF 设计 12；Godot 默认主题未在工程内定量）。
    pub pad_x: f32,
    /// 文字上下内边距（BECF 设计 4；20+2*4=28=min_h）。
    pub pad_y: f32,
    /// 圆角半径。Godot 未自定义圆角，BECF 取 0（直角），不猜测引擎默认值。
    pub radius: f32,
    pub border_w: f32,
    pub normal_bg: u32,
    pub normal_fg: u32,
    pub normal_border: u32,
    pub hover_bg: u32,
    pub hover_fg: u32,
    pub hover_border: u32,
    pub pressed_bg: u32,
    pub pressed_fg: u32,
    pub pressed_border: u32,
    pub disabled_bg: u32,
    pub disabled_fg: u32,
    pub disabled_border: u32,
}

impl Default for ButtonStyle {
    fn default() -> Self {
        Self {
            font_size: 20.0,
            min_w: 160.0,
            min_h: 28.0,
            pad_x: 12.0,
            pad_y: 4.0,
            radius: 0.0,
            border_w: 1.0,
            normal_bg: 0x2E3348,
            normal_fg: 0xF2F2F2,
            normal_border: 0x6B7290,
            hover_bg: 0x3D4463,
            hover_fg: 0xFFFFFF,
            hover_border: 0xFFD24A,
            pressed_bg: 0x232838,
            pressed_fg: 0xD8D8E0,
            pressed_border: 0xFFD24A,
            disabled_bg: 0x23252E,
            disabled_fg: 0x6E7280,
            disabled_border: 0x3A3D4A,
        }
    }
}

impl ButtonStyle {
    pub fn scaled(mut self, s: f32) -> Self {
        let m = |v: f32| v * s;
        self.font_size = m(self.font_size);
        self.min_w = m(self.min_w);
        self.min_h = m(self.min_h);
        self.pad_x = m(self.pad_x);
        self.pad_y = m(self.pad_y);
        self.radius = m(self.radius);
        self.border_w = m(self.border_w);
        self
    }

    /// 按文字实测宽度与内边距计算按钮尺寸（不小于 min_w/min_h）。
    pub fn button_size(&self, text_w: f32) -> (f32, f32) {
        let w = (text_w + 2.0 * self.pad_x).max(self.min_w);
        let h = (self.font_size + 2.0 * self.pad_y).max(self.min_h);
        (w, h)
    }

    fn colors(&self, state: BtnState) -> (u32, u32, u32) {
        match state {
            BtnState::Normal => (self.normal_bg, self.normal_fg, self.normal_border),
            BtnState::Hover => (self.hover_bg, self.hover_fg, self.hover_border),
            BtnState::Pressed => (self.pressed_bg, self.pressed_fg, self.pressed_border),
            BtnState::Disabled => (self.disabled_bg, self.disabled_fg, self.disabled_border),
        }
    }

    /// 绘制按钮（文字水平/垂直居中）。
    pub fn draw(&self, ui: &mut Ui, r: Rect, label: &str, state: BtnState) {
        let (bg, fg, bd) = self.colors(state);
        if self.radius > 0.5 {
            ui.fb.rounded_rect(r, self.radius, bg);
            ui.fb.round_outline(r, self.radius, self.border_w, bd);
        } else {
            ui.fb.rect(r, bg);
            stroke_rect(ui.fb, r, self.border_w, bd);
        }
        let tw = ui.text_w(label, self.font_size);
        let tx = r.x + (r.w - tw) * 0.5;
        let ty = r.y + (r.h - self.font_size) * 0.5;
        ui.text(tx, ty, label, self.font_size, fg);
    }
}

// ===========================================================================
// 4) 列表行
// ===========================================================================

/// 列表行样式。Godot 工程没有列表控件（只有选项 VBox 与调试传送面板），
/// 以下均为 BECF 设计值；图标尺寸参考 IconSet.png 实测 384×384 按 16 列推断 24。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowStyle {
    pub row_h: f32,
    pub pad_x: f32,
    pub icon_size: f32,
    pub icon_gap: f32,
    pub font_size: f32,
    /// 文字基线相对行顶的距离；`None` 表示垂直居中。
    pub baseline: Option<f32>,
    pub selected_bar_w: f32,
    pub separator_w: f32,
    pub normal_bg: u32,
    pub normal_bg_a: u8,
    pub selected_bg: u32,
    pub selected_bg_a: u8,
    pub text_color: u32,
    pub selected_text_color: u32,
    pub selected_bar: u32,
    pub separator: u32,
    pub icon_fill: u32,
    pub icon_border: u32,
}

impl Default for RowStyle {
    fn default() -> Self {
        Self {
            row_h: 32.0,
            pad_x: 12.0,
            icon_size: 24.0,
            icon_gap: 8.0,
            font_size: 20.0,
            baseline: None,
            selected_bar_w: 3.0,
            separator_w: 1.0,
            normal_bg: 0x141726,
            normal_bg_a: 0,
            selected_bg: 0x33406B,
            selected_bg_a: 180,
            text_color: 0xE8EAF2,
            selected_text_color: 0xFFFFFF,
            selected_bar: 0xFFD24A,
            separator: 0x3A3F58,
            icon_fill: 0x3A4160,
            icon_border: 0x6B7290,
        }
    }
}

impl RowStyle {
    pub fn scaled(mut self, s: f32) -> Self {
        let m = |v: f32| v * s;
        self.row_h = m(self.row_h);
        self.pad_x = m(self.pad_x);
        self.icon_size = m(self.icon_size);
        self.icon_gap = m(self.icon_gap);
        self.font_size = m(self.font_size);
        self.baseline = self.baseline.map(|b| b * s);
        self.selected_bar_w = m(self.selected_bar_w);
        self.separator_w = m(self.separator_w);
        self
    }

    /// 第 `index` 行的矩形（x/y/w 为列表原点与宽度）。
    pub fn row_rect(&self, x: f32, y: f32, w: f32, index: usize) -> Rect {
        Rect::new(x, y + index as f32 * self.row_h, w, self.row_h)
    }

    /// 文字顶部 y（FontSet 的 y 是字形顶；基线 = y + ascent_ratio*font_size）。
    pub fn text_top(&self, row_y: f32, ascent_ratio: f32) -> f32 {
        match self.baseline {
            Some(baseline) => row_y + baseline - ascent_ratio * self.font_size,
            None => row_y + (self.row_h - self.font_size) * 0.5,
        }
    }

    /// 绘制一行：选中底 + 左侧选中条 + 图标占位 + 文字 + 底部分隔线。
    pub fn draw(
        &self,
        ui: &mut Ui,
        x: f32,
        y: f32,
        w: f32,
        index: usize,
        label: &str,
        selected: bool,
    ) {
        let r = self.row_rect(x, y, w, index);

        if selected {
            ui.fb.rect_a(r, self.selected_bg, self.selected_bg_a);
            ui.fb.rect_xywh(r.x, r.y, self.selected_bar_w, r.h, self.selected_bar);
        } else if self.normal_bg_a != 0 {
            ui.fb.rect_a(r, self.normal_bg, self.normal_bg_a);
        }

        // 左侧图标占位（垂直居中）。
        let iy = r.y + (r.h - self.icon_size) * 0.5;
        let ir = Rect::new(r.x + self.pad_x, iy, self.icon_size, self.icon_size);
        ui.fb.rect(ir, self.icon_fill);
        stroke_rect(ui.fb, ir, 1.0, self.icon_border);

        // 文字。
        let tx = r.x + self.pad_x + self.icon_size + self.icon_gap;
        let ty = self.text_top(r.y, ui.font.ascent_ratio);
        let fg = if selected {
            self.selected_text_color
        } else {
            self.text_color
        };
        ui.text(tx, ty, label, self.font_size, fg);

        // 底部分隔线。
        ui.fb.rect_xywh(
            r.x,
            r.bottom() - self.separator_w,
            r.w,
            self.separator_w,
            self.separator,
        );
    }
}

// ===========================================================================
// 内部小工具
// ===========================================================================

/// 1px（或指定宽度）矩形描边：上/下/左/右四条。
fn stroke_rect(fb: &mut Framebuffer, r: Rect, w: f32, c: u32) {
    let w = w.max(1.0);
    fb.rect_xywh(r.x, r.y, r.w, w, c);
    fb.rect_xywh(r.x, r.bottom() - w, r.w, w, c);
    fb.rect_xywh(r.x, r.y, w, r.h, c);
    fb.rect_xywh(r.right() - w, r.y, w, r.h, c);
}

/// 8 方向描边文字（Godot 消息窗 outline_size=2 的 CPU 等价）。
fn draw_outlined_text(
    ui: &mut Ui,
    x: f32,
    y: f32,
    s: &str,
    px: f32,
    c: u32,
    outline: u32,
    t: f32,
) {
    let o = t.max(1.0);
    for (dx, dy) in [
        (-o, 0.0),
        (o, 0.0),
        (0.0, -o),
        (0.0, o),
        (-o, -o),
        (o, -o),
        (-o, o),
        (o, o),
    ] {
        ui.text(x + dx, y + dy, s, px, outline);
    }
    ui.text(x, y, s, px, c);
}

/// 最近邻把源矩形 blit 到目标矩形（带 alpha 混合）。
fn blit_nearest(fb: &mut Framebuffer, skin: &Skin, src: Rect, dst: Rect) {
    let ox = dst.x.floor() as i32;
    let oy = dst.y.floor() as i32;
    let w = dst.w.ceil() as u32;
    let h = dst.h.ceil() as u32;
    let sw = src.w.max(1.0);
    let sh = src.h.max(1.0);
    let sx0 = src.x.floor() as u32;
    let sy0 = src.y.floor() as u32;
    for dy in 0..h {
        for dx in 0..w {
            let sx = sx0 + ((dx as f32 * sw / w.max(1) as f32) as u32).min(sw as u32 - 1);
            let sy = sy0 + ((dy as f32 * sh / h.max(1) as f32) as u32).min(sh as u32 - 1);
            let [r, g, b, a] = skin.px(sx, sy);
            if a == 0 {
                continue;
            }
            let color = ((r as u32) << 16) | ((g as u32) << 8) | b as u32;
            fb.blend(ox + dx as i32, oy + dy as i32, color, a);
        }
    }
}

/// RGB 线性插值（t∈[0,1]）。
fn lerp_rgb(a: u32, b: u32, t: f32) -> u32 {
    let ar = (a >> 16) & 0xFF;
    let ag = (a >> 8) & 0xFF;
    let ab = a & 0xFF;
    let br = (b >> 16) & 0xFF;
    let bg = (b >> 8) & 0xFF;
    let bb = b & 0xFF;
    let r = (ar as f32 + (br as f32 - ar as f32) * t).round() as u32;
    let g = (ag as f32 + (bg as f32 - ag as f32) * t).round() as u32;
    let bl = (ab as f32 + (bb as f32 - ab as f32) * t).round() as u32;
    (r << 16) | (g << 8) | bl
}

// ===========================================================================
// 单元测试：每个控件至少一条几何断言
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Input;
    use crate::ui::{Ui, UiState};
    use becf_core::framebuffer::Framebuffer;
    use becf_core::text::FontSet;

    #[test]
    fn nine_slice_source_margins_and_cells() {
        let ns = NineSlice::default();
        // 实测源矩形 64×64（Window.png 左上象限）。
        assert_eq!(ns.src.x, 0.0);
        assert_eq!(ns.src.y, 0.0);
        assert_eq!(ns.src.w, 64.0);
        assert_eq!(ns.src.h, 64.0);
        // RMVX 约定边距 16（像素上无硬分界，见模块文档）。
        assert_eq!(ns.left, 16);
        assert_eq!(ns.right, 16);
        assert_eq!(ns.top, 16);
        assert_eq!(ns.bottom, 16);

        let dst = Rect::new(0.0, 0.0, 200.0, 104.0);
        let cells = ns.dst_cells(dst);
        // 左上角 16×16，中心拉伸区 168×72。
        assert_eq!(cells[0], Rect::new(0.0, 0.0, 16.0, 16.0));
        assert_eq!(cells[4], Rect::new(16.0, 16.0, 168.0, 72.0));
        assert_eq!(cells[8], Rect::new(184.0, 88.0, 16.0, 16.0));
    }

    #[test]
    fn dialog_geometry_matches_godot_constants() {
        let s = DialogStyle::default();
        let view = Rect::new(0.0, 0.0, s.view_w, s.view_h);
        let b = s.box_rect(view);
        // rmvx_message_window.gd:11,41-42
        assert_eq!(b.w, 544.0);
        assert_eq!(b.h, 104.0);
        assert_eq!(b.y, 312.0);

        let t = s.text_rect(b);
        // :53-54
        assert_eq!(t.x, 16.0);
        assert_eq!(t.y, 328.0);
        assert_eq!(t.w, 512.0);
        assert_eq!(t.h, 72.0);

        // :9-12
        assert_eq!(s.pad, 16.0);
        assert_eq!(s.line_h, 24.0);
        assert_eq!(s.font_size, 20.0);
        assert_eq!(s.outline_size, 2.0);

        // 3 行恰好填满 72px 正文区（4 行在 Godot 几何下会溢出）。
        let tops = s.line_tops(t, 3);
        assert_eq!(tops, vec![328.0, 352.0, 376.0]);
    }

    #[test]
    fn grid_cell_size_and_spacing() {
        let g = GridStyle::default();
        assert_eq!(g.cell, 32.0);
        assert_eq!(g.gap, 4.0);
        let cells = g.cell_rects((0.0, 0.0));
        assert_eq!(cells.len(), (g.cols * g.rows) as usize);
        // 格位边长 32。
        assert_eq!(cells[0].w, 32.0);
        assert_eq!(cells[0].h, 32.0);
        // 第二列 x = inset + cell + gap = 12+32+4 = 48。
        assert_eq!(cells[1].x, 48.0);
        // 第二行 y = 48。
        assert_eq!(cells[g.cols as usize].y, 48.0);
        // 整体尺寸：12*2 + 6*32 + 5*4 = 236；高 12*2+4*32+3*4=164。
        assert_eq!(g.grid_size(), (236.0, 164.0));
    }

    #[test]
    fn button_padding_and_min_size() {
        let mut fb = Framebuffer::new(64, 64);
        let mut font = FontSet::load_system();
        let input = Input::default();
        let mut ui_state = UiState::new();
        let mut ui = Ui::new(&mut fb, &mut font, &input, &mut ui_state);
        let st = ButtonStyle::default();
        assert_eq!(st.min_w, 160.0);
        assert_eq!(st.min_h, 28.0);
        assert_eq!(st.pad_x, 12.0);
        assert_eq!(st.pad_y, 4.0);

        // 短标签被最小宽兜底。
        let (w, h) = st.button_size(ui.text_w("OK", st.font_size));
        assert_eq!(h, 28.0);
        assert!(w >= 160.0);

        // 长标签：宽 = 文字宽 + 2*pad_x，且超过最小宽。
        let long = "012345678901234567890123456789";
        let tw = ui.text_w(long, st.font_size);
        let (w2, _) = st.button_size(tw);
        assert!((w2 - (tw + 2.0 * st.pad_x)).abs() < 0.01);
        assert!(w2 > st.min_w);
    }

    #[test]
    fn row_height_and_baseline() {
        let r = RowStyle::default();
        assert_eq!(r.row_h, 32.0);
        let rects: Vec<Rect> = (0..3).map(|i| r.row_rect(0.0, 10.0, 200.0, i)).collect();
        assert_eq!(rects[0].y, 10.0);
        assert_eq!(rects[1].y, 42.0);
        assert_eq!(rects[2].y, 74.0);

        // 自动垂直居中：top = row_y + (32-20)/2 = row_y+6。
        let top = r.text_top(10.0, 0.82);
        assert!((top - 16.0).abs() < 0.01);

        // 显式基线：top = baseline - ascent*font_size。
        let r2 = RowStyle {
            baseline: Some(22.0),
            ..RowStyle::default()
        };
        let top2 = r2.text_top(0.0, 0.82);
        assert!((top2 - (22.0 - 0.82 * 20.0)).abs() < 0.01);
    }

    #[test]
    fn dialog_draw_does_not_panic_and_writes_pixels() {
        let mut fb = Framebuffer::new(544, 416);
        let mut font = FontSet::load_system();
        let input = Input::default();
        let mut ui_state = UiState::new();
        let mut ui = Ui::new(&mut fb, &mut font, &input, &mut ui_state);
        let st = DialogStyle::default();
        let layout = st.draw(
            &mut ui,
            Rect::new(0.0, 0.0, 544.0, 416.0),
            "第一行\n第二行",
            Some("薇奥拉"),
            true,
            None,
        );
        assert_eq!(layout.line_tops.len(), 2);
        assert!(layout.name_rect.is_some());
        assert!(layout.arrow_rect.is_some());
        // 对话框区域应有非背景像素（兜底纯色 alpha 混合后）。
        let px = fb.get(272, 360);
        assert_ne!(px & 0x00FF_FFFF, 0x000000);
    }
}

// ===========================================================================
// 临时实拍驱动（默认不跑；出图：
//   cargo +nightly test -p becf-engine --lib ui_widgets -- --ignored ui_parity_shots
// 跑完可保留为 #[ignore]，不会拖慢常规测试）
// ===========================================================================

#[cfg(test)]
mod shots {
    use super::*;
    use crate::input::Input;
    use crate::ui::{Ui, UiState};
    use becf_core::framebuffer::Framebuffer;
    use becf_core::text::FontSet;

    const SKIN_PATH: &str = r"E:\MajonoIeGodot\assets\Graphics\System\Window.png";
    const OUT_DIR: &str = r"E:\becf\docs\2d\shots\ui-parity\becf";
    const S: f32 = 2.0;

    fn tag(ui: &mut Ui, x: f32, y: f32, text: &str) {
        let px = 11.0 * S;
        for (dx, dy) in [
            (-1.0, 0.0),
            (1.0, 0.0),
            (0.0, -1.0),
            (0.0, 1.0),
            (-1.0, -1.0),
            (1.0, -1.0),
            (-1.0, 1.0),
            (1.0, 1.0),
        ] {
            ui.text(x * S + dx, y * S + dy, text, px, 0x000000);
        }
        ui.text(x * S, y * S, text, px, 0xFFE066);
    }

    fn panel(ui: &mut Ui, skin: Option<&Skin>, r: Rect, title: &str) {
        let ns = NineSlice::default().scaled(S);
        ns.draw(ui.fb, r, skin);
        tag(ui, r.x / S + 8.0, r.y / S + 6.0, title);
    }

    fn new_frame() -> (Framebuffer, FontSet, Input, UiState) {
        let mut fb = Framebuffer::new((544.0 * S) as usize, (416.0 * S) as usize);
        fb.gradient_v(
            Rect::new(0.0, 0.0, 544.0 * S, 416.0 * S),
            0x232842,
            0x0E101A,
        );
        let font = FontSet::load_system();
        let input = Input::default();
        let st = UiState::new();
        (fb, font, input, st)
    }

    fn save(fb: &Framebuffer, name: &str) {
        let path = format!("{OUT_DIR}\\{name}");
        fb.save_png(&path).expect("save png");
        eprintln!("[ui-parity] {path} {}x{}", fb.width, fb.height);
    }

    #[test]
    #[ignore = "手动出图：cargo test -p becf-engine --lib ui_widgets -- --ignored ui_parity_shots"]
    fn ui_parity_shots() {
        let skin = Skin::load_png(SKIN_PATH).ok();
        if skin.is_none() {
            eprintln!("[ui-parity] 警告：未读到 {SKIN_PATH}，使用程序化等价皮肤");
        }

        // ---------- 主菜单 ----------
        {
            let (mut fb, mut font, input, mut st) = new_frame();
            let mut ui = Ui::new(&mut fb, &mut font, &input, &mut st);
            let rr = |x: f32, y: f32, w: f32, h: f32| {
                Rect::new(x * S, y * S, w * S, h * S)
            };

            ui.text_center(272.0 * S, 20.0 * S, "魔女之家 · BECF 控件比对（主菜单）", 22.0 * S, 0xFFFFFF);

            // 左：Row 列表 + Button 四态
            let left = rr(20.0, 56.0, 248.0, 344.0);
            panel(&mut ui, skin.as_ref(), left, "NineSlice 九宫格面板");
            tag(&mut ui, 32.0, 84.0, "Row 列表行（选中条+分隔线）");
            let row = RowStyle::default().scaled(S);
            let items = ["开始游戏", "继续游戏", "设置", "读取存档"];
            for (i, it) in items.iter().enumerate() {
                row.draw(
                    &mut ui,
                    32.0 * S,
                    96.0 * S,
                    224.0 * S,
                    i,
                    it,
                    i == 1,
                );
            }
            tag(&mut ui, 32.0, 240.0, "Button 三态（normal/hover/pressed/disabled）");
            let btn = ButtonStyle::default().scaled(S);
            let states = [
                ("开始", BtnState::Normal),
                ("继续", BtnState::Hover),
                ("设置", BtnState::Pressed),
                ("退出", BtnState::Disabled),
            ];
            for (i, (label, stt)) in states.iter().enumerate() {
                let col = (i % 2) as f32;
                let rowi = (i / 2) as f32;
                let r = rr(32.0 + col * 112.0, 256.0 + rowi * 36.0, 104.0, 28.0);
                btn.draw(&mut ui, r, label, *stt);
            }

            // 右：Grid 背包格 + 按钮
            let right = rr(284.0, 56.0, 240.0, 344.0);
            panel(&mut ui, skin.as_ref(), right, "NineSlice 面板（背包区）");
            tag(&mut ui, 296.0, 84.0, "Grid 背包格位（选中高亮+图标占位）");
            let grid = GridStyle::default().scaled(S);
            let icons: Vec<Option<u32>> = vec![
                Some(0xC080FF),
                Some(0x84AAFF),
                None,
                Some(0xFFD24A),
                None,
                Some(0x6FD6A0),
                None,
                Some(0xE07070),
                None,
                None,
                Some(0x9AA7FF),
                None,
            ];
            grid.draw(
                ui.fb,
                (296.0 * S, 96.0 * S),
                Some(3),
                &icons,
            );
            tag(&mut ui, 296.0, 252.0, "Button（操作）");
            let b1 = rr(296.0, 264.0, 104.0, 28.0);
            btn.draw(&mut ui, b1, "使用", BtnState::Normal);
            let b2 = rr(408.0, 264.0, 104.0, 28.0);
            btn.draw(&mut ui, b2, "丢弃", BtnState::Disabled);
            tag(&mut ui, 296.0, 312.0, "Row 物品详情行");
            row.draw(&mut ui, 296.0 * S, 324.0 * S, 216.0 * S, 0, "草药 ×3", true);
            row.draw(&mut ui, 296.0 * S, 356.0 * S, 216.0 * S, 1, "旧钥匙", false);

            drop(ui);
            save(&fb, "main-menu.png");
        }

        // ---------- 对话框 ----------
        {
            let (mut fb, mut font, input, mut st) = new_frame();
            let mut ui = Ui::new(&mut fb, &mut font, &input, &mut st);
            let rr = |x: f32, y: f32, w: f32, h: f32| {
                Rect::new(x * S, y * S, w * S, h * S)
            };

            // 伪场景背景：几条暗色横带。
            for i in 0..8 {
                ui.fb.rect_xywh(0.0, (40.0 + i as f32 * 34.0) * S, 544.0 * S, 20.0 * S, 0x1A1E30);
            }
            ui.text_center(272.0 * S, 16.0 * S, "对话框场景（Dialog + 选项按钮 + 快捷栏/记录）", 18.0 * S, 0xFFFFFF);

            // 顶部快捷 Grid。
            tag(&mut ui, 16.0, 48.0, "Grid 快捷道具栏");
            let gsmall = GridStyle {
                cell: 24.0,
                gap: 4.0,
                inset: 0.0,
                rows: 1,
                ..GridStyle::default()
            }
            .scaled(S);
            gsmall.draw(
                ui.fb,
                (16.0 * S, 60.0 * S),
                Some(1),
                &[Some(0xC080FF), Some(0x84AAFF), None, Some(0xFFD24A), None, None],
            );

            // 左侧对话记录 Row。
            tag(&mut ui, 16.0, 96.0, "Row 对话记录");
            let row = RowStyle {
                row_h: 24.0,
                icon_size: 16.0,
                font_size: 16.0,
                ..RowStyle::default()
            }
            .scaled(S);
            for (i, it) in ["……门在身后关上了。", "魔女的气息逼近。", "要继续前进吗？"]
                .iter()
                .enumerate()
            {
                row.draw(&mut ui, 16.0 * S, 108.0 * S, 232.0 * S, i, it, i == 2);
            }

            // 右侧选项按钮（Godot :106-107 160×28@20）。
            tag(&mut ui, 336.0, 120.0, "Button 选项（160×28 @20）");
            let btn = ButtonStyle::default().scaled(S);
            for (i, (lab, stt)) in [
                ("是", BtnState::Normal),
                ("否", BtnState::Hover),
                ("再想想", BtnState::Disabled),
            ]
            .iter()
            .enumerate()
            {
                let r = rr(336.0, 136.0 + i as f32 * 36.0, 160.0, 28.0);
                btn.draw(&mut ui, r, lab, *stt);
            }

            // 底部主对话框（含名字条与 ▼）。
            let dlg = DialogStyle::default().scaled(S);
            let view = Rect::new(0.0, 0.0, 544.0 * S, 416.0 * S);
            dlg.draw(
                &mut ui,
                view,
                "这里是魔女的家。\n走廊深处传来低沉的笑声……",
                Some("薇奥拉"),
                true,
                skin.as_ref(),
            );
            tag(&mut ui, 16.0, 252.0, "Dialog 九宫格对话框（名字条 + ▼ 继续箭头）");

            drop(ui);
            save(&fb, "dialog.png");
        }

        // ---------- 背包 ----------
        {
            let (mut fb, mut font, input, mut st) = new_frame();
            let mut ui = Ui::new(&mut fb, &mut font, &input, &mut st);
            let rr = |x: f32, y: f32, w: f32, h: f32| {
                Rect::new(x * S, y * S, w * S, h * S)
            };

            let win = rr(24.0, 32.0, 496.0, 352.0);
            panel(&mut ui, skin.as_ref(), win, "NineSlice 背包窗口");
            ui.text(48.0 * S, 60.0 * S, "背包", 20.0 * S, 0xFFFFFF);

            // 左：大 Grid。
            tag(&mut ui, 48.0, 88.0, "Grid 背包格位（6×4，选中高亮）");
            let grid = GridStyle::default().scaled(S);
            let icons: Vec<Option<u32>> = (0..24)
                .map(|i| match i % 5 {
                    0 => Some(0xC080FF),
                    1 => Some(0x84AAFF),
                    3 => Some(0xFFD24A),
                    4 => Some(0x6FD6A0),
                    _ => None,
                })
                .collect();
            grid.draw(ui.fb, (48.0 * S, 100.0 * S), Some(7), &icons);

            // 右：物品 Row 列表。
            tag(&mut ui, 300.0, 88.0, "Row 物品列表");
            let row = RowStyle::default().scaled(S);
            let items = ["治疗草药", "旧钥匙", "魔女的日记", "银匕首", "夜光石"];
            for (i, it) in items.iter().enumerate() {
                row.draw(&mut ui, 300.0 * S, 100.0 * S, 196.0 * S, i, it, i == 0);
            }

            // 底部按钮。
            tag(&mut ui, 300.0, 300.0, "Button 操作");
            let btn = ButtonStyle::default().scaled(S);
            let b1 = rr(300.0, 312.0, 60.0, 28.0);
            btn.draw(&mut ui, b1, "使用", BtnState::Normal);
            let b2 = rr(368.0, 312.0, 60.0, 28.0);
            btn.draw(&mut ui, b2, "丢弃", BtnState::Hover);
            let b3 = rr(436.0, 312.0, 60.0, 28.0);
            btn.draw(&mut ui, b3, "关闭", BtnState::Disabled);

            drop(ui);
            save(&fb, "inventory.png");
        }
    }
}
