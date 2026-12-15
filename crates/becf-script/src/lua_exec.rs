//! 真实 Lua 5.4 执行器（mlua + vendored lua-src）。
//!
//! 定位：HUD/对话/机关等 2D 轻量逻辑。三维调用已在 [`crate::backend`] 编译期拦截。
//!
//! ## 事件约定
//! Lua 脚本用全局函数声明事件：`function on_tick(dt) ... end`、
//! `function on_kill(target) ... end`。[`LuaScript::has_event`] 扫描 `on_*` 全局。
//!
//! ## 宿主桥接
//! 脚本可直接调用 `bb_set/bb_get/bb_has/bb_dump/emit/intent_push/intent_next/
//! intent_clear/intent_count/print` 以及 `health/score/prompt/world_to_screen`。
//! 这些函数在每次 `call_event` 时通过线程局部指针接到当前 `&mut dyn Host`。
//! 单线程脚本模型下安全；宿主回调不会同步重入 Lua（事件/意图均为下一帧投递）。
//!
//! 成熟度：**Experimental（Partial）**——语言本身是完整 Lua 5.4，
//! 但宿主桥接仅覆盖 num/str/bool/数组/字典与上述函数；不支持 Lua 侧直接拿节点句柄。

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Instant;

use mlua::{Function, HookTriggers, Lua, MultiValue, Value as LVal, VmState};

use crate::audio_api;
use crate::backend::{BackendError, CompiledScript};
use crate::component_api;
use crate::embed::{EmbedError, EmbedErrorKind, EmbedEval, EmbedLang};
use crate::vm::{Host, Value};

thread_local! {
    /// 当前事件调用的宿主指针（仅在 call_event 期间有效）。
    /// 生命周期在写入时被擦除为 'static，但会在 call_event 返回前清空，
    /// 实际引用不越过该调用，因此安全。
    static CURRENT_HOST: RefCell<Option<*mut (dyn Host + 'static)>> =
        const { RefCell::new(None) };
}

fn with_host<R>(f: impl FnOnce(&mut dyn Host) -> R) -> R {
    let ptr = CURRENT_HOST.with(|c| *c.borrow());
    let ptr = ptr.expect("Lua 宿主桥接在事件调用外被触发");
    // SAFETY: 指针在 call_event 期间由 &mut host 保证有效，且为单线程同步调用。
    let host = unsafe { &mut *ptr };
    f(host)
}

// F 线：`lua(...)` 内嵌调用期间的 Host 指针（与事件桥 CURRENT_HOST 分开，
// 避免 BECF VM 内嵌执行与 Lua 事件回调嵌套时互相覆盖）。
thread_local! {
    static EMBED_HOST: RefCell<Option<*mut (dyn Host + 'static)>> =
        const { RefCell::new(None) };
}

/// VM 在执行 `lua(...)` 前后调用：把当前 BECF Host 注入 Lua 桥接，结束后恢复原值。
pub fn with_embed_host<R>(host: &mut dyn Host, f: impl FnOnce() -> R) -> R {
    let erased: *mut (dyn Host + 'static) =
        unsafe { std::mem::transmute(host as *mut dyn Host) };
    EMBED_HOST.with(|c| {
        let prev = c.borrow_mut().replace(erased);
        let r = f();
        *c.borrow_mut() = prev;
        r
    })
}

/// 内嵌 Lua 桥接取 Host；未注入时返回 Err（不 panic，避免把 VM 拖垮）。
fn embed_with_host<R>(f: impl FnOnce(&mut dyn Host) -> R) -> Result<R, String> {
    let ptr = EMBED_HOST.with(|c| *c.borrow());
    let Some(ptr) = ptr else {
        return Err("内嵌 Lua 宿主桥接在 Host 注入外被调用".into());
    };
    // SAFETY: 指针仅在 with_embed_host 闭包执行期间有效，单线程同步调用。
    let host = unsafe { &mut *ptr };
    Ok(f(host))
}

/// crate Value → mlua Value。
fn to_lua(lua: &Lua, v: &Value) -> mlua::Result<LVal> {
    Ok(match v {
        Value::Nil => LVal::Nil,
        Value::Bool(b) => LVal::Boolean(*b),
        Value::Num(n) => LVal::Number(*n),
        Value::Str(s) => LVal::String(lua.create_string(s)?),
        Value::Arr(a) => {
            let t = lua.create_table()?;
            for (i, item) in a.borrow().iter().enumerate() {
                t.set(i + 1, to_lua(lua, item)?)?;
            }
            LVal::Table(t)
        }
        Value::Map(m) => {
            let t = lua.create_table()?;
            for (k, item) in m.borrow().iter() {
                t.set(k.as_str(), to_lua(lua, item)?)?;
            }
            LVal::Table(t)
        }
        // 函数/宿主函数值不跨语言传递，退化为 nil。
        Value::Func(_) | Value::HostFn(_) | Value::Builtin(_) => LVal::Nil,
    })
}

/// mlua Value → crate Value（best-effort：表转数组/字典）。
fn from_lua(v: LVal) -> Value {
    match v {
        LVal::Nil => Value::Nil,
        LVal::Boolean(b) => Value::Bool(b),
        LVal::Integer(i) => Value::Num(i as f64),
        LVal::Number(n) => Value::Num(n),
        LVal::String(s) => {
            Value::Str(String::from_utf8_lossy(s.as_bytes().as_ref()).into_owned())
        }
        LVal::Table(t) => {
            // 纯整数键 → 数组；否则字典。
            let mut arr: Vec<Value> = Vec::new();
            let mut map: HashMap<String, Value> = HashMap::new();
            let mut is_array = true;
            let mut max_idx = 0usize;
            for pair in t.pairs::<LVal, LVal>() {
                if let Ok((k, val)) = pair {
                    match k {
                        LVal::Integer(i) if i > 0 => {
                            max_idx = max_idx.max(i as usize);
                            arr.push(from_lua(val));
                        }
                        _ => {
                            is_array = false;
                            let key = match k {
                                LVal::String(s) => {
                                    String::from_utf8_lossy(s.as_bytes().as_ref()).into_owned()
                                }
                                LVal::Integer(i) => i.to_string(),
                                other => format!("{other:?}"),
                            };
                            map.insert(key, from_lua(val));
                        }
                    }
                }
            }
            if is_array && max_idx == arr.len() {
                Value::Arr(Rc::new(std::cell::RefCell::new(arr)))
            } else {
                Value::Map(Rc::new(std::cell::RefCell::new(map)))
            }
        }
        _ => Value::Nil,
    }
}

/// 注册一个转发到当前 Host 的 Lua 全局函数。
fn register_host_fn(lua: &Lua, name: &'static str) -> mlua::Result<()> {
    let f = lua.create_function(move |lua, args: MultiValue| {
        let crate_args: Vec<Value> = args.into_iter().map(from_lua).collect();
        let result = with_host(|h| h.call(name, &crate_args));
        to_lua(lua, &result)
    })?;
    lua.globals().set(name, f)?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────
// 运行期组件 / 音频对象层（事件脚本环境，即 LuaScript::new_lua）。
//
// 为什么所有方法都走 component_api / audio_api 的 dispatch：
// 参数顺序、可选默认值、-1/0 失败翻错、Unity 字段名归一只能有一份实现；
// Lua 侧若再写一套（比如自己判 -1、自己拼字段），三语言语义必然分叉。
// dispatch 返回 Err 时这里统一抛 mlua runtime error，脚本可用 pcall 捕获。
//
// 注意：内嵌 `lua("...")` 走 install_embed_bridge（2D-only 契约），
// 与本模块的事件桥 CURRENT_HOST 是两套环境，不要把组件入口加进内嵌桥。
// ─────────────────────────────────────────────────────────────────────────

/// `Entity` 冒号方法中走组件分派的名字（与 [`component_api::dispatch`] 臂一致）。
const ENTITY_COMPONENT_METHODS: &[&str] = &[
    "add_component",
    "get_component",
    "set_component",
    "component_get",
    "component_set",
    "component_field",
    "remove_component",
    "velocity",
    "set_velocity",
    "jump",
    "is_grounded",
    "add_force",
    // 2D 精灵（契约第 5 节）：冒号调用时 entity 由桥接层前置，dispatch 透传。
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
    // 网格碰撞（像素 RPG 大地图）
    "grid_solid", "grid_blocked", "grid_size",
];

/// `Entity` 冒号方法中走音频分派的名字（与 [`audio_api::dispatch_audio`] 臂一致）。
const ENTITY_AUDIO_METHODS: &[&str] = &[
    "play",
    "stop",
    "pause",
    "resume",
    "play_one_shot",
    "audio_state",
];

/// 扁平全局组件/物理函数：第一个参数是实体 id，其余参数交给 dispatch。
const GLOBAL_ENTITY_FNS: &[&str] = &[
    "add_component",
    "get_component",
    "set_component",
    "remove_component",
    "component_get",
    "component_set",
    "component_field",
    "rigidbody_velocity",
    "set_rigidbody_velocity",
    "add_force",
    "try_jump",
    "is_grounded",
];

/// 扁平全局音频实体函数（首参 entity）。
const GLOBAL_AUDIO_ENTITY_FNS: &[&str] = &[
    "audio_play",
    "audio_stop",
    "audio_pause",
    "audio_resume",
    "audio_play_one_shot",
    "audio_state",
];

/// 从 `Entity` 对象（或直接传入的数字/字符串 id）取实体 id。
fn entity_id_of(v: &Value) -> Result<i64, String> {
    if let Some(id) = component_api::as_entity(Some(v)) {
        return Ok(id);
    }
    // Entity 表是 { id = n }（方法在 metatable 里，不会出现在原始键中）。
    if let Value::Map(m) = v {
        if let Some(id_v) = m.borrow().get("id") {
            if let Some(id) = component_api::as_entity(Some(id_v)) {
                return Ok(id);
            }
        }
    }
    Err("Entity 对象缺少数字 id（请用 Entity(id) 或 Entity.self() 构造）".into())
}

/// `set_velocity` / `add_force` 允许 `e:set_velocity(x,y,z)` 三个标量参数，
/// 也允许 `e:set_velocity({x=,y=,z=})` / `{x,y,z}`；这里把标量三元组打包成数组，
/// 其余形态（表/字典）原样交给 `as_vec3`。
fn pack_triple_if_scalars(name: &str, args: &mut Vec<Value>) {
    let wants = matches!(
        name,
        "set_velocity" | "set_rigidbody_velocity" | "add_force"
    );
    if !wants {
        return;
    }
    let scalar_first = args
        .first()
        .map(|v| matches!(v, Value::Num(_)))
        .unwrap_or(false);
    if scalar_first && args.len() >= 3 {
        let x = args[0].num();
        let y = args[1].num();
        let z = args[2].num();
        args.truncate(3);
        args[0] = Value::Arr(Rc::new(RefCell::new(vec![
            Value::Num(x),
            Value::Num(y),
            Value::Num(z),
        ])));
    }
}

/// 注册一个 `Entity` 冒号方法：`self` 取 id，剩余参数进统一分派。
fn register_entity_method(
    lua: &Lua,
    methods: &mlua::Table,
    name: &'static str,
) -> mlua::Result<()> {
    let f = lua.create_function(move |lua, args: MultiValue| {
        let mut it = args.into_iter();
        // 冒号调用的第一个参数是 Entity 表本身。
        let self_v = from_lua(it.next().unwrap_or(LVal::Nil));
        let entity = entity_id_of(&self_v).map_err(mlua::Error::runtime)?;
        let mut rest: Vec<Value> = it.map(from_lua).collect();
        pack_triple_if_scalars(name, &mut rest);

        let result = if ENTITY_AUDIO_METHODS.contains(&name) {
            with_host(|h| audio_api::dispatch_audio(h, name, entity, &rest))
        } else {
            with_host(|h| component_api::dispatch(h, name, entity, &rest))
        };
        let out = result.map_err(mlua::Error::runtime)?;
        to_lua(lua, &out)
    })?;
    methods.set(name, f)
}

/// 注册一个扁平全局实体函数：首参 entity，其余进统一分派。
fn register_global_entity_fn(lua: &Lua, name: &'static str) -> mlua::Result<()> {
    let f = lua.create_function(move |lua, args: MultiValue| {
        let mut vals: Vec<Value> = args.into_iter().map(from_lua).collect();
        let entity = component_api::as_entity(vals.first()).ok_or_else(|| {
            mlua::Error::runtime(format!("{name}: 第一个参数必须是实体 id"))
        })?;
        let mut rest = vals.split_off(1);
        pack_triple_if_scalars(name, &mut rest);

        let result = if GLOBAL_AUDIO_ENTITY_FNS.contains(&name) {
            with_host(|h| audio_api::dispatch_audio(h, name, entity, &rest))
        } else {
            with_host(|h| component_api::dispatch(h, name, entity, &rest))
        };
        let out = result.map_err(mlua::Error::runtime)?;
        to_lua(lua, &out)
    })?;
    lua.globals().set(name, f)
}

/// 把 `[x,y,z]` 三元组写成 Lua 数组表。
fn vec3_table(lua: &Lua, v: [f64; 3]) -> mlua::Result<LVal> {
    let t = lua.create_table()?;
    t.set(1, v[0])?;
    t.set(2, v[1])?;
    t.set(3, v[2])?;
    Ok(LVal::Table(t))
}

/// `get_gravity` / `set_gravity` 全局函数（与 `Physics.gravity` 同一份宿主读写）。
fn install_gravity_globals(lua: &Lua) -> mlua::Result<()> {
    let get = lua.create_function(|lua, _args: MultiValue| {
        let g = with_host(component_api::gravity);
        vec3_table(lua, g)
    })?;
    lua.globals().set("get_gravity", get)?;

    let set = lua.create_function(|_lua, args: MultiValue| {
        let vals: Vec<Value> = args.into_iter().map(from_lua).collect();
        let g = match vals.first() {
            // 表/字典形态：{0,-18,0} 或 {x=,y=,z=}。
            Some(v) if matches!(v, Value::Arr(_) | Value::Map(_)) => {
                component_api::as_vec3(Some(v))
            }
            // 标量形态：set_gravity(0, -18, 0)。
            _ if vals.len() >= 3 => Some([vals[0].num(), vals[1].num(), vals[2].num()]),
            _ => None,
        };
        let g = g.ok_or_else(|| {
            mlua::Error::runtime("set_gravity 需要 [x, y, z] 三元组（或 x, y, z 三个数）")
        })?;
        with_host(|h| component_api::set_gravity(h, g));
        Ok(LVal::Number(1.0))
    })?;
    lua.globals().set("set_gravity", set)?;
    Ok(())
}

/// 音频监听器/统计的扁平全局函数。
fn install_audio_globals(lua: &Lua) -> mlua::Result<()> {
    let volume_get = lua.create_function(|_lua, _args: MultiValue| {
        let v = with_host(audio_api::listener_volume);
        Ok(LVal::Number(v))
    })?;
    lua.globals().set("audio_listener_volume", volume_get)?;

    let volume_set = lua.create_function(|_lua, args: MultiValue| {
        let v = args
            .into_iter()
            .next()
            .map(from_lua)
            .unwrap_or(Value::Nil)
            .num();
        with_host(|h| audio_api::set_listener_volume(h, v));
        Ok(LVal::Number(1.0))
    })?;
    lua.globals().set("set_audio_listener_volume", volume_set)?;

    let stats = lua.create_function(|lua, _args: MultiValue| {
        let v = with_host(audio_api::stats);
        to_lua(lua, &v)
    })?;
    lua.globals().set("audio_stats", stats)?;
    Ok(())
}

/// `Physics.gravity`：metatable 真实读写，每次访问都打宿主，不做 Lua 侧缓存。
fn install_physics_table(lua: &Lua) -> mlua::Result<()> {
    let physics = lua.create_table()?;
    let mt = lua.create_table()?;

    let index = lua.create_function(|lua, (_t, key): (mlua::Table, String)| {
        if key == "gravity" {
            let g = with_host(component_api::gravity);
            return vec3_table(lua, g);
        }
        Ok(LVal::Nil)
    })?;
    mt.set("__index", index)?;

    let newindex = lua.create_function(
        |_lua, (t, key, value): (mlua::Table, String, LVal)| {
            if key == "gravity" {
                let v = from_lua(value);
                let g = component_api::as_vec3(Some(&v)).ok_or_else(|| {
                    mlua::Error::runtime("Physics.gravity 必须是 [x, y, z] 三元组")
                })?;
                with_host(|h| component_api::set_gravity(h, g));
                return Ok(());
            }
            // 非 gravity 键按普通表字段落盘，避免 __newindex 吞掉其它赋值。
            t.raw_set(key, value)?;
            Ok(())
        },
    )?;
    mt.set("__newindex", newindex)?;

    physics.set_metatable(Some(mt))?;
    lua.globals().set("Physics", physics)?;
    Ok(())
}

/// `AudioListener.volume`：0..1 钳制由 audio_api 完成，metatable 实时读写。
fn install_audio_listener_table(lua: &Lua) -> mlua::Result<()> {
    let listener = lua.create_table()?;
    let mt = lua.create_table()?;

    let index = lua.create_function(|_lua, (_t, key): (mlua::Table, String)| {
        if key == "volume" {
            let v = with_host(audio_api::listener_volume);
            return Ok(LVal::Number(v));
        }
        Ok(LVal::Nil)
    })?;
    mt.set("__index", index)?;

    let newindex = lua.create_function(
        |_lua, (t, key, value): (mlua::Table, String, LVal)| {
            if key == "volume" {
                let v = from_lua(value).num();
                with_host(|h| audio_api::set_listener_volume(h, v));
                return Ok(());
            }
            t.raw_set(key, value)?;
            Ok(())
        },
    )?;
    mt.set("__newindex", newindex)?;

    listener.set_metatable(Some(mt))?;
    lua.globals().set("AudioListener", listener)?;
    Ok(())
}

/// `Entity(id)` 构造器与 `Entity.self()`；实例方法走共享 dispatch。
fn install_entity_object(lua: &Lua) -> mlua::Result<()> {
    let methods = lua.create_table()?;
    for name in ENTITY_COMPONENT_METHODS
        .iter()
        .chain(ENTITY_AUDIO_METHODS.iter())
    {
        register_entity_method(lua, &methods, name)?;
    }

    // 所有实例共用同一张方法元表；实例自身只存 id。
    let instance_mt = lua.create_table()?;
    instance_mt.set("__index", methods)?;

    let entity = lua.create_table()?;
    let entity_mt = lua.create_table()?;

    let ctor_mt = instance_mt.clone();
    let ctor = lua.create_function(move |lua, args: MultiValue| {
        let mut it = args.into_iter();
        // __call 第一参是 Entity 表本身，id 在第二参。
        let _entity_table = it.next();
        let id_raw = it.next().unwrap_or(LVal::Nil);
        let id = component_api::as_entity(Some(&from_lua(id_raw))).ok_or_else(|| {
            mlua::Error::runtime("Entity(id) 需要数字实体 id（也接受 \"#12\" 字符串）")
        })?;
        let obj = lua.create_table()?;
        obj.set("id", id as f64)?;
        obj.set_metatable(Some(ctor_mt.clone()))?;
        Ok(obj)
    })?;
    entity_mt.set("__call", ctor)?;
    entity.set_metatable(Some(entity_mt))?;

    let self_mt = instance_mt.clone();
    let self_fn = lua.create_function(move |lua, _args: MultiValue| {
        let id = with_host(|h| {
            let v = h.call("entity_id", &[]);
            component_api::as_entity(Some(&v))
        })
        .ok_or_else(|| mlua::Error::runtime("entity_id() 未返回有效实体 id"))?;
        let obj = lua.create_table()?;
        obj.set("id", id as f64)?;
        obj.set_metatable(Some(self_mt.clone()))?;
        Ok(obj)
    })?;
    entity.set("self", self_fn)?;

    lua.globals().set("Entity", entity)?;
    Ok(())
}

/// 事件脚本环境的组件/音频桥接总装（仅 `LuaScript::new_lua` 调用）。
fn install_component_bridge(lua: &Lua) -> mlua::Result<()> {
    // 无实体参数、且不属于组件语义的扁平函数：直接转发当前 Host。
    register_host_fn(lua, "entity_id")?;
    register_host_fn(lua, "physics_step")?;

    for name in GLOBAL_ENTITY_FNS {
        register_global_entity_fn(lua, name)?;
    }
    for name in GLOBAL_AUDIO_ENTITY_FNS {
        register_global_entity_fn(lua, name)?;
    }

    install_gravity_globals(lua)?;
    install_audio_globals(lua)?;
    install_physics_table(lua)?;
    install_audio_listener_table(lua)?;
    install_entity_object(lua)?;
    Ok(())
}

/// 已编译的 Lua 脚本（持有 Lua 状态与事件名集合）。
pub struct LuaScript {
    lua: Lua,
    events: HashSet<String>,
}

impl LuaScript {
    /// 编译并执行源码（定义全局 `on_*` 函数），chunk 名固定为 `lua-source`。
    pub fn compile(source: &str) -> Result<Self, BackendError> {
        Self::compile_named(source, "lua-source")
    }

    /// 创建 Lua 状态并注册全部宿主桥接。
    fn new_lua() -> Result<Lua, BackendError> {
        let lua = Lua::new();
        for name in [
            "bb_set",
            "bb_get",
            "bb_has",
            "bb_dump",
            "bb_error",
            "emit",
            "on_event",
            "intent_push",
            "intent_next",
            "intent_clear",
            "intent_count",
            "health",
            "score",
            "prompt",
            "tile_at",
            "hash01",
            "world_to_screen",
            // 屏幕 → 世界（2026-12-15）：`screen_to_world(sx, sy[, depth]) -> [wx, wy, wz]`。
            // 2D 正交返回地平面点（depth 忽略），3D 透视按 depth 取射线（缺省=近平面）。
            // 与 `world_to_screen` 成对：没有相机时两者都退化为全 0。
            "screen_to_world",
            "print",
            "log",
            // P0-H：2D HUD 文本读写（转发到宿主 ui_set_text / ui_get_text / ui_count）
            "ui_set_text",
            "ui_get_text",
            "ui_count",
            // Canvas-first 运行时 UI（2026-12-13，2D/HUD 后端，转发到同一 Host）
            "ui_canvas",
            "ui_node",
            "ui_find",
            "ui_text",
            "ui_color",
            "ui_font",
            "ui_rect",
            "ui_anchor",
            "ui_pivot",
            "ui_visible",
            "ui_canvas_of",
            "ui_clicked",
            "ui_hover",
            "ui_pressed",
            "ui_dump",
            // 2D 精灵（契约第 5 节）：全局函数，entity 可省略（省略=当前实体），
            // 原样转发 Host::call；Entity 冒号形态见 ENTITY_COMPONENT_METHODS。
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
            // 输入轴（2D 控制器必备）：策略与 sprite_* 一致，原样转发 Host::call；
            // 宿主确有三个分派臂（script_host.rs:1118-1125）。此前只有内嵌脚本
            // （EMBED_2D_HOST_FNS）挂得上，磁盘脚本一调就是 nil。
            "input_axis",
            "input_axis_x",
            "input_axis_y",
            // 自身位置（数组 [x,y,z]）：控制器开局从场景 Transform 取出生点。
            "self_pos",
            // 2026-12-14 坠星之子移植：实体定位 + 大地图网格碰撞（像素 RPG 控制器用）
            "set_pos_of",
            "set_yaw_of",
            "grid_solid",
            "grid_blocked",
            "grid_size",
        ] {
            register_host_fn(&lua, name).map_err(|e| {
                BackendError::Compile {
                    backend: "lua".into(),
                    line: 0,
                    col: 0,
                    msg: format!("注册宿主桥接 {name} 失败: {e}"),
                }
            })?;
        }

        // 运行期组件/音频对象层（Entity / Physics / AudioListener）。
        install_component_bridge(&lua).map_err(|e| BackendError::Compile {
            backend: "lua".into(),
            line: 0,
            col: 0,
            msg: format!("注册组件/音频桥接失败: {e}"),
        })?;

        Ok(lua)
    }

    /// 扫描 Lua 全局 `on_<event>` 函数。
    fn scan_events(lua: &Lua) -> HashSet<String> {
        let mut events = HashSet::new();
        let globals = lua.globals();
        for pair in globals.pairs::<LVal, LVal>() {
            let Ok((LVal::String(key), LVal::Function(_))) = pair else {
                continue;
            };
            let Ok(key_str) = key.to_str() else { continue };
            if let Some(ev) = key_str.strip_prefix("on_") {
                if !ev.is_empty() {
                    events.insert(ev.to_string());
                }
            }
        }
        events
    }

    /// 编译并执行源码，`name` 作为 Lua chunk 名（GAP-3：传真实脚本路径，
    /// 运行期错误回溯即可显示文件名；仅用于报错展示，不影响语义）。
    pub fn compile_named(source: &str, name: &str) -> Result<Self, BackendError> {
        let lua = Self::new_lua()?;
        lua.load(source)
            .set_name(name)
            .exec()
            .map_err(|e| BackendError::Compile {
                backend: "lua".into(),
                line: 0,
                col: 0,
                msg: e.to_string(),
            })?;
        let events = Self::scan_events(&lua);
        Ok(LuaScript { lua, events })
    }

    /// 加载 Lua 5.4 `string.dump` 字节码（`.luabe` body，通常以 `\x1bLua` 开头）。
    pub fn compile_bytecode(body: &[u8], name: &str) -> Result<Self, BackendError> {
        let lua = Self::new_lua()?;
        lua.load(body)
            .set_name(name)
            .exec()
            .map_err(|e| BackendError::Compile {
                backend: "lua".into(),
                line: 0,
                col: 0,
                msg: format!("Lua 字节码加载失败: {e}"),
            })?;
        let events = Self::scan_events(&lua);
        Ok(LuaScript { lua, events })
    }

    /// 从 `.luabe` body 加载：自动识别 Lua 字节码（`\x1bLua`）或源码载荷。
    pub fn compile_body(body: &[u8], file: &str) -> Result<Self, BackendError> {
        if body.starts_with(b"\x1bLua") {
            Self::compile_bytecode(body, file)
        } else {
            let src = std::str::from_utf8(body).map_err(|e| {
                BackendError::Compile {
                    backend: "lua".into(),
                    line: 0,
                    col: 0,
                    msg: format!("Lua body 不是合法 UTF-8 源码: {e}"),
                }
            })?;
            Self::compile_named(src, file)
        }
    }
}

impl CompiledScript for LuaScript {
    fn has_event(&self, name: &str) -> bool {
        self.events.contains(name)
    }

    fn call_event(
        &mut self,
        name: &str,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, BackendError> {
        let fname = format!("on_{name}");
        let func: Function = self.lua.globals().get(fname.as_str()).map_err(|e| {
            BackendError::Runtime(format!("Lua 事件 {name} 不存在或不是函数: {e}"))
        })?;

        let mut lua_vec = Vec::with_capacity(args.len());
        for v in args {
            lua_vec
                .push(to_lua(&self.lua, v).map_err(|e| BackendError::Runtime(e.to_string()))?);
        }
        let lua_args = MultiValue::from_vec(lua_vec);

        // 擦除宿主引用的生命周期（见 thread_local 注释）。
        let erased: *mut (dyn Host + 'static) =
            unsafe { std::mem::transmute(host as *mut dyn Host) };
        CURRENT_HOST.with(|c| *c.borrow_mut() = Some(erased));
        let result = func.call::<LVal>(lua_args);
        CURRENT_HOST.with(|c| *c.borrow_mut() = None);

        match result {
            Ok(v) => Ok(Some(from_lua(v))),
            Err(e) => Err(BackendError::Runtime(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blackboard::{Blackboard, BlackboardHost, Writer};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn lua_hud_reads_world_and_writes_ui() {
        let bb = Rc::new(RefCell::new(Blackboard::new()));
        bb.borrow_mut()
            .set("world.hp", crate::BbValue::Num(42.0), Writer::Engine)
            .unwrap();
        let mut host = BlackboardHost::new(bb.clone(), Writer::Lua);

        let src = r#"
            function on_tick(dt)
                local hp = bb_get("world.hp")
                bb_set("ui.hp", hp - dt)
            end
        "#;
        let mut script = LuaScript::compile(src).unwrap();
        assert!(script.has_event("tick"));
        script
            .call_event("tick", &[Value::Num(2.0)], &mut host)
            .unwrap();
        assert_eq!(
            bb.borrow().get("ui.hp").unwrap().num(),
            Some(40.0)
        );
    }

    #[test]
    fn luabe_pack_decode_execute_roundtrip() {
        use crate::container::{build_luabe, load_luabe, luabe_flags};
        let src = r#"
            function on_tick()
                bb_set("ui.x", 7)
            end
        "#;
        // 打包（回退路径：body=源码载荷，置 SUBSET bit1）。
        let bytes = build_luabe(src.as_bytes(), src.as_bytes(), luabe_flags::SUBSET);
        let chunk = load_luabe(&bytes, "hud.luabe").unwrap();
        assert!(chunk.is_subset());

        // 解码后真实执行。
        let bb = Rc::new(RefCell::new(Blackboard::new()));
        let mut host = BlackboardHost::new(bb.clone(), Writer::Lua);
        let mut script = LuaScript::compile_body(&chunk.body, "test.luabe").unwrap();
        script.call_event("tick", &[], &mut host).unwrap();
        assert_eq!(bb.borrow().get("ui.x").unwrap().num(), Some(7.0));

        // 篡改 1 字节被 CRC 拦截。
        let mut bad = bytes.clone();
        let last = bad.len() - 6;
        bad[last] ^= 0xFF;
        assert!(load_luabe(&bad, "hud.luabe").is_err());
    }

    #[test]
    fn lua_denied_world_write() {
        let bb = Rc::new(RefCell::new(Blackboard::new()));
        let mut host = BlackboardHost::new(bb.clone(), Writer::Lua);
        let src = r#"
            function on_tick()
                bb_set("world.hp", 1)
            end
        "#;
        let mut script = LuaScript::compile(src).unwrap();
        script.call_event("tick", &[], &mut host).unwrap();
        assert!(bb.borrow().get("world.hp").is_none());
        assert!(bb.borrow().errors.iter().any(|e| e.contains("blackboard_denied")));
    }
}

// ─────────────────────────────────────────────────────────────────────────
// F 线：内嵌 `lua("...")` 真实执行器（Lua 5.4 / mlua）。
//
// 设计要点（契约见 docs/port/进度/F-内嵌.md）：
// * 与事件桥 LuaScript 共用同一个 Host/黑板，但使用独立线程局部 EMBED_HOST；
// * 类型浅转换：纯数据递归转换，函数/闭包/线程/userdata 显式报错，不静默丢弃；
// * 3D 宿主函数注册成拒绝桩，调用即 Dim3Rejected（附函数名 + caps 名）；
// * 50ms 预算用 count hook 逐批指令检查，超时中断并报 Timeout；
// * 内嵌行号从 Lua 报错文本解析，BECF 文件:行由 VM 补。
// ─────────────────────────────────────────────────────────────────────────

/// 内嵌片段允许直接调用的 2D 宿主函数（来源：`host.rs` HOST_CATALOG 与
/// `crates/becf-engine/src/script_host.rs` 的分派臂）。未登记的名字在 Lua 侧
/// 是 nil 全局，调用会得到 Lua 原生 "attempt to call a nil value"（不伪造结果）。
const EMBED_2D_HOST_FNS: &[&str] = &[
    // 黑板（引擎实际分派 bb_set_world/ui 等，见 script_host.rs:598-616）
    "bb_set", "bb_get", "bb_has", "bb_dump", "bb_error",
    "bb_set_world", "bb_get_world", "bb_set_ui", "bb_get_ui",
    // 事件 / 意图
    "emit", "on_event",
    "intent_push", "intent_next", "intent_clear", "intent_count",
    // 游戏状态（2D HUD）
    "health", "score", "prompt",
    // 只读世界查询（sample3d 的 Lua AI 用于 A* 读格子；宿主侧均为只读函数）
    "tile_at", "hash01",
    // 对话 / 输入 / 标志
    "dialogue_open", "dialogue_close", "dialogue_active", "dialogue_advance",
    "input_axis", "input_axis_x", "input_axis_y", "input_down", "input_pressed",
    "flag_set", "flag_get",
    // AI_DECIDE
    "ai_move_to", "ai_move_forward", "ai_attack", "ai_flee", "ai_consume_intent",
    // CONFIG / JSON
    "json_load", "json_free", "json_get", "json_set", "json_dump",
    // 日志
    "print", "log",
    // 2D 精灵（契约第 5 节；内嵌片段同样允许，entity 可省略）
    "sprite_set_texture", "sprite_set_atlas", "sprite_set_region", "sprite_set_frame",
    "sprite_frame", "sprite_direction", "sprite_play", "sprite_pause", "sprite_resume",
    "sprite_stop", "sprite_is_playing", "sprite_animation_frame", "sprite_sorting",
    "sprite_flip",
    // 网格碰撞（像素 RPG 大地图）
    "grid_solid", "grid_blocked", "grid_size",
    // 屏幕 ↔ 世界：2D 与 3D 都要（鼠标拾取 / 点地移动），同一份快照实现。
    // `world_to_screen` 原来登记在 3D 独占清单（当年「Lua 不碰世界坐标」），
    // 2026-12-15 起 2D 也要它，故移出 `EMBED_DIM3_EXTRA` 改为两侧通用。
    "world_to_screen", "screen_to_world",
];

/// 引擎源码中明确属于 3D 场景/几何/相机/世界/投影、但不在
/// [`crate::backend::DIM3_HOST_FNS`]（后者只收 `*3d*` 显式 API）里的函数。
/// 行号来源：`crates/becf-engine/src/script_host.rs`（详见进度文件 §2）。
const EMBED_DIM3_EXTRA: &[&str] = &[
    // 世界 / 材质（:375、:379、:388）
    "world_clear", "world_bounds", "mat_define",
    // 3D 几何图元（:395、:403、:414、:426、:437、:448、:460、:473、:488、:498）
    "node_group", "node_box", "node_cyl", "node_sphere", "node_cone",
    "node_torus", "node_beam", "node_arc", "node_lathe", "node_extrude",
    // 3D 相机（:508）
    "camera_set",
    // 2026-12-15：`world_to_screen` 从这里移出 —— 2D 的鼠标拾取也要它，
    // 而 3D 拒绝桩是在 2D 桥之后安装的，留着会把 2D 桥盖掉。
];

/// 内嵌 Lua 的 3D 判定：共享显式清单 + 节点类型 + 引擎几何/世界/相机/投影。
fn embed_host_allowed(name: &str) -> bool {
    if crate::backend::DIM3_HOST_FNS.contains(&name) {
        return false;
    }
    if crate::backend::is_3d_node_kind(name) {
        return false;
    }
    if EMBED_DIM3_EXTRA.contains(&name) {
        return false;
    }
    true
}

/// crate Value → mlua Value（内嵌专用）。
/// 与事件桥 [`to_lua`] 的区别：函数/闭包/宿主函数**显式报错**，不静默转 nil。
fn embed_to_lua(lua: &Lua, v: &Value) -> Result<LVal, EmbedError> {
    let rt = EmbedLang::Lua;
    Ok(match v {
        Value::Nil => LVal::Nil,
        Value::Bool(b) => LVal::Boolean(*b),
        Value::Num(n) => LVal::Number(*n),
        Value::Str(s) => LVal::String(
            lua.create_string(s)
                .map_err(|e| EmbedError::new(rt, EmbedErrorKind::Runtime, 0, e.to_string()))?,
        ),
        Value::Arr(a) => {
            let t = lua
                .create_table()
                .map_err(|e| EmbedError::new(rt, EmbedErrorKind::Runtime, 0, e.to_string()))?;
            for (i, item) in a.borrow().iter().enumerate() {
                t.set(i + 1, embed_to_lua(lua, item)?)
                    .map_err(|e| EmbedError::new(rt, EmbedErrorKind::Runtime, 0, e.to_string()))?;
            }
            LVal::Table(t)
        }
        Value::Map(m) => {
            let t = lua
                .create_table()
                .map_err(|e| EmbedError::new(rt, EmbedErrorKind::Runtime, 0, e.to_string()))?;
            for (k, item) in m.borrow().iter() {
                t.set(k.as_str(), embed_to_lua(lua, item)?)
                    .map_err(|e| EmbedError::new(rt, EmbedErrorKind::Runtime, 0, e.to_string()))?;
            }
            LVal::Table(t)
        }
        Value::Func(_) | Value::HostFn(_) | Value::Builtin(_) => {
            return Err(EmbedError::new(
                rt,
                EmbedErrorKind::Runtime,
                0,
                "函数/闭包/宿主函数不能跨语言传递（BECF→Lua）；请通过黑板或宿主调用交换数据",
            ));
        }
    })
}

/// mlua Value → crate Value（内嵌专用）。
/// 纯数据浅转换：数组/字典递归转换，但不保留 metatable/对象身份；
/// 函数/线程/userdata 显式报错，不静默丢弃。
fn embed_from_lua(v: LVal) -> Result<Value, EmbedError> {
    let rt = EmbedLang::Lua;
    let runtime = |msg: String| EmbedError::new(rt, EmbedErrorKind::Runtime, 0, msg);
    match v {
        LVal::Nil => Ok(Value::Nil),
        LVal::Boolean(b) => Ok(Value::Bool(b)),
        LVal::Integer(i) => Ok(Value::Num(i as f64)),
        LVal::Number(n) => Ok(Value::Num(n)),
        LVal::String(s) => Ok(Value::Str(
            String::from_utf8_lossy(s.as_bytes().as_ref()).into_owned(),
        )),
        LVal::Table(t) => {
            let mut int_entries: Vec<(usize, Value)> = Vec::new();
            let mut str_map: HashMap<String, Value> = HashMap::new();
            let mut has_nonint_key = false;
            for pair in t.pairs::<LVal, LVal>() {
                let (k, val) = pair.map_err(|e| runtime(e.to_string()))?;
                let converted = embed_from_lua(val)?;
                match k {
                    LVal::Integer(i) if i > 0 => int_entries.push((i as usize, converted)),
                    LVal::String(s) => {
                        has_nonint_key = true;
                        let key = String::from_utf8_lossy(s.as_bytes().as_ref()).into_owned();
                        str_map.insert(key, converted);
                    }
                    LVal::Integer(i) => {
                        has_nonint_key = true;
                        str_map.insert(i.to_string(), converted);
                    }
                    other => {
                        return Err(runtime(format!(
                            "Lua 表键类型 {other:?} 不能转换为 BECF 字典键（仅字符串/正整数）"
                        )));
                    }
                }
            }
            if !has_nonint_key {
                int_entries.sort_by_key(|(idx, _)| *idx);
                let contiguous = int_entries
                    .iter()
                    .enumerate()
                    .all(|(pos, (idx, _))| *idx == pos + 1);
                if contiguous {
                    return Ok(Value::Arr(Rc::new(RefCell::new(
                        int_entries.into_iter().map(|(_, v)| v).collect(),
                    ))));
                }
                // 稀疏整数键 → 字典（键转字符串）。
                let mut m = HashMap::new();
                for (i, v) in int_entries {
                    m.insert(i.to_string(), v);
                }
                return Ok(Value::Map(Rc::new(RefCell::new(m))));
            }
            for (i, v) in int_entries {
                str_map.insert(i.to_string(), v);
            }
            Ok(Value::Map(Rc::new(RefCell::new(str_map))))
        }
        LVal::Function(_) => Err(runtime(
            "Lua 函数/闭包不能跨语言返回 BECF（请返回 number/string/bool/table 等纯数据）".into(),
        )),
        LVal::Thread(_) => Err(runtime("Lua 线程（coroutine）不能跨语言传递".into())),
        LVal::UserData(_) | LVal::LightUserData(_) => Err(runtime(
            "Lua userdata/lightuserdata 不能跨语言传递（不保留对象身份/metatable）".into(),
        )),
        other => Err(runtime(format!("不支持的 Lua 值类型: {other:?}"))),
    }
}

/// 注册内嵌 Lua 的 2D 桥接函数与 3D 拒绝桩。
fn install_embed_bridge(lua: &Lua) -> mlua::Result<()> {
    for name in EMBED_2D_HOST_FNS {
        let name: &'static str = name;
        let f = lua.create_function(move |lua, args: MultiValue| {
            // 防御性 3D 判定（正常情况下 3D 名已被拒绝桩占用，不会走到这里）。
            if !embed_host_allowed(name) {
                return Err(mlua::Error::runtime(format!("__BECF_DIM3__:{name}")));
            }
            let mut crate_args = Vec::with_capacity(args.len());
            for v in args.into_iter() {
                crate_args
                    .push(embed_from_lua(v).map_err(|e| mlua::Error::runtime(e.msg))?);
            }
            let result = embed_with_host(|h| h.call(name, &crate_args))
                .map_err(mlua::Error::runtime)?;
            embed_to_lua(lua, &result).map_err(|e| mlua::Error::runtime(e.msg))
        })?;
        lua.globals().set(name, f)?;
    }

    // 3D 拒绝桩：调用即抛带标记的运行期错误，由 map_lua_error 转 Dim3Rejected。
    let dim3_names = crate::backend::DIM3_HOST_FNS
        .iter()
        .copied()
        .chain(EMBED_DIM3_EXTRA.iter().copied());
    for name in dim3_names {
        let f = lua.create_function(move |_lua, _args: MultiValue| -> mlua::Result<()> {
            Err(mlua::Error::runtime(format!("__BECF_DIM3__:{name}")))
        })?;
        lua.globals().set(name, f)?;
    }
    Ok(())
}

/// 从 Lua 报错文本里取第一个 `:数字:` 形式的行号（chunk 名固定为 `=becf-embed`）。
fn lua_error_line(msg: &str) -> u32 {
    for seg in msg.split(':') {
        let t = seg.trim();
        if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = t.parse::<u32>() {
                return n;
            }
        }
    }
    0
}

/// 提取拒绝桩标记里的函数名。
fn extract_dim3_name(msg: &str) -> Option<String> {
    let marker = "__BECF_DIM3__:";
    let idx = msg.find(marker)?;
    let rest = &msg[idx + marker.len()..];
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() { None } else { Some(name) }
}

/// 把 mlua 错误映射成契约的 [`EmbedError`]（行号来自 Lua 自身报错）。
fn map_lua_error(e: mlua::Error, budget_ms: u32) -> EmbedError {
    let lang = EmbedLang::Lua;
    let msg = e.to_string();
    if let Some(name) = extract_dim3_name(&msg) {
        return EmbedError::new(
            lang,
            EmbedErrorKind::Dim3Rejected,
            lua_error_line(&msg),
            format!(
                "3D 宿主函数 `{name}` 被内嵌调用拒绝：内嵌片段仅允许 2D 能力\
                 （RENDER_2D/PHYSICS_2D/UI/NET/CONFIG/SAVE/AI_DECIDE）；\
                 能力位 3d_node_api（NODE_3D_API）未授权。原始报错：{msg}"
            ),
        );
    }
    EmbedError::new(
        lang,
        EmbedErrorKind::Runtime,
        lua_error_line(&msg),
        format!("Lua 执行错误（预算 {budget_ms}ms）：{msg}"),
    )
}

/// Lua 内嵌执行器：持有一个独立 Lua 状态（每次 `open` 新建，避免跨调用污染全局）。
pub struct LuaEmbed {
    lua: Lua,
}

impl LuaEmbed {
    fn new() -> mlua::Result<Self> {
        let lua = Lua::new();
        install_embed_bridge(&lua)?;
        Ok(LuaEmbed { lua })
    }

    fn run(&self, source: &str, budget_ms: u32, want_value: bool) -> Result<Value, EmbedError> {
        // 50ms 预算：每 1000 条 VM 指令检查一次墙钟；超时置标记并让 hook 报错中断。
        // 精度说明：纯 Lua 循环在两次检查之间最多执行约 1000 条指令（微秒级），
        // 因此实际中断点约为预算 + 一个指令批；阻塞在 Rust 宿主调用（如网络）期间
        // hook 不会触发，网络自身的超时/白名单负责该段。
        let start = Instant::now();
        let timed_out = Rc::new(Cell::new(false));
        let to = timed_out.clone();
        let hook_result = self.lua.set_hook(
            HookTriggers::new().every_nth_instruction(1000),
            move |_lua, _debug| {
                if start.elapsed().as_millis() >= budget_ms as u128 {
                    to.set(true);
                    return Err(mlua::Error::runtime("__BECF_TIMEOUT__"));
                }
                Ok(VmState::Continue)
            },
        );
        if let Err(e) = hook_result {
            return Err(EmbedError::new(
                EmbedLang::Lua,
                EmbedErrorKind::Runtime,
                0,
                format!("安装 Lua 超时 hook 失败: {e}"),
            ));
        }

        let chunk = self.lua.load(source).set_name("=becf-embed");
        let outcome: Result<Value, mlua::Error> = if want_value {
            chunk.eval::<LVal>().and_then(|v| {
                embed_from_lua(v).map_err(|e| mlua::Error::runtime(e.msg))
            })
        } else {
            chunk.exec().map(|_| Value::Nil)
        };

        self.lua.remove_hook();

        match outcome {
            Ok(v) => Ok(v),
            Err(e) => {
                if timed_out.get() || e.to_string().contains("__BECF_TIMEOUT__") {
                    return Err(EmbedError::new(
                        EmbedLang::Lua,
                        EmbedErrorKind::Timeout,
                        lua_error_line(&e.to_string()),
                        format!("Lua 执行超过 {budget_ms}ms 时间预算，已中断（不返回部分结果）"),
                    ));
                }
                Err(map_lua_error(e, budget_ms))
            }
        }
    }
}

impl EmbedEval for LuaEmbed {
    fn lang(&self) -> EmbedLang {
        EmbedLang::Lua
    }

    fn eval(&mut self, source: &str, budget_ms: u32) -> Result<Value, EmbedError> {
        self.run(source, budget_ms, true)
    }

    fn exec(&mut self, source: &str, budget_ms: u32) -> Result<(), EmbedError> {
        self.run(source, budget_ms, false)?;
        Ok(())
    }

    fn host_allowed(&self, host_fn_name: &str) -> bool {
        embed_host_allowed(host_fn_name)
    }
}

/// 内嵌 `lua(...)` 的执行入口。Lua 5.4 由 vendored lua-src 提供，正常始终可用；
/// 仅在 Lua 状态/桥接初始化失败时返回 `None`（VM 映射为 Unsupported，不假装执行）。
pub fn embed_eval() -> Option<Box<dyn EmbedEval>> {
    match LuaEmbed::new() {
        Ok(e) => Some(Box::new(e)),
        Err(e) => {
            eprintln!("[F-embed] Lua 内嵌初始化失败，返回 Unsupported: {e}");
            None
        }
    }
}

