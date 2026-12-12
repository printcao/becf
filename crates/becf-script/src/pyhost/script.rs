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

/// 已编译的 Python 脚本。
pub struct PyScript {
    globals: *mut PyObject,
    events: HashSet<String>,
    file_name: String,
}

impl Drop for PyScript {
    fn drop(&mut self) {
        if let Ok(api) = super::ffi::ensure() {
            let _g = GilGuard::ensure(api);
            unsafe { (api.Py_DecRef)(self.globals) };
        }
    }
}

impl PyScript {
    /// 编译并执行源码（定义全局 `on_*` 函数）。
    pub fn compile(source: &str) -> Result<Self, BackendError> {
        Self::compile_named(source, "<python>")
    }

    /// 同 [`Self::compile`]，但指定 traceback 中显示的文件名（如 `.pybe` 路径）。
    pub fn compile_named(source: &str, file_name: &str) -> Result<Self, BackendError> {
        let api = super::ffi::ensure().map_err(BackendError::Unsupported)?;
        let _g = GilGuard::ensure(api);
        bridge::clear_dim3();

        let code = compile_code(api, source, file_name, PY_FILE_INPUT)
            .map_err(|info| compile_error(&info))?;

        let globals = new_globals(api)?;
        let eval_result = unsafe { (api.PyEval_EvalCode)(code, globals, globals) };
        unsafe { (api.Py_DecRef)(code) };
        if eval_result.is_null() {
            unsafe { (api.Py_DecRef)(globals) };
            let info = fetch(api).unwrap_or_else(|| PyErrInfo {
                filename: file_name.to_string(),
                line: 0,
                message: "顶层执行失败（无错误详情）".into(),
                kind: String::new(),
            });
            return Err(runtime_error(&info));
        }
        unsafe { (api.Py_DecRef)(eval_result) };

        let events = scan_events(api, globals);
        install_print(api, globals);

        Ok(PyScript {
            globals,
            events,
            file_name: file_name.to_string(),
        })
    }

    /// 从 CPython marshal code object 加载（`.pybe` 真字节码路径）。
    pub fn compile_marshaled(body: &[u8], file: &str) -> Result<Self, BackendError> {
        let api = super::ffi::ensure().map_err(BackendError::Unsupported)?;
        let _g = GilGuard::ensure(api);
        bridge::clear_dim3();
        if body.is_empty() {
            return Err(BackendError::Compile {
                backend: "python".into(),
                line: 0,
                col: 0,
                msg: format!("{file}: PYBE body 为空"),
            });
        }
        let code = unsafe {
            (api.PyMarshal_ReadObjectFromString)(
                body.as_ptr() as *const c_char,
                body.len() as isize,
            )
        };
        if code.is_null() {
            let info = fetch(api).unwrap_or_else(|| PyErrInfo {
                filename: file.to_string(),
                line: 0,
                message: "marshal code object 解析失败（无错误详情）".into(),
                kind: String::new(),
            });
            return Err(BackendError::Compile {
                backend: "python".into(),
                line: info.line,
                col: 0,
                msg: format!("{}:{}: {}", info.filename, info.line, info.message),
            });
        }
        let globals = new_globals(api)?;
        let eval_result = unsafe { (api.PyEval_EvalCode)(code, globals, globals) };
        unsafe { (api.Py_DecRef)(code) };
        if eval_result.is_null() {
            unsafe { (api.Py_DecRef)(globals) };
            let info = fetch(api).unwrap_or_else(|| PyErrInfo {
                filename: file.to_string(),
                line: 0,
                message: "顶层执行失败（无错误详情）".into(),
                kind: String::new(),
            });
            return Err(BackendError::Runtime(format!(
                "{}:{}: {}",
                info.filename, info.line, info.message
            )));
        }
        unsafe { (api.Py_DecRef)(eval_result) };
        let events = scan_events(api, globals);
        install_print(api, globals);
        Ok(PyScript { globals, events, file_name: file.to_string() })
    }

    /// 从 `.pybe` 容器 body 加载：源码载荷走 compile；marshal/PyCode 走 compile_marshaled。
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
        }

        let script = Self::compile_body(&chunk.body, file)?;
        Ok(Box::new(script))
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
        let api = super::ffi::ensure().map_err(BackendError::Unsupported)?;
        let _g = GilGuard::ensure(api);
        bridge::clear_dim3();

        let fname = format!("on_{name}");
        let c_fname = CString::new(fname.clone()).unwrap();
        let func = unsafe { (api.PyDict_GetItemString)(self.globals, c_fname.as_ptr()) };
        if func.is_null() || unsafe { (api.PyCallable_Check)(func) } == 0 {
            return Err(BackendError::Runtime(format!(
                "Python 事件 {name} 不存在或不是函数"
            )));
        }
        // GetItemString 返回借用引用；调用期间若脚本自身改动 globals，
        // 显式 incref 防止函数对象被提前释放。
        unsafe { (api.Py_IncRef)(func) };

        let tuple = unsafe { (api.PyTuple_New)(args.len() as isize) };
        if tuple.is_null() {
            unsafe { (api.Py_DecRef)(func) };
            return Err(BackendError::Runtime("参数元组分配失败（PyTuple_New 返回空）".into()));
        }
        for (i, v) in args.iter().enumerate() {
            let py_v = match value_to_py(api, v) {
                Ok(p) => p,
                Err(e) => {
                    // 已装入前 i 个槽位（PyTuple_SetItem 窃取引用），随 tuple 一起释放。
                    unsafe { (api.Py_DecRef)(tuple) };
                    unsafe { (api.Py_DecRef)(func) };
                    return Err(BackendError::Runtime(format!(
                        "事件 {name} 第 {i} 个参数跨语言转换失败：{e}"
                    )));
                }
            };
            // PyTuple_SetItem 窃取 py_v 引用，此处不再 DecRef。
            unsafe { (api.PyTuple_SetItem)(tuple, i as isize, py_v) };
        }

        let erased: *mut (dyn Host + 'static) = unsafe {
            std::mem::transmute::<*mut dyn Host, *mut (dyn Host + 'static)>(host as *mut dyn Host)
        };
        bridge::set_host(erased);

        let ms = event_timeout_ms();
        let (ret, timed_out) =
            call_with_timeout(api, ms, || unsafe { (api.PyObject_CallObject)(func, tuple) });

        bridge::clear_host();
        // 调用已结束：释放参数元组与函数的额外引用（ret 由下方按分支释放）。
        unsafe { (api.Py_DecRef)(tuple) };
        unsafe { (api.Py_DecRef)(func) };

        if ret.is_null() {
            if timed_out {
                let _ = fetch(api); // 清掉 KeyboardInterrupt
                return Err(BackendError::Runtime(format!(
                    "timeout（Python 事件 {name} 超过 {ms}ms）"
                )));
            }
            let info = fetch(api).unwrap_or_else(|| PyErrInfo {
                filename: self.file_name.clone(),
                line: 0,
                message: "事件执行失败（无错误详情）".into(),
                kind: String::new(),
            });
            if let Some(fn_name) = bridge::take_dim3_name() {
                return Err(BackendError::Dim3Call {
                    language: "Python".into(),
                    line: info.line,
                    fn_name,
                });
            }
            return Err(runtime_error(&info));
        }

        bridge::clear_dim3();
        // 无论转换成功与否都先释放返回值，避免错误路径泄漏。
        let converted = py_to_value(api, ret);
        unsafe { (api.Py_DecRef)(ret) };
        let value = converted.map_err(BackendError::Runtime)?;
        Ok(Some(value))
    }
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
