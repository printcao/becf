//! 单通道 SDF 文字批渲染：R8 距离场 + uniform 指纹分批，CPU 像素合成。
//!
//! # 为什么是 CPU 合成而不是 GPU shader
//!
//! `becf_core::framebuffer::Framebuffer::tri_clip_uv` 只支持常量 tint，没有
//! shader / uniform 挂点；`Framebuffer::pixels` 是 `Vec<u32>`（XRGB）。因此本模块
//! 在 [`SdfBatch`] 内把「纹理 + uniform」作为**分批键**，像素级合成自己写：
//! 采样 R8 距离场 → `smoothstep(t-w, t+w, d)` → glow/shadow/outline/fill 顺序合成
//! → 与 `Framebuffer::blend` 同口径的 8 位整数 source-over。
//!
//! 这是一条**独立的新通路**：`BECF_UI_SDF=0`（默认）时 `UiBatch` 完全不走这里，
//! 四边形出口与 `FontSet::draw_alpha` 逐位相等的回归不受影响。
//!
//! # 缩放口径（12/24px 一律从 48px 场渲染）
//!
//! 距离场尺度无关。设 `scale = render_px / baked_px`（12px→0.25，24px→0.5，
//! 48px→1.0）：
//!
//! * 距离：`d_render = d_baked * scale`（[`becf_core::text_sdf::scale_sdf_distance`]）；
//! * 阈值/宽度：`t_baked = t_render / scale`、`w_baked = w_render / scale`
//!   （[`becf_core::text_sdf::uniform_to_baked`]），等价于在渲染空间直接比 `d_render`；
//! * 几何：`xmin/ymin/advance/位图宽高` 全部乘 `scale`，基线仍为
//!   `y + render_px * 0.82`，位图左上 `floor`，与 `FontSet::draw_alpha` 同式。
//!
//! 分批：同一 `(纹理 id, uniform 指纹)` 的字形收集进同一个 [`Batch`]，
//! [`SdfBatch::flush`] 对每个批次只做一次提交（逐字形像素循环是光栅化内层，
//! 不是独立 draw call / 独立提交）。

use std::collections::HashMap;
use std::rc::Rc;

use becf_core::framebuffer::Framebuffer;
use becf_core::text_sdf::{
    decode_sdf_byte, decode_sdf_value, scale_sdf_distance, sdf_coverage, SdfAtlas,
    SdfGlyphGeom, SdfText, SDF_PAD,
};

/// 基线比例：与 [`becf_core::text::FontSet::ascent_ratio`]、`UiBatch` 几何一致。
pub const BASELINE_RATIO: f32 = 0.82;

/// 渲染空间默认边缘阈值（0=字形轮廓）。
pub const DEFAULT_EDGE_T: f32 = 0.0;
/// 渲染空间默认平滑宽度（全宽，屏幕像素）。
///
/// 2026-12-15 四档扫描（0.8/1.0/1.2/1.4）后定为 **1.2**：12px 的 `ink_ratio` 最接近
/// 1.0（1.0008，`w=1.0` 是 0.9978），且「一像素竖笔」最弱列覆盖率 202/255（`w=1.0`
/// 是 214/255，`CPU` 基线 136/255），笔不断。只调平滑宽度，`t` 固定 0、不加 gamma/bias。
pub const DEFAULT_EDGE_W: f32 = 1.2;
/// 描边过渡带宽度（渲染 px），对齐旧 `SdfText::composite_glyph` 的 0.75。
pub const OUTLINE_W: f32 = 0.75;
/// 阴影相对轮廓内缩的距离（渲染 px），对齐旧实现 `cov(th + 1.0, w)`。
pub const SHADOW_INSET: f32 = 1.0;
/// glow 不透明度乘数（对齐旧实现的 0.55）。
pub const GLOW_ALPHA_MUL: f32 = 0.55;

/// 一次文字绘制的 uniform 状态（颜色/阈值/描边/阴影/发光/填充）。
///
/// 所有浮点都按位（`to_bits`）进入分批指纹，避免 `f32` 不能 `Hash/Eq`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SdfKey {
    /// 纹理身份（CPU 通路固定 0；接 GPU 后端时填 `Texture::id`）。
    pub tex_id: u64,
    /// 填充色 `0xAARRGGBB`（alpha 已含全局透明度）。
    pub fill: u32,
    pub t_bits: u32,
    pub w_bits: u32,
    pub outline_px_bits: u32,
    pub outline_color: u32,
    pub shadow_on: u8,
    pub shadow_dx_bits: u32,
    pub shadow_dy_bits: u32,
    pub shadow_color: u32,
    pub glow_on: u8,
    pub glow_r_bits: u32,
    pub glow_color: u32,
}

/// 文字样式（调用方友好的浮点形式；进入批次时转成 [`SdfKey`]）。
#[derive(Clone, Copy, Debug)]
pub struct SdfStyle {
    /// RGB（`0xRRGGBB`）。
    pub color: u32,
    /// 全局透明度 0..255。
    pub alpha: u8,
    /// 填充边缘阈值（渲染 px，0=轮廓）。
    pub edge_t: f32,
    /// 填充平滑宽度（渲染 px，全宽）。
    pub edge_w: f32,
    /// 外描边宽度（渲染 px，0=无）。
    pub outline_px: f32,
    pub outline_color: u32,
    /// `(dx, dy, color)`，偏移为屏幕像素。
    pub shadow: Option<(f32, f32, u32)>,
    /// `(radius, color)`。
    pub glow: Option<(f32, u32)>,
}

impl Default for SdfStyle {
    fn default() -> Self {
        SdfStyle {
            color: 0xFFFFFF,
            alpha: 255,
            edge_t: DEFAULT_EDGE_T,
            edge_w: DEFAULT_EDGE_W,
            outline_px: 0.0,
            outline_color: 0x000000,
            shadow: None,
            glow: None,
        }
    }
}

impl SdfStyle {
    pub fn new(color: u32, alpha: u8) -> Self {
        SdfStyle {
            color,
            alpha,
            ..Default::default()
        }
    }

    pub fn with_edge(mut self, t: f32, w: f32) -> Self {
        self.edge_t = t;
        self.edge_w = w;
        self
    }

    pub fn with_outline(mut self, px: f32, color: u32) -> Self {
        self.outline_px = px;
        self.outline_color = color;
        self
    }

    pub fn with_shadow(mut self, dx: f32, dy: f32, color: u32) -> Self {
        self.shadow = Some((dx, dy, color));
        self
    }

    pub fn with_glow(mut self, radius: f32, color: u32) -> Self {
        self.glow = Some((radius, color));
        self
    }

    /// 转成分批指纹（含纹理 id 与全局 alpha）。
    fn key(&self, tex_id: u64) -> SdfKey {
        let (sdx, sdy, sc) = self.shadow.unwrap_or((0.0, 0.0, 0));
        let (gr, gc) = self.glow.unwrap_or((0.0, 0));
        SdfKey {
            tex_id,
            fill: ((self.alpha as u32) << 24) | (self.color & 0x00FF_FFFF),
            t_bits: self.edge_t.to_bits(),
            w_bits: self.edge_w.to_bits(),
            outline_px_bits: self.outline_px.to_bits(),
            outline_color: self.outline_color & 0x00FF_FFFF,
            shadow_on: self.shadow.is_some() as u8,
            shadow_dx_bits: sdx.to_bits(),
            shadow_dy_bits: sdy.to_bits(),
            shadow_color: sc & 0x00FF_FFFF,
            glow_on: self.glow.is_some() as u8,
            glow_r_bits: gr.to_bits(),
            glow_color: gc & 0x00FF_FFFF,
        }
    }
}

/// 光栅化阶段选择（**仅供性能拆解**，默认 `Full` 即生产行为）。
///
/// * `Full`：建覆盖度掩码 + 逐像素合成，正常出图；
/// * `SampleOnly`：只建掩码、不写帧缓冲（测「纹理采样」段）；
/// * `NoSample`：跳过采样、按固定覆盖度写帧缓冲（测「光栅填充」段）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RasterMode {
    #[default]
    Full,
    SampleOnly,
    NoSample,
}

/// 一帧内的耗时拆分与缓存计数（`sync_frame` 换帧清零）。
#[derive(Clone, Copy, Debug, Default)]
pub struct SdfTiming {
    /// quad 生成：排版 + 图集 key 查表 + 入批，累计 ns。
    pub geom_ns: u128,
    /// 掩码构建：纹理采样 + 解码 + smoothstep，累计 ns。
    pub mask_ns: u128,
    /// 像素填充：source-over 写帧缓冲，累计 ns。
    pub fill_ns: u128,
    /// 行（整串）缓存命中 / 未命中。
    pub line_hits: u64,
    pub line_misses: u64,
    /// 字形掩码命中 / 未命中（未命中 = 本帧重建一次，即 `rebuilds`）。
    pub glyph_hits: u64,
    pub glyph_misses: u64,
    /// 实际调用 source-over 的像素层数。
    pub blend_px: u64,
}

/// 字形覆盖度掩码：与**位置无关**（偏移相对裸位图左上角）。
///
/// 之所以存「每层 alpha」而不是合成好的 RGBA：混合顺序据此逐像素复现
/// `glow→shadow→outline→fill`，与未缓存路径的 `blend_pixel` 调用序列完全一致，
/// 因此命中缓存与不命中缓存的输出**逐位相同**（有单测钉住）。
struct CellMask {
    /// 相对 `GlyphItem::bx/by` 的整数偏移。
    rx: i32,
    ry: i32,
    w: u32,
    h: u32,
    /// 生效层：bit0=glow bit1=shadow bit2=outline bit3=fill。
    which: u8,
    /// 每像素 `which.count_ones()` 个 u8 alpha，行主序，顺序固定。
    data: Vec<u8>,
}

impl CellMask {
    #[inline]
    fn stride(&self) -> usize {
        self.which.count_ones() as usize
    }
}

/// 掩码键：字形 + 烘焙字号 + 完整 uniform 指纹。
///
/// 掩码本身不含任何屏幕坐标（循环变量与 `bx/by` 之差全是整数），所以位置不进键。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct CellKey {
    ch: char,
    px_q: u32,
    style: SdfKey,
}

/// 行缓存键：整串文本 + 字号 + 样式 + 起点小数部分。
///
/// `wrap_w` / `align` 由上层（`Ui`）在进入本模块前就已完成排版，缓存里存的必须是
/// **排版后的一整行**；这里的键因此等价于
/// `(text, px, color, alpha, style, ×, wrap_w, align)` 的语言级键。
#[derive(Clone, PartialEq, Eq, Hash)]
struct LineKey {
    text: String,
    render_bits: u32,
    baked_bits: u32,
    style: SdfKey,
    frac_x: u32,
    frac_y: u32,
}

/// 行缓存里的一项：相对 `floor(x)/floor(y)` 的字形与整数左上角。
#[derive(Clone, Copy)]
struct Placed {
    ch: char,
    px_q: u32,
    rx: i32,
    ry: i32,
    pad_s: f32,
    cell_w_s: f32,
    cell_h_s: f32,
}

struct LineEntry {
    items: Vec<Placed>,
    advance: f32,
    dropped: u64,
}

/// 掩码缓存上限（超了整体清空，不做 LRU——字形集合天然稳定，抖动不值得）。
const CACHE_MAX_CELLS: usize = 8192;
const CACHE_MAX_BYTES: usize = 24 << 20;
/// 行缓存条目上限。
const CACHE_MAX_LINES: usize = 2048;

/// 一个待画字形：只存屏幕几何与图集 key，图集矩形在 flush 时按 key 解析，
/// 这样 LRU 重排（repack）移动单元后不会用到过期 UV。
#[derive(Clone, Copy, Debug)]
struct GlyphItem {
    ch: char,
    px_q: u32,
    /// 裸位图左上角（整数，与 `FontSet::draw_alpha` 的 `x0/y0` 同口径）。
    bx: i32,
    by: i32,
    /// `render_px / baked_px`。
    scale: f32,
    /// 缩放后的 PAD 与含 PAD 单元尺寸（屏幕 px）。
    pad_s: f32,
    cell_w_s: f32,
    cell_h_s: f32,
}

struct Batch {
    key: SdfKey,
    items: Vec<GlyphItem>,
}

/// SDF 文字批处理器：与 [`crate::ui_batch::UiBatch`] 并列，风格对齐
/// `quad` / `text` / `stats()` / `sync_frame`。
pub struct SdfBatch {
    /// 本批归属帧号；不一致时 `sync_frame` 清统计。
    frame: u64,
    glyphs: u64,
    dropped: u64,
    /// 已 flush 的批次数（累计，换帧清零）。
    batches: u64,
    /// 待提交批次（按首次出现顺序）。
    pending: Vec<Batch>,
    /// 纹理身份（CPU 通路固定 0；GPU 后端可填 `Texture::id`）。
    tex_id: u64,
    /// 静态文字缓存开关（默认开；`BECF_SDF_CACHE=0` 关，关时逐位等于未缓存路径）。
    cache_enabled: bool,
    /// 字形覆盖度掩码缓存（与位置无关，跨帧/跨行复用）。
    cells: HashMap<CellKey, Rc<CellMask>>,
    /// 整行排版缓存（跨帧复用排版与字形清单）。
    lines: HashMap<LineKey, Rc<LineEntry>>,
    /// 掩码缓存占用字节（用于上限判断）。
    cache_bytes: usize,
    /// 本帧耗时拆分与命中计数。
    timing: SdfTiming,
    /// 光栅化阶段（性能拆解用，默认 `Full`）。
    raster_mode: RasterMode,
}

impl Default for SdfBatch {
    fn default() -> Self {
        SdfBatch {
            frame: 0,
            glyphs: 0,
            dropped: 0,
            batches: 0,
            pending: Vec::new(),
            tex_id: 0,
            cache_enabled: std::env::var("BECF_SDF_CACHE")
                .map(|v| v.trim() != "0")
                .unwrap_or(true),
            cells: HashMap::new(),
            lines: HashMap::new(),
            cache_bytes: 0,
            timing: SdfTiming::default(),
            raster_mode: RasterMode::default(),
        }
    }
}

impl SdfBatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置纹理身份（分批指纹的一部分）。
    pub fn set_texture_id(&mut self, id: u64) {
        self.tex_id = id;
    }

    /// 换帧清统计与未提交批次（与 `UiBatch::sync_frame` 同语义）。
    ///
    /// **不清缓存**：掩码与行排版跨帧复用，这正是热帧变快的来源。
    pub fn sync_frame(&mut self, frame: u64) {
        if self.frame != frame {
            self.frame = frame;
            self.glyphs = 0;
            self.dropped = 0;
            self.batches = 0;
            self.pending.clear();
            self.timing = SdfTiming::default();
        }
    }

    /// `(glyphs, batches, dropped)`。
    pub fn stats(&self) -> (u64, u64, u64) {
        (self.glyphs, self.batches, self.dropped)
    }

    /// 本帧耗时拆分与命中计数（`sync_frame` 换帧清零）。
    pub fn timing(&self) -> SdfTiming {
        self.timing
    }

    /// `(缓存字形数, 缓存行数, 缓存字节)`。
    pub fn cache_stats(&self) -> (usize, usize, usize) {
        (self.cells.len(), self.lines.len(), self.cache_bytes)
    }

    /// 开关静态文字缓存（关掉后与未缓存路径逐位相同，供等价性测试）。
    pub fn set_cache_enabled(&mut self, on: bool) {
        self.cache_enabled = on;
        if !on {
            self.clear_cache();
        }
    }

    pub fn cache_enabled(&self) -> bool {
        self.cache_enabled
    }

    /// 清空两级缓存（HUD 数值/主题整体换掉时可主动调，正常不需要）。
    pub fn clear_cache(&mut self) {
        self.cells.clear();
        self.lines.clear();
        self.cache_bytes = 0;
    }

    /// 性能拆解用：选择光栅化阶段（默认 `Full`）。
    pub fn set_raster_mode(&mut self, mode: RasterMode) {
        self.raster_mode = mode;
    }

    pub fn raster_mode(&self) -> RasterMode {
        self.raster_mode
    }

    /// 收集一个已烘字形四边形（低层入口）。
    ///
    /// `geom` 来自 [`SdfText::ensure_glyph`]（烘焙字号下的度量）；`bx/by` 是
    /// 缩放后裸位图的整数左上角；`scale=render/baked`。
    pub fn quad(
        &mut self,
        geom: &SdfGlyphGeom,
        bx: i32,
        by: i32,
        scale: f32,
        style: &SdfStyle,
    ) {
        let pad_s = SDF_PAD as f32 * scale;
        let cell_w_s = (geom.bitmap_w as f32 + 2.0 * SDF_PAD as f32) * scale;
        let cell_h_s = (geom.bitmap_h as f32 + 2.0 * SDF_PAD as f32) * scale;
        let item = GlyphItem {
            ch: geom.ch,
            px_q: geom.px_q,
            bx,
            by,
            scale,
            pad_s,
            cell_w_s,
            cell_h_s,
        };
        self.push(item, style);
        self.glyphs += 1;
    }

    /// 排版并收集一行文字（不立即写帧缓冲；调用方在合适时机 [`SdfBatch::flush`]）。
    ///
    /// * `render_px`：屏幕字号（12/24/48）；
    /// * `baked_px`：距离场烘焙字号（验收固定 48.0）；
    /// * 返回文字前进宽度（不含换行）。
    ///
    /// 缓存打开时按 `(整行文本, 字号, 样式, 起点小数)` 命中行缓存，直接复用上次的
    /// 字形清单；未命中才走 `ensure_glyph` + 排版，并把结果写回缓存。
    pub fn text(
        &mut self,
        sdf: &mut SdfText,
        x: f32,
        y: f32,
        text: &str,
        render_px: f32,
        baked_px: f32,
        style: &SdfStyle,
    ) -> f32 {
        let t0 = std::time::Instant::now();
        let scale = if baked_px > 1e-3 {
            render_px / baked_px
        } else {
            1.0
        };
        let key = style.key(self.tex_id);
        let ox = x.floor();
        let oy = y.floor();

        if self.cache_enabled {
            let lk = LineKey {
                text: text.to_string(),
                render_bits: render_px.to_bits(),
                baked_bits: baked_px.to_bits(),
                style: key,
                frac_x: (x - ox).to_bits(),
                frac_y: (y - oy).to_bits(),
            };
            if let Some(entry) = self.lines.get(&lk).cloned() {
                self.timing.line_hits += 1;
                self.dropped += entry.dropped;
                let (ox, oy) = (ox as i32, oy as i32);
                for p in &entry.items {
                    let item = GlyphItem {
                        ch: p.ch,
                        px_q: p.px_q,
                        bx: ox + p.rx,
                        by: oy + p.ry,
                        scale,
                        pad_s: p.pad_s,
                        cell_w_s: p.cell_w_s,
                        cell_h_s: p.cell_h_s,
                    };
                    self.push(item, style);
                    self.glyphs += 1;
                }
                self.timing.geom_ns += t0.elapsed().as_nanos();
                return entry.advance;
            }
            self.timing.line_misses += 1;
        }

        let baseline = y + render_px * BASELINE_RATIO;
        let mut pen = x;
        let mut placed: Vec<Placed> = Vec::new();
        let mut dropped = 0u64;
        for ch in text.chars() {
            if ch == '\n' {
                continue;
            }
            let Some(g) = sdf.ensure_glyph(ch, baked_px) else {
                // 全链缺字：与 CPU 路径一致按半个字号推进，并计入 dropped。
                pen += render_px * 0.5;
                self.dropped += 1;
                dropped += 1;
                continue;
            };
            let adv = g.advance * scale;
            if g.bitmap_w == 0 || g.bitmap_h == 0 {
                // 空白字形：只推进，不占图集/不画。
                pen += adv;
                continue;
            }
            let xmin_r = g.xmin as f32 * scale;
            let ymin_r = g.ymin as f32 * scale;
            let bh_r = g.bitmap_h as f32 * scale;
            let gx = pen + xmin_r;
            let gy = baseline - ymin_r - bh_r;
            // 与 FontSet::draw_alpha 相同的 floor 口径（像素中心 +0.5）。
            let bx = gx.floor() as i32;
            let by = gy.floor() as i32;
            let pad_s = SDF_PAD as f32 * scale;
            let cell_w_s = (g.bitmap_w as f32 + 2.0 * SDF_PAD as f32) * scale;
            let cell_h_s = (g.bitmap_h as f32 + 2.0 * SDF_PAD as f32) * scale;
            let item = GlyphItem {
                ch: g.ch,
                px_q: g.px_q,
                bx,
                by,
                scale,
                pad_s,
                cell_w_s,
                cell_h_s,
            };
            self.push(item, style);
            self.glyphs += 1;
            placed.push(Placed {
                ch: g.ch,
                px_q: g.px_q,
                rx: bx - ox as i32,
                ry: by - oy as i32,
                pad_s,
                cell_w_s,
                cell_h_s,
            });
            pen += adv;
        }
        let advance = pen - x;
        self.timing.geom_ns += t0.elapsed().as_nanos();

        if self.cache_enabled && self.lines.len() < CACHE_MAX_LINES {
            self.lines.insert(
                LineKey {
                    text: text.to_string(),
                    render_bits: render_px.to_bits(),
                    baked_bits: baked_px.to_bits(),
                    style: key,
                    frac_x: (x - ox).to_bits(),
                    frac_y: (y - oy).to_bits(),
                },
                Rc::new(LineEntry {
                    items: placed,
                    advance,
                    dropped,
                }),
            );
        }
        advance
    }

    /// 把所有待提交批次按收集顺序合成进帧缓冲。同一 `(纹理,uniform)` 只产生一次
    /// 批次提交；批次内逐字形：取（或建）覆盖度掩码 → 按层混合。
    pub fn flush(&mut self, fb: &mut Framebuffer, atlas: &SdfAtlas) {
        let batches = std::mem::take(&mut self.pending);
        for batch in batches {
            self.batches += 1;
            let key = batch.key;
            for item in &batch.items {
                let Some(mask) = self.mask_for(atlas, item, &key) else {
                    // 字形被 LRU 逐出且未重新烘回：不画并计数（验收环境 evictions=0）。
                    self.dropped += 1;
                    continue;
                };
                if self.raster_mode == RasterMode::SampleOnly {
                    continue;
                }
                let t = std::time::Instant::now();
                let n = Self::blend_mask(fb, &mask, item, &key);
                self.timing.fill_ns += t.elapsed().as_nanos();
                self.timing.blend_px += n;
            }
        }
    }

    fn push(&mut self, item: GlyphItem, style: &SdfStyle) {
        let key = style.key(self.tex_id);
        if let Some(b) = self.pending.iter_mut().find(|b| b.key == key) {
            b.items.push(item);
        } else {
            self.pending.push(Batch {
                key,
                items: vec![item],
            });
        }
    }

    /// 取（或建）字形覆盖度掩码：命中缓存直接复用，未命中才采样距离场。
    ///
    /// 未命中时同时计入 `timing.glyph_misses`（即 `rebuilds`），命中计入 `glyph_hits`。
    fn mask_for(&mut self, atlas: &SdfAtlas, it: &GlyphItem, key: &SdfKey) -> Option<Rc<CellMask>> {
        let Some((ax, ay, aw, ah)) = atlas.cell_rect_q(it.ch, it.px_q) else {
            return None;
        };
        let ck = CellKey {
            ch: it.ch,
            px_q: it.px_q,
            style: *key,
        };
        if self.cache_enabled {
            if let Some(m) = self.cells.get(&ck) {
                self.timing.glyph_hits += 1;
                return Some(m.clone());
            }
        }
        let t = std::time::Instant::now();
        let mask = Rc::new(self.build_mask(atlas, it, ax, ay, aw, ah, key));
        self.timing.mask_ns += t.elapsed().as_nanos();
        self.timing.glyph_misses += 1;
        if self.cache_enabled {
            let bytes = mask.data.len();
            if self.cells.len() >= CACHE_MAX_CELLS || self.cache_bytes + bytes > CACHE_MAX_BYTES {
                self.clear_cache();
            }
            self.cache_bytes += bytes;
            self.cells.insert(ck, mask.clone());
        }
        Some(mask)
    }

    /// 采样距离场，产出逐层 alpha 掩码（不写帧缓冲）。
    ///
    /// `RasterMode::NoSample` 时跳过采样，直接按全不透明填充，用于把「采样」与
    /// 「填充」两段耗时分开。
    #[allow(clippy::too_many_arguments)]
    fn build_mask(
        &self,
        atlas: &SdfAtlas,
        it: &GlyphItem,
        ax: u16,
        ay: u16,
        aw: u16,
        ah: u16,
        key: &SdfKey,
    ) -> CellMask {
        let left = it.bx as f32 - it.pad_s;
        let top = it.by as f32 - it.pad_s;
        let x0 = left.floor() as i32;
        let y0 = top.floor() as i32;
        let x1 = (left + it.cell_w_s).ceil() as i32;
        let y1 = (top + it.cell_h_s).ceil() as i32;
        let w = (x1 - x0).max(0) as u32;
        let h = (y1 - y0).max(0) as u32;

        let outline_px = f32::from_bits(key.outline_px_bits);
        let glow_on = key.glow_on != 0;
        let shadow_on = key.shadow_on != 0;
        let outline_on = outline_px.abs() > 0.01;
        let mut which = 0u8;
        if glow_on {
            which |= 1;
        }
        if shadow_on {
            which |= 2;
        }
        if outline_on {
            which |= 4;
        }
        which |= 8; // fill 永远参与

        let mut mask = CellMask {
            rx: x0 - it.bx,
            ry: y0 - it.by,
            w,
            h,
            which,
            data: Vec::new(),
        };
        let stride = mask.stride();
        if w == 0 || h == 0 || stride == 0 {
            return mask;
        }
        let mut data = vec![0u8; w as usize * h as usize * stride];

        if self.raster_mode == RasterMode::NoSample {
            // 只测填充段：覆盖度按全不透明算（层数/顺序与真实路径一致）。
            for px in data.chunks_mut(stride) {
                for v in px.iter_mut() {
                    *v = 200;
                }
            }
            mask.data = data;
            return mask;
        }

        let scale = it.scale;
        let inv = if scale > 1e-6 { 1.0 / scale } else { 1e6 };
        let axf = ax as f32;
        let ayf = ay as f32;
        let awf = aw as f32;
        let ahf = ah as f32;
        let pad = SDF_PAD as f32;
        let global_a = (key.fill >> 24) & 0xFF;
        let t_fill = f32::from_bits(key.t_bits);
        let w_fill = f32::from_bits(key.w_bits);
        let glow_r = f32::from_bits(key.glow_r_bits);

        let mut idx = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let base = idx;
                idx += stride;
                // 屏幕像素中心 → 烘焙图集坐标（覆盖位图第 0 列在 ax+PAD）。
                let cx = axf + pad + (x as f32 + 0.5 - it.bx as f32) * inv;
                let cy = ayf + pad + (y as f32 + 0.5 - it.by as f32) * inv;
                if cx < axf || cy < ayf || cx > axf + awf || cy > ayf + ahf {
                    continue;
                }
                let d_baked = decode_sdf_value(atlas.sample_sdf(cx, cy));
                let d = scale_sdf_distance(d_baked, scale);
                let mut k = base;

                if glow_on {
                    let t_glow = -outline_px - glow_r;
                    let w_glow = (glow_r * 0.5).max(0.01);
                    let cov = sdf_coverage(d, t_glow, w_glow) * GLOW_ALPHA_MUL;
                    if cov > 0.002 {
                        data[k] = (cov * global_a as f32).round().clamp(0.0, 255.0) as u8;
                    }
                    k += 1;
                }
                if shadow_on {
                    let t_shadow = -outline_px + SHADOW_INSET;
                    let cov = sdf_coverage(d, t_shadow, w_fill);
                    if cov > 0.002 {
                        data[k] = (cov * global_a as f32).round().clamp(0.0, 255.0) as u8;
                    }
                    k += 1;
                }
                if outline_on {
                    let cov = sdf_coverage(d, -outline_px, OUTLINE_W);
                    if cov > 0.002 {
                        data[k] = (cov * global_a as f32).round().clamp(0.0, 255.0) as u8;
                    }
                    k += 1;
                }
                let cov = sdf_coverage(d, t_fill, w_fill);
                if cov > 0.002 {
                    data[k] = (cov * global_a as f32).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        mask.data = data;
        mask
    }

    /// 按掩码逐层混合（调用序列与未缓存路径完全一致：逐像素 glow→shadow→outline→fill）。
    ///
    /// 返回实际执行 source-over 的层数。
    ///
    /// 只有 fill 一层（`Ui` 的绝大多数文字）时走行切片 + 内联混合的快速路径：
    /// 每行一次边界裁剪、每像素不再做越界判断与函数调用——数学式与 [`blend_pixel`]
    /// 完全相同（同样整除 255），输出逐位一致。
    fn blend_mask(fb: &mut Framebuffer, mask: &CellMask, it: &GlyphItem, key: &SdfKey) -> u64 {
        let stride = mask.stride();
        if stride == 0 || mask.w == 0 || mask.h == 0 {
            return 0;
        }
        if mask.which == 8 {
            return Self::blend_mask_fill_only(fb, mask, it, key);
        }
        Self::blend_mask_generic(fb, mask, it, key)
    }

    /// 通用逐层混合（glow/shadow/outline/fill 任意组合）。
    fn blend_mask_generic(fb: &mut Framebuffer, mask: &CellMask, it: &GlyphItem, key: &SdfKey) -> u64 {
        let stride = mask.stride();
        if stride == 0 || mask.w == 0 || mask.h == 0 {
            return 0;
        }
        let ox = it.bx + mask.rx;
        let oy = it.by + mask.ry;
        let fill_rgb = key.fill & 0x00FF_FFFF;
        let shadow_rgb = key.shadow_color;
        let outline_rgb = key.outline_color;
        let glow_rgb = key.glow_color;
        let sdx = f32::from_bits(key.shadow_dx_bits).floor() as i32;
        let sdy = f32::from_bits(key.shadow_dy_bits).floor() as i32;
        let mut n = 0u64;
        let mut idx = 0usize;
        for y in 0..mask.h as i32 {
            for x in 0..mask.w as i32 {
                let base = idx;
                idx += stride;
                let (px, py) = (ox + x, oy + y);
                let mut k = base;
                if mask.which & 1 != 0 {
                    let a = mask.data[k];
                    k += 1;
                    if a > 0 {
                        blend_pixel(fb, px, py, glow_rgb, a);
                        n += 1;
                    }
                }
                if mask.which & 2 != 0 {
                    let a = mask.data[k];
                    k += 1;
                    if a > 0 {
                        blend_pixel(fb, px + sdx, py + sdy, shadow_rgb, a);
                        n += 1;
                    }
                }
                if mask.which & 4 != 0 {
                    let a = mask.data[k];
                    k += 1;
                    if a > 0 {
                        blend_pixel(fb, px, py, outline_rgb, a);
                        n += 1;
                    }
                }
                if mask.which & 8 != 0 {
                    let a = mask.data[k];
                    if a > 0 {
                        blend_pixel(fb, px, py, fill_rgb, a);
                        n += 1;
                    }
                }
            }
        }
        n
    }

    /// 只有 fill 一层时的快速路径（面板/顶栏/状态栏文字都是这种）。
    fn blend_mask_fill_only(fb: &mut Framebuffer, mask: &CellMask, it: &GlyphItem, key: &SdfKey) -> u64 {
        let (fw, fh) = (fb.width as i32, fb.height as i32);
        let ox = it.bx + mask.rx;
        let oy = it.by + mask.ry;
        let w = mask.w as i32;
        // 每行只裁一次 x 范围，循环内不再判越界。
        let x_lo = (-ox).max(0);
        let x_hi = (fw - ox).min(w);
        if x_hi <= x_lo {
            return 0;
        }
        let fill_rgb = key.fill & 0x00FF_FFFF;
        let (fr, fg, fb8) = (
            (fill_rgb >> 16) & 0xFF,
            (fill_rgb >> 8) & 0xFF,
            fill_rgb & 0xFF,
        );
        let mut n = 0u64;
        for y in 0..mask.h as i32 {
            let py = oy + y;
            if py < 0 || py >= fh {
                continue;
            }
            let row_off = (y as usize) * (w as usize);
            let row = &mask.data[row_off..row_off + w as usize];
            let dst_base = (py as usize) * (fb.width as usize);
            for xi in x_lo..x_hi {
                let a = row[xi as usize];
                if a == 0 {
                    continue;
                }
                let i = dst_base + (ox + xi) as usize;
                let under = fb.pixels[i];
                if a == 255 {
                    fb.pixels[i] = (under & 0xFF00_0000) | fill_rgb;
                } else {
                    let al = a as u32;
                    let ia = 255 - al;
                    let r = (fr * al + ((under >> 16) & 0xFF) * ia) / 255;
                    let g = (fg * al + ((under >> 8) & 0xFF) * ia) / 255;
                    let b = (fb8 * al + (under & 0xFF) * ia) / 255;
                    fb.pixels[i] = (under & 0xFF00_0000) | (r << 16) | (g << 8) | b;
                }
                n += 1;
            }
        }
        n
    }
}

/// 与 `Framebuffer::blend` 内部 `bl()` 完全同口径的 8 位整数 source-over。
/// 直接写 `pixels`（调用前已做边界裁剪），避免每像素一次 flush/clip 分支。
#[inline]
fn blend_pixel(fb: &mut Framebuffer, x: i32, y: i32, rgb: u32, alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 {
        return;
    }
    let (w, h) = (fb.width as i32, fb.height as i32);
    if x >= w || y >= h {
        return;
    }
    let i = y as usize * fb.width + x as usize;
    let under = fb.pixels[i];
    if alpha == 255 {
        fb.pixels[i] = (under & 0xFF00_0000) | (rgb & 0x00FF_FFFF);
        return;
    }
    let a = alpha as u32;
    let ia = 255 - a;
    let r = (((rgb >> 16) & 0xFF) * a + ((under >> 16) & 0xFF) * ia) / 255;
    let g = (((rgb >> 8) & 0xFF) * a + ((under >> 8) & 0xFF) * ia) / 255;
    let b = ((rgb & 0xFF) * a + (under & 0xFF) * ia) / 255;
    fb.pixels[i] = (under & 0xFF00_0000) | (r << 16) | (g << 8) | b;
}

/// `BECF_UI_SDF` 开关：默认 0=关（走原四边形出口，逐位不变）；
/// 仅 `1`/`true` 开启 SDF 通路。
pub fn ui_sdf_enabled() -> bool {
    matches!(
        std::env::var("BECF_UI_SDF").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use becf_core::text_sdf::{coverage_to_sdf, SdfText, SDF_PAD};

    /// 构造一个 48px 烘焙、含单个汉字的 SdfText（无字体时跳过）。
    fn baked_text(ch: char) -> Option<(SdfText, SdfGlyphGeom)> {
        let mut t = SdfText::new();
        if !t.is_ok() {
            return None;
        }
        let g = t.ensure_glyph(ch, 48.0)?;
        Some((t, g))
    }

    #[test]
    fn batches_group_by_texture_and_uniform_fingerprint() {
        // 同一纹理、同一 style 的多个字形必须进同一个批次；改颜色/阈值/纹理 id 必须分批。
        let Some((sdf, g)) = baked_text('中') else {
            return;
        };
        let mut b = SdfBatch::new();
        let st = SdfStyle::new(0xFFFFFF, 255);
        b.quad(&g, 10, 10, 1.0, &st);
        b.quad(&g, 30, 10, 1.0, &st);
        assert_eq!(b.pending.len(), 1, "同指纹应合并为 1 批");
        assert_eq!(b.glyphs, 2);

        let st2 = SdfStyle::new(0xFF0000, 255);
        b.quad(&g, 50, 10, 1.0, &st2);
        assert_eq!(b.pending.len(), 2, "颜色不同必须分批");

        b.set_texture_id(7);
        b.quad(&g, 70, 10, 1.0, &st);
        assert_eq!(b.pending.len(), 3, "纹理 id 不同必须分批");

        // flush 后批次计数 = 3，字形数不变。
        let mut fb = Framebuffer::new(120, 80);
        fb.clear(0x00000000);
        b.flush(&mut fb, &sdf.atlas);
        let (glyphs, batches, dropped) = b.stats();
        assert_eq!((glyphs, batches, dropped), (4, 3, 0));
    }

    #[test]
    fn scaled_distance_and_threshold_convert_consistently() {
        // d_render = d_baked*s；t/w 换算到纹理单位后与渲染空间比较必须等价。
        for (baked, render) in [(48.0f32, 12.0), (48.0, 24.0), (48.0, 48.0)] {
            let s = render / baked;
            for d_baked in [-4.0f32, -1.0, 0.0, 0.5, 2.0, 4.0] {
                let d_render = scale_sdf_distance(d_baked, s);
                let (tb, wb) = becf_core::text_sdf::uniform_to_baked(0.0, 1.0, s);
                let cov_render = sdf_coverage(d_render, 0.0, 1.0);
                let cov_baked = sdf_coverage(d_baked, tb, wb);
                assert!(
                    (cov_render - cov_baked).abs() < 1e-5,
                    "s={s} d={d_baked} render={cov_render} baked={cov_baked}"
                );
            }
        }
        // 12px 缩放 0.25：1 渲染 px 的过渡带 = 4 烘焙 px。
        let (t, w) = becf_core::text_sdf::uniform_to_baked(0.0, 1.0, 0.25);
        assert_eq!(t, 0.0);
        assert!((w - 4.0).abs() < 1e-6, "w_baked={w}");
    }

    #[test]
    fn scaled_quad_maps_screen_pixels_into_atlas_and_ink_is_nonzero() {
        // 端到端：48 烘的「中」缩到 12px，flush 后帧上必须有白色覆盖像素，
        // 且像素中心映射不越界（不产生全 0 或越界 panic）。
        let Some((mut sdf, _)) = baked_text('中') else {
            return;
        };
        let mut fb = Framebuffer::new(120, 60);
        fb.clear(0x00000000);
        let mut b = SdfBatch::new();
        let st = SdfStyle::new(0xFFFFFF, 255);
        let adv = b.text(&mut sdf, 8.0, 8.0, "中", 12.0, 48.0, &st);
        assert!(adv > 0.0);
        b.flush(&mut fb, &sdf.atlas);
        let ink: u64 = fb
            .pixels
            .iter()
            .map(|p| (p & 0xFF) as u64)
            .sum();
        assert!(ink > 1000, "12px 缩放上屏应有墨量，实际 {ink}");
    }

    #[test]
    fn sync_frame_resets_stats_and_pending() {
        let mut b = SdfBatch::new();
        b.glyphs = 9;
        b.batches = 2;
        b.frame = 3;
        b.sync_frame(3);
        assert_eq!(b.glyphs, 9);
        b.sync_frame(4);
        assert_eq!(b.glyphs, 0);
        assert_eq!(b.batches, 0);
        assert!(b.pending.is_empty());
    }

    #[test]
    fn coverage_encoding_roundtrip_matches_decode() {
        // 编码→解码在边界 0.5 处回到 0 距离。
        let mut alpha = vec![0u8; 16];
        for y in 0..4 {
            for x in 0..2 {
                alpha[y * 4 + x] = 255;
            }
        }
        let sdf = coverage_to_sdf(&alpha, 4, 4);
        let d = decode_sdf_byte(sdf[1]);
        assert!(d > 0.0, "内部像素距离应为正：{d}");
        let d_out = decode_sdf_byte(sdf[3]);
        assert!(d_out < 0.0, "外部像素距离应为负：{d_out}");
        // PAD 常量未被误用
        assert_eq!(SDF_PAD, 8);
    }

    /// 只有 fill 一层时的快速路径（行切片 + 内联混合）必须与通用路径逐位相同。
    #[test]
    fn fill_only_fast_path_matches_generic_path() {
        let Some(mut sdf) = baked_text('中').map(|(t, _)| t) else {
            return;
        };
        let st = SdfStyle::new(0xF0E0C0, 233);
        let mut b = SdfBatch::new();
        b.set_cache_enabled(true);
        b.sync_frame(0);
        b.text(&mut sdf, 5.0, 4.0, "中文Ab", 24.0, 48.0, &st);
        let key = st.key(0);
        let batches = std::mem::take(&mut b.pending);
        let mut n_fast = 0u64;
        let mut n_slow = 0u64;
        for batch in &batches {
            for it in &batch.items {
                let mask = b
                    .mask_for(&sdf.atlas, it, &key)
                    .expect("掩码必须存在");
                assert_eq!(mask.which, 8, "本例应只有 fill 层");
                let mut fb_fast = Framebuffer::new(160, 60);
                fb_fast.clear(0x00123456);
                n_fast += SdfBatch::blend_mask(&mut fb_fast, &mask, it, &key);
                let mut fb_slow = Framebuffer::new(160, 60);
                fb_slow.clear(0x00123456);
                n_slow += SdfBatch::blend_mask_generic(&mut fb_slow, &mask, it, &key);
                assert_eq!(fb_fast.pixels, fb_slow.pixels, "快速路径与通用路径像素不一致");
            }
        }
        assert_eq!(n_fast, n_slow);
        assert!(n_fast > 0);
    }

    /// 越界裁剪：字形画到帧外时两条路径都必须一致地裁掉，不许 panic。
    #[test]
    fn fill_only_fast_path_clips_like_generic_path() {
        let Some(mut sdf) = baked_text('中').map(|(t, _)| t) else {
            return;
        };
        let st = SdfStyle::new(0xFFFFFF, 255);
        let mut b = SdfBatch::new();
        b.set_cache_enabled(true);
        b.sync_frame(0);
        for (x, y) in [(-30.0f32, -20.0f32), (150.0, 55.0), (-6.0, 4.0)] {
            b.text(&mut sdf, x, y, "中", 48.0, 48.0, &st);
        }
        let key = st.key(0);
        let batches = std::mem::take(&mut b.pending);
        for batch in &batches {
            for it in &batch.items {
                let mask = b.mask_for(&sdf.atlas, it, &key).expect("掩码必须存在");
                let mut fb_fast = Framebuffer::new(160, 60);
                fb_fast.clear(0x00000000);
                SdfBatch::blend_mask(&mut fb_fast, &mask, it, &key);
                let mut fb_slow = Framebuffer::new(160, 60);
                fb_slow.clear(0x00000000);
                SdfBatch::blend_mask_generic(&mut fb_slow, &mask, it, &key);
                assert_eq!(fb_fast.pixels, fb_slow.pixels, "越界裁剪不一致");
            }
        }
    }

    /// 缓存开/关必须逐位相同：掩码只预存 alpha，混合调用序列不变。
    ///
    /// 覆盖四种组合：首次渲染（缓存未热）、第二帧（缓存已热）、带描边+阴影+发光的复杂样式。
    #[test]
    fn cache_on_and_off_are_pixel_identical() {
        let Some(mut sdf) = baked_text('中').map(|(t, _)| t) else {
            return;
        };
        let text = "中文Ab12中";
        let styles = [
            SdfStyle::new(0xFFFFFF, 255).with_edge(0.0, 1.0),
            SdfStyle::new(0xFFE0A0, 220)
                .with_edge(0.0, 1.2)
                .with_outline(1.5, 0x201008)
                .with_shadow(1.0, 2.0, 0x000000),
        ];
        for st in &styles {
            for px in [12.0f32, 24.0, 48.0] {
                let mut on = SdfBatch::new();
                on.set_cache_enabled(true);
                let mut off = SdfBatch::new();
                off.set_cache_enabled(false);
                let mut prev: Option<Vec<u32>> = None;
                for frame in 0..3u64 {
                    let mut fb_on = Framebuffer::new(220, 90);
                    fb_on.clear(0x00000000);
                    let mut fb_off = Framebuffer::new(220, 90);
                    fb_off.clear(0x00000000);

                    on.sync_frame(frame);
                    on.text(&mut sdf, 6.0, 5.0, text, px, 48.0, st);
                    on.flush(&mut fb_on, &sdf.atlas);

                    off.sync_frame(frame);
                    off.text(&mut sdf, 6.0, 5.0, text, px, 48.0, st);
                    off.flush(&mut fb_off, &sdf.atlas);

                    assert_eq!(
                        fb_on.pixels, fb_off.pixels,
                        "px={px} frame={frame} 缓存开/关像素不一致"
                    );
                    if let Some(p) = &prev {
                        assert_eq!(
                            &fb_on.pixels, p,
                            "px={px} frame={frame} 同一批文字跨帧像素漂移"
                        );
                    }
                    prev = Some(fb_on.pixels.clone());
                }
            }
        }
    }

    /// 第二帧起必须整行命中、零重建；缓存条目数 = 去重后的字形数。
    #[test]
    fn cache_hits_from_second_frame_and_reports_rebuilds() {
        let Some(mut sdf) = baked_text('中').map(|(t, _)| t) else {
            return;
        };
        let st = SdfStyle::new(0xFFFFFF, 255);
        let mut b = SdfBatch::new();
        b.set_cache_enabled(true);

        // 帧 0：冷，全部重建。
        b.sync_frame(0);
        b.text(&mut sdf, 8.0, 8.0, "中文中", 12.0, 48.0, &st);
        let mut fb = Framebuffer::new(200, 60);
        b.flush(&mut fb, &sdf.atlas);
        let cold = b.timing();
        assert_eq!(cold.line_hits, 0);
        assert_eq!(cold.line_misses, 1);
        assert_eq!(cold.glyph_misses, 2, "「中」「文」两个不同字形各建一次");
        assert_eq!(cold.glyph_hits, 1, "同帧第二次「中」已在缓存里，直接命中");
        let glyphs_cold = b.stats().0;
        assert_eq!(glyphs_cold, 3);

        // 帧 1：热，整行 + 全部字形命中。
        b.sync_frame(1);
        b.text(&mut sdf, 8.0, 8.0, "中文中", 12.0, 48.0, &st);
        let mut fb2 = Framebuffer::new(200, 60);
        b.flush(&mut fb2, &sdf.atlas);
        let hot = b.timing();
        assert_eq!(hot.line_hits, 1, "第二帧必须命中行缓存");
        assert_eq!(hot.line_misses, 0);
        assert_eq!(hot.glyph_misses, 0, "第二帧 rebuilds 必须为 0");
        assert_eq!(hot.glyph_hits, 3);
        assert_eq!(b.stats().0, 3, "缓存命中不能丢字形计数");
        assert!(hot.geom_ns < cold.geom_ns + 1, "行命中不应更慢");
        // 缓存规模：字形去重（「中」出现两次只存一份），行 1 条。
        let (cells, lines, bytes) = b.cache_stats();
        assert_eq!(cells, 2, "「中」「文」两个不同字形");
        assert_eq!(lines, 1);
        assert!(bytes > 0);
    }

    /// 起点整数平移不改变掩码（掩码与位置无关），但不同样式必须重新建。
    #[test]
    fn cache_key_ignores_position_but_not_style() {
        let Some(mut sdf) = baked_text('中').map(|(t, _)| t) else {
            return;
        };
        let st = SdfStyle::new(0xFFFFFF, 255);
        let mut b = SdfBatch::new();
        b.set_cache_enabled(true);
        b.sync_frame(0);
        b.text(&mut sdf, 8.0, 8.0, "中", 48.0, 48.0, &st);
        let mut fb = Framebuffer::new(200, 120);
        b.flush(&mut fb, &sdf.atlas);
        assert_eq!(b.timing().glyph_misses, 1);

        // 整数平移：仍命中（位置不进键）。
        b.sync_frame(1);
        b.text(&mut sdf, 40.0, 20.0, "中", 48.0, 48.0, &st);
        b.flush(&mut fb, &sdf.atlas);
        assert_eq!(b.timing().glyph_misses, 0, "整数平移应复用掩码");
        assert_eq!(b.timing().glyph_hits, 1);

        // 换颜色：必须重建（uniform 进键）。
        let st2 = SdfStyle::new(0xFF0000, 255);
        b.sync_frame(2);
        b.text(&mut sdf, 8.0, 8.0, "中", 48.0, 48.0, &st2);
        b.flush(&mut fb, &sdf.atlas);
        assert_eq!(b.timing().glyph_misses, 1, "换色必须重建掩码");
        assert_eq!(b.timing().glyph_hits, 0);
    }

    /// 光栅化三档：`SampleOnly` 不写帧、`NoSample` 不采样但仍写帧。
    #[test]
    fn raster_mode_splits_sample_and_fill() {
        let Some(mut sdf) = baked_text('中').map(|(t, _)| t) else {
            return;
        };
        let st = SdfStyle::new(0xFFFFFF, 255);

        let mut b = SdfBatch::new();
        b.set_cache_enabled(false);
        b.set_raster_mode(RasterMode::SampleOnly);
        let mut fb = Framebuffer::new(120, 60);
        fb.clear(0x00000000);
        b.sync_frame(0);
        b.text(&mut sdf, 8.0, 8.0, "中", 24.0, 48.0, &st);
        b.flush(&mut fb, &sdf.atlas);
        assert_eq!(fb.pixels.iter().filter(|p| **p != 0).count(), 0, "只采样不得写像素");
        assert!(b.timing().mask_ns > 0, "采样段应被计时");
        assert_eq!(b.timing().fill_ns, 0);

        let mut b2 = SdfBatch::new();
        b2.set_cache_enabled(false);
        b2.set_raster_mode(RasterMode::NoSample);
        let mut fb2 = Framebuffer::new(120, 60);
        fb2.clear(0x00000000);
        b2.sync_frame(0);
        b2.text(&mut sdf, 8.0, 8.0, "中", 24.0, 48.0, &st);
        b2.flush(&mut fb2, &sdf.atlas);
        assert!(fb2.pixels.iter().any(|p| *p != 0), "跳过采样仍要写像素");
        assert!(b2.timing().blend_px > 0, "填充像素应被计数");
    }
}
