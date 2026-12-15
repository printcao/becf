//! HUD 字体图集（glyph atlas）：把 `FontSet` 的字形覆盖率位图烘进一张 RGBA 纹理，
//! 供 [`crate::ui_batch::UiBatch`] 用“逐字四边形”方式在 GPU 上画文字。
//!
//! 口径（`docs/port/红线-渲染后端.md`：“HUD/文字不许 CPU 软光栅出最终帧，必须
//! GPU 纹理四边形 + 字体图集”）：
//! * 图集纹素是 `(255,255,255,coverage)`，GPU 侧 `GL_MODULATE` 用顶点色染色，
//!   因此一套字形可以按需上任意颜色/透明度；
//! * 字形几何（`w/h/xmin/ymin/advance`）与 CPU 路径 [`becf_core::text::FontSet::draw_alpha`]
//!   共用同一份 fontdue 缓存，位置逐位一致；唯一差别是 `px` 量化到 `1/4`，
//!   再放大到目标四边形（最大 0.18px 的尺寸差，见 `quantized_px`）。
//! * 图集左上角固定 8×8 纯白块，作为“纯色/渐变四边形”的采样源（UI 的实心矩形、
//!   圆、线、扇形都从这一块取 UV）。
//! * 图集内容变化时 [`TextAtlas::texture`] 会重建 `Texture`（新 `id`，GPU 侧按 id
//!   缓存，因此会自动重传一次）；一轮帧之后不再变化，稳态就是“上传一次”。

use std::collections::HashMap;

use becf_core::text::FontSet;
use becf_core::texture::{FilterMode, Texture, WrapMode};

/// 图集宽（像素）。
pub const ATLAS_W: u32 = 1024;
/// 图集高（像素）。
pub const ATLAS_H: u32 = 1024;

/// 纯白块边长（左上角），纯色/渐变四边形的采样源。
const SOLID: u32 = 8;
/// 字格四周留 1px，避免双线性采样串色。
const PAD: u32 = 1;

/// 一个字在图集里的落位与排版度量。
#[derive(Clone, Copy, Debug)]
pub struct Cell {
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    /// 位图宽高（像素）。
    pub w: u32,
    pub h: u32,
    pub xmin: i32,
    pub ymin: i32,
    pub advance: f32,
    /// 实际烘焙用的字号（量化后）。
    pub px: f32,
}

/// 图集：RGBA8 像素 + 字形索引 + 货架式打包游标。
pub struct TextAtlas {
    rgba: Vec<u8>,
    cells: HashMap<(char, u32), Cell>,
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
    /// 像素内容版本；自增即代表需要重建 `Texture`。
    rev: u64,
    tex: Option<Texture>,
    tex_rev: u64,
    /// 打包溢出计数（空间不足的字形被丢弃，日志里必须为 0）。
    overflow: u64,
    /// 已烘焙字形数。
    baked: u64,
}

impl TextAtlas {
    pub fn new() -> Self {
        let mut rgba = vec![0u8; (ATLAS_W * ATLAS_H * 4) as usize];
        // 左上 8×8 纯白（含 alpha=255）：纯色四边形取其中的纹素中心。
        for y in 0..SOLID {
            for x in 0..SOLID {
                let i = ((y * ATLAS_W + x) * 4) as usize;
                rgba[i] = 255;
                rgba[i + 1] = 255;
                rgba[i + 2] = 255;
                rgba[i + 3] = 255;
            }
        }
        TextAtlas {
            rgba,
            cells: HashMap::new(),
            shelf_x: SOLID + PAD,
            shelf_y: PAD,
            shelf_h: SOLID,
            rev: 1,
            tex: None,
            tex_rev: 0,
            overflow: 0,
            baked: 0,
        }
    }

    /// 字号量化：`glyph()` 的缓存 key 是 `px*4` 取整，这里显式对齐到 `1/4`，
    /// 使图集与 CPU 路径命中同一格字形。
    #[inline]
    pub fn quantized_px(px: f32) -> f32 {
        ((px * 4.0).round() / 4.0).max(4.0)
    }

    /// 纯白块纹素中心 UV（采样纯色用）。
    #[inline]
    pub fn solid_uv(&self) -> (f32, f32) {
        let cx = (SOLID as f32) * 0.5;
        let cy = (SOLID as f32) * 0.5;
        (cx / ATLAS_W as f32, cy / ATLAS_H as f32)
    }

    /// 取（必要时烘焙）一个字形。
    pub fn glyph(&mut self, font: &mut FontSet, ch: char, px: f32) -> Option<Cell> {
        let pxq = Self::quantized_px(px);
        let key = (ch, (pxq * 4.0) as u32);
        if let Some(c) = self.cells.get(&key) {
            return Some(*c);
        }
        if ch == ' ' || ch == '\n' || ch == '\r' || ch == '\t' {
            // 空白字符只占位，不进图集。
            let adv = font.measure(&ch.to_string(), pxq);
            let cell = Cell {
                u0: 0.0,
                v0: 0.0,
                u1: 0.0,
                v1: 0.0,
                w: 0,
                h: 0,
                xmin: 0,
                ymin: 0,
                advance: if adv > 0.0 { adv } else { pxq * 0.3 },
                px: pxq,
            };
            self.cells.insert(key, cell);
            return Some(cell);
        }
        let Some(g) = font.glyph_bitmap(ch, pxq) else {
            // 字体缺失/字符无字形：给一个空白占位（advance 取半个字号，与 CPU 路径一致）。
            let cell = Cell {
                u0: 0.0,
                v0: 0.0,
                u1: 0.0,
                v1: 0.0,
                w: 0,
                h: 0,
                xmin: 0,
                ymin: 0,
                advance: pxq * 0.5,
                px: pxq,
            };
            self.cells.insert(key, cell);
            return Some(cell);
        };
        let (w, h) = (g.w as u32, g.h as u32);
        let (xmin, ymin, advance) = (g.xmin, g.ymin, g.advance);
        if w == 0 || h == 0 {
            let cell = Cell {
                u0: 0.0,
                v0: 0.0,
                u1: 0.0,
                v1: 0.0,
                w: 0,
                h: 0,
                xmin,
                ymin,
                advance,
                px: pxq,
            };
            self.cells.insert(key, cell);
            return Some(cell);
        }
        // 货架打包：宽度不够就换行。
        let need_w = w + PAD * 2;
        let need_h = h + PAD * 2;
        if self.shelf_x + need_w > ATLAS_W {
            self.shelf_y += self.shelf_h;
            self.shelf_x = PAD;
            self.shelf_h = 0;
        }
        if self.shelf_y + need_h > ATLAS_H {
            self.overflow += 1;
            return None;
        }
        let ox = self.shelf_x + PAD;
        let oy = self.shelf_y + PAD;
        self.shelf_x += need_w;
        self.shelf_h = self.shelf_h.max(need_h);
        // 复制覆盖率到图集（白 RGB + 覆盖率 alpha）。
        for row in 0..h as usize {
            for col in 0..w as usize {
                let a = g.alpha[row * w as usize + col];
                if a == 0 {
                    continue;
                }
                let dst = (((oy as usize + row) * ATLAS_W as usize) + (ox as usize + col)) * 4;
                self.rgba[dst] = 255;
                self.rgba[dst + 1] = 255;
                self.rgba[dst + 2] = 255;
                self.rgba[dst + 3] = a;
            }
        }
        self.rev += 1;
        self.baked += 1;
        let cell = Cell {
            u0: ox as f32 / ATLAS_W as f32,
            v0: oy as f32 / ATLAS_H as f32,
            u1: (ox + w) as f32 / ATLAS_W as f32,
            v1: (oy + h) as f32 / ATLAS_H as f32,
            w,
            h,
            xmin,
            ymin,
            advance,
            px: pxq,
        };
        self.cells.insert(key, cell);
        Some(cell)
    }

    /// 拿纹理（内容变过就重建 —— GPU 侧按 `Texture::id` 缓存，重建即触发一次上传）。
    pub fn texture(&mut self) -> &Texture {
        if self.tex.is_none() || self.tex_rev != self.rev {
            let tex = Texture::new(ATLAS_W, ATLAS_H, self.rgba.clone())
                .expect("图集尺寸与像素长度必须自洽")
                // 字形是 1:1 贴到屏幕（不做缩放），**必须 Nearest**：线性采样会把
            // 覆盖率在位图边缘再模糊一次，和旧 `FontSet` 直 blit 出现整圈 1px 差异。
            .with_filter(FilterMode::Nearest)
                .with_wrap(WrapMode::Clamp);
            self.tex_rev = self.rev;
            self.tex = Some(tex);
        }
        self.tex.as_ref().expect("刚赋值")
    }

    /// 已烘焙字形数（日志/验收用）。
    pub fn baked(&self) -> u64 {
        self.baked
    }

    /// 缓存的字形 key 数（含空白/缺字占位；累积，不随帧清空）。
    /// 性能回归用：若该值随帧数线性增长，说明 key 含帧号/未量化字号。
    pub fn cells_len(&self) -> usize {
        self.cells.len()
    }

    /// 打包溢出数（必须 0；非 0 说明图集放不下，需要加图集尺寸）。
    pub fn overflow(&self) -> u64 {
        self.overflow
    }

    /// 图集尺寸（日志用）。
    pub fn size(&self) -> (u32, u32) {
        (ATLAS_W, ATLAS_H)
    }
}

impl Default for TextAtlas {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn font() -> FontSet {
        FontSet::load_system()
    }

    #[test]
    fn solid_block_is_white_and_uv_inside_atlas() {
        let a = TextAtlas::new();
        let (u, v) = a.solid_uv();
        assert!(u > 0.0 && u < 1.0 && v > 0.0 && v < 1.0);
        let i = ((4 * ATLAS_W + 4) * 4) as usize;
        assert_eq!(&a.rgba[i..i + 4], &[255, 255, 255, 255]);
    }

    #[test]
    fn glyph_bakes_once_and_caches() {
        let mut f = font();
        let mut a = TextAtlas::new();
        if !f.is_ok() {
            return; // 无系统字体：跳过（CI 无字体环境）
        }
        let c1 = a.glyph(&mut f, '伊', 15.5).expect("应能烘焙");
        let c2 = a.glyph(&mut f, '伊', 15.5).expect("第二次走缓存");
        assert_eq!(a.baked(), 1, "同一字形只烘一次");
        assert_eq!((c1.u0, c1.v0), (c2.u0, c2.v0));
        assert!(c1.w > 0 && c1.h > 0);
        assert!(c1.u1 > c1.u0 && c1.v1 > c1.v0);
    }

    #[test]
    fn quantized_px_matches_glyph_cache_key() {
        // glyph() 的 key 是 (px*4) as u32；量化后两者必须相等。
        for px in [9.0f32, 11.5, 13.333, 15.5, 22.0] {
            let q = TextAtlas::quantized_px(px);
            assert_eq!((q * 4.0) as u32, (q * 4.0).round() as u32);
            assert!((q - px).abs() <= 0.125 + 1e-6);
        }
    }

    #[test]
    fn texture_rebuilds_only_when_glyphs_added() {
        let mut f = font();
        let mut a = TextAtlas::new();
        if !f.is_ok() {
            return;
        }
        let id1 = a.texture().id;
        let id1b = a.texture().id;
        assert_eq!(id1, id1b, "无新字形时不得重建");
        let _ = a.glyph(&mut f, '魔', 15.5);
        let id2 = a.texture().id;
        assert_ne!(id1, id2, "加了字形必须换新 id（触发 GPU 重传）");
        let id2b = a.texture().id;
        assert_eq!(id2, id2b);
    }
}
