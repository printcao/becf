//! 统一组件反射宿主契约（BECF / Lua / Python 三语言共用，2026-12-13）。
//!
//! ## 为什么有这一层
//!
//! 三种脚本语言不能让各自后端各写一套组件语义（参数顺序、错误返回、默认下标、
//! 唯一组件行为一旦分叉，就是三个 bug）。所以：
//!
//! * **引擎侧**只实现一组扁平宿主函数（[`ENGINE_COMPONENT_HOST_FNS`]，权威口径见
//!   `crates/becf-engine/src/runtime_api.rs` 的文档头）；
//! * **脚本侧**（本模块）负责：脚本层名字 → 引擎函数名、可选参数默认值、
//!   `-1`/`0` 返回值 → `Result` 错误、`Value` ↔ 组件字段值的转换；
//! * BECF 直接按名字调宿主（VM 的 `dispatch_named` 已经把未知名字转发给
//!   `Host::call`），Lua / Python 的 `Entity` 对象方法全部落到 [`dispatch`]，
//!   因此三语言语义逐条一致。
//!
//! ## 引擎侧签名（不要复制实现，只按名字实现一次）
//!
//! ```text
//! add_component(entity, kind)                       -> instance_index（-1=未知类型/失败）
//! get_component(entity, kind, index, field)          -> value（缺失返回 nil/0）
//! set_component(entity, kind, index, field, value)   -> 1/0
//! remove_component(entity, kind, index)              -> 1/0
//! set_gravity(x, y, z)                               -> 1/0
//! get_gravity()                                      -> [x, y, z]
//! rigidbody_velocity(entity)                         -> [x, y, z]
//! set_rigidbody_velocity(entity, x, y, z)            -> 1/0
//! add_force(entity, fx, fy, fz) / add_impulse(...)   -> 1/0
//! try_jump(entity, speed)                            -> 1/0（0=未接地）
//! is_grounded(entity)                                -> 1/0
//! physics_step(dt)                                   -> 步数
//! ```
//!
//! `kind` 字符串由引擎走 `ComponentKind::parse` + 组件注册表解析：任何已注册组件都可用，
//! 未知类型由引擎记日志并返回 `-1`，本模块把它翻成脚本侧可捕获的错误（Lua 报错 /
//! Python `RuntimeError` / BECF 拿到 `-1`）。
//!
//! `field` 名与 Inspector / `.bscene` 完全一致（`component::schema(kind).fields`），
//! 脚本不需要另背一套字段表。

use crate::vm::{Host, Value};

/// 引擎侧必须实现的宿主函数名（权威清单）。
///
/// 新增组件能力必须先登记到这里，再由引擎 `EntityHost` 实现；
/// `host.rs` 的 [`crate::host::HOST_CATALOG`] 只负责文档/提示。
pub const ENGINE_COMPONENT_HOST_FNS: &[&str] = &[
    "add_component",
    "get_component",
    "set_component",
    "remove_component",
    "set_gravity",
    "get_gravity",
    "rigidbody_velocity",
    "set_rigidbody_velocity",
    "add_force",
    "add_impulse",
    "try_jump",
    "is_grounded",
    "physics_step",
    // ── 2D 精灵（契约 docs/2d/2D-组件字段与无头op契约.md 第 5 节，共 14 个）──
    // entity 均可省略（省略=当前脚本实体）；引擎侧由主线在 Host::call 统一分派。
    "sprite_set_texture",
    "sprite_set_atlas",
    "sprite_set_region",
    "sprite_set_frame",
    "sprite_frame",
    "sprite_direction",
    "sprite_play",
    "sprite_pause",
    "sprite_resume",
    "sprite_stop",
    "sprite_is_playing",
    "sprite_animation_frame",
    "sprite_sorting",
    "sprite_flip",
];

/// 脚本层便捷别名（由本模块翻译成上面的引擎函数，引擎不必另实现）。
///
/// * `component_get(e, kind, field)`   = `get_component(e, kind, 0, field)`
/// * `component_set(e, kind, field, v)`= `set_component(e, kind, 0, field, v)`
/// * `component_field(e, kind, field)` = `component_get`（同义，Unity 口语）
/// * `gravity()` / `set_gravity_v(x,y,z)` = 全局重力的读写（`Physics.gravity` 的实现）
pub const SCRIPT_ALIASES: &[&str] = &[
    "component_get",
    "component_set",
    "component_field",
    "gravity",
    "set_gravity_v",
];

/// 三语言都需要注册的宿主名字（引擎函数 + 脚本别名）。
pub fn bridge_names() -> impl Iterator<Item = &'static str> {
    ENGINE_COMPONENT_HOST_FNS
        .iter()
        .copied()
        .chain(SCRIPT_ALIASES.iter().copied())
}

/// 契约第 5 节 `sprite_*` 的**必填参数下界**（`entity` 可省略，不计入）。
///
/// 返回 `(省略 entity 时的必填参数个数, 参数名说明)`；非 sprite 函数返回 `None`。
/// C# 文件信箱（[`crate::csharp::hostcall`]）与 Lua/Python 的 Entity 冒号分派
/// 共用这一份口径：缺参时返回可读错误，而不是让引擎按下标取参时越界 panic。
/// 带显式 entity 时实参总数比下表多 1；参数类型/entity 识别仍由引擎权威处理。
pub fn sprite_required_args(name: &str) -> Option<(usize, &'static str)> {
    Some(match name {
        "sprite_set_texture" => (1, "path"),
        "sprite_set_atlas" => (4, "cell_w, cell_h, columns, rows"),
        "sprite_set_region" => (4, "x, y, w, h"),
        "sprite_set_frame" => (1, "frame"),
        "sprite_frame" => (0, ""),
        "sprite_direction" => (1, "dir"),
        "sprite_play" => (1, "clip"),
        "sprite_pause"
        | "sprite_resume"
        | "sprite_stop"
        | "sprite_is_playing"
        | "sprite_animation_frame" => (0, ""),
        "sprite_sorting" => (2, "layer, order"),
        "sprite_flip" => (2, "flip_x, flip_y"),
        _ => return None,
    })
}

// ───────────────────────── 值 / 参数转换 ─────────────────────────

/// 数值参数（缺省 `None`）。
pub fn as_num(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Num(n)) => Some(*n),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// 实体句柄：数字 id；字符串形态（"#12" / "12"）也接受，其余返回 `None`。
pub fn as_entity(v: Option<&Value>) -> Option<i64> {
    let n = match v {
        Some(Value::Num(n)) => *n,
        Some(Value::Str(s)) => s.trim().trim_start_matches('#').parse::<f64>().ok()?,
        _ => return None,
    };
    if !n.is_finite() {
        return None;
    }
    Some(n as i64)
}

/// 字符串参数（组件类型 / 字段名）。
pub fn as_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::Str(s)) => s.clone(),
        Some(Value::Num(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// 组件实例下标：缺省 0（Unity 的 `GetComponent` 默认取第一个）。
pub fn as_index(v: Option<&Value>) -> usize {
    as_num(v).map(|n| n.max(0.0) as usize).unwrap_or(0)
}

/// `Value` → 三元向量（`[x,y,z]` 或 `{x=…,y=…,z=…}`），缺省 `None`。
pub fn as_vec3(v: Option<&Value>) -> Option<[f64; 3]> {
    match v {
        Some(Value::Arr(a)) => {
            let a = a.borrow();
            if a.len() < 3 {
                return None;
            }
            Some([a[0].num(), a[1].num(), a[2].num()])
        }
        Some(Value::Map(m)) => {
            let m = m.borrow();
            let get = |k: &str| m.get(k).map(Value::num).unwrap_or(0.0);
            Some([get("x"), get("y"), get("z")])
        }
        _ => None,
    }
}

fn ok_flag(v: Value) -> bool {
    v.num() != 0.0
}

fn err_kind(kind: &str, what: &str) -> String {
    format!(
        "组件 `{kind}` 不存在或不受支持（{what}）：请用组件注册表里的中文名/英文名\
         （如 Rigidbody / BoxCollider / Collider / Light / Camera / Audio / Particle）"
    )
}

// ───────────────────────── 引擎函数薄封装 ─────────────────────────

/// `AddComponent`：返回实例下标（>=0）。未知类型/失败 → `Err`。
pub fn add(host: &mut dyn Host, entity: i64, kind: &str) -> Result<i64, String> {
    let kind = crate::audio_api::normalize_kind(kind);
    let kind = kind.as_str();
    if kind.trim().is_empty() {
        return Err("add_component 缺少组件类型名".into());
    }
    let ret = as_num(Some(&host.call(
        "add_component",
        &[Value::Num(entity as f64), Value::Str(kind.to_string())],
    )))
    .unwrap_or(-1.0);
    if ret < 0.0 {
        return Err(err_kind(kind, "add_component 返回 -1"));
    }
    Ok(ret as i64)
}

/// `Destroy(component)`。`index=None` 时删除第一个实例。
pub fn remove(
    host: &mut dyn Host,
    entity: i64,
    kind: &str,
    index: Option<usize>,
) -> Result<(), String> {
    let idx = index.unwrap_or(0);
    let kind = crate::audio_api::normalize_kind(kind);
    let kind = kind.as_str();
    let ret = host.call(
        "remove_component",
        &[
            Value::Num(entity as f64),
            Value::Str(kind.to_string()),
            Value::Num(idx as f64),
        ],
    );
    if ok_flag(ret) {
        Ok(())
    } else {
        Err(format!(
            "remove_component(entity={entity}, kind={kind}, index={idx}) 失败：\
             组件不存在或实体已销毁"
        ))
    }
}

/// 读字段（严格四参版本，对应引擎 `get_component`）。
pub fn get(
    host: &mut dyn Host,
    entity: i64,
    kind: &str,
    index: usize,
    field: &str,
) -> Result<Value, String> {
    if field.trim().is_empty() {
        return Err(format!("get_component({kind}) 缺少字段名"));
    }
    let kind = crate::audio_api::normalize_kind(kind);
    let kind = kind.as_str();
    let field = crate::audio_api::normalize_field(field);
    let field = field.as_str();
    Ok(host.call(
        "get_component",
        &[
            Value::Num(entity as f64),
            Value::Str(kind.to_string()),
            Value::Num(index as f64),
            Value::Str(field.to_string()),
        ],
    ))
}

/// 写字段（严格五参版本，对应引擎 `set_component`）。
pub fn set(
    host: &mut dyn Host,
    entity: i64,
    kind: &str,
    index: usize,
    field: &str,
    value: Value,
) -> Result<(), String> {
    if field.trim().is_empty() {
        return Err(format!("set_component({kind}) 缺少字段名"));
    }
    let kind = crate::audio_api::normalize_kind(kind);
    let kind = kind.as_str();
    let field = crate::audio_api::normalize_field(field);
    let field = field.as_str();
    let ret = host.call(
        "set_component",
        &[
            Value::Num(entity as f64),
            Value::Str(kind.to_string()),
            Value::Num(index as f64),
            Value::Str(field.to_string()),
            value,
        ],
    );
    if ok_flag(ret) {
        Ok(())
    } else {
        Err(format!(
            "set_component(entity={entity}, kind={kind}, index={index}, field={field}) 失败：\
             组件不存在或字段名/类型不对（字段名同 Inspector）"
        ))
    }
}

// ───────────────────────── 三语言共用分派 ─────────────────────────

/// 脚本层方法名 → 统一语义。Lua `Entity` 方法、Python `Entity` 方法都走这里。
///
/// `args` 是**去掉实体参数之后**的参数表（实体由对象自己带着）。
pub fn dispatch(
    host: &mut dyn Host,
    name: &str,
    entity: i64,
    args: &[Value],
) -> Result<Value, String> {
    match name {
        "add_component" | "component_add" | "AddComponent" => {
            let kind = as_text(args.first());
            let idx = add(host, entity, &kind)?;
            Ok(Value::Num(idx as f64))
        }
        "remove_component" | "Destroy" | "remove" => {
            let kind = as_text(args.first());
            let index = args.get(1).and_then(|v| as_num(Some(v))).map(|n| n.max(0.0) as usize);
            remove(host, entity, &kind, index)?;
            Ok(Value::Num(1.0))
        }
        "get_component" => {
            let kind = as_text(args.first());
            let index = as_index(args.get(1));
            let field = as_text(args.get(2));
            get(host, entity, &kind, index, &field)
        }
        "component_get" | "component_field" | "GetComponent" => {
            let kind = as_text(args.first());
            let field = as_text(args.get(1));
            get(host, entity, &kind, 0, &field)
        }
        "set_component" => {
            let kind = as_text(args.first());
            let index = as_index(args.get(1));
            let field = as_text(args.get(2));
            let value = args.get(3).cloned().unwrap_or(Value::Nil);
            set(host, entity, &kind, index, &field, value)?;
            Ok(Value::Num(1.0))
        }
        "component_set" => {
            let kind = as_text(args.first());
            let field = as_text(args.get(1));
            let value = args.get(2).cloned().unwrap_or(Value::Nil);
            set(host, entity, &kind, 0, &field, value)?;
            Ok(Value::Num(1.0))
        }
        "velocity" | "rigidbody_velocity" | "get_velocity" => Ok(host.call(
            "rigidbody_velocity",
            &[Value::Num(entity as f64)],
        )),
        "set_velocity" | "set_rigidbody_velocity" => {
            let v = as_vec3(args.first()).ok_or("set_velocity 需要 [x, y, z] 三元组")?;
            let ret = host.call(
                "set_rigidbody_velocity",
                &[
                    Value::Num(entity as f64),
                    Value::Num(v[0]),
                    Value::Num(v[1]),
                    Value::Num(v[2]),
                ],
            );
            Ok(Value::Bool(ok_flag(ret)))
        }
        "jump" | "try_jump" => {
            let speed = as_num(args.first()).unwrap_or(6.0);
            let ret = host.call(
                "try_jump",
                &[Value::Num(entity as f64), Value::Num(speed)],
            );
            Ok(Value::Bool(ok_flag(ret)))
        }
        "is_grounded" | "grounded" => Ok(Value::Bool(ok_flag(host.call(
            "is_grounded",
            &[Value::Num(entity as f64)],
        )))),
        "add_force" => {
            let f = as_vec3(args.first()).ok_or("add_force 需要 [x, y, z]")?;
            let ret = host.call(
                "add_force",
                &[
                    Value::Num(entity as f64),
                    Value::Num(f[0]),
                    Value::Num(f[1]),
                    Value::Num(f[2]),
                ],
            );
            Ok(Value::Bool(ok_flag(ret)))
        }
        // 2D 精灵（契约第 5 节）：Entity 冒号方法由 Lua/Python 桥把 entity
        // 单独传入，这里拼到参数最前转发。返回值（1/0、帧号、-1）原样透传，
        // 不做 0/-1 → Err 转换：契约约定找不到实体/组件时返回 -1/0 并由引擎
        // 写 [script] 日志，脚本侧不应把它当异常抛出。
        name if sprite_required_args(name).is_some() => {
            let (min, required) = sprite_required_args(name).expect("上方已判定");
            if args.len() < min {
                return Err(format!(
                    "{name} 缺少必填参数（{required}）；entity 可省略，省略时参数从 \
                     {required} 开始，实际收到 {} 个",
                    args.len()
                ));
            }
            let mut full = Vec::with_capacity(args.len() + 1);
            full.push(Value::Num(entity as f64));
            full.extend(args.iter().cloned());
            Ok(host.call(name, &full))
        }
        other => Err(format!("未知组件方法 `{other}`")),
    }
}

/// `Physics.gravity` 读：全局重力。
pub fn gravity(host: &mut dyn Host) -> [f64; 3] {
    as_vec3(Some(&host.call("get_gravity", &[]))).unwrap_or([0.0, -9.81, 0.0])
}

/// `Physics.gravity` 写：全局重力。
pub fn set_gravity(host: &mut dyn Host, g: [f64; 3]) {
    let _ = host.call(
        "set_gravity",
        &[Value::Num(g[0]), Value::Num(g[1]), Value::Num(g[2])],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 记录型宿主：只验证“参数顺序 + 名字”是否与引擎契约一致，不做组件存储。
    #[derive(Default)]
    struct Rec {
        calls: Vec<(String, Vec<Value>)>,
        add_ret: f64,
    }

    impl Host for Rec {
        fn call(&mut self, name: &str, args: &[Value]) -> Value {
            self.calls.push((name.to_string(), args.to_vec()));
            match name {
                "add_component" => Value::Num(self.add_ret),
                "get_component" => Value::Num(7.0),
                "set_component" | "remove_component" | "set_gravity" => Value::Num(1.0),
                "get_gravity" => Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Num(0.0),
                    Value::Num(-4.0),
                    Value::Num(0.0),
                ]))),
                _ => Value::Num(0.0),
            }
        }

        fn known_names(&self) -> &[&str] {
            &[]
        }
    }

    #[test]
    fn add_component_forwards_entity_and_kind_in_order() {
        let mut h = Rec { add_ret: 2.0, ..Default::default() };
        assert_eq!(add(&mut h, 5, "Rigidbody").unwrap(), 2);
        assert_eq!(h.calls[0].0, "add_component");
        assert_eq!(h.calls[0].1[0].num(), 5.0);
        assert_eq!(h.calls[0].1[1].as_str(), "Rigidbody");
    }

    #[test]
    fn unknown_kind_surfaces_error() {
        let mut h = Rec { add_ret: -1.0, ..Default::default() };
        let e = add(&mut h, 1, "Nope").unwrap_err();
        assert!(e.contains("Nope"));
        assert!(e.contains("组件注册表"));
    }

    #[test]
    fn component_set_defaults_index_zero() {
        let mut h = Rec::default();
        dispatch(
            &mut h,
            "component_set",
            3,
            &[Value::Str("Rigidbody".into()), Value::Str("useGravity".into()), Value::Bool(true)],
        )
        .unwrap();
        let (n, a) = &h.calls[0];
        assert_eq!(n, "set_component");
        assert_eq!(a.len(), 5);
        assert_eq!(a[0].num(), 3.0);
        assert_eq!(a[2].num(), 0.0);
        assert_eq!(a[3].as_str(), "useGravity");
        assert!(a[4].truthy());
    }

    #[test]
    fn gravity_roundtrip_uses_documented_names() {
        let mut h = Rec::default();
        assert_eq!(gravity(&mut h), [0.0, -4.0, 0.0]);
        set_gravity(&mut h, [0.0, -9.81, 0.0]);
        assert_eq!(h.calls[0].0, "get_gravity");
        assert_eq!(h.calls[1].0, "set_gravity");
        assert_eq!(h.calls[1].1.len(), 3);
    }

    #[test]
    fn dispatch_covers_all_six_entries() {
        let mut h = Rec { add_ret: 0.0, ..Default::default() };
        for (name, args) in [
            ("add_component", vec![Value::Str("Collider".into())]),
            ("component_get", vec![Value::Str("Collider".into()), Value::Str("size".into())]),
            ("component_set", vec![Value::Str("Collider".into()), Value::Str("size".into()), Value::Num(1.0)]),
            ("remove_component", vec![Value::Str("Collider".into())]),
        ] {
            dispatch(&mut h, name, 9, &args).unwrap();
        }
        let names: Vec<&str> = h.calls.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["add_component", "get_component", "set_component", "remove_component"]);
    }

    #[test]
    fn sprite_entity_method_prepends_entity_and_forwards_args() {
        let mut h = Rec::default();
        let out = dispatch(
            &mut h,
            "sprite_play",
            7,
            &[Value::Str("walk".into()), Value::Bool(true)],
        )
        .unwrap();
        // Rec 对未登记名字兜底返回 0；这里只验证参数顺序与透传。
        assert_eq!(out.num(), 0.0);
        let (n, a) = &h.calls[0];
        assert_eq!(n, "sprite_play");
        assert_eq!(a.len(), 3);
        assert_eq!(a[0].num(), 7.0);
        assert_eq!(a[1].as_str(), "walk");
        assert!(a[2].truthy());

        // 无参（仅 entity）的 sprite_frame 也能转发，不越界。
        let mut h2 = Rec::default();
        dispatch(&mut h2, "sprite_frame", 3, &[]).unwrap();
        assert_eq!(h2.calls[0].0, "sprite_frame");
        assert_eq!(h2.calls[0].1.len(), 1);
        assert_eq!(h2.calls[0].1[0].num(), 3.0);
    }

    #[test]
    fn sprite_missing_required_args_is_readable_error_without_host_call() {
        let mut h = Rec::default();
        let err = dispatch(&mut h, "sprite_set_atlas", 1, &[Value::Num(1.0)]).unwrap_err();
        assert!(err.contains("sprite_set_atlas"), "{err}");
        assert!(err.contains("cell_w"), "{err}");
        assert!(h.calls.is_empty(), "缺参时不应调用 Host");

        // 省略 entity 的全局形态（参数个数恰好等于必填数）不被误拦。
        assert_eq!(sprite_required_args("sprite_set_texture"), Some((1, "path")));
        assert_eq!(sprite_required_args("sprite_play"), Some((1, "clip")));
        assert_eq!(sprite_required_args("sprite_pause"), Some((0, "")));
        assert_eq!(sprite_required_args("not_a_sprite"), None);
    }
}
