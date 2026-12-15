//! Python 脚本的运行期组件/音频入口：prelude 注入 + CPython C 桥。
//!
//! ## 边界（为什么这样分）
//!
//! * Python 侧只做对象/方法语法（[`COMPONENT_PRELUDE`]），每个方法把
//!   `(方法名, entity, *args)` 转给下面的 C 桥；
//! * Rust 侧**不另写一套组件语义**：实体方法统一进
//!   [`crate::component_api::dispatch`]，音频方法统一进
//!   [`crate::audio_api::dispatch_audio`]，重力/监听器音量/统计走同一批薄封装。
//!   这样 BECF / Lua / Python 三语言的默认下标、唯一组件、字段归一、
//!   `0/-1 → 错误` 行为逐条一致；
//! * 宿主返回 Err 时 C 桥置 `PyExc_RuntimeError`，Python 端可 `try/except`
//!   捕获（演示脚本正是这么做的），未知组件类型不会静默失败。
//!
//! 注入时机：`PyScript::compile_named` / `compile_marshaled` 建好新 globals、
//! 执行用户源码**之前**各执行一次（每个脚本独立 globals，互不污染）。

use std::cell::RefCell;
use std::ffi::{c_char, CString};
use std::os::raw::c_int;
use std::rc::Rc;

use super::convert::{py_to_value, value_to_py};
use super::ffi::{PyApi, PyCompilerFlags, PyMethodDef, PyObject, METH_VARARGS};
use crate::vm::Value;

/// CPython 文件输入模式（compile.h：Py_file_input=257）。
const PY_FILE_INPUT: c_int = 257;

/// 注入到每个 Python 脚本 globals 的前置层源码。
///
/// 注意：这是**源码常量**，不是 import 的模块——脚本可能来自 `.pybe` marshal，
/// 没有独立文件路径，直接在同一 globals 里 exec 最稳。
pub(crate) const COMPONENT_PRELUDE: &str = r#"
# ── BECF 运行期组件/音频前置层（Rust 注入，请勿手改）────────────────────
# Entity 方法只做参数透传；参数顺序、默认下标、唯一组件、字段名归一、
# 未知类型报错全部由 Rust 共用层 component_api / audio_api 决定。

class Entity:
    def __init__(self, entity_id):
        self._id = int(entity_id)

    @staticmethod
    def self():
        # 实体 id 由宿主给出（与 BECF entity_id() 同一宿主函数）。
        import becf
        return Entity(becf.call("entity_id"))

    # ── 组件 CRUD / 字段（严格签名与简写都在这）──
    def add_component(self, kind):
        return _becf_component("add_component", self._id, kind)

    def get_component(self, kind, index, field):
        return _becf_component("get_component", self._id, kind, index, field)

    def set_component(self, kind, index, field, value):
        return _becf_component("set_component", self._id, kind, index, field, value)

    def component_get(self, kind, field):
        return _becf_component("component_get", self._id, kind, field)

    def component_set(self, kind, field, value):
        return _becf_component("component_set", self._id, kind, field, value)

    def component_field(self, kind, field):
        return _becf_component("component_field", self._id, kind, field)

    def remove_component(self, kind, index=0):
        return _becf_component("remove_component", self._id, kind, index)

    # ── 物理：速度 / 跳跃 / 接地 / 力 ──
    def velocity(self):
        return _becf_component("velocity", self._id)

    def set_velocity(self, v):
        return _becf_component("set_velocity", self._id, v)

    def jump(self, speed=6.0):
        return _becf_component("jump", self._id, speed)

    def is_grounded(self):
        return _becf_component("is_grounded", self._id)

    def add_force(self, f):
        return _becf_component("add_force", self._id, f)

    # ── 2D 精灵：契约第 5 节。entity 由 Entity 自带；若要省略 entity 的全局
    #    形态，用 becf.call("sprite_play", clip, ...)。返回 1/0、帧号或 -1，
    #    契约约定失败不抛异常（引擎写 [script] 日志）。──
    def sprite_set_texture(self, path):
        return _becf_component("sprite_set_texture", self._id, path)

    def sprite_set_atlas(self, cell_w, cell_h, columns, rows):
        return _becf_component("sprite_set_atlas", self._id, cell_w, cell_h, columns, rows)

    def sprite_set_region(self, x, y, w, h):
        return _becf_component("sprite_set_region", self._id, x, y, w, h)

    def sprite_set_frame(self, frame):
        return _becf_component("sprite_set_frame", self._id, frame)

    def sprite_frame(self):
        return _becf_component("sprite_frame", self._id)

    def sprite_direction(self, direction):
        return _becf_component("sprite_direction", self._id, direction)

    def sprite_play(self, clip, loop=None, speed=None):
        # 可选参数省略时不追加，避免用默认值覆盖引擎侧剪辑配置。
        args = [clip]
        if loop is not None:
            args.append(loop)
        if speed is not None:
            args.append(speed)
        return _becf_component("sprite_play", self._id, *args)

    def sprite_pause(self):
        return _becf_component("sprite_pause", self._id)

    def sprite_resume(self):
        return _becf_component("sprite_resume", self._id)

    def sprite_stop(self):
        return _becf_component("sprite_stop", self._id)

    def sprite_is_playing(self):
        return _becf_component("sprite_is_playing", self._id)

    def sprite_animation_frame(self):
        return _becf_component("sprite_animation_frame", self._id)

    def sprite_sorting(self, layer, order):
        return _becf_component("sprite_sorting", self._id, layer, order)

    def sprite_flip(self, flip_x, flip_y):
        return _becf_component("sprite_flip", self._id, flip_x, flip_y)

    # ── 音频：AudioSource 播放控制（Unity 字段名归一在 Rust 侧）──
    def play(self):
        return _becf_audio("play", self._id)

    def stop(self):
        return _becf_audio("stop", self._id)

    def pause(self):
        return _becf_audio("pause", self._id)

    def resume(self):
        return _becf_audio("resume", self._id)

    def play_one_shot(self, clip, volume=1.0):
        return _becf_audio("play_one_shot", self._id, clip, volume)

    def audio_state(self):
        return _becf_audio("state", self._id)


class _Physics:
    # property 每次读都打宿主 get_gravity，不做任何缓存；
    # 写直接落 set_gravity（0..1 之外的钳制由具体宿主决定，重力不钳制）。
    @property
    def gravity(self):
        return _becf_gravity_get()

    @gravity.setter
    def gravity(self, value):
        _becf_gravity_set(value)


# Unity 口径：Physics 是全局静态类；这里给一个模块级单例实例，
# 使 `Physics.gravity = [...]` 能走实例 property setter。
Physics = _Physics()


class _AudioListener:
    # 同样不缓存：读 audio_listener_volume，写 set_audio_listener_volume
    # （Rust audio_api 负责 0..1 钳制）。
    @property
    def volume(self):
        return _becf_listener_get()

    @volume.setter
    def volume(self, value):
        _becf_listener_set(value)


AudioListener = _AudioListener()


def audio_stats():
    # 无头验收/演示用：{plays, stops, voices, one_shots, dropped}
    return _becf_audio_stats()
"#;

// ───────────────────────── 参数解析 ─────────────────────────

/// 解析 `(method: str, entity: i64, *args: Value)`。
fn parse_method_entity(
    api: &PyApi,
    args: *mut PyObject,
) -> Result<(String, i64, Vec<Value>), String> {
    let n = unsafe { (api.PyTuple_Size)(args) };
    if n < 2 {
        return Err("内部错误：组件桥需要 (method, entity, ...)".into());
    }
    let method = super::bridge::arg_name(api, args, 0)?;

    let entity_obj = unsafe { (api.PyTuple_GetItem)(args, 1) };
    let entity_val = py_to_value(api, entity_obj)
        .map_err(|e| format!("entity 参数转换失败: {e}"))?;
    let entity = crate::component_api::as_entity(Some(&entity_val))
        .ok_or_else(|| "entity id 必须是数字（Entity 内部自带，不应由脚本手传）".to_string())?;

    let mut vals = Vec::with_capacity((n.max(1) - 2) as usize);
    for i in 2..n {
        let item = unsafe { (api.PyTuple_GetItem)(args, i) };
        vals.push(
            py_to_value(api, item).map_err(|e| format!("第 {i} 个参数转换失败: {e}"))?,
        );
    }
    Ok((method, entity, vals))
}

/// 把一个 `[f64; 3]` 包成 Python list（新引用）。
fn vec3_to_py(api: &PyApi, v: [f64; 3]) -> *mut PyObject {
    let value = Value::Arr(Rc::new(RefCell::new(vec![
        Value::Num(v[0]),
        Value::Num(v[1]),
        Value::Num(v[2]),
    ])));
    value_to_py(api, &value).unwrap_or_else(|_| std::ptr::null_mut())
}

// ───────────────────────── C 桥实现 ─────────────────────────

fn component_impl(api: &PyApi, args: *mut PyObject) -> Result<*mut PyObject, String> {
    let (method, entity, vals) = parse_method_entity(api, args)?;
    let out = super::bridge::with_current_host(|host| {
        crate::component_api::dispatch(host, &method, entity, &vals)
    })??;
    value_to_py(api, &out)
}

fn audio_impl(api: &PyApi, args: *mut PyObject) -> Result<*mut PyObject, String> {
    let (method, entity, vals) = parse_method_entity(api, args)?;
    let out = super::bridge::with_current_host(|host| {
        crate::audio_api::dispatch_audio(host, &method, entity, &vals)
    })??;
    value_to_py(api, &out)
}

fn gravity_get_impl(api: &PyApi, _args: *mut PyObject) -> Result<*mut PyObject, String> {
    let g = super::bridge::with_current_host(crate::component_api::gravity)?;
    Ok(vec3_to_py(api, g))
}

fn gravity_set_impl(api: &PyApi, args: *mut PyObject) -> Result<*mut PyObject, String> {
    let n = unsafe { (api.PyTuple_Size)(args) };
    if n != 1 {
        return Err("Physics.gravity 赋值需要一个 [x, y, z] 三元组".into());
    }
    let item = unsafe { (api.PyTuple_GetItem)(args, 0) };
    let value = py_to_value(api, item)?;
    let g = crate::component_api::as_vec3(Some(&value))
        .ok_or_else(|| "Physics.gravity 必须是 [x, y, z] 三元组".to_string())?;
    super::bridge::with_current_host(|host| crate::component_api::set_gravity(host, g))?;
    Ok(none_new(api))
}

fn listener_get_impl(api: &PyApi, _args: *mut PyObject) -> Result<*mut PyObject, String> {
    let v = super::bridge::with_current_host(crate::audio_api::listener_volume)?;
    value_to_py(api, &Value::Num(v))
}

fn listener_set_impl(api: &PyApi, args: *mut PyObject) -> Result<*mut PyObject, String> {
    let n = unsafe { (api.PyTuple_Size)(args) };
    if n != 1 {
        return Err("AudioListener.volume 赋值需要一个 0..1 数字".into());
    }
    let item = unsafe { (api.PyTuple_GetItem)(args, 0) };
    let value = py_to_value(api, item)?;
    let v = match value {
        Value::Num(n) => n,
        Value::Bool(b) => b as i64 as f64,
        _ => return Err("AudioListener.volume 必须是数字".into()),
    };
    // 钳制由 audio_api 统一做（0..1），脚本层不重复实现。
    super::bridge::with_current_host(|host| {
        crate::audio_api::set_listener_volume(host, v)
    })?;
    Ok(none_new(api))
}

/// `Py_None` 是借用的单例指针；C 函数返回值需要新引用，必须先 incref。
fn none_new(api: &PyApi) -> *mut PyObject {
    let none = api.Py_None;
    unsafe { (api.Py_IncRef)(none) };
    none
}

fn audio_stats_impl(api: &PyApi, _args: *mut PyObject) -> Result<*mut PyObject, String> {
    let stats = super::bridge::with_current_host(crate::audio_api::stats)?;
    value_to_py(api, &stats)
}

// ───────────────────────── unsafe extern "C" 入口（panic 隔离）─────────────────────────

macro_rules! define_bridge {
    ($name:ident, $impl:ident) => {
        unsafe extern "C" fn $name(
            _self: *mut PyObject,
            args: *mut PyObject,
        ) -> *mut PyObject {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(api) = super::ffi::init_api() else {
                    return std::ptr::null_mut();
                };
                match $impl(api, args) {
                    Ok(obj) => obj,
                    Err(msg) => {
                        super::bridge::set_runtime_error(api, &msg);
                        std::ptr::null_mut()
                    }
                }
            }));
            match outcome {
                Ok(obj) => obj,
                Err(_) => {
                    if let Some(api) = super::ffi::init_api() {
                        super::bridge::set_runtime_error(
                            api,
                            "Python 组件桥接发生 Rust panic（已隔离，未穿透引擎）",
                        );
                    }
                    std::ptr::null_mut()
                }
            }
        }
    };
}

define_bridge!(becf_component, component_impl);
define_bridge!(becf_audio, audio_impl);
define_bridge!(becf_gravity_get, gravity_get_impl);
define_bridge!(becf_gravity_set, gravity_set_impl);
define_bridge!(becf_listener_get, listener_get_impl);
define_bridge!(becf_listener_set, listener_set_impl);
define_bridge!(becf_audio_stats, audio_stats_impl);

// ───────────────────────── 方法表 + 注入 ─────────────────────────

static METHODS: [PyMethodDef; 8] = [
    PyMethodDef {
        ml_name: b"_becf_component\0".as_ptr() as *const c_char,
        ml_meth: Some(becf_component),
        ml_flags: METH_VARARGS,
        ml_doc: b"internal: Entity method dispatch -> component_api\0".as_ptr() as *const c_char,
    },
    PyMethodDef {
        ml_name: b"_becf_audio\0".as_ptr() as *const c_char,
        ml_meth: Some(becf_audio),
        ml_flags: METH_VARARGS,
        ml_doc: b"internal: audio method dispatch -> audio_api\0".as_ptr() as *const c_char,
    },
    PyMethodDef {
        ml_name: b"_becf_gravity_get\0".as_ptr() as *const c_char,
        ml_meth: Some(becf_gravity_get),
        ml_flags: METH_VARARGS,
        ml_doc: b"internal: Physics.gravity getter\0".as_ptr() as *const c_char,
    },
    PyMethodDef {
        ml_name: b"_becf_gravity_set\0".as_ptr() as *const c_char,
        ml_meth: Some(becf_gravity_set),
        ml_flags: METH_VARARGS,
        ml_doc: b"internal: Physics.gravity setter\0".as_ptr() as *const c_char,
    },
    PyMethodDef {
        ml_name: b"_becf_listener_get\0".as_ptr() as *const c_char,
        ml_meth: Some(becf_listener_get),
        ml_flags: METH_VARARGS,
        ml_doc: b"internal: AudioListener.volume getter\0".as_ptr() as *const c_char,
    },
    PyMethodDef {
        ml_name: b"_becf_listener_set\0".as_ptr() as *const c_char,
        ml_meth: Some(becf_listener_set),
        ml_flags: METH_VARARGS,
        ml_doc: b"internal: AudioListener.volume setter\0".as_ptr() as *const c_char,
    },
    PyMethodDef {
        ml_name: b"_becf_audio_stats\0".as_ptr() as *const c_char,
        ml_meth: Some(becf_audio_stats),
        ml_flags: METH_VARARGS,
        ml_doc: b"internal: audio stats\0".as_ptr() as *const c_char,
    },
    PyMethodDef {
        ml_name: std::ptr::null(),
        ml_meth: None,
        ml_flags: 0,
        ml_doc: std::ptr::null(),
    },
];

/// 把 C 桥函数注册进 globals，然后执行 prelude 定义 `Entity`/`Physics`/
/// `AudioListener`/`audio_stats`。任何一步失败都返回人话错误（调用方负责
/// 释放 globals 并转成 BackendError）。
pub(crate) fn inject(api: &PyApi, globals: *mut PyObject) -> Result<(), String> {
    for (i, def) in METHODS.iter().enumerate() {
        if def.ml_name.is_null() {
            break;
        }
        let func = unsafe {
            (api.PyCFunction_NewEx)(
                &raw const METHODS[i] as *const PyMethodDef as *mut PyMethodDef,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if func.is_null() {
            // 注册失败通常意味着解释器状态异常；清掉错误继续会让脚本拿到
            // NameError，不如直接把真实错误带回去。
            return Err(format!(
                "注册组件桥函数 {} 失败：{}",
                unsafe { std::ffi::CStr::from_ptr(def.ml_name) }.to_string_lossy(),
                super::error::fetch(api)
                    .map(|e| e.display())
                    .unwrap_or_else(|| "未知错误".into())
            ));
        }
        let rc = unsafe { (api.PyDict_SetItemString)(globals, def.ml_name, func) };
        unsafe { (api.Py_DecRef)(func) };
        if rc != 0 {
            let msg = super::error::fetch(api)
                .map(|e| e.display())
                .unwrap_or_else(|| "PyDict_SetItemString 失败".into());
            return Err(msg);
        }
    }

    exec_prelude(api, globals)
}

fn exec_prelude(api: &PyApi, globals: *mut PyObject) -> Result<(), String> {
    let src = CString::new(COMPONENT_PRELUDE).map_err(|e| format!("prelude 含 NUL 字节: {e}"))?;
    let file = b"<becf-component-prelude>\0".as_ptr() as *const c_char;
    let mut flags = PyCompilerFlags::zero();
    let code = unsafe {
        (api.Py_CompileStringExFlags)(
            src.as_ptr(),
            file,
            PY_FILE_INPUT,
            &mut flags,
            2,
        )
    };
    if code.is_null() {
        return Err(format!(
            "组件前置层编译失败：{}",
            super::error::fetch(api)
                .map(|e| e.display())
                .unwrap_or_else(|| "未知错误".into())
        ));
    }
    let result = unsafe { (api.PyEval_EvalCode)(code, globals, globals) };
    unsafe { (api.Py_DecRef)(code) };
    if result.is_null() {
        return Err(format!(
            "组件前置层执行失败：{}",
            super::error::fetch(api)
                .map(|e| e.display())
                .unwrap_or_else(|| "未知错误".into())
        ));
    }
    unsafe { (api.Py_DecRef)(result) };
    Ok(())
}
