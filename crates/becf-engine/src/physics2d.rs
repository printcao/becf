//! 2D 物理最小集：AABB 几何 + 分轴求解 + 刚体类型/层/摩擦/弹性 + 接触事件。
//!
//! 与 3D 的 [`crate::physics_runtime`] / [`crate::physics_integrator`] 完全独立：
//! 这里只做 XY 平面的重力、阻尼、分轴移动与 AABB 推出，不碰渲染、不碰旋转。
//!
//! 坐标系：XY 平面、Y 向上，重力方向 `-Y`（与 2D 精灵一致）。
//!
//! 分流规则（[`crate::entity::BodyType2D`]）：
//! * `Static`：不积分、不被推动；有刚体也算固体（便于脚本开关成"不可推动"）；
//! * `Kinematic`：不加重力，只按 `velocity_x/y` 移动，撞静态固体停住，**推动态体
//!   但不被动态体反推**（移动平台）；
//! * `Dynamic`：全积分（重力 + 阻尼 + 摩擦 + 弹性），可被 kinematic 与其他
//!   dynamic 推开，也推开它们（动态-动态按质量比各退一半）。
//!
//! 高速穿透：每帧按"最快体位移 / 最薄碰撞体厚度"自适应追加子步（上限
//! [`MAX_SUBSTEPS_PER_FRAME`]），32px 薄墙 + 1200 px/s 子弹在 1/60 帧不穿透。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::entity::{BodyType2D, Collider2DComp, Collider2DShape, Entity, EntityId, EntityWorld, Rigidbody2DComp};
use crate::tilemap2d::{self, MAX_TILE_COLLIDERS};

/// 重力加速度（m/s²，向下为负）。
pub const GRAVITY: f32 = 9.81;
/// 固定物理子步长（秒）。
pub const FIXED_DT: f32 = 1.0 / 60.0;
/// 单帧 dt 上限：超过则截断，避免卡顿后大步穿透。
pub const MAX_DT: f32 = 0.1;
/// 层数（0..=7）。矩阵是 8×8 位表。
pub const LAYER_COUNT: usize = 8;
/// 默认层掩码：全部 8 层都碰。
pub const DEFAULT_MASK: u8 = 0xFF;
/// 单帧自适应子步上限（防卡顿时子步爆炸）。
pub const MAX_SUBSTEPS_PER_FRAME: u32 = 16;
/// 法向反弹阈值：|v·n| 低于它不反弹（否则落地会抖）。
pub const BOUNCE_THRESHOLD: f32 = 0.5;
/// 旋转判定阈值（弧度）：`|yaw| <= YAW_EPS` 时视为轴对齐，走原 AABB 快路径，
/// 保证老场景（默认 yaw=0、lock_rotation=true）逐字节不变。
pub const YAW_EPS: f32 = 1e-4;
/// 位置修正（Baumgarte）比例：每子步把穿透深度的该比例补回，避免硬推抖动。
pub const POSITION_PERCENT: f32 = 0.8;
/// 位置修正容差（米）：小于该穿透深度不修正，避免静止接触抖动。
pub const POSITION_SLOP: f32 = 0.001;

/// 场景级 2D 物理设置：层碰撞矩阵。随 `.bscene` 存一行 `phys2d matrix=…`。
///
/// `matrix[i]` 的 bit j = 层 i 与层 j 允许碰撞。默认全开（`0xFF`），
/// 因此新加字段对老场景**零行为变化**。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Physics2DWorld {
    pub matrix: [u8; LAYER_COUNT],
}

impl Default for Physics2DWorld {
    fn default() -> Self {
        Self {
            matrix: [DEFAULT_MASK; LAYER_COUNT],
        }
    }
}

impl Physics2DWorld {
    /// 层 `a` 与层 `b` 是否允许碰撞（对称读：两边任一关掉即不许）。
    pub fn allows(&self, a: u8, b: u8) -> bool {
        let ai = (a as usize).min(LAYER_COUNT - 1);
        let bi = (b as usize).min(LAYER_COUNT - 1);
        (self.matrix[ai] & (1u8 << bi)) != 0 && (self.matrix[bi] & (1u8 << ai)) != 0
    }

    /// 关掉层 `a` 与层 `b` 的双向碰撞。
    pub fn forbid(&mut self, a: u8, b: u8) {
        let ai = (a as usize).min(LAYER_COUNT - 1);
        let bi = (b as usize).min(LAYER_COUNT - 1);
        self.matrix[ai] &= !(1u8 << bi);
        self.matrix[bi] &= !(1u8 << ai);
    }

    /// 打开层 `a` 与层 `b` 的双向碰撞。
    pub fn permit(&mut self, a: u8, b: u8) {
        let ai = (a as usize).min(LAYER_COUNT - 1);
        let bi = (b as usize).min(LAYER_COUNT - 1);
        self.matrix[ai] |= 1u8 << bi;
        self.matrix[bi] |= 1u8 << ai;
    }

    /// `.bscene` 单行：`phys2d matrix=ffffffffffffffff`（16 个 hex 字符，按层序）。
    pub fn to_scene_line(&self) -> String {
        let mut s = String::from("phys2d matrix=");
        for (i, m) in self.matrix.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("{m:02x}"));
        }
        s
    }

    /// 解析 `phys2d matrix=…` 行；缺字段时保留默认。
    pub fn from_scene_line(line: &str) -> Result<Self, String> {
        let mut out = Self::default();
        let rest = line.trim().strip_prefix("phys2d").unwrap_or(line).trim();
        for kv in rest.split_whitespace() {
            let Some((k, v)) = kv.split_once('=') else {
                continue;
            };
            if k != "matrix" {
                continue;
            }
            let parts: Vec<&str> = v.split(',').collect();
            if parts.len() != LAYER_COUNT {
                return Err(format!(
                    "phys2d matrix 需要 {LAYER_COUNT} 项，实际 {}",
                    parts.len()
                ));
            }
            for (i, p) in parts.iter().enumerate() {
                out.matrix[i] = u8::from_str_radix(p, 16)
                    .map_err(|_| format!("phys2d matrix 第 {i} 项不是十六进制：{p}"))?;
            }
        }
        Ok(out)
    }
}

/// 层/掩码/场景矩阵三者同时放行才算可碰撞。
pub fn layers_allow(
    a_layer: u8,
    a_mask: u8,
    b_layer: u8,
    b_mask: u8,
    world: &Physics2DWorld,
) -> bool {
    let ai = (a_layer as usize).min(LAYER_COUNT - 1);
    let bi = (b_layer as usize).min(LAYER_COUNT - 1);
    (a_mask & (1u8 << bi)) != 0 && (b_mask & (1u8 << ai)) != 0 && world.allows(ai as u8, bi as u8)
}

/// 世界空间轴对齐包围盒（中心 + 半尺寸）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb2 {
    pub cx: f32,
    pub cy: f32,
    pub hx: f32,
    pub hy: f32,
}

impl Aabb2 {
    /// 由中心与全尺寸构造（半尺寸 = size/2）。
    pub fn from_center_size(cx: f32, cy: f32, size_x: f32, size_y: f32) -> Self {
        Self {
            cx,
            cy,
            hx: size_x * 0.5,
            hy: size_y * 0.5,
        }
    }

    /// 两盒是否重叠。**边相接（恰好接触）不算重叠**：使用严格不等式。
    pub fn overlaps(&self, o: &Aabb2) -> bool {
        self.cx - self.hx < o.cx + o.hx
            && self.cx + self.hx > o.cx - o.hx
            && self.cy - self.hy < o.cy + o.hy
            && self.cy + self.hy > o.cy - o.hy
    }

    /// 最小平移向量（把 `self` 推出 `o`）：返回 `(mtv_x, mtv_y)`。
    ///
    /// 两轴都取"最近一侧"的深度；绝对值小的那个轴就是分离轴。
    pub fn mtv(&self, o: &Aabb2) -> (f32, f32) {
        let dx = self.cx - o.cx;
        let dy = self.cy - o.cy;
        let px = (self.hx + o.hx) - dx.abs();
        let py = (self.hy + o.hy) - dy.abs();
        if px <= 0.0 || py <= 0.0 {
            return (0.0, 0.0);
        }
        if px < py {
            (if dx >= 0.0 { px } else { -px }, 0.0)
        } else {
            (0.0, if dy >= 0.0 { py } else { -py })
        }
    }
}

/// 2D 碰撞几何（世界空间）：轴对齐/旋转盒（OBB）或圆。
///
/// 这是求解器与查询共用的"物理矩阵"几何：中心 = `Transform.pos + R(yaw)·offset`，
/// 盒半尺寸 = `size/2`，圆半径 = `max(size_x,size_y)/2`。`angle` 为 `Transform.yaw`
/// （弧度，逆时针为正）。老场景 `yaw=0` 且为 Aabb 时，它与 [`Aabb2`] 完全等价。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderGeom {
    pub cx: f32,
    pub cy: f32,
    /// 盒半宽/半高；圆时两者都等于半径。
    pub hx: f32,
    pub hy: f32,
    /// 盒旋转角（= yaw）；圆不使用。
    pub angle: f32,
    pub circle: bool,
}

/// 一次接触的窄相结果。`nx,ny` 为单位法向，**由 `other` 指向 `self`**
/// （即 `self` 应沿 `+n` 被推出）；`depth` 为穿透深度；`px,py` 为接触点世界坐标。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Contact {
    pub nx: f32,
    pub ny: f32,
    pub depth: f32,
    pub px: f32,
    pub py: f32,
}

impl ColliderGeom {
    /// 由实体 Transform + 碰撞体构造世界几何（offset 随 yaw 旋转）。
    pub fn from_collider(px: f32, py: f32, yaw: f32, c: &Collider2DComp) -> Self {
        let (cos, sin) = (yaw.cos(), yaw.sin());
        let ox = c.offset_x * cos - c.offset_y * sin;
        let oy = c.offset_x * sin + c.offset_y * cos;
        if c.shape == Collider2DShape::Circle {
            let r = c.size_x.max(c.size_y) * 0.5;
            Self {
                cx: px + ox,
                cy: py + oy,
                hx: r,
                hy: r,
                angle: yaw,
                circle: true,
            }
        } else {
            Self {
                cx: px + ox,
                cy: py + oy,
                hx: c.size_x * 0.5,
                hy: c.size_y * 0.5,
                angle: yaw,
                circle: false,
            }
        }
    }

    /// 实体第一个启用碰撞体的世界几何；无则 `None`。
    pub fn from_entity(e: &Entity) -> Option<Self> {
        let c = first_enabled_collider(e)?;
        Some(Self::from_collider(
            e.transform.pos[0],
            e.transform.pos[1],
            e.transform.yaw,
            c,
        ))
    }

    /// 世界轴对齐包围盒（旋转盒取旋转后的外接 AABB；圆取外接方）。
    pub fn bounds(&self) -> Aabb2 {
        if self.circle {
            return Aabb2 {
                cx: self.cx,
                cy: self.cy,
                hx: self.hx,
                hy: self.hy,
            };
        }
        let (c, s) = (self.angle.cos(), self.angle.sin());
        Aabb2 {
            cx: self.cx,
            cy: self.cy,
            hx: self.hx * c.abs() + self.hy * s.abs(),
            hy: self.hx * s.abs() + self.hy * c.abs(),
        }
    }

    /// 两几何是否严格重叠（边相接不算）。
    pub fn overlaps(&self, other: &Self) -> bool {
        self.contact(other).is_some()
    }

    /// 窄相接触：返回 `other → self` 的法向、穿透深度与接触点；不重叠为 `None`。
    pub fn contact(&self, other: &Self) -> Option<Contact> {
        match (self.circle, other.circle) {
            (false, false) => self.contact_box_box(other),
            (true, false) => self.contact_circle_box(other),
            (false, true) => other.contact_circle_box(self).map(|mut ct| {
                // 反向：法向改为 self → other。
                ct.nx = -ct.nx;
                ct.ny = -ct.ny;
                ct
            }),
            (true, true) => self.contact_circle_circle(other),
        }
    }

    /// 圆（self）vs 盒（other）：最近点法；法向由盒指向圆。
    fn contact_circle_box(&self, b: &Self) -> Option<Contact> {
        debug_assert!(self.circle && !b.circle);
        let (ca, sa) = (b.angle.cos(), b.angle.sin());
        let dx = self.cx - b.cx;
        let dy = self.cy - b.cy;
        // 圆心变换到盒局部坐标。
        let lx = dx * ca + dy * sa;
        let ly = -dx * sa + dy * ca;
        let qx = lx.clamp(-b.hx, b.hx);
        let qy = ly.clamp(-b.hy, b.hy);
        // 盒上最近点（世界）。
        let wx = b.cx + qx * ca - qy * sa;
        let wy = b.cy + qx * sa + qy * ca;
        let ddx = self.cx - wx;
        let ddy = self.cy - wy;
        let dist2 = ddx * ddx + ddy * ddy;
        let r = self.hx;
        if dist2 > r * r {
            return None;
        }
        if dist2 > 1e-12 {
            let dist = dist2.sqrt();
            return Some(Contact {
                nx: ddx / dist,
                ny: ddy / dist,
                depth: r - dist,
                px: wx,
                py: wy,
            });
        }
        // 圆心在盒内部：沿局部最小穿透轴推出。
        let px = b.hx - lx.abs();
        let py = b.hy - ly.abs();
        let (lnx, lny, depth, fx, fy) = if px < py {
            let sx = if lx >= 0.0 { 1.0 } else { -1.0 };
            (sx, 0.0, r + px, b.hx * sx, qy)
        } else {
            let sy = if ly >= 0.0 { 1.0 } else { -1.0 };
            (0.0, sy, r + py, qx, b.hy * sy)
        };
        let nx = lnx * ca - lny * sa;
        let ny = lnx * sa + lny * ca;
        let pxw = b.cx + fx * ca - fy * sa;
        let pyw = b.cy + fx * sa + fy * ca;
        Some(Contact {
            nx,
            ny,
            depth,
            px: pxw,
            py: pyw,
        })
    }

    /// 圆 vs 圆：法向由 other 指向 self。
    fn contact_circle_circle(&self, o: &Self) -> Option<Contact> {
        debug_assert!(self.circle && o.circle);
        let dx = self.cx - o.cx;
        let dy = self.cy - o.cy;
        let rs = self.hx + o.hx;
        let dist2 = dx * dx + dy * dy;
        if dist2 >= rs * rs {
            return None;
        }
        let (nx, ny) = if dist2 > 1e-12 {
            let d = dist2.sqrt();
            (dx / d, dy / d)
        } else {
            (1.0, 0.0)
        };
        let depth = rs - dist2.sqrt();
        // 接触点取 other 表面朝向 self 的点。
        let px = o.cx + nx * o.hx;
        let py = o.cy + ny * o.hx;
        Some(Contact {
            nx,
            ny,
            depth,
            px,
            py,
        })
    }

    /// 盒 vs 盒：SAT（4 条分离轴），最小穿透轴为 MTV；接触点取 self 朝向 other
    /// 的面中心，并把 other 中心沿切面投影 clamp，得到带切向偏移的接触点。
    fn contact_box_box(&self, o: &Self) -> Option<Contact> {
        debug_assert!(!self.circle && !o.circle);
        let (ca, sa) = (self.angle.cos(), self.angle.sin());
        let (cb, sb) = (o.angle.cos(), o.angle.sin());
        let axes = [(ca, sa), (-sa, ca), (cb, sb), (-sb, cb)];
        let mut best_depth = f32::INFINITY;
        let mut best_n = (0.0f32, 0.0f32);
        for (ux, uy) in axes {
            let ra = self.hx * (ux * ca + uy * sa).abs()
                + self.hy * (-ux * sa + uy * ca).abs();
            let rb = o.hx * (ux * cb + uy * sb).abs()
                + o.hy * (-ux * sb + uy * cb).abs();
            let d = (self.cx - o.cx) * ux + (self.cy - o.cy) * uy;
            let overlap = ra + rb - d.abs();
            if overlap <= 0.0 {
                return None;
            }
            if overlap < best_depth {
                best_depth = overlap;
                let sign = if d >= 0.0 { 1.0 } else { -1.0 };
                best_n = (ux * sign, uy * sign);
            }
        }
        let (nx, ny) = best_n;
        // self 朝向 other 的面是 -n 面；切面 t=(-ny,nx)。
        let tx = -ny;
        let ty = nx;
        let ra_n = self.hx * (nx * ca + ny * sa).abs()
            + self.hy * (-nx * sa + ny * ca).abs();
        let at = self.hx * (tx * ca + ty * sa).abs()
            + self.hy * (-tx * sa + ty * ca).abs();
        let tb = ((o.cx - self.cx) * tx + (o.cy - self.cy) * ty).clamp(-at, at);
        let px = self.cx - nx * ra_n + tx * tb;
        let py = self.cy - ny * ra_n + ty * tb;
        Some(Contact {
            nx,
            ny,
            depth: best_depth,
            px,
            py,
        })
    }

    /// 射线（方向已归一化）与本几何求交，返回 `(t, nx, ny)`；法线指向射线来向。
    pub fn ray(&self, ox: f32, oy: f32, dx: f32, dy: f32, max: f32) -> Option<(f32, f32, f32)> {
        if self.circle {
            return ray_circle(ox, oy, dx, dy, self.cx, self.cy, self.hx, max);
        }
        let (ca, sa) = (self.angle.cos(), self.angle.sin());
        let rx = ox - self.cx;
        let ry = oy - self.cy;
        // 变换到盒局部空间（逆旋转）。
        let lox = rx * ca + ry * sa;
        let loy = -rx * sa + ry * ca;
        let ldx = dx * ca + dy * sa;
        let ldy = -dx * sa + dy * ca;
        let local = Aabb2 {
            cx: 0.0,
            cy: 0.0,
            hx: self.hx,
            hy: self.hy,
        };
        let (t, lnx, lny) = ray_aabb(lox, loy, ldx, ldy, &local, max)?;
        // 法线旋回世界空间。
        let nx = lnx * ca - lny * sa;
        let ny = lnx * sa + lny * ca;
        Some((t, nx, ny))
    }
}

/// 把世界中心 + 旋转角 + 碰撞体偏移反解为 Transform.pos。
fn pos_from_center(cx: f32, cy: f32, yaw: f32, offset_x: f32, offset_y: f32) -> (f32, f32) {
    let (c, s) = (yaw.cos(), yaw.sin());
    (
        cx - (offset_x * c - offset_y * s),
        cy - (offset_x * s + offset_y * c),
    )
}

/// 取实体第一个**启用的 aabb** 碰撞体。
fn first_collider(e: &Entity) -> Option<&Collider2DComp> {
    e.colliders2d
        .iter()
        .find(|c| c.enabled && c.shape == Collider2DShape::Aabb)
}

/// 取实体第一个**启用的任意形状**碰撞体（aabb 或 circle）。
fn first_enabled_collider(e: &Entity) -> Option<&Collider2DComp> {
    e.colliders2d.iter().find(|c| c.enabled)
}

/// 取实体第一个**启用的 aabb** 碰撞体的世界 AABB。
///
/// - 没有 `Collider2D`、全部禁用、或形状为 `circle`（circle 只参与射线/重叠
///   查询，不参与分轴推出）时返回 `None`；
/// - 中心 = `transform.pos[0..2] + (offset_x, offset_y)`；
/// - `size_x/size_y` 是全尺寸，这里取半。
pub fn from_entity(e: &Entity) -> Option<Aabb2> {
    first_aabb(e).map(|(a, _)| a)
}

/// 同 [`from_entity`]，额外返回该碰撞体是否为触发器。
fn first_aabb(e: &Entity) -> Option<(Aabb2, bool)> {
    let c = first_collider(e)?;
    let aabb = Aabb2::from_center_size(
        e.transform.pos[0] + c.offset_x,
        e.transform.pos[1] + c.offset_y,
        c.size_x,
        c.size_y,
    );
    Some((aabb, c.is_trigger))
}

/// 实体的有效刚体（第一个启用的）；无则 `None`。
fn body_of(e: &Entity) -> Option<&Rigidbody2DComp> {
    e.bodies2d.iter().find(|b| b.enabled)
}

/// 盒体绕 Z 轴（平面法线）的转动惯量：`I = m*(w²+h²)/12`。
///
/// `w/h` 为全尺寸；质量下限 1e-6 与线性求解保持一致，避免除零。
pub fn inertia_box(mass: f32, width: f32, height: f32) -> f32 {
    let m = mass.max(1e-6);
    m * (width * width + height * height) / 12.0
}

/// 圆盘绕 Z 轴的转动惯量：`I = m*r²/2`。
pub fn inertia_circle(mass: f32, radius: f32) -> f32 {
    let m = mass.max(1e-6);
    m * radius * radius / 2.0
}

/// 刚体的转动惯量（按第一个启用碰撞体形状）；无碰撞体时返回 0（不响应角冲量，
/// 但角速度积分仍可进行）。
fn inertia_of(e: &Entity, mass: f32) -> f32 {
    let Some(c) = first_enabled_collider(e) else {
        return 0.0;
    };
    match c.shape {
        Collider2DShape::Circle => {
            inertia_circle(mass, c.size_x.max(c.size_y) * 0.5)
        }
        Collider2DShape::Aabb => inertia_box(mass, c.size_x, c.size_y),
    }
}

/// 实体是否被求解器当作"会动的体"（kinematic 或 dynamic，排除 static）。
fn is_mover(e: &Entity) -> Option<BodyType2D> {
    let b = body_of(e)?;
    match b.body_type {
        BodyType2D::Static => None,
        t => Some(t),
    }
}

/// 按实体 id 取世界 AABB（脚本/op 复用）。
pub fn aabb_of(world: &EntityWorld, id: EntityId) -> Option<Aabb2> {
    world.get(id).and_then(from_entity)
}

/// 两个实体的 AABB 是否重叠（任一缺失 AABB 则 false）。
pub fn overlap_query(world: &EntityWorld, a: EntityId, b: EntityId) -> bool {
    match (aabb_of(world, a), aabb_of(world, b)) {
        (Some(aa), Some(bb)) => aa.overlaps(&bb),
        _ => false,
    }
}

/// 射线命中结果（脚本 `raycast2d` 与编辑器可视化共用）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayHit2D {
    /// 命中的实体。
    pub entity: EntityId,
    /// 命中点世界坐标。
    pub x: f32,
    pub y: f32,
    /// 命中面法线（单位向量，指向射线来向）。
    pub nx: f32,
    pub ny: f32,
    /// 命中距离（0..=max_dist）。
    pub t: f32,
    /// 命中体所在层。
    pub layer: u8,
}

/// 一次 [`step_world`] 的统计（日志与断言用）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StepStats {
    /// 实际推进的子步数（自适应，可能 > `dt/FIXED_DT`）。
    pub steps: u32,
    /// 启用的动态体数（含无碰撞体的体）。
    pub bodies: usize,
    /// 运动学体数。
    pub kinematics: usize,
    /// 无启用刚体（或 `static`）的固体碰撞体实体数（不含触发器）。
    pub statics: usize,
    /// X 轴推出的子步-实体次数。
    pub resolved_x: u32,
    /// Y 轴推出的子步-实体次数。
    pub resolved_y: u32,
    /// 本帧动态体与触发器的重叠对 `(dynamic_id, trigger_id)`（跨子步去重）。
    pub overlaps: Vec<(EntityId, EntityId)>,
    /// 本帧固体接触对（跨子步去重，`a` 为被求解体）。
    pub contacts: Vec<(EntityId, EntityId)>,
    /// 本帧并入静态集合的瓦片 AABB 总数（所有启用 Tilemap 的非空格；截断后）。
    pub tile_aabbs: usize,
    /// 本帧动态-动态对解算次数（诊断用）。
    pub pair_resolves: u32,
}

impl StepStats {
    /// 触发重叠对数（[`StepStats::overlaps`] 的长度）。
    pub fn overlap_count(&self) -> usize {
        self.overlaps.len()
    }

    /// 固体接触对数。
    pub fn contact_count(&self) -> usize {
        self.contacts.len()
    }
}

/// 一次帧步进内的进入/停留/离开事件（按子步时间顺序聚合）。
///
/// 事件对为 `(被求解体 id, 对方 id)`。`entered`/`exited` 只含各自方向的转移；
/// 同一帧内先进入后离开时，两个 Vec 都会出现该对，完整交错顺序见
/// [`TriggerEvents::transitions`]。`stayed` 是**帧级**停留（同一对上一帧与
/// 本帧都接触），避免每子步刷一遍。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TriggerEvents {
    /// 本帧新进入触发区的重叠对（同一对在一帧内多次进出会重复出现）。
    pub entered: Vec<(EntityId, EntityId)>,
    /// 本帧离开触发区的重叠对。
    pub exited: Vec<(EntityId, EntityId)>,
    /// 本帧持续停留的触发对（帧级一次）。
    pub stayed: Vec<(EntityId, EntityId)>,
    /// 按发生时间排序的完整转移流（enter/exit 交错；同一帧内进出顺序以此为准）。
    pub transitions: Vec<TriggerTransition>,
    /// 本帧新发生的**固体接触**（非 trigger），带接触面法线。
    pub contact_entered: Vec<ContactEdge>,
    /// 本帧结束的固体接触。
    pub contact_exited: Vec<ContactEdge>,
    /// 本帧持续停留的固体接触（帧级一次）。
    pub contact_stayed: Vec<ContactEdge>,
    /// 固体接触的完整转移流（enter/exit 交错）。
    pub contact_transitions: Vec<ContactTransition>,
}

impl TriggerEvents {
    /// 没有任何进入/离开/停留事件（固体接触也不计）。
    pub fn is_empty(&self) -> bool {
        self.entered.is_empty() && self.exited.is_empty() && self.stayed.is_empty()
    }

    /// 是否有任何固体接触事件。
    pub fn has_contacts(&self) -> bool {
        !self.contact_entered.is_empty()
            || !self.contact_exited.is_empty()
            || !self.contact_stayed.is_empty()
    }
}

/// 单次触发转移（进入/停留/离开）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TriggerTransition {
    pub kind: TriggerEventKind,
    pub pair: (EntityId, EntityId),
}

/// 触发转移方向。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerEventKind {
    Enter,
    Stay,
    Exit,
}

/// 一条固体接触边（带法线，法线由 `b` 指向 `a`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactEdge {
    pub kind: TriggerEventKind,
    pub a: EntityId,
    pub b: EntityId,
    pub nx: f32,
    pub ny: f32,
}

/// 固体接触的转移记录。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactTransition {
    pub edge: ContactEdge,
}

/// 跨帧/跨子步保留的 2D 物理运行期状态。
///
/// **不挂在 [`Entity`] 上、不写 `.bscene`**：它只是求解器的接触边沿记忆，
/// 由宿主（`LevelGame` / 无头回放循环 / 编辑器可选步进）持有并在每帧传入
/// [`step_world_tracked`]。场景切换时宿主应新建一个状态（或调用
/// [`Physics2DState::clear`]），避免旧场景的重叠对产生虚假 exit。
#[derive(Clone, Debug, Default)]
pub struct Physics2DState {
    /// 上一子步仍处于重叠状态的触发对 `(dynamic_id, trigger_id)`。
    /// 用 `BTreeSet` 保证确定性遍历与去重。
    pub last: BTreeSet<(EntityId, EntityId)>,
    /// 上一子步仍接触的固体对 `(a, b)`。
    pub last_contacts: BTreeSet<(EntityId, EntityId)>,
    /// 上一帧结束时的触发对（帧级 Stay 判定）。
    pub frame_last: BTreeSet<(EntityId, EntityId)>,
    /// 上一帧结束时的固体接触对（帧级 Stay 判定）。
    pub frame_last_contacts: BTreeSet<(EntityId, EntityId)>,
    /// 固体接触的最近法线（exit 事件复用）。
    pub normals: BTreeMap<(EntityId, EntityId), (f32, f32)>,
}

impl Physics2DState {
    /// 清空接触记忆（切场景/重置时调用）。
    pub fn clear(&mut self) {
        self.last.clear();
        self.last_contacts.clear();
        self.frame_last.clear();
        self.frame_last_contacts.clear();
        self.normals.clear();
    }
}

/// 推进整个世界的 2D 物理（不保留跨帧触发边沿状态；事件被丢弃）。
///
/// 宿主需要进入/离开事件时改用 [`step_world_tracked`] 并持有 [`Physics2DState`]。
///
/// `dt` 截断到 ≤ [`MAX_DT`]，并按"最快位移 / 最薄碰撞体"自适应切子步。每个子步：
/// 1. kinematic 先按脚本速度移动并对静态固体推出；
/// 2. dynamic 走重力（`gravity_scale != 0`）+ 线性阻尼，再分轴移动/推出，
///    落地按 `restitution` 反弹、接触面按 `friction` 削减切向速度；
/// 3. 动态-动态按最小平移向量各退一半（带质量比与弹性）；
/// 4. 触发器不参与推出，只记录重叠对；固体接触记录带法线的边。
pub fn step_world(world: &mut EntityWorld, dt: f32) -> StepStats {
    step_world_tracked(world, dt, &mut Physics2DState::default()).0
}

/// 同 [`step_world`]，但把跨子步/跨帧的接触边沿写入 `state`，
/// 并返回本帧的 [`TriggerEvents`]（进入/停留/离开 + 固体接触）。
pub fn step_world_tracked(
    world: &mut EntityWorld,
    dt: f32,
    state: &mut Physics2DState,
) -> (StepStats, TriggerEvents) {
    let dt = dt.clamp(0.0, MAX_DT);
    let mut stats = StepStats {
        bodies: world
            .entities
            .iter()
            .filter(|e| matches!(is_mover(e), Some(BodyType2D::Dynamic)))
            .count(),
        kinematics: world
            .entities
            .iter()
            .filter(|e| matches!(is_mover(e), Some(BodyType2D::Kinematic)))
            .count(),
        statics: world
            .entities
            .iter()
            .filter(|e| {
                is_mover(e).is_none()
                    && first_enabled_collider(e).is_some_and(|c| !c.is_trigger)
            })
            .count(),
        ..StepStats::default()
    };

    // 每帧收集一次瓦片静态 AABB（瓦片数量小，允许每帧重建）。
    // 动态/运动学体上的 Tilemap 不做静态障碍（否则会与该体自身的碰撞体自撞）。
    let mut tile_solids: Vec<Aabb2> = Vec::new();
    for e in &world.entities {
        if is_mover(e).is_some() || !e.tilemaps.iter().any(|t| t.enabled) {
            continue;
        }
        let (aabbs, truncated) = tilemap2d::tile_aabbs_with_limit(e, MAX_TILE_COLLIDERS);
        if truncated {
            tile_truncated_log(e, aabbs.len());
        }
        tile_solids.extend(aabbs);
    }
    stats.tile_aabbs = tile_solids.len();

    let mut events = TriggerEvents::default();

    // 自适应子步：既要满足固定步长上限，也要保证"最快体单步位移 < 最薄厚度一半"。
    let n_fixed = ((dt / FIXED_DT).ceil() as u32).max(1);
    let n_sweep = sweep_substeps(world, dt);
    let n = n_fixed.max(n_sweep).min(MAX_SUBSTEPS_PER_FRAME.max(n_fixed));
    let h = dt / n as f32;

    // CCD（项3 + 动态-动态）：记录全部动态体的帧初中心（动态对相对扫掠需要对方
    // 帧初位置），以及 ccd=true 动态体的帧初变换（静态/运动学扫掠用）。
    let mut dyn_prev: Vec<Option<(f32, f32)>> = vec![None; world.entities.len()];
    let mut ccd_prev: Vec<(EntityId, f32, f32, f32)> = Vec::new();
    for (i, e) in world.entities.iter().enumerate() {
        if is_mover(e) != Some(BodyType2D::Dynamic) {
            continue;
        }
        let xy = (e.transform.pos[0], e.transform.pos[1]);
        dyn_prev[i] = Some(xy);
        if body_of(e).map(|b| b.ccd).unwrap_or(false) {
            ccd_prev.push((e.id, xy.0, xy.1, e.transform.yaw));
        }
    }

    if dt > 0.0 {
        for _ in 0..n {
            substep(world, h, &mut stats, &tile_solids, state, &mut events);
            stats.steps += 1;
        }
    }

    if !ccd_prev.is_empty() {
        let matrix = world.phys2d.clone();
        apply_ccd_frame(world, dt, &ccd_prev, &tile_solids, &matrix);
        // 动态-动态 CCD：双方都开 ccd 的动态对做相对扫掠，TOI 截停 + 冲量响应；
        // 截停成功时补发接触进入边沿（state/events 由本帧统一持有）。
        apply_ccd_dynamic_pairs(
            world,
            dt,
            &dyn_prev,
            &matrix,
            state,
            &mut events,
            &mut stats,
        );
    }

    // 帧级 Stay：上一帧结束接触、本帧结束仍接触，且本帧不是刚 enter 的。
    for pair in state.frame_last.intersection(&state.last) {
        if !events.entered.contains(pair) {
            events.stayed.push(*pair);
        }
    }
    for pair in state.frame_last_contacts.intersection(&state.last_contacts) {
        if events.contact_entered.iter().any(|e| (e.a, e.b) == *pair) {
            continue;
        }
        let (nx, ny) = state.normals.get(pair).copied().unwrap_or((0.0, 0.0));
        events.contact_stayed.push(ContactEdge {
            kind: TriggerEventKind::Stay,
            a: pair.0,
            b: pair.1,
            nx,
            ny,
        });
    }
    state.frame_last = state.last.clone();
    state.frame_last_contacts = state.last_contacts.clone();

    (stats, events)
}

/// 按"最快体本帧位移 ÷ 最薄碰撞体厚度"算需要多少子步（至少 1）。
fn sweep_substeps(world: &EntityWorld, dt: f32) -> u32 {
    let mut max_speed = 0.0f32;
    let mut min_thick = f32::INFINITY;
    for e in &world.entities {
        if is_mover(e).is_none() {
            continue;
        }
        if let Some(b) = body_of(e) {
            max_speed = max_speed.max(b.velocity_x.abs().max(b.velocity_y.abs()));
        }
        for c in e.colliders2d.iter().filter(|c| c.enabled) {
            let t = c.size_x.min(c.size_y);
            if t > 0.0 {
                min_thick = min_thick.min(t);
            }
        }
    }
    if !min_thick.is_finite() || min_thick <= 0.0 || max_speed <= 0.0 {
        return 1;
    }
    let travel = max_speed * dt;
    let need = (travel / (min_thick * 0.5)).ceil();
    if !need.is_finite() || need <= 1.0 {
        return 1;
    }
    (need as u32).clamp(1, MAX_SUBSTEPS_PER_FRAME)
}

/// 瓦片截断告警限频：首次立即打，之后每 60 次（约每秒）最多重复一行，避免刷屏。
static TILE_TRUNC_LOGS: AtomicU64 = AtomicU64::new(0);

fn tile_truncated_log(e: &Entity, kept: usize) {
    let n = TILE_TRUNC_LOGS.fetch_add(1, Ordering::Relaxed);
    if n == 0 || n % 60 == 0 {
        eprintln!(
            "[phys2d] tilemap truncated scene_id={} kept={} limit={}（超出上限的瓦片本帧不参与碰撞；每 60 帧最多重复一次）",
            e.scene_id, kept, MAX_TILE_COLLIDERS
        );
    }
}

/// 一个固体（静态、或运动学体当帧位置）。
#[derive(Clone, Copy)]
struct Solid {
    id: EntityId,
    /// 世界外接 AABB（老轴对齐快路径与宽相用）。
    aabb: Aabb2,
    /// 精确几何（圆 / 旋转 OBB；yaw=0 盒时与 aabb 等价）。
    geom: ColliderGeom,
    layer: u8,
    mask: u8,
    friction: f32,
    restitution: f32,
    /// 由运动学体提供（动态体可以撞它，它不反过来被推）。
    kinematic: bool,
    /// 运动学体当子步速度（静态/瓦片为 0）；用于接触点相对速度。
    vel_x: f32,
    vel_y: f32,
}

/// 一个触发器。
#[derive(Clone, Copy)]
struct TriggerZone {
    id: EntityId,
    aabb: Aabb2,
    geom: ColliderGeom,
    layer: u8,
    mask: u8,
}

/// 单个固定子步。
fn substep(
    world: &mut EntityWorld,
    dt: f32,
    stats: &mut StepStats,
    tile_solids: &[Aabb2],
    state: &mut Physics2DState,
    events: &mut TriggerEvents,
) {
    let matrix = world.phys2d.clone();

    // ── 收集：静态固体 / 触发器 / 体会员 ─────────────────────────────
    let mut static_solids: Vec<Solid> = Vec::new();
    let mut triggers: Vec<TriggerZone> = Vec::new();
    let mut kinematics: Vec<usize> = Vec::new();
    let mut dynamics: Vec<usize> = Vec::new();

    for (idx, e) in world.entities.iter().enumerate() {
        // 第一个启用碰撞体（aabb 或 circle）；没有碰撞体的实体不参与几何收集。
        let Some(c) = first_enabled_collider(e) else {
            continue;
        };
        let Some(geom) = ColliderGeom::from_entity(e) else {
            continue;
        };
        let aabb = geom.bounds();
        match is_mover(e) {
            Some(BodyType2D::Kinematic) => {
                kinematics.push(idx);
                // 运动学体自己的 trigger 也参与重叠查询。
                if c.is_trigger {
                    triggers.push(TriggerZone {
                        id: e.id,
                        aabb,
                        geom,
                        layer: c.layer,
                        mask: c.mask,
                    });
                }
            }
            Some(BodyType2D::Dynamic) => {
                dynamics.push(idx);
                if c.is_trigger {
                    triggers.push(TriggerZone {
                        id: e.id,
                        aabb,
                        geom,
                        layer: c.layer,
                        mask: c.mask,
                    });
                }
            }
            Some(BodyType2D::Static) | None => {
                if c.is_trigger {
                    triggers.push(TriggerZone {
                        id: e.id,
                        aabb,
                        geom,
                        layer: c.layer,
                        mask: c.mask,
                    });
                } else {
                    static_solids.push(Solid {
                        id: e.id,
                        aabb,
                        geom,
                        layer: c.layer,
                        mask: c.mask,
                        friction: c.friction,
                        restitution: c.restitution,
                        kinematic: false,
                        vel_x: 0.0,
                        vel_y: 0.0,
                    });
                }
            }
        }
    }

    let tiles: Vec<Solid> = tile_solids
        .iter()
        .map(|a| Solid {
            // 瓦片没有独立实体 id：用 u64::MAX 表示"瓦片地面"，脚本侧不可定位。
            id: EntityId::from_u64(u64::MAX),
            aabb: *a,
            geom: ColliderGeom {
                cx: a.cx,
                cy: a.cy,
                hx: a.hx,
                hy: a.hy,
                angle: 0.0,
                circle: false,
            },
            layer: 0,
            mask: DEFAULT_MASK,
            friction: 0.5,
            restitution: 0.0,
            kinematic: false,
            vel_x: 0.0,
            vel_y: 0.0,
        })
        .collect();

    let mut current_trig: BTreeSet<(EntityId, EntityId)> = BTreeSet::new();
    let mut current_contacts: BTreeSet<(EntityId, EntityId)> = BTreeSet::new();
    let mut contact_normals: BTreeMap<(EntityId, EntityId), (f32, f32)> = BTreeMap::new();

    // 运动学体自身移动时使用的静态固体集合（静态 + 瓦片）。
    let kinematic_static: Vec<Solid> = static_solids
        .iter()
        .chain(tiles.iter())
        .copied()
        .collect();

    // ── ① 运动学：只按脚本速度移动，撞静态固体停住 ───────────────────
    for idx in &kinematics {
        let (is_complex, layer, mask) = {
            let e = &world.entities[*idx];
            let g = ColliderGeom::from_entity(e);
            let c = first_enabled_collider(e);
            (
                g.map(|g| g.circle || g.angle.abs() > YAW_EPS)
                    .unwrap_or(false),
                c.map(|c| c.layer).unwrap_or(0),
                c.map(|c| c.mask).unwrap_or(DEFAULT_MASK),
            )
        };
        if is_complex {
            move_kinematic_generic(
                world,
                *idx,
                dt,
                layer,
                mask,
                &kinematic_static,
                &matrix,
                stats,
                &mut current_contacts,
                &mut contact_normals,
            );
            continue;
        }
        let Some((mut aabb, offset_x, offset_y, layer, mask, own_friction, own_rest)) =
            mover_geometry(world, *idx)
        else {
            continue;
        };
        let (vx, vy) = {
            let e = &world.entities[*idx];
            let b = body_of(e).unwrap();
            (b.velocity_x, b.velocity_y)
        };
        let (dx, dy) = (vx * dt, vy * dt);
        {
            let e = &mut world.entities[*idx];
            e.transform.pos[0] += dx;
            e.transform.pos[1] += dy;
        }
        aabb.cx += dx;
        aabb.cy += dy;

        // 对静态固体与瓦片分轴推出（运动学不加重力、不被动态体推）。
        let mut stopped_x = false;
        let mut stopped_y = false;
        for s in static_solids.iter().chain(tiles.iter()) {
            if !layers_allow(layer, mask, s.layer, s.mask, &matrix) || !aabb.overlaps(&s.aabb) {
                continue;
            }
            let (mx, my) = aabb.mtv(&s.aabb);
            if mx.abs() > 0.0 || my.abs() > 0.0 {
                aabb.cx += mx;
                aabb.cy += my;
                if mx != 0.0 {
                    stopped_x = true;
                }
                if my != 0.0 {
                    stopped_y = true;
                }
            }
        }
        if stopped_x || stopped_y {
            let e = &mut world.entities[*idx];
            e.transform.pos[0] = aabb.cx - offset_x;
            e.transform.pos[1] = aabb.cy - offset_y;
            if let Some(b) = e.bodies2d.iter_mut().find(|b| b.enabled) {
                if stopped_x {
                    b.velocity_x = 0.0;
                }
                if stopped_y {
                    b.velocity_y = 0.0;
                }
            }
        }
        let _ = (own_friction, own_rest);
    }

    // 运动学体加入动态体的固体集合（单向：推开 dynamic，不被反推）。
    let kinematic_solids: Vec<Solid> = kinematics
        .iter()
        .filter_map(|idx| {
            let e = &world.entities[*idx];
            let geom = ColliderGeom::from_entity(e)?;
            let c = first_enabled_collider(e)?;
            if c.is_trigger {
                return None;
            }
            let (vx, vy) = body_of(e)
                .map(|b| (b.velocity_x, b.velocity_y))
                .unwrap_or((0.0, 0.0));
            Some(Solid {
                id: e.id,
                aabb: geom.bounds(),
                geom,
                layer: c.layer,
                mask: c.mask,
                friction: c.friction,
                restitution: c.restitution,
                kinematic: true,
                vel_x: vx,
                vel_y: vy,
            })
        })
        .collect();

    let solids_for_dynamic: Vec<Solid> = static_solids
        .iter()
        .chain(tiles.iter())
        .chain(kinematic_solids.iter())
        .copied()
        .collect();

    // 本帧是否存在圆/旋转固体：若是，所有动态体都走通用冲量路径，避免圆被当成方盒。
    let solids_complex = solids_for_dynamic
        .iter()
        .any(|s| s.geom.circle || s.geom.angle.abs() > YAW_EPS);

    // ── ② 动态：重力 + 阻尼 + 分轴移动/推出 + 摩擦/弹性 ──────────────
    for idx in &dynamics {
        // 几何从 ColliderGeom 取（圆/旋转盒也能进入求解）；yaw=0 盒的 bounds
        // 与原 from_entity 的 AABB 完全一致，老快路径数值不变。
        let Some(geom0) = ColliderGeom::from_entity(&world.entities[*idx]) else {
            continue;
        };
        let Some(c0) = first_enabled_collider(&world.entities[*idx]) else {
            continue;
        };
        let mut aabb = geom0.bounds();
        let (offset_x, offset_y) = (c0.offset_x, c0.offset_y);
        let (layer, mask, own_friction, own_rest) =
            (c0.layer, c0.mask, c0.friction, c0.restitution);

        let (vx0, vy0, gravity_scale, drag, mass, omega0, lock_rot) = {
            let e = &world.entities[*idx];
            let b = body_of(e).unwrap();
            (
                b.velocity_x,
                b.velocity_y,
                b.gravity_scale,
                b.drag,
                b.mass.max(1e-6),
                b.angular_velocity,
                b.lock_rotation,
            )
        };

        let mut vx = vx0 + 0.0;
        let mut vy = vy0;
        if gravity_scale != 0.0 {
            vy += -GRAVITY * gravity_scale * dt;
        }
        let damp = 1.0 / (1.0 + drag * dt);
        vx *= damp;
        vy *= damp;

        // 角速度积分（项1）：锁定旋转时强制 ω=0 且 yaw 不变（老行为）；
        // 未锁定时按角阻尼积分 yaw（逆时针为正，与 Transform.yaw 同符号）。
        let omega = if lock_rot {
            0.0
        } else {
            omega0 * damp
        };
        if !lock_rot {
            world.entities[*idx].transform.yaw += omega * dt;
        }

        // 圆/旋转体（或本帧存在复杂固体）走通用 OBB/圆冲量求解。
        let body_complex = ColliderGeom::from_entity(&world.entities[*idx])
            .map(|g| g.circle || g.angle.abs() > YAW_EPS)
            .unwrap_or(false);
        if body_complex || solids_complex {
            let inertia = inertia_of(&world.entities[*idx], mass);
            let Some(mv) = move_dynamic_generic(
                world,
                *idx,
                dt,
                vx,
                vy,
                omega,
                layer,
                mask,
                own_friction,
                own_rest,
                mass,
                inertia,
                lock_rot,
                &solids_for_dynamic,
                &matrix,
                stats,
                &mut current_contacts,
                &mut contact_normals,
            ) else {
                continue;
            };
            // 触发器：几何重叠（circle-box / circle-circle / OBB）。
            for t in &triggers {
                if t.id == world.entities[*idx].id {
                    continue;
                }
                if !layers_allow(layer, mask, t.layer, t.mask, &matrix) {
                    continue;
                }
                if mv.geom.overlaps(&t.geom) {
                    let pair = (world.entities[*idx].id, t.id);
                    current_trig.insert(pair);
                    if !stats.overlaps.contains(&pair) {
                        stats.overlaps.push(pair);
                    }
                }
            }
            continue;
        }

        // X 轴
        let dx = vx * dt;
        {
            let e = &mut world.entities[*idx];
            e.transform.pos[0] += dx;
        }
        aabb.cx += dx;
        let mut hit_x = false;
        let mut contact_friction = 0.0f32;
        for s in solids_for_dynamic.iter().filter(|_| dx != 0.0) {
            if !layers_allow(layer, mask, s.layer, s.mask, &matrix) || !aabb.overlaps(&s.aabb) {
                continue;
            }
            // 只有"横向穿透更浅"才归 X 轴；否则交给 Y 轴（否则站在宽地面上会
            // 被当成"横向撞到地面侧壁"直接弹到地面左/右边缘）。
            // `Aabb2::mtv` 只在一个轴上给分量：横向分量为 0 表示"该由 Y 轴处理"。
            let (mx, my) = aabb.mtv(&s.aabb);
            if mx == 0.0 || my != 0.0 {
                continue;
            }
            aabb.cx += mx;
            let nx = mx.signum();
            let e = own_rest.max(s.restitution);
            if vx * nx < 0.0 {
                vx = if vx.abs() >= BOUNCE_THRESHOLD { -vx * e } else { 0.0 };
            }
            contact_friction = contact_friction.max(own_friction.max(s.friction));
            hit_x = true;
            record_contact(
                &mut current_contacts,
                &mut contact_normals,
                world.entities[*idx].id,
                s.id,
                nx,
                0.0,
                stats,
            );
            if s.kinematic {
                // 被运动学平台横向推：把平台速度叠到自身（单向承载）。
                vx += 0.0;
            }
        }
        if hit_x {
            stats.resolved_x += 1;
            // 贴墙时的摩擦（阻止沿墙下滑过快）。
            if contact_friction > 0.0 {
                let dv = contact_friction * GRAVITY * dt;
                vy = if vy > 0.0 {
                    (vy - dv).max(0.0)
                } else {
                    (vy + dv).min(0.0)
                };
            }
            let e = &mut world.entities[*idx];
            e.transform.pos[0] = aabb.cx - offset_x;
        }

        // Y 轴
        let mut hit_y = false;
        let mut landed = false;
        let mut ceiling = false;
        let moving_up = vy > 0.0;
        let dy = vy * dt;
        {
            let e = &mut world.entities[*idx];
            e.transform.pos[1] += dy;
        }
        aabb.cy += dy;
        let mut ground_friction = 0.0f32;
        for s in &solids_for_dynamic {
            if !layers_allow(layer, mask, s.layer, s.mask, &matrix) || !aabb.overlaps(&s.aabb) {
                continue;
            }
            let (mx, my) = aabb.mtv(&s.aabb);
            if my == 0.0 || mx != 0.0 {
                continue;
            }
            aabb.cy += my;
            let ny = my.signum();
            let e = own_rest.max(s.restitution);
            if vy * ny < 0.0 {
                vy = if vy.abs() >= BOUNCE_THRESHOLD { -vy * e } else { 0.0 };
            }
            ground_friction = ground_friction.max(own_friction.max(s.friction));
            hit_y = true;
            if moving_up {
                ceiling = true;
            } else {
                landed = true;
            }
            record_contact(
                &mut current_contacts,
                &mut contact_normals,
                world.entities[*idx].id,
                s.id,
                0.0,
                ny,
                stats,
            );
        }

        // 落地摩擦：切向速度按 μ·g·dt 削减（库仑式，不做符号翻转）。
        if landed && ground_friction > 0.0 {
            let dv = ground_friction * GRAVITY * dt;
            vx = if vx > 0.0 {
                (vx - dv).max(0.0)
            } else {
                (vx + dv).min(0.0)
            };
        }

        {
            let e = &mut world.entities[*idx];
            if hit_y {
                e.transform.pos[1] = aabb.cy - offset_y;
            }
            if let Some(b) = e.bodies2d.iter_mut().find(|b| b.enabled) {
                b.velocity_x = vx;
                b.velocity_y = vy;
                b.angular_velocity = omega;
                b.grounded = landed && !ceiling;
            }
        }
        if landed || ceiling {
            stats.resolved_y += 1;
        }

        // ③ 触发器：不推出，只记录重叠对（跳过自身）。
        // 普通 AABB 触发器沿用原严格 AABB 判定；圆/旋转触发器走精确几何。
        let body_geom = ColliderGeom::from_entity(&world.entities[*idx]);
        for t in &triggers {
            if t.id == world.entities[*idx].id {
                continue;
            }
            if !layers_allow(layer, mask, t.layer, t.mask, &matrix) {
                continue;
            }
            let overlaps = if t.geom.circle || t.geom.angle.abs() > YAW_EPS {
                body_geom
                    .map(|g| g.overlaps(&t.geom))
                    .unwrap_or(false)
            } else {
                aabb.overlaps(&t.aabb)
            };
            if overlaps {
                let pair = (world.entities[*idx].id, t.id);
                current_trig.insert(pair);
                if !stats.overlaps.contains(&pair) {
                    stats.overlaps.push(pair);
                }
            }
        }
    }

    // ── ③ 动态-动态：最小平移向量各退一半（两轮收敛） ────────────────
    for _ in 0..2 {
        resolve_dynamic_pairs(
            world,
            &dynamics,
            &matrix,
            &mut current_contacts,
            &mut contact_normals,
            stats,
        );
    }

    // 动态-动态可能把某个体挤进静态固体：再夹一次（只做位置+法向速度，不重复摩擦）。
    clamp_dynamics_to_solids(world, &dynamics, &solids_for_dynamic, &matrix);

    // ── ④ 边沿差分（触发 + 固体接触） ───────────────────────────────
    for pair in current_trig.difference(&state.last) {
        events.entered.push(*pair);
        events.transitions.push(TriggerTransition {
            kind: TriggerEventKind::Enter,
            pair: *pair,
        });
    }
    for pair in state.last.difference(&current_trig) {
        events.exited.push(*pair);
        events.transitions.push(TriggerTransition {
            kind: TriggerEventKind::Exit,
            pair: *pair,
        });
    }
    state.last = current_trig;

    for pair in current_contacts.difference(&state.last_contacts) {
        let (nx, ny) = contact_normals.get(pair).copied().unwrap_or((0.0, 0.0));
        let edge = ContactEdge {
            kind: TriggerEventKind::Enter,
            a: pair.0,
            b: pair.1,
            nx,
            ny,
        };
        events.contact_entered.push(edge);
        events.contact_transitions.push(ContactTransition { edge });
    }
    for pair in state.last_contacts.difference(&current_contacts) {
        let (nx, ny) = state.normals.get(pair).copied().unwrap_or((0.0, 0.0));
        let edge = ContactEdge {
            kind: TriggerEventKind::Exit,
            a: pair.0,
            b: pair.1,
            nx,
            ny,
        };
        events.contact_exited.push(edge);
        events.contact_transitions.push(ContactTransition { edge });
    }
    state.normals.extend(contact_normals);
    // 只保留本帧仍接触的法线（避免无限增长）。
    state.normals.retain(|k, _| current_contacts.contains(k));
    state.last_contacts = current_contacts;
}

/// 取被求解体（kinematic/dynamic）的 AABB、offset、层、摩擦、弹性。
#[allow(clippy::type_complexity)]
fn mover_geometry(
    world: &EntityWorld,
    idx: usize,
) -> Option<(Aabb2, f32, f32, u8, u8, f32, f32)> {
    let e = &world.entities[idx];
    let aabb = from_entity(e)?;
    let c = first_collider(e)?;
    Some((
        aabb,
        c.offset_x,
        c.offset_y,
        c.layer,
        c.mask,
        c.friction,
        c.restitution,
    ))
}

/// 通用（圆 / 旋转 OBB）动态体子步移动结果。
struct GenericMove {
    geom: ColliderGeom,
    landed: bool,
    ceiling: bool,
    hit_x: bool,
    hit_y: bool,
}

/// 动态体 vs 静态/运动学固体的冲量求解（圆/OBB 窄相 + 角动量项 + Coulomb 摩擦）。
///
/// 仅在体本身是圆/旋转盒，或本帧存在圆/旋转固体时使用；默认 yaw=0 的 AABB 场景
/// 仍走原分轴快路径，保证老测试数值不变。`omega` 为本子步已积分的角速度。
#[allow(clippy::too_many_arguments)]
fn move_dynamic_generic(
    world: &mut EntityWorld,
    idx: usize,
    dt: f32,
    vx: f32,
    vy: f32,
    omega: f32,
    layer: u8,
    mask: u8,
    own_friction: f32,
    own_rest: f32,
    mass: f32,
    inertia: f32,
    lock_rotation: bool,
    solids: &[Solid],
    matrix: &Physics2DWorld,
    stats: &mut StepStats,
    contacts: &mut BTreeSet<(EntityId, EntityId)>,
    normals: &mut BTreeMap<(EntityId, EntityId), (f32, f32)>,
) -> Option<GenericMove> {
    let eid = world.entities[idx].id;
    let yaw = world.entities[idx].transform.yaw;
    let (offset_x, offset_y) = {
        let c = first_enabled_collider(&world.entities[idx])?;
        (c.offset_x, c.offset_y)
    };
    let mut geom = ColliderGeom::from_entity(&world.entities[idx])?;

    let inv_m = 1.0 / mass.max(1e-6);
    // 锁定旋转时角冲量项为 0（与"不产生角速度"一致）。
    let inv_i = if lock_rotation || inertia <= 1e-9 {
        0.0
    } else {
        1.0 / inertia
    };

    // 线性移动（整向量，不再分轴）。
    geom.cx += vx * dt;
    geom.cy += vy * dt;

    let mut vx = vx;
    let mut vy = vy;
    let mut omega = omega;
    let mut landed = false;
    let mut ceiling = false;
    let mut hit_x = false;
    let mut hit_y = false;

    // 多次迭代收敛堆叠/穿透。
    for _ in 0..3 {
        for s in solids {
            if !layers_allow(layer, mask, s.layer, s.mask, matrix) {
                continue;
            }
            let Some(ct) = geom.contact(&s.geom) else {
                continue;
            };

            // 位置修正（固体无限质量，全部由动态体承担）。
            let depth = (ct.depth - POSITION_SLOP).max(0.0);
            let corr = depth * POSITION_PERCENT;
            geom.cx += ct.nx * corr;
            geom.cy += ct.ny * corr;

            // 接触点相对质心的力臂。
            let rx = ct.px - geom.cx;
            let ry = ct.py - geom.cy;
            // 接触点速度：v + ω×r（2D 中 ω×r = (-ω·ry, ω·rx)）。
            let mut rvx = vx - omega * ry - s.vel_x;
            let mut rvy = vy + omega * rx - s.vel_y;
            let vn = rvx * ct.nx + rvy * ct.ny;

            if vn < 0.0 {
                let e = own_rest.max(s.restitution);
                let e_eff = if vn.abs() >= BOUNCE_THRESHOLD { e } else { 0.0 };
                let rn = rx * ct.ny - ry * ct.nx; // r×n
                let denom_n = inv_m + inv_i * rn * rn;
                let jn = -(1.0 + e_eff) * vn / denom_n;

                vx += jn * ct.nx * inv_m;
                vy += jn * ct.ny * inv_m;
                omega += inv_i * rn * jn;

                // Coulomb 切向摩擦：t=(-ny,nx)，冲量钳到 μ·jn。
                let tx = -ct.ny;
                let ty = ct.nx;
                let rt = rx * ty - ry * tx; // r×t
                rvx = vx - omega * ry - s.vel_x;
                rvy = vy + omega * rx - s.vel_y;
                let vt = rvx * tx + rvy * ty;
                let denom_t = inv_m + inv_i * rt * rt;
                let mu = own_friction.max(s.friction);
                let max_jt = mu * jn;
                let jt = (-vt / denom_t).clamp(-max_jt, max_jt);
                vx += jt * tx * inv_m;
                vy += jt * ty * inv_m;
                omega += inv_i * rt * jt;
            }

            if ct.ny > 0.5 {
                landed = true;
            } else if ct.ny < -0.5 {
                ceiling = true;
            }
            if ct.nx.abs() > 0.5 {
                hit_x = true;
            }
            if ct.ny.abs() > 0.5 {
                hit_y = true;
            }
            record_contact(
                contacts,
                normals,
                eid,
                s.id,
                ct.nx,
                ct.ny,
                stats,
            );
        }
    }

    // 写回世界位姿（offset 随 yaw 旋转）与速度。
    let (px, py) = pos_from_center(geom.cx, geom.cy, yaw, offset_x, offset_y);
    let e = &mut world.entities[idx];
    e.transform.pos[0] = px;
    e.transform.pos[1] = py;
    if let Some(b) = e.bodies2d.iter_mut().find(|b| b.enabled) {
        b.velocity_x = vx;
        b.velocity_y = vy;
        b.angular_velocity = omega;
        b.grounded = landed && !ceiling;
    }
    if hit_x {
        stats.resolved_x += 1;
    }
    if landed || ceiling {
        stats.resolved_y += 1;
    }

    Some(GenericMove {
        geom,
        landed,
        ceiling,
        hit_x,
        hit_y,
    })
}

/// 运动学体的通用几何移动：按脚本速度平移，对固体做位置修正并清零法向速度。
fn move_kinematic_generic(
    world: &mut EntityWorld,
    idx: usize,
    dt: f32,
    layer: u8,
    mask: u8,
    solids: &[Solid],
    matrix: &Physics2DWorld,
    stats: &mut StepStats,
    contacts: &mut BTreeSet<(EntityId, EntityId)>,
    normals: &mut BTreeMap<(EntityId, EntityId), (f32, f32)>,
) -> Option<ColliderGeom> {
    let eid = world.entities[idx].id;
    let yaw = world.entities[idx].transform.yaw;
    let (offset_x, offset_y) = {
        let c = first_enabled_collider(&world.entities[idx])?;
        (c.offset_x, c.offset_y)
    };
    let mut geom = ColliderGeom::from_entity(&world.entities[idx])?;
    let (vx, vy) = {
        let b = body_of(&world.entities[idx])?;
        (b.velocity_x, b.velocity_y)
    };
    geom.cx += vx * dt;
    geom.cy += vy * dt;

    let mut stopped_x = false;
    let mut stopped_y = false;
    for _ in 0..2 {
        for s in solids {
            if !layers_allow(layer, mask, s.layer, s.mask, matrix) {
                continue;
            }
            let Some(ct) = geom.contact(&s.geom) else { continue };
            let depth = (ct.depth - POSITION_SLOP).max(0.0);
            geom.cx += ct.nx * depth;
            geom.cy += ct.ny * depth;
            if ct.nx.abs() > 0.5 {
                stopped_x = true;
            }
            if ct.ny.abs() > 0.5 {
                stopped_y = true;
            }
            record_contact(contacts, normals, eid, s.id, ct.nx, ct.ny, stats);
        }
    }

    let (px, py) = pos_from_center(geom.cx, geom.cy, yaw, offset_x, offset_y);
    let e = &mut world.entities[idx];
    e.transform.pos[0] = px;
    e.transform.pos[1] = py;
    if stopped_x || stopped_y {
        if let Some(b) = e.bodies2d.iter_mut().find(|b| b.enabled) {
            if stopped_x {
                b.velocity_x = 0.0;
            }
            if stopped_y {
                b.velocity_y = 0.0;
            }
        }
    }
    Some(geom)
}

/// 动态-动态通用冲量解算（圆/OBB，含双方角动量项与 Coulomb 摩擦）。
#[allow(clippy::too_many_arguments)]
fn resolve_dynamic_pair_generic(
    world: &mut EntityWorld,
    ia: usize,
    ib: usize,
    matrix: &Physics2DWorld,
    contacts: &mut BTreeSet<(EntityId, EntityId)>,
    normals: &mut BTreeMap<(EntityId, EntityId), (f32, f32)>,
    stats: &mut StepStats,
) {
    let (id_a, id_b) = (world.entities[ia].id, world.entities[ib].id);
    let (Some(mut ga), Some(mut gb)) = (
        ColliderGeom::from_entity(&world.entities[ia]),
        ColliderGeom::from_entity(&world.entities[ib]),
    ) else {
        return;
    };
    let (ca, cb) = (
        first_enabled_collider(&world.entities[ia]).copied(),
        first_enabled_collider(&world.entities[ib]).copied(),
    );
    let (Some(ca), Some(cb)) = (ca, cb) else { return };
    if ca.is_trigger || cb.is_trigger {
        return;
    }
    if !layers_allow(ca.layer, ca.mask, cb.layer, cb.mask, matrix) {
        return;
    }
    let Some(ct) = ga.contact(&gb) else { return };

    let (ma, mb) = (
        world.entities[ia].bodies2d[0].mass.max(1e-6),
        world.entities[ib].bodies2d[0].mass.max(1e-6),
    );
    let (inv_ma, inv_mb) = (1.0 / ma, 1.0 / mb);
    let (lock_a, lock_b) = (
        world.entities[ia].bodies2d[0].lock_rotation,
        world.entities[ib].bodies2d[0].lock_rotation,
    );
    let (ia_i, ib_i) = (
        inertia_of(&world.entities[ia], ma),
        inertia_of(&world.entities[ib], mb),
    );
    let inv_ia = if lock_a || ia_i <= 1e-9 { 0.0 } else { 1.0 / ia_i };
    let inv_ib = if lock_b || ib_i <= 1e-9 { 0.0 } else { 1.0 / ib_i };

    // 位置修正（按约化质量权重）。
    let sum_inv = inv_ma + inv_mb;
    let corr = (ct.depth - POSITION_SLOP).max(0.0) * POSITION_PERCENT;
    let wa = inv_ma / sum_inv;
    let wb = inv_mb / sum_inv;
    ga.cx += ct.nx * corr * wa;
    ga.cy += ct.ny * corr * wa;
    gb.cx -= ct.nx * corr * wb;
    gb.cy -= ct.ny * corr * wb;

    // 接触点力臂。
    let rax = ct.px - ga.cx;
    let ray = ct.py - ga.cy;
    let rbx = ct.px - gb.cx;
    let rby = ct.py - gb.cy;

    let (vax, vay, oa) = {
        let b = &world.entities[ia].bodies2d[0];
        (b.velocity_x, b.velocity_y, b.angular_velocity)
    };
    let (vbx, vby, ob) = {
        let b = &world.entities[ib].bodies2d[0];
        (b.velocity_x, b.velocity_y, b.angular_velocity)
    };
    let mut vax = vax;
    let mut vay = vay;
    let mut vbx = vbx;
    let mut vby = vby;
    let mut oa = oa;
    let mut ob = ob;

    // 接触点相对速度。
    let rvx = (vax - oa * ray) - (vbx - ob * rby);
    let rvy = (vay + oa * rax) - (vby + ob * rbx);
    let vn = rvx * ct.nx + rvy * ct.ny;

    if vn < 0.0 {
        let e = ca.restitution.max(cb.restitution);
        let e_eff = if vn.abs() >= BOUNCE_THRESHOLD { e } else { 0.0 };
        let rna = rax * ct.ny - ray * ct.nx;
        let rnb = rbx * ct.ny - rby * ct.nx;
        let denom_n = inv_ma + inv_mb + inv_ia * rna * rna + inv_ib * rnb * rnb;
        let jn = -(1.0 + e_eff) * vn / denom_n;

        vax += jn * ct.nx * inv_ma;
        vay += jn * ct.ny * inv_ma;
        oa += inv_ia * rna * jn;
        vbx -= jn * ct.nx * inv_mb;
        vby -= jn * ct.ny * inv_mb;
        ob -= inv_ib * rnb * jn;

        // Coulomb 摩擦：μ 取几何平均（μ=√(μa·μb)），切向冲量钳到 μ·jn。
        let tx = -ct.ny;
        let ty = ct.nx;
        let rta = rax * ty - ray * tx;
        let rtb = rbx * ty - rby * tx;
        let rvx = (vax - oa * ray) - (vbx - ob * rby);
        let rvy = (vay + oa * rax) - (vby + ob * rbx);
        let vt = rvx * tx + rvy * ty;
        let denom_t = inv_ma + inv_mb + inv_ia * rta * rta + inv_ib * rtb * rtb;
        let mu = (ca.friction * cb.friction).sqrt();
        let max_jt = mu * jn;
        let jt = (-vt / denom_t).clamp(-max_jt, max_jt);

        vax += jt * tx * inv_ma;
        vay += jt * ty * inv_ma;
        oa += inv_ia * rta * jt;
        vbx -= jt * tx * inv_mb;
        vby -= jt * ty * inv_mb;
        ob -= inv_ib * rtb * jt;
    }

    // 写回位置（offset 随各自 yaw 旋转）与速度。
    let write_back = |world: &mut EntityWorld,
                      idx: usize,
                      g: &ColliderGeom,
                      vx: f32,
                      vy: f32,
                      omega: f32| {
        let (ox, oy) = {
            let c = first_enabled_collider(&world.entities[idx]);
            c.map(|c| (c.offset_x, c.offset_y)).unwrap_or((0.0, 0.0))
        };
        let yaw = world.entities[idx].transform.yaw;
        let (px, py) = pos_from_center(g.cx, g.cy, yaw, ox, oy);
        let e = &mut world.entities[idx];
        e.transform.pos[0] = px;
        e.transform.pos[1] = py;
        if let Some(b) = e.bodies2d.iter_mut().find(|b| b.enabled) {
            b.velocity_x = vx;
            b.velocity_y = vy;
            b.angular_velocity = omega;
        }
    };
    write_back(world, ia, &ga, vax, vay, oa);
    write_back(world, ib, &gb, vbx, vby, ob);

    let pair = (id_a, id_b);
    contacts.insert(pair);
    normals.insert(pair, (ct.nx, ct.ny));
    if !stats.contacts.contains(&pair) {
        stats.contacts.push(pair);
    }
    stats.pair_resolves += 1;
}

/// 动态-动态分离后，把圆/旋转体再夹回固体（仅位置修正 + 法向速度清零）。
fn clamp_generic_to_solids(
    world: &mut EntityWorld,
    idx: usize,
    solids: &[Solid],
    matrix: &Physics2DWorld,
) {
    let eid = world.entities[idx].id;
    let yaw = world.entities[idx].transform.yaw;
    let (offset_x, offset_y) = {
        let Some(c) = first_enabled_collider(&world.entities[idx]) else {
            return;
        };
        (c.offset_x, c.offset_y)
    };
    let Some(mut geom) = ColliderGeom::from_entity(&world.entities[idx]) else {
        return;
    };
    let (layer, mask) = {
        let c = first_enabled_collider(&world.entities[idx]).unwrap();
        (c.layer, c.mask)
    };
    let mut pushed_up = false;
    let mut pushed_x = false;
    for s in solids {
        if !layers_allow(layer, mask, s.layer, s.mask, matrix) {
            continue;
        }
        let Some(ct) = geom.contact(&s.geom) else { continue };
        let depth = (ct.depth - POSITION_SLOP).max(0.0);
        geom.cx += ct.nx * depth;
        geom.cy += ct.ny * depth;
        if ct.ny > 0.5 {
            pushed_up = true;
        }
        if ct.nx.abs() > 0.5 {
            pushed_x = true;
        }
    }
    let (px, py) = pos_from_center(geom.cx, geom.cy, yaw, offset_x, offset_y);
    let e = &mut world.entities[idx];
    e.transform.pos[0] = px;
    e.transform.pos[1] = py;
    if let Some(b) = e.bodies2d.iter_mut().find(|b| b.enabled) {
        if pushed_x {
            b.velocity_x = 0.0;
        }
        if pushed_up {
            b.velocity_y = 0.0;
            b.grounded = true;
        }
    }
    let _ = eid;
}

/// CCD 帧级扫掠：`ccd=true` 的动态体从上一帧中心扫到本帧中心，若穿过实心碰撞体
/// 则在最早 TOI 截停，并按原 restitution/friction 规则处理法向/切向速度。
///
/// 这是子步自适应之外的"整帧兜底"：当速度高到子步上限仍可能跳过薄墙时，用连续
/// 扫掠保证不穿透。`ccd=false` 的体完全不进入本函数（老行为不变）。
fn apply_ccd_frame(
    world: &mut EntityWorld,
    dt: f32,
    prev: &[(EntityId, f32, f32, f32)],
    tile_solids: &[Aabb2],
    matrix: &Physics2DWorld,
) {
    // 收集本帧实心（静态 + 运动学 + 瓦片）。
    let mut solids: Vec<Solid> = Vec::new();
    for e in &world.entities {
        let Some(c) = first_enabled_collider(e) else { continue };
        if c.is_trigger {
            continue;
        }
        let Some(g) = ColliderGeom::from_entity(e) else { continue };
        let kinematic = matches!(is_mover(e), Some(BodyType2D::Kinematic));
        let (vx, vy) = if kinematic {
            body_of(e)
                .map(|b| (b.velocity_x, b.velocity_y))
                .unwrap_or((0.0, 0.0))
        } else {
            (0.0, 0.0)
        };
        solids.push(Solid {
            id: e.id,
            aabb: g.bounds(),
            geom: g,
            layer: c.layer,
            mask: c.mask,
            friction: c.friction,
            restitution: c.restitution,
            kinematic,
            vel_x: vx,
            vel_y: vy,
        });
    }
    for a in tile_solids {
        solids.push(Solid {
            id: EntityId::from_u64(u64::MAX),
            aabb: *a,
            geom: ColliderGeom {
                cx: a.cx,
                cy: a.cy,
                hx: a.hx,
                hy: a.hy,
                angle: 0.0,
                circle: false,
            },
            layer: 0,
            mask: DEFAULT_MASK,
            friction: 0.5,
            restitution: 0.0,
            kinematic: false,
            vel_x: 0.0,
            vel_y: 0.0,
        });
    }

    for (id, px, py, _yaw0) in prev {
        let Some(e) = world.get(*id) else { continue };
        let Some(b) = body_of(e) else { continue };
        if !b.ccd {
            continue;
        }
        let Some(c) = first_enabled_collider(e) else { continue };
        let Some(cur) = ColliderGeom::from_entity(e) else { continue };
        let dx = cur.cx - px;
        let dy = cur.cy - py;
        if dx * dx + dy * dy < 1e-12 {
            continue;
        }
        // 轴对齐盒用精确半尺寸扩张；圆/旋转体用外接圆保守扩张。
        let (body_hx, body_hy, body_r) = if cur.circle {
            (0.0, 0.0, cur.hx)
        } else if cur.angle.abs() <= YAW_EPS {
            (cur.hx, cur.hy, 0.0)
        } else {
            (0.0, 0.0, (cur.hx * cur.hx + cur.hy * cur.hy).sqrt())
        };

        // (t, nx, ny, mu, restitution)
        let mut best: Option<(f32, f32, f32, f32, f32)> = None;
        for s in &solids {
            if !layers_allow(c.layer, c.mask, s.layer, s.mask, matrix) {
                continue;
            }
            let hit = sweep_segment_vs_solid(
                *px, *py, dx, dy, body_hx, body_hy, body_r, s,
            );
            if let Some((t, nx, ny)) = hit {
                // 只在"本帧仍有剩余行程且确实在接近"时截停，避免静止贴墙误触发。
                if t < 1.0 - 1e-3 && (b.velocity_x * nx + b.velocity_y * ny) < 0.0 {
                    if best.map(|(bt, _, _, _, _)| t < bt).unwrap_or(true) {
                        best = Some((
                            t,
                            nx,
                            ny,
                            c.friction.max(s.friction),
                            c.restitution.max(s.restitution),
                        ));
                    }
                }
            }
        }

        let Some((t, nx, ny, mu, rest)) = best else { continue };
        let hit_x = px + dx * t;
        let hit_y = py + dy * t;
        // 截停在接触点外一点点，避免下一子步立即重叠。
        let new_cx = hit_x + nx * POSITION_SLOP;
        let new_cy = hit_y + ny * POSITION_SLOP;

        let mut vx = b.velocity_x;
        let mut vy = b.velocity_y;
        let vn = vx * nx + vy * ny;
        if vn < 0.0 {
            let e_eff = if vn.abs() >= BOUNCE_THRESHOLD { rest } else { 0.0 };
            vx -= (1.0 + e_eff) * vn * nx;
            vy -= (1.0 + e_eff) * vn * ny;
        }
        // 切向摩擦（μ·g·dt，与地面/墙面规则一致）。
        let tx = -ny;
        let ty = nx;
        let vn_after = vx * nx + vy * ny;
        let vt_after = vx * tx + vy * ty;
        let dv = mu * GRAVITY * dt;
        let vt_new = if vt_after > 0.0 {
            (vt_after - dv).max(0.0)
        } else {
            (vt_after + dv).min(0.0)
        };
        vx = vn_after * nx + vt_new * tx;
        vy = vn_after * ny + vt_new * ty;

        let yaw = e.transform.yaw;
        let (ox, oy) = (c.offset_x, c.offset_y);
        let (pos_x, pos_y) = pos_from_center(new_cx, new_cy, yaw, ox, oy);
        let Some(e) = world.get_mut(*id) else { continue };
        e.transform.pos[0] = pos_x;
        e.transform.pos[1] = pos_y;
        if let Some(b) = e.bodies2d.iter_mut().find(|b| b.enabled) {
            b.velocity_x = vx;
            b.velocity_y = vy;
        }
    }
}

/// 线段（参数 t∈[0,1]）扫掠 vs 固体：返回最早接触 `(t, nx, ny)`。
///
/// 轴对齐盒体用扩张 AABB 的 slab 法；圆/旋转体用外接圆保守扩张；圆固体用射线-圆。
fn sweep_segment_vs_solid(
    px: f32,
    py: f32,
    dx: f32,
    dy: f32,
    body_hx: f32,
    body_hy: f32,
    body_r: f32,
    s: &Solid,
) -> Option<(f32, f32, f32)> {
    if s.geom.circle {
        let r = s.geom.hx + body_r;
        return ray_circle(px, py, dx, dy, s.geom.cx, s.geom.cy, r, 1.0);
    }
    let (minx, maxx, miny, maxy) = if s.geom.angle.abs() <= YAW_EPS && body_r <= 0.0 {
        (
            s.geom.cx - s.geom.hx - body_hx,
            s.geom.cx + s.geom.hx + body_hx,
            s.geom.cy - s.geom.hy - body_hy,
            s.geom.cy + s.geom.hy + body_hy,
        )
    } else {
        let b = s.geom.bounds();
        (
            b.cx - b.hx - body_r,
            b.cx + b.hx + body_r,
            b.cy - b.hy - body_r,
            b.cy + b.hy + body_r,
        )
    };
    let expanded = Aabb2 {
        cx: (minx + maxx) * 0.5,
        cy: (miny + maxy) * 0.5,
        hx: (maxx - minx) * 0.5,
        hy: (maxy - miny) * 0.5,
    };
    ray_aabb(px, py, dx, dy, &expanded, 1.0)
}

/// 动态-动态连续碰撞的最早接触结果（TOI）。
///
/// `time` 为从扫掠起点到首次接触的秒数（`0..=dt`），`t = time/dt` 为帧内比例；
/// `nx,ny` 为单位法向，**由 B 指向 A**（A 沿 `+n` 被推出）；`px,py` 为近似接触
/// 点（圆-圆取 B 表面点，与 [`ColliderGeom::contact`] 同口径；盒类取 A 表面点）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DynamicPairHit {
    pub time: f32,
    pub t: f32,
    pub nx: f32,
    pub ny: f32,
    pub px: f32,
    pub py: f32,
}

/// 两个移动碰撞体在 `[0,dt]` 内的最早接触时间（TOI）。
///
/// 线性扫掠假设：两体中心分别以 `va/vb` 匀速平移，碰撞体形状（含旋转角）在
/// `dt` 内不变。形状支持：
/// * 圆-圆：精确二次方程；
/// * 轴对齐盒（含圆 vs 轴对齐盒）：Minkowski 扩张 AABB 的 slab 求交；圆按外接方
///   扩张，角点处偏保守（与既有 [`sweep_segment_vs_solid`] 口径一致）；
/// * 任一为旋转 OBB：双方改用外接圆（半对角线）做保守扫掠——可能在实际形状
///   尚未接触时提前报接触，但不会漏检（不隧穿）；旋转角速度本身不参与扫掠。
///
/// 起点已重叠时返回 `time=0`（法线取当前窄相）；窗口内无接触、相对远离或
/// `dt<=0` 时返回 `None`。
pub fn dynamic_pair_toi(
    a0: (f32, f32),
    va: (f32, f32),
    b0: (f32, f32),
    vb: (f32, f32),
    ga: &ColliderGeom,
    gb: &ColliderGeom,
    dt: f32,
) -> Option<DynamicPairHit> {
    if dt <= 0.0 {
        return None;
    }
    // 形状只取 hx/hy/angle/circle；中心用扫掠起点覆盖。
    let mut sa = *ga;
    sa.cx = a0.0;
    sa.cy = a0.1;
    let mut sb = *gb;
    sb.cx = b0.0;
    sb.cy = b0.1;

    // 起点已重叠：TOI=0（离散求解器负责推出，这里只给时间/法线）。
    if let Some(ct) = sa.contact(&sb) {
        return Some(DynamicPairHit {
            time: 0.0,
            t: 0.0,
            nx: ct.nx,
            ny: ct.ny,
            px: ct.px,
            py: ct.py,
        });
    }

    let rvx = va.0 - vb.0;
    let rvy = va.1 - vb.1;
    let rv2 = rvx * rvx + rvy * rvy;
    if rv2 <= 1e-12 {
        return None; // 无相对运动且起点不重叠
    }

    // 圆-圆：精确二次方程（相对中心距 = 半径和）。
    if ga.circle && gb.circle {
        let dx = a0.0 - b0.0;
        let dy = a0.1 - b0.1;
        let r = ga.hx + gb.hx;
        let a = rv2;
        let b = 2.0 * (dx * rvx + dy * rvy);
        let c = dx * dx + dy * dy - r * r;
        let disc = b * b - 4.0 * a * c;
        if disc < 0.0 {
            return None;
        }
        let sq = disc.sqrt();
        let mut t = (-b - sq) / (2.0 * a);
        if t < 0.0 {
            t = (-b + sq) / (2.0 * a);
        }
        if t < 0.0 || t > dt {
            return None;
        }
        let ax = a0.0 + va.0 * t;
        let ay = a0.1 + va.1 * t;
        let bx = b0.0 + vb.0 * t;
        let by = b0.1 + vb.1 * t;
        let (nx, ny) = {
            let ddx = ax - bx;
            let ddy = ay - by;
            let l = (ddx * ddx + ddy * ddy).sqrt().max(1e-6);
            (ddx / l, ddy / l)
        };
        if rvx * nx + rvy * ny >= 0.0 {
            return None; // 接触时正在分离
        }
        return Some(DynamicPairHit {
            time: t,
            t: t / dt,
            nx,
            ny,
            px: bx + nx * gb.hx,
            py: by + ny * gb.hx,
        });
    }

    // 轴对齐（圆按外接方）：相对线段 vs B 的 Minkowski 扩张盒。
    let a_rot = !ga.circle && ga.angle.abs() > YAW_EPS;
    let b_rot = !gb.circle && gb.angle.abs() > YAW_EPS;
    if !a_rot && !b_rot {
        let expanded = Aabb2 {
            cx: 0.0,
            cy: 0.0,
            hx: gb.hx + ga.hx,
            hy: gb.hy + ga.hy,
        };
        let (t, nx, ny) = ray_aabb(
            a0.0 - b0.0,
            a0.1 - b0.1,
            rvx * dt,
            rvy * dt,
            &expanded,
            1.0,
        )?;
        if t <= 0.0 || t > 1.0 {
            return None;
        }
        if rvx * nx + rvy * ny >= 0.0 {
            return None;
        }
        let time = t * dt;
        let ax = a0.0 + va.0 * time;
        let ay = a0.1 + va.1 * time;
        let sup_a = if ga.circle {
            ga.hx
        } else {
            ga.hx * nx.abs() + ga.hy * ny.abs()
        };
        return Some(DynamicPairHit {
            time,
            t,
            nx,
            ny,
            px: ax - nx * sup_a,
            py: ay - ny * sup_a,
        });
    }

    // 旋转 OBB：外接圆保守扫掠（中心平移是线性的，旋转不改变外接圆半径）。
    let ra = if ga.circle {
        ga.hx
    } else {
        (ga.hx * ga.hx + ga.hy * ga.hy).sqrt()
    };
    let rb = if gb.circle {
        gb.hx
    } else {
        (gb.hx * gb.hx + gb.hy * gb.hy).sqrt()
    };
    let dx = a0.0 - b0.0;
    let dy = a0.1 - b0.1;
    let r = ra + rb;
    let a = rv2;
    let b = 2.0 * (dx * rvx + dy * rvy);
    let c = dx * dx + dy * dy - r * r;
    let disc = b * b - 4.0 * a * c;
    if disc < 0.0 {
        return None;
    }
    let sq = disc.sqrt();
    let mut t = (-b - sq) / (2.0 * a);
    if t < 0.0 {
        t = (-b + sq) / (2.0 * a);
    }
    if t < 0.0 || t > dt {
        return None;
    }
    let ax = a0.0 + va.0 * t;
    let ay = a0.1 + va.1 * t;
    let bx = b0.0 + vb.0 * t;
    let by = b0.1 + vb.1 * t;
    let (nx, ny) = {
        let ddx = ax - bx;
        let ddy = ay - by;
        let l = (ddx * ddx + ddy * ddy).sqrt().max(1e-6);
        (ddx / l, ddy / l)
    };
    if rvx * nx + rvy * ny >= 0.0 {
        return None;
    }
    Some(DynamicPairHit {
        time: t,
        t: t / dt,
        nx,
        ny,
        px: bx + nx * rb,
        py: by + ny * rb,
    })
}

/// 动态-动态 CCD 对的帧初/当前快照（全部为 Copy 标量，避免持引用写回）。
struct CcdPairSnap {
    pa: (f32, f32),
    pb: (f32, f32),
    ga: ColliderGeom,
    gb: ColliderGeom,
    ca: Collider2DComp,
    cb: Collider2DComp,
    ma: f32,
    mb: f32,
    vax: f32,
    vay: f32,
    oa: f32,
    vbx: f32,
    vby: f32,
    ob: f32,
    inv_ia: f32,
    inv_ib: f32,
    yaw_a: f32,
    yaw_b: f32,
    ox_a: f32,
    oy_a: f32,
    ox_b: f32,
    oy_b: f32,
}

/// 取一对动态体的 CCD 快照；非双方 ccd/触发器/层不允许/缺几何时返回 `None`。
fn ccd_dynamic_pair_snapshot(
    world: &EntityWorld,
    ia: usize,
    ib: usize,
    dyn_prev: &[Option<(f32, f32)>],
    matrix: &Physics2DWorld,
) -> Option<CcdPairSnap> {
    let ea = &world.entities[ia];
    let eb = &world.entities[ib];
    if is_mover(ea) != Some(BodyType2D::Dynamic)
        || is_mover(eb) != Some(BodyType2D::Dynamic)
    {
        return None;
    }
    let (Some(pa), Some(pb)) = (dyn_prev[ia], dyn_prev[ib]) else {
        return None;
    };
    let (Some(ba), Some(bb)) = (body_of(ea), body_of(eb)) else {
        return None;
    };
    if !ba.ccd || !bb.ccd {
        return None;
    }
    let (Some(ca), Some(cb)) = (first_enabled_collider(ea), first_enabled_collider(eb)) else {
        return None;
    };
    if ca.is_trigger || cb.is_trigger {
        return None;
    }
    if !layers_allow(ca.layer, ca.mask, cb.layer, cb.mask, matrix) {
        return None;
    }
    let (Some(ga), Some(gb)) = (ColliderGeom::from_entity(ea), ColliderGeom::from_entity(eb)) else {
        return None;
    };
    let ma = ba.mass.max(1e-6);
    let mb = bb.mass.max(1e-6);
    let inv_ia = if ba.lock_rotation || inertia_of(ea, ma) <= 1e-9 {
        0.0
    } else {
        1.0 / inertia_of(ea, ma)
    };
    let inv_ib = if bb.lock_rotation || inertia_of(eb, mb) <= 1e-9 {
        0.0
    } else {
        1.0 / inertia_of(eb, mb)
    };
    Some(CcdPairSnap {
        pa,
        pb,
        ga,
        gb,
        ca: *ca,
        cb: *cb,
        ma,
        mb,
        vax: ba.velocity_x,
        vay: ba.velocity_y,
        oa: ba.angular_velocity,
        vbx: bb.velocity_x,
        vby: bb.velocity_y,
        ob: bb.angular_velocity,
        inv_ia,
        inv_ib,
        yaw_a: ea.transform.yaw,
        yaw_b: eb.transform.yaw,
        ox_a: ca.offset_x,
        oy_a: ca.offset_y,
        ox_b: cb.offset_x,
        oy_b: cb.offset_y,
    })
}

/// 帧末动态-动态 CCD：对双方都开启 `ccd` 的动态对，用帧初→帧末的实际位移做
/// 相对扫掠；若在帧内早期（`0<t<1`）发生接近接触，则把双方回退到 TOI 时刻、
/// 按质量加权做位置修正，并施加法向/切向冲量。
///
/// 与 [`apply_ccd_frame`] 相同的边界：
/// * 只处理**双方都 `ccd=true`** 的动态-动态对；单方开启时该体仍走静态/运动学
///   扫掠，动态对方不参与连续扫掠；
/// * 扫掠用子步后的真实位移（含重力/阻尼/子步碰撞截断），不是匀速外推；
/// * 只在 `1e-3 < t < 1-1e-3`（帧内早期接触）且当前相对法向速度仍接近时响应；
///   起点已重叠（`t≈0`）或帧末才接触的交给子步离散求解，已反弹/分离的不重复冲量；
/// * 截停后本帧剩余时间不再补模拟（与静态 CCD 一致），下一帧继续；
/// * 截停成功时补发固体接触边沿：若帧末离散接触集合未记录该对、且本帧尚未发过同对
///   `contact_entered`，则把它写入 `state.last_contacts`/法线并追加进入事件；子步已
///   记录或本帧已发过 enter 的不重复发。帧级 stay 由 [`step_world_tracked`] 在本函数
///   之后统一判定（`frame_last_contacts` 与新 `last_contacts` 的交集，且已有 enter 时
///   跳过 stay）。
fn apply_ccd_dynamic_pairs(
    world: &mut EntityWorld,
    dt: f32,
    dyn_prev: &[Option<(f32, f32)>],
    matrix: &Physics2DWorld,
    state: &mut Physics2DState,
    events: &mut TriggerEvents,
    stats: &mut StepStats,
) {
    if dt <= 0.0 {
        return;
    }
    let n = world.entities.len();
    for ia in 0..n {
        for ib in (ia + 1)..n {
            let Some(s) = ccd_dynamic_pair_snapshot(world, ia, ib, dyn_prev, matrix) else {
                continue;
            };
            let (id_a, id_b) = (world.entities[ia].id, world.entities[ib].id);

            let dxa = s.ga.cx - s.pa.0;
            let dya = s.ga.cy - s.pa.1;
            let dxb = s.gb.cx - s.pb.0;
            let dyb = s.gb.cy - s.pb.1;
            if dxa * dxa + dya * dya < 1e-12 || dxb * dxb + dyb * dyb < 1e-12 {
                // 一方本帧未动：相对扫掠退化为静态口径，交给 apply_ccd_frame。
                continue;
            }
            let va = (dxa / dt, dya / dt);
            let vb = (dxb / dt, dyb / dt);
            let Some(hit) =
                dynamic_pair_toi(s.pa, va, s.pb, vb, &s.ga, &s.gb, dt)
            else {
                continue;
            };
            // 只截停帧内早期接触；帧末才接触的交给最后一个子步的离散求解。
            if hit.t <= 1e-3 || hit.t >= 1.0 - 1e-3 {
                continue;
            }
            // 当前仍在接近才响应；子步求解器已反弹/分离则不重复冲量。
            let rvx = s.vax - s.vbx;
            let rvy = s.vay - s.vby;
            let vn = rvx * hit.nx + rvy * hit.ny;
            if vn >= 0.0 {
                continue;
            }

            // 接触时刻中心（帧初 + 实际位移·t），再按质量权重留 POSITION_SLOP 缝。
            let mut ax = s.pa.0 + dxa * hit.t;
            let mut ay = s.pa.1 + dya * hit.t;
            let mut bx = s.pb.0 + dxb * hit.t;
            let mut by = s.pb.1 + dyb * hit.t;
            let inv_ma = 1.0 / s.ma;
            let inv_mb = 1.0 / s.mb;
            let sum_inv = inv_ma + inv_mb;
            let wa = inv_ma / sum_inv;
            let wb = inv_mb / sum_inv;
            let corr = POSITION_SLOP;
            ax += hit.nx * corr * wa;
            ay += hit.ny * corr * wa;
            bx -= hit.nx * corr * wb;
            by -= hit.ny * corr * wb;

            // 接触点力臂（用修正后的中心）。
            let rax = hit.px - ax;
            let ray = hit.py - ay;
            let rbx = hit.px - bx;
            let rby = hit.py - by;

            let mut vax = s.vax;
            let mut vay = s.vay;
            let mut oa = s.oa;
            let mut vbx = s.vbx;
            let mut vby = s.vby;
            let mut ob = s.ob;

            // 法向冲量（含角动量项，与 resolve_dynamic_pair_generic 同公式）。
            let e = s.ca.restitution.max(s.cb.restitution);
            let e_eff = if vn.abs() >= BOUNCE_THRESHOLD { e } else { 0.0 };
            let rna = rax * hit.ny - ray * hit.nx;
            let rnb = rbx * hit.ny - rby * hit.nx;
            let denom_n =
                inv_ma + inv_mb + s.inv_ia * rna * rna + s.inv_ib * rnb * rnb;
            let jn = -(1.0 + e_eff) * vn / denom_n;
            vax += jn * hit.nx * inv_ma;
            vay += jn * hit.ny * inv_ma;
            oa += s.inv_ia * rna * jn;
            vbx -= jn * hit.nx * inv_mb;
            vby -= jn * hit.ny * inv_mb;
            ob -= s.inv_ib * rnb * jn;

            // Coulomb 切向摩擦（μ 几何平均），切向冲量钳到 μ·jn。
            let tx = -hit.ny;
            let ty = hit.nx;
            let rvx2 = (vax - oa * ray) - (vbx - ob * rby);
            let rvy2 = (vay + oa * rax) - (vby + ob * rbx);
            let vt = rvx2 * tx + rvy2 * ty;
            let rta = rax * ty - ray * tx;
            let rtb = rbx * ty - rby * tx;
            let denom_t =
                inv_ma + inv_mb + s.inv_ia * rta * rta + s.inv_ib * rtb * rtb;
            let mu = (s.ca.friction * s.cb.friction).sqrt();
            let max_jt = mu * jn;
            let jt = (-vt / denom_t).clamp(-max_jt, max_jt);
            vax += jt * tx * inv_ma;
            vay += jt * ty * inv_ma;
            oa += s.inv_ia * rta * jt;
            vbx -= jt * tx * inv_mb;
            vby -= jt * ty * inv_mb;
            ob -= s.inv_ib * rtb * jt;

            // 写回位姿（offset 随当前 yaw 旋转）与速度。
            let (px_a, py_a) = pos_from_center(ax, ay, s.yaw_a, s.ox_a, s.oy_a);
            let (px_b, py_b) = pos_from_center(bx, by, s.yaw_b, s.ox_b, s.oy_b);
            {
                let ea = &mut world.entities[ia];
                ea.transform.pos[0] = px_a;
                ea.transform.pos[1] = py_a;
                if let Some(b) = ea.bodies2d.iter_mut().find(|b| b.enabled) {
                    b.velocity_x = vax;
                    b.velocity_y = vay;
                    b.angular_velocity = oa;
                }
            }
            {
                let eb = &mut world.entities[ib];
                eb.transform.pos[0] = px_b;
                eb.transform.pos[1] = py_b;
                if let Some(b) = eb.bodies2d.iter_mut().find(|b| b.enabled) {
                    b.velocity_x = vbx;
                    b.velocity_y = vby;
                    b.angular_velocity = ob;
                }
            }
            stats.pair_resolves += 1;

            // 补发接触边沿：高速隧穿时离散子步从未把该对放进 current_contacts，
            // 这里在 TOI 截停后把它补进帧末接触集合/法线与事件流。
            // * 最后一个子步已记录该对（`state.last_contacts` 含它）时，离散路径
            //   已发过 enter，不重复发；
            // * 本帧已发过同对 enter（子步内先接触、后分离，再被 CCD 截停）也不重复；
            // * 帧级 stay 由 `step_world_tracked` 在本函数返回后统一判定：若该对
            //   上一帧末就在接触且本帧仍在，会发 stay；若本帧刚补发 enter，则 stay
            //   逻辑因 enter 已存在而跳过。
            let pair = (id_a, id_b);
            let already_in_last = state.last_contacts.contains(&pair);
            record_contact(
                &mut state.last_contacts,
                &mut state.normals,
                id_a,
                id_b,
                hit.nx,
                hit.ny,
                stats,
            );
            if !already_in_last
                && !events
                    .contact_entered
                    .iter()
                    .any(|e| (e.a, e.b) == pair)
            {
                let edge = ContactEdge {
                    kind: TriggerEventKind::Enter,
                    a: id_a,
                    b: id_b,
                    nx: hit.nx,
                    ny: hit.ny,
                };
                events.contact_entered.push(edge);
                events.contact_transitions.push(ContactTransition { edge });
            }
        }
    }
}

/// 记一条接触边：`a` 被求解体、`b` 对方（法线由 b 指向 a）。
fn record_contact(
    set: &mut BTreeSet<(EntityId, EntityId)>,
    normals: &mut BTreeMap<(EntityId, EntityId), (f32, f32)>,
    a: EntityId,
    b: EntityId,
    nx: f32,
    ny: f32,
    stats: &mut StepStats,
) {
    // 瓦片地面用 `EntityId::from_u64(u64::MAX)` 占位：边仍记（"贴地"可被统计到），
    // 脚本侧查这个 id 会拿到 None，需要靠 grounded 判断。
    let pair = (a, b);
    set.insert(pair);
    normals.insert(pair, (nx, ny));
    if !stats.contacts.contains(&pair) {
        stats.contacts.push(pair);
    }
}

/// 把动态体从固体里夹出去（沿最小平移向量的主轴；上推时置 `grounded`）。
///
/// 在动态-动态分离之后调用：堆叠时下箱可能被上箱压进地面，这里补一次位置修正，
/// 并把法向速度清零，避免下一子步抖动。
fn clamp_dynamics_to_solids(
    world: &mut EntityWorld,
    dynamics: &[usize],
    solids: &[Solid],
    matrix: &Physics2DWorld,
) {
    for idx in dynamics {
        // 圆/旋转体走精确几何夹取（通用求解器已做冲量，这里只补位置）。
        let is_complex = ColliderGeom::from_entity(&world.entities[*idx])
            .map(|g| g.circle || g.angle.abs() > YAW_EPS)
            .unwrap_or(false);
        if is_complex {
            clamp_generic_to_solids(world, *idx, solids, matrix);
            continue;
        }
        let Some((mut aabb, offset_x, offset_y, layer, mask, _, _)) = mover_geometry(world, *idx)
        else {
            continue;
        };
        let mut pushed_up = false;
        let mut pushed_x = false;
        for s in solids {
            if !layers_allow(layer, mask, s.layer, s.mask, matrix) || !aabb.overlaps(&s.aabb) {
                continue;
            }
            let (mx, my) = aabb.mtv(&s.aabb);
            if mx == 0.0 && my == 0.0 {
                continue;
            }
            if mx.abs() < my.abs() {
                aabb.cx += mx;
                pushed_x = true;
            } else {
                aabb.cy += my;
                if my > 0.0 {
                    pushed_up = true;
                }
            }
        }
        let e = &mut world.entities[*idx];
        e.transform.pos[0] = aabb.cx - offset_x;
        e.transform.pos[1] = aabb.cy - offset_y;
        if let Some(b) = e.bodies2d.iter_mut().find(|b| b.enabled) {
            if pushed_x {
                b.velocity_x = 0.0;
            }
            if pushed_up {
                b.velocity_y = 0.0;
                b.grounded = true;
            }
        }
    }
}

/// 动态-动态分离：按最小平移向量各退一半（质量加权），并交换法向速度分量。
fn resolve_dynamic_pairs(
    world: &mut EntityWorld,
    dynamics: &[usize],
    matrix: &Physics2DWorld,
    contacts: &mut BTreeSet<(EntityId, EntityId)>,
    normals: &mut BTreeMap<(EntityId, EntityId), (f32, f32)>,
    stats: &mut StepStats,
) {
    for i in 0..dynamics.len() {
        for j in (i + 1)..dynamics.len() {
            let (ia, ib) = (dynamics[i], dynamics[j]);
            let (Some(ga), Some(gb)) = (
                ColliderGeom::from_entity(&world.entities[ia]),
                ColliderGeom::from_entity(&world.entities[ib]),
            ) else {
                continue;
            };
            let (Some(ca), Some(cb)) = (
                first_enabled_collider(&world.entities[ia]).copied(),
                first_enabled_collider(&world.entities[ib]).copied(),
            ) else {
                continue;
            };
            if ca.is_trigger || cb.is_trigger {
                continue;
            }
            if !layers_allow(ca.layer, ca.mask, cb.layer, cb.mask, matrix) {
                continue;
            }
            // 圆/旋转 OBB 走通用冲量（含角动量项与 Coulomb 摩擦）。
            if ga.circle
                || gb.circle
                || ga.angle.abs() > YAW_EPS
                || gb.angle.abs() > YAW_EPS
            {
                resolve_dynamic_pair_generic(
                    world,
                    ia,
                    ib,
                    matrix,
                    contacts,
                    normals,
                    stats,
                );
                continue;
            }
            let aabb_a = ga.bounds();
            let aabb_b = gb.bounds();
            if !aabb_a.overlaps(&aabb_b) {
                continue;
            }
            let (mx, my) = aabb_a.mtv(&aabb_b);
            if mx == 0.0 && my == 0.0 {
                continue;
            }
            let (ma, mb) = (
                world.entities[ia].bodies2d[0].mass.max(1e-6),
                world.entities[ib].bodies2d[0].mass.max(1e-6),
            );
            let (wa, wb) = (mb / (ma + mb), ma / (ma + mb));
            {
                let ea = &mut world.entities[ia];
                ea.transform.pos[0] += mx * wa;
                ea.transform.pos[1] += my * wa;
            }
            {
                let eb = &mut world.entities[ib];
                eb.transform.pos[0] -= mx * wb;
                eb.transform.pos[1] -= my * wb;
            }
            // 法向速度按弹性反弹（对称处理，各取对方分量）。
            let e = ca.restitution.max(cb.restitution);
            let (vxa, vya) = {
                let b = &world.entities[ia].bodies2d[0];
                (b.velocity_x, b.velocity_y)
            };
            let (vxb, vyb) = {
                let b = &world.entities[ib].bodies2d[0];
                (b.velocity_x, b.velocity_y)
            };
            let len = (mx * mx + my * my).sqrt();
            if len > 1e-6 {
                let (nx, ny) = (mx / len, my / len);
                let rel = (vxa - vxb) * nx + (vya - vyb) * ny;
                if rel < 0.0 && rel.abs() >= BOUNCE_THRESHOLD {
                    let jimp = -(1.0 + e) * rel / (1.0 / ma + 1.0 / mb);
                    let ba = &mut world.entities[ia].bodies2d[0];
                    ba.velocity_x += jimp * nx / ma;
                    ba.velocity_y += jimp * ny / ma;
                    let bb = &mut world.entities[ib].bodies2d[0];
                    bb.velocity_x -= jimp * nx / mb;
                    bb.velocity_y -= jimp * ny / mb;

                    // 动态-动态 Coulomb 摩擦（项4）：切向相对速度按约化质量求冲量，
                    // 再钳到 μ·jn。μ 取两碰撞体摩擦系数的几何平均。
                    let tx = -ny;
                    let ty = nx;
                    let vt = (vxa - vxb) * tx + (vya - vyb) * ty;
                    let inv_sum = 1.0 / ma + 1.0 / mb;
                    let mu = (ca.friction * cb.friction).sqrt();
                    let jt = (-vt / inv_sum).clamp(-mu * jimp, mu * jimp);
                    let ba = &mut world.entities[ia].bodies2d[0];
                    ba.velocity_x += jt * tx / ma;
                    ba.velocity_y += jt * ty / ma;
                    let bb = &mut world.entities[ib].bodies2d[0];
                    bb.velocity_x -= jt * tx / mb;
                    bb.velocity_y -= jt * ty / mb;
                }
                let pair = (world.entities[ia].id, world.entities[ib].id);
                contacts.insert(pair);
                normals.insert(pair, (nx, ny));
                if !stats.contacts.contains(&pair) {
                    stats.contacts.push(pair);
                }
                stats.pair_resolves += 1;
            }
        }
    }
}

/// 把本帧触发/接触事件按 `scene_id` 打到 stderr（`BECF_PHYS2D_LOG=1` 时）。
///
/// 格式：`[phys2d-trigger] enter=<a>-><b>` / `exit=` / `stay=`，
/// 固体接触为 `[phys2d-contact] enter=<a>-><b> n=(x,y)`。
fn log_trigger_events(world: &EntityWorld, events: &TriggerEvents) {
    if events.is_empty() && !events.has_contacts() {
        return;
    }
    let label = |id: EntityId| -> String {
        world
            .get(id)
            .map(|e| {
                if e.scene_id.is_empty() {
                    e.name.clone()
                } else {
                    e.scene_id.clone()
                }
            })
            .unwrap_or_else(|| "?".to_string())
    };
    for tr in &events.transitions {
        let (a, b) = tr.pair;
        match tr.kind {
            TriggerEventKind::Enter => eprintln!("[phys2d-trigger] enter={}->{}", label(a), label(b)),
            TriggerEventKind::Stay => eprintln!("[phys2d-trigger] stay={}->{}", label(a), label(b)),
            TriggerEventKind::Exit => eprintln!("[phys2d-trigger] exit={}->{}", label(a), label(b)),
        }
    }
    for c in &events.contact_transitions {
        let e = &c.edge;
        let (a, b) = (e.a, e.b);
        match e.kind {
            TriggerEventKind::Enter => eprintln!(
                "[phys2d-contact] enter={}->{} n=({:.2},{:.2})",
                label(a),
                label(b),
                e.nx,
                e.ny
            ),
            TriggerEventKind::Stay => eprintln!(
                "[phys2d-contact] stay={}->{} n=({:.2},{:.2})",
                label(a),
                label(b),
                e.nx,
                e.ny
            ),
            TriggerEventKind::Exit => eprintln!(
                "[phys2d-contact] exit={}->{} n=({:.2},{:.2})",
                label(a),
                label(b),
                e.nx,
                e.ny
            ),
        }
    }
}

/// 帧日志计数器（仅 `BECF_PHYS2D_LOG=1` 时使用）。
static LOG_FRAME: AtomicU64 = AtomicU64::new(0);

/// 推进世界并在 `BECF_PHYS2D_LOG=1` 时每 60 帧打一行汇总。
///
/// 注意：本函数使用一次性的内部 [`Physics2DState`]，接触进入/离开边沿事件会被丢弃；
/// 需要事件时用 [`step_world_logged_tracked`] 并跨帧持有状态。
///
/// 日志格式（既有字段顺序固定，`tiles`/`contacts` 为末尾追加）：
/// `[phys2d] steps=… bodies=… statics=… resolved_x=… resolved_y=… grounded=… tiles=… contacts=…`
pub fn step_world_logged(world: &mut EntityWorld, dt: f32) -> StepStats {
    let (stats, _events) = step_world_tracked(world, dt, &mut Physics2DState::default());
    log_summary(world, &stats);
    stats
}

/// 同 [`step_world_logged`]，但跨帧保留接触边沿状态并返回 [`TriggerEvents`]。
pub fn step_world_logged_tracked(
    world: &mut EntityWorld,
    dt: f32,
    state: &mut Physics2DState,
) -> (StepStats, TriggerEvents) {
    let (stats, events) = step_world_tracked(world, dt, state);
    log_summary(world, &stats);
    if std::env::var_os("BECF_PHYS2D_LOG").is_some() {
        log_trigger_events(world, &events);
    }
    (stats, events)
}

fn log_summary(world: &EntityWorld, stats: &StepStats) {
    if std::env::var_os("BECF_PHYS2D_LOG").is_none() {
        return;
    }
    let frame = LOG_FRAME.fetch_add(1, Ordering::Relaxed) + 1;
    if frame % 60 == 0 {
        let grounded = world
            .entities
            .iter()
            .filter(|e| e.bodies2d.iter().any(|b| b.enabled && b.grounded))
            .count();
        eprintln!(
            "[phys2d] steps={} bodies={} statics={} resolved_x={} resolved_y={} grounded={} tiles={} contacts={}",
            stats.steps,
            stats.bodies,
            stats.statics,
            stats.resolved_x,
            stats.resolved_y,
            grounded,
            stats.tile_aabbs,
            stats.contacts.len()
        );
    }
}

/// 编辑器可选 2D 物理开关：设置了 `BECF_EDITOR_PHYS2D`（任意值，含 `1`）即启用。
///
/// 默认不设置时返回 `false`，编辑器帧循环不会调用任何物理步进，行为与历史完全一致。
pub fn editor_phys2d_enabled() -> bool {
    std::env::var_os("BECF_EDITOR_PHYS2D").is_some()
}

/// 纯函数门控的编辑器步进：`enabled=false` 时直接返回 `None`、不触碰世界
/// （保证“默认分支一行物理都不执行”，且可在单测里验证）。
pub fn step_editor_world_if_enabled(
    world: &mut EntityWorld,
    dt: f32,
    enabled: bool,
) -> Option<StepStats> {
    if !enabled {
        return None;
    }
    Some(step_world_logged(world, dt))
}

// ── 查询：射线 / 重叠（脚本 `raycast2d` / `overlap_box2d` / `overlap_circle2d`） ──

/// 射线与 AABB 求交（slab 法）。返回 `(t, nx, ny)`，`t` 为沿射线的距离。
fn ray_aabb(ox: f32, oy: f32, dx: f32, dy: f32, b: &Aabb2, max: f32) -> Option<(f32, f32, f32)> {
    let inv_x = if dx.abs() > 1e-9 { 1.0 / dx } else { f32::INFINITY };
    let inv_y = if dy.abs() > 1e-9 { 1.0 / dy } else { f32::INFINITY };
    let tx1 = (b.cx - b.hx - ox) * inv_x;
    let tx2 = (b.cx + b.hx - ox) * inv_x;
    let ty1 = (b.cy - b.hy - oy) * inv_y;
    let ty2 = (b.cy + b.hy - oy) * inv_y;
    let (tmin_x, tmax_x) = if tx1 <= tx2 { (tx1, tx2) } else { (tx2, tx1) };
    let (tmin_y, tmax_y) = if ty1 <= ty2 { (ty1, ty2) } else { (ty2, ty1) };
    let t_enter = tmin_x.max(tmin_y);
    let t_exit = tmax_x.min(tmax_y);
    if t_enter > t_exit || t_exit < 0.0 || t_enter > max {
        return None;
    }
    let t = t_enter.max(0.0);
    // 法线：进入面由哪个轴决定。
    let (nx, ny) = if tmin_x > tmin_y {
        (if dx > 0.0 { -1.0 } else { 1.0 }, 0.0)
    } else {
        (0.0, if dy > 0.0 { -1.0 } else { 1.0 })
    };
    Some((t, nx, ny))
}

/// 射线与圆求交。返回 `(t, nx, ny)`。
fn ray_circle(
    ox: f32,
    oy: f32,
    dx: f32,
    dy: f32,
    cx: f32,
    cy: f32,
    r: f32,
    max: f32,
) -> Option<(f32, f32, f32)> {
    let fx = ox - cx;
    let fy = oy - cy;
    let a = dx * dx + dy * dy;
    if a <= 1e-12 {
        return None;
    }
    let b = 2.0 * (fx * dx + fy * dy);
    let c = fx * fx + fy * fy - r * r;
    let disc = b * b - 4.0 * a * c;
    if disc < 0.0 {
        return None;
    }
    let sq = disc.sqrt();
    let mut t = (-b - sq) / (2.0 * a);
    if t < 0.0 {
        t = (-b + sq) / (2.0 * a);
    }
    if t < 0.0 || t > max {
        return None;
    }
    let px = ox + dx * t - cx;
    let py = oy + dy * t - cy;
    let l = (px * px + py * py).sqrt().max(1e-6);
    Some((t, -px / l, -py / l))
}

/// 世界射线查询：`(ox,oy)` 起点、`(dx,dy)` **方向（可不归一）**、`max` 最远距离、
/// `mask` 可命中的层位掩码（bit i = 层 i；`0xFF` = 全部）。
///
/// 命中最近的实体（aabb 与 circle 都算）；`trigger` 也会被命中（由调用方按
/// `is_trigger` 过滤）。返回 `None` = 没打到。
pub fn raycast2d(
    world: &EntityWorld,
    ox: f32,
    oy: f32,
    dx: f32,
    dy: f32,
    max_dist: f32,
    mask: u8,
) -> Option<RayHit2D> {
    let len = (dx * dx + dy * dy).sqrt();
    if len <= 1e-9 || max_dist <= 0.0 {
        return None;
    }
    let (ux, uy) = (dx / len, dy / len);
    let max_dist = max_dist * 1.0;
    let mut best: Option<RayHit2D> = None;
    for e in &world.entities {
        for c in e.colliders2d.iter().filter(|c| c.enabled) {
            let layer = (c.layer as usize).min(LAYER_COUNT - 1) as u8;
            if (mask & (1u8 << layer)) == 0 {
                continue;
            }
            // 物理矩阵：solver 本帧写回的 Transform.pos/yaw（offset 随 yaw 旋转）。
            let g = ColliderGeom::from_collider(
                e.transform.pos[0],
                e.transform.pos[1],
                e.transform.yaw,
                c,
            );
            let hit = g.ray(ox, oy, ux, uy, max_dist);
            let Some((t, nx, ny)) = hit else { continue };
            let better = best.map(|b| t < b.t).unwrap_or(true);
            if better {
                best = Some(RayHit2D {
                    entity: e.id,
                    x: ox + ux * t,
                    y: oy + uy * t,
                    nx,
                    ny,
                    t,
                    layer,
                });
            }
        }
    }
    best
}

/// 矩形重叠查询：返回所有与 `(cx,cy,hx,hy)` 相交的实体 id（含触发器）。
pub fn overlap_box2d(
    world: &EntityWorld,
    cx: f32,
    cy: f32,
    hx: f32,
    hy: f32,
    mask: u8,
) -> Vec<EntityId> {
    // 查询盒本身是世界轴对齐盒（无旋转）。
    let q = ColliderGeom {
        cx,
        cy,
        hx: hx.abs(),
        hy: hy.abs(),
        angle: 0.0,
        circle: false,
    };
    let mut out = Vec::new();
    for e in &world.entities {
        for c in e.colliders2d.iter().filter(|c| c.enabled) {
            let layer = (c.layer as usize).min(LAYER_COUNT - 1) as u8;
            if (mask & (1u8 << layer)) == 0 {
                continue;
            }
            // 读 solver 写回的物理矩阵（pos+yaw），旋转盒按 OBB 判定。
            let g = ColliderGeom::from_collider(
                e.transform.pos[0],
                e.transform.pos[1],
                e.transform.yaw,
                c,
            );
            if g.overlaps(&q) {
                out.push(e.id);
            }
        }
    }
    out
}

/// 圆形重叠查询：返回所有与圆 `(cx,cy,r)` 相交的实体 id（含触发器）。
pub fn overlap_circle2d(
    world: &EntityWorld,
    cx: f32,
    cy: f32,
    r: f32,
    mask: u8,
) -> Vec<EntityId> {
    let r = r.abs();
    let q = ColliderGeom {
        cx,
        cy,
        hx: r,
        hy: r,
        angle: 0.0,
        circle: true,
    };
    let mut out = Vec::new();
    for e in &world.entities {
        for c in e.colliders2d.iter().filter(|c| c.enabled) {
            let layer = (c.layer as usize).min(LAYER_COUNT - 1) as u8;
            if (mask & (1u8 << layer)) == 0 {
                continue;
            }
            // 读 solver 写回的物理矩阵（pos+yaw）；旋转盒按 OBB 最近点判定。
            let g = ColliderGeom::from_collider(
                e.transform.pos[0],
                e.transform.pos[1],
                e.transform.yaw,
                c,
            );
            if g.overlaps(&q) {
                out.push(e.id);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{Collider2DComp, EntityKind, Rigidbody2DComp, TilemapComp};

    fn make_world() -> EntityWorld {
        EntityWorld::new("phys2d_test")
    }

    /// 加一个带 AABB 碰撞体的实体；`body` 为 None 时是静态体。
    fn add_box(
        w: &mut EntityWorld,
        name: &str,
        x: f32,
        y: f32,
        sx: f32,
        sy: f32,
        body: Option<Rigidbody2DComp>,
        trigger: bool,
    ) -> EntityId {
        let id = w.insert(name, name, EntityKind::Other);
        let e = w.get_mut(id).unwrap();
        e.transform.pos = [x, y, 0.0];
        e.colliders2d.push(Collider2DComp {
            size_x: sx,
            size_y: sy,
            is_trigger: trigger,
            ..Collider2DComp::default()
        });
        if let Some(b) = body {
            e.bodies2d.push(b);
        }
        id
    }

    fn body_of(w: &EntityWorld, id: EntityId) -> &Rigidbody2DComp {
        &w.get(id).unwrap().bodies2d[0]
    }

    fn pos_y(w: &EntityWorld, id: EntityId) -> f32 {
        w.get(id).unwrap().transform.pos[1]
    }

    fn pos_x(w: &EntityWorld, id: EntityId) -> f32 {
        w.get(id).unwrap().transform.pos[0]
    }

    fn dyn_body() -> Rigidbody2DComp {
        Rigidbody2DComp::default()
    }

    // ── 基础积分 ────────────────────────────────────────────────────

    #[test]
    fn free_fall_one_second_accelerates_downward() {
        let mut w = make_world();
        let id = add_box(&mut w, "faller", 0.0, 10.0, 1.0, 1.0, Some(dyn_body()), false);
        for _ in 0..60 {
            step_world(&mut w, FIXED_DT);
        }
        let b = body_of(&w, id);
        assert!(
            (b.velocity_y - (-GRAVITY)).abs() < 1e-2,
            "1 秒后 vy 应≈-9.81，实际 {}",
            b.velocity_y
        );
        assert!(pos_y(&w, id) < 9.0, "y 应下降，实际 {}", pos_y(&w, id));
    }

    #[test]
    fn dynamic_box_lands_on_static_ground_and_stays() {
        let mut w = make_world();
        add_box(&mut w, "ground", 0.0, 0.0, 10.0, 1.0, None, false);
        let id = add_box(&mut w, "box", 0.0, 5.0, 1.0, 1.0, Some(dyn_body()), false);
        for _ in 0..120 {
            step_world(&mut w, FIXED_DT);
        }
        let y = pos_y(&w, id);
        let b = body_of(&w, id);
        assert!(y >= 1.0 - 1e-3, "盒子穿透地面：y={y}");
        assert!((y - 1.0).abs() < 2e-2, "盒子应停在地面上：y={y}");
        assert!(b.grounded, "落地后 grounded 应为 true");
        assert!(b.velocity_y.abs() < 1e-3, "落地后 vy 应清零：{}", b.velocity_y);
    }

    #[test]
    fn horizontal_movement_stops_at_wall() {
        let mut w = make_world();
        add_box(&mut w, "wall", 2.0, 0.0, 1.0, 4.0, None, false);
        let mut rb = dyn_body();
        rb.velocity_x = 5.0;
        rb.gravity_scale = 0.0;
        let id = add_box(&mut w, "runner", -5.0, 0.0, 1.0, 1.0, Some(rb), false);
        for _ in 0..180 {
            step_world(&mut w, FIXED_DT);
        }
        let x = pos_x(&w, id);
        assert_eq!(body_of(&w, id).velocity_x, 0.0, "撞墙后 vx 应为 0");
        assert!(x <= 1.0 + 1e-3, "盒子穿透墙：x={x}");
        assert!(x > 0.5, "盒子应确实撞到墙：x={x}");
    }

    #[test]
    fn trigger_does_not_block_but_overlap_is_recorded() {
        let mut w = make_world();
        let trig = add_box(&mut w, "trigger", 0.0, 0.0, 1.0, 1.0, None, true);
        let mut rb = dyn_body();
        rb.velocity_x = 4.0;
        rb.gravity_scale = 0.0;
        let dyn_id = add_box(&mut w, "runner", -3.0, 0.0, 1.0, 1.0, Some(rb), false);

        let mut saw = false;
        let mut resolved_x = 0u32;
        for _ in 0..90 {
            let s = step_world(&mut w, FIXED_DT);
            resolved_x += s.resolved_x;
            if s.overlaps.contains(&(dyn_id, trig)) {
                saw = true;
            }
        }
        assert!(saw, "应记录到动态体与触发器的重叠对");
        assert_eq!(resolved_x, 0, "触发器不得产生推出");
        assert!(pos_x(&w, dyn_id) > 0.5, "触发器不应阻挡");
    }

    #[test]
    fn edge_touching_is_not_overlap() {
        let a = Aabb2::from_center_size(0.0, 0.0, 2.0, 2.0);
        let b = Aabb2::from_center_size(2.0, 0.0, 2.0, 2.0);
        assert!(!a.overlaps(&b), "边相接不算重叠");
        let c = Aabb2::from_center_size(0.0, 2.0, 2.0, 2.0);
        assert!(!a.overlaps(&c), "Y 向边相接也不算重叠");
        let d = Aabb2::from_center_size(0.0, 0.0, 2.0, 2.0);
        assert!(a.overlaps(&d), "完全重合应算重叠");
    }

    #[test]
    fn zero_gravity_scale_does_not_fall() {
        let mut w = make_world();
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        let id = add_box(&mut w, "hover", 0.0, 5.0, 1.0, 1.0, Some(rb), false);
        for _ in 0..60 {
            step_world(&mut w, FIXED_DT);
        }
        assert_eq!(pos_y(&w, id), 5.0, "gravity_scale=0 不应下落");
        assert_eq!(body_of(&w, id).velocity_y, 0.0);
        assert!(!body_of(&w, id).grounded);
    }

    #[test]
    fn overlap_query_and_aabb_of_work() {
        let mut w = make_world();
        let a = add_box(&mut w, "a", 0.0, 0.0, 1.0, 1.0, None, false);
        let b = add_box(&mut w, "b", 0.4, 0.0, 1.0, 1.0, None, false);
        let c = add_box(&mut w, "c", 10.0, 10.0, 1.0, 1.0, None, false);
        assert!(overlap_query(&w, a, b));
        assert!(!overlap_query(&w, a, c));
        let ab = aabb_of(&w, a).unwrap();
        assert_eq!(ab.cx, 0.0);
        assert_eq!(ab.hx, 0.5);
    }

    // ── Tilemap 静态障碍 ───────────────────────────────────────────

    /// 加一个 1×1 格的 Tilemap（32px/32ppu）；`origin` 为网格左下角相对实体的偏移。
    fn add_tilemap(
        w: &mut EntityWorld,
        name: &str,
        x: f32,
        y: f32,
        origin_x: f32,
        origin_y: f32,
        tiles: &str,
        enabled: bool,
    ) -> EntityId {
        let id = w.insert(name, name, EntityKind::Other);
        let e = w.get_mut(id).unwrap();
        e.transform.pos = [x, y, 0.0];
        let mut tm = TilemapComp::default();
        tm.tile_w = 32;
        tm.tile_h = 32;
        tm.pixels_per_unit = 32.0;
        tm.origin_x = origin_x;
        tm.origin_y = origin_y;
        tm.tiles = tiles.to_string();
        tm.enabled = enabled;
        e.tilemaps.push(tm);
        id
    }

    #[test]
    fn dynamic_box_lands_on_tile_ground_and_grounds() {
        let mut w = make_world();
        add_tilemap(&mut w, "tile-ground", 0.0, 0.0, 0.0, -0.5, "0", true);
        let id = add_box(&mut w, "box", 0.0, 5.0, 1.0, 1.0, Some(dyn_body()), false);
        for _ in 0..120 {
            step_world(&mut w, FIXED_DT);
        }
        let y = pos_y(&w, id);
        assert!(y >= 1.0 - 1e-3, "盒子穿透瓦片地面：y={y}");
        assert!((y - 1.0).abs() < 2e-2, "盒子应停在瓦片地面上：y={y}");
        assert!(body_of(&w, id).grounded);
    }

    #[test]
    fn horizontal_movement_stops_at_tile_wall() {
        let mut w = make_world();
        add_tilemap(&mut w, "tile-wall", 1.5, 0.0, 0.0, -2.0, "0;0;0;0", true);
        let mut rb = dyn_body();
        rb.velocity_x = 5.0;
        rb.gravity_scale = 0.0;
        let id = add_box(&mut w, "runner", -5.0, 0.0, 1.0, 1.0, Some(rb), false);
        for _ in 0..180 {
            step_world(&mut w, FIXED_DT);
        }
        assert_eq!(body_of(&w, id).velocity_x, 0.0);
        assert!(pos_x(&w, id) <= 1.0 + 1e-3, "盒子穿透瓦片墙：x={}", pos_x(&w, id));
        assert!(pos_x(&w, id) > 0.5, "盒子应确实撞到瓦片墙");
    }

    #[test]
    fn minus_one_tiles_do_not_block() {
        let mut w = make_world();
        add_tilemap(&mut w, "empty-tiles", 0.0, 0.0, 0.0, -0.5, "-1,-1", true);
        let id = add_box(&mut w, "faller", 0.0, 2.0, 1.0, 1.0, Some(dyn_body()), false);
        for _ in 0..60 {
            step_world(&mut w, FIXED_DT);
        }
        assert!(pos_y(&w, id) < 0.0, "-1 瓦片不应产生碰撞");
        assert!(!body_of(&w, id).grounded);
    }

    #[test]
    fn disabled_tilemap_does_not_participate() {
        let mut w = make_world();
        add_tilemap(&mut w, "off-ground", 0.0, 0.0, 0.0, -0.5, "0", false);
        let id = add_box(&mut w, "faller", 0.0, 2.0, 1.0, 1.0, Some(dyn_body()), false);
        for _ in 0..60 {
            step_world(&mut w, FIXED_DT);
        }
        assert!(pos_y(&w, id) < 0.0, "禁用 Tilemap 不应阻挡");
    }

    // ── 触发事件 ───────────────────────────────────────────────────

    fn run_tracked(
        w: &mut EntityWorld,
        state: &mut Physics2DState,
        frames: u32,
        all: &mut TriggerEvents,
    ) {
        for _ in 0..frames {
            let (_stats, ev) = step_world_tracked(w, FIXED_DT, state);
            all.entered.extend(ev.entered);
            all.exited.extend(ev.exited);
            all.stayed.extend(ev.stayed);
            all.transitions.extend(ev.transitions);
            all.contact_entered.extend(ev.contact_entered);
            all.contact_exited.extend(ev.contact_exited);
            all.contact_stayed.extend(ev.contact_stayed);
        }
    }

    #[test]
    fn trigger_enter_reported_once_and_not_repeated_while_staying() {
        let mut w = make_world();
        let trig = add_box(&mut w, "trigger", 0.0, 0.0, 1.0, 1.0, None, true);
        let mut rb = dyn_body();
        rb.velocity_x = 4.0;
        rb.gravity_scale = 0.0;
        let dyn_id = add_box(&mut w, "runner", -3.0, 0.0, 1.0, 1.0, Some(rb), false);
        let pair = (dyn_id, trig);

        let mut state = Physics2DState::default();
        let mut all = TriggerEvents::default();
        run_tracked(&mut w, &mut state, 32, &mut all);
        assert_eq!(
            all.entered.iter().filter(|p| **p == pair).count(),
            1,
            "进入只应报一次 enter"
        );
        run_tracked(&mut w, &mut state, 10, &mut all);
        assert_eq!(
            all.entered.iter().filter(|p| **p == pair).count(),
            1,
            "停留期间不得重复 enter"
        );
        assert!(all.exited.iter().all(|p| *p != pair), "尚未离开不应有 exit");
    }

    #[test]
    fn trigger_exit_reported_once_after_leaving() {
        let mut w = make_world();
        let trig = add_box(&mut w, "trigger", 0.0, 0.0, 1.0, 1.0, None, true);
        let mut rb = dyn_body();
        rb.velocity_x = 4.0;
        rb.gravity_scale = 0.0;
        let dyn_id = add_box(&mut w, "runner", -3.0, 0.0, 1.0, 1.0, Some(rb), false);
        let pair = (dyn_id, trig);

        let mut state = Physics2DState::default();
        let mut all = TriggerEvents::default();
        run_tracked(&mut w, &mut state, 90, &mut all);
        assert_eq!(all.entered.iter().filter(|p| **p == pair).count(), 1);
        assert_eq!(all.exited.iter().filter(|p| **p == pair).count(), 1);
        let enter_pos = all
            .transitions
            .iter()
            .position(|t| t.pair == pair && t.kind == TriggerEventKind::Enter)
            .unwrap();
        let exit_pos = all
            .transitions
            .iter()
            .position(|t| t.pair == pair && t.kind == TriggerEventKind::Exit)
            .unwrap();
        assert!(enter_pos < exit_pos, "enter 必须先于 exit");
    }

    #[test]
    fn trigger_enter_and_exit_within_one_frame_keep_order() {
        let mut w = make_world();
        let trig = add_box(&mut w, "thin", 0.0, 0.0, 0.2, 1.0, None, true);
        let mut rb = dyn_body();
        rb.velocity_x = 40.0;
        rb.gravity_scale = 0.0;
        let dyn_id = add_box(&mut w, "fast", -1.5, 0.0, 1.0, 1.0, Some(rb), false);
        let pair = (dyn_id, trig);

        let mut state = Physics2DState::default();
        let (_stats, events) = step_world_tracked(&mut w, 0.1, &mut state);
        let kinds: Vec<TriggerEventKind> = events
            .transitions
            .iter()
            .filter(|t| t.pair == pair)
            .map(|t| t.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![TriggerEventKind::Enter, TriggerEventKind::Exit],
            "同一帧内进出应按 enter→exit 顺序记录：{kinds:?}"
        );
        assert_eq!(events.entered, vec![pair]);
        assert_eq!(events.exited, vec![pair]);
    }

    #[test]
    fn trigger_stay_reported_once_per_frame_while_overlapping() {
        let mut w = make_world();
        let trig = add_box(&mut w, "zone", 0.0, 0.0, 2.0, 2.0, None, true);
        // 静止体停在触发区里。
        let dyn_id = add_box(&mut w, "idle", 0.0, 0.0, 1.0, 1.0, Some(dyn_body()), false);
        let pair = (dyn_id, trig);

        let mut state = Physics2DState::default();
        let mut all = TriggerEvents::default();
        run_tracked(&mut w, &mut state, 5, &mut all);
        let stays = all.stayed.iter().filter(|p| **p == pair).count();
        assert!(stays >= 3, "停留期间每帧应报一次 stay，实际 {stays}");
        assert_eq!(all.entered.iter().filter(|p| **p == pair).count(), 1);
    }

    // ── 编辑器门控 ─────────────────────────────────────────────────

    #[test]
    fn editor_phys_disabled_path_does_not_step_world() {
        let mut w = make_world();
        let id = add_box(&mut w, "faller", 0.0, 5.0, 1.0, 1.0, Some(dyn_body()), false);
        let before = pos_y(&w, id);
        let out = step_editor_world_if_enabled(&mut w, FIXED_DT, false);
        assert!(out.is_none());
        assert_eq!(pos_y(&w, id), before);
    }

    #[test]
    fn editor_phys_enabled_path_steps_world() {
        let mut w = make_world();
        let id = add_box(&mut w, "faller", 0.0, 5.0, 1.0, 1.0, Some(dyn_body()), false);
        for _ in 0..30 {
            assert!(step_editor_world_if_enabled(&mut w, FIXED_DT, true).is_some());
        }
        assert!(pos_y(&w, id) < 4.0, "启用后应真实推进：{}", pos_y(&w, id));
    }

    // ── P0-1 刚体类型 ──────────────────────────────────────────────

    #[test]
    fn static_body_type_is_not_integrated_and_blocks_dynamic() {
        let mut w = make_world();
        // static 墙体：挂了刚体但 body_type=Static。
        let mut wall_rb = dyn_body();
        wall_rb.body_type = BodyType2D::Static;
        let wall = add_box(&mut w, "static-wall", 0.0, 0.0, 4.0, 1.0, Some(wall_rb), false);
        let box_id = add_box(&mut w, "box", 0.0, 5.0, 1.0, 1.0, Some(dyn_body()), false);
        for _ in 0..120 {
            step_world(&mut w, FIXED_DT);
        }
        assert_eq!(pos_y(&w, wall), 0.0, "static 体不得被重力积分");
        assert!(pos_y(&w, box_id) >= 1.0 - 1e-3, "静态墙应挡住动态体");
        assert!(body_of(&w, box_id).grounded);
    }

    #[test]
    fn kinematic_moves_by_velocity_and_is_not_pushed_by_dynamic() {
        let mut w = make_world();
        let mut kb = dyn_body();
        kb.body_type = BodyType2D::Kinematic;
        kb.gravity_scale = 0.0;
        kb.velocity_x = 2.0;
        let plat = add_box(&mut w, "platform", -3.0, 0.0, 2.0, 0.5, Some(kb), false);
        // 动态体压在平台上（略微重叠，制造推动意图）。
        let box_id = add_box(&mut w, "box", -3.0, 0.35, 1.0, 1.0, Some(dyn_body()), false);
        for _ in 0..30 {
            step_world(&mut w, FIXED_DT);
        }
        let px = pos_x(&w, plat);
        assert!(px > -3.0, "kinematic 应按 velocity 移动：x={px}");
        // 平台速度不被动态体改写（不被反推）。
        assert_eq!(body_of(&w, plat).velocity_x, 2.0, "kinematic 速度不应被动态体改写");
        // 动态体被平台顶起，不得穿进平台内部。
        let py = pos_y(&w, box_id);
        assert!(py > 0.25, "动态体应被平台顶住，不得沉进平台：y={py}");
    }

    #[test]
    fn kinematic_stops_at_static_wall() {
        let mut w = make_world();
        add_box(&mut w, "wall", 2.0, 0.0, 1.0, 4.0, None, false);
        let mut kb = dyn_body();
        kb.body_type = BodyType2D::Kinematic;
        kb.gravity_scale = 0.0;
        kb.velocity_x = 3.0;
        let plat = add_box(&mut w, "platform", 0.0, 0.0, 1.0, 1.0, Some(kb), false);
        for _ in 0..120 {
            step_world(&mut w, FIXED_DT);
        }
        assert!(pos_x(&w, plat) <= 1.0 + 1e-3, "kinematic 应被静态墙挡住");
        assert_eq!(body_of(&w, plat).velocity_x, 0.0, "撞墙后 kinematic 速度应清零");
    }

    #[test]
    fn body_type_field_roundtrips_through_component_schema() {
        use crate::component::{self, ComponentKind, FieldValue};
        let mut w = make_world();
        let id = add_box(&mut w, "probe", 0.0, 0.0, 1.0, 1.0, Some(dyn_body()), false);
        let e = w.get_mut(id).unwrap();
        component::set_field(
            e,
            ComponentKind::Rigidbody2D,
            0,
            "body_type",
            FieldValue::Choice(1),
        )
        .unwrap();
        assert_eq!(
            component::get_field(e, ComponentKind::Rigidbody2D, 0, "body_type"),
            Some(FieldValue::Choice(1))
        );
        assert_eq!(e.bodies2d[0].body_type, BodyType2D::Kinematic);
    }

    // ── P0-2 摩擦 / 弹性 ───────────────────────────────────────────

    #[test]
    fn restitution_makes_body_bounce_back_up() {
        let mut w = make_world();
        let ground = add_box(&mut w, "ground", 0.0, 0.0, 10.0, 1.0, None, false);
        w.get_mut(ground).unwrap().colliders2d[0].restitution = 0.9;
        let id = add_box(&mut w, "ball", 0.0, 5.0, 1.0, 1.0, Some(dyn_body()), false);

        let mut bounced = false;
        for _ in 0..120 {
            step_world(&mut w, FIXED_DT);
            if body_of(&w, id).velocity_y > 1.0 {
                bounced = true;
                break;
            }
        }
        assert!(bounced, "restitution=0.9 的地面应让盒子反弹（vy>0）");
    }

    #[test]
    fn zero_restitution_ground_does_not_bounce() {
        let mut w = make_world();
        add_box(&mut w, "ground", 0.0, 0.0, 10.0, 1.0, None, false);
        let id = add_box(&mut w, "box", 0.0, 3.0, 1.0, 1.0, Some(dyn_body()), false);
        let mut max_up = 0.0f32;
        for _ in 0..120 {
            step_world(&mut w, FIXED_DT);
            max_up = max_up.max(body_of(&w, id).velocity_y);
        }
        assert!(max_up < 0.5, "restitution=0 不应反弹，最大上速 {max_up}");
    }

    #[test]
    fn friction_slows_sliding_box_and_zero_friction_does_not() {
        let mut w = make_world();
        let ground = add_box(&mut w, "ground", 0.0, 0.0, 40.0, 1.0, None, false);
        w.get_mut(ground).unwrap().colliders2d[0].friction = 0.8;
        let mut rb = dyn_body();
        rb.gravity_scale = 1.0;
        rb.velocity_x = 6.0;
        let id = add_box(&mut w, "slider", 0.0, 1.0, 1.0, 1.0, Some(rb), false);
        for _ in 0..60 {
            step_world(&mut w, FIXED_DT);
        }
        let vx = body_of(&w, id).velocity_x;
        assert!(vx < 6.0, "摩擦应削减切向速度，实际 vx={vx}");

        // 无摩擦：同样的初速跑同样帧数，应当还在滑（只剩空气阻尼 0）。
        let mut w2 = make_world();
        let g2 = add_box(&mut w2, "ground", 0.0, 0.0, 40.0, 1.0, None, false);
        w2.get_mut(g2).unwrap().colliders2d[0].friction = 0.0;
        let mut rb2 = dyn_body();
        rb2.velocity_x = 6.0;
        let id2 = add_box(&mut w2, "slider", 0.0, 1.0, 1.0, 1.0, Some(rb2), false);
        for _ in 0..60 {
            step_world(&mut w2, FIXED_DT);
        }
        assert!(
            body_of(&w2, id2).velocity_x > vx,
            "无摩擦应比有摩擦滑得更远：{} vs {vx}",
            body_of(&w2, id2).velocity_x
        );
    }

    // ── P0-5 层 / 掩码 / 矩阵 ──────────────────────────────────────

    #[test]
    fn mask_can_disable_a_pair_entirely() {
        let mut w = make_world();
        let ground = add_box(&mut w, "ground", 0.0, 0.0, 10.0, 1.0, None, false);
        // 地面只在层 0；盒子只找层 1 → 不该碰。
        w.get_mut(ground).unwrap().colliders2d[0].layer = 0;
        w.get_mut(ground).unwrap().colliders2d[0].mask = 0xFF;
        let id = add_box(&mut w, "box", 0.0, 3.0, 1.0, 1.0, Some(dyn_body()), false);
        {
            let c = &mut w.get_mut(id).unwrap().colliders2d[0];
            c.layer = 1;
            c.mask = 0b0000_0010; // 只和层 1 碰
        }
        for _ in 0..90 {
            step_world(&mut w, FIXED_DT);
        }
        assert!(pos_y(&w, id) < 1.0, "掩码不匹配应穿过地面：y={}", pos_y(&w, id));
    }

    #[test]
    fn scene_matrix_can_forbid_layer_pair_and_roundtrips() {
        let mut w = make_world();
        add_box(&mut w, "ground", 0.0, 0.0, 10.0, 1.0, None, false);
        let id = add_box(&mut w, "box", 0.0, 3.0, 1.0, 1.0, Some(dyn_body()), false);
        w.phys2d.forbid(0, 0);
        for _ in 0..90 {
            step_world(&mut w, FIXED_DT);
        }
        assert!(pos_y(&w, id) < 1.0, "矩阵关掉 0-0 后应穿过地面");

        // 存盘行往返
        let mut m = Physics2DWorld::default();
        m.forbid(0, 0);
        m.forbid(2, 3);
        let line = m.to_scene_line();
        let back = Physics2DWorld::from_scene_line(&line).unwrap();
        assert_eq!(m, back, "phys2d 行往返应一致：{line}");
        assert!(line.starts_with("phys2d matrix="));
    }

    #[test]
    fn layers_allow_requires_all_three() {
        let mut m = Physics2DWorld::default();
        assert!(layers_allow(0, 0xFF, 1, 0xFF, &m));
        assert!(!layers_allow(0, 0b0000_0001, 1, 0xFF, &m), "a.mask 不含 b 层");
        assert!(!layers_allow(0, 0xFF, 1, 0b0000_0010, &m), "b.mask 不含 a 层");
        m.forbid(0, 1);
        assert!(!layers_allow(0, 0xFF, 1, 0xFF, &m), "矩阵关掉即不许");
    }

    // ── P0-7 高速穿透 ─────────────────────────────────────────────

    #[test]
    fn thin_wall_high_speed_bullet_does_not_tunnel() {
        let mut w = make_world();
        // 0.25 u 薄墙（= 32ppu 下 8px），x=0。
        add_box(&mut w, "thin-wall", 0.0, 0.0, 0.25, 4.0, None, false);
        // 37.5 u/s = 1200 px/s @32ppu；单帧位移 0.625 u ≫ 墙厚 0.25 u。
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = 37.5;
        let id = add_box(&mut w, "bullet", -3.0, 0.0, 0.4, 0.4, Some(rb), false);
        for _ in 0..60 {
            step_world(&mut w, FIXED_DT);
        }
        let x = pos_x(&w, id);
        assert!(
            x <= -0.125 + 1e-2,
            "子弹穿透了 0.25u 薄墙：x={x}（应为 ≤ -0.125 的墙左侧）"
        );
    }

    #[test]
    fn thirtytwo_px_wall_survives_1200px_s_bullet() {
        let mut w = make_world();
        // 32px 墙 @32ppu = 1.0 u；1200 px/s = 37.5 u/s，单帧 0.625 u < 1.0 u。
        add_box(&mut w, "wall32", 0.0, 0.0, 1.0, 4.0, None, false);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = 37.5;
        let id = add_box(&mut w, "bullet", -3.0, 0.0, 0.4, 0.4, Some(rb), false);
        for _ in 0..60 {
            step_world(&mut w, FIXED_DT);
        }
        let x = pos_x(&w, id);
        assert!(x <= -0.5 + 1e-2, "32px 墙也被穿透：x={x}");
    }

    #[test]
    fn adaptive_substeps_scale_with_speed() {
        let mut w = make_world();
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = 40.0;
        add_box(&mut w, "fast", 0.0, 0.0, 1.0, 1.0, Some(rb), false);
        let stats = step_world(&mut w, FIXED_DT);
        assert!(stats.steps > 1, "高速体应触发自适应子步，实际 steps={}", stats.steps);

        let mut w2 = make_world();
        add_box(&mut w2, "slow", 0.0, 0.0, 1.0, 1.0, Some(dyn_body()), false);
        let stats2 = step_world(&mut w2, FIXED_DT);
        assert_eq!(stats2.steps, 1, "静止体应只切 1 个子步");
    }

    // ── 动态-动态堆叠 ─────────────────────────────────────────────

    #[test]
    fn two_dynamic_boxes_stack_without_overlapping() {
        let mut w = make_world();
        add_box(&mut w, "ground", 0.0, 0.0, 10.0, 1.0, None, false);
        let lower = add_box(&mut w, "lower", 0.0, 2.0, 1.0, 1.0, Some(dyn_body()), false);
        let upper = add_box(&mut w, "upper", 0.0, 5.0, 1.0, 1.0, Some(dyn_body()), false);
        for _ in 0..240 {
            step_world(&mut w, FIXED_DT);
        }
        let (yl, yu) = (pos_y(&w, lower), pos_y(&w, upper));
        assert!(yl >= 1.0 - 1e-2, "下箱应落在地面上：y={yl}");
        assert!(yu > yl + 0.9, "上箱应叠在下箱之上：lower={yl} upper={yu}");
    }

    #[test]
    fn dynamic_contact_events_report_normals() {
        let mut w = make_world();
        let ground = add_box(&mut w, "ground", 0.0, 0.0, 10.0, 1.0, None, false);
        let id = add_box(&mut w, "box", 0.0, 2.0, 1.0, 1.0, Some(dyn_body()), false);
        let mut state = Physics2DState::default();
        let mut enters = Vec::new();
        for _ in 0..120 {
            let (_s, ev) = step_world_tracked(&mut w, FIXED_DT, &mut state);
            enters.extend(ev.contact_entered);
        }
        let hit = enters.iter().find(|e| e.a == id && e.b == ground);
        let hit = hit.expect("落地应报一条 contact_enter");
        assert!((hit.ny - 1.0).abs() < 1e-3, "落地法线应朝上 +Y：{}", hit.ny);
        assert_eq!(hit.nx, 0.0);
    }

    // ── P0-4 查询 ─────────────────────────────────────────────────

    #[test]
    fn raycast2d_hits_nearest_with_normal() {
        let mut w = make_world();
        let near = add_box(&mut w, "near", 2.0, 0.0, 1.0, 1.0, None, false);
        let _far = add_box(&mut w, "far", 6.0, 0.0, 1.0, 1.0, None, false);
        let hit = raycast2d(&w, 0.0, 0.0, 1.0, 0.0, 20.0, 0xFF).expect("应命中近处盒子");
        assert_eq!(hit.entity, near);
        assert!((hit.t - 1.5).abs() < 1e-3, "距离应为 1.5，实际 {}", hit.t);
        assert!((hit.nx + 1.0).abs() < 1e-3, "法线应朝 -X：{}", hit.nx);
        assert!((hit.y - 0.0).abs() < 1e-3);

        // 掩码把层 0 排掉 → 打不到。
        assert!(raycast2d(&w, 0.0, 0.0, 1.0, 0.0, 20.0, 0b0000_0010).is_none());
        // 反向打空。
        assert!(raycast2d(&w, 0.0, 0.0, -1.0, 0.0, 20.0, 0xFF).is_none());
        // 超出 max 距离。
        assert!(raycast2d(&w, 0.0, 0.0, 1.0, 0.0, 1.0, 0xFF).is_none());
    }

    #[test]
    fn raycast2d_hits_circle_collider() {
        let mut w = make_world();
        let id = w.insert("ball", "ball", EntityKind::Other);
        let e = w.get_mut(id).unwrap();
        e.transform.pos = [3.0, 0.0, 0.0];
        e.colliders2d.push(Collider2DComp {
            shape: Collider2DShape::Circle,
            size_x: 2.0,
            size_y: 2.0,
            ..Collider2DComp::default()
        });
        let hit = raycast2d(&w, 0.0, 0.0, 1.0, 0.0, 10.0, 0xFF).expect("应命中圆");
        assert_eq!(hit.entity, id);
        assert!((hit.t - 2.0).abs() < 1e-2, "圆半径 1、圆心 x=3 → t=2，实际 {}", hit.t);
    }

    #[test]
    fn overlap_box_and_circle_queries_return_ids() {
        let mut w = make_world();
        let a = add_box(&mut w, "a", 0.0, 0.0, 1.0, 1.0, None, false);
        let b = add_box(&mut w, "b", 3.0, 0.0, 1.0, 1.0, None, false);

        let boxed = overlap_box2d(&w, 0.0, 0.0, 1.0, 1.0, 0xFF);
        assert!(boxed.contains(&a), "盒查询应含 a：{boxed:?}");
        assert!(!boxed.contains(&b), "盒查询不应含远处的 b");

        let circled = overlap_circle2d(&w, 0.0, 0.0, 1.2, 0xFF);
        assert!(circled.contains(&a), "圆查询应含 a：{circled:?}");
        assert!(!circled.contains(&b));

        let far = overlap_circle2d(&w, 3.0, 0.0, 1.2, 0xFF);
        assert!(far.contains(&b));
    }

    // ── 项1：角速度积分 / 角阻尼 / 锁定 / 惯量 ────────────────────

    /// 加一个圆形碰撞体（`r` 为半径）。
    fn add_circle(
        w: &mut EntityWorld,
        name: &str,
        x: f32,
        y: f32,
        r: f32,
        body: Option<Rigidbody2DComp>,
        trigger: bool,
    ) -> EntityId {
        let id = w.insert(name, name, EntityKind::Other);
        let e = w.get_mut(id).unwrap();
        e.transform.pos = [x, y, 0.0];
        e.colliders2d.push(Collider2DComp {
            shape: Collider2DShape::Circle,
            size_x: r * 2.0,
            size_y: r * 2.0,
            is_trigger: trigger,
            ..Collider2DComp::default()
        });
        if let Some(b) = body {
            e.bodies2d.push(b);
        }
        id
    }

    fn set_yaw(w: &mut EntityWorld, id: EntityId, yaw: f32) {
        w.get_mut(id).unwrap().transform.yaw = yaw;
    }

    #[test]
    fn angular_velocity_integrates_yaw_when_unlocked() {
        let mut w = make_world();
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.lock_rotation = false;
        rb.angular_velocity = 2.0;
        let id = add_box(&mut w, "spin", 0.0, 0.0, 1.0, 1.0, Some(rb), false);

        step_world(&mut w, FIXED_DT);
        let yaw = w.get(id).unwrap().transform.yaw;
        assert!(
            (yaw - 2.0 * FIXED_DT).abs() < 1e-5,
            "未锁定时 yaw 应按 ω·dt 积分，实际 {yaw}"
        );
    }

    #[test]
    fn angular_damping_reduces_omega() {
        let mut w = make_world();
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.lock_rotation = false;
        rb.drag = 1.0;
        rb.angular_velocity = 2.0;
        let id = add_box(&mut w, "spin", 0.0, 0.0, 1.0, 1.0, Some(rb), false);

        step_world(&mut w, FIXED_DT);
        let omega = body_of(&w, id).angular_velocity;
        let expected = 2.0 / (1.0 + FIXED_DT);
        assert!(
            (omega - expected).abs() < 1e-5,
            "角阻尼应按 1/(1+drag·dt) 衰减：{omega} vs {expected}"
        );
    }

    #[test]
    fn locked_rotation_zeroes_omega_and_keeps_yaw() {
        let mut w = make_world();
        let mut rb = dyn_body();
        rb.angular_velocity = 5.0; // lock_rotation 默认 true
        let id = add_box(&mut w, "locked", 0.0, 0.0, 1.0, 1.0, Some(rb), false);
        set_yaw(&mut w, id, 0.5);

        for _ in 0..10 {
            step_world(&mut w, FIXED_DT);
        }
        assert_eq!(
            w.get(id).unwrap().transform.yaw,
            0.5,
            "锁定旋转时 yaw 必须逐字节不变"
        );
        assert_eq!(
            body_of(&w, id).angular_velocity,
            0.0,
            "锁定旋转时角速度必须被清零"
        );
    }

    #[test]
    fn inertia_box_and_circle_use_standard_formulas() {
        assert!(
            (inertia_box(1.0, 2.0, 3.0) - 13.0 / 12.0).abs() < 1e-6,
            "box I=m(w²+h²)/12"
        );
        assert!(
            (inertia_circle(2.0, 1.0) - 1.0).abs() < 1e-6,
            "circle I=m r²/2"
        );
    }

    // ── 项2：旋转体碰撞（OBB SAT + 角冲量）──────────────────────

    #[test]
    fn sliding_rotated_box_gains_clockwise_angular_velocity() {
        let mut w = make_world();
        add_box(&mut w, "ground", 0.0, 0.0, 20.0, 1.0, None, false);
        let mut rb = dyn_body();
        rb.gravity_scale = 1.0;
        rb.lock_rotation = false;
        rb.velocity_x = 6.0;
        let id = add_box(&mut w, "slider", 0.0, 1.2, 1.0, 1.0, Some(rb), false);
        set_yaw(&mut w, id, 0.05);

        let mut saw_negative = false;
        for _ in 0..40 {
            step_world(&mut w, FIXED_DT);
            if body_of(&w, id).angular_velocity < -0.05 {
                saw_negative = true;
            }
        }
        assert!(
            saw_negative,
            "向右滑动的盒子受地面摩擦应产生顺时针（负）角速度"
        );
    }

    #[test]
    fn rotated_box_is_pushed_out_of_static_wall() {
        let mut w = make_world();
        let wall = add_box(&mut w, "wall", 2.0, 0.0, 1.0, 4.0, None, false);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = 4.0;
        rb.lock_rotation = false;
        let id = add_box(&mut w, "rot", 0.0, 0.0, 1.0, 1.0, Some(rb), false);
        set_yaw(&mut w, id, 0.4);

        for _ in 0..120 {
            step_world(&mut w, FIXED_DT);
        }
        let e = w.get(id).unwrap();
        assert!(
            e.transform.pos[0] < 1.5,
            "旋转盒应被墙挡在左侧，x={}",
            e.transform.pos[0]
        );
        let g = ColliderGeom::from_entity(e).unwrap();
        let wg = ColliderGeom::from_entity(w.get(wall).unwrap()).unwrap();
        let depth = g.contact(&wg).map(|c| c.depth).unwrap_or(0.0);
        assert!(depth < 0.05, "旋转盒不应深度穿透墙，残余 {depth}");
    }

    #[test]
    fn circle_depenetrates_rotated_box() {
        let mut w = make_world();
        let plat = add_box(&mut w, "plat", 0.0, 0.0, 10.0, 0.5, None, false);
        set_yaw(&mut w, plat, 0.15);
        let id = add_circle(&mut w, "ball", 0.0, 0.3, 0.5, Some(dyn_body()), false);

        for _ in 0..10 {
            step_world(&mut w, FIXED_DT);
        }
        let g = ColliderGeom::from_entity(w.get(id).unwrap()).unwrap();
        let p = ColliderGeom::from_entity(w.get(plat).unwrap()).unwrap();
        let depth = g.contact(&p).map(|c| c.depth).unwrap_or(0.0);
        assert!(depth < 0.05, "圆应被推出旋转盒，残余穿透 {depth}");
        assert!(pos_y(&w, id) > 0.4, "圆中心应被抬高，y={}", pos_y(&w, id));
    }

    #[test]
    fn two_circles_separate_after_overlap() {
        let mut w = make_world();
        let a = add_circle(&mut w, "a", -0.3, 0.0, 0.5, Some(dyn_body()), false);
        let b = add_circle(&mut w, "b", 0.3, 0.0, 0.5, Some(dyn_body()), false);

        for _ in 0..30 {
            step_world(&mut w, FIXED_DT);
        }
        let ga = ColliderGeom::from_entity(w.get(a).unwrap()).unwrap();
        let gb = ColliderGeom::from_entity(w.get(b).unwrap()).unwrap();
        let depth = ga.contact(&gb).map(|c| c.depth).unwrap_or(0.0);
        assert!(depth < 0.05, "两圆不应深度重叠，残余 {depth}");
        assert!(
            pos_x(&w, b) - pos_x(&w, a) > 0.9,
            "两圆应被分开，dx={}",
            pos_x(&w, b) - pos_x(&w, a)
        );
    }

    // ── 项3：CCD 连续碰撞检测 ─────────────────────────────────────

    fn ccd_world(ccd: bool) -> EntityWorld {
        let mut w = make_world();
        add_box(&mut w, "thin-wall", 0.0, 0.0, 0.1, 6.0, None, false);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = 600.0;
        rb.ccd = ccd;
        add_box(&mut w, "bullet", -5.0, 0.0, 0.4, 0.4, Some(rb), false);
        w
    }

    #[test]
    fn ccd_false_tunnels_through_thin_wall() {
        let mut w = ccd_world(false);
        let bullet = w
            .entities
            .iter()
            .find(|e| e.name == "bullet")
            .unwrap()
            .id;
        for _ in 0..30 {
            step_world(&mut w, FIXED_DT);
        }
        let x = pos_x(&w, bullet);
        assert!(x > 0.3, "ccd=false 高速子弹应穿透薄墙到右侧，x={x}");
    }

    #[test]
    fn ccd_true_stops_at_thin_wall() {
        let mut w = ccd_world(true);
        let bullet = w
            .entities
            .iter()
            .find(|e| e.name == "bullet")
            .unwrap()
            .id;
        for _ in 0..30 {
            step_world(&mut w, FIXED_DT);
        }
        let x = pos_x(&w, bullet);
        assert!(x < -0.1, "ccd=true 应在墙左侧截停，x={x}");
        assert_eq!(body_of(&w, bullet).velocity_x, 0.0, "截停后 vx 应清零");
    }

    // ── 项4：动态-动态 Coulomb 摩擦 ───────────────────────────────

    #[test]
    fn dynamic_dynamic_friction_reduces_tangential_relative_velocity() {
        fn run(mu_a: f32, mu_b: f32) -> (f32, f32) {
            let mut w = make_world();
            let mut ra = dyn_body();
            ra.gravity_scale = 0.0;
            ra.velocity_x = 8.0;
            ra.velocity_y = 1.0;
            let a = add_box(&mut w, "a", -2.0, 0.0, 1.0, 2.0, Some(ra), false);
            let mut rb = dyn_body();
            rb.gravity_scale = 0.0;
            rb.velocity_x = -8.0;
            rb.velocity_y = -1.0;
            let b = add_box(&mut w, "b", 2.0, 0.0, 1.0, 2.0, Some(rb), false);
            w.get_mut(a).unwrap().colliders2d[0].friction = mu_a;
            w.get_mut(b).unwrap().colliders2d[0].friction = mu_b;
            for _ in 0..20 {
                step_world(&mut w, FIXED_DT);
            }
            (
                body_of(&w, a).velocity_y,
                body_of(&w, b).velocity_y,
            )
        }

        let (ya, yb) = run(1.0, 1.0);
        assert!(
            (ya - yb).abs() < 0.5,
            "高摩擦应消除切向相对速度：ya={ya} yb={yb}"
        );

        let (ya0, yb0) = run(0.0, 0.0);
        assert!(
            (ya0 - yb0).abs() > 1.5,
            "零摩擦应保留切向相对速度：ya={ya0} yb={yb0}"
        );
    }

    // ── 项5：circle 推出 + trigger 三层 ───────────────────────────

    #[test]
    fn dynamic_circle_rests_on_ground() {
        let mut w = make_world();
        add_box(&mut w, "ground", 0.0, 0.0, 10.0, 1.0, None, false);
        let id = add_circle(&mut w, "ball", 0.0, 3.0, 0.5, Some(dyn_body()), false);
        for _ in 0..180 {
            step_world(&mut w, FIXED_DT);
        }
        let y = pos_y(&w, id);
        assert!((y - 1.0).abs() < 0.05, "圆应停在地面上 y≈1.0，实际 {y}");
        assert!(body_of(&w, id).grounded);
    }

    #[test]
    fn circle_trigger_covers_circle_box_and_circle_circle() {
        // 三个独立场景：圆动态体 vs 圆触发器、圆 vs 盒触发器、盒 vs 圆触发器。
        fn scenario(ball_circle: bool, trig_circle: bool) -> (EntityId, EntityId, EntityWorld) {
            let mut w = make_world();
            let trig = if trig_circle {
                add_circle(&mut w, "zone", 0.0, 0.0, 1.0, None, true)
            } else {
                add_box(&mut w, "zone", 0.0, 0.0, 2.0, 2.0, None, true)
            };
            let mut rb = dyn_body();
            rb.gravity_scale = 0.0;
            rb.velocity_x = 4.0;
            let ball = if ball_circle {
                add_circle(&mut w, "ball", -3.0, 0.0, 0.5, Some(rb), false)
            } else {
                add_box(&mut w, "ball", -3.0, 0.0, 1.0, 1.0, Some(rb), false)
            };
            (ball, trig, w)
        }

        for (bc, tc) in [(true, true), (true, false), (false, true)] {
            let (ball, trig, mut w) = scenario(bc, tc);
            let mut state = Physics2DState::default();
            let mut entered = 0usize;
            for _ in 0..90 {
                let (_s, ev) = step_world_tracked(&mut w, FIXED_DT, &mut state);
                entered += ev
                    .entered
                    .iter()
                    .filter(|p| p.0 == ball && p.1 == trig)
                    .count();
            }
            assert_eq!(
                entered, 1,
                "circle={bc} trigger={tc} 应恰好进入一次"
            );
        }
    }

    // ── 项6：查询读物理矩阵（旋转 OBB / offset / 写回位姿）────────

    #[test]
    fn rotated_box_query_uses_obb_and_rotated_offset() {
        let mut w = make_world();
        // 零偏移旋转盒：长轴 45°，2×0.5。
        let id = w.insert("rot", "rot", EntityKind::Other);
        {
            let e = w.get_mut(id).unwrap();
            e.transform.pos = [0.0, 0.0, 0.0];
            e.transform.yaw = std::f32::consts::FRAC_PI_4;
            e.colliders2d.push(Collider2DComp {
                size_x: 2.0,
                size_y: 0.5,
                ..Collider2DComp::default()
            });
        }
        // 中心命中。
        let center = overlap_box2d(&w, 0.0, 0.0, 0.05, 0.05, 0xFF);
        assert!(center.contains(&id), "旋转盒中心应被查到");

        // 世界 AABB 角点 (0.88,0.88) 落在旋转薄盒长轴端点之外，不应命中。
        let corner = overlap_box2d(&w, 0.88, 0.88, 0.02, 0.02, 0xFF);
        assert!(
            !corner.contains(&id),
            "AABB 角点不在旋转 OBB 内，不应命中：{corner:?}"
        );

        // 沿局部 +X（45°）射线应命中。
        let hit = raycast2d(&w, 0.0, 0.0, 1.0, 1.0, 10.0, 0xFF);
        assert!(hit.is_some(), "沿旋转盒长轴的射线应命中");

        // 带 offset 的旋转盒：offset=(1,0) 旋转后中心在 (cos45,sin45)。
        let off = w.insert("off", "off", EntityKind::Other);
        {
            let e = w.get_mut(off).unwrap();
            e.transform.pos = [0.0, 0.0, 0.0];
            e.transform.yaw = std::f32::consts::FRAC_PI_4;
            e.colliders2d.push(Collider2DComp {
                size_x: 1.0,
                size_y: 1.0,
                offset_x: 1.0,
                offset_y: 0.0,
                ..Collider2DComp::default()
            });
        }
        let moved = overlap_box2d(&w, 0.707, 0.707, 0.05, 0.05, 0xFF);
        assert!(
            moved.contains(&off),
            "旋转 offset 后的中心应被查到：{moved:?}"
        );
    }

    #[test]
    fn query_reflects_solver_writeback_position() {
        let mut w = make_world();
        add_box(&mut w, "wall", 3.0, 0.0, 1.0, 4.0, None, false);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = 2.0;
        let id = add_box(&mut w, "mover", 0.0, 0.0, 1.0, 1.0, Some(rb), false);

        for _ in 0..30 {
            step_world(&mut w, FIXED_DT);
        }
        let x = pos_x(&w, id);
        assert!(x > 1.0, "盒子应已向右移动，x={x}");

        // 射线从原点 +X 应打到移动后盒子的左表面（约 x=1.5），而非初始 0.5。
        let hit = raycast2d(&w, 0.0, 0.0, 1.0, 0.0, 20.0, 0xFF).expect("应命中");
        assert!(
            (hit.t - (x - 0.5)).abs() < 0.05,
            "查询应基于写回位姿，t={} 期望≈{}",
            hit.t,
            x - 0.5
        );
    }

    // ── 项11：动态-动态 CCD（TOI + 帧末截停）──────────────────────

    fn circle_geom(r: f32) -> ColliderGeom {
        ColliderGeom {
            cx: 0.0,
            cy: 0.0,
            hx: r,
            hy: r,
            angle: 0.0,
            circle: true,
        }
    }

    fn box_geom(hx: f32, hy: f32, angle: f32) -> ColliderGeom {
        ColliderGeom {
            cx: 0.0,
            cy: 0.0,
            hx,
            hy,
            angle,
            circle: false,
        }
    }

    #[test]
    fn dynamic_pair_toi_headon_circles_exact_time_and_normal() {
        let ga = circle_geom(0.5);
        let gb = circle_geom(0.5);
        // A=-1 向右 10，B=+1 向左 10；接触时中心距 1，相对闭合 20 → t=0.05s。
        let hit = dynamic_pair_toi(
            (-1.0, 0.0),
            (10.0, 0.0),
            (1.0, 0.0),
            (-10.0, 0.0),
            &ga,
            &gb,
            0.1,
        )
        .expect("相向圆应在窗口内接触");
        assert!((hit.time - 0.05).abs() < 1e-5, "time={}", hit.time);
        assert!((hit.t - 0.5).abs() < 1e-5, "t={}", hit.t);
        // A 在左、B 在右：法线 B→A 为 -X。
        assert!((hit.nx + 1.0).abs() < 1e-5, "nx={}", hit.nx);
        assert!(hit.ny.abs() < 1e-5);
        assert!(hit.px.abs() < 1e-5 && hit.py.abs() < 1e-5, "接触点应在原点");
    }

    #[test]
    fn dynamic_pair_toi_chase_only_hits_after_catch() {
        let ga = circle_geom(0.5);
        let gb = circle_geom(0.5);
        // A 在后（左）10，B 在前（右）2；中心距 5，接触距离 1 → 0.5s 追上。
        assert!(
            dynamic_pair_toi(
                (0.0, 0.0),
                (10.0, 0.0),
                (5.0, 0.0),
                (2.0, 0.0),
                &ga,
                &gb,
                0.1
            )
            .is_none(),
            "0.1s 内不应追上"
        );
        assert!(
            dynamic_pair_toi(
                (0.0, 0.0),
                (10.0, 0.0),
                (5.0, 0.0),
                (2.0, 0.0),
                &ga,
                &gb,
                0.4
            )
            .is_none(),
            "0.4s 仍未追上"
        );
        let hit = dynamic_pair_toi(
            (0.0, 0.0),
            (10.0, 0.0),
            (5.0, 0.0),
            (2.0, 0.0),
            &ga,
            &gb,
            0.6,
        )
        .expect("0.6s 内应已追上");
        assert!((hit.time - 0.5).abs() < 1e-5, "time={}", hit.time);
        assert!((hit.nx + 1.0).abs() < 1e-5, "追及时法线仍为 B→A（-X）：{}", hit.nx);
    }

    #[test]
    fn dynamic_pair_toi_parallel_and_offset_trajectories_miss() {
        let ga = circle_geom(0.5);
        let gb = circle_geom(0.5);
        // 同速平行、Y 间距 2 > 直径 1。
        assert!(
            dynamic_pair_toi(
                (0.0, 0.0),
                (10.0, 0.0),
                (0.0, 2.0),
                (10.0, 0.0),
                &ga,
                &gb,
                1.0
            )
            .is_none()
        );
        // 轨迹在 X 上相交但 Y 错开 1.5（>1），且 B 静止。
        assert!(
            dynamic_pair_toi(
                (-5.0, 0.0),
                (10.0, 0.0),
                (0.0, 1.5),
                (0.0, 0.0),
                &ga,
                &gb,
                1.0
            )
            .is_none()
        );
        // 相向但 Y 错开 1.2。
        assert!(
            dynamic_pair_toi(
                (-5.0, 0.0),
                (10.0, 0.0),
                (5.0, 1.2),
                (-10.0, 0.0),
                &ga,
                &gb,
                0.5
            )
            .is_none()
        );
    }

    #[test]
    fn dynamic_pair_toi_rotated_boxes_use_conservative_circles() {
        let ga = box_geom(0.5, 0.5, 0.3);
        let gb = box_geom(0.5, 0.5, -0.2);
        // 外接圆半径 sqrt(0.5²+0.5²)≈0.7071，接触距离≈1.4142；
        // 初始中心距 4、相对速度 20 → t≈(4-1.4142)/20≈0.1293s。
        let hit = dynamic_pair_toi(
            (-2.0, 0.0),
            (10.0, 0.0),
            (2.0, 0.0),
            (-10.0, 0.0),
            &ga,
            &gb,
            0.2,
        )
        .expect("相向旋转盒应在窗口内被保守扫掠命中");
        assert!(
            (hit.time - 0.1293).abs() < 1e-3,
            "保守 TOI 应≈0.1293，实际 {}",
            hit.time
        );
        // 平行错位（Y=3）不碰。
        assert!(
            dynamic_pair_toi(
                (0.0, 0.0),
                (10.0, 0.0),
                (0.0, 3.0),
                (10.0, 0.0),
                &ga,
                &gb,
                1.0
            )
            .is_none()
        );
    }

    #[test]
    fn dynamic_dynamic_headon_circles_stop_at_contact_without_tunneling() {
        let mut w = make_world();
        let mut ra = dyn_body();
        ra.gravity_scale = 0.0;
        ra.velocity_x = 1200.0;
        ra.ccd = true;
        let a = add_circle(&mut w, "a", -0.6, 0.0, 0.5, Some(ra), false);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = -1200.0;
        rb.ccd = true;
        let b = add_circle(&mut w, "b", 0.6, 0.0, 0.5, Some(rb), false);

        step_world(&mut w, FIXED_DT);

        let (xa, xb) = (pos_x(&w, a), pos_x(&w, b));
        assert!(xa < xb, "不得交换左右顺序（隧穿）：xa={xa} xb={xb}");
        let gap = xb - xa;
        assert!(
            (gap - 1.0).abs() < 0.05,
            "应在接触距离 1.0 附近分离，实际 gap={gap}"
        );
        assert!(
            (-0.7..-0.3).contains(&xa),
            "A 应停在接触点 x≈-0.5 附近，实际 {xa}"
        );
        assert!(
            (0.3..0.7).contains(&xb),
            "B 应停在接触点 x≈0.5 附近，实际 {xb}"
        );
        assert!(
            body_of(&w, a).velocity_x.abs() < 1.0,
            "等质量非弹性碰撞后 A 应近静止：{}",
            body_of(&w, a).velocity_x
        );
        assert!(
            body_of(&w, b).velocity_x.abs() < 1.0,
            "等质量非弹性碰撞后 B 应近静止：{}",
            body_of(&w, b).velocity_x
        );
    }

    #[test]
    fn dynamic_dynamic_ccd_tunneled_pair_emits_contact_enter() {
        // 1200u/s 相向：16 个子步内相对位移仍大于直径，离散窄相全程不记录接触；
        // 帧末 CCD 在 TOI 截停后必须补发恰好一条 contact_entered，并把该对写入
        // 帧末/帧级接触记忆，法线为 B→A（A 在左时为 -X）。
        let mut w = make_world();
        let mut ra = dyn_body();
        ra.gravity_scale = 0.0;
        ra.velocity_x = 1200.0;
        ra.ccd = true;
        let a = add_circle(&mut w, "a", -0.6, 0.0, 0.5, Some(ra), false);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = -1200.0;
        rb.ccd = true;
        let b = add_circle(&mut w, "b", 0.6, 0.0, 0.5, Some(rb), false);

        let mut state = Physics2DState::default();
        let (_stats, events) = step_world_tracked(&mut w, FIXED_DT, &mut state);

        let enters: Vec<_> = events
            .contact_entered
            .iter()
            .filter(|e| (e.a, e.b) == (a, b))
            .collect();
        assert_eq!(
            enters.len(),
            1,
            "高速隧穿被 CCD 截停后应补发恰好一次进入事件，实际 {:?}",
            events.contact_entered
        );
        let edge = enters[0];
        assert_eq!(edge.kind, TriggerEventKind::Enter);
        assert!(
            (edge.nx + 1.0).abs() < 1e-4 && edge.ny.abs() < 1e-4,
            "法线应为 B→A 的 -X：nx={} ny={}",
            edge.nx,
            edge.ny
        );
        assert!(
            state.last_contacts.contains(&(a, b)),
            "帧末接触集合应包含 CCD 截停对"
        );
        assert!(
            state.frame_last_contacts.contains(&(a, b)),
            "帧级接触记忆应包含 CCD 截停对"
        );
        assert_eq!(
            events
                .contact_transitions
                .iter()
                .filter(|t| (t.edge.a, t.edge.b) == (a, b))
                .count(),
            1,
            "contact_transitions 也应记录这一次进入"
        );
    }

    #[test]
    fn dynamic_dynamic_discrete_contact_does_not_duplicate_ccd_enter() {
        // 低速、子步可捕获：离散求解器已在帧内发过 enter 并把对留在帧末集合，
        // CCD 后处理不得再补发第二条进入事件。
        let mut w = make_world();
        let mut ra = dyn_body();
        ra.gravity_scale = 0.0;
        ra.velocity_x = 10.0;
        ra.ccd = true;
        let a = add_circle(&mut w, "a", -0.6, 0.0, 0.5, Some(ra), false);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = -10.0;
        rb.ccd = true;
        let b = add_circle(&mut w, "b", 0.6, 0.0, 0.5, Some(rb), false);

        let mut state = Physics2DState::default();
        let (_stats, events) = step_world_tracked(&mut w, FIXED_DT, &mut state);

        assert!(
            state.last_contacts.contains(&(a, b)),
            "离散求解后该对应在帧末接触集合中"
        );
        let enter_count = events
            .contact_entered
            .iter()
            .filter(|e| (e.a, e.b) == (a, b))
            .count();
        assert_eq!(
            enter_count, 1,
            "离散已发 enter 时 CCD 不得重复补发，实际 {enter_count}"
        );
    }

    #[test]
    fn dynamic_dynamic_chase_only_collides_when_caught() {
        let mut w = make_world();
        let mut ra = dyn_body();
        ra.gravity_scale = 0.0;
        ra.velocity_x = 8.0;
        ra.ccd = true;
        let a = add_circle(&mut w, "a", -2.0, 0.0, 0.5, Some(ra), false);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = 2.0;
        rb.ccd = true;
        let b = add_circle(&mut w, "b", 0.0, 0.0, 0.5, Some(rb), false);

        let mut state = Physics2DState::default();
        let mut entered = 0usize;
        for _ in 0..60 {
            let (_s, ev) = step_world_tracked(&mut w, FIXED_DT, &mut state);
            entered += ev
                .contact_entered
                .iter()
                .filter(|e| e.a == a && e.b == b)
                .count();
        }

        let (xa, xb) = (pos_x(&w, a), pos_x(&w, b));
        assert!(xa < xb, "追上后不得穿过：xa={xa} xb={xb}");
        assert!(xb - xa > 0.9, "接触后应保持约一个直径间距：{}", xb - xa);
        assert!(entered >= 1, "追上时应产生接触进入事件");
        // 等质量、e=0：A 8→5，B 2→5（切向无相对速度，摩擦不参与）。
        assert!(
            (body_of(&w, a).velocity_x - 5.0).abs() < 0.5,
            "A 应被减速到≈5：{}",
            body_of(&w, a).velocity_x
        );
        assert!(
            (body_of(&w, b).velocity_x - 5.0).abs() < 0.5,
            "B 应被加速到≈5：{}",
            body_of(&w, b).velocity_x
        );
    }

    #[test]
    fn dynamic_dynamic_parallel_fast_bodies_never_collide() {
        let mut w = make_world();
        let mut ra = dyn_body();
        ra.gravity_scale = 0.0;
        ra.velocity_x = 100.0;
        ra.ccd = true;
        let a = add_circle(&mut w, "a", -5.0, 0.0, 0.5, Some(ra), false);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = 100.0;
        rb.ccd = true;
        let b = add_circle(&mut w, "b", -5.0, 2.0, 0.5, Some(rb), false);

        let mut pair_resolves = 0u32;
        for _ in 0..30 {
            let s = step_world(&mut w, FIXED_DT);
            pair_resolves += s.pair_resolves;
        }
        assert_eq!(pair_resolves, 0, "平行错位轨迹不应有动态-动态解算");
        assert!(pos_y(&w, a).abs() < 1e-6);
        assert!((pos_y(&w, b) - 2.0).abs() < 1e-6);
    }

    #[test]
    fn ccd_circle_vs_static_wall_stops_like_box() {
        // 一静一动：圆 vs 薄墙，在子步可捕获的速度下停在墙左侧（不隧穿）。
        // 注：极端速度（单步位移超过接触窗口）时圆的"深穿透兜底"会把它推到墙
        // 另一侧并清零速度，这是既有通用求解器行为；帧末 CCD 只在速度仍接近时
        // 截停，与 box 静态 CCD 同口径。
        let mut w = make_world();
        add_box(&mut w, "wall", 0.0, 0.0, 0.1, 6.0, None, false);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = 200.0;
        rb.ccd = true;
        let ball = add_circle(&mut w, "ball", -5.0, 0.0, 0.5, Some(rb), false);

        for _ in 0..30 {
            step_world(&mut w, FIXED_DT);
        }
        let x = pos_x(&w, ball);
        assert!(x < -0.4, "圆应在墙左侧截停（半径 0.5+墙半厚 0.05）：x={x}");
        assert_eq!(body_of(&w, ball).velocity_x, 0.0);
    }

    #[test]
    fn dynamic_dynamic_rotated_boxes_separate_after_headon() {
        // 旋转 OBB 动态-动态：中等速度（子步可捕获）相向碰撞后不交换顺序、
        // 不深度穿透。连续 TOI 的保守口径由 dynamic_pair_toi_rotated_boxes 覆盖。
        let mut w = make_world();
        let mut ra = dyn_body();
        ra.gravity_scale = 0.0;
        ra.velocity_x = 20.0;
        ra.ccd = true;
        let a = add_box(&mut w, "a", -1.2, 0.0, 1.0, 1.0, Some(ra), false);
        set_yaw(&mut w, a, 0.3);
        let mut rb = dyn_body();
        rb.gravity_scale = 0.0;
        rb.velocity_x = -20.0;
        rb.ccd = true;
        let b = add_box(&mut w, "b", 1.2, 0.0, 1.0, 1.0, Some(rb), false);
        set_yaw(&mut w, b, -0.2);

        for _ in 0..60 {
            step_world(&mut w, FIXED_DT);
        }

        let (xa, xb) = (pos_x(&w, a), pos_x(&w, b));
        assert!(xa < xb, "旋转盒不得交换左右顺序：xa={xa} xb={xb}");
        let ga = ColliderGeom::from_entity(w.get(a).unwrap()).unwrap();
        let gb = ColliderGeom::from_entity(w.get(b).unwrap()).unwrap();
        let depth = ga.contact(&gb).map(|c| c.depth).unwrap_or(0.0);
        assert!(depth < 0.05, "碰撞后不应深度穿透，depth={depth}");
    }
}
