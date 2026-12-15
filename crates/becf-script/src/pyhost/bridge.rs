//! `becf` Python 模块：把 2D 宿主调用转发到 Rust [`Host`]。
//!
//! 边界：参数/返回只走 POD（None/bool/num/str/list/dict）或 JSON 文本，
//! 不跨边界传 Rust 结构。三维宿主函数在**运行期**再次拦截（编译期静态检查之外的第二道闸）。
//!
//! 线程模型：GIL 单线程；`call_event`/embed 执行期间把 `&mut dyn Host`
//! 擦除为裸指针放进线程局部，调用结束立即清空（与 Lua 桥同法）。

use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_int, CString};

use super::convert::{py_to_value, value_to_py};
use super::ffi::{py_str_new, py_str_to_rust, PyApi, PyObject, METH_VARARGS};
use crate::vm::{Host, Value};

thread_local! {
    /// 当前事件/内嵌调用的宿主指针（仅执行期间有效）。
    static HOST: RefCell<Option<*mut (dyn Host + 'static)>> = const { RefCell::new(None) };
    /// 运行期命中的三维函数名（供错误映射为 Dim3Call / EmbedError::Dim3Rejected）。
    static DIM3_NAME: Cell<Option<String>> = const { Cell::new(None) };
}

pub(crate) fn set_host(ptr: *mut (dyn Host + 'static)) {
    HOST.with(|c| *c.borrow_mut() = Some(ptr));
}

pub(crate) fn clear_host() {
    HOST.with(|c| *c.borrow_mut() = None);
}

pub(crate) fn clear_dim3() {
    DIM3_NAME.with(|c| c.set(None));
}

pub(crate) fn take_dim3_name() -> Option<String> {
    DIM3_NAME.with(|c| c.take())
}

/// embed 调用包裹：VM（F 线）在 `eval/exec` 前后调用，把当前 Host 接进线程局部。
pub fn with_embed_host<R>(host: &mut dyn Host, f: impl FnOnce() -> R) -> R {
    let erased: *mut (dyn Host + 'static) =
        unsafe { std::mem::transmute::<*mut dyn Host, *mut (dyn Host + 'static)>(host as *mut dyn Host) };
    set_host(erased);
    let r = f();
    clear_host();
    r
}

/// 三维宿主判定：复用后端权威清单与节点判定（`backend.rs`）。
pub(crate) fn is_dim3_name(name: &str) -> bool {
    crate::backend::DIM3_HOST_FNS.contains(&name) || crate::backend::is_3d_node_kind(name)
}

fn value_text(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        Value::Num(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Nil => "None".to_string(),
        other => format!("{other:?}"),
    }
}

/// 把一次宿主调用分派到当前 Host；无 Host 时 print/log 退到 stdout，其余明确报错。
fn invoke_host(name: &str, args: &[Value]) -> Result<Value, String> {
    let ptr = HOST.with(|c| *c.borrow());
    if let Some(ptr) = ptr {
        let host = unsafe { &mut *ptr };
        return Ok(host.call(name, args));
    }
    if matches!(name, "print" | "log") {
        let line = args.iter().map(value_text).collect::<Vec<_>>().join(" ");
        println!("[python] {line}");
        return Ok(Value::Nil);
    }
    Err(format!(
        "宿主函数 {name} 未绑定：当前 Python 执行没有活动的 Host（事件/内嵌调用接线缺失）"
    ))
}

/// 在当前事件/内嵌调用绑定的 Host 上执行一段统一语义（组件/音频桥共用）。
///
/// 为什么不直接复用 [`invoke_host`]：组件/音频需要先经过
/// [`crate::component_api::dispatch`] / [`crate::audio_api::dispatch_audio`]
/// 做参数默认值、字段归一与 `0/-1 → Err` 转换；这里只负责拿到 `&mut dyn Host`。
/// 无活动 Host 时明确报错，绝不静默返回 nil。
pub(crate) fn with_current_host<R>(
    f: impl FnOnce(&mut dyn Host) -> R,
) -> Result<R, String> {
    let ptr = HOST.with(|c| *c.borrow());
    let Some(ptr) = ptr else {
        return Err(
            "组件/音频调用未绑定 Host：当前 Python 执行没有活动的 Host（事件/内嵌接线缺失）"
                .to_string(),
        );
    };
    let host = unsafe { &mut *ptr };
    Ok(f(host))
}

pub(crate) fn set_runtime_error(api: &PyApi, msg: &str) {
    let cmsg = CString::new(msg).unwrap_or_else(|_| CString::new("Python error").unwrap());
    unsafe { (api.PyErr_SetString)(api.PyExc_RuntimeError, cmsg.as_ptr()) };
}

/// 从参数元组取第 idx 项并转成 Rust 字符串。
pub(crate) fn arg_name(api: &PyApi, args: *mut PyObject, idx: isize) -> Result<String, String> {
    let item = unsafe { (api.PyTuple_GetItem)(args, idx) };
    if item.is_null() {
        return Err("参数元组越界".into());
    }
    py_str_to_rust(api, item).ok_or_else(|| "宿主函数名必须是字符串".to_string())
}

/// `becf.call(name, *args)`：POD 入参、POD 返回。
unsafe extern "C" fn becf_call(_self: *mut PyObject, args: *mut PyObject) -> *mut PyObject {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call_impl(args)));
    match outcome {
        Ok(obj) => obj,
        Err(_) => {
            if let Some(api) = super::ffi::init_api() {
                set_runtime_error(api, "Python 宿主桥接发生 Rust panic（已隔离，未穿透引擎）");
            }
            std::ptr::null_mut()
        }
    }
}

fn call_impl(args: *mut PyObject) -> *mut PyObject {
    let Some(api) = super::ffi::init_api() else {
        return std::ptr::null_mut();
    };
    let result = (|| -> Result<*mut PyObject, String> {
        let n = unsafe { (api.PyTuple_Size)(args) };
        if n < 1 {
            return Err("becf.call 需要宿主函数名".into());
        }
        let name = arg_name(api, args, 0)?;

        if is_dim3_name(&name) {
            DIM3_NAME.with(|c| c.set(Some(name.clone())));
            return Err(format!("Python 后端仅支持 2D，拒绝三维宿主函数: {name}"));
        }

        let mut vals = Vec::with_capacity((n.max(1) - 1) as usize);
        for i in 1..n {
            let item = unsafe { (api.PyTuple_GetItem)(args, i) };
            vals.push(
                py_to_value(api, item)
                    .map_err(|e| format!("第 {i} 个参数转换失败: {e}"))?,
            );
        }

        let out = invoke_host(&name, &vals)?;
        // 函数/闭包等不可跨语言值会在这里显式报错（不再静默转 None）。
        value_to_py(api, &out)
    })();

    match result {
        Ok(obj) => obj,
        Err(msg) => {
            set_runtime_error(api, &msg);
            std::ptr::null_mut()
        }
    }
}

/// `becf.json_call(name, args_json)`：JSON 文本入参、JSON 文本返回。
unsafe extern "C" fn becf_json_call(_self: *mut PyObject, args: *mut PyObject) -> *mut PyObject {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| json_call_impl(args)));
    match outcome {
        Ok(obj) => obj,
        Err(_) => {
            if let Some(api) = super::ffi::init_api() {
                set_runtime_error(api, "Python JSON 宿主桥接发生 Rust panic（已隔离）");
            }
            std::ptr::null_mut()
        }
    }
}

fn json_call_impl(args: *mut PyObject) -> *mut PyObject {
    let Some(api) = super::ffi::init_api() else {
        return std::ptr::null_mut();
    };
    let result = (|| -> Result<*mut PyObject, String> {
        let n = unsafe { (api.PyTuple_Size)(args) };
        if n < 2 {
            return Err("becf.json_call 需要 (name, args_json)".into());
        }
        let name = arg_name(api, args, 0)?;
        let json_text = arg_name(api, args, 1)?;

        if is_dim3_name(&name) {
            DIM3_NAME.with(|c| c.set(Some(name.clone())));
            return Err(format!("Python 后端仅支持 2D，拒绝三维宿主函数: {name}"));
        }

        let parsed = json_loads(api, &json_text)?;
        let value = match py_to_value(api, parsed) {
            Ok(v) => v,
            Err(e) => {
                unsafe { (api.Py_DecRef)(parsed) };
                return Err(e);
            }
        };
        unsafe { (api.Py_DecRef)(parsed) };

        let out = invoke_host(&name, &[value])?;
        let py_out = value_to_py(api, &out)?;
        let text = match json_dumps(api, py_out) {
            Ok(t) => t,
            Err(e) => {
                unsafe { (api.Py_DecRef)(py_out) };
                return Err(e);
            }
        };
        unsafe { (api.Py_DecRef)(py_out) };
        Ok(py_str_new(api, &text))
    })();

    match result {
        Ok(obj) => obj,
        Err(msg) => {
            set_runtime_error(api, &msg);
            std::ptr::null_mut()
        }
    }
}

/// `becf.log(*args)`：转发到 `print` 宿主（LogHost 可捕获）。
pub(crate) unsafe extern "C" fn becf_log(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(api) = super::ffi::init_api() else {
            return std::ptr::null_mut();
        };
        let n = (api.PyTuple_Size)(args);
        let mut vals = Vec::with_capacity(n.max(0) as usize);
        for i in 0..n {
            let item = (api.PyTuple_GetItem)(args, i);
            if let Ok(v) = py_to_value(api, item) {
                vals.push(v);
            }
        }
        let _ = invoke_host("print", &vals);
        let none = api.Py_None;
        (api.Py_IncRef)(none);
        none
    }));
    match outcome {
        Ok(o) => o,
        Err(_) => std::ptr::null_mut(),
    }
}

fn json_module(api: &PyApi) -> Option<*mut PyObject> {
    let name = CString::new("json").ok()?;
    let m = unsafe { (api.PyImport_ImportModule)(name.as_ptr()) };
    if m.is_null() {
        unsafe { (api.PyErr_Clear)() };
        return None;
    }
    Some(m)
}

fn json_loads(api: &PyApi, text: &str) -> Result<*mut PyObject, String> {
    let json = json_module(api).ok_or_else(|| "无法 import json".to_string())?;
    let loads = super::error::attr_obj(api, json, "loads");
    unsafe { (api.Py_DecRef)(json) };
    if loads.is_null() {
        return Err("json.loads 不可用".into());
    }
    let arg = py_str_new(api, text);
    let tuple = unsafe { (api.PyTuple_New)(1) };
    unsafe { (api.PyTuple_SetItem)(tuple, 0, arg) };
    let res = unsafe { (api.PyObject_CallObject)(loads, tuple) };
    unsafe {
        (api.Py_DecRef)(loads);
        (api.Py_DecRef)(tuple);
    }
    if res.is_null() {
        let info = super::error::fetch(api);
        return Err(info.map(|i| i.display()).unwrap_or_else(|| "json.loads 失败".into()));
    }
    Ok(res)
}

fn json_dumps(api: &PyApi, obj: *mut PyObject) -> Result<String, String> {
    let json = json_module(api).ok_or_else(|| "无法 import json".to_string())?;
    let dumps = super::error::attr_obj(api, json, "dumps");
    unsafe { (api.Py_DecRef)(json) };
    if dumps.is_null() {
        return Err("json.dumps 不可用".into());
    }
    let tuple = unsafe { (api.PyTuple_New)(1) };
    unsafe { (api.PyTuple_SetItem)(tuple, 0, obj) };
    let res = unsafe { (api.PyObject_CallObject)(dumps, tuple) };
    unsafe {
        (api.Py_DecRef)(dumps);
        (api.Py_DecRef)(tuple);
    }
    if res.is_null() {
        let info = super::error::fetch(api);
        return Err(info.map(|i| i.display()).unwrap_or_else(|| "json.dumps 失败".into()));
    }
    let s = py_str_to_rust(api, res).unwrap_or_default();
    unsafe { (api.Py_DecRef)(res) };
    Ok(s)
}

// ───────────────────────── 模块定义 ─────────────────────────

static METHODS: [super::ffi::PyMethodDef; 4] = [
    super::ffi::PyMethodDef {
        ml_name: b"call\0".as_ptr() as *const c_char,
        ml_meth: Some(becf_call),
        ml_flags: METH_VARARGS,
        ml_doc: b"call(name, *args) -> POD; forward to Rust Host (2D only)\0".as_ptr() as *const c_char,
    },
    super::ffi::PyMethodDef {
        ml_name: b"json_call\0".as_ptr() as *const c_char,
        ml_meth: Some(becf_json_call),
        ml_flags: METH_VARARGS,
        ml_doc: b"json_call(name, args_json) -> json_text\0".as_ptr() as *const c_char,

    },
    super::ffi::PyMethodDef {
        ml_name: b"log\0".as_ptr() as *const c_char,
        ml_meth: Some(becf_log),
        ml_flags: METH_VARARGS,
        ml_doc: b"log(*args) -> forward to print host\0".as_ptr() as *const c_char,
    },
    super::ffi::PyMethodDef {
        ml_name: std::ptr::null(),
        ml_meth: None,
        ml_flags: 0,
        ml_doc: std::ptr::null(),
    },
];

static mut MODULE_DEF: super::ffi::PyModuleDef = super::ffi::PyModuleDef {
    m_base: super::ffi::PyModuleDef_Base {
        ob_base: super::ffi::PyObjectHead {
            ob_refcnt: 1,
            ob_type: std::ptr::null_mut(),
        },
        m_init: std::ptr::null_mut(),
        m_index: 0,
        m_copy: std::ptr::null_mut(),
    },
    m_name: b"becf\0".as_ptr() as *const c_char,
    m_doc: b"BECF 2D host bridge (ui/net/config/update)\0".as_ptr() as *const c_char,
    m_size: -1,
    m_methods: METHODS.as_ptr() as *mut super::ffi::PyMethodDef,
    m_slots: std::ptr::null_mut(),
    m_reload: std::ptr::null_mut(),
    m_traverse: std::ptr::null_mut(),
    m_clear: std::ptr::null_mut(),
    m_free: std::ptr::null_mut(),
};

/// CPython 3.11 的 `PYTHON_API_VERSION`（见 Include/modsupport.h）。
const PYTHON_API_VERSION_311: c_int = 1013;

/// `PyInit_becf`：首次 `import becf` 时由导入机制经 inittab 调用（懒初始化）。
pub unsafe extern "C" fn becf_module_init() -> *mut PyObject {
    let Some(api) = super::ffi::init_api() else {
        return std::ptr::null_mut();
    };
    // 必须用 PyModule_Create2（宏 PyModule_Create 的导出实体）：
    // 它会 PyModuleDef_Init、校验 API 版本、建模块、挂 METHODS 并把 md_def 指回本定义。
    // 若改用 PyModule_New 建无 def 的裸模块，导入 fixup 阶段会报
    // "SystemError: error return without exception set"，随后 import becf 失败。
    // `&raw mut` 避免对 `static mut` 产生可变引用（Rust 2024 警告）；
    // 该 def 仅在 OnceLock 首次初始化时由 PyModuleDef_Init 改写一次。
    let module = (api.PyModule_Create2)(
        &raw mut MODULE_DEF,
        PYTHON_API_VERSION_311,
    );
    if module.is_null() {
        let info = crate::pyhost::error::fetch(api);
        eprintln!(
            "[becf-init] PyModule_Create2 failed: {}",
            info.map(|i| i.message).unwrap_or_else(|| "未知错误".into())
        );
        return std::ptr::null_mut();
    }
    module
}
