//! `_pyflow_native` 内建模块：把 pyflow.draw / pyflow.node 的调用转到宿主 vtable。
//!
//! 该模块只提供 2D 能力。3D 节点在 Python 层先拒绝；这里也不会注册任何
//! 3D 宿主函数。

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;

use crate::HOST_VTABLE;

#[cfg(not(windows))]
use crate::LocalFree;

const PY_API_VERSION: c_int = 1013;
const HOST_ABI_VERSION: u32 = 1;

#[repr(C)]
struct PyObject {
    _unused: [u8; 0],
}

#[repr(C)]
struct PyObjectHead {
    ob_refcnt: isize,
    ob_type: *mut c_void,
}

#[repr(C)]
struct PyModuleDef_Base {
    ob_base: PyObjectHead,
    m_init: *mut c_void,
    m_index: isize,
    m_copy: *mut c_void,
}

#[repr(C)]
struct PyMethodDef {
    ml_name: *const c_char,
    ml_meth: Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject>,
    ml_flags: c_int,
    ml_doc: *const c_char,
}

#[repr(C)]
struct PyModuleDef {
    m_base: PyModuleDef_Base,
    m_name: *const c_char,
    m_doc: *const c_char,
    m_size: isize,
    m_methods: *mut PyMethodDef,
    m_slots: *mut c_void,
    m_reload: *mut c_void,
    m_traverse: *mut c_void,
    m_clear: *mut c_void,
    m_free: *mut c_void,
}

type LogFn = unsafe extern "C" fn(level: c_int, message: *const c_char) -> c_int;
type RectFn =
    unsafe extern "C" fn(x: f64, y: f64, width: f64, height: f64, color: u32) -> c_int;
type TextFn = unsafe extern "C" fn(
    x: f64,
    y: f64,
    text: *const c_char,
    size: f64,
    color: u32,
) -> c_int;
type SpriteFn = unsafe extern "C" fn(
    sprite_id: *const c_char,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    rotation: f64,
    alpha: f64,
) -> c_int;
type TextureFn =
    unsafe extern "C" fn(texture_id: *const c_char, path: *const c_char) -> c_int;
type HudCreateFn = unsafe extern "C" fn(
    hud_id: *const c_char,
    kind: *const c_char,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> c_int;
type IdTextFn =
    unsafe extern "C" fn(id: *const c_char, text: *const c_char) -> c_int;
type IdBoolFn = unsafe extern "C" fn(id: *const c_char, visible: c_int) -> c_int;
type NodeCreateFn = unsafe extern "C" fn(
    node_id: *const c_char,
    kind: *const c_char,
    x: f64,
    y: f64,
) -> c_int;
type IdFn = unsafe extern "C" fn(id: *const c_char) -> c_int;
type IdXYFn = unsafe extern "C" fn(id: *const c_char, x: f64, y: f64) -> c_int;
type IdLayerFn = unsafe extern "C" fn(id: *const c_char, layer: c_int) -> c_int;
type EmitEventFn =
    unsafe extern "C" fn(name: *const c_char, payload_json: *const c_char) -> c_int;
type HostCallFn = unsafe extern "C" fn(
    name: *const c_char,
    args_json: *const c_char,
    out_json: *mut *mut c_char,
) -> c_int;

/// 宿主注册的稳定 2D vtable。字段顺序就是 ABI，只能在末尾追加。
#[repr(C)]
pub struct PyFlowHostVTable {
    pub abi_version: u32,
    pub size: u32,
    pub log: Option<LogFn>,
    pub rect: Option<RectFn>,
    pub text: Option<TextFn>,
    pub sprite: Option<SpriteFn>,
    pub texture: Option<TextureFn>,
    pub hud_create: Option<HudCreateFn>,
    pub hud_set_text: Option<IdTextFn>,
    pub hud_set_visible: Option<IdBoolFn>,
    pub node_create: Option<NodeCreateFn>,
    pub node_destroy: Option<IdFn>,
    pub node_set_visible: Option<IdBoolFn>,
    pub node_set_position: Option<IdXYFn>,
    pub node_set_layer: Option<IdLayerFn>,
    pub emit_event: Option<EmitEventFn>,
    pub host_call: Option<HostCallFn>,
}

extern "C" {
    static mut PyExc_RuntimeError: *mut PyObject;
    fn PyErr_SetString(exception: *mut PyObject, message: *const c_char);
    fn PyErr_Occurred() -> *mut PyObject;
    fn PyTuple_GetItem(args: *mut PyObject, index: isize) -> *mut PyObject;
    fn PyFloat_AsDouble(obj: *mut PyObject) -> f64;
    fn PyLong_AsUnsignedLong(obj: *mut PyObject) -> u32;
    fn PyLong_AsLong(obj: *mut PyObject) -> c_int;
    fn PyObject_IsTrue(obj: *mut PyObject) -> c_int;
    fn PyUnicode_AsUTF8(obj: *mut PyObject) -> *const c_char;
    fn PyLong_FromLong(value: c_int) -> *mut PyObject;
    fn PyUnicode_FromString(value: *const c_char) -> *mut PyObject;
    fn PyModule_Create2(def: *mut PyModuleDef, api_version: c_int) -> *mut PyObject;
    #[cfg(windows)]
    fn LocalFree(ptr: *mut c_void) -> *mut c_void;
}

unsafe fn type_error(message: &str) -> *mut PyObject {
    let c = CString::new(message).unwrap_or_else(|_| c"pyflow: invalid NUL".to_owned());
    PyErr_SetString(PyExc_RuntimeError, c.as_ptr());
    ptr::null_mut()
}

unsafe fn host_error(message: &str) -> *mut PyObject {
    let c = CString::new(message).unwrap_or_else(|_| c"pyflow: invalid NUL".to_owned());
    PyErr_SetString(PyExc_RuntimeError, c.as_ptr());
    ptr::null_mut()
}

unsafe fn success() -> *mut PyObject {
    PyLong_FromLong(0)
}

unsafe fn arg_f64(args: *mut PyObject, index: isize) -> Result<f64, ()> {
    let obj = PyTuple_GetItem(args, index);
    if obj.is_null() {
        PyErr_SetString(
            PyExc_RuntimeError,
            c"pyflow: 缺少数值参数".as_ptr(),
        );
        return Err(());
    }
    let value = PyFloat_AsDouble(obj);
    if value == -1.0 && !PyErr_Occurred().is_null() {
        return Err(());
    }
    Ok(value)
}

unsafe fn arg_u32(args: *mut PyObject, index: isize) -> Result<u32, ()> {
    let obj = PyTuple_GetItem(args, index);
    if obj.is_null() {
        PyErr_SetString(PyExc_RuntimeError, c"pyflow: 缺少颜色参数".as_ptr());
        return Err(());
    }
    let value = PyLong_AsUnsignedLong(obj);
    if value == u32::MAX && !PyErr_Occurred().is_null() {
        return Err(());
    }
    Ok(value)
}

unsafe fn arg_i32(args: *mut PyObject, index: isize) -> Result<c_int, ()> {
    let obj = PyTuple_GetItem(args, index);
    if obj.is_null() {
        PyErr_SetString(PyExc_RuntimeError, c"pyflow: 缺少整数参数".as_ptr());
        return Err(());
    }
    let value = PyLong_AsLong(obj);
    if value == -1 && !PyErr_Occurred().is_null() {
        return Err(());
    }
    Ok(value)
}

unsafe fn arg_bool(args: *mut PyObject, index: isize) -> Result<c_int, ()> {
    let obj = PyTuple_GetItem(args, index);
    if obj.is_null() {
        PyErr_SetString(PyExc_RuntimeError, c"pyflow: 缺少布尔参数".as_ptr());
        return Err(());
    }
    Ok(PyObject_IsTrue(obj))
}

unsafe fn arg_str<'a>(args: *mut PyObject, index: isize) -> Result<&'a str, ()> {
    let obj = PyTuple_GetItem(args, index);
    if obj.is_null() {
        PyErr_SetString(PyExc_RuntimeError, c"pyflow: 缺少字符串参数".as_ptr());
        return Err(());
    }
    let raw = PyUnicode_AsUTF8(obj);
    if raw.is_null() {
        return Err(());
    }
    Ok(CStr::from_ptr(raw).to_str().map_err(|_| ())?)
}

unsafe fn c_str(value: &str) -> Result<CString, *mut PyObject> {
    CString::new(value).map_err(|_| type_error("pyflow: 字符串含 NUL"))
}

unsafe fn vtable() -> Option<&'static PyFlowHostVTable> {
    let p = HOST_VTABLE as *const PyFlowHostVTable;
    if p.is_null() {
        None
    } else {
        Some(&*p)
    }
}

unsafe fn call_host<F>(_missing: &str, call: F) -> *mut PyObject
where
    F: FnOnce(&PyFlowHostVTable) -> c_int,
{
    let Some(vt) = vtable() else {
        return host_error("pyflow 宿主尚未注册：pyflow_register_host 未调用");
    };
    let rc = call(vt);
    if rc != 0 {
        return host_error("pyflow 宿主 2D 调用失败");
    }
    success()
}

pub extern "C" fn pyflow_native_log(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let Ok(message) = arg_str(args, 0) else {
            return ptr::null_mut();
        };
        let Ok(c_message) = c_str(message) else {
            return ptr::null_mut();
        };
        call_host("log", |vt| {
            vt.log.map_or(-1, |f| f(0, c_message.as_ptr()))
        })
    }
}

pub extern "C" fn pyflow_native_draw_rect(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(x), Ok(y), Ok(w), Ok(h), Ok(color)) = (
            arg_f64(args, 0),
            arg_f64(args, 1),
            arg_f64(args, 2),
            arg_f64(args, 3),
            arg_u32(args, 4),
        ) else {
            return ptr::null_mut();
        };
        call_host("rect", |vt| {
            vt.rect.map_or(-1, |f| f(x, y, w, h, color))
        })
    }
}

pub extern "C" fn pyflow_native_draw_text(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(x), Ok(y), Ok(text), Ok(size), Ok(color)) = (
            arg_f64(args, 0),
            arg_f64(args, 1),
            arg_str(args, 2),
            arg_f64(args, 3),
            arg_u32(args, 4),
        ) else {
            return ptr::null_mut();
        };
        let Ok(c_text) = c_str(text) else {
            return ptr::null_mut();
        };
        call_host("text", |vt| {
            vt.text
                .map_or(-1, |f| f(x, y, c_text.as_ptr(), size, color))
        })
    }
}

pub extern "C" fn pyflow_native_draw_sprite(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(id), Ok(x), Ok(y), Ok(w), Ok(h), Ok(rot), Ok(alpha)) = (
            arg_str(args, 0),
            arg_f64(args, 1),
            arg_f64(args, 2),
            arg_f64(args, 3),
            arg_f64(args, 4),
            arg_f64(args, 5),
            arg_f64(args, 6),
        ) else {
            return ptr::null_mut();
        };
        let Ok(c_id) = c_str(id) else {
            return ptr::null_mut();
        };
        call_host("sprite", |vt| {
            vt.sprite.map_or(-1, |f| {
                f(c_id.as_ptr(), x, y, w, h, rot, alpha)
            })
        })
    }
}

pub extern "C" fn pyflow_native_load_texture(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(id), Ok(path)) = (arg_str(args, 0), arg_str(args, 1)) else {
            return ptr::null_mut();
        };
        let (Ok(c_id), Ok(c_path)) = (c_str(id), c_str(path)) else {
            return ptr::null_mut();
        };
        call_host("texture", |vt| {
            vt.texture
                .map_or(-1, |f| f(c_id.as_ptr(), c_path.as_ptr()))
        })
    }
}

pub extern "C" fn pyflow_native_hud_create(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(id), Ok(kind), Ok(x), Ok(y), Ok(w), Ok(h)) = (
            arg_str(args, 0),
            arg_str(args, 1),
            arg_f64(args, 2),
            arg_f64(args, 3),
            arg_f64(args, 4),
            arg_f64(args, 5),
        ) else {
            return ptr::null_mut();
        };
        let (Ok(c_id), Ok(c_kind)) = (c_str(id), c_str(kind)) else {
            return ptr::null_mut();
        };
        call_host("hud_create", |vt| {
            vt.hud_create.map_or(-1, |f| {
                f(c_id.as_ptr(), c_kind.as_ptr(), x, y, w, h)
            })
        })
    }
}

pub extern "C" fn pyflow_native_hud_set_text(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(id), Ok(text)) = (arg_str(args, 0), arg_str(args, 1)) else {
            return ptr::null_mut();
        };
        let (Ok(c_id), Ok(c_text)) = (c_str(id), c_str(text)) else {
            return ptr::null_mut();
        };
        call_host("hud_set_text", |vt| {
            vt.hud_set_text
                .map_or(-1, |f| f(c_id.as_ptr(), c_text.as_ptr()))
        })
    }
}

pub extern "C" fn pyflow_native_hud_set_visible(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(id), Ok(visible)) = (arg_str(args, 0), arg_bool(args, 1)) else {
            return ptr::null_mut();
        };
        let Ok(c_id) = c_str(id) else {
            return ptr::null_mut();
        };
        call_host("hud_set_visible", |vt| {
            vt.hud_set_visible
                .map_or(-1, |f| f(c_id.as_ptr(), visible))
        })
    }
}

pub extern "C" fn pyflow_native_node_create(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(id), Ok(kind), Ok(x), Ok(y)) = (
            arg_str(args, 0),
            arg_str(args, 1),
            arg_f64(args, 2),
            arg_f64(args, 3),
        ) else {
            return ptr::null_mut();
        };
        let (Ok(c_id), Ok(c_kind)) = (c_str(id), c_str(kind)) else {
            return ptr::null_mut();
        };
        call_host("node_create", |vt| {
            vt.node_create
                .map_or(-1, |f| f(c_id.as_ptr(), c_kind.as_ptr(), x, y))
        })
    }
}

pub extern "C" fn pyflow_native_node_destroy(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let Ok(id) = arg_str(args, 0) else {
            return ptr::null_mut();
        };
        let Ok(c_id) = c_str(id) else {
            return ptr::null_mut();
        };
        call_host("node_destroy", |vt| {
            vt.node_destroy.map_or(-1, |f| f(c_id.as_ptr()))
        })
    }
}

pub extern "C" fn pyflow_native_node_set_visible(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(id), Ok(visible)) = (arg_str(args, 0), arg_bool(args, 1)) else {
            return ptr::null_mut();
        };
        let Ok(c_id) = c_str(id) else {
            return ptr::null_mut();
        };
        call_host("node_set_visible", |vt| {
            vt.node_set_visible
                .map_or(-1, |f| f(c_id.as_ptr(), visible))
        })
    }
}

pub extern "C" fn pyflow_native_node_set_position(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(id), Ok(x), Ok(y)) =
            (arg_str(args, 0), arg_f64(args, 1), arg_f64(args, 2))
        else {
            return ptr::null_mut();
        };
        let Ok(c_id) = c_str(id) else {
            return ptr::null_mut();
        };
        call_host("node_set_position", |vt| {
            vt.node_set_position
                .map_or(-1, |f| f(c_id.as_ptr(), x, y))
        })
    }
}

pub extern "C" fn pyflow_native_node_set_layer(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(id), Ok(layer)) = (arg_str(args, 0), arg_i32(args, 1)) else {
            return ptr::null_mut();
        };
        let Ok(c_id) = c_str(id) else {
            return ptr::null_mut();
        };
        call_host("node_set_layer", |vt| {
            vt.node_set_layer
                .map_or(-1, |f| f(c_id.as_ptr(), layer))
        })
    }
}

pub extern "C" fn pyflow_native_host_call(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(name), Ok(payload)) = (arg_str(args, 0), arg_str(args, 1)) else {
            return ptr::null_mut();
        };
        let (Ok(c_name), Ok(c_payload)) = (c_str(name), c_str(payload)) else {
            return ptr::null_mut();
        };
        let mut out_json = ptr::null_mut();
        let rc = match vtable() {
            Some(vt) => match vt.host_call {
                Some(f) => f(c_name.as_ptr(), c_payload.as_ptr(), &mut out_json),
                None => -1,
            },
            None => -1,
        };
        if rc != 0 {
            let message = if !out_json.is_null() {
                let text = CStr::from_ptr(out_json).to_string_lossy().into_owned();
                LocalFree(out_json as *mut c_void);
                text
            } else {
                "宿主 host_call 失败".to_string()
            };
            return host_error(&message);
        }
        let text = if out_json.is_null() {
            "null".to_string()
        } else {
            let text = CStr::from_ptr(out_json).to_string_lossy().into_owned();
            LocalFree(out_json as *mut c_void);
            text
        };
        let c_text = CString::new(text).unwrap_or_else(|_| c"null".to_owned());
        PyUnicode_FromString(c_text.as_ptr())
    }
}

pub extern "C" fn pyflow_native_emit(
    _self: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    unsafe {
        let (Ok(name), Ok(payload)) = (arg_str(args, 0), arg_str(args, 1)) else {
            return ptr::null_mut();
        };
        let (Ok(c_name), Ok(c_payload)) = (c_str(name), c_str(payload)) else {
            return ptr::null_mut();
        };
        call_host("emit_event", |vt| {
            vt.emit_event
                .map_or(-1, |f| f(c_name.as_ptr(), c_payload.as_ptr()))
        })
    }
}

macro_rules! method {
    ($name:literal, $func:ident) => {
        PyMethodDef {
            ml_name: concat!($name, "\0").as_ptr() as *const c_char,
            ml_meth: Some($func),
            ml_flags: 1, // METH_VARARGS
            ml_doc: ptr::null(),
        }
    };
}

static mut METHODS: [PyMethodDef; 16] = [
    method!("log", pyflow_native_log),
    method!("draw_rect", pyflow_native_draw_rect),
    method!("draw_text", pyflow_native_draw_text),
    method!("draw_sprite", pyflow_native_draw_sprite),
    method!("load_texture", pyflow_native_load_texture),
    method!("hud_create", pyflow_native_hud_create),
    method!("hud_set_text", pyflow_native_hud_set_text),
    method!("hud_set_visible", pyflow_native_hud_set_visible),
    method!("node_create", pyflow_native_node_create),
    method!("node_destroy", pyflow_native_node_destroy),
    method!("node_set_visible", pyflow_native_node_set_visible),
    method!("node_set_position", pyflow_native_node_set_position),
    method!("node_set_layer", pyflow_native_node_set_layer),
    method!("emit", pyflow_native_emit),
    method!("host_call", pyflow_native_host_call),
    PyMethodDef {
        ml_name: ptr::null(),
        ml_meth: None,
        ml_flags: 0,
        ml_doc: ptr::null(),
    },
];

static mut MODULE_DEF: PyModuleDef = PyModuleDef {
    m_base: PyModuleDef_Base {
        ob_base: PyObjectHead {
            ob_refcnt: 1,
            ob_type: ptr::null_mut(),
        },
        m_init: ptr::null_mut(),
        m_index: 0,
        m_copy: ptr::null_mut(),
    },
    m_name: c"_pyflow_native".as_ptr(),
    m_doc: c"pyflow 2D host bridge".as_ptr(),
    m_size: -1,
    m_methods: unsafe { METHODS.as_mut_ptr() },
    m_slots: ptr::null_mut(),
    m_reload: ptr::null_mut(),
    m_traverse: ptr::null_mut(),
    m_clear: ptr::null_mut(),
    m_free: ptr::null_mut(),
};

/// 由 PyImport_AppendInittab 登记；Python 导入 `_pyflow_native` 时调用。
pub extern "C" fn PyInit__pyflow_native() -> *mut c_void {
    unsafe { PyModule_Create2(&mut MODULE_DEF, PY_API_VERSION) as *mut c_void }
}

pub fn register_host(vtable: *const c_void) -> c_int {
    if vtable.is_null() {
        return -1;
    }
    unsafe {
        let candidate = &*(vtable as *const PyFlowHostVTable);
        if candidate.abi_version != HOST_ABI_VERSION
            || candidate.size < std::mem::size_of::<PyFlowHostVTable>() as u32
        {
            return -1;
        }
        HOST_VTABLE = vtable;
    }
    0
}
