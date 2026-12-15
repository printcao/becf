//! 2D 动画状态机：在 [`crate::entity::SpriteAnimComp`] 单剪辑之上做状态切换。
//!
//! 本模块**不重复实现帧循环**：切状态时只把目标状态的 `row`/`frames` 写进同实体的
//! `SpriteAnimation`，并重置其 `time`、置 `playing=true`；之后的逐帧推进仍由
//! [`crate::sprite2d::SpriteRenderer2D::step`] 负责。
//!
//! 语法（写死）：
//! * 状态表 `states`：`"idle:0:0,1,2,3;run:1:4,5,6,7"`，即 `状态名:图集行:帧列表`，
//!   `;` 分隔；帧列表可为空（表示该行全部列，由 SpriteAnimation 既有逻辑解释）。
//! * 转移表 `transitions`：`"idle->run:trigger=jump;run->idle:bool=grounded"`，
//!   `;` 分隔。`trigger=名` 由 [`set_trigger`] 置位、命中后消费；
//!   `bool=名`（默认要求 true）或 `bool=名=false` 由 [`set_bool`] 维护。
//!
//! 同一帧多条转移同时满足时，按 `transitions` 文本顺序取第一条；切换日志仅在真正
//! 发生切换时输出：`[anim2d] state=<to> from=<from> trigger=<cond>`。

use crate::entity::{Animator2DComp, EntityWorld, SpriteAnimComp};

/// 一个状态的图集行与帧列表。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnimState {
    pub row: i32,
    /// 原始帧列表文本（如 `"4,5,6,7"`）；空串表示该行全部列。
    pub frames: String,
}

/// 转移条件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransitionCond {
    /// 触发型：`trigger=<name>`，命中后消费该 trigger。
    Trigger(String),
    /// 布尔型：`bool=<name>[=true|false]`。
    Bool(String, bool),
}

/// 一条状态转移。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    pub from: String,
    pub to: String,
    pub cond: TransitionCond,
}

/// 解析状态表（保持文本顺序；非法片段跳过，不 panic）。
pub fn parse_states(text: &str) -> Vec<(String, AnimState)> {
    let mut out = Vec::new();
    for piece in text.split(';') {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        let mut it = piece.split(':');
        let name = it.next().unwrap_or("").trim().to_string();
        let row = it
            .next()
            .and_then(|r| r.trim().parse::<i32>().ok())
            .unwrap_or(0);
        // 帧列表里可能含逗号，但不含冒号：剩余部分整体作为 frames。
        let frames = it.collect::<Vec<_>>().join(":").trim().to_string();
        if name.is_empty() {
            continue;
        }
        out.push((name, AnimState { row, frames }));
    }
    out
}

/// 解析转移表（保持文本顺序；非法片段跳过，不 panic）。
pub fn parse_transitions(text: &str) -> Vec<Transition> {
    let mut out = Vec::new();
    for piece in text.split(';') {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        let Some((left, right)) = piece.split_once(':') else {
            continue;
        };
        let Some((from, to)) = left.split_once("->") else {
            continue;
        };
        let from = from.trim().to_string();
        let to = to.trim().to_string();
        if from.is_empty() || to.is_empty() {
            continue;
        }
        let Some((kind, arg)) = right.split_once('=') else {
            continue;
        };
        let kind = kind.trim();
        let arg = arg.trim();
        let cond = if kind.eq_ignore_ascii_case("trigger") {
            if arg.is_empty() {
                continue;
            }
            TransitionCond::Trigger(arg.to_string())
        } else if kind.eq_ignore_ascii_case("bool") {
            // `bool=grounded`（默认 true）或 `bool=grounded=false`。
            let mut parts = arg.split('=');
            let name = parts.next().unwrap_or("").trim().to_string();
            if name.is_empty() {
                continue;
            }
            let want = parts
                .next()
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
                .unwrap_or(true);
            TransitionCond::Bool(name, want)
        } else {
            continue;
        };
        out.push(Transition { from, to, cond });
    }
    out
}

/// 置位一个 trigger（重复置位只保留一个；切换命中后消费）。
pub fn set_trigger(a: &mut Animator2DComp, name: &str) {
    let name = name.trim();
    if name.is_empty() || a.pending_triggers.iter().any(|t| t == name) {
        return;
    }
    a.pending_triggers.push(name.to_string());
}

/// 设置一个 bool 条件的当前值（upsert）。
pub fn set_bool(a: &mut Animator2DComp, name: &str, value: bool) {
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    if let Some(slot) = a.bool_values.iter_mut().find(|(n, _)| n == name) {
        slot.1 = value;
    } else {
        a.bool_values.push((name.to_string(), value));
    }
}

/// 取 bool 当前值（未设置过视为 false）。
pub fn bool_value(a: &Animator2DComp, name: &str) -> bool {
    a.bool_values
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| *v)
        .unwrap_or(false)
}

/// 找到状态名对应的 `(row, frames)`；不存在返回 `None`。
pub fn state_data<'a>(
    states: &'a [(String, AnimState)],
    name: &str,
) -> Option<&'a AnimState> {
    states.iter().find(|(n, _)| n == name).map(|(_, s)| s)
}

/// 把指定状态写入 `current` 与同实体的 `SpriteAnimation`（重置时间、开始播放）。
///
/// `sa` 为 `None`（实体没挂 SpriteAnimation）时只更新 `current`。
fn apply_state(
    a: &mut Animator2DComp,
    sa: Option<&mut SpriteAnimComp>,
    name: &str,
    states: &[(String, AnimState)],
) {
    a.current = name.to_string();
    if let Some(data) = state_data(states, name) {
        if let Some(anim) = sa {
            anim.row = data.row;
            anim.frames = data.frames.clone();
            anim.time = 0.0;
            anim.playing = true;
        }
    }
}

/// 初始化当前状态：`current` 为空（或指向不存在的状态）时回退到 `default_state`，
/// 再不行取状态表第一个；把 row/frames 写入 SpriteAnimation。
///
/// 返回最终生效的状态名；状态表为空时返回 `None`（不 panic）。
pub fn initialize(
    a: &mut Animator2DComp,
    sa: Option<&mut SpriteAnimComp>,
) -> Option<String> {
    let states = parse_states(&a.states);
    if states.is_empty() {
        return None;
    }
    let current_valid = state_data(&states, &a.current).is_some();
    let target = if current_valid {
        a.current.clone()
    } else if state_data(&states, &a.default_state).is_some() {
        a.default_state.clone()
    } else {
        states[0].0.clone()
    };
    if a.current != target {
        apply_state(a, sa, &target, &states);
    }
    Some(target)
}

/// 推进所有 `Animator2D`：初始化 + 按 trigger/bool 条件切换。
///
/// `dt` 保留给未来的过渡时长/退出时间；当前状态机是即时切换，不使用 dt。
/// 切换日志写入 `log`（仅在真正切换时）。
/// 把实体的世界状态映射成状态机可用的布尔条件（无脚本时的驱动源）。
///
/// 只读，不写实体。名字固定在文档里：`grounded` / `falling` / `has_trigger`。
fn world_bool_conditions(e: &crate::entity::Entity) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    if let Some(rb) = e.bodies2d.first() {
        if rb.enabled {
            out.push(("grounded".to_string(), rb.grounded));
            out.push(("falling".to_string(), !rb.grounded));
        }
    }
    let has_trigger = e
        .colliders2d
        .iter()
        .any(|c| c.enabled && c.is_trigger);
    out.push(("has_trigger".to_string(), has_trigger));
    out
}

pub fn step(world: &mut EntityWorld, _dt: f32, log: &mut Vec<String>) {    for e in world.entities.iter_mut() {
        if e.animators2d.is_empty() {
            continue;
        }
        // 2026-12-15：没有脚本通道时（Play/打包产物里最常见），`bool=名` 允许直接读
        // 实体自身的世界状态，否则状态机永远停在 default_state，等于没接。
        // 目前映射：`grounded` → Rigidbody2D.grounded；`falling` → !grounded；
        // `has_trigger` → 该实体是否挂了启用的 Collider2D.is_trigger。
        // 必须在拿可变借用之前算（否则 e 不可变 + 可变借用冲突）。
        let world_bools: Vec<(String, bool)> = world_bool_conditions(e);

        // 不同字段的可变借用可以并存。
        let a = &mut e.animators2d[0];
        let sa = e.sprite_anims.get_mut(0);

        // 首次/非法 current 初始化（playing=false 时也保证 row/frames 已落位）。
        initialize(a, sa);

        if !a.playing {
            continue;
        }

        let states = parse_states(&a.states);
        let transitions = parse_transitions(&a.transitions);
        if transitions.is_empty() || states.is_empty() {
            continue;
        }

        // 快照运行期条件，避免在遍历中反复借用 a。
        let triggers = a.pending_triggers.clone();
        let bools = a.bool_values.clone();

        for tr in transitions {
            if tr.from != a.current {
                continue;
            }
            let matched = match &tr.cond {
                TransitionCond::Trigger(name) => triggers.iter().any(|t| t == name),
                TransitionCond::Bool(name, want) => {
                    bools
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, v)| v == want)
                        .or_else(|| {
                            world_bools
                                .iter()
                                .find(|(n, _)| n == name)
                                .map(|(_, v)| v == want)
                        })
                        .unwrap_or(false)
                }
            };
            if !matched {
                continue;
            }

            // 命中 trigger 后消费（Unity 语义：一次性触发）。
            if let TransitionCond::Trigger(name) = &tr.cond {
                a.pending_triggers.retain(|t| t != name);
            }

            let from = a.current.clone();
            let cond_desc = match &tr.cond {
                TransitionCond::Trigger(n) => n.clone(),
                TransitionCond::Bool(n, want) => format!("{n}={want}"),
            };
            apply_state(a, e.sprite_anims.get_mut(0), &tr.to, &states);
            log.push(format!(
                "[anim2d] state={} from={} trigger={cond_desc}",
                tr.to, from
            ));
            // `BECF_ANIM2D_LOG=1`：状态机切换打到 stderr，无头 Play/打包产物的
            // 日志里也能看到「真的切了」（rt.log 在不带 UI 的路径上不落盘）。
            if std::env::var_os("BECF_ANIM2D_LOG").is_some() {
                eprintln!("[anim2d] state={} from={} trigger={cond_desc}", tr.to, from);
            }
            break; // 每帧最多切一次（按文本顺序第一条命中）
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{EntityKind, SpriteAnimComp};

    fn world_with_animator(
        states: &str,
        default_state: &str,
        transitions: &str,
        playing: bool,
    ) -> (EntityWorld, crate::entity::EntityId) {
        let mut w = EntityWorld::new("a2d");
        let id = w.insert("player", "Player", EntityKind::Sprite);
        {
            let e = w.get_mut(id).unwrap();
            e.sprite_anims.push(SpriteAnimComp {
                row: 0,
                frames: "0,1,2,3".into(),
                playing: false,
                ..Default::default()
            });
            e.animators2d.push(Animator2DComp {
                states: states.into(),
                default_state: default_state.into(),
                transitions: transitions.into(),
                playing,
                ..Default::default()
            });
        }
        (w, id)
    }

    #[test]
    fn grounded_world_condition_switches_without_script() {
        // Play / 打包产物里通常没有脚本能把 trigger 塞进状态机，所以 `bool=grounded`
        // 直接读实体 Rigidbody2D 的落地状态：落下 → 切到 landed。
        let (mut w, id) = world_with_animator(
            "fall:0:0,1;landed:1:4,5",
            "fall",
            "fall->landed:bool=grounded",
            true,
        );
        w.get_mut(id).unwrap().bodies2d.push(Default::default());
        w.get_mut(id).unwrap().bodies2d[0].grounded = false;
        let mut log = Vec::new();
        step(&mut w, 0.016, &mut log);
        assert!(log.is_empty(), "未落地不应切: {log:?}");

        w.get_mut(id).unwrap().bodies2d[0].grounded = true;
        let mut log2 = Vec::new();
        step(&mut w, 0.016, &mut log2);
        assert_eq!(log2.len(), 1, "落地应切一次: {log2:?}");
        assert_eq!(w.get(id).unwrap().animators2d[0].current, "landed");
        assert!(log2[0].contains("grounded=true"), "{}", log2[0]);
        // 切到 landed 后应把图集行改成状态表里的 1。
        assert_eq!(w.get(id).unwrap().sprite_anims[0].row, 1);
    }

    #[test]
    fn default_state_initializes_sprite_animation() {
        let (mut w, id) = world_with_animator(
            "idle:0:0,1,2,3;run:1:4,5,6,7",
            "idle",
            "",
            true,
        );
        let mut log = Vec::new();
        step(&mut w, 0.016, &mut log);
        let e = w.get(id).unwrap();
        assert_eq!(e.animators2d[0].current, "idle");
        let sa = &e.sprite_anims[0];
        assert_eq!(sa.row, 0);
        assert_eq!(sa.frames, "0,1,2,3");
        assert_eq!(sa.time, 0.0);
        assert!(sa.playing, "初始化后应开始播放");
        assert!(log.is_empty(), "初始化不是状态切换，不应打切换日志");
    }

    #[test]
    fn trigger_switches_and_rewrites_row_frames() {
        let (mut w, id) = world_with_animator(
            "idle:0:0,1,2,3;run:1:4,5,6,7",
            "idle",
            "idle->run:trigger=jump",
            true,
        );
        {
            let a = &mut w.get_mut(id).unwrap().animators2d[0];
            set_trigger(a, "jump");
        }
        let mut log = Vec::new();
        step(&mut w, 0.016, &mut log);

        let e = w.get(id).unwrap();
        assert_eq!(e.animators2d[0].current, "run");
        let sa = &e.sprite_anims[0];
        assert_eq!(sa.row, 1);
        assert_eq!(sa.frames, "4,5,6,7");
        assert_eq!(sa.time, 0.0);
        assert!(sa.playing);
        assert_eq!(log.len(), 1);
        assert!(log[0].contains("[anim2d]"), "{}", log[0]);
        assert!(log[0].contains("state=run"), "{}", log[0]);
        assert!(log[0].contains("from=idle"), "{}", log[0]);
        assert!(log[0].contains("trigger=jump"), "{}", log[0]);

        // trigger 已消费：再 step 不会重复切换/重复打日志。
        let mut log2 = Vec::new();
        step(&mut w, 0.016, &mut log2);
        assert!(log2.is_empty());
    }

    #[test]
    fn undeclared_trigger_does_not_switch() {
        let (mut w, id) = world_with_animator(
            "idle:0:0,1;run:1:2,3",
            "idle",
            "idle->run:trigger=jump",
            true,
        );
        {
            let a = &mut w.get_mut(id).unwrap().animators2d[0];
            set_trigger(a, "double_jump");
        }
        let mut log = Vec::new();
        step(&mut w, 0.016, &mut log);
        let e = w.get(id).unwrap();
        assert_eq!(e.animators2d[0].current, "idle");
        assert_eq!(e.sprite_anims[0].row, 0);
        assert!(log.is_empty());
    }

    #[test]
    fn bool_condition_switches() {
        let (mut w, id) = world_with_animator(
            "idle:0:0,1;run:1:2,3",
            "idle",
            "idle->run:trigger=jump;run->idle:bool=grounded",
            true,
        );
        // 先跳到 run。
        {
            let a = &mut w.get_mut(id).unwrap().animators2d[0];
            set_trigger(a, "jump");
        }
        let mut log = Vec::new();
        step(&mut w, 0.016, &mut log);
        assert_eq!(w.get(id).unwrap().animators2d[0].current, "run");

        // grounded=false 时不切。
        {
            let a = &mut w.get_mut(id).unwrap().animators2d[0];
            set_bool(a, "grounded", false);
        }
        let mut log = Vec::new();
        step(&mut w, 0.016, &mut log);
        assert_eq!(w.get(id).unwrap().animators2d[0].current, "run");

        // grounded=true 切回 idle。
        {
            let a = &mut w.get_mut(id).unwrap().animators2d[0];
            set_bool(a, "grounded", true);
        }
        let mut log = Vec::new();
        step(&mut w, 0.016, &mut log);
        let e = w.get(id).unwrap();
        assert_eq!(e.animators2d[0].current, "idle");
        assert_eq!(e.sprite_anims[0].row, 0);
        assert_eq!(e.sprite_anims[0].frames, "0,1");
        assert_eq!(log.len(), 1);
        assert!(log[0].contains("state=idle"), "{}", log[0]);
        assert!(log[0].contains("trigger=grounded=true"), "{}", log[0]);
    }

    #[test]
    fn unknown_state_names_do_not_panic() {
        // default 指向不存在的状态、转移 from/to 也不存在：不 panic，回退到首个状态。
        let (mut w, id) = world_with_animator(
            "idle:0:0,1",
            "missing",
            "ghost->phantom:trigger=x",
            true,
        );
        let mut log = Vec::new();
        step(&mut w, 0.016, &mut log);
        let e = w.get(id).unwrap();
        assert_eq!(e.animators2d[0].current, "idle");
        assert_eq!(e.sprite_anims[0].row, 0);

        // 状态表为空：current 保持空，不 panic。
        let mut w2 = EntityWorld::new("empty");
        let id2 = w2.insert("e", "E", EntityKind::Sprite);
        w2.get_mut(id2).unwrap().animators2d.push(Animator2DComp::default());
        let mut log2 = Vec::new();
        step(&mut w2, 0.016, &mut log2);
        assert_eq!(w2.get(id2).unwrap().animators2d[0].current, "");
        assert!(log2.is_empty());
    }

    #[test]
    fn playing_false_blocks_transitions_but_keeps_init() {
        let (mut w, id) = world_with_animator(
            "idle:0:0,1;run:1:2,3",
            "idle",
            "idle->run:trigger=jump",
            false,
        );
        {
            let a = &mut w.get_mut(id).unwrap().animators2d[0];
            set_trigger(a, "jump");
        }
        let mut log = Vec::new();
        step(&mut w, 0.016, &mut log);
        let e = w.get(id).unwrap();
        assert_eq!(e.animators2d[0].current, "idle");
        assert_eq!(e.sprite_anims[0].row, 0);
        assert!(log.is_empty());
        // trigger 未被消费（暂停期间不判定）。
        assert!(e.animators2d[0]
            .pending_triggers
            .contains(&"jump".to_string()));
    }

    #[test]
    fn unmatched_trigger_remains_pending_until_matching_transition() {
        let (mut w, id) = world_with_animator(
            "idle:0:0,1;run:1:2,3",
            "idle",
            "idle->run:trigger=jump",
            true,
        );
        {
            let a = &mut w.get_mut(id).unwrap().animators2d[0];
            set_trigger(a, "other");
        }
        let mut log = Vec::new();
        step(&mut w, 0.016, &mut log);
        assert_eq!(w.get(id).unwrap().animators2d[0].current, "idle");

        // 同一帧之后再置 jump（或保留 other），jump 命中并切换。
        {
            let a = &mut w.get_mut(id).unwrap().animators2d[0];
            set_trigger(a, "jump");
        }
        step(&mut w, 0.016, &mut log);
        assert_eq!(w.get(id).unwrap().animators2d[0].current, "run");
        assert_eq!(log.len(), 1);
    }

    #[test]
    fn parse_helpers_are_lenient() {
        let states = parse_states("idle:0:0,1;run:1:");
        assert_eq!(states.len(), 2);
        assert_eq!(states[0].1.frames, "0,1");
        assert_eq!(states[1].1.frames, "");

        let tr = parse_transitions("a->b:trigger=jump;b->a:bool=grounded=false");
        assert_eq!(tr.len(), 2);
        assert_eq!(tr[0].from, "a");
        assert_eq!(tr[0].to, "b");
        assert_eq!(tr[0].cond, TransitionCond::Trigger("jump".into()));
        assert_eq!(
            tr[1].cond,
            TransitionCond::Bool("grounded".into(), false)
        );

        // 非法片段跳过。
        assert!(parse_transitions("garbage;x->y:unknown=z").is_empty());
    }
}
