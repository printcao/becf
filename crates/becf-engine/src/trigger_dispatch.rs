//! 2D 触发区边沿事件 → 动态体脚本派发（非冻结宿主层）。
//!
//! 物理求解器（[`crate::physics2d`]）只负责产出本帧的进入/离开边沿
//! [`TriggerEvents`]，不认识脚本。本模块是**纯解析层**：
//!
//! 1. 对每条 `(动态体, 触发器)` 转移，取触发器的 `scene_id`（缺失回退 `name`）；
//! 2. 只保留动态体上**启用的脚本**（`ScriptComp.enabled`），无脚本的实体静默跳过
//!    （不 panic、不产生空派发）；
//! 3. 由宿主（`LevelGame` / 无头回放）把结果推进 [`crate::runtime_api::RuntimeApi`]
//!    的触发收件箱，脚本在 `update` 里经既有 `get_component(me,"Collider2D",0,
//!    "trigger_enter"|"trigger_exit")` 边沿读取（每事件只投递一次）。
//!
//! 之所以不直接 `body.call("trigger_enter", …)`：每实体已编译脚本的 VM 句柄
//! （`SceneRuntime.slots`）是私有字段，而 `scene_runtime.rs` 处于冻结清单、不允许
//! 修改；`RuntimeApi` 是冻结的 `EntityHost` 与宿主循环之间唯一共享的可变状态，
//! 因此用“边沿队列 + 脚本轮询读取”的等价事件通道落地（详见交付报告“限制”）。

use crate::entity::{EntityId, EntityWorld};
use crate::physics2d::{TriggerEventKind, TriggerEvents};

/// 脚本侧事件名（与 `start`/`tick`/`interact` 同一套小写下划线风格）。
pub fn event_name(kind: TriggerEventKind) -> &'static str {
    match kind {
        TriggerEventKind::Enter => "trigger_enter",
        TriggerEventKind::Stay => "trigger_stay",
        TriggerEventKind::Exit => "trigger_exit",
    }
}

/// 固体接触（非 trigger）的脚本事件名。
///
/// 与触发事件**同一套读法**（`get_component(me,"Collider2D",0,<事件名>)`），
/// 只是字段名不同：`collision_enter` / `collision_stay` / `collision_exit`。
pub fn contact_event_name(kind: TriggerEventKind) -> &'static str {
    match kind {
        TriggerEventKind::Enter => "collision_enter",
        TriggerEventKind::Stay => "collision_stay",
        TriggerEventKind::Exit => "collision_exit",
    }
}

/// 一条待派发给脚本的固体接触边。
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptContactDispatch {
    /// 被求解体（事件的实际承受方；接 `collision_*` 的脚本挂在它身上）。
    pub a: EntityId,
    /// 对方（墙/地面/另一个刚体）。
    pub b: EntityId,
    /// 对方的稳定标识（`scene_id` → 名字 → `?`）；瓦片地面为 `<tile>`。
    pub b_scene_id: String,
    pub kind: TriggerEventKind,
    /// 接触面法线（由 b 指向 a）。
    pub nx: f32,
    pub ny: f32,
    /// `a` 上启用的脚本路径。
    pub script_paths: Vec<String>,
}

/// 把本帧固体接触边沿解析成“发给被撞实体脚本”的派发记录。
///
/// 规则与 [`resolve_script_dispatches`] 完全一致：只派给有启用脚本、且层级激活的
/// 实体；无脚本静默跳过。瓦片地面（`EntityId::from_u64(u64::MAX)`）用
/// `<tile>` 作为对方标识。
pub fn resolve_contact_dispatches(
    world: &EntityWorld,
    events: &TriggerEvents,
) -> Vec<ScriptContactDispatch> {
    let mut out = Vec::new();
    let mut push = |edge: &crate::physics2d::ContactEdge, out: &mut Vec<ScriptContactDispatch>| {
        let Some(a_e) = world.get(edge.a) else {
            return;
        };
        if !a_e.active_in_hierarchy(world) {
            return;
        }
        let script_paths: Vec<String> = a_e
            .scripts
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.path.clone())
            .collect();
        if script_paths.is_empty() {
            return;
        }
        out.push(ScriptContactDispatch {
            a: edge.a,
            b: edge.b,
            b_scene_id: contact_label(world, edge.b),
            kind: edge.kind,
            nx: edge.nx,
            ny: edge.ny,
            script_paths,
        });
    };
    for e in &events.contact_entered {
        push(e, &mut out);
    }
    for e in &events.contact_stayed {
        push(e, &mut out);
    }
    for e in &events.contact_exited {
        push(e, &mut out);
    }
    out
}

/// 固体接触对方的稳定标识；瓦片用 `<tile>`。
pub fn contact_label(world: &EntityWorld, id: EntityId) -> String {
    if id == EntityId::from_u64(u64::MAX) {
        return "<tile>".to_string();
    }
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
}

/// 触发器对外的稳定标识：优先 `scene_id`，为空时回退实体名，再缺省 `?`。
pub fn trigger_label(world: &EntityWorld, trigger: EntityId) -> String {
    world
        .get(trigger)
        .map(|e| {
            if e.scene_id.is_empty() {
                e.name.clone()
            } else {
                e.scene_id.clone()
            }
        })
        .unwrap_or_else(|| "?".to_string())
}

/// 一条待派发给动态体脚本的触发转移。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptTriggerDispatch {
    /// 发生重叠的动态体（事件对的第一个 id）。
    pub dynamic: EntityId,
    /// 触发器实体（事件对的第二个 id）。
    pub trigger: EntityId,
    /// 触发器的 `scene_id`（脚本参数；缺失时为名字或 `?`）。
    pub trigger_scene_id: String,
    /// 进入还是离开。
    pub kind: TriggerEventKind,
    /// 动态体上启用的脚本路径（每个脚本一条派发）。
    pub script_paths: Vec<String>,
}

/// 把本帧触发边沿解析成“发给动态体脚本”的派发记录。
///
/// * 动态体已被销毁、或没有任何启用脚本、或实体在层级中未激活时跳过；
/// * 同一帧内先 enter 后 exit（薄触发区高速穿过）会保留两条记录，顺序与
///   [`TriggerEvents::transitions`] 一致。
pub fn resolve_script_dispatches(
    world: &EntityWorld,
    events: &TriggerEvents,
) -> Vec<ScriptTriggerDispatch> {
    let mut out = Vec::with_capacity(events.transitions.len());
    for tr in &events.transitions {
        let (dynamic, trigger) = tr.pair;
        let Some(dyn_e) = world.get(dynamic) else {
            continue;
        };
        // 与 SceneRuntime 的 update 调度口径一致：层级未激活的实体不派发。
        if !dyn_e.active_in_hierarchy(world) {
            continue;
        }
        let script_paths: Vec<String> = dyn_e
            .scripts
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.path.clone())
            .collect();
        if script_paths.is_empty() {
            // 未挂脚本（或全部禁用）：静默跳过，不 panic、不写日志。
            continue;
        }
        out.push(ScriptTriggerDispatch {
            dynamic,
            trigger,
            trigger_scene_id: trigger_label(world, trigger),
            kind: tr.kind,
            script_paths,
        });
    }
    out
}

/// 对每条派发、每个启用脚本调用一次 `sink`。
///
/// `sink(dynamic_id, script_path, kind, trigger_scene_id)`：宿主可据此写日志、
/// 推进运行期收件箱或在单测里记录调用。
pub fn dispatch_to_scripts<F>(
    world: &EntityWorld,
    events: &TriggerEvents,
    mut sink: F,
) where
    F: FnMut(EntityId, &str, TriggerEventKind, &str),
{
    for d in resolve_script_dispatches(world, events) {
        for path in &d.script_paths {
            sink(d.dynamic, path, d.kind, &d.trigger_scene_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{Collider2DComp, EntityKind, Rigidbody2DComp, ScriptComp};
    use crate::physics2d::{step_world_tracked, Physics2DState, FIXED_DT};

    fn make_world() -> EntityWorld {
        EntityWorld::new("trigger_dispatch_test")
    }

    /// 加一个静态触发区（中心 x=0，全宽 1、全高 2）。
    fn add_trigger(w: &mut EntityWorld) -> EntityId {
        let id = w.insert("triggerzone", "TriggerZone", EntityKind::Other);
        let e = w.get_mut(id).unwrap();
        e.transform.pos = [0.0, 0.0, 0.0];
        e.scene_id = "triggerzone".to_string();
        e.colliders2d.push(Collider2DComp {
            size_x: 1.0,
            size_y: 2.0,
            is_trigger: true,
            ..Collider2DComp::default()
        });
        id
    }

    /// 加一个带水平速度的动态体；`with_script` 时挂一个启用的 BECF 脚本。
    fn add_runner(w: &mut EntityWorld, x: f32, vx: f32, with_script: bool) -> EntityId {
        let id = w.insert("runner", "Runner", EntityKind::Other);
        let e = w.get_mut(id).unwrap();
        e.transform.pos = [x, 0.0, 0.0];
        e.scene_id = "runner".to_string();
        e.colliders2d.push(Collider2DComp {
            size_x: 1.0,
            size_y: 1.0,
            ..Collider2DComp::default()
        });
        let mut rb = Rigidbody2DComp::default();
        rb.velocity_x = vx;
        rb.gravity_scale = 0.0;
        e.bodies2d.push(rb);
        if with_script {
            e.scripts.push(ScriptComp {
                event: "update".to_string(),
                path: "scripts/trigger.becf".to_string(),
                line: 1,
                enabled: true,
            });
        }
        id
    }

    /// 跑若干帧，把每帧派发给脚本的 `(事件名, 触发器scene_id)` 累计进 `calls`。
    fn run_collect(
        w: &mut EntityWorld,
        state: &mut Physics2DState,
        frames: u32,
    ) -> Vec<(String, String)> {
        let mut calls = Vec::new();
        for _ in 0..frames {
            let (_stats, events) = step_world_tracked(w, FIXED_DT, state);
            dispatch_to_scripts(w, &events, |_dyn, _path, kind, zone| {
                calls.push((event_name(kind).to_string(), zone.to_string()));
            });
        }
        calls
    }

    #[test]
    fn enter_dispatched_once_and_not_repeated_while_staying() {
        let mut w = make_world();
        add_trigger(&mut w);
        // 初始就与触发区重叠，且速度为 0：第一帧 enter，之后停留不得重复。
        add_runner(&mut w, 0.0, 0.0, true);
        let mut state = Physics2DState::default();

        let calls = run_collect(&mut w, &mut state, 30);
        let enters: Vec<_> = calls
            .iter()
            .filter(|(n, _)| n == "trigger_enter")
            .collect();
        assert_eq!(enters.len(), 1, "停留期间 enter 必须只派发一次：{calls:?}");
        assert_eq!(enters[0].1, "triggerzone");
        assert!(
            calls.iter().all(|(n, _)| n != "trigger_exit"),
            "尚未离开不应有 exit：{calls:?}"
        );
    }

    #[test]
    fn exit_dispatched_once_after_leaving() {
        let mut w = make_world();
        add_trigger(&mut w);
        // 从左侧以 4u/s 穿过宽 1 的触发区，90 帧足够 enter→exit。
        add_runner(&mut w, -3.0, 4.0, true);
        let mut state = Physics2DState::default();

        let calls = run_collect(&mut w, &mut state, 90);
        let enter_pos = calls.iter().position(|(n, _)| n == "trigger_enter").unwrap();
        let exit_pos = calls.iter().position(|(n, _)| n == "trigger_exit").unwrap();
        assert!(enter_pos < exit_pos, "enter 必须先于 exit：{calls:?}");
        assert_eq!(
            calls.iter().filter(|(n, _)| n == "trigger_enter").count(),
            1
        );
        assert_eq!(
            calls.iter().filter(|(n, _)| n == "trigger_exit").count(),
            1
        );
        assert!(calls.iter().all(|(_, z)| z == "triggerzone"));
    }

    #[test]
    fn entity_without_scripts_is_silent_and_does_not_panic() {
        let mut w = make_world();
        add_trigger(&mut w);
        // 不挂脚本：穿过触发区也不应产生任何派发，更不能 panic。
        add_runner(&mut w, -3.0, 4.0, false);
        let mut state = Physics2DState::default();

        let calls = run_collect(&mut w, &mut state, 90);
        assert!(calls.is_empty(), "无脚本实体必须静默：{calls:?}");
    }

    #[test]
    fn disabled_script_is_not_dispatched() {
        let mut w = make_world();
        add_trigger(&mut w);
        let id = add_runner(&mut w, 0.0, 0.0, true);
        // 禁用脚本组件：与“未挂脚本”等价，不派发。
        w.get_mut(id).unwrap().scripts[0].enabled = false;
        let mut state = Physics2DState::default();
        let calls = run_collect(&mut w, &mut state, 10);
        assert!(calls.is_empty(), "禁用脚本不应收到事件：{calls:?}");
    }

    #[test]
    fn trigger_scene_id_falls_back_to_name_when_empty() {
        let mut w = make_world();
        let trig = add_trigger(&mut w);
        w.get_mut(trig).unwrap().scene_id.clear();
        add_runner(&mut w, 0.0, 0.0, true);
        let mut state = Physics2DState::default();
        let calls = run_collect(&mut w, &mut state, 3);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "TriggerZone", "scene_id 为空时回退 name");
    }
}
