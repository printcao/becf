//! pyflow：静态 CPython 3.11.9 + 冻结标准库 + BECF 2D 宿主 ABI。
//!
//! 稳定 C ABI 只有六个入口；错误/成功 JSON 都通过 `out_err` 返回。
//! 成功时 `*out_err` 是 JSON 文本（eval 结果或 `null`），失败时是错误文本。
//! 调用方必须用 `LocalFree` 释放该字符串；不要把它当作 Python 对象指针。

use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CStr, CString, OsStr};
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

mod native;

const PY_SINGLE_INPUT: c_int = 256;
const PY_FILE_INPUT: c_int = 257;
const PY_EVAL_INPUT: c_int = 258;
const LMEM_FIXED: u32 = 0x0000;
const PYFLOW_VERSION: &str = "1.0.0 abi3.11-becf1";

#[repr(C)]
struct PyObject {
    _unused: [u8; 0],
}

#[repr(C)]
struct PyCompilerFlags {
    cf_flags: c_int,
}

// CPython 3.11 PyConfig 实际大小约 1KB；8KB 足够容纳所有字段。
#[repr(C)]
struct PyConfig {
    _storage: [u8; 8192],
}

#[repr(C)]
struct PyStatus {
    _type: c_int,
    _func: *const c_char,
    _err_msg: *const c_char,
}

extern "C" {
    fn Py_InitializeEx(install_sigs: c_int);
    fn Py_IsInitialized() -> c_int;
    fn Py_FinalizeEx() -> c_int;
    fn PyEval_SaveThread() -> *mut c_void;
    fn PyGILState_Ensure() -> c_int;
    fn PyGILState_Release(state: c_int);
    fn PyConfig_InitIsolatedConfig(config: *mut PyConfig);
    fn Py_InitializeFromConfig(config: *const PyConfig) -> PyStatus;
    fn PyConfig_Clear(config: *mut PyConfig);
    #[cfg(windows)]
    fn Py_DecodeLocale(s: *const u16, errors: *mut *mut c_void) -> *mut u16;
    #[cfg(not(windows))]
    fn Py_DecodeLocale(s: *const c_char, size: *mut usize) -> *mut c_void;
    fn PyMem_RawFree(ptr: *mut c_void);
    fn PyThreadState_Get() -> *mut c_void;
    fn PyThreadState_SetAsyncExc(id: c_ulong, exc: *mut PyObject) -> c_int;
    #[cfg(windows)]
    fn GetCurrentThreadId() -> u32;
    #[cfg(not(windows))]
    fn pthread_self() -> c_ulong;

    fn PyDict_New() -> *mut PyObject;
    fn PyDict_GetItemString(dict: *mut PyObject, key: *const c_char) -> *mut PyObject;
    fn PyDict_SetItemString(
        dict: *mut PyObject,
        key: *const c_char,
        value: *mut PyObject,
    ) -> c_int;
    fn PyRun_StringFlags(
        str: *const c_char,
        start: c_int,
        globals: *mut PyObject,
        locals: *mut PyObject,
        flags: *mut PyCompilerFlags,
    ) -> *mut PyObject;
    fn Py_CompileStringExFlags(
        str: *const c_char,
        filename: *const c_char,
        start: c_int,
        flags: *mut PyCompilerFlags,
        optimize: c_int,
    ) -> *mut PyObject;
    fn PyEval_EvalCode(
        code: *mut PyObject,
        globals: *mut PyObject,
        locals: *mut PyObject,
    ) -> *mut PyObject;
    fn PyMarshal_ReadObjectFromString(data: *const c_char, len: isize) -> *mut PyObject;
    fn PyObject_GetAttrString(obj: *mut PyObject, name: *const c_char) -> *mut PyObject;
    fn PyObject_CallObject(callable: *mut PyObject, args: *mut PyObject) -> *mut PyObject;
    fn PyTuple_New(size: isize) -> *mut PyObject;
    fn PyTuple_SetItem(tuple: *mut PyObject, index: isize, item: *mut PyObject) -> c_int;
    fn PyImport_ImportModule(name: *const c_char) -> *mut PyObject;
    fn PyImport_AppendInittab(
        name: *const c_char,
        initfunc: Option<unsafe extern "C" fn() -> *mut c_void>,
    ) -> c_int;
    fn PyObject_Str(obj: *mut PyObject) -> *mut PyObject;
    fn PyUnicode_AsUTF8(obj: *mut PyObject) -> *const c_char;
    fn PyUnicode_FromString(s: *const c_char) -> *mut PyObject;
    fn Py_DecRef(obj: *mut PyObject);
    fn Py_IncRef(obj: *mut PyObject);
    fn PySequence_Size(obj: *mut PyObject) -> isize;
    fn PySequence_GetItem(obj: *mut PyObject, index: isize) -> *mut PyObject;

    fn PyErr_Fetch(
        typ: *mut *mut PyObject,
        value: *mut *mut PyObject,
        traceback: *mut *mut PyObject,
    );
    fn PyErr_NormalizeException(
        typ: *mut *mut PyObject,
        value: *mut *mut PyObject,
        traceback: *mut *mut PyObject,
    );
    fn PyErr_Occurred() -> *mut PyObject;
    fn PyErr_Clear();
    fn PyLong_AsLong(obj: *mut PyObject) -> c_long;

    #[cfg(windows)]
    fn LocalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    #[cfg(windows)]
    fn LocalFree(ptr: *mut c_void) -> *mut c_void;
}

#[cfg(not(windows))]
#[allow(non_snake_case)]
pub(crate) unsafe fn LocalAlloc(_flags: u32, bytes: usize) -> *mut c_void {
    // Android/Linux 无 Win32 LocalAlloc；out_err 缓冲走 libc malloc。
    // JNI 宿主必须用 free() 释放，不能调用 Windows 的 LocalFree。
    extern "C" {
        fn malloc(size: usize) -> *mut c_void;
    }
    malloc(bytes)
}

#[cfg(not(windows))]
#[allow(non_snake_case)]
pub(crate) unsafe fn LocalFree(ptr: *mut c_void) -> *mut c_void {
    extern "C" {
        fn free(ptr: *mut c_void);
    }
    if !ptr.is_null() {
        free(ptr);
    }
    ptr::null_mut()
}

// CPython 全局变量。Windows 链接器从 pythoncore_static.lib 解析；
// Android 由 libpython3.11.so 提供 pyflow_install_frozen_modules（空冻结表）。
#[cfg(windows)]
extern "C" {
    static mut Py_NoSiteFlag: c_int;
}

extern "C" {
    fn pyflow_install_frozen_modules();
}

static INIT: OnceLock<Result<(), String>> = OnceLock::new();
static mut HOST_VTABLE: *const c_void = ptr::null();
static mut MAIN_GLOBALS: *mut PyObject = ptr::null_mut();
static mut MAIN_THREAD_STATE: *mut c_void = ptr::null_mut();
extern "C" {
    static mut PyExc_TimeoutError: *mut PyObject;
}

struct GilGuard {
    state: c_int,
}

impl GilGuard {
    fn acquire() -> Self {
        let state = unsafe { PyGILState_Ensure() };
        Self { state }
    }
}

impl Drop for GilGuard {
    fn drop(&mut self) {
        unsafe { PyGILState_Release(self.state) };
    }
}

fn init_python() -> Result<(), String> {
    let result = INIT.get_or_init(|| {
        unsafe {
            // 追加 pyflow 自定义冻结模块；标准库仍由 CPython 自身冻结表提供。
            pyflow_install_frozen_modules();
            if PyImport_AppendInittab(
                c"_pyflow_native".as_ptr(),
                Some(native::PyInit__pyflow_native),
            ) != 0
            {
                return Err("PyImport_AppendInittab(_pyflow_native) 失败".to_string());
            }

            // isolated=1、site=0、use_environment=0；program_name 消除
            // “Could not find platform independent libraries <prefix>”噪声。
            let mut config = std::mem::MaybeUninit::<PyConfig>::uninit();
            let config_ptr = config.as_mut_ptr();
            PyConfig_InitIsolatedConfig(config_ptr);
            // isolated 不自动等价于 site_import=0；显式关闭，避免寻找外部 site.py。
            pyflow_config_set_site_import(config_ptr, 0);

            #[cfg(windows)]
            let program = Py_DecodeLocale(
                c"pyflow.dll".as_ptr() as *const u16,
                ptr::null_mut(),
            );
            #[cfg(not(windows))]
            let program = Py_DecodeLocale(c"pyflow.so".as_ptr(), ptr::null_mut());
            if !program.is_null() {
                // PyConfig.program_name 是 wchar_t*；偏移由 CPython 头文件固定。
                // 直接通过配置结构体的已知字段访问风险高，因此使用 C 辅助函数设置。
                pyflow_config_set_program_name(config_ptr, program);
            }

            // Android：isolated 配置默认忽略 PYTHONHOME/PYTHONPATH；
            // 在初始化前由 C 辅助函数把宿主 setenv 的值写入 config。
            // 仅编译验证，未在设备上验证。
            #[cfg(not(windows))]
            pyflow_config_apply_android_env(config_ptr);

            let status = Py_InitializeFromConfig(config_ptr);
            // PyConfig_Clear 会释放 program_name，不能在此之后再 PyMem_RawFree。
            PyConfig_Clear(config_ptr);
            if status._type != 0 {
                let msg = if status._err_msg.is_null() {
                    "Py_InitializeFromConfig 失败".to_string()
                } else {
                    CStr::from_ptr(status._err_msg).to_string_lossy().into_owned()
                };
                return Err(msg);
            }
            if Py_IsInitialized() == 0 {
                return Err("Py_InitializeFromConfig 后 Py_IsInitialized=0".to_string());
            }

            let globals = PyDict_New();
            if globals.is_null() {
                return Err("持久 globals dict 创建失败".to_string());
            }
            let name = PyUnicode_FromString(c"__main__".as_ptr());
            if name.is_null() {
                Py_DecRef(globals);
                return Err("创建 __main__ 失败".to_string());
            }
            if PyDict_SetItemString(globals, c"__name__".as_ptr(), name) != 0 {
                Py_DecRef(name);
                Py_DecRef(globals);
                return Err("设置 __name__ 失败".to_string());
            }
            Py_DecRef(name);
            MAIN_GLOBALS = globals;

            // 兼容旧动态 Python 后端的全局 `log(...)`：脚本（如管道小鸟
            // player.py）直接调用 log，而不是 becf.log。把模块函数注入持久
            // globals；失败不阻断初始化，脚本仍可用 becf.log。
            let prelude = c"from becf import log\n";
            let pre = PyRun_StringFlags(
                prelude.as_ptr(),
                257, // Py_file_input
                globals,
                globals,
                ptr::null_mut(),
            );
            if !pre.is_null() {
                Py_DecRef(pre);
            } else {
                // 清掉可能的 ImportError，避免污染后续首个脚本。
                PyErr_Clear();
            }

            // 主线程释放 GIL；后续每次调用由 GilGuard 重新获取。
            MAIN_THREAD_STATE = PyEval_SaveThread();
        }
        Ok(())
    });
    result.clone()
}

#[cfg(windows)]
extern "C" {
    fn pyflow_config_set_program_name(config: *mut PyConfig, name: *mut u16);
    fn pyflow_config_set_site_import(config: *mut PyConfig, enabled: c_int);
}

#[cfg(not(windows))]
extern "C" {
    fn pyflow_config_set_program_name(config: *mut PyConfig, name: *mut c_void);
    fn pyflow_config_set_site_import(config: *mut PyConfig, enabled: c_int);
    fn pyflow_config_apply_android_env(config: *mut PyConfig);
}

fn set_out(out: *mut *mut c_char, text: &str) {
    if out.is_null() {
        return;
    }
    unsafe {
        let old = *out;
        if !old.is_null() {
            LocalFree(old as *mut c_void);
            *out = ptr::null_mut();
        }
        let c = match CString::new(text) {
            Ok(c) => c,
            Err(_) => CString::new("pyflow: invalid NUL in output").unwrap(),
        };
        let p = LocalAlloc(LMEM_FIXED, c.as_bytes().len() + 1) as *mut c_char;
        if p.is_null() {
            return;
        }
        ptr::copy_nonoverlapping(c.as_ptr(), p, c.as_bytes().len() + 1);
        *out = p;
    }
}

unsafe fn format_traceback(
    typ: *mut PyObject,
    value: *mut PyObject,
    tb: *mut PyObject,
) -> Option<String> {
    if typ.is_null() || value.is_null() {
        return None;
    }
    let traceback_mod = PyImport_ImportModule(c"traceback".as_ptr());
    if traceback_mod.is_null() {
        PyErr_Clear();
        return None;
    }
    let format_exc = PyObject_GetAttrString(traceback_mod, c"format_exception".as_ptr());
    if format_exc.is_null() {
        PyErr_Clear();
        Py_DecRef(traceback_mod);
        return None;
    }

    let args = PyTuple_New(3);
    if args.is_null() {
        PyErr_Clear();
        Py_DecRef(format_exc);
        Py_DecRef(traceback_mod);
        return None;
    }
    // PyTuple_SetItem 窃取引用；先 IncRef，原始 typ/value/tb 仍由 py_error 释放。
    Py_IncRef(typ);
    Py_IncRef(value);
    if !tb.is_null() {
        Py_IncRef(tb);
    }
    let tb_arg = if tb.is_null() { ptr::null_mut() } else { tb };
    // 三个槽位都要尝试写入（不要短路），否则后面的 IncRef 会漏引用。
    let rc0 = PyTuple_SetItem(args, 0, typ);
    let rc1 = PyTuple_SetItem(args, 1, value);
    let rc2 = PyTuple_SetItem(args, 2, tb_arg);
    if rc0 != 0 || rc1 != 0 || rc2 != 0 {
        PyErr_Clear();
        Py_DecRef(args);
        Py_DecRef(format_exc);
        Py_DecRef(traceback_mod);
        return None;
    }

    let lines = PyObject_CallObject(format_exc, args);
    Py_DecRef(args);
    Py_DecRef(format_exc);
    Py_DecRef(traceback_mod);
    if lines.is_null() {
        PyErr_Clear();
        return None;
    }

    let mut out = String::new();
    let count = PySequence_Size(lines);
    for i in 0..count.max(0) {
        let line = PySequence_GetItem(lines, i);
        if line.is_null() {
            PyErr_Clear();
            continue;
        }
        let raw = PyUnicode_AsUTF8(line);
        if !raw.is_null() {
            out.push_str(&CStr::from_ptr(raw).to_string_lossy());
        }
        Py_DecRef(line);
    }
    Py_DecRef(lines);
    if out.trim().is_empty() { None } else { Some(out) }
}

unsafe fn attr_string(obj: *mut PyObject, name: &str) -> Option<String> {
    let attr = PyObject_GetAttrString(obj, CString::new(name).ok()?.as_ptr());
    if attr.is_null() {
        PyErr_Clear();
        return None;
    }
    let raw = PyUnicode_AsUTF8(attr);
    let text = if raw.is_null() {
        PyErr_Clear();
        None
    } else {
        Some(CStr::from_ptr(raw).to_string_lossy().into_owned())
    };
    Py_DecRef(attr);
    text
}

unsafe fn attr_long(obj: *mut PyObject, name: &str) -> Option<c_long> {
    let attr = PyObject_GetAttrString(obj, CString::new(name).ok()?.as_ptr());
    if attr.is_null() {
        PyErr_Clear();
        return None;
    }
    let value = PyLong_AsLong(attr);
    if value == -1 && !PyErr_Occurred().is_null() {
        PyErr_Clear();
        Py_DecRef(attr);
        return None;
    }
    Py_DecRef(attr);
    Some(value)
}

/// 不依赖 traceback 模块的兜底栈格式化：直接读 tb_frame/f_code 的文件名、行号、函数名。
/// 即使冻结标准库缺少 traceback，也必须保留 GAP-3 要求的 filename:lineno。
unsafe fn manual_traceback(
    typ: *mut PyObject,
    value: *mut PyObject,
    tb: *mut PyObject,
) -> Option<String> {
    let mut frames = String::new();
    let mut current = tb;
    while !current.is_null() {
        let line = attr_long(current, "tb_lineno").unwrap_or(0);
        let frame = PyObject_GetAttrString(current, c"tb_frame".as_ptr());
        let (filename, function) = if frame.is_null() {
            PyErr_Clear();
            (None, None)
        } else {
            let code = PyObject_GetAttrString(frame, c"f_code".as_ptr());
            let pair = if code.is_null() {
                PyErr_Clear();
                (None, None)
            } else {
                let filename = attr_string(code, "co_filename");
                let function = attr_string(code, "co_name");
                Py_DecRef(code);
                (filename, function)
            };
            Py_DecRef(frame);
            pair
        };

        if let (Some(filename), Some(function)) = (filename, function) {
            frames.push_str(&format!(
                "  File \"{filename}\", line {line}, in {function}\n"
            ));
        }

        let next = PyObject_GetAttrString(current, c"tb_next".as_ptr());
        if current != tb {
            Py_DecRef(current);
        }
        if next.is_null() {
            PyErr_Clear();
            break;
        }
        current = next;
    }

    let message = if value.is_null() {
        String::new()
    } else {
        let s = PyObject_Str(value);
        if s.is_null() {
            PyErr_Clear();
            String::new()
        } else {
            let raw = PyUnicode_AsUTF8(s);
            let text = if raw.is_null() {
                PyErr_Clear();
                String::new()
            } else {
                CStr::from_ptr(raw).to_string_lossy().into_owned()
            };
            Py_DecRef(s);
            text
        }
    };
    let type_name = if typ.is_null() {
        None
    } else {
        attr_string(typ, "__name__")
    };

    if frames.is_empty() && message.is_empty() && type_name.is_none() {
        return None;
    }

    let mut out = String::from("Traceback (most recent call last):\n");
    out.push_str(&frames);
    if let Some(type_name) = type_name {
        out.push_str(&type_name);
        if !message.is_empty() {
            out.push_str(": ");
            out.push_str(&message);
        }
        out.push('\n');
    } else if !message.is_empty() {
        out.push_str(&message);
        out.push('\n');
    }
    Some(out)
}

fn py_error() -> String {
    unsafe {
        let mut typ = ptr::null_mut();
        let mut value = ptr::null_mut();
        let mut tb = ptr::null_mut();
        PyErr_Fetch(&mut typ, &mut value, &mut tb);
        if typ.is_null() && value.is_null() {
            return "Python 执行失败，但未取得异常对象".to_string();
        }
        PyErr_NormalizeException(&mut typ, &mut value, &mut tb);
        // 异常已通过引用取出；导入 traceback 前必须清掉当前错误指示，
        // 否则 PyImport_ImportModule 可能因“已有异常”而失败并退化为只有消息。
        PyErr_Clear();

        let traceback = format_traceback(typ, value, tb)
            .or_else(|| manual_traceback(typ, value, tb));
        let message = if let Some(text) = traceback {
            text
        } else {
            let mut fallback = String::new();
            if !value.is_null() {
                let s = PyObject_Str(value);
                if !s.is_null() {
                    let raw = PyUnicode_AsUTF8(s);
                    if !raw.is_null() {
                        fallback = CStr::from_ptr(raw).to_string_lossy().into_owned();
                    }
                    Py_DecRef(s);
                }
            }
            if fallback.trim().is_empty() && !typ.is_null() {
                let s = PyObject_Str(typ);
                if !s.is_null() {
                    let raw = PyUnicode_AsUTF8(s);
                    if !raw.is_null() {
                        fallback = CStr::from_ptr(raw).to_string_lossy().into_owned();
                    }
                    Py_DecRef(s);
                }
            }
            fallback
        };

        if !typ.is_null() {
            Py_DecRef(typ);
        }
        if !value.is_null() {
            Py_DecRef(value);
        }
        if !tb.is_null() {
            Py_DecRef(tb);
        }
        if message.trim().is_empty() {
            "Python 异常（无法提取文本）".to_string()
        } else {
            message
        }
    }
}

fn json_dumps(obj: *mut PyObject) -> Result<String, String> {
    unsafe {
        let json = PyImport_ImportModule(c"json".as_ptr());
        if json.is_null() {
            return Err(py_error());
        }
        let dumps = PyObject_GetAttrString(json, c"dumps".as_ptr());
        if dumps.is_null() {
            Py_DecRef(json);
            return Err(py_error());
        }
        let args = PyTuple_New(1);
        if args.is_null() {
            Py_DecRef(dumps);
            Py_DecRef(json);
            return Err(py_error());
        }
        // PyTuple_SetItem 会窃取 obj 的引用；这里先补一次，让引用仍归调用方所有。
        // 旧实现在这里直接窃取，调用方随后照常 Py_DecRef(value)，等于每次序列化
        // 多扣一次返回值引用：返回 None 时把 Py_None 计数逐次扣到 0，触发
        // `Fatal Python error: none_dealloc`（Play 长跑约 500 帧炸）。
        Py_IncRef(obj);
        if PyTuple_SetItem(args, 0, obj) != 0 {
            Py_DecRef(obj);
            Py_DecRef(args);
            Py_DecRef(dumps);
            Py_DecRef(json);
            return Err(py_error());
        }
        let result = PyObject_CallObject(dumps, args);
        Py_DecRef(args);
        Py_DecRef(dumps);
        Py_DecRef(json);
        if result.is_null() {
            return Err(py_error());
        }
        let raw = PyUnicode_AsUTF8(result);
        let text = if raw.is_null() {
            "null".to_string()
        } else {
            CStr::from_ptr(raw).to_string_lossy().into_owned()
        };
        Py_DecRef(result);
        Ok(text)
    }
}

fn contains_top_level_return(source: &str) -> bool {
    // 只认列 0 的 return；函数/方法体内的 return 有缩进，不能把整段脚本再包一层，
    // 否则 def 会变成包装函数的局部变量，事件扫描和后续调用都看不到。
    source.lines().any(|line| {
        let is_indented = line.starts_with(' ') || line.starts_with('\t');
        !is_indented
            && (line.starts_with("return ")
                || line == "return"
                || line.starts_with("return\t"))
    })
}

fn wrap_return_function(source: &str) -> String {
    let mut out = String::from("def __becf_eval__():\n");
    for line in source.lines() {
        if line.trim().is_empty() {
            out.push('\n');
        } else {
            out.push_str("    ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

unsafe fn compile_and_eval(
    source: &str,
    filename: &str,
    mode: c_int,
    globals: *mut PyObject,
) -> Result<*mut PyObject, String> {
    let source_c = CString::new(source).map_err(|_| "源码含 NUL".to_string())?;
    let file_c = CString::new(filename).map_err(|_| "文件名含 NUL".to_string())?;
    let mut flags = PyCompilerFlags { cf_flags: 0 };
    let code = Py_CompileStringExFlags(
        source_c.as_ptr(),
        file_c.as_ptr(),
        mode,
        &mut flags,
        -1,
    );
    if code.is_null() {
        return Err(py_error());
    }
    let value = PyEval_EvalCode(code, globals, globals);
    Py_DecRef(code);
    if value.is_null() {
        return Err(py_error());
    }
    Ok(value)
}

fn run_wrapped_return(
    source: &str,
    filename: &str,
    globals: *mut PyObject,
) -> Result<String, String> {
    let wrapped = wrap_return_function(source);

    unsafe {
        let compiled = compile_and_eval(&wrapped, filename, PY_FILE_INPUT, globals)?;
        Py_DecRef(compiled);

        // 模块全局字典用 item 访问；PyObject_GetAttrString 不会查 dict 键。
        let fn_obj = PyDict_GetItemString(globals, c"__becf_eval__".as_ptr());
        if fn_obj.is_null() {
            return Err(py_error());
        }
        let value = PyObject_CallObject(fn_obj, ptr::null_mut());
        if value.is_null() {
            return Err(py_error());
        }
        // json_dumps 不再窃取引用，调用方必须自己释放。
        let json = json_dumps(value);
        Py_DecRef(value);
        json
    }
}

#[cfg(windows)]
unsafe fn current_thread_ident() -> c_ulong {
    GetCurrentThreadId() as c_ulong
}

#[cfg(not(windows))]
unsafe fn current_thread_ident() -> c_ulong {
    pthread_self()
}

fn spawn_timeout_watchdog() -> Option<Arc<AtomicBool>> {
    let ms = std::env::var("BECF_PY_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if ms == 0 {
        return None;
    }
    let done = Arc::new(AtomicBool::new(false));
    let done_thread = done.clone();
    let thread_id = unsafe { current_thread_ident() };
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(ms));
        if !done_thread.load(Ordering::Acquire) {
            unsafe {
                // 异步注入 TimeoutError；CPython 会在下一条字节码处抛出。
                PyThreadState_SetAsyncExc(thread_id as c_ulong, PyExc_TimeoutError);
            }
        }
    });
    Some(done)
}

struct TimeoutGuard(Option<Arc<AtomicBool>>);

impl Drop for TimeoutGuard {
    fn drop(&mut self) {
        if let Some(done) = &self.0 {
            done.store(true, Ordering::Release);
        }
    }
}

fn run_source_inner(source: &str, filename: &str, mode: c_int) -> Result<String, String> {
    let _gil = GilGuard::acquire();
    let _timeout_guard = TimeoutGuard(spawn_timeout_watchdog());

    unsafe {
        let globals = MAIN_GLOBALS;
        if globals.is_null() {
            return Err("pyflow 尚未初始化：MAIN_GLOBALS 为空".to_string());
        }

        // 每次执行更新 __file__，让 traceback 保留真实脚本名。
        if let Ok(file_value) = CString::new(filename) {
            let file_obj = PyUnicode_FromString(file_value.as_ptr());
            if !file_obj.is_null() {
                let _ = PyDict_SetItemString(globals, c"__file__".as_ptr(), file_obj);
                Py_DecRef(file_obj);
            }
        }

        if mode == PY_EVAL_INPUT {
            match compile_and_eval(source, filename, PY_EVAL_INPUT, globals) {
                Ok(value) => {
                    let json = json_dumps(value);
                    Py_DecRef(value);
                    json
                }
                Err(first_error) => {
                    // 兼容宿主既有的 `return 1+2` 内嵌写法：先按表达式失败，再包成函数体。
                    if contains_top_level_return(source) {
                        let _ = first_error;
                        run_wrapped_return(source, filename, globals)
                    } else {
                        // eval 只接受单个表达式；import/赋值/循环等多语句片段按 file 模式执行。
                        // 若源码本身有语法错误，file 模式会返回同样的编译错误。
                        match compile_and_eval(source, filename, PY_FILE_INPUT, globals) {
                            Ok(value) => {
                                let json = json_dumps(value);
                                Py_DecRef(value);
                                json
                            }
                            Err(second_error) => Err(second_error),
                        }
                    }
                }
            }
        } else if contains_top_level_return(source) {
            run_wrapped_return(source, filename, globals)
        } else {
            let value = compile_and_eval(source, filename, mode, globals)?;
            Py_DecRef(value);
            Ok("null".to_string())
        }
    }
}

fn parse_pybe_body(data: &[u8]) -> Result<&[u8], String> {
    const MAGIC: &[u8; 8] = b"PYBE01\x00\x00";
    if data.len() < 68 || &data[..8] != MAGIC {
        return Err("PYBE 魔数错误或容器过短".to_string());
    }
    let body_len = u64::from_le_bytes(data[60..68].try_into().unwrap()) as usize;
    let body_end = 68usize.checked_add(body_len).ok_or("PYBE body_len 溢出")?;
    if body_end + 4 > data.len() {
        return Err("PYBE body 或 CRC 越界".to_string());
    }
    Ok(&data[68..body_end])
}

#[no_mangle]
pub extern "C" fn pyflow_version() -> *const c_char {
    c"1.0.0 abi3.11-becf1".as_ptr()
}

#[no_mangle]
pub extern "C" fn pyflow_init() -> c_int {
    match init_python() {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

#[no_mangle]
pub extern "C" fn pyflow_run_source(
    src: *const c_char,
    filename: *const c_char,
    mode: c_int,
    out_err: *mut *mut c_char,
) -> c_int {
    if src.is_null() || out_err.is_null() {
        return -1;
    }
    let source = unsafe { CStr::from_ptr(src).to_string_lossy().into_owned() };
    let file = if filename.is_null() {
        "<pyflow>".to_string()
    } else {
        unsafe { CStr::from_ptr(filename).to_string_lossy().into_owned() }
    };

    if let Err(e) = init_python() {
        set_out(out_err, &e);
        return -1;
    }

    match run_source_inner(&source, &file, mode) {
        Ok(json) => {
            set_out(out_err, &json);
            0
        }
        Err(e) => {
            set_out(out_err, &e);
            -1
        }
    }
}

#[no_mangle]
pub extern "C" fn pyflow_run_pybe(
    path_or_blob: *const c_char,
    len: usize,
    out_err: *mut *mut c_char,
) -> c_int {
    if path_or_blob.is_null() || out_err.is_null() {
        return -1;
    }

    let data: Vec<u8> = if len == 0 {
        let path = unsafe { CStr::from_ptr(path_or_blob) }.to_string_lossy();
        match std::fs::read(path.as_ref()) {
            Ok(b) => b,
            Err(e) => {
                set_out(out_err, &format!("读取 .pybe 失败: {e}"));
                return -1;
            }
        }
    } else {
        unsafe { std::slice::from_raw_parts(path_or_blob as *const u8, len).to_vec() }
    };

    let body = match parse_pybe_body(&data) {
        Ok(b) => b,
        Err(e) => {
            set_out(out_err, &e);
            return -1;
        }
    };
    let source = std::str::from_utf8(body).ok();
    if source.is_none() {
        if let Err(e) = init_python() {
            set_out(out_err, &e);
            return -1;
        }
        let _gil = GilGuard::acquire();
        let _timeout_guard = TimeoutGuard(spawn_timeout_watchdog());
        unsafe {
            let globals = MAIN_GLOBALS;
            if globals.is_null() {
                set_out(out_err, "pyflow 尚未初始化：MAIN_GLOBALS 为空");
                return -1;
            }
            let code = PyMarshal_ReadObjectFromString(body.as_ptr() as *const c_char, body.len() as isize);
            if code.is_null() {
                set_out(out_err, &py_error());
                return -1;
            }
            let value = PyEval_EvalCode(code, globals, globals);
            Py_DecRef(code);
            if value.is_null() {
                set_out(out_err, &py_error());
                return -1;
            }
            let json = match json_dumps(value) {
                Ok(j) => j,
                Err(e) => {
                    Py_DecRef(value);
                    set_out(out_err, &e);
                    return -1;
                }
            };
            Py_DecRef(value);
            set_out(out_err, &json);
            return 0;
        }
    }

    if let Err(e) = init_python() {
        set_out(out_err, &e);
        return -1;
    }

    match run_source_inner(source.unwrap(), "<pybe>", PY_FILE_INPUT) {
        Ok(json) => {
            set_out(out_err, &json);
            0
        }
        Err(e) => {
            set_out(out_err, &e);
            -1
        }
    }
}

#[no_mangle]
pub extern "C" fn pyflow_register_host(vtable: *const c_void) -> c_int {
    native::register_host(vtable)
}

#[no_mangle]
pub extern "C" fn pyflow_shutdown() {
    if INIT.get().is_some() {
        unsafe {
            // 主线程在 init 后释放了 GIL；Finalize 前必须重新取得。
            let state = PyGILState_Ensure();
            let _ = Py_FinalizeEx();
            // Finalize 后不能再 Release：解释器和 GIL 已销毁。
            let _ = state;
        }
    }
}
