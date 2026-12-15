//! 组件反射契约宿主（测试用替身，**不是**生产组件存储）。
//!
//! 生产语义由引擎 `crates/becf-engine/src/runtime_api.rs` 实现；这里按同一份
//! `docs/port/脚本组件引用-三语言-20261213.md` 的契约写一个可断言的假宿主，
//! 让 BECF / Lua / Python 三条语言路径都能在**不启动 GPU**的情况下验证：
//!
//! * `add_component` 真把实例写进“世界”，返回下标；唯一组件重复加返回已有下标；
//! * `get/set/remove_component` 按 `(entity, kind, index, field)` 寻址；
//! * 未知 kind 返回 `-1`（脚本侧翻成错误）；
//! * 运行期新建的实例记进 `created`（对应“默认不写 .bscene”的那份账）；
//! * `Physics`：重力 / 速度 / 跳跃 / 接地 / `physics_step` 的确定性小模拟。
//!
//! 用法：测试文件顶部 `#[path = "support/contract_host.rs"] mod contract_host;`

#![allow(dead_code)]

use std::collections::HashMap;

use becf_script::vm::{Host, Value};

/// 唯一组件（Unity：同实体只能有一个）。与引擎 `component::schema(kind).unique` 对齐。
pub const UNIQUE_KINDS: &[&str] = &["Rigidbody", "Camera", "Light", "Audio", "Particle", "Terrain"];

/// 已注册组件（名字即 `ComponentKind::parse` 认的英文名；含常见别名）。
pub const REGISTERED_KINDS: &[&str] = &[
    "Mesh",
    "Rigidbody",
    "Collider",
    "BoxCollider",
    "SphereCollider",
    "CapsuleCollider",
    "Camera",
    "Light",
    "Audio",
    "Particle",
    "Terrain",
    "VolumeCloud",
    "Ui",
    "Script",
];

#[derive(Default, Clone, Debug)]
pub struct Instance {
    pub fields: HashMap<String, Value>,
}

/// 一路音频声部（对应引擎 `AudioEngine` 的一个 voice）。
#[derive(Clone, Debug)]
pub struct Voice {
    pub clip: String,
    pub paused: bool,
    pub t: f64,
}

#[derive(Default)]
pub struct ContractHost {
    /// entity → kind → 实例列表（顺序即 index）。
    pub world: HashMap<i64, HashMap<String, Vec<Instance>>>,
    /// 运行期由 add_component 新建的实例（“不写盘”账本）。
    pub created: Vec<(i64, String, usize)>,
    /// 调用流水（断言参数顺序/名字用）。
    pub calls: Vec<String>,
    /// 脚本 print/log 收集。
    pub lines: Vec<String>,
    pub gravity: [f64; 3],
    pub velocity: HashMap<i64, [f64; 3]>,
    pub grounded: HashMap<i64, bool>,
    /// entity → 在播/暂停的音频声部（AudioSource 每实体一槽，Unity 语义）。
    pub voices: HashMap<i64, Voice>,
    pub listener_volume: f64,
    /// 音频统计（无头验收断言用）。
    pub plays: u32,
    pub stops: u32,
    pub one_shots: u32,
    pub dropped: u32,
    /// 失败/拒绝记录（未知类型、缺实体、缺字段）。
    pub errors: Vec<String>,
    pub steps: u32,
}

impl ContractHost {
    pub fn new() -> Self {
        Self {
            gravity: [0.0, -9.81, 0.0],
            listener_volume: 1.0,
            ..Default::default()
        }
    }

    /// 预置实体（可带初始组件）。
    pub fn spawn(&mut self, id: i64, kinds: &[&str]) {
        let mut m = HashMap::new();
        for k in kinds {
            let inst = Instance { fields: defaults_for(k) };
            m.insert(k.to_string(), vec![inst]);
        }
        self.world.insert(id, m);
    }

    pub fn count(&self, id: i64, kind: &str) -> usize {
        let Some(kind) = ContractHost::canon(kind) else {
            return 0;
        };
        self.world
            .get(&id)
            .and_then(|m| m.get(kind))
            .map(Vec::len)
            .unwrap_or(0)
    }

    pub fn field(&self, id: i64, kind: &str, index: usize, field: &str) -> Option<Value> {
        let kind = ContractHost::canon(kind)?;
        let field = becf_script::audio_api::normalize_field(field);
        self.world
            .get(&id)
            .and_then(|m| m.get(kind))
            .and_then(|v| v.get(index))
            .and_then(|i| i.fields.get(&field).cloned())
    }

    pub fn num(&self, id: i64, kind: &str, index: usize, field: &str) -> f64 {
        self.field(id, kind, index, field).map(|v| v.num()).unwrap_or(f64::NAN)
    }

    pub fn flag(&self, id: i64, kind: &str, index: usize, field: &str) -> bool {
        self.field(id, kind, index, field).map(|v| v.truthy()).unwrap_or(false)
    }

    fn canon(kind: &str) -> Option<&'static str> {
        // Unity 名 → 引擎名（AudioSource→Audio、BoxCollider→Collider…）。
        // 引擎侧 `ComponentKind::parse` 需要做同一件事；这里先按契约实现，
        // 让三语言脚本可以统一写 Unity 名。
        let normalized = becf_script::audio_api::normalize_kind(kind);
        let k = normalized.trim();
        if k.is_empty() {
            return None;
        }
        REGISTERED_KINDS
            .iter()
            .copied()
            .find(|c| c.eq_ignore_ascii_case(k))
    }

    fn vec3(a: &[Value]) -> [f64; 3] {
        if a.len() >= 3 {
            [a[0].num(), a[1].num(), a[2].num()]
        } else if let Some(Value::Arr(arr)) = a.first() {
            let arr = arr.borrow();
            let mut out = [0.0; 3];
            for i in 0..3.min(arr.len()) {
                out[i] = arr[i].num();
            }
            out
        } else {
            [0.0; 3]
        }
    }
}

fn defaults_for(kind: &str) -> HashMap<String, Value> {
    let mut m = HashMap::new();
    match kind {
        "Rigidbody" => {
            m.insert("mass".into(), Value::Num(1.0));
            // Unity 默认 useGravity = true；测试要证明“脚本把它设成 true”时显式写。
            m.insert("useGravity".into(), Value::Bool(false));
            m.insert("isKinematic".into(), Value::Bool(false));
            m.insert("drag".into(), Value::Num(0.0));
        }
        "Collider" | "BoxCollider" => {
            m.insert("shape".into(), Value::Num(0.0)); // 0 = box
            m.insert(
                "size".into(),
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Num(1.0),
                    Value::Num(1.0),
                    Value::Num(1.0),
                ]))),
            );
            m.insert("isTrigger".into(), Value::Bool(false));
        }
        "SphereCollider" | "CapsuleCollider" => {
            m.insert("radius".into(), Value::Num(0.5));
            m.insert("isTrigger".into(), Value::Bool(false));
        }
        "Light" => {
            m.insert("intensity".into(), Value::Num(1.0));
            m.insert("enabled".into(), Value::Bool(true));
        }
        "Camera" => {
            m.insert("fov".into(), Value::Num(60.0));
            m.insert("main".into(), Value::Bool(false));
        }
        "Mesh" => {
            m.insert("volume".into(), Value::Str("obj".into()));
            m.insert("segment".into(), Value::Str(String::new()));
        }
        "Audio" => {
            // Unity AudioSource 全字段（脚本用 Unity 名，`component_api` 会归一成
            // 这里的 schema 名：loop→looping、min_distance→min_dist…）
            m.insert("clip".into(), Value::Str(String::new()));
            m.insert("volume".into(), Value::Num(1.0));
            m.insert("pitch".into(), Value::Num(1.0));
            m.insert("looping".into(), Value::Bool(false));
            m.insert("mute".into(), Value::Bool(false));
            m.insert("play_on_awake".into(), Value::Bool(false));
            m.insert("spatial_blend".into(), Value::Num(1.0));
            m.insert("min_dist".into(), Value::Num(1.0));
            m.insert("max_dist".into(), Value::Num(500.0));
            m.insert("enabled".into(), Value::Bool(true));
        }
        "Particle" => {
            m.insert("main.duration".into(), Value::Num(5.0));
            m.insert("enabled".into(), Value::Bool(true));
        }
        "Script" => {
            m.insert("path".into(), Value::Str(String::new()));
            m.insert("event".into(), Value::Str("update".into()));
        }
        _ => {
            m.insert("enabled".into(), Value::Bool(true));
        }
    }
    m
}

impl Host for ContractHost {
    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        self.calls.push(format!(
            "{name}({})",
            args.iter().map(Value::as_str).collect::<Vec<_>>().join(", ")
        ));
        match name {
            "print" | "log" => {
                self.lines.push(
                    args.iter().map(Value::as_str).collect::<Vec<_>>().join(" "),
                );
                Value::Nil
            }
            // 脚本所在实体：取现有最小 id（单实体测试场景即“自己”）。
            "entity_id" => {
                let id = self.world.keys().min().copied().unwrap_or(1);
                Value::Num(id as f64)
            }
            "get_gravity" => Value::Arr(rc3(self.gravity)),
            "set_gravity" => {
                self.gravity = ContractHost::vec3(args);
                Value::Num(1.0)
            }
            "add_component" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                let raw = args.get(1).map(Value::as_str).unwrap_or_default();
                let Some(kind) = ContractHost::canon(&raw) else {
                    self.errors.push(format!("unknown_kind:{raw}"));
                    return Value::Num(-1.0);
                };
                if !self.world.contains_key(&id) {
                    self.errors.push(format!("missing_entity:{id}"));
                    return Value::Num(-1.0);
                }
                let entries = self.world.get_mut(&id).unwrap();
                let list = entries.entry(kind.to_string()).or_default();
                if UNIQUE_KINDS.contains(&kind) && !list.is_empty() {
                    return Value::Num(0.0);
                }
                let idx = list.len();
                list.push(Instance { fields: defaults_for(kind) });
                self.created.push((id, kind.to_string(), idx));
                Value::Num(idx as f64)
            }
            "get_component" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                let kind = args.get(1).map(Value::as_str).unwrap_or_default();
                let index = args.get(2).map(|v| v.num() as usize).unwrap_or(0);
                let field = args.get(3).map(Value::as_str).unwrap_or_default();
                match self.field(id, &kind, index, &field) {
                    Some(v) => v,
                    None => {
                        self.errors.push(format!("no_field:{id}/{kind}[{index}].{field}"));
                        Value::Nil
                    }
                }
            }
            "set_component" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                let raw_kind = args.get(1).map(Value::as_str).unwrap_or_default();
                let index = args.get(2).map(|v| v.num() as usize).unwrap_or(0);
                let raw_field = args.get(3).map(Value::as_str).unwrap_or_default();
                let value = args.get(4).cloned().unwrap_or(Value::Nil);
                let kind = ContractHost::canon(&raw_kind).unwrap_or("");
                let field = becf_script::audio_api::normalize_field(&raw_field);
                let slot = self
                    .world
                    .get_mut(&id)
                    .and_then(|m| m.get_mut(kind))
                    .and_then(|v| v.get_mut(index).map(|i| &mut i.fields));
                match slot {
                    Some(f) if f.contains_key(&field) => {
                        f.insert(field, value);
                        Value::Num(1.0)
                    }
                    _ => {
                        self.errors
                            .push(format!("set_failed:{id}/{raw_kind}[{index}].{raw_field}"));
                        Value::Num(0.0)
                    }
                }
            }
            "remove_component" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                let raw_kind = args.get(1).map(Value::as_str).unwrap_or_default();
                let kind = ContractHost::canon(&raw_kind).unwrap_or("");
                let index = args.get(2).map(|v| v.num() as usize).unwrap_or(0);
                let ok = self
                    .world
                    .get_mut(&id)
                    .and_then(|m| m.get_mut(kind))
                    .filter(|v| index < v.len())
                    .map(|v| {
                        v.remove(index);
                        true
                    })
                    .unwrap_or(false);
                if ok {
                    self.created
                        .retain(|(t, k, i)| !(*t == id && *k == kind && *i == index));
                    Value::Num(1.0)
                } else {
                    Value::Num(0.0)
                }
            }
            "rigidbody_velocity" => Value::Arr(rc3(
                *self.velocity.get(&(args.first().map(|v| v.num() as i64).unwrap_or(-1))).unwrap_or(&[0.0; 3]),
            )),
            "set_rigidbody_velocity" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                let v = ContractHost::vec3(&args[1..]);
                self.velocity.insert(id, v);
                Value::Num(1.0)
            }
            "try_jump" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                if *self.grounded.get(&id).unwrap_or(&false) {
                    let speed = args.get(1).map(|v| v.num()).unwrap_or(6.0);
                    self.velocity.insert(id, [0.0, speed, 0.0]);
                    self.grounded.insert(id, false);
                    Value::Num(1.0)
                } else {
                    Value::Num(0.0)
                }
            }
            "is_grounded" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                Value::Num(if *self.grounded.get(&id).unwrap_or(&false) { 1.0 } else { 0.0 })
            }
            "physics_step" => {
                self.steps += 1;
                Value::Num(1.0)
            }
            // ── 音频（Unity AudioSource / AudioListener / AudioEngine 契约）──
            "audio_play" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                let clip = self
                    .field(id, "Audio", 0, "clip")
                    .map(|v| v.as_str())
                    .unwrap_or_default();
                if clip.trim().is_empty() || clip == "nil" {
                    self.errors.push(format!("audio_play_no_clip:{id}"));
                    self.dropped += 1;
                    return Value::Num(0.0);
                }
                if self
                    .field(id, "Audio", 0, "enabled")
                    .map(|v| !v.truthy())
                    .unwrap_or(false)
                {
                    self.errors.push(format!("audio_play_disabled:{id}"));
                    self.dropped += 1;
                    return Value::Num(0.0);
                }
                self.voices.insert(
                    id,
                    Voice { clip, paused: false, t: 0.0 },
                );
                self.plays += 1;
                Value::Num(1.0)
            }
            "audio_pause" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                match self.voices.get_mut(&id) {
                    Some(v) if !v.paused => {
                        v.paused = true;
                        Value::Num(1.0)
                    }
                    _ => Value::Num(0.0),
                }
            }
            "audio_resume" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                match self.voices.get_mut(&id) {
                    Some(v) if v.paused => {
                        v.paused = false;
                        Value::Num(1.0)
                    }
                    _ => Value::Num(0.0),
                }
            }
            "audio_stop" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                if self.voices.remove(&id).is_some() {
                    self.stops += 1;
                    Value::Num(1.0)
                } else {
                    Value::Num(0.0)
                }
            }
            "audio_play_one_shot" => {
                let clip = args.get(1).map(Value::as_str).unwrap_or_default();
                if clip.trim().is_empty() {
                    self.dropped += 1;
                    return Value::Num(0.0);
                }
                self.one_shots += 1;
                self.plays += 1;
                Value::Num(1.0)
            }
            "audio_listener_volume" => Value::Num(self.listener_volume),
            "set_audio_listener_volume" => {
                self.listener_volume = args.first().map(|v| v.num()).unwrap_or(1.0).clamp(0.0, 1.0);
                Value::Num(1.0)
            }
            "audio_state" => {
                let id = args.first().map(|v| v.num() as i64).unwrap_or(-1);
                match self.voices.get(&id) {
                    Some(v) => {
                        let mut m = HashMap::new();
                        m.insert("playing".to_string(), Value::Bool(!v.paused));
                        m.insert("paused".to_string(), Value::Bool(v.paused));
                        m.insert("clip".to_string(), Value::Str(v.clip.clone()));
                        m.insert("t".to_string(), Value::Num(v.t));
                        Value::Map(std::rc::Rc::new(std::cell::RefCell::new(m)))
                    }
                    None => Value::Nil,
                }
            }
            "audio_stats" => {
                let mut m = HashMap::new();
                m.insert("plays".to_string(), Value::Num(self.plays as f64));
                m.insert("stops".to_string(), Value::Num(self.stops as f64));
                m.insert("one_shots".to_string(), Value::Num(self.one_shots as f64));
                m.insert("voices".to_string(), Value::Num(self.voices.len() as f64));
                m.insert("dropped".to_string(), Value::Num(self.dropped as f64));
                Value::Map(std::rc::Rc::new(std::cell::RefCell::new(m)))
            }
            _ => {
                // 未实现的名字显式记下来，避免“静默返回 nil”把 bug 藏起来。
                self.errors.push(format!("unhandled_host_fn:{name}"));
                Value::Nil
            }
        }
    }

    fn known_names(&self) -> &[&str] {
        &[]
    }
}

fn rc3(v: [f64; 3]) -> std::rc::Rc<std::cell::RefCell<Vec<Value>>> {
    std::rc::Rc::new(std::cell::RefCell::new(vec![
        Value::Num(v[0]),
        Value::Num(v[1]),
        Value::Num(v[2]),
    ]))
}
