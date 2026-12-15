//! 2D 网格碰撞：像素 RPG 大地图的「整格实心掩码」。
//!
//! 口径
//! * 掩码文件 `assets/world/collision.bin`：`w*h` 字节，**行优先、左上原点**
//!   （第 0 字节 = 最左上那格），1 = 实心、0 = 通行；
//! * 元数据 `assets/world/collision.json`（schema [`SCHEMA`]）给 `w/h/cell`；
//! * 网格在世界里铺在 `[0, w*cell] × [0, h*cell]`，**y 向上**：格子
//!   `(cx, cy)`（cy=0 是最顶行）覆盖世界
//!   `x ∈ [cx*cell, (cx+1)*cell]`、`y ∈ [(h-1-cy)*cell, (h-cy)*cell]`；
//! * 查询只做整格布尔，不做像素级斜坡——与 Godot 源工程的 `solid` 语义一致。
//!
//! 载入走 [`load_for_project`]（`BECF_PROJECT_ROOT` 或显式根），进程内缓存一份；
//! 脚本侧通过 `grid_solid(x, y)` 宿主函数查询（见 `script_host`）。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// 元数据 schema（与 `collision.json` 的 `schema` 字段一致）。
pub const SCHEMA: &str = "becf.gridcollider/v1";

/// 一张静态网格碰撞图。
#[derive(Clone, Debug, PartialEq)]
pub struct GridCollision {
    pub w: i32,
    pub h: i32,
    /// 单格边长（世界单位；像素 RPG 里 = 格像素 / pixels_per_unit）。
    pub cell: f32,
    /// 字节掩码（`h*w`，行优先、左上原点）。
    pub solid: Vec<u8>,
}

impl GridCollision {
    /// 由 json 元数据 + 掩码字节构造；尺寸/长度对不上直接报错（绝不静默截断）。
    pub fn parse(json: &str, bytes: &[u8]) -> Result<Self, String> {
        let schema = str_field(json, "schema").unwrap_or_default();
        if schema != SCHEMA {
            return Err(format!("collision.json schema={schema:?}，期望 {SCHEMA}"));
        }
        let w = num_field(json, "w").ok_or("collision.json 缺 w")? as i32;
        let h = num_field(json, "h").ok_or("collision.json 缺 h")? as i32;
        let cell = num_field(json, "cell").ok_or("collision.json 缺 cell")?;
        if w <= 0 || h <= 0 || !(cell > 0.0) {
            return Err(format!("collision.json 尺寸非法 w={w} h={h} cell={cell}"));
        }
        let want = (w as usize) * (h as usize);
        if bytes.len() != want {
            return Err(format!(
                "collision.bin 长度 {} ≠ w*h {}（w={w} h={h}）",
                bytes.len(),
                want
            ));
        }
        Ok(GridCollision {
            w,
            h,
            cell,
            solid: bytes.to_vec(),
        })
    }

    /// 格坐标是否实心；越界按实心处理（地图外不允许走出去）。
    pub fn solid_cell(&self, cx: i32, cy: i32) -> bool {
        if cx < 0 || cy < 0 || cx >= self.w || cy >= self.h {
            return true;
        }
        self.solid[(cy as usize) * (self.w as usize) + cx as usize] != 0
    }

    /// 世界坐标（y 向上）→ 是否实心。
    pub fn solid_at(&self, x: f32, y: f32) -> bool {
        let cx = (x / self.cell).floor() as i32;
        let cy = self.row_of(y);
        self.solid_cell(cx, cy)
    }

    /// 世界 y（向上）→ 行号（行 0 = 图顶）。
    ///
    /// 像素口径：`py = h*cell - y`（从图顶往下），行号 = `floor(py/cell)`。
    /// 边界夹到 `[0, h*cell)`，于是 y=0 落在最后一行、y=h*cell 落在第 0 行。
    fn row_of(&self, y: f32) -> i32 {
        let span = self.h as f32 * self.cell;
        let py = (span - y).clamp(0.0, span - 1e-3);
        (py / self.cell).floor() as i32
    }

    /// 世界尺寸（宽, 高），**像素**口径（= `w*cell`）。
    pub fn world_size(&self) -> (f32, f32) {
        (self.w as f32 * self.cell, self.h as f32 * self.cell)
    }

    /// 世界尺寸（宽, 高），**世界单位**口径（1 格 = 1 单位；2D 精灵 PPU 与 `cell` 相等时成立）。
    pub fn world_size_units(&self) -> (f32, f32) {
        (self.w as f32, self.h as f32)
    }

    /// 世界单位 → 是否实心（`ux*cell` 换成像素后走 [`Self::solid_at`]）。
    pub fn solid_at_units(&self, ux: f32, uy: f32) -> bool {
        self.solid_at(ux * self.cell, uy * self.cell)
    }

    /// 世界单位下的 AABB 判定（半尺寸同样按单位给）。
    pub fn aabb_blocked_units(&self, cx: f32, cy: f32, hw: f32, hh: f32) -> bool {
        self.aabb_blocked(
            cx * self.cell,
            cy * self.cell,
            hw * self.cell,
            hh * self.cell,
        )
    }

    pub fn solid_count(&self) -> usize {
        self.solid.iter().filter(|b| **b != 0).count()
    }

    /// 以 `(cx, cy)` 为中心、半尺寸 `(hw, hh)` 的 AABB 是否撞到实心格。
    ///
    /// 只采样 AABB 覆盖到的格（与整格布尔语义一致，不做像素级推出）；
    /// 角色移动按轴分离（先 x 后 y）调用本函数即可得到「贴墙滑动」手感。
    pub fn aabb_blocked(&self, cx: f32, cy: f32, hw: f32, hh: f32) -> bool {
        let x0 = ((cx - hw) / self.cell).floor() as i32;
        let x1 = ((cx + hw) / self.cell).floor() as i32;
        // 世界 y 越大越靠图顶：AABB 的上边（cy+hh）对应更小的行号。
        let y0 = self.row_of(cy + hh);
        let y1 = self.row_of(cy - hh);
        for gy in y0..=y1 {
            for gx in x0..=x1 {
                if self.solid_cell(gx, gy) {
                    return true;
                }
            }
        }
        false
    }
}

fn num_field(json: &str, key: &str) -> Option<f32> {
    let pat = format!("\"{key}\"");
    let i = json.find(&pat)? + pat.len();
    let rest = json[i..].trim_start();
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+' || c == 'e' || c == 'E'))
        .unwrap_or(rest.len());
    rest[..end].trim().parse::<f32>().ok()
}

fn str_field(json: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let i = json.find(&pat)? + pat.len();
    let rest = &json[i..];
    let start = rest.find('"')? + 1;
    let rest2 = &rest[start..];
    let end = rest2.find('"')?;
    Some(rest2[..end].to_string())
}

/// 元数据 + 掩码的默认相对路径（项目根下）。
pub const GRID_JSON_REL: &str = "assets/world/collision.json";
pub const GRID_BIN_REL: &str = "assets/world/collision.bin";

/// 从项目根载入（缺任一个文件 → `Ok(None)`，不是错误：没有网格就用物理组件）。
pub fn load(root: &Path) -> Result<Option<GridCollision>, String> {
    let jp = root.join(GRID_JSON_REL);
    let bp = root.join(GRID_BIN_REL);
    if !jp.is_file() || !bp.is_file() {
        return Ok(None);
    }
    let json = std::fs::read_to_string(&jp).map_err(|e| format!("读 {}: {e}", jp.display()))?;
    let bytes = std::fs::read(&bp).map_err(|e| format!("读 {}: {e}", bp.display()))?;
    GridCollision::parse(&json, &bytes).map(Some)
}

/// 当前项目根：`BECF_PROJECT_ROOT` 优先，其次 `None`。
pub fn project_root() -> Option<PathBuf> {
    std::env::var_os("BECF_PROJECT_ROOT").map(PathBuf::from)
}

/// 进程内缓存（键 = 项目根字符串 + 两个文件长度），避免每帧读盘。
struct CacheEntry {
    key: String,
    grid: Option<GridCollision>,
}

fn cache() -> &'static Mutex<Option<CacheEntry>> {
    static CACHE: OnceLock<Mutex<Option<CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// 当前项目的网格碰撞（有缓存）。
pub fn load_for_project() -> Option<GridCollision> {
    let root = project_root()?;
    let key = format!(
        "{}|{}|{}",
        root.display(),
        std::fs::metadata(root.join(GRID_JSON_REL)).map(|m| m.len()).unwrap_or(0),
        std::fs::metadata(root.join(GRID_BIN_REL)).map(|m| m.len()).unwrap_or(0),
    );
    let mut guard = match cache().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if let Some(e) = guard.as_ref() {
        if e.key == key {
            return e.grid.clone();
        }
    }
    let grid = load(&root).ok().flatten();
    if let Some(g) = &grid {
        eprintln!(
            "[grid-collision] 载入 {}x{} 格 cell={} 实心={}",
            g.w,
            g.h,
            g.cell,
            g.solid_count()
        );
    }
    *guard = Some(CacheEntry { key, grid: grid.clone() });
    grid
}

/// 脚本侧查询入口：世界坐标 → 是否实心。没有网格时返回 `None`。
pub fn solid_at_world(x: f32, y: f32) -> Option<bool> {
    load_for_project().map(|g| g.solid_at(x, y))
}

/// 清缓存（换项目/重新导入碰撞后用）。
pub fn clear_cache() {
    if let Ok(mut g) = cache().lock() {
        *g = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid() -> GridCollision {
        // 2x2：左上实心、右上通行、左下通行、右下实心；cell=1 → 世界 2x2，y 向上。
        GridCollision::parse(
            r#"{"schema":"becf.gridcollider/v1","w":2,"h":2,"cell":1}"#,
            &[1, 0, 0, 1],
        )
        .unwrap()
    }

    #[test]
    fn parse_rejects_size_mismatch() {
        let err = GridCollision::parse(
            r#"{"schema":"becf.gridcollider/v1","w":2,"h":2,"cell":1}"#,
            &[1, 0, 0],
        )
        .unwrap_err();
        assert!(err.contains("长度"), "{err}");
        let err = GridCollision::parse(
            r#"{"schema":"other/v1","w":2,"h":2,"cell":1}"#,
            &[1, 0, 0, 1],
        )
        .unwrap_err();
        assert!(err.contains("schema"), "{err}");
    }

    #[test]
    fn world_lookup_flips_y_to_top_left_rows() {
        let g = grid();
        // 世界 (0.5, 1.5) = 最左上格 → 实心。
        assert!(g.solid_at(0.5, 1.5));
        // 世界 (1.5, 1.5) = 最右上格 → 通行。
        assert!(!g.solid_at(1.5, 1.5));
        // 世界 (0.5, 0.5) = 最左下格 → 通行。
        assert!(!g.solid_at(0.5, 0.5));
        // 世界 (1.5, 0.5) = 最右下格 → 实心。
        assert!(g.solid_at(1.5, 0.5));
        // 地图外一律实心（不能走出去）。
        assert!(g.solid_at(-0.5, 0.5));
        assert!(g.solid_at(0.5, 2.5));
    }

    #[test]
    fn aabb_blocked_samples_only_covered_cells() {
        let g = grid();
        // 站在右下实心格正中：必撞。
        assert!(g.aabb_blocked(1.5, 0.5, 0.2, 0.2));
        // 站在右上空格正中，半尺寸 0.2：四邻都不实心 → 不撞。
        assert!(!g.aabb_blocked(1.5, 1.5, 0.2, 0.2));
        // 从右上往左挤，AABB 边缘进入左上实心格 → 撞。
        assert!(g.aabb_blocked(1.05, 1.5, 0.2, 0.2));
    }

    /// 像素口径回归（2026-12-14）：`cell` 是**像素/格**，世界像素 = 格数 × cell。
    ///
    /// 以前的实现把 `h*cell - y`（像素）直接当行号，32 像素格的图上
    /// 行号恒 ≥ h → 全图判实心，角色一步都走不动（坠星之子 Play 的实际故障）。
    #[test]
    fn pixel_cells_convert_world_units_to_rows() {
        // 4 列 × 3 行，cell=32 → 像素 128×96，世界单位 4×3；只有第 1 行第 2 列实心。
        let mut solid = vec![0u8; 12];
        solid[1 * 4 + 2] = 1;
        let g = GridCollision::parse(
            r#"{"schema":"becf.gridcollider/v1","w":4,"h":3,"cell":32}"#,
            &solid,
        )
        .unwrap();
        assert_eq!(g.world_size(), (128.0, 96.0));
        assert_eq!(g.world_size_units(), (4.0, 3.0));
        // 像素口径：该格像素中心 = (80, 48)（y 向下 48 → y 向上 96-48）。
        assert!(g.solid_at(80.0, 48.0), "像素口径 ~ 第 1 行第 2 列应实心");
        // 单位口径同一点：世界单位 (2.5, 1.5)。
        assert!(g.solid_at_units(2.5, 1.5), "单位口径第 1 行第 2 列应实心");
        assert!(!g.solid_at_units(2.5, 2.5), "第 0 行应通行");
        assert!(!g.solid_at_units(2.5, 0.5), "第 2 行应通行");
        // 边界：y=0 属最后一行、y=3 属第 0 行，都不该因越界误判。
        assert!(!g.solid_at_units(0.5, 0.0));
        assert!(!g.solid_at_units(0.5, 3.0));
        // AABB 同样按格判定：贴在实心格左边缘外一点不撞，进格就撞。
        assert!(!g.aabb_blocked_units(2.0 - 0.01, 1.5, 0.005, 0.1));
        assert!(g.aabb_blocked_units(2.0 + 0.05, 1.5, 0.1, 0.1));
    }
}