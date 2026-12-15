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
/// * 格中心 = 实体 `transform.pos` + `origin` + `(gx+0.5)*cell_w`、`(gy+0.5)*cell_h`
///   （实体缩放不放大格尺寸，与精灵渲染相同）；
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

    'maps: for tm in &e.tilemaps {
        if !tm.enabled {
            continue;
        }
        let grid = parse_tiles(&tm.tiles);
        let (cell_w, cell_h) = cell_world_size(tm);
        let hx = cell_w * 0.5;
        let hy = cell_h * 0.5;
        for gy in 0..grid.row_count() {
            for gx in 0..grid.cols() {
                if grid.cell(gx, gy).is_none() {
                    continue;
                }
                if out.len() >= limit {
                    truncated = true;
                    break 'maps;
                }
                // 与 cell_center_local 同公式；再加实体世界平移（本引擎 Transform 无旋转）。
                let cx = e.transform.pos[0] + tm.origin_x + (gx as f32 + 0.5) * cell_w;
                let cy = e.transform.pos[1] + tm.origin_y + (gy as f32 + 0.5) * cell_h;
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
/// 实体原点，局部偏移按 `basis.right/up` 展开（scale 不放大格尺寸，与精灵一致）。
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
    let (cw, ch, cols, rows) = atlas_dims(t, tex_w, tex_h);
    if cw <= 0.0 || ch <= 0.0 || cols <= 0 || rows <= 0 {
        return Vec::new();
    }
    let ppu = if t.pixels_per_unit > 0.0 {
        t.pixels_per_unit
    } else {
        32.0
    };
    let cell_w = cw / ppu;
    let cell_h = ch / ppu;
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
            let Some(frame) = grid.cell(gx, gy) else {
                continue;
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

            // 格左下（局部）= origin + 格索引*格尺寸；中心再补半格。
            let cx = t.origin_x + gx as f32 * cell_w + cell_w * 0.5;
            let cy = t.origin_y + gy as f32 * cell_h + cell_h * 0.5;
            let hw = cell_w * 0.5;
            let hh = cell_h * 0.5;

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
                // 瓦片不支持 tint 字段：不透明白（alpha 只来自纹理）。
                tint: 0xFFFF_FFFF,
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
}
