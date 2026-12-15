//! 2D 瓦片地图：把 `TilemapComp.tiles` 文本展开成逐格 GPU 四边形。
//!
//! 口径（与 [`crate::sprite2d`] 完全一致，不引入 CPU 逐像素回退）：
//! * 每格是一张纹理上的子矩形，UV 像素→归一化、**不翻 v**（`v=0` 是 PNG 顶部）；
//! * 帧下标按图集行优先解析（`col = frame % columns`、`row = frame / columns`）；
//! * 世界尺寸 = `tile_w / pixels_per_unit` × `tile_h / pixels_per_unit`；
//! * 网格左下角 = `origin_x/origin_y`（实体局部坐标；Transform 为单位变换时即世界坐标），
//!   第 `(gx,gy)` 格（`gy=0` 为最底行）中心 =
//!   `origin + (gx+0.5)*cell_w, (gy+0.5)*cell_h`；
//! * 排序键复用精灵的 `(layer_rank, order, entity_id)`，在 [`crate::sprite2d`]
//!   的统一收集/排序里与 `Sprite` 混排。
//!
//! `tiles` 行方向（本引擎写死）：`;` 或换行分隔多行，**第一行 = 网格最底行**
//! （Y 向上），每行内逗号分隔的帧下标从左到右对应 X 递增；`-1`/空 token 是空格。
//!
//! 逐格染色（`TilemapComp.tile_tints`）：空白分隔的 token 与 `tiles` 的逗号格
//! **按同一行列顺序对齐**（`-1`/空 tile 也占一个染色位）；`-`/缺 token/非法 token
//! 都按不染色（白 `1,1,1,1`）处理，非法格式可用 [`validate_tile_tints`] 报出行列。
//! `RRGGBB` 解析为 8bit 归一化 RGB（alpha 缺省 1），`RRGGBBAA` 额外带 alpha；
//! 颜色乘到该格顶点色（`SpriteQuad.tint`），纹理采样结果再与它相乘。
//!
//! 自动拼接（`TilemapComp.autotile`）：`off`（默认）时帧号完全由 `tiles` 决定；
//! `mask4` 时对每个实心格（帧 `>=0`）按四邻实心情况取 4bit 掩码作为图集帧，
//! 位定义写死为 **bit0=上、bit1=右、bit2=下、bit3=左**，即
//! `frame = (上?1:0)|(右?2:0)|(下?4:0)|(左?8:0)`（0..15，行主序图集）。
//!
//! 实体缩放：格子世界尺寸与 `origin` 偏移都乘实体 `Transform.scale` 的 x/y
//! （`pixels_per_unit` 只负责像素→单位，不参与缩放）；`tile_aabbs` 同口径。

use becf_core::math::Vec3;

use crate::entity::{Entity, TilemapComp};
use crate::physics2d::Aabb2;
use crate::sprite2d::{CameraBasis, SpriteQuad};

/// 单个 Tilemap 实体参与 2D 物理的最大瓦片数（超出截断，见 [`tile_aabbs_with_limit`]）。
///
/// 瓦片数量通常很小；设上限是为了防止异常大地图（或误填的超长 `tiles` 文本）
/// 让每帧物理收集/推出退化为 O(格数×刚体数)。截断时只取前 N 个非空格，
/// 并由物理层打 `[phys2d] tilemap truncated` 告警。
pub const MAX_TILE_COLLIDERS: usize = 4096;

/// 解析后的瓦片网格：`rows[0]` 是最底行；`None` 表示空格（`-1`/空 token/非法值）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TileGrid {
    pub rows: Vec<Vec<Option<i32>>>,
}

impl TileGrid {
    /// 网格列数（取所有行的最大长度；短行右侧视为空格）。
    pub fn cols(&self) -> usize {
        self.rows.iter().map(|r| r.len()).max().unwrap_or(0)
    }

    /// 网格行数（文本行数）。
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// 取第 `gx` 列、第 `gy` 行（`gy=0` 为最底行）的帧下标；越界/空格返回 `None`。
    pub fn cell(&self, gx: usize, gy: usize) -> Option<i32> {
        self.rows
            .get(gy)
            .and_then(|r| r.get(gx))
            .and_then(|v| *v)
    }

    /// 非空格子数量（= 实际提交的四边形数）。
    pub fn filled_count(&self) -> usize {
        self.rows
            .iter()
            .flat_map(|r| r.iter())
            .filter(|v| v.is_some())
            .count()
    }
}

/// mask4 自动拼接：计算实心格 `(gx,gy)` 的四邻掩码（图集帧号 0..15）。
///
/// 位定义（写死，勿改）：**bit0=上、bit1=右、bit2=下、bit3=左**，
/// 即 `frame = (上?1:0) | (右?2:0) | (下?4:0) | (左?8:0)`。
/// 邻格为 `-1`/空/非法帧（[`TileGrid::cell`] 返回 `None`）或越界时视为不实心。
/// 调用方应先确认当前格自身实心（帧 `>=0`）；空格调用返回 0。
pub fn mask4_frame(grid: &TileGrid, gx: usize, gy: usize) -> i32 {
    let up = gy
        .checked_add(1)
        .and_then(|y| grid.cell(gx, y))
        .is_some();
    let down = gy.checked_sub(1).and_then(|y| grid.cell(gx, y)).is_some();
    let right = gx
        .checked_add(1)
        .and_then(|x| grid.cell(x, gy))
        .is_some();
    let left = gx.checked_sub(1).and_then(|x| grid.cell(x, gy)).is_some();
    (up as i32) | ((right as i32) << 1) | ((down as i32) << 2) | ((left as i32) << 3)
}

/// 非法瓦片帧 token 的明确错误（带行列；行号从 0 起，第一行=最底行）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileParseError {
    pub row: usize,
    pub col: usize,
    pub token: String,
}

impl std::fmt::Display for TileParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tiles 第 {} 行第 {} 列的帧下标非法：{:?}（应为非负整数或 -1）",
            self.row + 1,
            self.col + 1,
            self.token
        )
    }
}

impl std::error::Error for TileParseError {}

/// 严格校验 `tiles` 文本：逗号分列、`;`/换行分行、`-1`/空 token 为空格；
/// 遇到无法解析的帧下标返回带行列的 [`TileParseError`]。
///
/// 行方向：第一行 = 网格最底行（Y 向上）。末尾分隔符产生的空行被丢弃；
/// 前导/中间空行保留（它们是真实的空瓦片行，影响上方格子的 gy 坐标）。
pub fn validate_tiles(text: &str) -> Result<(), TileParseError> {
    if text.trim().is_empty() {
        return Ok(());
    }
    let mut lines: Vec<&str> = text
        .split([';', '\n'])
        .map(|s| s.trim_end_matches('\r'))
        .collect();
    while lines.last().map(|s| s.trim().is_empty()).unwrap_or(false) {
        lines.pop();
    }
    for (ri, line) in lines.iter().enumerate() {
        for (ci, tok) in line.split(',').enumerate() {
            let t = tok.trim();
            if t.is_empty() || t == "-1" {
                continue;
            }
            match t.parse::<i32>() {
                Ok(f) if f >= 0 => {}
                _ => {
                    return Err(TileParseError {
                        row: ri,
                        col: ci,
                        token: t.to_string(),
                    });
                }
            }
        }
    }
    Ok(())
}

/// 解析 `tiles` 文本（宽松：非法 token 视为空格，保证渲染不 panic）。
///
/// * `;` 与换行（`\n`/`\r\n`）都是行分隔符；
/// * 行内逗号分隔，`-1`、空 token、无法解析的 token 一律视为空格；
/// * 文本末尾的分隔符不产生额外空行；文本整体为空时返回 0 行；
/// * 需要"非法项明确报错"时用 [`validate_tiles`]。
pub fn parse_tiles(text: &str) -> TileGrid {
    if text.trim().is_empty() {
        return TileGrid::default();
    }
    let mut lines: Vec<&str> = text
        .split([';', '\n'])
        .map(|s| s.trim_end_matches('\r'))
        .collect();
    // 丢弃末尾分隔符/空行产生的空段（"0,1;" 与 "0,1" 等价）。
    // 注意：**前导**空行保留——第一行是最底行，前导空行代表底部空行，
    // 丢弃会让上方格子的 gy 坐标整体下移。
    while lines.last().map(|s| s.trim().is_empty()).unwrap_or(false) {
        lines.pop();
    }
    let rows = lines
        .iter()
        .map(|line| {
            line.split(',')
                .map(|tok| {
                    let t = tok.trim();
                    if t.is_empty() {
                        None
                    } else {
                        t.parse::<i32>().ok().filter(|f| *f >= 0)
                    }
                })
                .collect::<Vec<_>>()
        })
        .collect();
    TileGrid { rows }
}

/// 非法逐格染色 token 的明确错误（行列与 `tiles` 同一套：行号从 0 起，第一行=最底行）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileTintError {
    pub row: usize,
    pub col: usize,
    pub token: String,
    pub reason: String,
}

impl std::fmt::Display for TileTintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "tile_tints 第 {} 行第 {} 列的染色 token 非法：{:?}（{}）",
            self.row + 1,
            self.col + 1,
            self.token,
            self.reason
        )
    }
}

impl std::error::Error for TileTintError {}

/// 解析单个染色 token：
/// * 空串或 `-` → `Ok(None)`（不染色）；
/// * `RRGGBB`（6 位）→ `Ok(Some([r,g,b,1]))`；`RRGGBBAA`（8 位）→ 带 alpha；
/// * 其它长度/非十六进制 → `Err(原因)`（调用方按不染色兜底）。
pub fn parse_tint_token(token: &str) -> Result<Option<[f32; 4]>, String> {
    let t = token.trim();
    if t.is_empty() || t == "-" {
        return Ok(None);
    }
    if t.len() != 6 && t.len() != 8 {
        return Err(format!(
            "应为 RRGGBB 或 RRGGBBAA（6/8 位十六进制），实际 {} 位",
            t.len()
        ));
    }
    let mut bytes = [0u8; 4];
    for (i, chunk) in t.as_bytes().chunks(2).enumerate() {
        let s = std::str::from_utf8(chunk)
            .map_err(|_| "含非 ASCII 字符".to_string())?;
        bytes[i] = u8::from_str_radix(s, 16).map_err(|_| "含非十六进制字符".to_string())?;
    }
    let alpha = if t.len() == 8 { bytes[3] } else { 255 };
    Ok(Some([
        bytes[0] as f32 / 255.0,
        bytes[1] as f32 / 255.0,
        bytes[2] as f32 / 255.0,
        alpha as f32 / 255.0,
    ]))
}

/// 与 [`parse_tiles`] 同序的逐格染色表：`rows[gy][gx]`；
/// `None` 表示不染色（`-`/缺 token/非法 token）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TileTints {
    pub rows: Vec<Vec<Option<[f32; 4]>>>,
}

/// 把 `tile_tints` 按 `tiles` 的逗号格行列对齐解析（宽松：非法/缺失都退化为不染色）。
///
/// 对齐口径：`tiles` 每行的逗号位置（含 `-1`/空 token 占位）各消耗一个染色 token；
/// 染色 token 按空白（空格/制表/换行）切分。token 不足时后续格为 `None`（白），
/// 多出的 token 忽略。需要明确报错用 [`validate_tile_tints`]。
pub fn parse_tile_tints(tiles: &str, tints: &str) -> TileTints {
    let grid = parse_tiles(tiles);
    let tokens: Vec<&str> = tints.split_whitespace().collect();
    let mut ti = 0usize;
    let mut rows = Vec::with_capacity(grid.row_count());
    for gy in 0..grid.row_count() {
        let len = grid.rows[gy].len();
        let mut row = Vec::with_capacity(len);
        for _gx in 0..len {
            let color = tokens
                .get(ti)
                .and_then(|tok| parse_tint_token(tok).ok())
                .flatten();
            ti += 1;
            row.push(color);
        }
        rows.push(row);
    }
    TileTints { rows }
}

/// 严格校验 `tile_tints`：按 `tiles` 的行列顺序逐个 token 解析，
/// 遇到第一个非法颜色返回带行列的 [`TileTintError`]。
///
/// 缺失 token（数量少于格子数）合法：剩余格按不染色处理。
/// 空 `tints`（或 `tiles` 为空）直接通过。
pub fn validate_tile_tints(tiles: &str, tints: &str) -> Result<(), TileTintError> {
    let grid = parse_tiles(tiles);
    let tokens: Vec<&str> = tints.split_whitespace().collect();
    let mut ti = 0usize;
    for gy in 0..grid.row_count() {
        for gx in 0..grid.rows[gy].len() {
            let Some(tok) = tokens.get(ti) else {
                // 后续格缺 token：合法（按白处理）。
                return Ok(());
            };
            if let Err(reason) = parse_tint_token(tok) {
                return Err(TileTintError {
                    row: gy,
                    col: gx,
                    token: tok.to_string(),
                    reason,
                });
            }
            ti += 1;
        }
    }
    Ok(())
}

/// 归一化 RGBA（0..1）→ `0xAARRGGBB`（顶点色）。
fn rgba_to_u32(c: [f32; 4]) -> u32 {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (byte(c[3]) << 24) | (byte(c[0]) << 16) | (byte(c[1]) << 8) | byte(c[2])
}

/// 图集像素尺寸与列/行数（`columns/rows=0` 时按纹理宽高/tile 尺寸推导）。
fn atlas_dims(t: &TilemapComp, tex_w: f32, tex_h: f32) -> (f32, f32, i32, i32) {
    let cw = if t.tile_w > 0 {
        t.tile_w as f32
    } else {
        tex_w
    };
    let ch = if t.tile_h > 0 {
        t.tile_h as f32
    } else {
        tex_h
    };
    let cols = if t.columns > 0 {
        t.columns
    } else {
        (tex_w / cw).floor().max(1.0) as i32
    };
    let rows = if t.rows > 0 {
        t.rows
    } else {
        (tex_h / ch).floor().max(1.0) as i32
    };
    (cw, ch, cols, rows)
}

/// 单格世界尺寸（像素 / PPU）。
pub fn cell_world_size(t: &TilemapComp) -> (f32, f32) {
    let ppu = if t.pixels_per_unit > 0.0 {
        t.pixels_per_unit
    } else {
        32.0
    };
    let cw = if t.tile_w > 0 { t.tile_w as f32 } else { 16.0 };
    let ch = if t.tile_h > 0 { t.tile_h as f32 } else { 16.0 };
    (cw / ppu, ch / ppu)
}

/// 第 `(gx,gy)` 格中心在实体局部空间的坐标（`gy=0` 为最底行）。
pub fn cell_center_local(t: &TilemapComp, gx: i32, gy: i32) -> (f32, f32) {
    let (w, h) = cell_world_size(t);
    (
        t.origin_x + (gx as f32 + 0.5) * w,
        t.origin_y + (gy as f32 + 0.5) * h,
    )
}

/// 收集实体上所有**启用** Tilemap 的非空格世界 AABB（每格一个，半尺寸=格世界尺寸/2）。
///
/// 口径与渲染 [`plan_tilemap`] 完全一致：
/// * 格中心 = `transform.pos*scale` + `(origin + (gx+0.5)*cell_w)*scale`
///   （实体 `scale` 的 x/y 同时放大格子尺寸与 origin 偏移；本引擎 Transform 无旋转）；
/// * `-1`/空 token/非法帧不产生 AABB；`enabled=false` 的 Tilemap 整体跳过；
/// * 输出 `Vec` 按非空格数预分配，逐格写入，**不在循环内每格 alloc**；
/// * 超过 [`MAX_TILE_COLLIDERS`] 时只取前 N 个（按行优先、从底行到顶行）。
///
/// 截断告警由物理层（`physics2d`）负责，本函数保持纯几何、可单测。
pub fn tile_aabbs(e: &Entity) -> Vec<Aabb2> {
    tile_aabbs_with_limit(e, MAX_TILE_COLLIDERS).0
}

/// 同 [`tile_aabbs`]，但可指定上限；返回 `(aabbs, truncated)`。
///
/// `limit == 0` 时不收集任何瓦片，`truncated` 仅在确实存在非空格时为 true。
pub fn tile_aabbs_with_limit(e: &Entity, limit: usize) -> (Vec<Aabb2>, bool) {
    // 先统计启用 Tilemap 的非空格总数，用于一次性预分配容量（避免逐格扩容 alloc）。
    let mut filled_total = 0usize;
    for tm in &e.tilemaps {
        if tm.enabled {
            filled_total += parse_tiles(&tm.tiles).filled_count();
        }
    }
    let mut out = Vec::with_capacity(filled_total.min(limit));
    let mut truncated = false;

    // 实体缩放：格子世界尺寸与 origin 都乘 scale（负缩放时半尺寸取绝对值）。
    let sx = e.transform.scale[0];
    let sy = e.transform.scale[1];

    'maps: for tm in &e.tilemaps {
        if !tm.enabled {
            continue;
        }
        let grid = parse_tiles(&tm.tiles);
        let (base_w, base_h) = cell_world_size(tm);
        let cell_w = base_w * sx;
        let cell_h = base_h * sy;
        let hx = cell_w.abs() * 0.5;
        let hy = cell_h.abs() * 0.5;
        for gy in 0..grid.row_count() {
            for gx in 0..grid.cols() {
                if grid.cell(gx, gy).is_none() {
                    continue;
                }
                if out.len() >= limit {
                    truncated = true;
                    break 'maps;
                }
                // 与 plan_tilemap 同公式：pos*scale 为实体原点，局部偏移（含 origin）随 scale。
                let local_x = tm.origin_x + (gx as f32 + 0.5) * base_w;
                let local_y = tm.origin_y + (gy as f32 + 0.5) * base_h;
                let cx = e.transform.pos[0] * sx + local_x * sx;
                let cy = e.transform.pos[1] * sy + local_y * sy;
                out.push(Aabb2 { cx, cy, hx, hy });
            }
        }
    }
    (out, truncated)
}

/// 把整张瓦片地图展开为四边形方案（每格一个 [`SpriteQuad`]）。
///
/// 空格（`-1`）与越界帧号不产生四边形；调用方负责纹理加载与 GPU 提交。
/// `pos/scale` 与 [`crate::sprite2d::plan_quad`] 同口径：`pos*scale` 作为
/// 实体原点；格子世界尺寸（像素/PPU）与 `origin` 局部偏移都再乘 `scale.x/y`，
/// 即实体 scale 会放大格子（origin 是相对 Transform 的偏移，随实体一起缩放）。
///
/// `autotile="mask4"` 时实心格的图集帧改由 [`mask4_frame`] 的四邻掩码决定；
/// 其它值（含默认 `off`）完全沿用 `tiles` 里的帧号。
pub fn plan_tilemap(
    t: &TilemapComp,
    tex_w: f32,
    tex_h: f32,
    pos: [f32; 3],
    scale: [f32; 3],
    basis: &CameraBasis,
) -> Vec<SpriteQuad> {
    let grid = parse_tiles(&t.tiles);
    if grid.filled_count() == 0 || tex_w <= 0.0 || tex_h <= 0.0 {
        return Vec::new();
    }
    // 逐格染色与 tiles 同序对齐；非法/缺失格在 parse 阶段已退化为 None（白）。
    let tints = parse_tile_tints(&t.tiles, &t.tile_tints);
    let (cw, ch, cols, rows) = atlas_dims(t, tex_w, tex_h);
    if cw <= 0.0 || ch <= 0.0 || cols <= 0 || rows <= 0 {
        return Vec::new();
    }
    let ppu = if t.pixels_per_unit > 0.0 {
        t.pixels_per_unit
    } else {
        32.0
    };
    // 格子世界尺寸随实体 scale 放大；origin 是相对 Transform 的局部偏移，同样缩放。
    let cell_w = cw / ppu * scale[0];
    let cell_h = ch / ppu * scale[1];
    let origin_x = t.origin_x * scale[0];
    let origin_y = t.origin_y * scale[1];
    let total = (cols * rows).max(1);

    let bias = basis.forward * -0.01;
    let p = Vec3::new(pos[0] * scale[0], pos[1] * scale[1], pos[2]);
    let corner = |cx: f32, cy: f32, dx: f32, dy: f32| {
        let v = p + bias + basis.right * (cx + dx) + basis.up * (cy + dy);
        [v.x, v.y, v.z]
    };

    let mut out = Vec::with_capacity(grid.filled_count());
    for gy in 0..grid.row_count() {
        for gx in 0..grid.cols() {
            let Some(raw_frame) = grid.cell(gx, gy) else {
                continue;
            };
            // mask4：帧号由四邻实心掩码决定（bit0上/bit1右/bit2下/bit3左）；
            // off（默认）或任何未知值都沿用 tiles 原始帧，行为与旧版完全一致。
            let frame = if t.autotile.trim().eq_ignore_ascii_case("mask4") {
                mask4_frame(&grid, gx, gy)
            } else {
                raw_frame
            };
            let f = frame.rem_euclid(total);
            let col = f % cols;
            let row = f / cols;
            let px = col as f32 * cw;
            let py = row as f32 * ch;
            let u0 = px / tex_w;
            let u1 = (px + cw) / tex_w;
            // v 不翻转：纹理像素 y 向下，UV v=0 对应 PNG 顶部。
            let va = py / tex_h;
            let vb = (py + ch) / tex_h;

            // 格左下（局部）= 缩放后 origin + 格索引*缩放格尺寸；中心再补半格。
            let cx = origin_x + gx as f32 * cell_w + cell_w * 0.5;
            let cy = origin_y + gy as f32 * cell_h + cell_h * 0.5;
            let hw = cell_w * 0.5;
            let hh = cell_h * 0.5;

            // 逐格染色：None（`-`/缺失/非法）= 不透明白；否则乘到顶点色。
            let tint = tints
                .rows
                .get(gy)
                .and_then(|r| r.get(gx))
                .copied()
                .flatten()
                .map(rgba_to_u32)
                .unwrap_or(0xFFFF_FFFF);
            out.push(SpriteQuad {
                corners: [
                    corner(cx, cy, -hw, -hh),
                    corner(cx, cy, hw, -hh),
                    corner(cx, cy, hw, hh),
                    corner(cx, cy, -hw, hh),
                ],
                uv: [
                    [u0, vb],
                    [u1, vb],
                    [u1, va],
                    [u0, va],
                ],
                tint,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{EntityKind, EntityWorld};

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn parse_tiles_handles_minus_one_multiline_and_semicolon() {
        // 第一行=最底行；-1 与空 token 都是空格；; 与换行等价。
        let g = parse_tiles("0,1,-1,3;4,,6,7\n8,9,10,11");
        assert_eq!(g.row_count(), 3);
        assert_eq!(g.cols(), 4);
        assert_eq!(g.cell(0, 0), Some(0));
        assert_eq!(g.cell(1, 0), Some(1));
        assert_eq!(g.cell(2, 0), None); // -1
        assert_eq!(g.cell(3, 0), Some(3));
        assert_eq!(g.cell(1, 1), None); // 空 token
        assert_eq!(g.cell(0, 2), Some(8));
        assert_eq!(g.filled_count(), 10);

        // 末尾分隔符不产生空行；空文本/纯换行 0 行。
        assert_eq!(parse_tiles("0,1;").row_count(), 1);
        assert_eq!(parse_tiles("").row_count(), 0);
        assert_eq!(parse_tiles("\n\n").row_count(), 0);

        // \r\n 与 ; 等价；连续分隔符只在末尾折叠，中间空行保留（gy 对齐需要）。
        let crlf = parse_tiles("0,1\r\n2,3");
        assert_eq!(crlf.row_count(), 2);
        assert_eq!(crlf.cell(0, 1), Some(2));
        let mid_blank = parse_tiles("0,1;;2,3");
        assert_eq!(mid_blank.row_count(), 3);
        assert_eq!(mid_blank.cell(0, 2), Some(2));
    }

    #[test]
    fn validate_tiles_reports_invalid_token_with_row_col() {
        assert!(validate_tiles("0,1,-1;2,3").is_ok());
        assert!(validate_tiles("").is_ok());
        // 非法帧：第 2 行（index 1）第 2 列（index 1）。
        let err = validate_tiles("0,1;2,xx").unwrap_err();
        assert_eq!(err.row, 1);
        assert_eq!(err.col, 1);
        assert_eq!(err.token, "xx");
        assert!(err.to_string().contains("第 2 行"));
        // 负数（除 -1）非法。
        assert!(validate_tiles("0,-2").is_err());
        // 宽松解析不 panic，非法项退化为空格。
        let g = parse_tiles("0,xx");
        assert_eq!(g.cell(1, 0), None);
        assert_eq!(g.filled_count(), 1);
    }

    #[test]
    fn cell_world_size_and_origin_center() {
        let mut t = TilemapComp::default();
        t.tile_w = 32;
        t.tile_h = 16;
        t.pixels_per_unit = 32.0;
        t.origin_x = 1.0;
        t.origin_y = 2.0;
        assert_eq!(cell_world_size(&t), (1.0, 0.5));
        // 第 (2,1) 格中心 = origin + (2.5*1, 1.5*0.5) = (3.5, 2.75)。
        assert_eq!(cell_center_local(&t, 2, 1), (3.5, 2.75));

        // PPU 变化：16px/16ppu = 1 世界单位。
        t.pixels_per_unit = 16.0;
        assert_eq!(cell_world_size(&t), (2.0, 1.0));
    }

    #[test]
    fn plan_empty_or_all_minus_one_yields_no_quads() {
        let basis = CameraBasis::front();
        let mut t = TilemapComp::default();
        t.texture = "x.png".into();
        t.tiles = "".into();
        assert!(plan_tilemap(&t, 64.0, 64.0, [0.0; 3], [1.0; 3], &basis).is_empty());

        t.tiles = "-1,-1;-1,-1".into();
        assert!(plan_tilemap(&t, 64.0, 64.0, [0.0; 3], [1.0; 3], &basis).is_empty());
    }

    #[test]
    fn plan_quad_positions_and_uv_match_origin_ppu() {
        let basis = CameraBasis::front();
        let mut t = TilemapComp::default();
        t.tile_w = 16;
        t.tile_h = 16;
        t.columns = 4;
        t.rows = 4;
        t.pixels_per_unit = 16.0; // 16px = 1 单位
        t.origin_x = 0.5;
        t.origin_y = -1.0;
        // 底行 (gy=0) 第 0 格帧 0；第二行 (gy=1) 第 1 格帧 5（col1,row1）。
        t.tiles = "0,5".into(); // 单行：最底行
        let quads = plan_tilemap(&t, 64.0, 64.0, [0.0, 0.0, 0.0], [1.0; 3], &basis);
        assert_eq!(quads.len(), 2);

        // 格 0：左下 (0.5,-1.0)，右上 (1.5,0.0)。
        let q0 = &quads[0];
        assert!(near(q0.corners[0][0], 0.5) && near(q0.corners[0][1], -1.0));
        assert!(near(q0.corners[2][0], 1.5) && near(q0.corners[2][1], 0.0));
        // 帧 0 UV：像素 (0,0)-(16,16) → u 0..0.25，v 0..0.25（v 不翻）。
        assert!(near(q0.uv[0][0], 0.0) && near(q0.uv[0][1], 0.25));
        assert!(near(q0.uv[2][0], 0.25) && near(q0.uv[2][1], 0.0));

        // 格 1：左下 (1.5,-1.0)；帧 5 = col1,row1 → 像素 (16,16)-(32,32)。
        let q1 = &quads[1];
        assert!(near(q1.corners[0][0], 1.5) && near(q1.corners[0][1], -1.0));
        assert!(near(q1.corners[2][0], 2.5) && near(q1.corners[2][1], 0.0));
        assert!(near(q1.uv[0][0], 0.25) && near(q1.uv[0][1], 0.5));
        assert!(near(q1.uv[2][0], 0.5) && near(q1.uv[2][1], 0.25));
    }

    #[test]
    fn auto_atlas_dims_and_entity_position_translate() {
        let basis = CameraBasis::front();
        let mut t = TilemapComp::default();
        t.tile_w = 16;
        t.tile_h = 16;
        t.columns = 0; // 64/16=4
        t.rows = 0; // 32/16=2
        t.pixels_per_unit = 16.0;
        t.tiles = "5".into(); // col1,row1
        // 实体位于 (10,20)：格左下 = pos + origin(0)。
        let quads = plan_tilemap(&t, 64.0, 32.0, [10.0, 20.0, 0.0], [1.0; 3], &basis);
        assert_eq!(quads.len(), 1);
        let q = &quads[0];
        assert!(near(q.corners[0][0], 10.0) && near(q.corners[0][1], 20.0));
        assert!(near(q.corners[2][0], 11.0) && near(q.corners[2][1], 21.0));
        // 帧 5 在 4×2 图集中：col1/row1，像素 y=16..32 → u .25-.5，v .5(顶)..1.0(底)。
        assert!(near(q.uv[0][0], 0.25) && near(q.uv[0][1], 1.0));
        assert!(near(q.uv[2][0], 0.5) && near(q.uv[2][1], 0.5));

        // 越界帧号按图集总数取模（rem_euclid），不 panic、不越界 UV。
        t.tiles = "9".into(); // 9 % 8 = 1
        let q9 = plan_tilemap(&t, 64.0, 32.0, [0.0; 3], [1.0; 3], &basis);
        assert_eq!(q9.len(), 1);
        assert!(q9[0].uv.iter().all(|[u, v]| (0.0..=1.0).contains(u) && (0.0..=1.0).contains(v)));
    }

    fn tile_world(tiles: &str, origin_x: f32, origin_y: f32, pos: [f32; 3]) -> EntityWorld {
        let mut w = EntityWorld::new("tile_aabb_test");
        let id = w.insert("tile", "Tile", crate::entity::EntityKind::Other);
        let e = w.get_mut(id).unwrap();
        e.transform.pos = pos;
        let mut tm = TilemapComp::default();
        tm.tile_w = 32;
        tm.tile_h = 32;
        tm.pixels_per_unit = 32.0; // 1 格 = 1 世界单位
        tm.origin_x = origin_x;
        tm.origin_y = origin_y;
        tm.tiles = tiles.to_string();
        e.tilemaps.push(tm);
        w
    }

    #[test]
    fn tile_aabbs_match_cell_centers_and_entity_pos() {
        // 单行两格：底行 gy=0；origin=(1,2)，实体 pos=(10,20)。
        // 格 0 中心 = (10+1+0.5, 20+2+0.5) = (11.5,22.5)，半尺寸 0.5。
        let w = tile_world("0,1", 1.0, 2.0, [10.0, 20.0, 0.0]);
        let e = &w.entities[0];
        let aabbs = tile_aabbs(e);
        assert_eq!(aabbs.len(), 2);
        assert!((aabbs[0].cx - 11.5).abs() < 1e-6);
        assert!((aabbs[0].cy - 22.5).abs() < 1e-6);
        assert_eq!((aabbs[0].hx, aabbs[0].hy), (0.5, 0.5));
        // 格 1 中心 x=12.5。
        assert!((aabbs[1].cx - 12.5).abs() < 1e-6);
    }

    #[test]
    fn tile_aabbs_skip_minus_one_and_disabled() {
        // -1/空 token 不产生 AABB。
        let w = tile_world("0,-1,,2", 0.0, 0.0, [0.0; 3]);
        let aabbs = tile_aabbs(&w.entities[0]);
        assert_eq!(aabbs.len(), 2, "只有帧 0 与帧 2 是实格");

        // enabled=false 的 Tilemap 整体不参与。
        let mut w = tile_world("0,1", 0.0, 0.0, [0.0; 3]);
        w.entities[0].tilemaps[0].enabled = false;
        assert!(tile_aabbs(&w.entities[0]).is_empty());

        // 没有 Tilemap 组件也为空。
        let mut plain = EntityWorld::new("plain");
        let pid = plain.insert("x", "X", EntityKind::Other);
        assert!(tile_aabbs(plain.get(pid).unwrap()).is_empty());
    }

    #[test]
    fn tile_aabbs_truncation_keeps_first_n_and_reports() {
        let w = tile_world("0,1,2,3", 0.0, 0.0, [0.0; 3]);
        let e = &w.entities[0];
        let (all, truncated) = tile_aabbs_with_limit(e, 4);
        assert_eq!(all.len(), 4);
        assert!(!truncated);

        let (first2, truncated) = tile_aabbs_with_limit(e, 2);
        assert_eq!(first2.len(), 2);
        assert!(truncated, "超过上限必须报告 truncated");
        // 行优先顺序：前两格是 gx=0、gx=1。
        assert!((first2[0].cx - 0.5).abs() < 1e-6);
        assert!((first2[1].cx - 1.5).abs() < 1e-6);

        // limit=0：一个都不取，但确实有实格时 truncated=true。
        let (zero, truncated) = tile_aabbs_with_limit(e, 0);
        assert!(zero.is_empty());
        assert!(truncated);
    }

    // ── 逐格染色 tile_tints ──────────────────────────────────────────────

    #[test]
    fn tint_token_parsing_normal_and_invalid() {
        assert_eq!(parse_tint_token("-").unwrap(), None);
        assert_eq!(parse_tint_token("   ").unwrap(), None);
        assert_eq!(
            parse_tint_token("FF0000").unwrap(),
            Some([1.0, 0.0, 0.0, 1.0])
        );
        // 0x80 = 128/255 ≈ 0.50196。
        let c = parse_tint_token("00FF0080").unwrap().unwrap();
        assert!((c[0] - 0.0).abs() < 1e-6);
        assert!((c[1] - 1.0).abs() < 1e-6);
        assert!((c[2] - 0.0).abs() < 1e-6);
        assert!((c[3] - 128.0 / 255.0).abs() < 1e-6);

        // 长度不对 / 非十六进制都报错（调用方按不染色兜底）。
        assert!(parse_tint_token("12345").is_err());
        assert!(parse_tint_token("GG0000").is_err());
        assert!(parse_tint_token("FF00").is_err());
    }

    #[test]
    fn tile_tints_align_by_grid_cells_and_validate_reports_position() {
        // 3 个逗号格（中间 -1 空格）；染色 token 仍按行列占位对齐。
        let tints = parse_tile_tints("0,-1,2", "FF0000 00FF00 0000FF");
        assert_eq!(tints.rows.len(), 1);
        assert_eq!(tints.rows[0].len(), 3);
        assert_eq!(tints.rows[0][0], Some([1.0, 0.0, 0.0, 1.0]));
        assert_eq!(tints.rows[0][1], Some([0.0, 1.0, 0.0, 1.0]));
        assert_eq!(tints.rows[0][2], Some([0.0, 0.0, 1.0, 1.0]));
        assert!(validate_tile_tints("0,-1,2", "FF0000 00FF00 0000FF").is_ok());

        // 非法 token：第 2 行（index 1）第 2 列（index 1）。
        let err = validate_tile_tints("0,1;2,3", "FF0000 00FF00 0000FF GG0000").unwrap_err();
        assert_eq!(err.row, 1);
        assert_eq!(err.col, 1);
        assert_eq!(err.token, "GG0000");
        assert!(err.to_string().contains("第 2 行"));
        assert!(err.to_string().contains("第 2 列"));

        // token 不足：缺失格按白（None），validate 不报错；空串全白。
        let partial = parse_tile_tints("0,1,2", "FF0000");
        assert_eq!(partial.rows[0][0], Some([1.0, 0.0, 0.0, 1.0]));
        assert_eq!(partial.rows[0][1], None);
        assert_eq!(partial.rows[0][2], None);
        assert!(validate_tile_tints("0,1,2", "FF0000").is_ok());
        let empty = parse_tile_tints("0,1", "");
        assert!(empty.rows[0].iter().all(|c| c.is_none()));

        // 非法 token 在宽松解析里退化为 None，不 panic。
        let bad = parse_tile_tints("0,1", "GG0000 FF0000");
        assert_eq!(bad.rows[0][0], None);
        assert_eq!(bad.rows[0][1], Some([1.0, 0.0, 0.0, 1.0]));
    }

    #[test]
    fn plan_tilemap_applies_tint_per_cell_and_falls_back_white() {
        let basis = CameraBasis::front();
        let mut t = TilemapComp::default();
        t.tile_w = 16;
        t.tile_h = 16;
        t.columns = 2;
        t.rows = 1;
        t.pixels_per_unit = 16.0;
        t.tiles = "0,1".into();

        // 第 0 格纯红不透明；第 1 格纯绿 alpha=0x80。
        t.tile_tints = "FF0000 00FF0080".into();
        let qs = plan_tilemap(&t, 32.0, 16.0, [0.0; 3], [1.0; 3], &basis);
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].tint, 0xFFFF_0000);
        assert_eq!(qs[1].tint, 0x8000_FF00);

        // 非法 token 与缺失 token 都退化为不透明白。
        t.tile_tints = "GG0000".into();
        let qs = plan_tilemap(&t, 32.0, 16.0, [0.0; 3], [1.0; 3], &basis);
        assert_eq!(qs[0].tint, 0xFFFF_FFFF);
        assert_eq!(qs[1].tint, 0xFFFF_FFFF);

        // 空染色串：全部白（与旧行为一致）。
        t.tile_tints = String::new();
        let qs = plan_tilemap(&t, 32.0, 16.0, [0.0; 3], [1.0; 3], &basis);
        assert!(qs.iter().all(|q| q.tint == 0xFFFF_FFFF));

        // `-` 显式不染色。
        t.tile_tints = "- -".into();
        let qs = plan_tilemap(&t, 32.0, 16.0, [0.0; 3], [1.0; 3], &basis);
        assert!(qs.iter().all(|q| q.tint == 0xFFFF_FFFF));
    }

    // ── mask4 自动拼接 ─────────────────────────────────────────────────

    #[test]
    fn mask4_frame_bits_and_neighbors() {
        // 孤立格：四邻都空 → 0。
        let g = parse_tiles("0");
        assert_eq!(mask4_frame(&g, 0, 0), 0);

        // 单行 "0,0"：左格有右邻（bit1=2），右格有左邻（bit3=8）。
        let g = parse_tiles("0,0");
        assert_eq!(mask4_frame(&g, 0, 0), 2);
        assert_eq!(mask4_frame(&g, 1, 0), 8);

        // 单列 "0;0"（第一行=底行）：底格有上邻（bit0=1），顶格有下邻（bit2=4）。
        let g = parse_tiles("0;0");
        assert_eq!(mask4_frame(&g, 0, 0), 1);
        assert_eq!(mask4_frame(&g, 0, 1), 4);

        // 十字：中心有上/右/下三邻（缺左）= 1|2|4 = 7。
        // 行序（底→顶）：底 "0,0,0"，中 "0,0,0"，顶 "0,0,0"。
        let g = parse_tiles("0,0,0;0,0,0;0,0,0");
        assert_eq!(mask4_frame(&g, 1, 1), 15); // 满邻
        // 中心在 3×3 全满时当然是 15；另取一个三邻场景：
        // 只保留上/右/下：中行为 "0,0,0"，但左列挖空。
        let g3 = parse_tiles("0,0,0;-1,0,0;0,0,0");
        // (1,1) 左邻为空，上/右/下实心 → 7。
        assert_eq!(mask4_frame(&g3, 1, 1), 7);

        // 非法帧 token 视为空格，不参与邻接。
        let gbad = parse_tiles("0,xx");
        assert_eq!(mask4_frame(&gbad, 0, 0), 0);
    }

    #[test]
    fn plan_tilemap_mask4_uses_neighbor_frame_and_off_keeps_raw() {
        let basis = CameraBasis::front();
        let mut t = TilemapComp::default();
        t.tile_w = 16;
        t.tile_h = 16;
        t.columns = 4;
        t.rows = 4;
        t.pixels_per_unit = 16.0;
        // 3×3 全实心；中心 (gx1,gy1) 四邻齐全 → 掩码 15（帧 15 = col3,row3）。
        t.tiles = "0,0,0;0,0,0;0,0,0".into();

        // off（默认）：每格都用原始帧 0，UV 落在图集左上角。
        let qs_off = plan_tilemap(&t, 64.0, 64.0, [0.0; 3], [1.0; 3], &basis);
        assert_eq!(qs_off.len(), 9);
        assert!(qs_off.iter().all(|q| near(q.uv[0][0], 0.0) && near(q.uv[2][0], 0.25)));

        // mask4：中心格（行优先下标 4）取帧 15 的 UV（u .75..1，v .75..1）。
        t.autotile = "mask4".into();
        let qs = plan_tilemap(&t, 64.0, 64.0, [0.0; 3], [1.0; 3], &basis);
        assert_eq!(qs.len(), 9);
        let center = &qs[4];
        assert!(near(center.uv[0][0], 0.75) && near(center.uv[2][0], 1.0));
        assert!(near(center.uv[0][1], 1.0) && near(center.uv[2][1], 0.75));

        // 未知 autotile 值按 off 处理（不 panic、不改帧）。
        t.autotile = "something-else".into();
        let qs_unknown = plan_tilemap(&t, 64.0, 64.0, [0.0; 3], [1.0; 3], &basis);
        assert!(qs_unknown.iter().all(|q| near(q.uv[0][0], 0.0)));

        // 大小写不敏感："MASK4" 同样生效。
        t.autotile = "MASK4".into();
        let qs_upper = plan_tilemap(&t, 64.0, 64.0, [0.0; 3], [1.0; 3], &basis);
        assert!(near(qs_upper[4].uv[0][0], 0.75));
    }

    // ── 实体 scale 放大格子 ────────────────────────────────────────────

    #[test]
    fn plan_tilemap_scale_multiplies_cell_size_origin_and_position() {
        let basis = CameraBasis::front();
        let mut t = TilemapComp::default();
        t.tile_w = 16;
        t.tile_h = 16;
        t.columns = 1;
        t.rows = 1;
        t.pixels_per_unit = 16.0; // 1 格 = 1 世界单位
        t.origin_x = 1.0;
        t.origin_y = 2.0;
        t.tiles = "0".into();

        // scale=(2,3,1)、pos=(10,20)：
        // 实体原点 p=(20,60)；origin 缩放为 (2,6)；格尺寸 2×3。
        // 格中心局部 = (2+1, 6+1.5)=(3,7.5)，左下/右上 = (2,6)/(4,9)。
        let qs = plan_tilemap(
            &t,
            16.0,
            16.0,
            [10.0, 20.0, 0.0],
            [2.0, 3.0, 1.0],
            &basis,
        );
        assert_eq!(qs.len(), 1);
        let q = &qs[0];
        assert!(near(q.corners[0][0], 22.0) && near(q.corners[0][1], 66.0));
        assert!(near(q.corners[2][0], 24.0) && near(q.corners[2][1], 69.0));

        // scale=1 时与旧口径完全一致（回归）。
        let qs1 = plan_tilemap(
            &t,
            16.0,
            16.0,
            [10.0, 20.0, 0.0],
            [1.0, 1.0, 1.0],
            &basis,
        );
        assert!(near(qs1[0].corners[0][0], 11.0) && near(qs1[0].corners[0][1], 22.0));
        assert!(near(qs1[0].corners[2][0], 12.0) && near(qs1[0].corners[2][1], 23.0));
    }

    #[test]
    fn tile_aabbs_scale_multiplies_size_origin_and_position() {
        let mut w = EntityWorld::new("tile_scale");
        let id = w.insert("t", "T", EntityKind::Other);
        {
            let e = w.get_mut(id).unwrap();
            e.transform.pos = [10.0, 20.0, 0.0];
            e.transform.scale = [2.0, 3.0, 1.0];
            let mut tm = TilemapComp::default();
            tm.tile_w = 16;
            tm.tile_h = 16;
            tm.pixels_per_unit = 16.0;
            tm.origin_x = 1.0;
            tm.origin_y = 2.0;
            tm.tiles = "0".into();
            e.tilemaps.push(tm);
        }
        let aabbs = tile_aabbs(&w.entities[0]);
        assert_eq!(aabbs.len(), 1);
        let a = &aabbs[0];
        // 中心 = pos*scale + (origin+0.5)*scale = (20+3, 60+7.5) = (23,67.5)；
        // 半尺寸 = 1×1.5。
        assert!((a.cx - 23.0).abs() < 1e-5);
        assert!((a.cy - 67.5).abs() < 1e-5);
        assert!((a.hx - 1.0).abs() < 1e-5);
        assert!((a.hy - 1.5).abs() < 1e-5);
    }
}
