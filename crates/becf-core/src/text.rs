//! 文字渲染：加载系统 TrueType 字体，字形位图缓存，alpha 混合上屏。
//! 中文/日文都走同一路径，不需要额外字体文件。

use crate::color::Color;
use crate::framebuffer::Framebuffer;
use std::collections::HashMap;

struct Glyph {
    w: usize,
    h: usize,
    xmin: i32,
    ymin: i32,
    advance: f32,
    alpha: Vec<u8>,
}

pub struct FontSet {
    font: Option<fontdue::Font>,
    cache: HashMap<(char, u32), Glyph>,
    pub name: String,
    pub ascent_ratio: f32,
}

/// 单字覆盖率位图（只读视图，生命周期绑定 [`FontSet::glyph_bitmap`] 的借用）。
pub struct GlyphBitmap<'a> {
    pub w: usize,
    pub h: usize,
    pub xmin: i32,
    pub ymin: i32,
    pub advance: f32,
    /// 覆盖率高 8 位，长度 `w*h`，行优先、顶部在前。
    pub alpha: &'a [u8],
}

const CANDIDATES: &[(&str, u32)] = &[
    (r"C:\Windows\Fonts\msyh.ttc", 0),
    (r"C:\Windows\Fonts\msyhbd.ttc", 0),
    (r"C:\Windows\Fonts\deng.ttf", 0),
    (r"C:\Windows\Fonts\simhei.ttf", 0),
    (r"C:\Windows\Fonts\simsun.ttc", 0),
    (r"C:\Windows\Fonts\segoeui.ttf", 0),
    (r"C:\Windows\Fonts\arial.ttf", 0),
];

impl FontSet {
    pub fn load_system() -> Self {
        Self::load_paths(CANDIDATES)
    }

    /// 按候选列表加载指定字体（顺序即优先级）。
    /// HUD 要按原作字体栈取字：\-\-fd 走宋体（serif 栈末位 SimSun）、\-\-fb 走楷体/雅黑。
    pub fn load_paths(candidates: &[(&str, u32)]) -> Self {
        for (path, idx) in candidates {
            let Ok(data) = std::fs::read(path) else { continue };
            let settings = fontdue::FontSettings {
                collection_index: *idx,
                ..Default::default()
            };
            if let Ok(font) = fontdue::Font::from_bytes(data, settings) {
                let name = std::path::Path::new(path)
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "font".into());
                return FontSet {
                    font: Some(font),
                    cache: HashMap::new(),
                    name,
                    ascent_ratio: 0.82,
                };
            }
        }
        FontSet {
            font: None,
            cache: HashMap::new(),
            name: "none".into(),
            ascent_ratio: 0.82,
        }
    }

    pub fn is_ok(&self) -> bool {
        self.font.is_some()
    }

    fn glyph(&mut self, ch: char, px: f32) -> Option<&Glyph> {
        let font = self.font.as_ref()?;
        let q = ((px * 4.0) as u32).max(8);
        let key = (ch, q);
        if !self.cache.contains_key(&key) {
            let size = q as f32 / 4.0;
            let (m, bmp) = font.rasterize(ch, size);
            self.cache.insert(
                key,
                Glyph {
                    w: m.width,
                    h: m.height,
                    xmin: m.xmin,
                    ymin: m.ymin,
                    advance: m.advance_width,
                    alpha: bmp,
                },
            );
        }
        self.cache.get(&key)
    }

    /// 取单字位图（供 GPU 字体图集烘焙；不改变 CPU 绘制行为）。
    ///
    /// 返回的 `alpha` 是 `fontdue` 的覆盖率位图（行优先、顶部在前），尺寸/偏移
    /// 与 [`Self::draw_alpha`] 内部使用的是同一份缓存，因此图集与 CPU 路径
    /// 的字形几何逐位一致。`px` 会按 `1/4` 量化（同 `glyph()` 的 key）。
    pub fn glyph_bitmap(&mut self, ch: char, px: f32) -> Option<GlyphBitmap<'_>> {
        let g = self.glyph(ch, px)?;
        Some(GlyphBitmap {
            w: g.w,
            h: g.h,
            xmin: g.xmin,
            ymin: g.ymin,
            advance: g.advance,
            alpha: &g.alpha,
        })
    }

    /// 文本宽度（含字距），不会换行。
    pub fn measure(&mut self, text: &str, px: f32) -> f32 {
        let mut w = 0.0;
        for ch in text.chars() {
            if ch == '\n' {
                continue;
            }
            let adv = match self.glyph(ch, px) {
                Some(g) => g.advance,
                None => px * 0.5,
            };
            w += adv;
        }
        w
    }

    /// y 为文字顶部；返回实际行高。
    pub fn draw(&mut self, fb: &mut Framebuffer, x: f32, y: f32, text: &str, px: f32, c: Color) -> f32 {
        self.draw_alpha(fb, x, y, text, px, c, 255)
    }

    pub fn draw_alpha(
        &mut self,
        fb: &mut Framebuffer,
        x: f32,
        y: f32,
        text: &str,
        px: f32,
        c: Color,
        alpha: u8,
    ) -> f32 {
        let line_h = px;
        let mut pen_x = x;
        let baseline = y + px * self.ascent_ratio;
        for ch in text.chars() {
            if ch == '\n' {
                continue;
            }
            if ch == ' ' {
                pen_x += self.glyph(' ', px).map(|g| g.advance).unwrap_or(px * 0.3);
                continue;
            }
            let Some(g) = self.glyph(ch, px) else {
                pen_x += px * 0.5;
                continue;
            };
            let gx = pen_x + g.xmin as f32;
            let gy = baseline - g.ymin as f32 - g.h as f32;
            let (w, h) = (g.w, g.h);
            let adv = g.advance;
            // g 只借用 self.cache，fb 独立，可同时读写
            let alpha_copy: &[u8] = &g.alpha;
            let x0 = gx.floor() as i32;
            let y0 = gy.floor() as i32;
            for row in 0..h {
                for col in 0..w {
                    let a = alpha_copy[row * w + col];
                    if a == 0 {
                        continue;
                    }
                    let ea = (a as u32 * alpha as u32 / 255) as u8;
                    fb.blend(x0 + col as i32, y0 + row as i32, c, ea);
                }
            }
            pen_x += adv;
        }
        line_h
    }

    /// 描边文字：用于像素风标题和 HUD 高对比度。
    pub fn draw_outlined(
        &mut self,
        fb: &mut Framebuffer,
        x: f32,
        y: f32,
        text: &str,
        px: f32,
        c: Color,
        outline: Color,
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
            self.draw(fb, x + dx, y + dy, text, px, outline);
        }
        self.draw(fb, x, y, text, px, c);
    }

    pub fn draw_center(
        &mut self,
        fb: &mut Framebuffer,
        cx: f32,
        y: f32,
        text: &str,
        px: f32,
        c: Color,
    ) {
        let w = self.measure(text, px);
        self.draw(fb, cx - w * 0.5, y, text, px, c);
    }
}
