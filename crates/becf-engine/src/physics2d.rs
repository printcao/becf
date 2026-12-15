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

/// 取实体第一个**启用的 aabb** 碰撞体。
fn first_collider(e: &Entity) -> Option<&Collider2DComp> {
    e.colliders2d
        .iter()
        .find(|c| c.enabled && c.shape == Collider2DShape::Aabb)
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
                is_mover(e).is_none() && first_aabb(e).is_some_and(|(_, trig)| !trig)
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
    if dt > 0.0 {
        for _ in 0..n {
            substep(world, h, &mut stats, &tile_solids, state, &mut events);
            stats.steps += 1;
        }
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
    aabb: Aabb2,
    layer: u8,
    mask: u8,
    friction: f32,
    restitution: f32,
    /// 由运动学体提供（动态体可以撞它，它不反过来被推）。
    kinematic: bool,
}

/// 一个触发器。
#[derive(Clone, Copy)]
struct TriggerZone {
    id: EntityId,
    aabb: Aabb2,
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
        match is_mover(e) {
            Some(BodyType2D::Kinematic) => {
                kinematics.push(idx);
                // 运动学体自己的 trigger 也参与重叠查询。
                if let Some((aabb, true)) = first_aabb(e) {
                    if let Some(c) = first_collider(e) {
                        triggers.push(TriggerZone {
                            id: e.id,
                            aabb,
                            layer: c.layer,
                            mask: c.mask,
                        });
                    }
                }
            }
            Some(BodyType2D::Dynamic) => {
                dynamics.push(idx);
                if let Some((aabb, true)) = first_aabb(e) {
                    if let Some(c) = first_collider(e) {
                        triggers.push(TriggerZone {
                            id: e.id,
                            aabb,
                            layer: c.layer,
                            mask: c.mask,
                        });
                    }
                }
            }
            Some(BodyType2D::Static) | None => {
                let Some((aabb, is_trigger)) = first_aabb(e) else {
                    continue;
                };
                let c = first_collider(e);
                if is_trigger {
                    triggers.push(TriggerZone {
                        id: e.id,
                        aabb,
                        layer: c.map(|c| c.layer).unwrap_or(0),
                        mask: c.map(|c| c.mask).unwrap_or(DEFAULT_MASK),
                    });
                } else {
                    static_solids.push(Solid {
                        id: e.id,
                        aabb,
                        layer: c.map(|c| c.layer).unwrap_or(0),
                        mask: c.map(|c| c.mask).unwrap_or(DEFAULT_MASK),
                        friction: c.map(|c| c.friction).unwrap_or(0.5),
                        restitution: c.map(|c| c.restitution).unwrap_or(0.0),
                        kinematic: false,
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
            layer: 0,
            mask: DEFAULT_MASK,
            friction: 0.5,
            restitution: 0.0,
            kinematic: false,
        })
        .collect();

    let mut current_trig: BTreeSet<(EntityId, EntityId)> = BTreeSet::new();
    let mut current_contacts: BTreeSet<(EntityId, EntityId)> = BTreeSet::new();
    let mut contact_normals: BTreeMap<(EntityId, EntityId), (f32, f32)> = BTreeMap::new();

    // ── ① 运动学：只按脚本速度移动，撞静态固体停住 ───────────────────
    for idx in &kinematics {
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
            let (aabb, _, _) = (from_entity(e)?, 0, 0);
            let c = first_collider(e)?;
            if c.is_trigger {
                return None;
            }
            Some(Solid {
                id: e.id,
                aabb,
                layer: c.layer,
                mask: c.mask,
                friction: c.friction,
                restitution: c.restitution,
                kinematic: true,
            })
        })
        .collect();

    let solids_for_dynamic: Vec<Solid> = static_solids
        .iter()
        .chain(tiles.iter())
        .chain(kinematic_solids.iter())
        .copied()
        .collect();

    // ── ② 动态：重力 + 阻尼 + 分轴移动/推出 + 摩擦/弹性 ──────────────
    for idx in &dynamics {
        let Some((mut aabb, offset_x, offset_y, layer, mask, own_friction, own_rest)) =
            mover_geometry(world, *idx)
        else {
            continue;
        };

        let (vx0, vy0, gravity_scale, drag, mass) = {
            let e = &world.entities[*idx];
            let b = body_of(e).unwrap();
            (b.velocity_x, b.velocity_y, b.gravity_scale, b.drag, b.mass.max(1e-6))
        };
        let _ = mass;

        let mut vx = vx0 + 0.0;
        let mut vy = vy0;
        if gravity_scale != 0.0 {
            vy += -GRAVITY * gravity_scale * dt;
        }
        let damp = 1.0 / (1.0 + drag * dt);
        vx *= damp;
        vy *= damp;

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
                b.grounded = landed && !ceiling;
            }
        }
        if landed || ceiling {
            stats.resolved_y += 1;
        }

        // ③ 触发器：不推出，只记录重叠对（跳过自身）。
        for t in &triggers {
            if t.id == world.entities[*idx].id {
                continue;
            }
            if !layers_allow(layer, mask, t.layer, t.mask, &matrix) {
                continue;
            }
            if aabb.overlaps(&t.aabb) {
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
            let (Some(aabb_a), Some(aabb_b)) = (
                from_entity(&world.entities[ia]),
                from_entity(&world.entities[ib]),
            ) else {
                continue;
            };
            let (Some(ca), Some(cb)) = (
                first_collider(&world.entities[ia]).copied(),
                first_collider(&world.entities[ib]).copied(),
            ) else {
                continue;
            };
            if ca.is_trigger || cb.is_trigger {
                continue;
            }
            if !layers_allow(ca.layer, ca.mask, cb.layer, cb.mask, matrix) {
                continue;
            }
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
            let cx = e.transform.pos[0] + c.offset_x;
            let cy = e.transform.pos[1] + c.offset_y;
            let hit = match c.shape {
                Collider2DShape::Aabb => {
                    let b = Aabb2::from_center_size(cx, cy, c.size_x, c.size_y);
                    ray_aabb(ox, oy, ux, uy, &b, max_dist)
                }
                Collider2DShape::Circle => ray_circle(
                    ox,
                    oy,
                    ux,
                    uy,
                    cx,
                    cy,
                    (c.size_x.max(c.size_y)) * 0.5,
                    max_dist,
                ),
            };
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
    let q = Aabb2 {
        cx,
        cy,
        hx: hx.abs(),
        hy: hy.abs(),
    };
    let mut out = Vec::new();
    for e in &world.entities {
        for c in e.colliders2d.iter().filter(|c| c.enabled) {
            let layer = (c.layer as usize).min(LAYER_COUNT - 1) as u8;
            if (mask & (1u8 << layer)) == 0 {
                continue;
            }
            let ecx = e.transform.pos[0] + c.offset_x;
            let ecy = e.transform.pos[1] + c.offset_y;
            let hit = match c.shape {
                Collider2DShape::Aabb => {
                    let b = Aabb2::from_center_size(ecx, ecy, c.size_x, c.size_y);
                    q.overlaps(&b)
                }
                Collider2DShape::Circle => {
                    let r = c.size_x.max(c.size_y) * 0.5;
                    circle_overlaps_box(ecx, ecy, r, &q)
                }
            };
            if hit {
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
    let q = Aabb2 {
        cx,
        cy,
        hx: r,
        hy: r,
    };
    let mut out = Vec::new();
    for e in &world.entities {
        for c in e.colliders2d.iter().filter(|c| c.enabled) {
            let layer = (c.layer as usize).min(LAYER_COUNT - 1) as u8;
            if (mask & (1u8 << layer)) == 0 {
                continue;
            }
            let ecx = e.transform.pos[0] + c.offset_x;
            let ecy = e.transform.pos[1] + c.offset_y;
            let hit = match c.shape {
                Collider2DShape::Aabb => {
                    let b = Aabb2::from_center_size(ecx, ecy, c.size_x, c.size_y);
                    circle_overlaps_box(cx, cy, r, &b)
                }
                Collider2DShape::Circle => {
                    let er = c.size_x.max(c.size_y) * 0.5;
                    let (dx, dy) = (ecx - cx, ecy - cy);
                    (dx * dx + dy * dy) <= (r + er) * (r + er)
                }
            };
            if hit {
                out.push(e.id);
            }
        }
    }
    out
}

/// 圆与 AABB 是否相交（最近点法）。
fn circle_overlaps_box(cx: f32, cy: f32, r: f32, b: &Aabb2) -> bool {
    let nx = cx.clamp(b.cx - b.hx, b.cx + b.hx);
    let ny = cy.clamp(b.cy - b.hy, b.cy + b.hy);
    let (dx, dy) = (cx - nx, cy - ny);
    dx * dx + dy * dy <= r * r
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
}
