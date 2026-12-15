//! 玩家物理运行时（P0-PHYS，2026-12-13）。
//!
//! ## 口径（不伪造 Unity/PhysX）
//!
//! 本模块是**自研的定点步长刚体求解器**，只做“盒子/球/胶囊 vs 静态盒子”的
//! 轴分离 AABB 碰撞 + 反弹/摩擦 + 重力 + 跳跃。**它不是 PhysX**：没有真实接触流形、
//! 没有凸包/网格碰撞、没有关节/布料/CCD、没有角动量积分（只保留角速度数据）。
//!
//! 之所以这样做：引擎 GPU/场景都还是自研底座，接 PhysX 需要额外的 dll + 场景桥，
//! 而“点跳跃会跳起来 + 站在地面上不穿模”这一层语义可以用 300 行确定性代码交付，
//! 且**可以单测**（见文件尾 `tests`）。缺的能力在 [`GAPS`] 里逐条登记。
//!
//! ## 数据分工
//!
//! * 质量/阻力/重力开关/运动学/冻结旋转 → `entity::RigidbodyComp`（写盘）。
//! * 形状/尺寸/触发器/摩擦/弹性/静态标记 → `entity::ColliderComp`（写盘）。
//! * **速度/角速度/是否着地** → 本模块的 [`BodyRt`]，**运行时不写场景**（Unity 同口径：
//!   `Rigidbody.velocity` 不是序列化字段）。
//!
//! ## 单位与步长
//!
//! Unity 默认：`fixedDeltaTime = 0.02s`（50Hz），重力 `-9.81 m/s²`。
//! `step(world, dt)` 用累加器吃任意帧 dt，内部按 50Hz 定步长推进（最多 4 步/帧防死亡螺旋），
//! 渲染侧用剩余 `acc` 做插值（[`PhysicsRuntime::alpha`]）。

use std::collections::BTreeMap;

use crate::entity::{ColliderComp, ColliderShape, EntityId, EntityWorld};

/// 固定步长（Unity `Time.fixedDeltaTime` 默认 0.02s = 50Hz）。
pub const FIXED_DT: f32 = 0.02;
/// 重力加速度（Unity 默认 `Physics.gravity = (0, -9.81, 0)`）。
pub const GRAVITY: [f32; 3] = [0.0, -9.81, 0.0];
/// 单帧最多推进的固定步数（防卡顿后“补帧爆炸”）。
pub const MAX_STEPS_PER_FRAME: u32 = 4;
/// 速度低于该值时贴地视为静止（防止抖动）。
pub const SLEEP_VEL: f32 = 0.35;

/// 已知缺口（文档/`GAP` 报告直接引用这张表，禁止在其他地方另编一套）。
pub const GAPS: &[&str] = &[
    "GAP-PHYS-01 无接触流形：只有轴分离 AABB 解算，斜面/堆叠/多接触会抖动",
    "GAP-PHYS-02 无凸包/网格碰撞：MeshCollider 退化为 AABB",
    "GAP-PHYS-03 无角动量积分：angular_velocity 只存不转（freeze_rotation 恒 0）",
    "GAP-PHYS-04 无关节/布料/CCD/连续碰撞",
    "GAP-PHYS-05 触发器只回传重叠名单，不派发 Unity 的 OnTriggerEnter 事件",
];

/// 运行时刚体状态（**不写盘**）。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BodyRt {
    pub vel: [f32; 3],
    pub ang_vel: [f32; 3],
    /// 上一子步结束时是否踩在地面/平台上。
    pub grounded: bool,
}

/// 一帧的物理统计（日志/测试用）。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepStats {
    /// 本帧推进的固定步数。
    pub steps: u32,
    /// 参与动力学的刚体数。
    pub dynamic: usize,
    /// 静态碰撞体数。
    pub statics: usize,
    /// 着地刚体数。
    pub grounded: usize,
}

/// 轴对齐包围盒（世界空间）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl Aabb {
    pub fn overlaps(&self, o: &Aabb) -> bool {
        self.min[0] < o.max[0]
            && self.max[0] > o.min[0]
            && self.min[1] < o.max[1]
            && self.max[1] > o.min[1]
            && self.min[2] < o.max[2]
            && self.max[2] > o.min[2]
    }
    pub fn center(&self) -> [f32; 3] {
        [
            (self.min[0] + self.max[0]) * 0.5,
            (self.min[1] + self.max[1]) * 0.5,
            (self.min[2] + self.max[2]) * 0.5,
        ]
    }

    /// 盒是否完全落在缺口区间内（Y 轴）。缺口为 `[gap_y-gap_h/2, gap_y+gap_h/2]`。
    pub fn fully_inside_gap_y(&self, gap_y: f32, gap_h: f32) -> bool {
        let lo = gap_y - gap_h * 0.5;
        let hi = gap_y + gap_h * 0.5;
        self.min[1] >= lo && self.max[1] <= hi
    }
}

/// 盒对盒重叠查询（中心 + 全尺寸；与 `ColliderComp.size` 同口径）。
///
/// 严格不等号：仅面接触（min==max）不算重叠，与 [`Aabb::overlaps`] 一致。
#[allow(clippy::too_many_arguments)]
pub fn box_overlap(
    ax: f32, ay: f32, az: f32, aw: f32, ah: f32, ad: f32,
    bx: f32, by: f32, bz: f32, bw: f32, bh: f32, bd: f32,
) -> bool {
    let a = Aabb {
        min: [ax - aw * 0.5, ay - ah * 0.5, az - ad * 0.5],
        max: [ax + aw * 0.5, ay + ah * 0.5, az + ad * 0.5],
    };
    let b = Aabb {
        min: [bx - bw * 0.5, by - bh * 0.5, bz - bd * 0.5],
        max: [bx + bw * 0.5, by + bh * 0.5, bz + bd * 0.5],
    };
    a.overlaps(&b)
}

/// 点是否在盒内（中心 + 全尺寸，边界算在内）。
pub fn point_in_box(
    px: f32, py: f32, pz: f32,
    cx: f32, cy: f32, cz: f32,
    w: f32, h: f32, d: f32,
) -> bool {
    px >= cx - w * 0.5
        && px <= cx + w * 0.5
        && py >= cy - h * 0.5
        && py <= cy + h * 0.5
        && pz >= cz - d * 0.5
        && pz <= cz + d * 0.5
}

/// 管道缺口碰撞判定（管道小鸟侧视玩法）。
///
/// 管道是一根沿 Y 贯通的柱体：XZ  footprint 为中心 `(pipe_x, pipe_z)`、
/// 全尺寸 `pipe_w × pipe_d`；Y 方向在 `gap_y` 处留 `gap_h` 高的缺口。
/// 当鸟的 AABB 与管道 XZ  footprint 相交、且鸟没有**完全**处于缺口 Y 区间内时，
/// 判定撞到上/下管（返回 `true`）。XZ 不相交时永远返回 `false`。
pub fn pipe_gap_hit(
    bird: &Aabb,
    pipe_x: f32,
    pipe_z: f32,
    pipe_w: f32,
    pipe_d: f32,
    gap_y: f32,
    gap_h: f32,
) -> bool {
    let x_overlap = bird.min[0] < pipe_x + pipe_w * 0.5
        && bird.max[0] > pipe_x - pipe_w * 0.5;
    let z_overlap = bird.min[2] < pipe_z + pipe_d * 0.5
        && bird.max[2] > pipe_z - pipe_d * 0.5;
    if !x_overlap || !z_overlap {
        return false;
    }
    !bird.fully_inside_gap_y(gap_y, gap_h)
}

/// 实体第一个碰撞体的世界 AABB（无碰撞体返回 `None`）。
pub fn entity_aabb(world: &EntityWorld, id: EntityId) -> Option<Aabb> {
    let e = world.get(id)?;
    let c = e.colliders.first()?;
    collider_aabb(world, id, c)
}

/// 实体对实体的 AABB 重叠查询；任一实体没有碰撞体时返回 `false`（不 panic）。
pub fn aabb_overlap(world: &EntityWorld, a: EntityId, b: EntityId) -> bool {
    match (entity_aabb(world, a), entity_aabb(world, b)) {
        (Some(x), Some(y)) => x.overlaps(&y),
        _ => false,
    }
}

/// 碰撞体在世界空间的 AABB（Box 用自身半尺寸；Sphere/Capsule/Mesh 用外接盒并标注近似）。
///
/// 位置取实体**世界变换**（父链累加），与渲染同源。
pub fn collider_aabb(world: &EntityWorld, id: EntityId, c: &ColliderComp) -> Option<Aabb> {
    let (pos, yaw, scale) = world.world_transform(id)?;
    let half = match c.shape {
        ColliderShape::Box | ColliderShape::Mesh => [
            c.size[0].abs() * 0.5 * scale[0].abs(),
            c.size[1].abs() * 0.5 * scale[1].abs(),
            c.size[2].abs() * 0.5 * scale[2].abs(),
        ],
        ColliderShape::Sphere => {
            let r = c.radius * scale[0].abs().max(scale[1].abs()).max(scale[2].abs());
            [r, r, r]
        }
        ColliderShape::Capsule => {
            let r = c.radius * scale[0].abs().max(scale[2].abs());
            let h = (c.height * 0.5 * scale[1].abs()).max(r);
            [r, h, r]
        }
    };
    // yaw 只让 AABB 变宽（保守包裹），保证旋转盒子不会漏碰。
    let (c_, s_) = (yaw.cos().abs(), yaw.sin().abs());
    let hx = half[0] * c_ + half[2] * s_;
    let hz = half[0] * s_ + half[2] * c_;
    Some(Aabb {
        min: [pos[0] - hx, pos[1] - half[1], pos[2] - hz],
        max: [pos[0] + hx, pos[1] + half[1], pos[2] + hz],
    })
}

/// 物理世界运行时：每个 `EntityWorld` 配一个，`Play` 进入时 new，`Stop` 丢弃（回滚）。
#[derive(Clone, Debug)]
pub struct PhysicsRuntime {
    bodies: BTreeMap<u64, BodyRt>,
    acc: f32,
    pub steps: u64,
    /// 全局重力（Unity `Physics.gravity`，默认 `(0,-9.81,0)`）；`Rigidbody.useGravity` 决定个体是否吃它。
    pub gravity: [f32; 3],
    /// 上一子步的触发器重叠（player → triggers），供脚本查询。
    pub trigger_overlaps: Vec<(EntityId, EntityId)>,
}

impl Default for PhysicsRuntime {
    fn default() -> Self {
        Self {
            bodies: BTreeMap::new(),
            acc: 0.0,
            steps: 0,
            gravity: GRAVITY,
            trigger_overlaps: Vec::new(),
        }
    }
}

impl PhysicsRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// `Physics.gravity`（全局，C#/Lua/无头同一入口）。
    pub fn set_gravity(&mut self, g: [f32; 3]) {
        self.gravity = g;
    }

    pub fn gravity(&self) -> [f32; 3] {
        self.gravity
    }

    /// 剩余未消化的帧时间占比（渲染插值用，0..1）。
    pub fn alpha(&self) -> f32 {
        (self.acc / FIXED_DT).clamp(0.0, 1.0)
    }

    pub fn body(&self, id: EntityId) -> Option<&BodyRt> {
        self.bodies.get(&id.0)
    }

    pub fn velocity(&self, id: EntityId) -> [f32; 3] {
        self.body(id).map(|b| b.vel).unwrap_or([0.0; 3])
    }

    pub fn angular_velocity(&self, id: EntityId) -> [f32; 3] {
        self.body(id).map(|b| b.ang_vel).unwrap_or([0.0; 3])
    }

    pub fn set_velocity(&mut self, id: EntityId, v: [f32; 3]) {
        self.bodies.entry(id.0).or_default().vel = v;
    }

    pub fn set_angular_velocity(&mut self, id: EntityId, w: [f32; 3]) {
        self.bodies.entry(id.0).or_default().ang_vel = w;
    }

    pub fn is_grounded(&self, id: EntityId) -> bool {
        self.body(id).map(|b| b.grounded).unwrap_or(false)
    }

    /// 对速度施加全局重力（`v += g*dt`），**不移动位置、不做碰撞解算**。
    ///
    /// 与 [`PhysicsRuntime::step`] 的区别：`step` 是 50Hz 定步长 + 静态碰撞体
    /// 轴分离解算（会把速度清零/反弹）；管道小鸟这类脚本自控运动用
    /// `apply_gravity` + [`PhysicsRuntime::integrate`] 即可，碰撞交给
    /// [`aabb_overlap`] / [`pipe_gap_hit`] 判定。
    pub fn apply_gravity(&mut self, id: EntityId, dt: f32) {
        let b = self.bodies.entry(id.0).or_default();
        for i in 0..3 {
            b.vel[i] += self.gravity[i] * dt;
        }
    }

    /// 按当前速度把实体位置推进 `dt`（运动学积分，无碰撞响应）。
    ///
    /// 返回推进后的世界/局部位置（Transform 直接写 `pos`，与 `set_pos` 同口径）；
    /// 实体不存在时返回 `None`。
    pub fn integrate(
        &mut self,
        world: &mut EntityWorld,
        id: EntityId,
        dt: f32,
    ) -> Option<[f32; 3]> {
        let v = self.velocity(id);
        let e = world.get_mut(id)?;
        for i in 0..3 {
            e.transform.pos[i] += v[i] * dt;
        }
        Some(e.transform.pos)
    }

    /// `Rigidbody.AddForce(f)`：按 `F = ma` 直接改速度（`f * dt / mass`）。
    pub fn add_force(&mut self, world: &EntityWorld, id: EntityId, f: [f32; 3]) -> Result<(), String> {
        let m = mass_of(world, id)?;
        let b = self.bodies.entry(id.0).or_default();
        for i in 0..3 {
            b.vel[i] += f[i] * FIXED_DT / m;
        }
        Ok(())
    }

    /// `Rigidbody.AddImpulse(j)`：`v += j / mass`。
    pub fn add_impulse(
        &mut self,
        world: &EntityWorld,
        id: EntityId,
        j: [f32; 3],
    ) -> Result<(), String> {
        let m = mass_of(world, id)?;
        let b = self.bodies.entry(id.0).or_default();
        for i in 0..3 {
            b.vel[i] += j[i] / m;
        }
        Ok(())
    }

    /// 跳跃：**只有 grounded 时才允许**（Unity 常见写法 `if (isGrounded) rb.velocity = ...`）。
    /// 空中调用返回 `Err`，这就是“二段跳禁止”的引擎侧强制点。
    pub fn try_jump(&mut self, id: EntityId, speed: f32) -> Result<[f32; 3], String> {
        let b = self.bodies.entry(id.0).or_default();
        if !b.grounded {
            return Err("不在地面（grounded=false），跳跃被拒绝：不支持二段跳".to_string());
        }
        b.vel[1] = speed.max(0.0);
        b.grounded = false;
        Ok(b.vel)
    }

    /// 推进物理。`dt` 是渲染帧时长；内部按 [`FIXED_DT`] 定步长。
    pub fn step(&mut self, world: &mut EntityWorld, dt: f32) -> StepStats {
        self.acc += dt.clamp(0.0, 0.25);
        let mut stats = StepStats::default();
        let mut n = 0;
        while self.acc >= FIXED_DT && n < MAX_STEPS_PER_FRAME {
            self.acc -= FIXED_DT;
            stats = self.substep(world);
            self.steps += 1;
            n += 1;
        }
        if n == 0 {
            // 帧太短没到一步：只回报静态/动态数量，保持 UI 数值稳定。
            let (d, s) = counts(world);
            stats.dynamic = d;
            stats.statics = s;
        }
        if self.acc > FIXED_DT * MAX_STEPS_PER_FRAME as f32 {
            self.acc = 0.0; // 丢帧过多直接丢弃余量，避免越跑越慢
        }
        stats
    }

    fn substep(&mut self, world: &mut EntityWorld) -> StepStats {
        let (statics, triggers) = collect_statics(world);
        let dynamics = collect_dynamics(world);
        let mut grounded = 0;
        self.trigger_overlaps.clear();

        for id in &dynamics {
            let (rb, coll, pos0, yaw0, scale0) = match world.get(*id) {
                Some(e) => (
                    e.rigidbodies.first().cloned().unwrap_or_default(),
                    e.colliders.first().cloned(),
                    e.transform.pos,
                    e.transform.yaw,
                    e.transform.scale,
                ),
                None => continue,
            };
            let body = self.bodies.entry(id.0).or_default();
            if rb.gravity {
                for i in 0..3 {
                    body.vel[i] += self.gravity[i] * FIXED_DT;
                }
            }
            // 线性阻尼（Unity: v *= 1/(1+drag*dt)）
            let damp = 1.0 / (1.0 + rb.drag.max(0.0) * FIXED_DT);
            for i in 0..3 {
                body.vel[i] *= damp;
            }
            if rb.freeze_rotation {
                body.ang_vel = [0.0; 3];
            } else {
                let ad = 1.0 / (1.0 + rb.angular_drag.max(0.0) * FIXED_DT);
                for i in 0..3 {
                    body.ang_vel[i] *= ad;
                }
            }

            let coll = coll.unwrap_or_else(|| ColliderComp {
                // 只有 Rigidbody 没有 Collider：Unity 会当“无碰撞体”，这里给 1m 盒兜底并标注。
                size: [1.0, 1.0, 1.0],
                ..Default::default()
            });
            let mut pos = pos0;
            let mut was_grounded = false;

            // 轴分离推进：先 X/Z 再 Y（Y 最后解，grounded 判定更稳）。
            for axis in [0usize, 2, 1] {
                let d = body.vel[axis] * FIXED_DT;
                if d == 0.0 {
                    continue;
                }
                pos[axis] += d;
                if let Some(e) = world.get_mut(*id) {
                    e.transform.pos = pos;
                }
                let probe = match world.world_transform(*id) {
                    Some((p, y, s)) => coll_aabb_raw(&coll, p, y, s),
                    None => Aabb { min: pos, max: pos },
                };
                for (sa, fr, rest) in &statics {
                    if !probe.overlaps(sa) {
                        continue;
                    }
                    // 沿推进轴回退到接触面
                    if d > 0.0 {
                        pos[axis] = sa.min[axis] - half_extent(&probe, axis);
                    } else {
                        pos[axis] = sa.max[axis] + half_extent(&probe, axis);
                    }
                    if let Some(e) = world.get_mut(*id) {
                        e.transform.pos = pos;
                    }
                    let impact = body.vel[axis].abs();
                    // 反弹：低冲击直接停（避免抖动）
                    if impact > 1.0 && *rest > 0.0 {
                        body.vel[axis] = -body.vel[axis] * rest.clamp(0.0, 1.0);
                    } else {
                        body.vel[axis] = 0.0;
                    }
                    // 摩擦：切向速度按 (1 - friction) 衰减
                    let keep = (1.0 - fr.clamp(0.0, 1.0)).clamp(0.0, 1.0);
                    for other in 0..3 {
                        if other != axis {
                            body.vel[other] *= keep;
                        }
                    }
                    if axis == 1 && d < 0.0 {
                        was_grounded = true;
                    }
                    // 位置变了，probe 需重算：直接跳出本轮（同轴多静态体下一子步再解）
                    break;
                }
            }
            // 贴地静止：速度很小且在地面 → 清零（Unity 的 sleep 近似）
            if was_grounded && body.vel[1].abs() < SLEEP_VEL {
                body.vel[1] = 0.0;
            }
            body.grounded = was_grounded;
            if was_grounded {
                grounded += 1;
            }
            let _ = (yaw0, scale0);
            // 角速度积分（仅 yaw，GAP-PHYS-03）
            if body.ang_vel[1].abs() > 1e-6 {
                if let Some(e) = world.get_mut(*id) {
                    e.transform.yaw += body.ang_vel[1] * FIXED_DT;
                }
            }
            // 触发器重叠（只记录，不派发事件：GAP-PHYS-05）
            if let Some((p, y, s)) = world.world_transform(*id) {
                let a = coll_aabb_raw(&coll, p, y, s);
                for (tid, ta) in &triggers {
                    if a.overlaps(ta) {
                        self.trigger_overlaps.push((*id, *tid));
                    }
                }
            }
        }

        StepStats {
            steps: 1,
            dynamic: dynamics.len(),
            statics: statics.len(),
            grounded,
        }
    }
}

fn half_extent(a: &Aabb, axis: usize) -> f32 {
    (a.max[axis] - a.min[axis]) * 0.5
}

/// 由世界位置/朝向/缩放算 AABB（不查 world，供子步内复用）。
fn coll_aabb_raw(c: &ColliderComp, pos: [f32; 3], yaw: f32, scale: [f32; 3]) -> Aabb {
    let half = match c.shape {
        ColliderShape::Box | ColliderShape::Mesh => [
            c.size[0].abs() * 0.5 * scale[0].abs(),
            c.size[1].abs() * 0.5 * scale[1].abs(),
            c.size[2].abs() * 0.5 * scale[2].abs(),
        ],
        ColliderShape::Sphere => {
            let r = c.radius * scale[0].abs().max(scale[1].abs()).max(scale[2].abs());
            [r, r, r]
        }
        ColliderShape::Capsule => {
            let r = c.radius * scale[0].abs().max(scale[2].abs());
            let h = (c.height * 0.5 * scale[1].abs()).max(r);
            [r, h, r]
        }
    };
    let (c_, s_) = (yaw.cos().abs(), yaw.sin().abs());
    let hx = half[0] * c_ + half[2] * s_;
    let hz = half[0] * s_ + half[2] * c_;
    Aabb {
        min: [pos[0] - hx, pos[1] - half[1], pos[2] - hz],
        max: [pos[0] + hx, pos[1] + half[1], pos[2] + hz],
    }
}

fn mass_of(world: &EntityWorld, id: EntityId) -> Result<f32, String> {
    let e = world.get(id).ok_or_else(|| format!("实体 {id:?} 不存在"))?;
    let rb = e
        .rigidbodies
        .first()
        .ok_or_else(|| format!("实体「{}」没有 Rigidbody", e.name))?;
    Ok(rb.mass.max(0.0001))
}

/// 静态碰撞体 + 触发器（世界空间 AABB，带摩擦/弹性）。
fn collect_statics(world: &EntityWorld) -> (Vec<(Aabb, f32, f32)>, Vec<(EntityId, Aabb)>) {
    let mut statics = Vec::new();
    let mut triggers = Vec::new();
    for e in &world.entities {
        let Some(c) = e.colliders.first() else { continue };
        if !c.enabled {
            continue;
        }
        let Some(a) = collider_aabb(world, e.id, c) else { continue };
        if c.is_trigger {
            triggers.push((e.id, a));
            continue;
        }
        let dynamic = e
            .rigidbodies
            .first()
            .map(|rb| rb.enabled && !rb.kinematic)
            .unwrap_or(false);
        if dynamic {
            continue;
        }
        statics.push((a, c.friction, c.restitution));
    }
    (statics, triggers)
}

fn collect_dynamics(world: &EntityWorld) -> Vec<EntityId> {
    world
        .entities
        .iter()
        .filter(|e| {
            e.rigidbodies
                .first()
                .map(|rb| rb.enabled && !rb.kinematic)
                .unwrap_or(false)
        })
        .map(|e| e.id)
        .collect()
}

fn counts(world: &EntityWorld) -> (usize, usize) {
    let d = collect_dynamics(world).len();
    let s = collect_statics(world).0.len();
    (d, s)
}

/// 统一 legacy：把所有 `PhysicsComp`（老 `.scene` 的 `physics` 行）转成
/// `RigidbodyComp` + `ColliderComp`，然后清空 `physics`，**保证运行时只有一套刚体**。
///
/// 幂等：重复调用不会产生重复组件。返回转换的实体数。
pub fn unify_legacy_physics(world: &mut EntityWorld) -> usize {
    let mut n = 0;
    let ids: Vec<EntityId> = world
        .entities
        .iter()
        .filter(|e| e.physics.is_some())
        .map(|e| e.id)
        .collect();
    for id in ids {
        let Some(e) = world.get_mut(id) else { continue };
        let Some(p) = e.physics.take() else { continue };
        n += 1;
        if e.rigidbodies.is_empty() {
            e.rigidbodies.push(crate::entity::RigidbodyComp {
                mass: p.mass.max(0.0001),
                gravity: p.gravity != 0.0,
                kinematic: p.is_static,
                ..Default::default()
            });
        }
        if e.colliders.is_empty() {
            e.colliders.push(ColliderComp {
                friction: p.friction,
                restitution: p.restitution,
                ..Default::default()
            });
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{EntityKind, RigidbodyComp};

    /// 搭一个最小场景：静态地面盒（y=-0.5，尺寸 10×1×10）+ 一个动态盒。
    fn world_with_ground(start_y: f32, restitution: f32, friction: f32) -> (EntityWorld, EntityId, EntityId) {
        let mut w = EntityWorld::new("phys_test");
        let g = w.insert("ground", "Ground", EntityKind::default());
        {
            let e = w.get_mut(g).unwrap();
            e.transform.pos = [0.0, -0.5, 0.0];
            e.colliders.push(ColliderComp {
                shape: ColliderShape::Box,
                size: [10.0, 1.0, 10.0],
                friction,
                restitution,
                ..Default::default()
            });
        }
        let p = w.insert("player", "Player", EntityKind::default());
        {
            let e = w.get_mut(p).unwrap();
            e.transform.pos = [0.0, start_y, 0.0];
            e.rigidbodies.push(RigidbodyComp::default());
            e.colliders.push(ColliderComp {
                shape: ColliderShape::Box,
                size: [1.0, 1.0, 1.0],
                friction,
                restitution,
                ..Default::default()
            });
        }
        (w, g, p)
    }

    fn run(rt: &mut PhysicsRuntime, w: &mut EntityWorld, times: u32) {
        for _ in 0..times {
            rt.step(w, FIXED_DT);
        }
    }

    #[test]
    fn free_fall_matches_gravity() {
        let (mut w, _g, p) = world_with_ground(20.0, 0.0, 0.5);
        let mut rt = PhysicsRuntime::new();
        for _ in 0..25 {
            // 0.5s
            rt.step(&mut w, FIXED_DT);
        }
        let v = rt.velocity(p);
        assert!(
            (v[1] + 9.81 * 0.5).abs() < 0.15,
            "0.5s 后 vy 应 ≈ -4.9，实际 {v:?}"
        );
        let y = w.get(p).unwrap().transform.pos[1];
        assert!(y < 20.0 && y > 17.0, "应下落约 1.2m，实际 y={y}");
    }

    #[test]
    fn lands_and_rests_on_ground() {
        let (mut w, _g, p) = world_with_ground(3.0, 0.0, 0.5);
        let mut rt = PhysicsRuntime::new();
        run(&mut rt, &mut w, 200); // 4s
        let e = w.get(p).unwrap();
        assert!(
            (e.transform.pos[1] - 0.5).abs() < 0.02,
            "应停在 y=0.5（地面 0 顶 + 半高），实际 {}",
            e.transform.pos[1]
        );
        assert!(rt.is_grounded(p), "落地后 grounded 必须为 true");
        assert!(rt.velocity(p)[1].abs() < 0.01, "静止后 vy≈0");
    }

    #[test]
    fn restitution_bounces() {
        let (mut w, _g, p) = world_with_ground(2.0, 0.9, 0.0);
        let mut rt = PhysicsRuntime::new();
        let mut max_after = f32::MIN;
        let mut hit = false;
        for _ in 0..300 {
            rt.step(&mut w, FIXED_DT);
            let e = w.get(p).unwrap();
            if !hit && e.transform.pos[1] <= 0.52 {
                hit = true;
            }
            if hit {
                max_after = max_after.max(rt.velocity(p)[1]);
            }
        }
        assert!(hit, "应先落地");
        assert!(max_after > 1.0, "弹性 0.9 应反弹（出现向上的速度），实际 {max_after}");
    }

    #[test]
    fn friction_slows_horizontal_velocity() {
        let (mut w, _g, p) = world_with_ground(0.5, 0.0, 0.5);
        let mut rt = PhysicsRuntime::new();
        rt.set_velocity(p, [6.0, 0.0, 0.0]);
        run(&mut rt, &mut w, 50); // 1s
        let v = rt.velocity(p)[0];
        assert!(v.abs() < 6.0, "摩擦应让 vx 变小，实际 {v}");
    }

    #[test]
    fn jump_rises_and_lands_once() {
        let (mut w, _g, p) = world_with_ground(0.5, 0.0, 0.5);
        let mut rt = PhysicsRuntime::new();
        run(&mut rt, &mut w, 5); // 先落稳
        assert!(rt.is_grounded(p));
        let y0 = w.get(p).unwrap().transform.pos[1];
        rt.try_jump(p, 5.0).expect("grounded 时应能起跳");
        let mut apex = y0;
        let mut landed = false;
        for _ in 0..150 {
            rt.step(&mut w, FIXED_DT);
            let y = w.get(p).unwrap().transform.pos[1];
            apex = apex.max(y);
            if y <= y0 + 0.01 && rt.is_grounded(p) {
                landed = true;
                break;
            }
        }
        assert!(apex > y0 + 0.8, "起跳高度应明显（apex {apex} vs {y0}）");
        assert!(landed, "应最终落地");
    }

    #[test]
    fn double_jump_is_rejected() {
        let (mut w, _g, p) = world_with_ground(0.5, 0.0, 0.5);
        let mut rt = PhysicsRuntime::new();
        run(&mut rt, &mut w, 5);
        rt.try_jump(p, 5.0).expect("第一次跳");
        run(&mut rt, &mut w, 5); // 空中
        assert!(!rt.is_grounded(p));
        let err = rt.try_jump(p, 5.0).unwrap_err();
        assert!(err.contains("二段跳"), "空中跳必须被拒绝：{err}");
    }

    #[test]
    fn static_collider_never_penetrates() {
        let (mut w, g, p) = world_with_ground(6.0, 0.0, 0.5);
        let mut rt = PhysicsRuntime::new();
        run(&mut rt, &mut w, 400);
        let y = w.get(p).unwrap().transform.pos[1];
        let gmax = collider_aabb(&w, g, w.get(g).unwrap().colliders.first().unwrap())
            .unwrap()
            .max[1];
        assert!(y >= gmax - 0.02, "不能穿透地面：y={y} 地面顶={gmax}");
    }

    #[test]
    fn legacy_physics_unifies_into_rigidbody() {
        let (mut w, _g, p) = world_with_ground(1.0, 0.0, 0.5);
        {
            let e = w.get_mut(p).unwrap();
            e.rigidbodies.clear();
            e.physics = Some(crate::entity::PhysicsComp::default());
        }
        assert_eq!(unify_legacy_physics(&mut w), 1);
        let e = w.get(p).unwrap();
        assert!(e.physics.is_none(), "legacy Physics 必须被清掉");
        assert_eq!(e.rigidbodies.len(), 1, "应转成一条 Rigidbody");
    }

    #[test]
    fn add_impulse_moves_body() {
        let (mut w, _g, p) = world_with_ground(0.5, 0.0, 0.5);
        let mut rt = PhysicsRuntime::new();
        run(&mut rt, &mut w, 5);
        rt.add_impulse(&w, p, [0.0, 5.0, 0.0]).expect("impulse");
        assert!((rt.velocity(p)[1] - 5.0).abs() < 0.01, "mass=1 时 v=5");
    }

    #[test]
    fn kinematic_gravity_and_integrate_move_without_collision_response() {
        // 无 Rigidbody 组件也能用：set_velocity/apply_gravity/integrate 只操作速度与 Transform。
        let mut w = EntityWorld::new("kinematic");
        let p = w.insert("bird", "Bird", EntityKind::default());
        w.get_mut(p).unwrap().transform.pos = [0.0, 10.0, 0.0];
        let mut rt = PhysicsRuntime::new();
        rt.set_gravity([0.0, -9.81, 0.0]);
        rt.set_velocity(p, [0.0, 0.0, 0.0]);
        for _ in 0..10 {
            rt.apply_gravity(p, 0.02);
            rt.integrate(&mut w, p, 0.02);
        }
        let y = w.get(p).unwrap().transform.pos[1];
        // 0.2s 自由落体位移 ≈ 0.5*9.81*0.2^2 ≈ 0.196
        assert!((y - (10.0 - 0.1962)).abs() < 0.02, "y={y}");
        assert!(rt.velocity(p)[1] < -1.9, "vy 应约 -1.96，实际 {:?}", rt.velocity(p));
        // 没有碰撞体/刚体，integrate 不会被地面清零。
        assert!(!rt.is_grounded(p));
    }

    #[test]
    fn box_overlap_and_point_in_box_use_full_size() {
        assert!(box_overlap(0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.4, 0.0, 0.0, 1.0, 1.0, 1.0));
        assert!(!box_overlap(0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 5.0, 0.0, 0.0, 1.0, 1.0, 1.0));
        // 仅面接触不算重叠（严格不等号）。
        assert!(!box_overlap(0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0));
        assert!(point_in_box(0.5, 0.5, 0.5, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0));
        assert!(!point_in_box(0.6, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0));
    }

    #[test]
    fn pipe_gap_detects_top_bottom_and_horizontal_miss() {
        // 鸟盒 1×1×1，管道在 x=0,z=0，宽 1 深 1，缺口中心 y=0、高 2（[-1,1]）。
        let bird_in_gap = Aabb { min: [-0.5, -0.5, -0.5], max: [0.5, 0.5, 0.5] };
        assert!(!pipe_gap_hit(&bird_in_gap, 0.0, 0.0, 1.0, 1.0, 0.0, 2.0));
        // 鸟上移到 y=1.5：与上管相交。
        let bird_top = Aabb { min: [-0.5, 1.0, -0.5], max: [0.5, 2.0, 0.5] };
        assert!(pipe_gap_hit(&bird_top, 0.0, 0.0, 1.0, 1.0, 0.0, 2.0));
        // 鸟下移到 y=-1.5：与下管相交。
        let bird_bottom = Aabb { min: [-0.5, -2.0, -0.5], max: [0.5, -1.0, 0.5] };
        assert!(pipe_gap_hit(&bird_bottom, 0.0, 0.0, 1.0, 1.0, 0.0, 2.0));
        // X 方向错开：即使 Y 在管体范围内也不算撞。
        let bird_x = Aabb { min: [2.0, -0.5, -0.5], max: [3.0, 0.5, 0.5] };
        assert!(!pipe_gap_hit(&bird_x, 0.0, 0.0, 1.0, 1.0, 0.0, 2.0));
    }

    #[test]
    fn entity_aabb_overlap_uses_world_collider() {
        let mut w = EntityWorld::new("aabb");
        let a = w.insert("a", "A", EntityKind::default());
        let b = w.insert("b", "B", EntityKind::default());
        w.get_mut(a).unwrap().transform.pos = [0.0, 0.0, 0.0];
        w.get_mut(a).unwrap().colliders.push(ColliderComp {
            size: [1.0, 1.0, 1.0],
            ..Default::default()
        });
        w.get_mut(b).unwrap().transform.pos = [0.4, 0.0, 0.0];
        w.get_mut(b).unwrap().colliders.push(ColliderComp {
            size: [1.0, 1.0, 1.0],
            ..Default::default()
        });
        assert!(aabb_overlap(&w, a, b));
        w.get_mut(b).unwrap().transform.pos = [5.0, 0.0, 0.0];
        assert!(!aabb_overlap(&w, a, b));
        // 无碰撞体 → false，不 panic。
        let c = w.insert("c", "C", EntityKind::default());
        assert!(!aabb_overlap(&w, a, c));
    }
}
