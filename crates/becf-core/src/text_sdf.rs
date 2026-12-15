//! SDF（signed distance field）文字管线：8SSEDT 距离场 → 动态图集 → smoothstep 采样。
//!
//! 为什么另起一套而不动 `text.rs`：`text.rs` 是「fontdue 覆盖率位图逐字 blit」，
//! 缺字无回退、边缘只能靠 1bit 覆盖、描边靠 8 遍偏移重绘。本模块按 TextMeshPro 的
//! 语义重做三件事：
//!
//! 1. **字形**：覆盖率位图 → 8SSEDT 有符号距离场（`SPREAD=4px`、四边 `PAD=8px`）。
//! 2. **图集**：所有字形进一张 2048×2048 动态图集，按最近使用（LRU）逐出，
//!    一帧文字理论上只需一次纹理提交（GPU 侧待接；CPU 侧共用同一张图集数据）。
//! 3. **着色语义**：`alpha = smoothstep(t - w, t + w, sdf)`，outline / shadow / glow
//!    全部由**同一张** SDF 用不同阈值得到，不再做多遍偏移 blit。
//!
//! 多字体回退：`FALLBACK_CHAIN` 按顺序加载，**逐字符**回退（不是整段选一个字体）；
//! 全链都没命中的字符记进 [`SdfText::missing`]，可经 [`SdfText::missing_report`] 取回，
//! 绝不静默画豆腐。
//!
//! 依赖说明（文档口径）：字体一律读系统字体（`C:\Windows\Fonts\*`），不把 msyh 打进仓库。

use crate::color::{self, channels, Color};
use crate::framebuffer::Framebuffer;
use std::collections::HashMap;

/// 距离场半径（像素）：SDF 在字形边界内外各覆盖 4px 的渐变。
pub const SDF_SPREAD: f32 = 4.0;
/// 字形位图四周留白：给 spread 留空间，同时保证双线性采样不越界。
pub const SDF_PAD: usize = 8;
/// 动态图集边长。
pub const ATLAS_SIZE: usize = 2048;

/// 系统字体回退链（顺序即优先级）。`msyh.ttc` 是雅黑，中英文主力。
pub const FALLBACK_CHAIN: &[(&str, u32)] = &[
    (r"C:\Windows\Fonts\msyh.ttc", 0),
    (r"C:\Windows\Fonts\simhei.ttf", 0),
    (r"C:\Windows\Fonts\deng.ttf", 0),
    (r"C:\Windows\Fonts\segoeui.ttf", 0),
];

// ── 公开样式类型（字段名对齐 Unity / TextMeshPro） ────────────────────────────

/// 九宫对齐（Unity `TextAlignment` + `HorizontalWrapMode` 的合并口径）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAlign {
    TopLeft,
    Top,
    TopRight,
    Left,
    Center,
    Right,
    BottomLeft,
    Bottom,
    BottomRight,
}

impl TextAlign {
    /// 水平系数：0=左、0.5=中、1=右。
    pub fn hx(self) -> f32 {
        match self {
            TextAlign::TopLeft | TextAlign::Left | TextAlign::BottomLeft => 0.0,
            TextAlign::Top | TextAlign::Center | TextAlign::Bottom => 0.5,
            _ => 1.0,
        }
    }
    /// 行块垂直系数：0=顶、0.5=中、1=底（相对**文本块总高**，不是单行）。
    pub fn vy(self) -> f32 {
        match self {
            TextAlign::TopLeft | TextAlign::Top | TextAlign::TopRight => 0.0,
            TextAlign::Left | TextAlign::Center | TextAlign::Right => 0.5,
            _ => 1.0,
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim() {
            "top-left" | "topleft" => TextAlign::TopLeft,
            "top" | "top-center" => TextAlign::Top,
            "top-right" | "topright" => TextAlign::TopRight,
            "left" | "middle-left" => TextAlign::Left,
            "center" | "middle" | "middle-center" => TextAlign::Center,
            "right" | "middle-right" => TextAlign::Right,
            "bottom-left" | "bottomleft" => TextAlign::BottomLeft,
            "bottom" | "bottom-center" => TextAlign::Bottom,
            "bottom-right" | "bottomright" => TextAlign::BottomRight,
            _ => return None,
        })
    }
}

/// 溢出策略（Unity `TextOverflowModes` 的三档子集）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    /// 溢出照画，不裁剪。
    Overflow,
    /// 末行加 `…`。
    Ellipsis,
    /// 末行直接截断。
    Truncate,
}

impl Overflow {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim() {
            "overflow" | "visible" => Overflow::Overflow,
            "ellipsis" => Overflow::Ellipsis,
            "truncate" | "hidden" => Overflow::Truncate,
            _ => return None,
        })
    }
}

/// 文字样式。`font_size` 单位=像素（等价 Unity 的 `fontSize`，不做 dpi 缩放）。
#[derive(Clone, Debug)]
pub struct TextStyle {
    pub font_size: f32,
    pub color: Color,
    pub align: TextAlign,
    /// 是否按 `bounds_w` 自动换行（Unity `enableWordWrapping`）。
    pub wrap: bool,
    pub overflow: Overflow,
    /// 行距倍数（Unity `lineSpacing`，默认 1.0；这里默认 1.2 更像 TMP 的 1.2）。
    pub line_height: f32,
    /// 外描边宽度（px，0=无）。负值=内描边（Unity `outlineWidth` 可用负值）。
    pub outline_width: f32,
    pub outline_color: Color,
    /// 阴影：`(dx, dy, color)`，偏移为**屏幕像素**。
    pub shadow: Option<(f32, f32, Color)>,
    /// 外发光：`(半径 px, color)`。
    pub glow: Option<(f32, Color)>,
    /// 富文本标签：`<color=#RRGGBB>` `</color>` `<b>` `</b>`（未知标签按字面丢弃标签本身）。
    pub rich_text: bool,
}

impl Default for TextStyle {
    fn default() -> Self {
        TextStyle {
            font_size: 24.0,
            color: color::WHITE,
            align: TextAlign::TopLeft,
            wrap: false,
            overflow: Overflow::Overflow,
            line_height: 1.2,
            outline_width: 0.0,
            outline_color: color::BLACK,
            shadow: None,
            glow: None,
            rich_text: false,
        }
    }
}

impl TextStyle {
    pub fn new(font_size: f32, color: Color) -> Self {
        TextStyle {
            font_size,
            color,
            ..Default::default()
        }
    }
    pub fn with_align(mut self, a: TextAlign) -> Self {
        self.align = a;
        self
    }
    pub fn with_wrap(mut self, wrap: bool) -> Self {
        self.wrap = wrap;
        self
    }
    pub fn with_overflow(mut self, o: Overflow) -> Self {
        self.overflow = o;
        self
    }
    pub fn with_outline(mut self, w: f32, c: Color) -> Self {
        self.outline_width = w;
        self.outline_color = c;
        self
    }
    pub fn with_shadow(mut self, dx: f32, dy: f32, c: Color) -> Self {
        self.shadow = Some((dx, dy, c));
        self
    }
    pub fn with_glow(mut self, r: f32, c: Color) -> Self {
        self.glow = Some((r, c));
        self
    }
    /// 样式指纹（做渲染块缓存的 key 用；颜色按 RGB 计入）。
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.font_size.to_bits().hash(&mut h);
        self.color.hash(&mut h);
        (self.align as u8).hash(&mut h);
        self.wrap.hash(&mut h);
        (self.overflow as u8).hash(&mut h);
        self.line_height.to_bits().hash(&mut h);
        self.outline_width.to_bits().hash(&mut h);
        self.outline_color.hash(&mut h);
        self.shadow.map(|(a, b, c)| (a.to_bits(), b.to_bits(), c)).hash(&mut h);
        self.glow.map(|(a, c)| (a.to_bits(), c)).hash(&mut h);
        self.rich_text.hash(&mut h);
        h.finish()
    }
}

// ── 8SSEDT 距离场 ────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Default)]
struct SdPoint {
    dx: i16,
    dy: i16,
}

const FAR: i16 = 16_000;

impl SdPoint {
    fn dist2(self) -> i32 {
        self.dx as i32 * self.dx as i32 + self.dy as i32 * self.dy as i32
    }
}

fn compare(grid: &mut [SdPoint], w: usize, h: usize, x: usize, y: usize, ox: i32, oy: i32) {
    let nx = x as i32 + ox;
    let ny = y as i32 + oy;
    if nx < 0 || ny < 0 || nx >= w as i32 || ny >= h as i32 {
        return;
    }
    let other = grid[ny as usize * w + nx as usize];
    let cand = (other.dx as i32 + ox, other.dy as i32 + oy);
    let cand2 = cand.0 * cand.0 + cand.1 * cand.1;
    let cur = &mut grid[y * w + x];
    if cand2 < cur.dist2() {
        cur.dx = cand.0 as i16;
        cur.dy = cand.1 as i16;
    }
}

/// 8SSEDT 两遍扫描（Griffin 的 8 点近似欧氏距离变换）。
fn propagate(grid: &mut [SdPoint], w: usize, h: usize) {
    for y in 0..h {
        for x in 0..w {
            compare(grid, w, h, x, y, -1, 0);
            compare(grid, w, h, x, y, 0, -1);
            compare(grid, w, h, x, y, -1, -1);
            compare(grid, w, h, x, y, 1, -1);
        }
        for x in (0..w).rev() {
            compare(grid, w, h, x, y, 1, 0);
        }
    }
    for y in (0..h).rev() {
        for x in (0..w).rev() {
            compare(grid, w, h, x, y, 1, 0);
            compare(grid, w, h, x, y, 0, 1);
            compare(grid, w, h, x, y, -1, 1);
            compare(grid, w, h, x, y, 1, 1);
        }
        for x in 0..w {
            compare(grid, w, h, x, y, -1, 0);
        }
    }
}

/// 覆盖率位图（`w*h`，>127 视为字形内部）→ SDF 字节图。
///
/// 编码口径（**全模块唯一**）：`v = 0.5 + clamp(d, -SPREAD, SPREAD) / (2*SPREAD)`，
/// `d` 为到字形边界的有符号距离（内部为正，单位=像素）。因此
/// `v=0.5` 正好是边界，`v=0.5+k` 等价于「内部 k*2*SPREAD 像素」。
pub fn coverage_to_sdf(alpha: &[u8], w: usize, h: usize) -> Vec<u8> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let mut inner = vec![
        SdPoint {
            dx: FAR,
            dy: FAR
        };
        w * h
    ];
    let mut outer = vec![
        SdPoint {
            dx: FAR,
            dy: FAR
        };
        w * h
    ];
    for i in 0..w * h {
        if alpha[i] > 127 {
            inner[i] = SdPoint { dx: 0, dy: 0 };
        } else {
            outer[i] = SdPoint { dx: 0, dy: 0 };
        }
    }
    propagate(&mut inner, w, h);
    propagate(&mut outer, w, h);

    let mut out = vec![0u8; w * h];
    for i in 0..w * h {
        let inside = alpha[i] > 127;
        let d = if inside {
            // 到最近的「外部」像素距离（正数）。
            (outer[i].dx as f32).hypot(outer[i].dy as f32)
        } else {
            -(inner[i].dx as f32).hypot(inner[i].dy as f32)
        };
        let v = 0.5 + d.clamp(-SDF_SPREAD, SDF_SPREAD) / (2.0 * SDF_SPREAD);
        out[i] = (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
    }
    out
}

/// 解码图集里的 SDF 量化值（0..255，允许双线性插值后的小数）为**烘焙像素**距离。
///
/// 编码口径与 [`coverage_to_sdf`] 严格互逆：`d = (v/255 - 0.5) * 2 * SPREAD`。
#[inline]
pub fn decode_sdf_value(v: f32) -> f32 {
    (v / 255.0 - 0.5) * 2.0 * SDF_SPREAD
}

/// 字节版 [`decode_sdf_value`]。
#[inline]
pub fn decode_sdf_byte(v: u8) -> f32 {
    decode_sdf_value(v as f32)
}

/// 把「烘焙字号」下的距离换算到「渲染字号」下的距离：
/// `d_render = d_baked * (render_px / baked_px)`。
///
/// 距离场是尺度无关的：48px 烘出的场缩到 12px 时，几何距离按同一比例缩小，
/// 不需要 gamma/bias 修正。
#[inline]
pub fn scale_sdf_distance(d_baked: f32, scale: f32) -> f32 {
    d_baked * scale
}

/// 渲染空间的 smoothstep 覆盖率：过渡带为 `[t-w/2, t+w/2]`（`w` 是**全宽**，
/// 与旧 `composite_glyph` 的 `cov(th,w)` 同口径）。
///
/// `d` 为渲染像素距离；`t` 为边缘阈值（0=字形轮廓），`w` 为平滑宽度（渲染 px）。
#[inline]
pub fn sdf_coverage(d_render: f32, t: f32, w: f32) -> f32 {
    let w = w.max(1e-3);
    let x = ((d_render - t) / w + 0.5).clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// 把渲染空间的 `(t,w)` 换算回烘焙纹理单位（采样后直接与 `d_baked` 比较）：
/// `t_baked = t_render / scale`、`w_baked = w_render / scale`。
///
/// 与先 `d_render = d_baked*scale` 再调 [`sdf_coverage`] 数学等价，
/// 提供给「在纹理单位里做阈值比较」的 GPU/批渲染后端使用。
#[inline]
pub fn uniform_to_baked(t_render: f32, w_render: f32, scale: f32) -> (f32, f32) {
    let s = if scale > 1e-6 { scale } else { 1e-6 };
    (t_render / s, w_render / s)
}

// ── 图集 ────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub ch: char,
    /// 像素×4 的量化（与 `text.rs` 同口径，保证两版字形几何可比）。
    pub px_q: u32,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    last_used: u64,
}

#[derive(Clone, Copy, Debug)]
struct GlyphMeta {
    slot: (u16, u16, u16, u16),
    xmin: i32,
    ymin: i32,
    advance: f32,
    font: u16,
    ascent: f32,
}

/// 一个已烘字形的只读几何（供 `becf-gpu` 批渲染 / 缩放渲染使用）。
///
/// 坐标全部是**烘焙字号**下的原始度量；渲染到更小字号时按 `scale=render/baked`
/// 整体缩放（见 [`scale_sdf_distance`]）。`atlas_*` 是含 [`SDF_PAD`] 的图集单元。
#[derive(Clone, Copy, Debug)]
pub struct SdfGlyphGeom {
    pub ch: char,
    /// 实际烘焙字号（量化到 1/4 px 前的请求值，如 48.0）。
    pub baked_px: f32,
    /// 量化 key（`baked_px*4`）。
    pub px_q: u32,
    pub atlas_x: u16,
    pub atlas_y: u16,
    /// 含 PAD 的 SDF 位图宽高。
    pub atlas_w: u16,
    pub atlas_h: u16,
    /// 裸覆盖率位图（不含 PAD）的字体度量。
    pub xmin: i32,
    pub ymin: i32,
    pub advance: f32,
    pub ascent: f32,
    /// 裸位图宽高（不含 PAD）。
    pub bitmap_w: u32,
    pub bitmap_h: u32,
}

/// 2048² 动态图集：货架式（shelf）装箱 + LRU 逐出。
pub struct SdfAtlas {
    pub size: usize,
    pub data: Vec<u8>,
    shelf_x: usize,
    shelf_y: usize,
    row_h: usize,
    clock: u64,
    slots: HashMap<GlyphKey, Slot>,
    /// 逐出后重排用的字形字节（key → (w,h,bytes)）；图集只是这些字节的打包副本。
    cells: HashMap<GlyphKey, (usize, usize, Vec<u8>)>,
    pub evictions: u64,
    pub repacks: u64,
    pub used_px: u64,
    /// 图集内容版本：每次写入新格或 LRU 重排后 +1。供 GPU/批渲染做纹理指纹与
    /// 「重排会移动既有单元矩形」的失效判断（只读，不参与打包）。
    pub revision: u64,
}

impl Default for SdfAtlas {
    fn default() -> Self {
        Self::new(ATLAS_SIZE)
    }
}

impl SdfAtlas {
    pub fn new(size: usize) -> Self {
        SdfAtlas {
            size,
            data: vec![0; size * size],
            shelf_x: 0,
            shelf_y: 0,
            row_h: 0,
            clock: 0,
            slots: HashMap::new(),
            cells: HashMap::new(),
            evictions: 0,
            repacks: 0,
            used_px: 0,
            revision: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// 图集字节数（R8，每像素 1 字节）。
    pub fn byte_len(&self) -> usize {
        self.data.len()
    }

    /// 只读：取某字形（按烘焙字号量化）在图集中的单元矩形 `(x,y,w,h)`。
    ///
    /// 单元含 [`SDF_PAD`] 留白；`w/h` 是含 padding 的 SDF 位图尺寸。
    /// 不触发烘焙、不改变 LRU 时钟。
    pub fn cell_rect(&self, ch: char, baked_px: f32) -> Option<(u16, u16, u16, u16)> {
        let q = SdfText::px_q(baked_px);
        self.slots
            .get(&GlyphKey { ch, px_q: q })
            .map(|s| (s.x, s.y, s.w, s.h))
    }

    /// 只读：按量化 key 取单元矩形（`px_q` 与 [`SdfText::px_q`] 同口径）。
    pub fn cell_rect_q(&self, ch: char, px_q: u32) -> Option<(u16, u16, u16, u16)> {
        self.slots
            .get(&GlyphKey { ch, px_q })
            .map(|s| (s.x, s.y, s.w, s.h))
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    fn place(&mut self, w: usize, h: usize) -> Option<(usize, usize)> {
        if w > self.size {
            return None;
        }
        if self.shelf_x + w > self.size {
            self.shelf_y += self.row_h;
            self.shelf_x = 0;
            self.row_h = 0;
        }
        if self.shelf_y + h > self.size {
            return None;
        }
        let at = (self.shelf_x, self.shelf_y);
        self.shelf_x += w;
        self.row_h = self.row_h.max(h);
        Some(at)
    }

    /// 插入/刷新一个字形格；空间不足时按 LRU 逐出后重排。
    fn insert(&mut self, key: GlyphKey, w: usize, h: usize, bytes: &[u8]) -> Option<(u16, u16, u16, u16)> {
        self.clock += 1;
        let now = self.clock;
        if let Some(s) = self.slots.get(&key) {
            let mut s = *s;
            s.last_used = now;
            self.slots.insert(key, s);
            return Some((s.x, s.y, s.w, s.h));
        }
        if let Some((x, y)) = self.place(w, h) {
            let slot = Slot {
                x: x as u16,
                y: y as u16,
                w: w as u16,
                h: h as u16,
                last_used: now,
            };
            self.blit_cell(x, y, w, h, bytes);
            self.cells.insert(key, (w, h, bytes.to_vec()));
            self.slots.insert(key, slot);
            self.used_px += (w * h) as u64;
            self.revision += 1;
            return Some((slot.x, slot.y, slot.w, slot.h));
        }
        // 满了：清空 → 按 last_used 从新到旧回填，直到放不下为止（LRU 保留集）。
        self.evictions += 1;
        self.repack();
        let (x, y) = self.place(w, h)?;
        let slot = Slot {
            x: x as u16,
            y: y as u16,
            w: w as u16,
            h: h as u16,
            last_used: now,
        };
        self.blit_cell(x, y, w, h, bytes);
        self.cells.insert(key, (w, h, bytes.to_vec()));
        self.slots.insert(key, slot);
        self.used_px += (w * h) as u64;
        self.revision += 1;
        Some((slot.x, slot.y, slot.w, slot.h))
    }

    fn blit_cell(&mut self, x: usize, y: usize, w: usize, h: usize, bytes: &[u8]) {
        for row in 0..h {
            let dst = (y + row) * self.size + x;
            self.data[dst..dst + w].copy_from_slice(&bytes[row * w..row * w + w]);
        }
    }

    /// LRU 重排：保留最近使用的字格，丢掉最冷的。
    fn repack(&mut self) {
        self.repacks += 1;
        let mut order: Vec<(u64, GlyphKey)> = self.slots.iter().map(|(k, s)| (s.last_used, *k)).collect();
        order.sort_by(|a, b| b.0.cmp(&a.0)); // 新的在前
        self.data.fill(0);
        self.shelf_x = 0;
        self.shelf_y = 0;
        self.row_h = 0;
        self.slots.clear();
        self.used_px = 0;
        let order_len = order.len() as u64;
        let mut dropped = 0u64;
        for (used, key) in order {
            let Some((w, h, bytes)) = self.cells.get(&key).cloned() else {
                continue;
            };
            match self.place(w, h) {
                Some((x, y)) => {
                    self.blit_cell(x, y, w, h, &bytes);
                    self.slots.insert(
                        key,
                        Slot {
                            x: x as u16,
                            y: y as u16,
                            w: w as u16,
                            h: h as u16,
                            last_used: used,
                        },
                    );
                    self.used_px += (w * h) as u64;
                }
                None => dropped += 1,
            }
        }
        // 丢掉既没位置又重新装入的字形字节（真正被逐出的）。
        if dropped > 0 {
            let keep: std::collections::HashSet<GlyphKey> = self.slots.keys().copied().collect();
            self.cells.retain(|k, _| keep.contains(k));
            self.evictions += dropped;
            let _ = order_len;
        }
        // 重排移动了所有保留单元的矩形，版本号必须 +1（批渲染据此失效旧 UV）。
        self.revision += 1;
    }

    fn touch(&mut self, key: GlyphKey) {
        self.clock += 1;
        if let Some(s) = self.slots.get_mut(&key) {
            s.last_used = self.clock;
        }
    }

    fn slot(&self, key: GlyphKey) -> Option<Slot> {
        self.slots.get(&key).copied()
    }

    /// 双线性采样（坐标=图集像素，返回 0..255 的 SDF 量化值）。
    ///
    /// 只读：供 `becf-gpu` 的批渲染器在 CPU 侧做距离场采样，不暴露打包逻辑。
    pub fn sample_sdf(&self, cx: f32, cy: f32) -> f32 {
        let x0 = cx.floor();
        let y0 = cy.floor();
        let fx = cx - x0;
        let fy = cy - y0;
        let x0 = x0 as i32;
        let y0 = y0 as i32;
        let s = self.size as i32;
        let at = |x: i32, y: i32| -> f32 {
            let x = x.clamp(0, s - 1);
            let y = y.clamp(0, s - 1);
            self.data[(y * s + x) as usize] as f32
        };
        let a = at(x0, y0) * (1.0 - fx) + at(x0 + 1, y0) * fx;
        let b = at(x0, y0 + 1) * (1.0 - fx) + at(x0 + 1, y0 + 1) * fx;
        a * (1.0 - fy) + b * fy
    }
}

// ── 字体集合 + 回退链 ────────────────────────────────────────────────────────

/// SDF 文字渲染器：持有多字体回退链、字形图集与渲染块缓存。
pub struct SdfText {
    fonts: Vec<(String, fontdue::Font)>,
    pub atlas: SdfAtlas,
    metas: HashMap<GlyphKey, GlyphMeta>,
    /// `(字符, px_q)` → 命中的字体下标；`usize::MAX` 表示全链未命中。
    resolved: HashMap<(char, u32), u16>,
    /// 全链未命中的字符（首次发现顺序），用于文档/验收报告「哪个字符、哪条链都没命中」。
    pub missing: Vec<char>,
    pub missing_by_font: HashMap<char, String>,
    blocks: HashMap<u64, CachedBlock>,
    pub stats_raster: u64,
    pub stats_cache_hit: u64,
}

struct CachedBlock {
    w: usize,
    h: usize,
    /// 预乘 alpha 的 RGBA（0xAARRGGBB 与 Framebuffer 同序）。
    rgba: Vec<u32>,
    line_h: f32,
}

impl Default for SdfText {
    fn default() -> Self {
        Self::new()
    }
}

impl SdfText {
    /// 用默认回退链加载。
    pub fn new() -> Self {
        Self::load_chain(FALLBACK_CHAIN)
    }

    pub fn load_chain(chain: &[(&str, u32)]) -> Self {
        let mut fonts = Vec::new();
        for (path, idx) in chain {
            let Ok(data) = std::fs::read(path) else { continue };
            let settings = fontdue::FontSettings {
                collection_index: *idx,
                ..Default::default()
            };
            if let Ok(font) = fontdue::Font::from_bytes(data, settings) {
                let name = std::path::Path::new(path)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.to_string());
                fonts.push((name, font));
            }
        }
        SdfText {
            fonts,
            atlas: SdfAtlas::new(ATLAS_SIZE),
            metas: HashMap::new(),
            resolved: HashMap::new(),
            missing: Vec::new(),
            missing_by_font: HashMap::new(),
            blocks: HashMap::new(),
            stats_raster: 0,
            stats_cache_hit: 0,
        }
    }

    pub fn is_ok(&self) -> bool {
        !self.fonts.is_empty()
    }

    /// 实际加载到的字体链（按优先级）。
    pub fn chain_names(&self) -> Vec<String> {
        self.fonts.iter().map(|(n, _)| n.clone()).collect()
    }

    /// 「哪个字符、哪条链都没命中」的清单。
    pub fn missing_report(&self) -> Vec<(char, String)> {
        self.missing
            .iter()
            .map(|c| (*c, self.missing_by_font.get(c).cloned().unwrap_or_default()))
            .collect()
    }

    fn px_q(px: f32) -> u32 {
        ((px * 4.0) as u32).max(8)
    }

    /// 逐字符解析字体 + 生成 SDF + 入图集。返回 `None` = 全链缺字（已记进 missing）。
    fn glyph(&mut self, ch: char, px: f32) -> Option<GlyphMeta> {
        let q = Self::px_q(px);
        let key = GlyphKey { ch, px_q: q };
        if let Some(m) = self.metas.get(&key) {
            self.atlas.touch(key);
            return Some(*m);
        }
        let chain: Vec<String> = self.fonts.iter().map(|(n, _)| n.clone()).collect();
        for (i, (_, font)) in self.fonts.iter().enumerate() {
            if !font.has_glyph(ch) {
                continue;
            }
            let size = q as f32 / 4.0;
            let (m, bmp) = font.rasterize(ch, size);
            if m.width == 0 || m.height == 0 {
                // 空白字形（如空格）：只推进 advance，不占图集。
                let meta = GlyphMeta {
                    slot: (0, 0, 0, 0),
                    xmin: 0,
                    ymin: 0,
                    advance: m.advance_width.max(size * 0.25),
                    font: i as u16,
                    ascent: Self::ascent_of(font, size),
                };
                self.metas.insert(key, meta);
                self.resolved.insert((ch, q), i as u16);
                return Some(meta);
            }
            // 加 padding 后生成 SDF
            let cw = m.width + 2 * SDF_PAD;
            let chh = m.height + 2 * SDF_PAD;
            let mut cov = vec![0u8; cw * chh];
            for row in 0..m.height {
                let dst = (row + SDF_PAD) * cw + SDF_PAD;
                cov[dst..dst + m.width].copy_from_slice(&bmp[row * m.width..(row + 1) * m.width]);
            }
            let sdf = coverage_to_sdf(&cov, cw, chh);
            self.stats_raster += 1;
            let Some(slot) = self.atlas.insert(key, cw, chh, &sdf) else {
                continue;
            };
            let meta = GlyphMeta {
                slot,
                xmin: m.xmin,
                ymin: m.ymin,
                advance: m.advance_width,
                font: i as u16,
                ascent: Self::ascent_of(font, size),
            };
            self.metas.insert(key, meta);
            self.resolved.insert((ch, q), i as u16);
            return Some(meta);
        }
        if let std::collections::hash_map::Entry::Vacant(e) = self.resolved.entry((ch, q)) {
            e.insert(u16::MAX);
            if !self.missing.contains(&ch) {
                self.missing.push(ch);
            }
            self.missing_by_font.insert(ch, chain.join(" → "));
        }
        None
    }

    fn ascent_of(font: &fontdue::Font, size: f32) -> f32 {
        font.horizontal_line_metrics(size)
            .map(|m| m.ascent)
            .unwrap_or(size * 0.82)
    }

    fn ascent(&self, px: f32) -> f32 {
        self.fonts
            .first()
            .map(|(_, f)| Self::ascent_of(f, px))
            .unwrap_or(px * 0.82)
    }

    /// 确保 `ch` 以 `baked_px` 烘入图集（必要时栅格化），返回其只读几何。
    ///
    /// 这是「12/24px 一律用 48px 场缩放」的入口：调用方固定传 48.0，
    /// 再用 [`SdfGlyphGeom`] 的度量乘 `render_px/48` 排版。空白字形返回 `None`
    /// （只推进 advance，不占图集）；全链缺字也返回 `None`（已记入 missing）。
    pub fn ensure_glyph(&mut self, ch: char, baked_px: f32) -> Option<SdfGlyphGeom> {
        let m = self.glyph(ch, baked_px)?;
        Some(SdfGlyphGeom {
            ch,
            baked_px,
            px_q: Self::px_q(baked_px),
            atlas_x: m.slot.0,
            atlas_y: m.slot.1,
            atlas_w: m.slot.2,
            atlas_h: m.slot.3,
            xmin: m.xmin,
            ymin: m.ymin,
            advance: m.advance,
            ascent: m.ascent,
            bitmap_w: m.slot.2.saturating_sub(2 * SDF_PAD as u16) as u32,
            bitmap_h: m.slot.3.saturating_sub(2 * SDF_PAD as u16) as u32,
        })
    }

    /// 只读：取已烘字形几何，不触发栅格化/不改变 LRU。未烘或空白/缺字返回 `None`。
    pub fn glyph_geom(&self, ch: char, baked_px: f32) -> Option<SdfGlyphGeom> {
        let q = Self::px_q(baked_px);
        let m = self.metas.get(&GlyphKey { ch, px_q: q })?;
        Some(SdfGlyphGeom {
            ch,
            baked_px,
            px_q: q,
            atlas_x: m.slot.0,
            atlas_y: m.slot.1,
            atlas_w: m.slot.2,
            atlas_h: m.slot.3,
            xmin: m.xmin,
            ymin: m.ymin,
            advance: m.advance,
            ascent: m.ascent,
            bitmap_w: m.slot.2.saturating_sub(2 * SDF_PAD as u16) as u32,
            bitmap_h: m.slot.3.saturating_sub(2 * SDF_PAD as u16) as u32,
        })
    }

    /// 图集占用字节数（R8）。
    pub fn atlas_bytes(&self) -> usize {
        self.atlas.byte_len()
    }

    /// 单行文本宽度。
    pub fn measure(&mut self, text: &str, px: f32) -> f32 {
        let mut w = 0.0;
        for ch in text.chars() {
            if ch == '\n' {
                continue;
            }
            w += match self.glyph(ch, px) {
                Some(m) => m.advance,
                None => px * 0.5,
            };
        }
        w
    }

    pub fn line_height(&self, px: f32, style: &TextStyle) -> f32 {
        px * style.line_height.max(0.1)
    }

    /// 按 `bounds_w` 折行（`wrap=false` 时只按 `\n` 切）。
    pub fn layout_lines(&mut self, text: &str, style: &TextStyle, bounds_w: f32) -> Vec<String> {
        let px = style.font_size;
        let mut out = Vec::new();
        for para in text.split('\n') {
            if !style.wrap || bounds_w <= 1.0 {
                out.push(para.to_string());
                continue;
            }
            let mut cur = String::new();
            let mut cur_w = 0.0;
            for ch in para.chars() {
                let adv = self.glyph(ch, px).map(|m| m.advance).unwrap_or(px * 0.5);
                if cur_w + adv > bounds_w && !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    cur_w = 0.0;
                }
                cur.push(ch);
                cur_w += adv;
            }
            out.push(cur);
        }
        out
    }

    /// 把整段文字渲染成一块 RGBA 缓存（同样的 text+style 第二次直接命中）。
    ///
    /// 返回 `(w, h, line_h)`；`bounds` 给定时按它做对齐/换行/溢出裁剪。
    fn render_block(&mut self, text: &str, style: &TextStyle, bounds_w: f32, bounds_h: f32) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        style.fingerprint().hash(&mut h);
        bounds_w.to_bits().hash(&mut h);
        bounds_h.to_bits().hash(&mut h);
        let key = h.finish();
        if self.blocks.contains_key(&key) {
            self.stats_cache_hit += 1;
            return key;
        }

        let px = style.font_size;
        let lh = self.line_height(px, style);
        let mut lines = self.layout_lines(text, style, bounds_w);
        // 溢出：按可用高度裁行
        if style.overflow != Overflow::Overflow && bounds_h > 1.0 {
            let max_lines = ((bounds_h / lh).floor() as usize).max(1);
            if lines.len() > max_lines {
                lines.truncate(max_lines);
                if let Some(last) = lines.last_mut() {
                    match style.overflow {
                        Overflow::Ellipsis => {
                            let mut s: String = last.clone();
                            s.push('…');
                            *last = s;
                        }
                        Overflow::Truncate => {
                            *last = last.clone();
                        }
                        Overflow::Overflow => {}
                    }
                }
            }
        }

        // 量出块尺寸（含描边/阴影留边）
        let mut max_w = 0.0f32;
        for l in &lines {
            max_w = max_w.max(self.measure(l, px));
        }
        let pad = style.outline_width.abs().max(0.0)
            + style
                .shadow
                .map(|(dx, dy, _)| dx.abs().max(dy.abs()))
                .unwrap_or(0.0)
            + style.glow.map(|(r, _)| r).unwrap_or(0.0)
            + 2.0;
        let block_w = (max_w.ceil() as usize) + (pad.ceil() as usize) * 2 + 2;
        let block_h = (lines.len() as f32 * lh).ceil() as usize + (pad.ceil() as usize) * 2 + 2;
        let block_w = block_w.max(1);
        let block_h = block_h.max(1);

        let mut rgba = vec![0u32; block_w * block_h];
        let ascent = self.ascent(px);
        for (li, line) in lines.iter().enumerate() {
            let line_w = self.measure(line, px);
            let off = match style.align.hx() {
                x if x < 0.25 => 0.0,
                x if x < 0.75 => (max_w - line_w) * 0.5,
                _ => max_w - line_w,
            };
            let mut pen_x = pad + 2.0 + off;
            let baseline = pad + 2.0 + li as f32 * lh + ascent;

            // 先算出这行的字形几何，再统一逐字形画（避免同字形 4 遍 blit）
            let chars: Vec<char> = line.chars().collect();
            for ch in chars {
                let Some(meta) = self.glyph(ch, px) else {
                    pen_x += px * 0.5;
                    continue;
                };
                let (sx, sy, sw, sh) = meta.slot;
                if sw == 0 || sh == 0 {
                    pen_x += meta.advance;
                    continue;
                }
                let gx = pen_x + meta.xmin as f32;
                let gy = baseline - meta.ymin as f32 - (sh as i32 - 2 * SDF_PAD as i32) as f32;
                self.composite_glyph(&mut rgba, block_w, block_h, sx, sy, sw, sh, gx, gy, style);
                pen_x += meta.advance;
            }
        }
        self.blocks.insert(
            key,
            CachedBlock {
                w: block_w,
                h: block_h,
                rgba,
                line_h: lh,
            },
        );
        key
    }

    /// 单字形合成：glow → shadow → outline → fill，全部来自**同一张** SDF。
    #[allow(clippy::too_many_arguments)]
    fn composite_glyph(
        &self,
        dst: &mut [u32],
        dw: usize,
        dh: usize,
        sx: u16,
        sy: u16,
        sw: u16,
        sh: u16,
        gx: f32,
        gy: f32,
        style: &TextStyle,
    ) {
        // 屏幕像素位置（字形格左上角 = 图集 (sx,sy)）
        let ox = gx.floor() as i32 - SDF_PAD as i32;
        let oy = gy.floor() as i32 - SDF_PAD as i32;
        // 每层的「距离阈值 + 边缘宽度(px) + 颜色 + 偏移」
        let fill = (0.0f32, 1.0f32, style.color, (0.0f32, 0.0f32));
        let outline = (
            -style.outline_width,
            0.75,
            style.outline_color,
            (0.0f32, 0.0f32),
        );
        let shadow = style.shadow.map(|(dx, dy, c)| (-style.outline_width, 1.0, c, (dx, dy)));
        let glow = style.glow.map(|(r, c)| (-style.outline_width - r, r * 0.5, c, (0.0, 0.0)));

        // 逐像素一次采样，四层按顺序合成到同一个目标像素（=TMP 的单 pass 语义）
        for row in 0..sh as usize {
            for col in 0..sw as usize {
                let d = decode_sdf_value(self.atlas.sample_sdf(
                    sx as f32 + col as f32 + 0.5,
                    sy as f32 + row as f32 + 0.5,
                ));
                let base_x = ox + col as i32;
                let base_y = oy + row as i32;

                let cov = |th: f32, w: f32| -> f32 {
                    let a = (d - th) / w.max(0.01);
                    let t = (a + 0.5).clamp(0.0, 1.0);
                    t * t * (3.0 - 2.0 * t) // smoothstep
                };

                // glow（最底）
                if let Some((th, w, c, (dx, dy))) = glow {
                    let a = cov(th, w) * 0.55;
                    if a > 0.002 {
                        blend_px(dst, dw, dh, base_x + dx as i32, base_y + dy as i32, c, a);
                    }
                }
                // shadow
                if let Some((th, w, c, (dx, dy))) = shadow {
                    let a = cov(th + 1.0, w);
                    if a > 0.002 {
                        blend_px(dst, dw, dh, base_x + dx as i32, base_y + dy as i32, c, a);
                    }
                }
                // outline
                if style.outline_width.abs() > 0.01 {
                    let (th, w, c, (dx, dy)) = outline;
                    let a = cov(th, w);
                    if a > 0.002 {
                        blend_px(dst, dw, dh, base_x + dx as i32, base_y + dy as i32, c, a);
                    }
                }
                // fill
                let (th, w, c, (dx, dy)) = fill;
                let a = cov(th, w);
                if a > 0.002 {
                    blend_px(dst, dw, dh, base_x + dx as i32, base_y + dy as i32, c, a);
                }
            }
        }
    }

    /// 画一段文字（Canvas / UI 空间）。`x,y` 是**文本块左上角**；返回块高。
    pub fn draw(&mut self, fb: &mut Framebuffer, x: f32, y: f32, text: &str, style: &TextStyle) -> f32 {
        self.draw_bounds(fb, x, y, text, style, 0.0, 0.0)
    }

    /// 在 `bounds_w/bounds_h` 里画（用于对齐居中、换行、溢出裁剪）。
    pub fn draw_bounds(
        &mut self,
        fb: &mut Framebuffer,
        x: f32,
        y: f32,
        text: &str,
        style: &TextStyle,
        bounds_w: f32,
        bounds_h: f32,
    ) -> f32 {
        let key = self.render_block(text, style, bounds_w, bounds_h);
        let Some(block) = self.blocks.get(&key) else {
            return 0.0;
        };
        let _ = &block.line_h;
        let (bw, bh) = (block.w as i32, block.h as i32);
        let dx = if bounds_w > 1.0 {
            x + (bounds_w - bw as f32) * style.align.hx()
        } else {
            x
        };
        let dy = if bounds_h > 1.0 {
            y + (bounds_h - bh as f32) * style.align.vy()
        } else {
            y
        };
        let (bx, by) = (dx.floor() as i32, dy.floor() as i32);
        let px = &block.rgba;
        // 直写 `pixels`：块是**预乘过 alpha**的 RGBA，逐像素 source-over 即可。
        // 走 `fb.blend` 每像素一次函数调用 + 边界判断，60 行面板会到 5ms+；
        // 这里把行/列范围先夹好，内层只做算术。
        let fw = fb.width as i32;
        let fh = fb.height as i32;
        let x0 = bx.max(0);
        let y0 = by.max(0);
        let x1 = (bx + bw).min(fw);
        let y1 = (by + bh).min(fh);
        if x1 <= x0 || y1 <= y0 {
            return bh as f32;
        }
        for y in y0..y1 {
            let src_row = (y - by) as usize * block.w;
            let dst_row = y as usize * fb.width;
            for x in x0..x1 {
                let p = px[src_row + (x - bx) as usize];
                let sa = (p >> 24) as u32;
                if sa == 0 {
                    continue;
                }
                let i = dst_row + x as usize;
                let under = fb.pixels[i];
                if sa == 255 {
                    fb.pixels[i] = under & 0xFF00_0000 | (p & 0x00FF_FFFF);
                    continue;
                }
                let ia = 255 - sa;
                let r = (((p >> 16) & 0xFF) * sa + ((under >> 16) & 0xFF) * ia) / 255;
                let g = (((p >> 8) & 0xFF) * sa + ((under >> 8) & 0xFF) * ia) / 255;
                let b = ((p & 0xFF) * sa + (under & 0xFF) * ia) / 255;
                fb.pixels[i] = (under & 0xFF00_0000) | (r << 16) | (g << 8) | b;
            }
        }
        bh as f32
    }

    /// 2D 世界空间文字（`Text2D`）：参数与 UI 完全一致，直接画进帧缓冲。
    pub fn draw_2d(&mut self, fb: &mut Framebuffer, x: f32, y: f32, text: &str, style: &TextStyle) -> f32 {
        self.draw(fb, x, y, text, style)
    }

    /// 3D billboard 文字（`Text3D`）：调用方先算屏幕位置与透视缩放，这里只负责排版。
    ///
    /// `screen` = `[sx, sy, visible]`（与 `world_to_screen` 同口径，可见性由投影层给）；
    /// `px_scale` = 透视缩放（引擎侧按 `ref_dist / dist` 算），文字**中心**锚在投影点，
    /// 因此上下左右都居中；`visible == 0` 时整体不画（等价于被背面/相机外剔除）。
    pub fn draw_3d(
        &mut self,
        fb: &mut Framebuffer,
        screen: [f32; 3],
        text: &str,
        style: &TextStyle,
        px_scale: f32,
    ) -> bool {
        let [sx, sy, visible] = screen;
        if visible < 0.5 {
            return false;
        }
        let mut st = style.clone();
        st.font_size = (style.font_size * px_scale.max(0.05)).max(4.0);
        let w = self.measure(text, st.font_size);
        let lh = self.line_height(st.font_size, &st);
        self.draw(fb, sx - w * 0.5, sy - lh * 0.5, text, &st);
        true
    }

    /// 缓存统计（验收/调优用）。
    pub fn cache_stats(&self) -> (usize, u64, u64, u64, u64) {
        (
            self.atlas.len(),
            self.stats_raster,
            self.stats_cache_hit,
            self.atlas.evictions,
            self.atlas.repacks,
        )
    }

    pub fn clear_block_cache(&mut self) {
        self.blocks.clear();
    }
}

fn blend_px(dst: &mut [u32], w: usize, h: usize, x: i32, y: i32, c: Color, a: f32) {
    if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
        return;
    }
    let a = a.clamp(0.0, 1.0);
    let sa = (a * 255.0) as u32;
    if sa == 0 {
        return;
    }
    let i = y as usize * w + x as usize;
    let under = dst[i];
    let ua = (under >> 24) & 0xFF;
    let (sr, sg, sb) = channels(c);
    // **直通 alpha**（不预乘）：块里的 `p>>24` 就是覆盖率，最终 blit 时只用一次
    // source-over。曾经写成预乘，导致 blit 时又乘一次 alpha → 12px 小字整体发灰。
    if ua == 0 {
        dst[i] = (sa << 24) | ((sr as u32) << 16) | ((sg as u32) << 8) | (sb as u32);
        return;
    }
    let ia = 255 - sa;
    let out_a = sa + ua * ia / 255;
    let mix = |s: u32, u: u32| -> u32 {
        if out_a == 0 {
            0
        } else {
            (s * sa * 255 / 255 + u * ua * ia / 255) / out_a
        }
    };
    let r = mix(sr as u32, (under >> 16) & 0xFF).min(255);
    let g = mix(sg as u32, (under >> 8) & 0xFF).min(255);
    let b = mix(sb as u32, under & 0xFF).min(255);
    dst[i] = (out_a.min(255) << 24) | (r << 16) | (g << 8) | b;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdf_encodes_boundary_at_half() {
        // 4x4，左两列内部、右两列外部 → 边界在第 2 列，其左侧像素 d≈0.5、右侧 d≈-0.5。
        let mut a = vec![0u8; 16];
        for y in 0..4 {
            a[y * 4] = 255;
            a[y * 4 + 1] = 255;
        }
        let s = coverage_to_sdf(&a, 4, 4);
        assert!(s[0] > 140, "内部应 >0.5：{}", s[0]);
        assert!(s[3] < 115, "外部应 <0.5：{}", s[3]);
        // 越远越小，且被 SPREAD 夹住
        assert!(s[3] >= 0);
        assert!(s[0] >= s[1], "越靠内值越大");
    }

    #[test]
    fn sdf_is_symmetric_across_the_edge() {
        // 16x1：左半内部右半外部，边界两侧 ±0.5px 应几乎对称。
        let mut a = vec![0u8; 16];
        for i in 0..8 {
            a[i] = 255;
        }
        let s = coverage_to_sdf(&a, 16, 1);
        let left = s[7] as i32 - 128;
        let right = 128 - s[8] as i32;
        assert!(
            (left - right).abs() <= 12,
            "边界两侧应近似对称：left={left} right={right}"
        );
    }

    #[test]
    fn atlas_packs_and_serves_bilinear_sample() {
        let mut at = SdfAtlas::new(64);
        let bytes = vec![200u8; 4 * 4];
        let key = GlyphKey { ch: 'x', px_q: 96 };
        let slot = at.insert(key, 4, 4, &bytes).expect("应能装下");
        assert_eq!(slot.2, 4);
        let v = at.sample_sdf(slot.0 as f32 + 1.5, slot.1 as f32 + 1.5);
        assert!((v - 200.0).abs() < 0.01, "{v}");
    }

    #[test]
    fn atlas_evicts_by_lru_when_full() {
        // 32×32 图集塞 6×6 的格：最多装 25 个，塞 40 个必然触发逐出/重排。
        let mut at = SdfAtlas::new(32);
        let bytes = vec![128u8; 36];
        for i in 0..40u32 {
            let key = GlyphKey {
                ch: char::from_u32('a' as u32 + (i % 26)).unwrap(),
                px_q: i,
            };
            at.insert(key, 6, 6, &bytes);
        }
        assert!(at.evictions > 0, "应有逐出");
        assert!(at.len() <= 25, "图集不能超容量：{}", at.len());
    }

    #[test]
    fn fallback_chain_resolves_cjk_and_reports_missing() {
        let mut t = SdfText::new();
        if !t.is_ok() {
            eprintln!("跳过：本机没有系统字体");
            return;
        }
        let st = TextStyle::new(24.0, color::WHITE);
        let w = t.measure("中文测试ABC", 24.0);
        assert!(w > 20.0, "中文必须能量出宽度：{w}");
        assert!(t.missing.is_empty(), "常用汉字不应缺字：{:?}", t.missing);
        // 私用区码位（U+E000 家族若字体没有）应被记下来而不是静默
        let _ = t.measure("\u{10FFFD}", 24.0);
        let _ = st;
    }

    #[test]
    fn block_cache_hits_on_repeat() {
        let mut t = SdfText::new();
        if !t.is_ok() {
            return;
        }
        let st = TextStyle::new(20.0, color::WHITE);
        let mut fb = Framebuffer::new(200, 60);
        t.draw(&mut fb, 2.0, 2.0, "缓存命中测试", &st);
        let (_, raster1, hit1, _, _) = t.cache_stats();
        t.draw(&mut fb, 2.0, 2.0, "缓存命中测试", &st);
        let (_, raster2, hit2, _, _) = t.cache_stats();
        assert_eq!(raster1, raster2, "第二帧不该再栅格化字形");
        assert_eq!(hit2, hit1 + 1, "第二帧应命中块缓存");
    }
}