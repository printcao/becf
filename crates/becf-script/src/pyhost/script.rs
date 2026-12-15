//! `.py` / `.pybe` 编译产物：持有模块全局字典与 `on_*` 事件集合。
//!
//! 事件约定同 Lua：全局函数 `def on_tick(dt): ...`；`has_event` 扫描 `on_*`。
//! 每次 `call_event` 在同一全局字典上调用，模块级状态跨事件保留。

use std::collections::HashSet;
use std::ffi::{c_char, CString};
use std::os::raw::c_int;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use super::bridge;
use super::convert::{py_to_value, value_to_py};
use super::error::{fetch, PyErrInfo};
use super::ffi::{
    py_str_new, py_str_to_rust, GilGuard, PyApi, PyCompilerFlags, PyMethodDef, PyObject,
    METH_VARARGS,
};
use super::timeout::call_with_timeout;
use crate::backend::{BackendError, CompiledScript};
use crate::container::{load_pybe, Chunk};
use crate::vm::{Host, Value};

// CPython 3.x 的输入类型常量（compile.h）。注意不是 Python2 时代的 2：
// Py_single_input=256 / Py_file_input=257 / Py_eval_input=258。
// 传非法值（如 2/3）会让解析器内部空指针解引用，进程级 0xc0000005。
const PY_FILE_INPUT: c_int = 257;
const PY_EVAL_INPUT: c_int = 258;
/// 事件调用默认超时 5s（任务口径）；可用环境变量 `BECF_PY_TIMEOUT_MS` 覆盖，
/// 测试用 [`set_event_timeout_ms`] 临时调小。
static EVENT_TIMEOUT_MS: AtomicU64 = AtomicU64::new(5000);

pub fn set_event_timeout_ms(ms: u64) {
    EVENT_TIMEOUT_MS.store(ms, Ordering::Relaxed);
}

fn event_timeout_ms() -> u64 {
    static ENV: OnceLock<u64> = OnceLock::new();
    let env = *ENV.get_or_init(|| {
        std::env::var("BECF_PY_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(5000)
    });
    // 测试显式设置过（非默认 5000）时优先；否则用环境值。
    let current = EVENT_TIMEOUT_MS.load(Ordering::Relaxed);
    if current != 5000 {
        current
    } else {
        env
    }
}

static PRINT_METHOD: PyMethodDef = PyMethodDef {
    ml_name: b"print\0".as_ptr() as *const c_char,
    ml_meth: Some(bridge::becf_log),
    ml_flags: METH_VARARGS,
    ml_doc: b"forward to Rust print/log host\0".as_ptr() as *const c_char,
};

/// 已编译的 Python 脚本（pyflow 持久 globals）。
///
/// 运行时**只**走同目录 `pyflow.dll` 的六个 C ABI：`pyflow_run_source` 在
/// pyflow 内部的持久 `__main__` globals 中执行源码，后续 `on_*` 调用继续用
/// 同一份 globals。不会再加载 `python311.dll`，也不依赖
/// `runtime/python` / `third_party/python`。
pub struct PyScript {
    events: HashSet<String>,
    file_name: String,
    /// `on_start` 由场景加载期调用，此时 .level 玩法宿主尚未接管；
    /// 延迟到首个 `update`（宿主已就绪）再执行，避免 `becf.call` 早于宿主绑定。
    start_pending: bool,
}

impl Drop for PyScript {
    fn drop(&mut self) {
        // pyflow 的 globals 属于 DLL 生命周期；单个脚本析构不释放它，
        // 避免多个脚本共享解释器时被提前清空。
    }
}

impl PyScript {
    /// 编译并执行源码（定义全局 `on_*` 函数）。
    pub fn compile(source: &str) -> Result<Self, BackendError> {
        Self::compile_named(source, "<python>")
    }

    /// 同 [`Self::compile`]，但指定 traceback 中显示的文件名（如 `.pybe` 路径）。
    pub fn compile_named(source: &str, file_name: &str) -> Result<Self, BackendError> {
        let ms = event_timeout_ms() as u32;
        super::run_source(source, file_name, PY_FILE_INPUT, ms).map_err(|e| {
            BackendError::Compile {
                backend: "python".into(),
                line: 0,
                col: 0,
                msg: format!("{file_name}: {e}"),
            }
        })?;

        let events = discover_events(file_name, ms)?;
        eprintln!("[py] script={file_name} events={events:?}");
        let start_pending = events.contains("start");
        Ok(PyScript { events, file_name: file_name.to_string(), start_pending })
    }

    pub fn compile_marshaled(body: &[u8], file: &str) -> Result<Self, BackendError> {
        Err(BackendError::Compile {
            backend: "python".into(),
            line: 0,
            col: 0,
            msg: format!(
                "{file}: marshal body 必须经 compile_pybe 走 pyflow 容器路径（body {} 字节）",
                body.len()
            ),
        })
    }

    /// 从 `.pybe` 容器 body 加载：源码载荷走 compile；marshal/PyCode 明确拒绝。
    pub fn compile_body(body: &[u8], file: &str) -> Result<Self, BackendError> {
        if let Ok(src) = std::str::from_utf8(body) {
            Self::compile_named(src, file)
        } else {
            Self::compile_marshaled(body, file)
        }
    }

    /// 容器校验（magic/version/ABI/sha/crc）后执行。
    pub fn compile_pybe(
        bytes: &[u8],
        file: &str,
        expected_abi: &str,
    ) -> Result<Box<dyn CompiledScript>, BackendError> {
        let chunk: Chunk = load_pybe(bytes, file, expected_abi).map_err(|e| {
            BackendError::Compile {
                backend: "python".into(),
                line: 0,
                col: 0,
                msg: e.to_string(),
            }
        })?;

        // 源码载荷才可按 source_sha 校验；marshal 字节码只校验容器 CRC/SHA。
        if std::str::from_utf8(&chunk.body).is_ok() {
            chunk.verify_source(&chunk.body).map_err(|e| BackendError::Compile {
                backend: "python".into(),
                line: 0,
                col: 0,
                msg: e.to_string(),
            })?;
            let script = Self::compile_body(&chunk.body, file)?;
            return Ok(Box::new(script));
        }

        // 真 CPython marshal：整容器交给 pyflow 解析并执行，函数留在其持久
        // MAIN_GLOBALS；随后在同一个 globals 里发现 on_* 事件。
        let ms = event_timeout_ms() as u32;
        super::run_pybe_once(bytes, ms).map_err(|e| BackendError::Compile {
            backend: "python".into(),
            line: 0,
            col: 0,
            msg: format!("{file}: pyflow marshal 执行失败：{e}"),
        })?;
        let events = discover_events(file, ms)?;
        eprintln!("[py] script={file} events={events:?} artifact=marshal");
        let start_pending = events.contains("start");
        Ok(Box::new(PyScript { events, file_name: file.to_string(), start_pending }))
    }
}

/// 在 pyflow 的持久 globals 里发现 `on_*` 可调用函数（返回去掉 `on_` 的事件名）。
fn discover_events(file: &str, timeout_ms: u32) -> Result<HashSet<String>, BackendError> {
    let expr = "[n for n in globals() if n.startswith('on_') and callable(globals()[n])]";
    let text = super::run_source(expr, "<pyflow-events>", PY_EVAL_INPUT, timeout_ms)
        .map_err(BackendError::Unsupported)?;
    let json = becf_json::parse(&text).map_err(|e| BackendError::Runtime(format!(
        "{file}: on_* 事件清单解析失败：{e}"
    )))?;
    let mut events = HashSet::new();
    if let becf_json::Json::Arr(items) = json {
        for item in items {
            if let becf_json::Json::Str(s) = item {
                if let Some(ev) = s.strip_prefix("on_") {
                    if !ev.is_empty() {
                        events.insert(ev.to_string());
                    }
                }
            }
        }
    }
    Ok(events)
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
        if name == "start" {
            // 2026-12-15 修复：start 由 scene_runtime.play() 在已创建并绑定
            // EntityHost 后派发（scene_runtime.rs:3228-3258），必须立即执行，
            // 与 BECF/Lua 后端一致。旧实现无条件把 on_start 延迟到首个 update，
            // 但只声明 on_start、没有 on_update 的脚本会因 uses_update=false
            // 被 update 派发跳过（scene_runtime.rs:3169-3176），导致 on_start
            // 永不执行、report.started 却已 +1（embedded_python 真机单测因此红）。
            // start_pending 仍保留：仅当外部未经 start 事件、直接派发 update 时兜底补跑。
            self.start_pending = false;
            let r = self.invoke("on_start", &[], host);
            if let Err(e) = &r {
                eprintln!("[py] event start 失败: {e}");
            }
            return r;
        }
        if self.start_pending {
            self.start_pending = false;
            if let Err(e) = self.invoke("on_start", &[], host) {
                eprintln!("[py] event start 失败: {e}");
                return Err(e);
            }
        }
        let fname = format!("on_{name}");
        let r = self.invoke(&fname, args, host);
        if let Err(e) = &r {
            eprintln!("[py] event {name} 失败: {e}");
        }
        r
    }
}

impl PyScript {
    fn invoke(
        &mut self,
        fname: &str,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, BackendError> {
        let name = fname.strip_prefix("on_").unwrap_or(fname);
        if !self.events.contains(name) {
            return Err(BackendError::Runtime(format!(
                "Python 事件 {name} 不存在或不是函数"
            )));
        }
        let args_src = args
            .iter()
            .map(value_to_py_literal)
            .collect::<Result<Vec<_>, _>>()
            .map_err(BackendError::Runtime)?
            .join(", ");
        let call_src = format!("{fname}({args_src})");

        // pyflow 的 host_call 回调读 thread-local 当前 Host；
        // 调用期间绑定，结束后清空，避免串到下一次脚本。
        let erased: *mut (dyn Host + 'static) = unsafe {
            std::mem::transmute::<*mut dyn Host, *mut (dyn Host + 'static)>(host as *mut dyn Host)
        };
        bridge::set_host(erased);
        let ms = event_timeout_ms() as u32;
        // pyflow 的 host_call 走 pyhost 模块的 CURRENT_HOST；组件桥走 bridge 的
        // CURRENT_HOST。两套都要绑定，否则 `becf.call` 报“宿主函数未绑定”。
        let result = super::with_embed_host(host, || {
            super::run_source(&call_src, &self.file_name, PY_EVAL_INPUT, ms)
        });
        bridge::clear_host();

        let text = result.map_err(|e| {
            if let Some(fn_name) = e.strip_prefix("BECF_DIM3_CALL\t") {
                return BackendError::Dim3Call {
                    language: "Python".into(),
                    line: 0,
                    fn_name: fn_name.lines().next().unwrap_or("").to_string(),
                };
            }
            BackendError::Runtime(format!("{}: {e}", self.file_name))
        })?;

        let json = becf_json::parse(&text)
            .map_err(|e| BackendError::Runtime(format!("{}: 返回值解析失败：{e}", self.file_name)))?;
        let value = super::json_to_value(&json).map_err(BackendError::Runtime)?;
        Ok(Some(value))
    }
}

/// 把 BECF `Value` 转成 Python 表达式字面量（只用于事件参数）。
fn value_to_py_literal(v: &Value) -> Result<String, String> {
    Ok(match v {
        Value::Nil => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Num(n) => {
            if n.is_nan() {
                "float('nan')".to_string()
            } else if *n == f64::INFINITY {
                "float('inf')".to_string()
            } else if *n == f64::NEG_INFINITY {
                "float('-inf')".to_string()
            } else {
                format!("{n:?}")
            }
        }
        Value::Str(s) => python_string_literal(s),
        Value::Arr(items) => {
            let inner = items
                .borrow()
                .iter()
                .map(value_to_py_literal)
                .collect::<Result<Vec<_>, _>>()?
                .join(", ");
            format!("[{inner}]")
        }
        Value::Map(map) => {
            let inner = map
                .borrow()
                .iter()
                .map(|(k, v)| Ok(format!("{}: {}", python_string_literal(k), value_to_py_literal(v)?)))
                .collect::<Result<Vec<String>, String>>()?
                .join(", ");
            format!("{{{inner}}}")
        }
        Value::Func(_) | Value::HostFn(_) | Value::Builtin(_) => {
            return Err("函数/宿主函数不能作为 Python 事件参数".to_string())
        }
    })
}

fn python_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// 编译源码为 code 对象（新引用）；失败返回提取后的 Python 错误。
pub(crate) fn compile_code(
    api: &PyApi,
    source: &str,
    file_name: &str,
    input: c_int,
) -> Result<*mut PyObject, PyErrInfo> {
    let c_src = CString::new(source).map_err(|e| PyErrInfo {
        filename: file_name.to_string(),
        line: 0,
        message: format!("源码含 NUL 字节: {e}"),
        kind: String::new(),
    })?;
    let c_file = CString::new(file_name).unwrap_or_else(|_| CString::new("<python>").unwrap());
    let mut flags = PyCompilerFlags::zero();
    let code = unsafe {
        (api.Py_CompileStringExFlags)(
            c_src.as_ptr(),
            c_file.as_ptr(),
            input,
            &mut flags,
            2,
        )
    };
    if code.is_null() {
        return Err(fetch(api).unwrap_or_else(|| PyErrInfo {
            filename: file_name.to_string(),
            line: 0,
            message: "编译失败（无错误详情）".into(),
            kind: String::new(),
        }));
    }
    Ok(code)
}

pub(crate) fn new_globals(api: &PyApi) -> Result<*mut PyObject, BackendError> {
    let globals = unsafe { (api.PyDict_New)() };
    if globals.is_null() {
        return Err(BackendError::Unsupported("PyDict_New 失败".into()));
    }
    let name = py_str_new(api, "__becf_script__");
    unsafe {
        (api.PyDict_SetItemString)(
            globals,
            b"__name__\0".as_ptr() as *const c_char,
            name,
        );
        (api.Py_DecRef)(name);
    }
    let builtins = unsafe { (api.PyImport_ImportModule)(b"builtins\0".as_ptr() as *const c_char) };
    if !builtins.is_null() {
        unsafe {
            (api.PyDict_SetItemString)(
                globals,
                b"__builtins__\0".as_ptr() as *const c_char,
                builtins,
            );
            (api.Py_DecRef)(builtins);
        }
    }
    Ok(globals)
}

/// 注册组件/音频 C 桥并执行 prelude（Entity/Physics/AudioListener）。
/// 失败时调用方负责释放 globals/code；这里只负责把错误转成 BackendError。
fn inject_component_layer(api: &PyApi, globals: *mut PyObject) -> Result<(), BackendError> {
    super::component_bridge::inject(api, globals).map_err(|e| {
        BackendError::Runtime(format!("Python 组件前置层注入失败: {e}"))
    })
}

fn scan_events(api: &PyApi, globals: *mut PyObject) -> HashSet<String> {
    let mut events = HashSet::new();
    let mut pos: isize = 0;
    let mut key: *mut PyObject = std::ptr::null_mut();
    let mut val: *mut PyObject = std::ptr::null_mut();
    while unsafe { (api.PyDict_Next)(globals, &mut pos, &mut key, &mut val) } != 0 {
        if unsafe { (api.PyCallable_Check)(val) } == 0 {
            continue;
        }
        if let Some(k) = py_str_to_rust(api, key) {
            if let Some(ev) = k.strip_prefix("on_") {
                if !ev.is_empty() {
                    events.insert(ev.to_string());
                }
            }
        }
    }
    events
}

/// 把全局 `print`/`log` 接到 Rust 宿主（脚本顶层 print 在编译期无 Host 时走 stdout）。
fn install_print(api: &PyApi, globals: *mut PyObject) {
    for name in ["print", "log"] {
        let cname = CString::new(name).unwrap();
        let func = unsafe { (api.PyCFunction_NewEx)(&raw const PRINT_METHOD as *mut PyMethodDef, std::ptr::null_mut(), std::ptr::null_mut()) };
        if func.is_null() {
            continue;
        }
        // PyDict_SetItemString 会 incref（不窃取传入引用），故无论成败都释放本处新引用。
        let rc = unsafe { (api.PyDict_SetItemString)(globals, cname.as_ptr(), func) };
        unsafe { (api.Py_DecRef)(func) };
        if rc != 0 {
            unsafe { (api.PyErr_Clear)() };
        }
    }
}

fn compile_error(info: &PyErrInfo) -> BackendError {
    BackendError::Compile {
        backend: "python".into(),
        line: info.line,
        col: 0,
        msg: if info.message.is_empty() {
            info.display()
        } else {
            format!("{}: {}", info.filename, info.message)
        },
    }
}

fn runtime_error(info: &PyErrInfo) -> BackendError {
    BackendError::Runtime(info.display())
}
