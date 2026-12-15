//! G18 pyflow 宿主接线：只加载同目录 `pyflow.dll` 的六个 C ABI。
//!
//! 不再加载 `python311.dll`，不回退 `runtime\python` / `third_party\python`。
//! 事件、参数和返回值全部通过 `pyflow_run_source` 的 JSON 协议承载；
//! 宿主回调通过 vtable 末尾追加字段接入，不新增第七个导出。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void, CStr, CString, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use becf_json::Json;

mod bridge;
mod component_bridge;
mod convert;
mod embed;
mod error;
mod ffi;
pub mod script;
mod timeout;

use ffi::GilGuard;

use crate::backend::{
    check_dim3_calls, BackendError, BackendInfo, Capabilities, CompiledScript, Dimension,
    Maturity, DIM3_HOST_FNS,
};
use crate::container::load_pybe;
use crate::embed::{EmbedError, EmbedErrorKind, EmbedEval, EmbedLang};
use crate::vm::{Host, Value};

const EXPECTED_VERSION: &str = "1.0.0 abi3.11-becf1";
const PY_FILE_INPUT: c_int = 257;
const PY_EVAL_INPUT: c_int = 258;
const LMEM_FIXED: u32 = 0;

type VersionFn = unsafe extern "C" fn() -> *const c_char;
type InitFn = unsafe extern "C" fn() -> c_int;
type RunSourceFn =
    unsafe extern "C" fn(*const c_char, *const c_char, c_int, *mut *mut c_char) -> c_int;
type RunPybeFn =
    unsafe extern "C" fn(*const c_char, usize, *mut *mut c_char) -> c_int;
type RegisterHostFn = unsafe extern "C" fn(*const PyFlowHostVTable) -> c_int;
type ShutdownFn = unsafe extern "C" fn();

type LogFn = unsafe extern "C" fn(c_int, *const c_char) -> c_int;
type RectFn = unsafe extern "C" fn(f64, f64, f64, f64, u32) -> c_int;
type TextFn =
    unsafe extern "C" fn(f64, f64, *const c_char, f64, u32) -> c_int;
type SpriteFn = unsafe extern "C" fn(
    *const c_char,
    f64,
    f64,
    f64,
    f64,
    f64,
    f64,
) -> c_int;
type TextureFn =
    unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;
type HudCreateFn =
    unsafe extern "C" fn(*const c_char, *const c_char, f64, f64, f64, f64) -> c_int;
type NodeCreateFn =
    unsafe extern "C" fn(*const c_char, *const c_char, f64, f64) -> c_int;
type IdFn = unsafe extern "C" fn(*const c_char) -> c_int;
type IdTextFn = unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;
type IdBoolFn = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
type IdXYFn = unsafe extern "C" fn(*const c_char, f64, f64) -> c_int;
type IdLayerFn = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
type EmitEventFn =
    unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;
type HostCallFn = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    *mut *mut c_char,
) -> c_int;

#[repr(C)]
struct PyFlowHostVTable {
    abi_version: u32,
    size: u32,
    log: Option<LogFn>,
    rect: Option<RectFn>,
    text: Option<TextFn>,
    sprite: Option<SpriteFn>,
    texture: Option<TextureFn>,
    hud_create: Option<HudCreateFn>,
    hud_set_text: Option<IdTextFn>,
    hud_set_visible: Option<IdBoolFn>,
    node_create: Option<NodeCreateFn>,
    node_destroy: Option<IdFn>,
    node_set_visible: Option<IdBoolFn>,
    node_set_position: Option<IdXYFn>,
    node_set_layer: Option<IdLayerFn>,
    emit_event: Option<EmitEventFn>,
    host_call: Option<HostCallFn>,
}

#[repr(C)]
struct PyFlowClient {
    _module: *mut c_void,
    version: VersionFn,
    init: InitFn,
    run_source: RunSourceFn,
    run_pybe: RunPybeFn,
    register_host: RegisterHostFn,
    shutdown: ShutdownFn,
}

unsafe impl Send for PyFlowClient {}
unsafe impl Sync for PyFlowClient {}

static CLIENT: OnceLock<Result<Arc<PyFlowClient>, String>> = OnceLock::new();
static EVENT_TIMEOUT_MS: AtomicU32 = AtomicU32::new(5000);

thread_local! {
    // 与旧 bridge 相同：仅在调用闭包期间保存，并用 transmute 擦除生命周期。
    static CURRENT_HOST: RefCell<Option<*mut (dyn Host + 'static)>> =
        const { RefCell::new(None) };
}

// ───────────────────────── Windows 加载 ─────────────────────────

extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetModuleFileNameW(module: *mut c_void, buf: *mut u16, size: u32) -> u32;
    fn LocalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn LocalFree(ptr: *mut c_void) -> *mut c_void;
}

fn wide(path: &Path) -> Vec<u16> {
    OsStr::encode_wide(path.as_os_str())
        .chain(std::iter::once(0))
        .collect()
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

fn mainstream_dir() -> Option<PathBuf> {
    unsafe {
        let name = wide(Path::new("mainstream.dll"));
        let module = GetModuleHandleW(name.as_ptr());
        if module.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let len = GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32);
        if len == 0 {
            return None;
        }
        let path = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
        path.parent().map(Path::to_path_buf)
    }
}

fn candidate_paths() -> Vec<PathBuf> {
    // BECF_PYFLOW_DLL 仅用于测试/诊断；正式包不设置该变量。
    // 默认合法查找顺序：<exe_dir>\pyflow.dll → <mainstream.dll_dir>\pyflow.dll。
    // 显式设置 BECF_PYFLOW_DLL 时它是测试/诊断覆盖项，必须作为唯一候选：
    // 否则“显式指向不存在文件”的负例仍会被测试目录里的真实 DLL 掩盖。
    if let Ok(env) = std::env::var("BECF_PYFLOW_DLL") {
        let env = env.trim();
        if !env.is_empty() {
            return vec![PathBuf::from(env)];
        }
    }

    let mut paths = Vec::new();
    if let Some(dir) = exe_dir() {
        paths.push(dir.join("pyflow.dll"));
    }
    if let Some(dir) = mainstream_dir() {
        paths.push(dir.join("pyflow.dll"));
    }
    paths
}

fn cstr_from_ptr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
    }
}

fn version_mismatch_error(actual: &str, path: &Path) -> String {
    format!(
        "[py] fatal: pyflow version mismatch actual={actual} expect={EXPECTED_VERSION} path={}",
        path.display()
    )
}

fn load_client() -> Result<Arc<PyFlowClient>, String> {
    let candidates = candidate_paths();
    let mut last_error = String::from("未找到 pyflow.dll");

    for path in &candidates {
        match load_from_path(path) {
            Ok(client) => return Ok(client),
            Err(error) => {
                // 文件存在但 ABI/初始化失败属于致命错误，不能继续尝试另一个目录，
                // 否则版本不匹配/缺符号会被后续候选掩盖。
                let fatal = error.contains("version mismatch")
                    || error.contains("缺少导出")
                    || error.contains("pyflow_init 失败")
                    || error.contains("register_host 失败");
                last_error = error.clone();
                if fatal {
                    return Err(error);
                }
            }
        }
    }

    Err(format!(
        "[Unsupported] pyflow.dll 加载失败：{last_error}；期望 ABI={EXPECTED_VERSION}"
    ))
}

fn load_from_path(path: &Path) -> Result<Arc<PyFlowClient>, String> {
    if !path.exists() {
        return Err(format!(
            "[Unsupported] pyflow.dll 不存在: {}；期望 ABI={EXPECTED_VERSION}",
            path.display()
        ));
    }

    let wide_path = wide(path);
    let module = unsafe { LoadLibraryExW(wide_path.as_ptr(), std::ptr::null_mut(), 0x8) };
    if module.is_null() {
        return Err(format!(
            "[Unsupported] LoadLibraryExW 失败: {} (Win32 error {})；期望 ABI={EXPECTED_VERSION}",
            path.display(),
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
        ));
    }

    let mut missing = Vec::new();
    let mut get = |name: &'static str| unsafe {
        let ptr = GetProcAddress(module, name.as_ptr());
        if ptr.is_null() {
            missing.push(name);
        }
        ptr
    };

    let version: VersionFn = unsafe { std::mem::transmute(get("pyflow_version\0")) };
    let init: InitFn = unsafe { std::mem::transmute(get("pyflow_init\0")) };
    let run_source: RunSourceFn = unsafe { std::mem::transmute(get("pyflow_run_source\0")) };
    let run_pybe: RunPybeFn = unsafe { std::mem::transmute(get("pyflow_run_pybe\0")) };
    let register_host: RegisterHostFn =
        unsafe { std::mem::transmute(get("pyflow_register_host\0")) };
    let shutdown: ShutdownFn = unsafe { std::mem::transmute(get("pyflow_shutdown\0")) };

    if !missing.is_empty() {
        return Err(format!(
            "[Unsupported] pyflow.dll 缺少导出 {}：{}；期望 ABI={EXPECTED_VERSION}",
            missing.join(", "),
            path.display()
        ));
    }

    let actual = unsafe { cstr_from_ptr(version()) };
    if actual != EXPECTED_VERSION {
        return Err(version_mismatch_error(&actual, path));
    }

    let client = Arc::new(PyFlowClient {
        _module: module,
        version,
        init,
        run_source,
        run_pybe,
        register_host,
        shutdown,
    });

    let init_rc = unsafe { (client.init)() };
    if init_rc != 0 {
        return Err(format!(
            "[Unsupported] pyflow_init 失败 rc={init_rc} path={}",
            path.display()
        ));
    }

    // DLL 会长期保存 vtable 指针；不能传栈上临时对象，否则 load_from_path 返回后
    // 栈帧回收，后续 Python 回调会访问悬空指针（STATUS_ACCESS_VIOLATION）。
    // 进程内只初始化一次，泄漏这份小表是有意的一次性分配。
    let vtable = Box::leak(Box::new(PyFlowHostVTable {
        abi_version: 1,
        size: std::mem::size_of::<PyFlowHostVTable>() as u32,
        log: Some(log_cb),
        rect: Some(rect_cb),
        text: Some(text_cb),
        sprite: Some(sprite_cb),
        texture: Some(texture_cb),
        hud_create: Some(hud_create_cb),
        hud_set_text: Some(id_text_cb),
        hud_set_visible: Some(id_bool_cb),
        node_create: Some(node_create_cb),
        node_destroy: Some(node_destroy_cb),
        node_set_visible: Some(node_set_visible_cb),
        node_set_position: Some(node_set_position_cb),
        node_set_layer: Some(node_set_layer_cb),
        emit_event: Some(emit_event_cb),
        host_call: Some(host_call_cb),
    }));
    let reg_rc = unsafe {
        (client.register_host)(vtable as *const PyFlowHostVTable)
    };
    if reg_rc != 0 {
        return Err(format!(
            "[Unsupported] pyflow_register_host 失败 rc={reg_rc} path={}",
            path.file_name().and_then(|s| s.to_str()).unwrap_or("pyflow.dll")
        ));
    }

    eprintln!(
        "[py] backend=pyflow path={} version={actual} init={init_rc} register_host={reg_rc}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("pyflow.dll")
    );
    Ok(client)
}

pub fn ensure() -> Result<Arc<PyFlowClient>, String> {
    CLIENT.get_or_init(load_client).clone()
}

pub fn runtime_status() -> Result<(), String> {
    ensure().map(|_| ())
}

/// `--dump-scripts` 启动期冒烟：真实执行 `1+2` 与冻结标准库导入。
/// 成功返回可直接写入诊断 JSON 的 `py-ok` 证据串。
pub fn smoke_check() -> Result<String, String> {
    ensure()?;
    let value = run_source("return 1 + 2", "<pyflow-smoke>", PY_FILE_INPUT, 5000)?;
    if value.trim() != "3" {
        return Err(format!("pyflow smoke 1+2 returned {value}"));
    }
    run_source(
        "import json, re, math, collections",
        "<pyflow-smoke-stdlib>",
        PY_FILE_INPUT,
        5000,
    )?;
    Ok("py-ok: 1+2=3; import json/re/math/collections".to_string())
}

/// 启动期版本不匹配时按用户要求打印并非零退出；普通库测试仍走 Err。
pub fn fatal_startup_check() -> ! {
    match ensure() {
        Ok(_) => std::process::exit(0),
        Err(e) => {
            eprintln!("[py] fatal: {e}");
            std::process::exit(1);
        }
    }
}

// ───────────────────────── JSON / Value 转换 ─────────────────────────

fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Nil => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Num(n) => Json::Num(*n),
        Value::Str(s) => Json::Str(s.clone()),
        Value::Arr(a) => Json::Arr(a.borrow().iter().map(value_to_json).collect()),
        Value::Map(m) => Json::Obj(
            m.borrow()
                .iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect(),
        ),
        // 函数/宿主函数不能跨语言；序列化为 null 会丢语义，因此由调用方先拒绝。
        Value::Func(_) | Value::HostFn(_) | Value::Builtin(_) => Json::Null,
    }
}

fn json_to_value(json: &Json) -> Result<Value, String> {
    Ok(match json {
        Json::Null => Value::Nil,
        Json::Bool(b) => Value::Bool(*b),
        Json::Num(n) => Value::Num(*n),
        Json::Str(s) => Value::Str(s.clone()),
        Json::Arr(items) => Value::Arr(Rc::new(std::cell::RefCell::new(
            items.iter().map(json_to_value).collect::<Result<Vec<_>, _>>()?,
        ))),
        Json::Obj(items) => {
            let mut map = HashMap::new();
            for (k, v) in items {
                map.insert(k.clone(), json_to_value(v)?);
            }
            Value::Map(Rc::new(std::cell::RefCell::new(map)))
        }
    })
}

fn parse_json(text: &str) -> Result<Json, String> {
    becf_json::parse(text).map_err(|e| format!("JSON 解析失败: {e}"))
}

fn alloc_c_string(text: &str) -> *mut c_char {
    let bytes = text.as_bytes();
    let ptr = unsafe { LocalAlloc(LMEM_FIXED, bytes.len() + 1) } as *mut u8;
    if ptr.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        *ptr.add(bytes.len()) = 0;
    }
    ptr as *mut c_char
}

fn take_c_string(ptr: *mut c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let text = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
    unsafe { LocalFree(ptr as *mut c_void) };
    text
}

// ───────────────────────── Host 回调 ─────────────────────────

fn is_dim3_name(name: &str) -> bool {
    DIM3_HOST_FNS.contains(&name) || crate::backend::is_3d_node_kind(name)
}

fn current_host() -> Option<*mut (dyn Host + 'static)> {
    CURRENT_HOST.with(|c| *c.borrow())
}

pub fn with_embed_host<R>(host: &mut dyn Host, f: impl FnOnce() -> R) -> R {
    let erased: *mut (dyn Host + 'static) =
        unsafe { std::mem::transmute::<*mut dyn Host, *mut (dyn Host + 'static)>(host) };
    let old = CURRENT_HOST.with(|c| c.replace(Some(erased)));
    let result = f();
    CURRENT_HOST.with(|c| c.replace(old));
    result
}

unsafe extern "C" fn log_cb(level: c_int, message: *const c_char) -> c_int {
    let text = cstr_from_ptr(message);
    let _ = level;
    if let Some(ptr) = current_host() {
        let host = unsafe { &mut *ptr };
        host.call("log", &[Value::Str(text)]);
        0
    } else {
        println!("[python] {text}");
        0
    }
}

fn call_host_simple(name: &str, args: &[Value]) -> c_int {
    let Some(ptr) = current_host() else {
        return -1;
    };
    let host = unsafe { &mut *ptr };
    host.call(name, args);
    0
}

fn str_arg(p: *const c_char) -> Value {
    Value::Str(cstr_from_ptr(p))
}

unsafe extern "C" fn rect_cb(x: f64, y: f64, w: f64, h: f64, color: u32) -> c_int {
    call_host_simple(
        "draw_rect",
        &[
            Value::Num(x),
            Value::Num(y),
            Value::Num(w),
            Value::Num(h),
            Value::Num(color as f64),
        ],
    )
}

unsafe extern "C" fn text_cb(
    x: f64,
    y: f64,
    content: *const c_char,
    size: f64,
    color: u32,
) -> c_int {
    call_host_simple(
        "draw_text",
        &[
            Value::Num(x),
            Value::Num(y),
            str_arg(content),
            Value::Num(size),
            Value::Num(color as f64),
        ],
    )
}

unsafe extern "C" fn sprite_cb(
    id: *const c_char,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    rotation: f64,
    alpha: f64,
) -> c_int {
    call_host_simple(
        "draw_sprite",
        &[
            str_arg(id),
            Value::Num(x),
            Value::Num(y),
            Value::Num(w),
            Value::Num(h),
            Value::Num(rotation),
            Value::Num(alpha),
        ],
    )
}

unsafe extern "C" fn texture_cb(id: *const c_char, path: *const c_char) -> c_int {
    call_host_simple("texture", &[str_arg(id), str_arg(path)])
}

unsafe extern "C" fn hud_create_cb(
    id: *const c_char,
    kind: *const c_char,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> c_int {
    call_host_simple(
        "hud_create",
        &[
            str_arg(id),
            str_arg(kind),
            Value::Num(x),
            Value::Num(y),
            Value::Num(w),
            Value::Num(h),
        ],
    )
}

unsafe extern "C" fn id_text_cb(id: *const c_char, text: *const c_char) -> c_int {
    call_host_simple("hud_set_text", &[str_arg(id), str_arg(text)])
}

unsafe extern "C" fn id_bool_cb(id: *const c_char, visible: c_int) -> c_int {
    call_host_simple(
        "hud_set_visible",
        &[str_arg(id), Value::Bool(visible != 0)],
    )
}

unsafe extern "C" fn node_create_cb(
    id: *const c_char,
    kind: *const c_char,
    x: f64,
    y: f64,
) -> c_int {
    if is_dim3_name(&cstr_from_ptr(kind)) {
        return -2;
    }
    call_host_simple(
        "node_create",
        &[str_arg(id), str_arg(kind), Value::Num(x), Value::Num(y)],
    )
}

unsafe extern "C" fn node_destroy_cb(id: *const c_char) -> c_int {
    call_host_simple("node_destroy", &[str_arg(id)])
}

unsafe extern "C" fn node_set_visible_cb(id: *const c_char, visible: c_int) -> c_int {
    call_host_simple(
        "node_set_visible",
        &[str_arg(id), Value::Bool(visible != 0)],
    )
}

unsafe extern "C" fn node_set_position_cb(id: *const c_char, x: f64, y: f64) -> c_int {
    call_host_simple(
        "node_set_position",
        &[str_arg(id), Value::Num(x), Value::Num(y)],
    )
}

unsafe extern "C" fn node_set_layer_cb(id: *const c_char, layer: c_int) -> c_int {
    call_host_simple(
        "node_set_layer",
        &[str_arg(id), Value::Num(layer as f64)],
    )
}

unsafe extern "C" fn emit_event_cb(name: *const c_char, payload_json: *const c_char) -> c_int {
    let name = cstr_from_ptr(name);
    let payload_text = cstr_from_ptr(payload_json);
    let payload = match parse_json(&payload_text) {
        Ok(j) => j,
        Err(_) => Json::Str(payload_text),
    };
    let value = match json_to_value(&payload) {
        Ok(v) => v,
        Err(_) => return -1,
    };
    let Some(ptr) = current_host() else { return -1 };
    let host = unsafe { &mut *ptr };
    host.call(&name, &[value]);
    0
}

unsafe extern "C" fn host_call_cb(
    name: *const c_char,
    args_json: *const c_char,
    out_json: *mut *mut c_char,
) -> c_int {
    let name = cstr_from_ptr(name);
    let args_text = cstr_from_ptr(args_json);

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if is_dim3_name(&name) {
            return Err(format!("BECF_DIM3_CALL\t{name}"));
        }
        let args_json = parse_json(&args_text)?;
        let Json::Arr(items) = args_json else {
            return Err("host_call 参数必须是 JSON 数组".to_string());
        };
        let args = items
            .iter()
            .map(json_to_value)
            .collect::<Result<Vec<_>, _>>()?;
        let Some(ptr) = current_host() else {
            return Err("宿主函数未绑定：当前 Python 执行没有活动 Host".to_string());
        };
        let host = unsafe { &mut *ptr };
        let result = host.call(&name, &args);
        if matches!(
            result,
            Value::Func(_) | Value::HostFn(_) | Value::Builtin(_)
        ) {
            return Err(
                "CrossLanguage: 宿主函数不能作为 Python 返回值跨语言传递；函数对象不能序列化为 JSON"
                    .to_string(),
            );
        }
        Ok(value_to_json(&result).dump())
    }));

    match outcome {
        Ok(Ok(json)) => {
            if !out_json.is_null() {
                *out_json = alloc_c_string(&json);
            }
            0
        }
        Ok(Err(message)) => {
            if !out_json.is_null() {
                *out_json = alloc_c_string(&message);
            }
            2
        }
        Err(_) => {
            if !out_json.is_null() {
                *out_json = alloc_c_string("Python 宿主桥接发生 Rust panic（已隔离）");
            }
            3
        }
    }
}

// ───────────────────────── pyflow 调用封装 ─────────────────────────

fn run_source(
    source: &str,
    filename: &str,
    mode: c_int,
    timeout_ms: u32,
) -> Result<String, String> {
    let client = ensure()?;
    std::env::set_var("BECF_PY_TIMEOUT_MS", timeout_ms.to_string());

    let source_c = CString::new(source).map_err(|_| "源码含 NUL".to_string())?;
    let file_c = CString::new(filename).map_err(|_| "文件名含 NUL".to_string())?;
    let mut out = std::ptr::null_mut();
    let rc = unsafe {
        (client.run_source)(
            source_c.as_ptr(),
            file_c.as_ptr(),
            mode,
            &mut out,
        )
    };
    let text = take_c_string(out);
    if rc != 0 {
        return Err(text);
    }
    Ok(text)
}

fn run_pybe_bytes(bytes: &[u8], timeout_ms: u32) -> Result<String, String> {
    let client = ensure()?;
    std::env::set_var("BECF_PY_TIMEOUT_MS", timeout_ms.to_string());
    let mut out = std::ptr::null_mut();
    let rc = unsafe {
        (client.run_pybe)(bytes.as_ptr() as *const c_char, bytes.len(), &mut out)
    };
    let text = take_c_string(out);
    if rc != 0 { Err(text) } else { Ok(text) }
}

fn extract_line(error: &str) -> u32 {
    // Python traceback: File "x.py", line 12, in f。
    // 优先取最后一个用户栈帧，跳过 `<frozen ...>` 内建模块帧（例如 becf.call）；
    // 若最后一个用户帧是 return 包装函数，其行号比用户源码多一行
    // （包装器插入了 `def __becf_eval__():`），需要还原。
    let mut last_any: Option<(String, u32, Option<String>)> = None;
    let mut last_user: Option<(String, u32, Option<String>)> = None;
    for line in error.lines() {
        let Some(pos) = line.find("line ") else {
            continue;
        };
        let rest = &line[pos + 5..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let Ok(n) = digits.parse::<u32>() else {
            continue;
        };
        let filename = line
            .split('"')
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let function = line
            .split(" in ")
            .nth(1)
            .map(|name| name.trim().to_string());
        let frame = (filename, n, function);
        last_any = Some(frame.clone());
        if !frame.0.starts_with("<frozen") {
            last_user = Some(frame);
        }
    }

    // 没有用户帧时（例如 Rust 侧 json.dumps 序列化返回值失败，栈里只有 frozen json），
    // 不能把 frozen 模块行号冒充成脚本行号。
    let Some((_filename, line, function)) = last_user else {
        let _ = last_any;
        return 0;
    };
    if function.as_deref() == Some("__becf_eval__") && line > 0 {
        line - 1
    } else {
        line
    }
}

fn function_cross_language_message(error: &str) -> Option<String> {
    let json_function = error.contains("is not JSON serializable")
        && (error.contains("function")
            || error.contains("lambda")
            || error.contains("method")
            || error.contains("builtin_function_or_method"));
    if json_function
        || error.contains("CrossLanguage")
        || error.contains("函数对象不能跨语言")
        || error.contains("宿主函数不能")
    {
        Some(
            "CrossLanguage: 函数对象不能跨语言返回/传递（Python function/lambda/method/宿主函数无法序列化为 BECF 值）"
                .to_string(),
        )
    } else {
        None
    }
}

fn is_timeout_error(error: &str) -> bool {
    error.contains("TimeoutError")
        || error.contains("timed out")
        || error.contains("超时")
}

fn is_dim3_error(error: &str) -> Option<String> {
    // 异常经过 traceback 包装后，标记可能不在首行；在全文中定位。
    if let Some(marker) = error.find("BECF_DIM3_CALL\t") {
        let rest = &error[marker + "BECF_DIM3_CALL\t".len()..];
        let name = rest.lines().next().unwrap_or(rest).trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    if error.contains("拒绝创建 3D") || error.contains("仅支持 2D") {
        return Some("3D".to_string());
    }
    None
}

fn is_python_syntax_error(error: &str) -> bool {
    error.contains("SyntaxError")
        || error.contains("IndentationError")
        || error.contains("TabError")
        || error.contains("invalid syntax")
        || error.contains("expected an indented block")
}

fn top_level_execution_error(path: &str, error: String) -> BackendError {
    let line = extract_line(&error);
    if is_python_syntax_error(&error) {
        BackendError::Compile {
            backend: "python".to_string(),
            line,
            col: 0,
            msg: error,
        }
    } else {
        let location = if line > 0 {
            format!("{path}:{line}: ")
        } else {
            String::new()
        };
        BackendError::Runtime(format!("Python 顶层执行失败: {location}{error}"))
    }
}

fn embed_error(error: String, _source: &str, timeout_ms: u32) -> EmbedError {
    let line = extract_line(&error);
    if let Some(message) = function_cross_language_message(&error) {
        return EmbedError::new(EmbedLang::Python, EmbedErrorKind::Runtime, line, message);
    }
    if is_timeout_error(&error) || timeout_ms > 0 && error.contains("TimeoutError") {
        return EmbedError::new(
            EmbedLang::Python,
            EmbedErrorKind::Timeout,
            line,
            format!("Python 执行超时（预算 {timeout_ms}ms）: {error}"),
        );
    }
    if let Some(name) = is_dim3_error(&error) {
        return EmbedError::new(
            EmbedLang::Python,
            EmbedErrorKind::Dim3Rejected,
            line,
            format!("3D 调用被运行期拒绝: {name}"),
        );
    }
    EmbedError::new(EmbedLang::Python, EmbedErrorKind::Runtime, line, error)
}

// ───────────────────────── 脚本事件 ─────────────────────────

#[derive(Debug)]
pub struct PyScript {
    file: String,
    events: HashSet<String>,
}

impl PyScript {
    pub fn compile(source: &str) -> Result<Self, BackendError> {
        Self::compile_named(source, "<python>")
    }

    pub fn compile_named(source: &str, path: &str) -> Result<Self, BackendError> {
        check_dim3_calls("Python", source)?;
        run_source(source, path, PY_FILE_INPUT, 5000)
            .map_err(|error| top_level_execution_error(path, error))?;

        // eval 模式只接受单个表达式；这里有赋值/return 多条语句，必须走 file 模式。
        // DLL 会把 return 的 Python list 再做一次 JSON 编码，因此这里直接返回 list，
        // 不能先 json.dumps，否则 Rust 侧会得到“字符串里的 JSON”。
        let scan = "return [n for n,v in globals().items() if n.startswith('on_') and callable(v)]";
        let json = run_source(scan, "<pyflow-events>", PY_FILE_INPUT, 5000).map_err(|e| {
            BackendError::Runtime(format!("扫描 Python 事件失败: {e}"))
        })?;
        let events: HashSet<String> = parse_json(&json)
            .ok()
            .and_then(|j| match j {
                Json::Arr(items) => Some(
                    items
                        .into_iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        // 宿主事件名是 "tick"，Python 函数名是 "on_tick"；
                        // 扫描结果必须去掉 on_ 前缀，否则 has_event("tick") 永远 false。
                        .map(|name| {
                            name.strip_prefix("on_").unwrap_or(&name).to_string()
                        })
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();

        Ok(Self {
            file: path.to_string(),
            events,
        })
    }

    pub fn compile_pybe(
        bytes: &[u8],
        file: &str,
        expected_abi: &str,
    ) -> Result<Box<dyn CompiledScript>, BackendError> {
        let chunk = load_pybe(bytes, file, expected_abi)
            .map_err(|e| BackendError::Compile {
                backend: "python".to_string(),
                line: 0,
                col: 0,
                msg: e.to_string(),
            })?;
        if let Ok(source) = std::str::from_utf8(&chunk.body) {
            return Ok(Box::new(Self::compile_named(source, file)?));
        }

        // 真 .pybe：body 是 CPython marshal code object；pyflow 用
        // PyMarshal_ReadObjectFromString + PyEval_EvalCode 在 MAIN_GLOBALS 执行。
        run_pybe_bytes(bytes, 5000).map_err(|e| {
            BackendError::Compile {
                backend: "python".to_string(),
                line: extract_line(&e),
                col: 0,
                msg: format!("{file}: PYBE marshal 顶层执行失败: {e}"),
            }
        })?;

        let scan = "return [n for n,v in globals().items() if n.startswith('on_') and callable(v)]";
        let json = run_source(scan, "<pyflow-events>", PY_FILE_INPUT, 5000)
            .map_err(|e| BackendError::Runtime(format!("扫描 Python 事件失败: {e}")))?;
        let events: HashSet<String> = parse_json(&json)
            .ok()
            .and_then(|j| match j {
                Json::Arr(items) => Some(
                    items
                        .into_iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .map(|name| name.strip_prefix("on_").unwrap_or(&name).to_string())
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        Ok(Box::new(Self { file: file.to_string(), events }))
    }

    fn call_event_inner(
        &mut self,
        name: &str,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, BackendError> {
        if !self.events.contains(name) {
            return Err(BackendError::Runtime(format!(
                "Python 脚本 {file} 不存在事件 on_{name}",
                file = self.file
            )));
        }
        let timeout = EVENT_TIMEOUT_MS.load(Ordering::Relaxed);
        let args_json = Json::Arr(args.iter().map(value_to_json).collect()).dump();
        let quoted = Json::Str(args_json).dump();
        let source = format!(
            "import json as __becf_json\n\
             __becf_args = __becf_json.loads({quoted})\n\
             __becf_result = on_{name}(*__becf_args)\n\
             return __becf_result"
        );

        let json = with_embed_host(host, || {
            run_source(&source, &self.file, PY_FILE_INPUT, timeout)
        })
        .map_err(|e| {
            let line = extract_line(&e);
            let location = if line > 0 {
                format!("{}:{}: ", self.file, line)
            } else {
                String::new()
            };
            if let Some(message) = function_cross_language_message(&e) {
                BackendError::Runtime(format!(
                    "Python 事件 on_{name} 跨语言函数错误: {location}{message}; raw={e}"
                ))
            } else if is_timeout_error(&e) {
                BackendError::Runtime(format!(
                    "Python 事件 on_{name} timeout（超时）: {location}{e}"
                ))
            } else if let Some(fn_name) = is_dim3_error(&e) {
                BackendError::Dim3Call {
                    language: "Python".to_string(),
                    line,
                    fn_name,
                }
            } else {
                BackendError::Runtime(format!(
                    "Python 事件 on_{name} 执行失败: {location}{e}"
                ))
            }
        })?;

        let value = json_to_value(&parse_json(&json).map_err(|e| {
            BackendError::Runtime(format!("事件返回 JSON 解析失败: {e}; raw={json}"))
        })?)
        .map_err(BackendError::Runtime)?;
        Ok(Some(value))
    }
}

impl CompiledScript for PyScript {
    fn has_event(&self, name: &str) -> bool {
        self.events.contains(name)
    }

    fn call_event(
        &mut self,
        name: &str,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, BackendError> {
        self.call_event_inner(name, args, host)
    }
}

// ───────────────────────── embed 执行器 ─────────────────────────

pub struct PyEmbedEval;

impl EmbedEval for PyEmbedEval {
    fn lang(&self) -> EmbedLang {
        EmbedLang::Python
    }

    fn eval(&mut self, source: &str, budget_ms: u32) -> Result<Value, EmbedError> {
        let json = run_source(source, "<becf-embed>", PY_EVAL_INPUT, budget_ms)
            .map_err(|e| embed_error(e, source, budget_ms))?;
        let parsed = parse_json(&json).map_err(|e| {
            EmbedError::new(
                EmbedLang::Python,
                EmbedErrorKind::Runtime,
                0,
                format!("返回 JSON 解析失败: {e}; raw={json}"),
            )
        })?;
        let value = json_to_value(&parsed).map_err(|e| {
            EmbedError::new(
                EmbedLang::Python,
                EmbedErrorKind::Runtime,
                0,
                format!("返回值转换失败: {e}; raw={json}"),
            )
        })?;
        if matches!(value, Value::Func(_) | Value::HostFn(_) | Value::Builtin(_)) {
            return Err(EmbedError::new(
                EmbedLang::Python,
                EmbedErrorKind::Runtime,
                0,
                "函数对象不能跨语言返回",
            ));
        }
        Ok(value)
    }

    fn exec(&mut self, source: &str, budget_ms: u32) -> Result<(), EmbedError> {
        run_source(source, "<becf-embed>", PY_FILE_INPUT, budget_ms)
            .map(|_| ())
            .map_err(|e| embed_error(e, source, budget_ms))
    }

    fn host_allowed(&self, host_fn_name: &str) -> bool {
        !is_dim3_name(host_fn_name)
    }
}

pub fn embed_eval() -> Option<Box<dyn EmbedEval>> {
    match ensure() {
        Ok(_) => Some(Box::new(PyEmbedEval)),
        Err(_) => None,
    }
}

pub fn set_event_timeout_ms(ms: u32) {
    EVENT_TIMEOUT_MS.store(ms, Ordering::Relaxed);
}

pub fn backend() -> Box<dyn crate::backend::ScriptBackend> {
    Box::new(PythonBackend)
}

pub struct PythonBackend;

impl crate::backend::ScriptBackend for PythonBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            id: "python",
            language: "Python",
            extensions: &["py"],
            dimension: Dimension::Dim2,
            caps: Capabilities::LIGHT_2D,
            maturity: Maturity::Experimental,
            executable: true,
        }
    }

    fn compile(&self, source: &str) -> Result<Box<dyn CompiledScript>, BackendError> {
        check_dim3_calls("Python", source)?;
        Ok(Box::new(PyScript::compile(source)?))
    }

    fn compile_named(
        &self,
        source: &str,
        path: &str,
    ) -> Result<Box<dyn CompiledScript>, BackendError> {
        check_dim3_calls("Python", source)?;
        Ok(Box::new(PyScript::compile_named(source, path)?))
    }
}

pub fn compile_source(source: &str) -> Result<Box<dyn CompiledScript>, BackendError> {
    Ok(Box::new(PyScript::compile(source)?))
}

/// 打包期：把源码编译成 CPython marshal code object 字节（`.pybe` 真 body）。
///
/// `optimize`：0=保留 assert/docstring，1=去 assert，2=去 assert+docstring。
/// `strip_debug`：递归把 `co_filename` 替换为 `<pybe>`、清空 `co_linetable`、
/// `co_firstlineno` 置 1。**不**清空 `co_varnames`/参数名：CPython 3.11 校验
/// `len(co_varnames)==co_nlocals`，且关键字参数按参数名绑定，清空会破坏执行。
pub fn marshal_source_ex(
    source: &str,
    file: &str,
    optimize: c_int,
    strip_debug: bool,
) -> Result<Vec<u8>, String> {
    let api = ffi::ensure()?;
    let _g = GilGuard::ensure(api);

    // 注入递归剥离 helper（重复执行仅重定义，幂等）。
    const HELPER: &str = r#"
import marshal as _becf_marshal
import types as _becf_types
def _becf_strip_code(_c):
    _consts = tuple(
        _becf_strip_code(_k) if isinstance(_k, _becf_types.CodeType) else _k
        for _k in _c.co_consts
    )
    return _c.replace(
        co_filename="<pybe>",
        co_firstlineno=1,
        co_linetable=b"",
        co_consts=_consts,
    )
def __becf_compile_marshal(_src, _fn, _opt, _strip):
    _code = compile(_src, _fn, "exec", optimize=_opt)
    if _strip:
        _code = _becf_strip_code(_code)
    return _becf_marshal.dumps(_code)
"#;
    let helper_c = CString::new(HELPER).map_err(|e| e.to_string())?;
    let rc = unsafe {
        (api.PyRun_SimpleStringFlags)(helper_c.as_ptr(), std::ptr::null_mut())
    };
    if rc != 0 {
        return Err(format!(
            "注入 Python strip helper 失败（{file}）：{}",
            error::fetch(api)
                .map(|e| e.message)
                .unwrap_or_else(|| "未知错误".into())
        ));
    }

    let main_name = CString::new("__main__").map_err(|e| e.to_string())?;
    let func_name = CString::new("__becf_compile_marshal").map_err(|e| e.to_string())?;
    let main_mod = unsafe { (api.PyImport_ImportModule)(main_name.as_ptr()) };
    if main_mod.is_null() {
        return Err(format!("import __main__ 失败（{file}）"));
    }
    let main_dict = unsafe { (api.PyModule_GetDict)(main_mod) };
    let func = unsafe { (api.PyDict_GetItemString)(main_dict, func_name.as_ptr()) };
    if func.is_null() {
        unsafe { (api.Py_DecRef)(main_mod) };
        return Err(format!("找不到 __becf_compile_marshal（{file}）"));
    }

    let src_obj = unsafe {
        (api.PyUnicode_FromStringAndSize)(
            source.as_ptr() as *const c_char,
            source.len() as isize,
        )
    };
    let file_obj = unsafe {
        (api.PyUnicode_FromStringAndSize)(
            file.as_ptr() as *const c_char,
            file.len() as isize,
        )
    };
    let opt_obj = unsafe { (api.PyLong_FromLongLong)(optimize as i64) };
    let strip_obj =
        unsafe { (api.PyLong_FromLongLong)(if strip_debug { 1 } else { 0 }) };
    if src_obj.is_null() || file_obj.is_null() || opt_obj.is_null() || strip_obj.is_null() {
        unsafe {
            if !src_obj.is_null() {
                (api.Py_DecRef)(src_obj);
            }
            if !file_obj.is_null() {
                (api.Py_DecRef)(file_obj);
            }
            if !opt_obj.is_null() {
                (api.Py_DecRef)(opt_obj);
            }
            if !strip_obj.is_null() {
                (api.Py_DecRef)(strip_obj);
            }
            (api.Py_DecRef)(main_mod);
        }
        return Err(format!("构造 Python 编译参数失败（{file}）"));
    }

    let args = unsafe { (api.PyTuple_New)(4) };
    // PyTuple_SetItem 偷走传入引用；失败时释放对应对象。
    unsafe {
        if (api.PyTuple_SetItem)(args, 0, src_obj) != 0 {
            (api.Py_DecRef)(src_obj);
        }
        if (api.PyTuple_SetItem)(args, 1, file_obj) != 0 {
            (api.Py_DecRef)(file_obj);
        }
        if (api.PyTuple_SetItem)(args, 2, opt_obj) != 0 {
            (api.Py_DecRef)(opt_obj);
        }
        if (api.PyTuple_SetItem)(args, 3, strip_obj) != 0 {
            (api.Py_DecRef)(strip_obj);
        }
    }

    let result = unsafe { (api.PyObject_CallObject)(func, args) };
    unsafe {
        (api.Py_DecRef)(args);
        (api.Py_DecRef)(main_mod);
    }
    if result.is_null() {
        return Err(format!(
            "Python 编译/strip 失败（{file}）：{}",
            error::fetch(api)
                .map(|e| e.message)
                .unwrap_or_else(|| "未知错误".into())
        ));
    }

    let len = unsafe { (api.PyBytes_Size)(result) };
    let ptr = unsafe { (api.PyBytes_AsString)(result) };
    if len < 0 || ptr.is_null() {
        unsafe { (api.Py_DecRef)(result) };
        return Err("marshal 字节对象无效".into());
    }
    let out = unsafe {
        std::slice::from_raw_parts(ptr as *const u8, len as usize).to_vec()
    };
    unsafe { (api.Py_DecRef)(result) };
    Ok(out)
}

/// 兼容旧调用：optimize=2（去 docstring/assert），不剥离文件名/行号表。
pub fn marshal_source(source: &str, file: &str) -> Result<Vec<u8>, String> {
    marshal_source_ex(source, file, 2, false)
}

/// 供 `--dump-scripts` / 发布加载器直接执行 PYBE 字节容器。
pub fn compile_pybe(
    bytes: &[u8],
    file: &str,
    abi: &str,
) -> Result<Box<dyn CompiledScript>, BackendError> {
    PyScript::compile_pybe(bytes, file, abi)
}

pub fn run_pybe_once(bytes: &[u8], timeout_ms: u32) -> Result<String, String> {
    run_pybe_bytes(bytes, timeout_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_dll_is_unsupported_with_expected_abi() {
        let err = match load_from_path(Path::new("E:\\__becf_no_such_pyflow__.dll")) {
            Ok(_) => panic!("missing DLL must fail"),
            Err(err) => err,
        };
        assert!(err.contains("[Unsupported]"), "err={err}");
        assert!(err.contains("期望 ABI=1.0.0 abi3.11-becf1"), "err={err}");
    }

    #[test]
    fn missing_six_exports_is_unsupported() {
        // kernel32.dll 可加载，但不导出任何 pyflow_* 符号。
        let err = match load_from_path(Path::new("C:\\Windows\\System32\\kernel32.dll")) {
            Ok(_) => panic!("kernel32 must miss pyflow exports"),
            Err(err) => err,
        };
        assert!(err.contains("[Unsupported]"), "err={err}");
        for symbol in [
            "pyflow_version",
            "pyflow_init",
            "pyflow_run_source",
            "pyflow_run_pybe",
            "pyflow_register_host",
            "pyflow_shutdown",
        ] {
            assert!(err.contains(symbol), "missing {symbol}: {err}");
        }
    }

    #[test]
    fn pybe_marshal_executes_and_events() {
        let path = std::env::var("BECF_PYBE_TEST").unwrap_or_default();
        if path.is_empty() {
            eprintln!("skip: 未设置 BECF_PYBE_TEST");
            return;
        }
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("skip: {e}");
                return;
            }
        };
        let out = run_pybe_once(&bytes, 5000).expect("pyflow 应能执行 marshal PYBE");
        assert_eq!(out.trim(), "null", "top-level 返回值={out}");
        let script = PyScript::compile_pybe(&bytes, "sample.pybe", "cp311-x64")
            .expect("compile_pybe 应接受 marshal");
        assert!(script.has_event("tick"), "缺少 tick 事件");
        assert!(script.has_event("stage_start"), "缺少 stage_start 事件");
    }

    #[test]
    fn version_mismatch_text_is_fatal_and_exact() {
        let err = version_mismatch_error("9.9.9 abi3.11-becf1", Path::new("E:\\x\\pyflow.dll"));
        assert_eq!(
            err,
            "[py] fatal: pyflow version mismatch actual=9.9.9 abi3.11-becf1 expect=1.0.0 abi3.11-becf1 path=E:\\x\\pyflow.dll"
        );
    }

    #[test]
    fn json_value_roundtrip() {
        let value = Value::Map(Rc::new(RefCell::new(
            [
                ("n".to_string(), Value::Num(3.0)),
                ("ok".to_string(), Value::Bool(true)),
            ]
            .into_iter()
            .collect(),
        )));
        let json = value_to_json(&value).dump();
        let parsed = json_to_value(&parse_json(&json).unwrap()).unwrap();
        let Value::Map(map) = parsed else { panic!("expected map") };
        let map = map.borrow();
        assert!(matches!(map.get("n"), Some(Value::Num(n)) if *n == 3.0));
        assert!(matches!(map.get("ok"), Some(Value::Bool(true))));
    }

    #[test]
    fn only_3d_kinds_are_rejected() {
        assert!(is_dim3_name("Mesh"));
        assert!(is_dim3_name("RigidBody3D"));
        assert!(!is_dim3_name("Node2D"));
        assert!(!is_dim3_name("Sprite2D"));
    }

    #[test]
    #[ignore = "需要真实 pyflow.dll；由 tools/test-pyflow*.ps1 与 staging 验收执行"]
    fn real_dll_eval_stdlib_pybe_and_3d_reject() {
        smoke_check().unwrap();
        let source = "import pyflow.node\n\
                      try:\n\
                      \x20\x20\x20\x20pyflow.node.create('bad3d','Mesh')\n\
                      except RuntimeError:\n\
                      \x20\x20\x20\x20pass\n\
                      else:\n\
                      \x20\x20\x20\x20raise AssertionError('3D accepted')";
        run_source(source, "<test>", PY_FILE_INPUT, 5000).unwrap();
    }
}
