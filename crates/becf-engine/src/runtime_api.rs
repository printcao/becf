//! 脚本宿主通用组件 API（P0-SCRIPT-COMP，2026-12-13）。
//!
//! ## 目的
//!
//! 让 C# / BECF/Lua 脚本**不再为目标组件开白名单**：任何进了
//! [`crate::component::registry`] 的 kind 都能 `add/get/set/remove`，
//! 新增组件（只要登记进 registry）自动获得同一套 host 能力。
//!
//! ## 语义（对齐 Unity）
//!
//! * `AddComponent` 真正写进 [`crate::entity::EntityWorld`]；物理/渲染等运行时系统
//!   下一帧（同一帧 `step` 之后即可见）就读到它，不需要额外注册。
//! * `unique` 组件重复 Add **返回已有实例下标**，不会产生第二个。
//! * 运行期创建的组件默认**不写回 `.bscene`**（Unity：运行时 AddComponent 不进场景文件）。
//!   需要落盘时显式调 [`RuntimeApi::save_scene`]，它会剔除运行期新建的实例。
//! * Stop 回滚：Play 用 `WorldSnapshot` 整体恢复，`RuntimeApi` 随之丢弃。
//!
//! ## 稳定签名（C# 组 / 无头组共用，不要复制实现）
//!
//! ```text
//! add_component(entity, kind)                      -> instance_index
//! get_component(entity, kind, index, field)         -> string（字段 display）
//! set_component(entity, kind, index, field, value)  -> ()
//! remove_component(entity, kind, index)             -> ()
//! set_gravity(x,y,z) / get_gravity()                -> ()
//! rigidbody_velocity(entity) / set_rigidbody_velocity(entity, v)
//! add_force(entity, f) / add_impulse(entity, j) / try_jump(entity, speed)
//! is_grounded(entity)                               -> bool
//! physics_step(dt)                                  -> 步数/接地的统计
//! ```
//!
//! 字段名就是 Inspector / `.bscene` 用的那套（`component::schema(kind).fields`），
//! 脚本侧不需要另记一份。

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use crate::component::{self, ComponentKind, FieldValue};
use crate::entity::{CameraComp, EntityId, EntityWorld};
use crate::physics2d::{TriggerEventKind, TriggerEvents};
use crate::physics_runtime::{PhysicsRuntime, StepStats};

/// 相机跟随配置（管道小鸟等侧视玩法：相机固定 X/Z、跟随 Y，或整体跟随）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraFollow {
    pub cam: EntityId,
    pub target: EntityId,
    /// 目标位置 + offset（世界坐标；相机为根节点时直接写 Transform）。
    pub offset: [f32; 3],
    /// 平滑系数：`0` = 瞬时对齐；`>0` 用指数插值 `1-exp(-smooth*dt)`。
    pub smooth: f32,
}

/// 程序化后坐力脉冲（M-E）：立刻打在相机上，再按 `rate`（度/秒）回正。
///
/// 枪战只需要"开枪瞬间抬头 + 自动回落"，不需要骨骼动画，所以这里是纯数值脉冲：
/// * `pitch`/`yaw` 是**本次脉冲的角度增量**（度，可正可负）；
/// * `rate > 0` 时每帧回正 `rate*dt` 度，回到 0 自动移除；`rate == 0` 表示不自动回正
///   （由脚本自己 `camera_set_pitch` 拉回，抖动手感自己控制）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Recoil {
    pub cam: EntityId,
    /// 剩余待回正的俯仰（度）。正 = 当时抬头了多少。
    pub pitch_left: f32,
    pub yaw_left: f32,
    pub rate: f32,
}

/// 枪口火光/闪光脉冲（M-E）：把灯强度抬 `add`，再在 `dur` 秒内线性衰减回 `base`。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightFlash {
    pub light: EntityId,
    pub comp_index: usize,
    /// 触发时的原始强度（衰减结束写回）。
    pub base: f32,
    pub add: f32,
    pub dur: f32,
    pub left: f32,
}

/// 脚本宿主：组件创建记录 + 物理运行时 + 全局设置。
#[derive(Clone, Debug, Default)]
pub struct RuntimeApi {
    pub physics: PhysicsRuntime,
    /// 音频运行时（voice 表 + 监听器；Stop 不写场景）。
    pub audio: crate::audio::AudioRuntime,
    /// 运行期新建的实例（`(entity, kind, index)`），用于“默认不写盘”。
    created: Vec<(EntityId, ComponentKind, usize)>,
    /// 玩法分数（`score_get/set/add`；Stop/重开随 RuntimeApi 一起重置）。
    score: i64,
    /// 脚本请求重开场景：`SceneRuntime::update` 帧末消费并执行 stop+play。
    restart_requested: bool,
    /// 当前相机跟随配置（每帧由 SceneRuntime 应用）。
    camera_follow: Option<CameraFollow>,
    /// 运行期对象池：池名 → 已回收（停用）实体 id。
    pools: HashMap<String, Vec<EntityId>>,
    /// 待回正的相机后坐力脉冲（M-E；`camera_recoil` 触发，每帧 decay）。
    recoils: Vec<Recoil>,
    /// 正在衰减的灯光闪光（M-E；`light_flash` 触发）。
    flashes: Vec<LightFlash>,
    /// 2D 触发区进入边沿收件箱：动态体 id → 待脚本读取的触发器 scene_id 队列。
    ///
    /// 用 `RefCell` 是因为脚本经 `get_component`（`&self`）读取并弹出；
    /// 宿主循环在物理步进后用 [`RuntimeApi::push_trigger_events`] 写入。
    trigger_enters: RefCell<HashMap<EntityId, VecDeque<String>>>,
    /// 2D 触发区离开边沿收件箱（同上，独立队列避免 enter/exit 互相阻塞）。
    trigger_exits: RefCell<HashMap<EntityId, VecDeque<String>>>,
    /// 2D 触发区停留收件箱（帧级一次，不是每子步）。
    trigger_stays: RefCell<HashMap<EntityId, VecDeque<String>>>,
    /// 固体接触（非 trigger）的三个收件箱，值为"对方标识 + 法线"。
    collision_enters: RefCell<HashMap<EntityId, VecDeque<CollisionEvent>>>,
    collision_exits: RefCell<HashMap<EntityId, VecDeque<CollisionEvent>>>,
    collision_stays: RefCell<HashMap<EntityId, VecDeque<CollisionEvent>>>,
    /// 最近一次被弹出的接触法线（脚本读 `collision_normal_x/y`）。
    last_collision_normal: RefCell<HashMap<EntityId, (f32, f32)>>,
}

/// 一条固体接触事件（脚本侧读到的载荷）。
#[derive(Clone, Debug, PartialEq)]
pub struct CollisionEvent {
    /// 对方稳定标识（`scene_id` → 名字；瓦片地面为 `<tile>`）。
    pub other: String,
    pub nx: f32,
    pub ny: f32,
}

impl RuntimeApi {
    pub fn new() -> Self {
        Self::default()
    }

    // ── 2D 触发区事件（非冻结宿主层；脚本经 get_component 边沿读取） ──────────

    /// 把本帧物理产出的触发进入/离开边沿解析后，投递到对应动态体的收件箱。
    ///
    /// 只收录动态体上挂了启用脚本的事件（见
    /// [`crate::trigger_dispatch::resolve_script_dispatches`]）；无脚本实体静默跳过。
    /// 每个触发器的 `scene_id`（缺失回退名字）作为脚本参数入队。
    pub fn push_trigger_events(&self, world: &EntityWorld, events: &TriggerEvents) {
        for d in crate::trigger_dispatch::resolve_script_dispatches(world, events) {
            let map = match d.kind {
                TriggerEventKind::Enter => &self.trigger_enters,
                TriggerEventKind::Stay => &self.trigger_stays,
                TriggerEventKind::Exit => &self.trigger_exits,
            };
            map.borrow_mut()
                .entry(d.dynamic)
                .or_default()
                .push_back(d.trigger_scene_id);
        }
        // 固体接触走同一套收件箱机制（同一帧内先 enter 后 stay/exit 都入队）。
        for d in crate::trigger_dispatch::resolve_contact_dispatches(world, events) {
            let map = match d.kind {
                TriggerEventKind::Enter => &self.collision_enters,
                TriggerEventKind::Stay => &self.collision_stays,
                TriggerEventKind::Exit => &self.collision_exits,
            };
            map.borrow_mut().entry(d.a).or_default().push_back(CollisionEvent {
                other: d.b_scene_id,
                nx: d.nx,
                ny: d.ny,
            });
        }
    }

    /// 弹出该实体最早的一条固体接触事件；弹出时把法线记到
    /// [`RuntimeApi::last_collision_normal`]，供脚本随后读 `collision_normal_x/y`。
    pub fn poll_collision(&self, entity: EntityId, kind: TriggerEventKind) -> Option<CollisionEvent> {
        let map = match kind {
            TriggerEventKind::Enter => &self.collision_enters,
            TriggerEventKind::Stay => &self.collision_stays,
            TriggerEventKind::Exit => &self.collision_exits,
        };
        let ev = map.borrow_mut().get_mut(&entity).and_then(VecDeque::pop_front)?;
        self.last_collision_normal
            .borrow_mut()
            .insert(entity, (ev.nx, ev.ny));
        Some(ev)
    }

    /// 最近一次弹出的接触法线（没有则 `(0,0)`）。
    pub fn collision_normal(&self, entity: EntityId) -> (f32, f32) {
        self.last_collision_normal
            .borrow()
            .get(&entity)
            .copied()
            .unwrap_or((0.0, 0.0))
    }

    /// 触发停留队列入队/出队（脚本读 `trigger_stay`）。
    pub fn poll_trigger_stay(&self, entity: EntityId) -> Option<String> {
        self.trigger_stays
            .borrow_mut()
            .get_mut(&entity)
            .and_then(VecDeque::pop_front)
    }

    /// 弹出该动态体最早的一个进入事件的触发器 `scene_id`；无则 `None`。
    /// 弹出即消费，保证停留期间不会重复收到（边沿语义由物理层 + 队列共同保证）。
    pub fn poll_trigger_enter(&self, entity: EntityId) -> Option<String> {
        self.trigger_enters
            .borrow_mut()
            .get_mut(&entity)
            .and_then(VecDeque::pop_front)
    }

    /// 弹出该动态体最早的一个离开事件的触发器 `scene_id`；无则 `None`。
    pub fn poll_trigger_exit(&self, entity: EntityId) -> Option<String> {
        self.trigger_exits
            .borrow_mut()
            .get_mut(&entity)
            .and_then(VecDeque::pop_front)
    }

    /// 收件箱中尚未被脚本消费的进入/离开事件数（诊断/单测用）。
    pub fn trigger_pending_count(&self, entity: EntityId) -> (usize, usize) {
        let e = self
            .trigger_enters
            .borrow()
            .get(&entity)
            .map(VecDeque::len)
            .unwrap_or(0);
        let x = self
            .trigger_exits
            .borrow()
            .get(&entity)
            .map(VecDeque::len)
            .unwrap_or(0);
        (e, x)
    }

    /// 运行期组件是否由 `add_component` 新建（不写盘）。
    pub fn is_runtime_created(&self, id: EntityId, kind: ComponentKind, index: usize) -> bool {
        self.created.iter().any(|(e, k, i)| *e == id && *k == kind && *i == index)
    }

    /// `AddComponent`。`unique` 组件已存在时返回已有下标（不新建）。
    pub fn add_component(
        &mut self,
        world: &mut EntityWorld,
        id: EntityId,
        kind: ComponentKind,
    ) -> Result<usize, String> {
        let sch = component::schema(kind);
        if sch.unique {
            if let Some(e) = world.get(id) {
                if component::count(e, kind) > 0 {
                    return Ok(0);
                }
            }
        }
        let idx = component::add_default(
            world
                .get_mut(id)
                .ok_or_else(|| format!("实体 {id:?} 不存在"))?,
            kind,
        )?;
        self.created.push((id, kind, idx));
        Ok(idx)
    }

    pub fn get_component(
        &self,
        world: &EntityWorld,
        id: EntityId,
        kind: ComponentKind,
        index: usize,
        field: &str,
    ) -> Result<FieldValue, String> {
        // 2D 触发区边沿事件的脚本读取通道（冻结的 scene_runtime 不允许加宿主函数，
        // 故复用既有 get_component 通道；字段名即事件名，返回触发器 scene_id）。
        // 仅对第一个 Collider2D 实例生效；无事件时返回空字符串（脚本按非空判断）。
        if kind == ComponentKind::Collider2D && index == 0 {
            match field {
                "trigger_enter" => {
                    return Ok(FieldValue::Text(
                        self.poll_trigger_enter(id).unwrap_or_default(),
                    ));
                }
                "trigger_stay" => {
                    return Ok(FieldValue::Text(
                        self.poll_trigger_stay(id).unwrap_or_default(),
                    ));
                }
                "trigger_exit" => {
                    return Ok(FieldValue::Text(
                        self.poll_trigger_exit(id).unwrap_or_default(),
                    ));
                }
                "collision_enter" => {
                    return Ok(FieldValue::Text(
                        self.poll_collision(id, TriggerEventKind::Enter)
                            .map(|e| e.other)
                            .unwrap_or_default(),
                    ));
                }
                "collision_stay" => {
                    return Ok(FieldValue::Text(
                        self.poll_collision(id, TriggerEventKind::Stay)
                            .map(|e| e.other)
                            .unwrap_or_default(),
                    ));
                }
                "collision_exit" => {
                    return Ok(FieldValue::Text(
                        self.poll_collision(id, TriggerEventKind::Exit)
                            .map(|e| e.other)
                            .unwrap_or_default(),
                    ));
                }
                "collision_normal_x" => {
                    return Ok(FieldValue::F32(self.collision_normal(id).0));
                }
                "collision_normal_y" => {
                    return Ok(FieldValue::F32(self.collision_normal(id).1));
                }
                _ => {}
            }
        }
        let e = world.get(id).ok_or_else(|| format!("实体 {id:?} 不存在"))?;
        component::get_field(e, kind, index, field).ok_or_else(|| {
            format!(
                "实体「{}」的 {}[{index}] 没有字段 {field}",
                e.name,
                kind.as_str()
            )
        })
    }

    pub fn set_component(
        &mut self,
        world: &mut EntityWorld,
        id: EntityId,
        kind: ComponentKind,
        index: usize,
        field: &str,
        value: FieldValue,
    ) -> Result<(), String> {
        let e = world
            .get_mut(id)
            .ok_or_else(|| format!("实体 {id:?} 不存在"))?;
        component::set_field(e, kind, index, field, value)
    }

    /// `Destroy(component)`：删除组内第 `index` 个实例，并修正运行期创建记录的下标。
    pub fn remove_component(
        &mut self,
        world: &mut EntityWorld,
        id: EntityId,
        kind: ComponentKind,
        index: usize,
    ) -> Result<(), String> {
        let e = world
            .get_mut(id)
            .ok_or_else(|| format!("实体 {id:?} 不存在"))?;
        component::remove_at(e, kind, index)?;
        self.created.retain(|(t, k, i)| {
            !(*t == id && *k == kind && (*i == index))
        });
        for (t, k, i) in self.created.iter_mut() {
            if *t == id && *k == kind && *i > index {
                *i -= 1;
            }
        }
        Ok(())
    }

    /// 实体上现有组件清单 `(kind, index, summary)`（脚本/Inspector 共用）。
    pub fn components(&self, world: &EntityWorld, id: EntityId) -> Vec<(ComponentKind, usize, String)> {
        let mut out = Vec::new();
        let Some(e) = world.get(id) else { return out };
        for k in component::ComponentKind::all() {
            for i in 0..component::count(e, *k) {
                out.push((*k, i, component::summary(e, *k, i)));
            }
        }
        out
    }

    // ── 体力/重力（Unity: Physics.gravity 全局，Rigidbody.useGravity 个体） ──

    pub fn set_gravity(&mut self, g: [f32; 3]) {
        self.physics.set_gravity(g);
    }

    pub fn gravity(&self) -> [f32; 3] {
        self.physics.gravity()
    }

    pub fn velocity(&self, id: EntityId) -> [f32; 3] {
        self.physics.velocity(id)
    }

    pub fn set_velocity(&mut self, id: EntityId, v: [f32; 3]) {
        self.physics.set_velocity(id, v);
    }

    pub fn is_grounded(&self, id: EntityId) -> bool {
        self.physics.is_grounded(id)
    }

    pub fn add_force(&mut self, world: &EntityWorld, id: EntityId, f: [f32; 3]) -> Result<(), String> {
        self.physics.add_force(world, id, f)
    }

    pub fn add_impulse(
        &mut self,
        world: &EntityWorld,
        id: EntityId,
        j: [f32; 3],
    ) -> Result<(), String> {
        self.physics.add_impulse(world, id, j)
    }

    pub fn try_jump(&mut self, id: EntityId, speed: f32) -> Result<[f32; 3], String> {
        self.physics.try_jump(id, speed)
    }

    /// 推进一帧物理（固定 50Hz 子步）。运行期新建的碰撞体/刚体在本调用里就生效。
    pub fn step(&mut self, world: &mut EntityWorld, dt: f32) -> StepStats {
        self.physics.step(world, dt)
    }

    // ── 玩法分数（脚本 `score_get/score_set/score_add`） ──────────────────

    pub fn score(&self) -> i64 {
        self.score
    }

    pub fn set_score(&mut self, value: i64) -> i64 {
        self.score = value;
        self.score
    }

    pub fn add_score(&mut self, delta: i64) -> i64 {
        self.score += delta;
        self.score
    }

    // ── 场景重开（脚本 `restart_scene`；帧末由 SceneRuntime 消费） ─────────

    pub fn request_restart(&mut self) {
        self.restart_requested = true;
    }

    pub fn restart_requested(&self) -> bool {
        self.restart_requested
    }

    pub fn clear_restart_request(&mut self) {
        self.restart_requested = false;
    }

    // ── 相机跟随（脚本 `camera_follow` / `camera_follow_stop`） ───────────

    pub fn set_camera_follow(&mut self, cfg: CameraFollow) {
        self.camera_follow = Some(cfg);
    }

    pub fn clear_camera_follow(&mut self) {
        self.camera_follow = None;
    }

    pub fn camera_follow(&self) -> Option<CameraFollow> {
        self.camera_follow
    }

    /// 每帧把相机对齐到目标位置 + offset（在所有脚本 update 之后由 SceneRuntime 调用）。
    ///
    /// 相机/目标任一不存在时自动清除跟随配置（不 panic）。`smooth<=0` 瞬时对齐，
    /// 否则指数插值。相机为根节点时直接写 Transform；带父级的相机需调用方保证
    /// 父级不移动（与 `set_pos` 同口径）。
    pub fn camera_follow_update(&mut self, world: &mut EntityWorld, dt: f32) {
        let Some(cfg) = self.camera_follow else { return };
        let target_pos = world.get(cfg.target).map(|e| e.transform.pos);
        let Some(tp) = target_pos else {
            self.camera_follow = None;
            return;
        };
        let desired = [
            tp[0] + cfg.offset[0],
            tp[1] + cfg.offset[1],
            tp[2] + cfg.offset[2],
        ];
        let Some(cam) = world.get_mut(cfg.cam) else {
            self.camera_follow = None;
            return;
        };
        if cfg.smooth <= 0.0 {
            cam.transform.pos = desired;
        } else {
            let k = 1.0 - (-cfg.smooth.max(0.0) * dt.max(0.0)).exp();
            for i in 0..3 {
                cam.transform.pos[i] += (desired[i] - cam.transform.pos[i]) * k;
            }
        }
    }

    // ── 程序化后坐力 / 枪口火光（M-E；`camera_recoil` / `light_flash`） ────

    /// 打一发后坐力：**立刻**把 `pitch/yaw` 加到相机上（同帧可见），
    /// 再记录剩余量由 [`Self::fx_update`] 按 `rate` 度/秒回正。
    ///
    /// 返回 `false` = 相机不存在或该实体没有相机组件，此时不产生任何状态。
    #[allow(clippy::too_many_arguments)]
    pub fn push_recoil(
        &mut self,
        world: &mut EntityWorld,
        cam: EntityId,
        pitch_deg: f32,
        yaw_deg: f32,
        rate: f32,
    ) -> bool {
        let Some(e) = world.get_mut(cam) else {
            return false;
        };
        if e.cameras.is_empty() {
            return false;
        }
        // 抬头 = pitch 增大（见 `CameraComp::resolve_world` 的 +Y 分量），yaw 直接绕 Y。
        for c in e.cameras.iter_mut() {
            c.pitch = CameraComp::clamp_pitch(c.pitch + pitch_deg.to_radians());
        }
        e.transform.yaw += yaw_deg.to_radians();
        if rate > 0.0 && (pitch_deg.abs() > 1e-4 || yaw_deg.abs() > 1e-4) {
            self.recoils.push(Recoil {
                cam,
                pitch_left: pitch_deg,
                yaw_left: yaw_deg,
                rate,
            });
        }
        true
    }

    /// 枪口火光：把该实体第 `index` 个灯的强度抬 `add`，`dur` 秒内线性回到原值。
    /// 返回 `false` = 实体没有这个灯。
    pub fn push_light_flash(
        &mut self,
        world: &mut EntityWorld,
        light: EntityId,
        index: usize,
        add: f32,
        dur: f32,
    ) -> bool {
        let Some(e) = world.get_mut(light) else {
            return false;
        };
        let Some(l) = e.lights.get_mut(index) else {
            return false;
        };
        let base = l.intensity;
        l.intensity = base + add;
        if dur > 0.0 {
            self.flashes.push(LightFlash {
                light,
                comp_index: index,
                base,
                add,
                dur,
                left: dur,
            });
        }
        true
    }

    /// 每帧推进后坐力回正与闪光衰减。由 `SceneRuntime::update_frame` 在脚本 update
    /// 之后调用（与 `camera_follow_update` 同相位：脚本当帧写的位置不会被覆盖）。
    pub fn fx_update(&mut self, world: &mut EntityWorld, dt: f32) {
        let dt = dt.max(0.0);
        self.recoils.retain_mut(|r| {
            let step_p = (r.rate * dt).min(r.pitch_left.abs());
            let step_y = (r.rate * dt).min(r.yaw_left.abs());
            if let Some(e) = world.get_mut(r.cam) {
                for c in e.cameras.iter_mut() {
                    c.pitch = CameraComp::clamp_pitch(c.pitch - step_p.to_radians());
                }
                e.transform.yaw -= step_y.to_radians();
            }
            r.pitch_left -= step_p;
            r.yaw_left -= step_y;
            r.pitch_left.abs() > 1e-4 || r.yaw_left.abs() > 1e-4
        });
        self.flashes.retain_mut(|f| {
            f.left -= dt;
            let k = (f.left / f.dur).clamp(0.0, 1.0);
            if let Some(e) = world.get_mut(f.light) {
                if let Some(l) = e.lights.get_mut(f.comp_index) {
                    l.intensity = if k <= 0.0 { f.base } else { f.base + f.add * k };
                }
            }
            f.left > 0.0
        });
    }

    /// 当前待回正的后坐力脉冲数（诊断/测试用）。
    pub fn recoil_count(&self) -> usize {
        self.recoils.len()
    }

    /// 当前正在衰减的闪光数（诊断/测试用）。
    pub fn flash_count(&self) -> usize {
        self.flashes.len()
    }

    // ── 鼠标视角：全引擎唯一的 yaw/pitch 数值约定（脚本不再各写各的） ────────
    //
    // 约定（与 `CameraComp::resolve_world` 的基向量一一对应，改这里必须同时改测试）：
    //   * 朝向：`yaw = π` 面向 **-Z**，`yaw = 0` 面向 +Z；
    //     前向 `f = (sin yaw·cos pitch, sin pitch, cos yaw·cos pitch)`。
    //   * 右向：`r = f × up = (-cos yaw, 0, sin yaw)`，xz 分量即 `(-cos yaw, sin yaw)`。
    //   * 鼠标右移 `dx > 0` → 向右转 → `yaw -= dx·s`（yaw 变小，前向转向 +X 一侧）。
    //   * 鼠标上推 `dy < 0` → 抬头 → `pitch -= dy·s`（dy 为负，pitch 变大）；
    //     鼠标下移 `dy > 0` 同理得到低头。
    //
    /// 纯函数版的鼠标视角换算（无副作用，单测直接对拍）。
    ///
    /// `sens` 为弧度/像素；返回值已对 pitch 做 `PITCH_LIMIT` 钳制。
    pub fn mouse_look_apply(yaw: f32, pitch: f32, dx: f32, dy: f32, sens: f32) -> (f32, f32) {
        let s = if sens > 0.0 { sens } else { 0.0 };
        (
            Self::wrap_yaw(yaw - dx * s),
            CameraComp::clamp_pitch(pitch - dy * s),
        )
    }

    /// 把 yaw 归一化到 `(-π, π]`（多圈旋转不会让脚本的 `yaw == π` 判定失效）。
    pub fn wrap_yaw(yaw: f32) -> f32 {
        let two_pi = std::f32::consts::TAU;
        let mut y = yaw % two_pi;
        if y <= -std::f32::consts::PI {
            y += two_pi;
        } else if y > std::f32::consts::PI {
            y -= two_pi;
        }
        y
    }

    /// 该 yaw/pitch 对应的单位前向与右向（供脚本算弹道；与渲染/物理同一基向量）。
    pub fn camera_basis(yaw: f32, pitch: f32) -> ([f32; 3], [f32; 3]) {
        let (sy, cy) = yaw.sin_cos();
        let (sp, cp) = pitch.sin_cos();
        let f = [sy * cp, sp, cy * cp];
        let r = [-cy, 0.0, sy];
        (f, r)
    }

    /// 把鼠标增量直接作用到相机实体：`yaw -= dx·s`、`pitch -= dy·s`。
    ///
    /// 返回 `(yaw, pitch)`；相机缺失或实体无相机组件返回 `None`。
    pub fn mouse_look(
        &mut self,
        world: &mut EntityWorld,
        cam: EntityId,
        dx: f32,
        dy: f32,
        sens: f32,
    ) -> Option<(f32, f32)> {
        let e = world.get_mut(cam)?;
        if e.cameras.is_empty() {
            return None;
        }
        let (yaw, pitch) = Self::mouse_look_apply(e.transform.yaw, e.cameras[0].pitch, dx, dy, sens);
        e.transform.yaw = yaw;
        for c in e.cameras.iter_mut() {
            c.pitch = pitch;
        }
        Some((yaw, pitch))
    }

    // ── 运行期对象池（管道回收复用；`pool_spawn/pool_release/pool_count`） ─

    /// 从池中取一个已回收实体；没有可复用对象时返回 `None`（调用方负责新建）。
    pub fn pool_take(&mut self, name: &str) -> Option<EntityId> {
        self.pools.get_mut(name).and_then(Vec::pop)
    }

    /// 把实体放回池中（调用方负责停用/清零速度/移到屏外）。
    pub fn pool_put(&mut self, name: &str, id: EntityId) {
        self.pools.entry(name.to_string()).or_default().push(id);
    }

    /// 池中当前可复用实体数。
    pub fn pool_available(&self, name: &str) -> usize {
        self.pools.get(name).map(Vec::len).unwrap_or(0)
    }

    /// 清空全部池（Stop 回滚时随 RuntimeApi 丢弃，这里仅为显式重置）。
    pub fn pool_clear(&mut self) {
        self.pools.clear();
    }

    /// 显式保存：拷贝世界 → 剔除运行期新建组件 → 写 `.bscene`。
    ///
    /// 这样“运行期 AddComponent 默认不落盘”有真实实现，而不是口头承诺。
    // ── 音频 host ────────────────────────────────────────────────────────────

    /// Play 进场：把所有 `play_on_awake` 的 AudioSource 起播，同步 AudioListener。
    pub fn audio_start_scene(
        &mut self,
        world: &EntityWorld,
        project_root: &std::path::Path,
    ) -> usize {
        self.audio.start_scene(world, project_root)
    }

    /// 单条 AudioSource 起播（等价 Unity `AudioSource.Play()`）。
    pub fn audio_play(
        &mut self,
        world: &EntityWorld,
        id: EntityId,
        index: usize,
        project_root: &std::path::Path,
    ) -> Result<String, String> {
        self.audio.play_entity(world, id, index, project_root)
    }

    pub fn audio_stop(&mut self) -> usize {
        let n = self.audio.voices.len();
        self.audio.stop();
        n
    }

    pub fn audio_stop_entity(&mut self, id: EntityId) -> usize {
        self.audio.stop_entity(id)
    }

    pub fn audio_pause(&mut self) {
        self.audio.set_paused(true);
    }

    pub fn audio_resume(&mut self) {
        self.audio.set_paused(false);
    }

    /// 运行期改音频字段：同时写组件数据与在播 voice（Unity 语义）。
    pub fn audio_set(
        &mut self,
        world: &mut EntityWorld,
        id: EntityId,
        index: usize,
        field: &str,
        value: crate::component::FieldValue,
    ) -> Result<(), String> {
        let e = world.get_mut(id).ok_or_else(|| "实体不存在".to_string())?;
        crate::component::set_field(
            e,
            crate::component::ComponentKind::Audio,
            index,
            field,
            value,
        )?;
        let src = e
            .audios
            .get(index)
            .ok_or_else(|| "AudioSource 不存在".to_string())?
            .clone();
        let (gain, pitch, looping, blend, min_d, max_d, rolloff) = (
            if src.mute { 0.0 } else { src.volume },
            src.pitch,
            src.looping,
            src.spatial_blend,
            src.min_dist,
            src.max_dist,
            src.rolloff_mode,
        );
        for v in self.audio.voices.iter_mut().filter(|v| v.entity == id.0) {
            v.gain = gain;
            v.pitch = pitch;
            v.looping = looping;
            v.spatial_blend = blend;
            v.min_dist = min_d.max(0.01);
            v.max_dist = max_d.max(min_d + 0.01);
            v.rolloff = rolloff;
        }
        Ok(())
    }

    /// 一次性音效（不占用 AudioSource 的播放槽；Unity `PlayOneShot`）。
    pub fn audio_play_one_shot(
        &mut self,
        world: &EntityWorld,
        id: EntityId,
        clip: &str,
        volume: f32,
        project_root: &std::path::Path,
    ) -> Result<String, String> {
        if clip.trim().is_empty() {
            return Err("play_one_shot 需要 clip".to_string());
        }
        let e = world.get(id).ok_or_else(|| "实体不存在".to_string())?;
        // 优先单文件 assets 包（PCM 双键），未命中回落开发态目录/asset.json。
        let c = crate::audio::resolve_audio_clip(project_root, clip)?;
        let (pos, blend, min_d, max_d, rolloff) = match e.audios.first() {
            Some(a) => (e.transform.pos, a.spatial_blend, a.min_dist, a.max_dist, a.rolloff_mode),
            None => (e.transform.pos, 1.0, 1.0, 50.0, 0),
        };
        self.audio.voices.push(crate::audio::SourceVoice {
            entity: id.0,
            clip: clip.to_string(),
            samples: c.samples.clone(),
            channels: c.channels,
            src_rate: c.sample_rate,
            cursor: 0.0,
            gain: volume.clamp(0.0, 4.0),
            pitch: 1.0,
            looping: false,
            paused: false,
            spatial_blend: blend,
            pos,
            min_dist: min_d.max(0.01),
            max_dist: max_d.max(min_d + 0.01),
            rolloff,
        });
        Ok(format!("clip={clip} sr={} frames={}", c.sample_rate, c.frames))
    }

    /// 播放状态（脚本 `audio_state` 用）：`(playing, 已播秒数, clip, voice 数)`。
    pub fn audio_state(&self, id: EntityId) -> (bool, f32, String, usize) {
        let vs: Vec<&crate::audio::SourceVoice> =
            self.audio.voices.iter().filter(|v| v.entity == id.0).collect();
        let playing = vs.iter().any(|v| !v.paused && v.cursor < v.samples.len() as f64);
        let t = vs
            .first()
            .map(|v| (v.cursor / (v.src_rate.max(1) as f64 * v.pitch.max(0.01) as f64)) as f32)
            .unwrap_or(0.0);
        let clip = vs.first().map(|v| v.clip.clone()).unwrap_or_default();
        (playing, t, clip, vs.len())
    }
    /// `AudioListener.volume`（全局主音量）。
    pub fn audio_listener_volume(&mut self, volume: f32) -> f32 {
        self.audio.listener_volume = volume.clamp(0.0, 4.0);
        self.audio.listener_volume
    }

    pub fn audio_listener_volume_get(&self) -> f32 {
        self.audio.listener_volume
    }

    /// 离线混音（无设备也能验收）：返回 48k 单声道样本。
    pub fn audio_mix_offline(&mut self, seconds: f32) -> Vec<f32> {
        self.audio.mix(seconds)
    }

    /// 离线渲染到 WAV 文件。
    pub fn audio_export_wav(
        &mut self,
        path: &std::path::Path,
        seconds: f32,
    ) -> Result<usize, String> {
        let mixed = self.audio.mix(seconds);
        crate::audio::write_wav_mono(path, &mixed, crate::audio::AUDIO_SR)?;
        Ok(mixed.len())
    }
    pub fn save_scene(&self, world: &EntityWorld, path: &std::path::Path) -> Result<(), String> {
        let mut tmp = EntityWorld::new(world.scene_name.clone());
        tmp.restore_world(&world.snapshot_world());
        // 从大到小删，避免下标前移导致删错实例。
        let mut targets: Vec<(EntityId, ComponentKind, usize)> = self.created.clone();
        targets.sort_by(|a, b| b.2.cmp(&a.2));
        for (id, kind, idx) in targets {
            if let Some(e) = tmp.get_mut(id) {
                let _ = component::remove_at(e, kind, idx);
            }
        }
        crate::scene_io::save_world_to_path(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{ColliderComp, ColliderShape, EntityKind, RigidbodyComp};

    fn world() -> (EntityWorld, EntityId, EntityId) {
        let mut w = EntityWorld::new("script_comp");
        let ground = w.insert("ground", "Ground", EntityKind::default());
        {
            let e = w.get_mut(ground).unwrap();
            e.transform.pos = [0.0, -0.5, 0.0];
            e.colliders.push(ColliderComp {
                size: [10.0, 1.0, 10.0],
                ..Default::default()
            });
        }
        let body = w.insert("body", "Body", EntityKind::default());
        {
            let e = w.get_mut(body).unwrap();
            e.transform.pos = [0.0, 3.0, 0.0];
        }
        (w, ground, body)
    }

    #[test]
    fn add_component_is_generic_and_unique_returns_existing() {
        let (mut w, _g, body) = world();
        let mut api = RuntimeApi::new();
        // 唯一组件（AudioListener）：第二次 Add 返回已有下标，不产生第二个。
        let i0 = api
            .add_component(&mut w, body, ComponentKind::AudioListener)
            .unwrap();
        let i1 = api
            .add_component(&mut w, body, ComponentKind::AudioListener)
            .unwrap();
        assert_eq!((i0, i1), (0, 0));
        assert_eq!(
            component::count(w.get(body).unwrap(), ComponentKind::AudioListener),
            1,
            "唯一组件不能出现第二个"
        );
        // AudioSource 在 Unity 里允许一个对象挂多个实例 → 非唯一。
        let s0 = api.add_component(&mut w, body, ComponentKind::Audio).unwrap();
        let s1 = api.add_component(&mut w, body, ComponentKind::Audio).unwrap();
        assert_eq!((s0, s1), (0, 1), "Audio 非唯一，应产生第二个实例");
        // 非唯一组件 Light：两次两个实例（Unity 允许挂多个 Light）
        let l0 = api.add_component(&mut w, body, ComponentKind::Light).unwrap();
        let l1 = api.add_component(&mut w, body, ComponentKind::Light).unwrap();
        assert_eq!((l0, l1), (0, 1));
        // 非唯一组件：两次是两个实例。
        let a = api.add_component(&mut w, body, ComponentKind::Collider).unwrap();
        let b = api.add_component(&mut w, body, ComponentKind::Collider).unwrap();
        assert_eq!((a, b), (0, 1));
    }

    #[test]
    fn get_set_works_on_any_registered_kind() {
        let (mut w, _g, body) = world();
        let mut api = RuntimeApi::new();
        api.add_component(&mut w, body, ComponentKind::Camera).unwrap();
        api.set_component(
            &mut w,
            body,
            ComponentKind::Camera,
            0,
            "fov",
            FieldValue::F32(75.0),
        )
        .unwrap();
        match api.get_component(&w, body, ComponentKind::Camera, 0, "fov").unwrap() {
            FieldValue::F32(v) => assert!((v - 75.0).abs() < 0.01),
            other => panic!("类型不对：{other:?}"),
        }
    }

    #[test]
    fn animator_and_animation_runtime_get_set() {
        let (mut w, _g, body) = world();
        let mut api = RuntimeApi::new();

        // Animator：唯一组件，add 第二次返回同一实例；字段 set/get 走通用 schema。
        let i0 = api.add_component(&mut w, body, ComponentKind::Animator).unwrap();
        let i1 = api.add_component(&mut w, body, ComponentKind::Animator).unwrap();
        assert_eq!((i0, i1), (0, 0));
        api.set_component(
            &mut w,
            body,
            ComponentKind::Animator,
            0,
            "controller",
            FieldValue::Text("anim/elaina.controller".into()),
        )
        .unwrap();
        api.set_component(
            &mut w,
            body,
            ComponentKind::Animator,
            0,
            "speed",
            FieldValue::F32(0.75),
        )
        .unwrap();
        api.set_component(
            &mut w,
            body,
            ComponentKind::Animator,
            0,
            "update_mode",
            FieldValue::Choice(1),
        )
        .unwrap();
        match api
            .get_component(&w, body, ComponentKind::Animator, 0, "controller")
            .unwrap()
        {
            FieldValue::Text(s) => assert_eq!(s, "anim/elaina.controller"),
            other => panic!("controller 应为 Text：{other:?}"),
        }
        match api
            .get_component(&w, body, ComponentKind::Animator, 0, "speed")
            .unwrap()
        {
            FieldValue::F32(v) => assert!((v - 0.75).abs() < 1e-6),
            other => panic!("speed 应为 F32：{other:?}"),
        }
        match api
            .get_component(&w, body, ComponentKind::Animator, 0, "update_mode")
            .unwrap()
        {
            FieldValue::Choice(i) => assert_eq!(i, 1),
            other => panic!("update_mode 应为 Choice：{other:?}"),
        }

        // Animation：默认剪辑/循环模式/自动播放。
        api.add_component(&mut w, body, ComponentKind::Animation).unwrap();
        api.set_component(
            &mut w,
            body,
            ComponentKind::Animation,
            0,
            "clip",
            FieldValue::Text("Walk_Loop".into()),
        )
        .unwrap();
        api.set_component(
            &mut w,
            body,
            ComponentKind::Animation,
            0,
            "wrap_mode",
            FieldValue::Choice(1),
        )
        .unwrap();
        api.set_component(
            &mut w,
            body,
            ComponentKind::Animation,
            0,
            "play_on_awake",
            FieldValue::Bool(false),
        )
        .unwrap();
        match api
            .get_component(&w, body, ComponentKind::Animation, 0, "clip")
            .unwrap()
        {
            FieldValue::Text(s) => assert_eq!(s, "Walk_Loop"),
            other => panic!("clip 应为 Text：{other:?}"),
        }
        match api
            .get_component(&w, body, ComponentKind::Animation, 0, "wrap_mode")
            .unwrap()
        {
            FieldValue::Choice(i) => assert_eq!(i, 1),
            other => panic!("wrap_mode 应为 Choice：{other:?}"),
        }
        match api
            .get_component(&w, body, ComponentKind::Animation, 0, "play_on_awake")
            .unwrap()
        {
            FieldValue::Bool(b) => assert!(!b),
            other => panic!("play_on_awake 应为 Bool：{other:?}"),
        }

        // 未知字段必须报错（schema 校验），不能静默吞掉。
        assert!(api
            .set_component(
                &mut w,
                body,
                ComponentKind::Animator,
                0,
                "no_such_field",
                FieldValue::Bool(true),
            )
            .is_err());
    }

    #[test]
    fn runtime_created_rigidbody_plus_collider_falls_and_lands() {
        let (mut w, _g, body) = world();
        let mut api = RuntimeApi::new();
        api.add_component(&mut w, body, ComponentKind::Rigidbody).unwrap();
        api.add_component(&mut w, body, ComponentKind::Collider).unwrap();
        for _ in 0..200 {
            api.step(&mut w, 0.02);
        }
        let y = w.get(body).unwrap().transform.pos[1];
        assert!((y - 0.5).abs() < 0.03, "运行期加的刚体+碰撞体应落到地面，实际 y={y}");
        assert!(api.is_grounded(body));
    }

    #[test]
    fn gravity_is_global_and_readable() {
        let (mut w, _g, body) = world();
        let mut api = RuntimeApi::new();
        api.add_component(&mut w, body, ComponentKind::Rigidbody).unwrap();
        api.set_gravity([0.0, -20.0, 0.0]);
        assert_eq!(api.gravity(), [0.0, -20.0, 0.0]);
        for _ in 0..10 {
            api.step(&mut w, 0.02);
        }
        let vy = api.velocity(body)[1];
        assert!((vy + 20.0 * 0.2).abs() < 0.3, "重力 -20 时 0.2s 后 vy≈-4，实际 {vy}");
    }

    #[test]
    fn runtime_created_components_do_not_land_on_disk_by_default() {
        let (mut w, _g, body) = world();
        {
            // 先给一个“编辑期”组件，保证场景本身有内容
            let e = w.get_mut(body).unwrap();
            e.rigidbodies.push(RigidbodyComp::default());
        }
        let mut api = RuntimeApi::new();
        api.add_component(&mut w, body, ComponentKind::Collider).unwrap();
        assert!(api.is_runtime_created(body, ComponentKind::Collider, 0));

        let dir = std::env::temp_dir().join("becf_script_comp_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.bscene");
        api.save_scene(&w, &path).unwrap();
        let back = crate::scene_io::load_world_from_path(&path).unwrap();
        let b = back.by_scene_id("body").unwrap();
        let e = back.get(b).unwrap();
        assert_eq!(e.rigidbodies.len(), 1, "编辑期刚体应保留");
        assert_eq!(e.colliders.len(), 0, "运行期新建的 Collider 默认不落盘");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn remove_component_fixes_created_indices() {
        let (mut w, _g, body) = world();
        let mut api = RuntimeApi::new();
        api.add_component(&mut w, body, ComponentKind::Collider).unwrap();
        api.add_component(&mut w, body, ComponentKind::Collider).unwrap();
        assert!(api.is_runtime_created(body, ComponentKind::Collider, 1));
        api.remove_component(&mut w, body, ComponentKind::Collider, 0)
            .unwrap();
        assert_eq!(component::count(w.get(body).unwrap(), ComponentKind::Collider), 1);
        assert!(
            api.is_runtime_created(body, ComponentKind::Collider, 0),
            "删掉第 0 个后，原第 1 个应变成第 0 个且仍是运行期创建"
        );
    }

    #[test]
    fn collider_shape_is_available_to_scripts() {
        let (mut w, _g, body) = world();
        let mut api = RuntimeApi::new();
        let i = api.add_component(&mut w, body, ComponentKind::Collider).unwrap();
        api.set_component(
            &mut w,
            body,
            ComponentKind::Collider,
            i,
            "shape",
            FieldValue::Choice(ColliderShape::Sphere.index()),
        )
        .unwrap();
        assert_eq!(
            w.get(body).unwrap().colliders[0].shape,
            ColliderShape::Sphere
        );
    }

    // ── 音频 host ────────────────────────────────────────────────────────────

    fn tone_wav(sr: u32, ms: u32) -> Vec<u8> {
        let frames = (sr as f32 * ms as f32 / 1000.0) as usize;
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / sr as f32;
            let s = if (t * 440.0).fract() < 0.5 { 0.5 } else { -0.5 };
            pcm.extend_from_slice(&((s * 32767.0) as i16).to_le_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + pcm.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&sr.to_le_bytes());
        out.extend_from_slice(&(sr * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        out.extend_from_slice(&pcm);
        out
    }

    fn audio_world(root: &std::path::Path) -> (EntityWorld, EntityId) {
        std::fs::create_dir_all(root.join("samples")).unwrap();
        std::fs::write(root.join("samples/tone.wav"), tone_wav(8000, 150)).unwrap();
        let mut w = EntityWorld::new("audio_host");
        let id = w.insert("src", "Src", EntityKind::default());
        let mut api = RuntimeApi::new();
        let i = api.add_component(&mut w, id, ComponentKind::Audio).unwrap();
        api.set_component(&mut w, id, ComponentKind::Audio, i, "clip", FieldValue::Text("samples/tone.wav".to_string()))
            .unwrap();
        api.set_component(&mut w, id, ComponentKind::Audio, i, "play_on_awake", FieldValue::Bool(true))
            .unwrap();
        (w, id)
    }

    #[test]
    fn audio_host_start_pause_resume_stop() {
        let root = std::env::temp_dir().join("becf_audio_host1");
        let (w, id) = audio_world(&root);
        let mut api = RuntimeApi::new();
        assert_eq!(api.audio_start_scene(&w, &root), 1, "play_on_awake 应起播");
        assert_eq!(api.audio.voices.len(), 1);
        api.audio_pause();
        let silent = api.audio_mix_offline(0.05);
        assert!(silent.iter().all(|s| s.abs() < 1e-6), "暂停期间必须静音");
        api.audio_resume();
        let loud = api.audio_mix_offline(0.05);
        assert!(loud.iter().any(|s| s.abs() > 1e-3), "恢复后应有声");
        assert_eq!(api.audio_stop(), 1);
        assert!(api.audio.voices.is_empty());
        // Stop 回滚：场景数据里的 AudioSource 仍在，且 play_on_awake 不变
        let a = &w.get(id).unwrap().audios[0];
        assert!(a.play_on_awake && !a.clip.is_empty());
    }

    #[test]
    fn audio_host_set_and_listener_volume_affect_playback() {
        let root = std::env::temp_dir().join("becf_audio_host2");
        let (mut w, id) = audio_world(&root);
        let mut api = RuntimeApi::new();
        api.audio_start_scene(&w, &root);
        let peak = |v: &[f32]| v.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        let full = peak(&api.audio_mix_offline(0.05));
        // 主音量 0.25 → 峰值应降到约四分之一
        api.audio_listener_volume(0.25);
        api.audio.voices[0].cursor = 0.0;
        let quiet = peak(&api.audio_mix_offline(0.05));
        assert!(quiet < full * 0.4, "listener_volume 0.25 应显著降低输出：full={full} quiet={quiet}");
        api.audio_listener_volume(1.0);
        // 运行期 mute → voice gain 0
        api.audio_set(&mut w, id, 0, "mute", FieldValue::Bool(true))
            .expect("audio_set");
        assert_eq!(api.audio.voices[0].gain, 0.0, "mute 应作用到在播 voice");
        // 运行期 volume 写回组件
        api.audio_set(&mut w, id, 0, "volume", FieldValue::F32(0.5))
            .unwrap();
        assert!((w.get(id).unwrap().audios[0].volume - 0.5).abs() < 1e-6);
        // 离线导出 WAV：文件头合法且能回读
        let out = root.join("render.wav");
        let n = api.audio_export_wav(&out, 0.1).expect("导出 WAV");
        assert_eq!(n, 4800, "0.1s@48k");
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
    }

    // ── 鼠标视角数值约定（M-F2）：yaw=π 面向 -Z、右向 (-cos yaw, sin yaw)、
    //    dx>0 → yaw -= dx·s、dy<0 → pitch -= dy·s。脚本与渲染共用这一份。 ──

    fn cam_world(yaw: f32, pitch: f32) -> (EntityWorld, EntityId) {
        let mut w = EntityWorld::new("mouse_look");
        let id = w.insert("cam", "Main Camera", EntityKind::default());
        {
            let e = w.get_mut(id).unwrap();
            e.transform.pos = [0.0, 1.6, 0.0];
            e.transform.yaw = yaw;
            e.cameras.push(crate::entity::CameraComp {
                main: true,
                pitch,
                ..Default::default()
            });
        }
        (w, id)
    }

    #[test]
    fn yaw_pi_faces_negative_z_and_right_matches_cross_product() {
        let f = RuntimeApi::camera_basis(std::f32::consts::PI, 0.0);
        assert!(f.0[2] < -0.999, "yaw=π 必须面向 -Z，实际 {:?}", f.0);
        assert!(f.0[0].abs() < 1e-6 && f.0[1].abs() < 1e-6);
        // 右向 = (-cos yaw, 0, sin yaw) = (1, 0, 0)（yaw=π）
        assert!((f.1[0] - 1.0).abs() < 1e-6, "右向应为 +X，实际 {:?}", f.1);
        assert!(f.1[1].abs() < 1e-6);
        assert!(f.1[2].abs() < 1e-6);
        // 与相机组件自己的 resolve_world 完全同一口径（改一处必须同步另一处）
        let (eye, target) = crate::entity::CameraComp {
            main: true,
            pitch: 0.0,
            ..Default::default()
        }
        .resolve_world([0.0, 0.0, 0.0], std::f32::consts::PI);
        let d = [
            target[0] - eye[0],
            target[1] - eye[1],
            target[2] - eye[2],
        ];
        assert!(
            (d[2] - f.0[2]).abs() < 1e-5 && (d[0] - f.0[0]).abs() < 1e-5,
            "camera_basis 与 resolve_world 前向不一致：{d:?} vs {:?}",
            f.0
        );
    }

    #[test]
    fn mouse_dx_positive_decreases_yaw_and_turns_right() {
        let s = 0.0025;
        let (yaw0, pitch0) = (std::f32::consts::PI, 0.0);
        let (yaw, pitch) = RuntimeApi::mouse_look_apply(yaw0, pitch0, 100.0, 0.0, s);
        assert!(yaw < yaw0 - 0.2, "dx>0 必须让 yaw 变小：{yaw0} -> {yaw}");
        assert!((pitch - pitch0).abs() < 1e-6, "纯水平移动不能改 pitch");
        // 新前向应朝原右向（+X）偏：forward.x > 0
        let (f, _) = RuntimeApi::camera_basis(yaw, pitch);
        assert!(f[0] > 0.2, "右转后前向应有 +X 分量，实际 {:?}", f);
        // 反方向对称：dx<0 → yaw 变大（越过 π 后归一到 -π 一侧，故不能直接比大小，
        // 用前向的 -X 分量判定「确实向左转了」+ 归一后数值对拍）。
        let (yaw_l, _) = RuntimeApi::mouse_look_apply(yaw0, pitch0, -100.0, 0.0, s);
        let (fl, _) = RuntimeApi::camera_basis(yaw_l, 0.0);
        assert!(fl[0] < -0.2, "左转后前向应有 -X 分量，实际 {:?}", fl);
        let expect = RuntimeApi::wrap_yaw(yaw0 + 0.25);
        assert!(
            (yaw_l - expect).abs() < 1e-3,
            "dx<0 应为 yaw+0.25 归一：{yaw_l} vs {expect}"
        );
    }

    #[test]
    fn mouse_dy_negative_pitches_up_and_dy_positive_pitches_down() {
        let s = 0.0025;
        let (_, up) = RuntimeApi::mouse_look_apply(0.0, 0.0, 0.0, -100.0, s);
        assert!(up > 0.0, "dy<0（上推）必须抬头：pitch={up}");
        let (_, down) = RuntimeApi::mouse_look_apply(0.0, 0.0, 0.0, 100.0, s);
        assert!(down < 0.0, "dy>0（下拉）必须低头：pitch={down}");
        // 前向 y 分量随 pitch 抬升
        let (f_up, _) = RuntimeApi::camera_basis(0.0, up);
        assert!(f_up[1] > 0.0, "抬头后 forward.y 必须 >0，实际 {:?}", f_up);
    }

    #[test]
    fn mouse_look_clamps_pitch_and_wraps_yaw() {
        let s = 0.01;
        let (_, hi) = RuntimeApi::mouse_look_apply(0.0, 0.0, 0.0, -100000.0, s);
        assert!(
            (hi - crate::entity::CameraComp::PITCH_LIMIT).abs() < 1e-4,
            "pitch 必须钳在 +89°，实际 {hi}"
        );
        let (_, lo) = RuntimeApi::mouse_look_apply(0.0, 0.0, 0.0, 100000.0, s);
        assert!(
            (lo + crate::entity::CameraComp::PITCH_LIMIT).abs() < 1e-4,
            "pitch 必须钳在 -89°，实际 {lo}"
        );
        // yaw 归一：π + 0.1 → -π + 0.1（脚本 yaw==π 判定不因多圈失效）
        let (y, _) = RuntimeApi::mouse_look_apply(std::f32::consts::PI, 0.0, -40.0, 0.0, s);
        assert!(
            y < 0.0 && (y - (-std::f32::consts::PI + 0.4)).abs() < 1e-3,
            "yaw 必须归一到 (-π, π]，实际 {y}"
        );
        assert!((RuntimeApi::wrap_yaw(0.5) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn mouse_look_writes_camera_entity_and_zero_sens_is_noop() {
        let (mut w, cam) = cam_world(std::f32::consts::PI, 0.0);
        let mut api = RuntimeApi::new();
        let (yaw, pitch) = api
            .mouse_look(&mut w, cam, 120.0, -60.0, 0.0025)
            .expect("相机存在");
        let e = w.get(cam).unwrap();
        assert!((e.transform.yaw - yaw).abs() < 1e-6, "yaw 应写回 Transform");
        assert!((e.cameras[0].pitch - pitch).abs() < 1e-6, "pitch 应写回 CameraComp");
        assert!(yaw < std::f32::consts::PI && pitch > 0.0);
        // sensitivity=0：鼠标不动视角（脚本可以据此关掉灵敏度）
        let before = (e.transform.yaw, e.cameras[0].pitch);
        api.mouse_look(&mut w, cam, 999.0, 999.0, 0.0).unwrap();
        let after = w.get(cam).unwrap();
        assert!((after.transform.yaw - before.0).abs() < 1e-6);
        assert!((after.cameras[0].pitch - before.1).abs() < 1e-6);
        // 无相机组件的实体返回 None（不写任何状态）
        let (mut w2, plain) = cam_world(0.0, 0.0);
        w2.get_mut(plain).unwrap().cameras.clear();
        assert!(api.mouse_look(&mut w2, plain, 10.0, 10.0, 0.0025).is_none());
    }
}
