//! CPython 3.11 嵌入 FFI（零第三方依赖：kernel32 动态加载 `python311.dll`）。
//!
//! 为什么不用 `libloading`：`becf-script/Cargo.toml` 本轮不改（主控独占依赖面），
//! Rust std 在 Windows 默认链接 kernel32，`LoadLibraryExW/GetProcAddress` 足够。
//!
//! 运行时定位（见 [`crate::pyhost::runtime_home`]）：
//! 1. 环境变量 `BECF_PYTHON_HOME`；
//! 2. `<exe目录>/runtime/python`（dist 分发布局）；
//! 3. 开发态 `<cwd|exe>/third_party/python/3.11.9`。
//!
//! 初始化口径（任务允许的第二种）：`Py_Initialize` + `PySys_SetPath`。
//! 官方 embeddable 包自带 `python311._pth`（`import site` 被注释），
//! 因此 site 自动禁用、`sys.path` 只含 `python311.zip` 与解包目录，等价 isolated。
//!
//! 所有符号在首次使用前一次性解析；`PyApi` 全局只初始化一次（GIL 单线程模型）。

#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::{c_char, c_int, c_ulong, c_void, CString, OsStr};
use std::os::raw::c_long;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Python 对象不透明类型（只当指针用）。
#[repr(C)]
pub struct PyObject {
    _private: [u8; 0],
}

#[repr(C)]
pub struct PyCompilerFlags {
    pub cf_flags: c_int,
    /// Python 3.8+ 新增；3.11 为 2 个 int（8 字节），缺省 0 表示用当前版本。
    pub cf_feature_version: c_int,
}

impl PyCompilerFlags {
    pub fn zero() -> Self {
        // 与官方 `_PyCompilerFlags_INIT` 一致：feature_version=PY_MINOR_VERSION(11)。
        Self {
            cf_flags: 0,
            cf_feature_version: 11,
        }
    }
}

#[repr(C)]
pub struct PyMethodDef {
    pub ml_name: *const c_char,
    pub ml_meth: Option<unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject>,
    pub ml_flags: c_int,
    pub ml_doc: *const c_char,
}

// 方法表只含静态字符串指针与函数指针，跨线程共享安全（GIL 串行化调用）。
unsafe impl Sync for PyMethodDef {}

#[repr(C)]
pub struct PyObjectHead {
    pub ob_refcnt: isize,
    pub ob_type: *mut c_void,
}

#[repr(C)]
pub struct PyModuleDef_Base {
    pub ob_base: PyObjectHead,
    pub m_init: *mut c_void,
    pub m_index: isize,
    pub m_copy: *mut c_void,
}

#[repr(C)]
pub struct PyModuleDef {
    pub m_base: PyModuleDef_Base,
    pub m_name: *const c_char,
    pub m_doc: *const c_char,
    pub m_size: isize,
    pub m_methods: *mut PyMethodDef,
    /// Python 3.5+ 的模块槽位（`PyModuleDef_Slot*`）；单阶段初始化不用，置 null。
    /// 注意：3.11 中该字段位于 m_methods 与 m_reload 之间，漏写会导致后续字段整体错位。
    pub m_slots: *mut c_void,
    pub m_reload: *mut c_void,
    pub m_traverse: *mut c_void,
    pub m_clear: *mut c_void,
    pub m_free: *mut c_void,
}

/// METH_VARARGS：`f(self, args_tuple)`。
pub const METH_VARARGS: c_int = 0x0001;

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryExW(
        lp_lib_file_name: *const u16,
        h_file: *mut c_void,
        dw_flags: u32,
    ) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *mut c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> c_int;
    /// 取当前 OS 线程 ID（Windows DWORD = u32），供 PyThreadState_SetAsyncExc 定位目标线程。
    pub(crate) fn GetCurrentThreadId() -> u32;
}

/// LOAD_WITH_ALTERED_SEARCH_PATH：让 python311.dll 同目录的 vcruntime140.dll 可被解析。
const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;

/// 已解析的 CPython C API 函数表。
pub struct PyApi {
    _hmodule: *mut c_void,
    /// `Py_InitializeEx(flags)`：flags=0 不注册信号处理器，避免抢宿主（游戏/测试）信号。
    pub Py_InitializeEx: unsafe extern "C" fn(c_int),
    pub Py_IsInitialized: unsafe extern "C" fn() -> c_int,
    /// 初始化冒烟后释放主线程 GIL；之后每次进入 Python 由 GilGuard 独立 Ensure/Release。
    pub PyEval_SaveThread: unsafe extern "C" fn() -> *mut c_void,
    pub PySys_SetPath: Option<unsafe extern "C" fn(*const u16)>,
    pub PyRun_StringFlags: unsafe extern "C" fn(
        *const c_char,
        c_int,
        *mut PyObject,
        *mut PyObject,
        *mut PyCompilerFlags,
    ) -> *mut PyObject,
    pub PyRun_SimpleStringFlags:
        unsafe extern "C" fn(*const c_char, *mut PyCompilerFlags) -> c_int,
    /// 3.11 中 `Py_CompileStringFlags` 是宏，实际导出为 5 参
    /// `Py_CompileStringExFlags(str, file, start, flags, optimize)`。
    pub Py_CompileStringExFlags: unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        c_int,
        *mut PyCompilerFlags,
        c_int,
    ) -> *mut PyObject,
    pub PyEval_EvalCode: unsafe extern "C" fn(
        *mut PyObject,
        *mut PyObject,
        *mut PyObject,
    ) -> *mut PyObject,
    /// `.pybe` 真字节码：marshal 序列化/反序列化 code object。
    pub PyMarshal_ReadObjectFromString:
        unsafe extern "C" fn(*const c_char, isize) -> *mut PyObject,
    pub PyMarshal_WriteObjectToString:
        unsafe extern "C" fn(*mut PyObject, c_int) -> *mut PyObject,
    pub PyBytes_AsString: unsafe extern "C" fn(*mut PyObject) -> *const c_char,
    pub PyBytes_Size: unsafe extern "C" fn(*mut PyObject) -> isize,

    pub PyErr_Fetch: unsafe extern "C" fn(
        *mut *mut PyObject,
        *mut *mut PyObject,
        *mut *mut PyObject,
    ),
    pub PyErr_NormalizeException:
        unsafe extern "C" fn(*mut *mut PyObject, *mut *mut PyObject, *mut *mut PyObject),
    pub PyErr_Clear: unsafe extern "C" fn(),
    pub PyErr_Occurred: unsafe extern "C" fn() -> *mut PyObject,
    pub PyErr_SetString:
        unsafe extern "C" fn(*mut PyObject, *const c_char),
    pub PyErr_SetInterrupt: unsafe extern "C" fn(),
    /// 向指定 OS 线程异步注入异常（绕过信号处理器；initsigs=0 时唯一可靠的打断手段）。
    /// 调用方须持有 GIL；返回 1=已投递，0=未找到线程，-1=出错。
    pub PyThreadState_SetAsyncExc:
        unsafe extern "C" fn(c_ulong, *mut PyObject) -> c_int,

    pub PyObject_Str: unsafe extern "C" fn(*mut PyObject) -> *mut PyObject,
    pub PyObject_GetAttrString:
        unsafe extern "C" fn(*mut PyObject, *const c_char) -> *mut PyObject,
    pub PyObject_SetAttrString:
        unsafe extern "C" fn(*mut PyObject, *const c_char, *mut PyObject) -> c_int,
    pub PyObject_HasAttrString:
        unsafe extern "C" fn(*mut PyObject, *const c_char) -> c_int,
    pub PyException_GetTraceback:
        unsafe extern "C" fn(*mut PyObject) -> *mut PyObject,

    // 注意：CPython 3.11 中 PyLong_Check/PyBool_Check/.../PyObject_TypeCheck
    // 都是宏，不导出函数符号；改为解析类型对象数据符号 + 导出的 PyType_IsSubtype，
    // 并直接读对象头 ob_type。
    pub PyType_IsSubtype:
        unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    pub PyLong_Type: *mut c_void,
    pub PyBool_Type: *mut c_void,
    pub PyFloat_Type: *mut c_void,
    pub PyUnicode_Type: *mut c_void,
    pub PyList_Type: *mut c_void,
    pub PyTuple_Type: *mut c_void,
    pub PyDict_Type: *mut c_void,

    pub PyLong_AsLongLong: unsafe extern "C" fn(*mut PyObject) -> i64,
    pub PyLong_AsDouble: unsafe extern "C" fn(*mut PyObject) -> f64,
    pub PyLong_FromLongLong: unsafe extern "C" fn(i64) -> *mut PyObject,
    pub PyFloat_AsDouble: unsafe extern "C" fn(*mut PyObject) -> f64,
    pub PyFloat_FromDouble: unsafe extern "C" fn(f64) -> *mut PyObject,
    pub PyBool_FromLong: unsafe extern "C" fn(c_long) -> *mut PyObject,
    pub PyUnicode_AsUTF8AndSize:
        unsafe extern "C" fn(*mut PyObject, *mut isize) -> *const c_char,
    pub PyUnicode_FromStringAndSize:
        unsafe extern "C" fn(*const c_char, isize) -> *mut PyObject,

    pub PyList_New: unsafe extern "C" fn(isize) -> *mut PyObject,
    pub PyList_SetItem:
        unsafe extern "C" fn(*mut PyObject, isize, *mut PyObject) -> c_int,
    pub PyList_Size: unsafe extern "C" fn(*mut PyObject) -> isize,
    pub PyList_GetItem:
        unsafe extern "C" fn(*mut PyObject, isize) -> *mut PyObject,
    pub PyTuple_Size: unsafe extern "C" fn(*mut PyObject) -> isize,
    pub PyTuple_New: unsafe extern "C" fn(isize) -> *mut PyObject,
    pub PyTuple_SetItem:
        unsafe extern "C" fn(*mut PyObject, isize, *mut PyObject) -> c_int,
    pub PyTuple_GetItem:
        unsafe extern "C" fn(*mut PyObject, isize) -> *mut PyObject,

    pub PyDict_New: unsafe extern "C" fn() -> *mut PyObject,
    pub PyDict_SetItemString:
        unsafe extern "C" fn(*mut PyObject, *const c_char, *mut PyObject) -> c_int,
    pub PyDict_SetItem:
        unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> c_int,
    pub PyDict_Next: unsafe extern "C" fn(
        *mut PyObject,
        *mut isize,
        *mut *mut PyObject,
        *mut *mut PyObject,
    ) -> c_int,
    pub PyDict_GetItemString:
        unsafe extern "C" fn(*mut PyObject, *const c_char) -> *mut PyObject,

    pub Py_IncRef: unsafe extern "C" fn(*mut PyObject),
    pub Py_DecRef: unsafe extern "C" fn(*mut PyObject),
    pub PyCallable_Check: unsafe extern "C" fn(*mut PyObject) -> c_int,
    pub PyObject_CallObject:
        unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject,

    pub PyGILState_Ensure: unsafe extern "C" fn() -> c_int,
    pub PyGILState_Release: unsafe extern "C" fn(c_int),

    pub PyImport_AppendInittab: unsafe extern "C" fn(
        *const c_char,
        Option<unsafe extern "C" fn() -> *mut PyObject>,
    ) -> c_int,
    pub PyImport_ImportModule:
        unsafe extern "C" fn(*const c_char) -> *mut PyObject,
    /// 3.11 中 `PyModule_Create` 是宏，实际导出 `PyModule_Create2(def, api_version)`。
    /// 内置模块（经 PyImport_AppendInittab 登记）必须用它：它会调用
    /// `PyModuleDef_Init`、挂方法、设置 `md_def`，导入机制 fixup 才能正确注册。
    pub PyModule_Create2:
        unsafe extern "C" fn(*mut PyModuleDef, c_int) -> *mut PyObject,
    /// 运行时新建裸模块（无 PyModuleDef）；仅特殊场景使用，内置 inittab 模块不要用。
    pub PyModule_New: unsafe extern "C" fn(*const c_char) -> *mut PyObject,
    pub PyModule_AddFunctions:
        unsafe extern "C" fn(*mut PyObject, *mut PyMethodDef) -> c_int,
    pub PyModule_GetDict: unsafe extern "C" fn(*mut PyObject) -> *mut PyObject,
    pub PyCFunction_NewEx: unsafe extern "C" fn(
        *mut PyMethodDef,
        *mut PyObject,
        *mut PyObject,
    ) -> *mut PyObject,

    /// `_Py_NoneStruct` 数据符号的地址即 `Py_None` 指针。
    pub Py_None: *mut PyObject,
    /// `PyExc_RuntimeError` 数据符号。
    pub PyExc_RuntimeError: *mut PyObject,
    /// `PyExc_TimeoutError` 数据符号（看门狗异步注入用）。
    pub PyExc_TimeoutError: *mut PyObject,
}

// 函数指针与裸指针在 GIL 保护下使用；进程内单线程脚本模型，标记 Send/Sync 仅为 OnceLock。
unsafe impl Send for PyApi {}
unsafe impl Sync for PyApi {}

impl PyApi {
    unsafe fn sym<T>(h: *mut c_void, name: &str) -> Result<T, String> {
        let cname = CString::new(name).map_err(|e| e.to_string())?;
        let p = GetProcAddress(h, cname.as_ptr() as *const u8);
        if p.is_null() {
            return Err(format!("python311.dll 缺少导出符号 {name}"));
        }
        Ok(std::mem::transmute_copy(&p))
    }

    /// 解析「数据符号」：`GetProcAddress` 返回的是变量地址，需再解引用一次
    /// 才能拿到变量里存的 `PyObject*`。典型：`PyExc_RuntimeError` 是
    /// `PyObject* PyExc_RuntimeError` 变量（而 `_Py_NoneStruct` 是结构体本身，
    /// 其地址即对象，那种用 [`Self::sym`] 即可）。
    unsafe fn data_obj(h: *mut c_void, name: &str) -> Result<*mut PyObject, String> {
        let addr = Self::sym::<*const *mut PyObject>(h, name)?;
        if addr.is_null() {
            return Err(format!("{name} 数据符号地址为空"));
        }
        let obj = *addr;
        if obj.is_null() {
            return Err(format!("{name} 变量值为空（解释器可能尚未初始化）"));
        }
        Ok(obj)
    }

    fn load(home: &Path) -> Result<PyApi, String> {
        let dll_path = home.join("python311.dll");
        if !dll_path.is_file() {
            return Err(format!("未找到 {}", dll_path.display()));
        }
        let wide: Vec<u16> = dll_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let h = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
        if h.is_null() {
            return Err(format!(
                "LoadLibraryExW 失败（{}），可能缺少 vcruntime140.dll 或位数不符",
                dll_path.display()
            ));
        }
        unsafe {
            // 直接按字段期望类型推断 T（闭包不能泛型多态）。
            Ok(PyApi {
                _hmodule: h,
                Py_InitializeEx: PyApi::sym(h, "Py_InitializeEx")?,
                Py_IsInitialized: PyApi::sym(h, "Py_IsInitialized")?,
                PyEval_SaveThread: PyApi::sym(h, "PyEval_SaveThread")?,
                PySys_SetPath: PyApi::sym(h, "PySys_SetPath").ok(),
                PyRun_StringFlags: PyApi::sym(h, "PyRun_StringFlags")?,
                PyRun_SimpleStringFlags: PyApi::sym(h, "PyRun_SimpleStringFlags")?,
                Py_CompileStringExFlags: PyApi::sym(h, "Py_CompileStringExFlags")?,
                PyEval_EvalCode: PyApi::sym(h, "PyEval_EvalCode")?,
                PyMarshal_ReadObjectFromString:
                    PyApi::sym(h, "PyMarshal_ReadObjectFromString")?,
                PyMarshal_WriteObjectToString:
                    PyApi::sym(h, "PyMarshal_WriteObjectToString")?,
                PyBytes_AsString: PyApi::sym(h, "PyBytes_AsString")?,
                PyBytes_Size: PyApi::sym(h, "PyBytes_Size")?,
                PyErr_Fetch: PyApi::sym(h, "PyErr_Fetch")?,
                PyErr_NormalizeException: PyApi::sym(h, "PyErr_NormalizeException")?,
                PyErr_Clear: PyApi::sym(h, "PyErr_Clear")?,
                PyErr_Occurred: PyApi::sym(h, "PyErr_Occurred")?,
                PyErr_SetString: PyApi::sym(h, "PyErr_SetString")?,
                PyErr_SetInterrupt: PyApi::sym(h, "PyErr_SetInterrupt")?,
                PyThreadState_SetAsyncExc:
                    PyApi::sym(h, "PyThreadState_SetAsyncExc")?,
                PyObject_Str: PyApi::sym(h, "PyObject_Str")?,
                PyObject_GetAttrString: PyApi::sym(h, "PyObject_GetAttrString")?,
                PyObject_SetAttrString: PyApi::sym(h, "PyObject_SetAttrString")?,
                PyObject_HasAttrString: PyApi::sym(h, "PyObject_HasAttrString")?,
                PyException_GetTraceback: PyApi::sym(h, "PyException_GetTraceback")?,
                PyType_IsSubtype: PyApi::sym(h, "PyType_IsSubtype")?,
                PyLong_Type: PyApi::sym::<*mut c_void>(h, "PyLong_Type")?,
                PyLong_AsLongLong: PyApi::sym(h, "PyLong_AsLongLong")?,
                PyLong_AsDouble: PyApi::sym(h, "PyLong_AsDouble")?,
                PyLong_FromLongLong: PyApi::sym(h, "PyLong_FromLongLong")?,
                PyFloat_Type: PyApi::sym::<*mut c_void>(h, "PyFloat_Type")?,
                PyFloat_AsDouble: PyApi::sym(h, "PyFloat_AsDouble")?,
                PyFloat_FromDouble: PyApi::sym(h, "PyFloat_FromDouble")?,
                PyBool_Type: PyApi::sym::<*mut c_void>(h, "PyBool_Type")?,
                PyBool_FromLong: PyApi::sym(h, "PyBool_FromLong")?,
                PyUnicode_Type: PyApi::sym::<*mut c_void>(h, "PyUnicode_Type")?,
                PyUnicode_AsUTF8AndSize: PyApi::sym(h, "PyUnicode_AsUTF8AndSize")?,
                PyUnicode_FromStringAndSize: PyApi::sym(h, "PyUnicode_FromStringAndSize")?,
                PyList_Type: PyApi::sym::<*mut c_void>(h, "PyList_Type")?,
                PyList_New: PyApi::sym(h, "PyList_New")?,
                PyList_SetItem: PyApi::sym(h, "PyList_SetItem")?,
                PyList_Size: PyApi::sym(h, "PyList_Size")?,
                PyList_GetItem: PyApi::sym(h, "PyList_GetItem")?,
                PyTuple_Type: PyApi::sym::<*mut c_void>(h, "PyTuple_Type")?,
                PyTuple_Size: PyApi::sym(h, "PyTuple_Size")?,
                PyTuple_New: PyApi::sym(h, "PyTuple_New")?,
                PyTuple_SetItem: PyApi::sym(h, "PyTuple_SetItem")?,
                PyTuple_GetItem: PyApi::sym(h, "PyTuple_GetItem")?,
                PyDict_Type: PyApi::sym::<*mut c_void>(h, "PyDict_Type")?,
                PyDict_New: PyApi::sym(h, "PyDict_New")?,
                PyDict_SetItemString: PyApi::sym(h, "PyDict_SetItemString")?,
                PyDict_SetItem: PyApi::sym(h, "PyDict_SetItem")?,
                PyDict_Next: PyApi::sym(h, "PyDict_Next")?,
                PyDict_GetItemString: PyApi::sym(h, "PyDict_GetItemString")?,
                Py_IncRef: PyApi::sym(h, "Py_IncRef")?,
                Py_DecRef: PyApi::sym(h, "Py_DecRef")?,
                PyCallable_Check: PyApi::sym(h, "PyCallable_Check")?,
                PyObject_CallObject: PyApi::sym(h, "PyObject_CallObject")?,
                PyGILState_Ensure: PyApi::sym(h, "PyGILState_Ensure")?,
                PyGILState_Release: PyApi::sym(h, "PyGILState_Release")?,
                PyImport_AppendInittab: PyApi::sym(h, "PyImport_AppendInittab")?,
                PyImport_ImportModule: PyApi::sym(h, "PyImport_ImportModule")?,
                PyModule_Create2: PyApi::sym(h, "PyModule_Create2")?,
                PyModule_New: PyApi::sym(h, "PyModule_New")?,
                PyModule_AddFunctions: PyApi::sym(h, "PyModule_AddFunctions")?,
                PyModule_GetDict: PyApi::sym(h, "PyModule_GetDict")?,
                PyCFunction_NewEx: PyApi::sym(h, "PyCFunction_NewEx")?,
                Py_None: PyApi::sym::<*mut PyObject>(h, "_Py_NoneStruct")?,
                PyExc_RuntimeError: PyApi::data_obj(h, "PyExc_RuntimeError")?,
                PyExc_TimeoutError: PyApi::data_obj(h, "PyExc_TimeoutError")?,
            })
        }
    }
}

impl PyApi {
    /// 等价 CPython 的 `PyObject_TypeCheck`（含子类判定，如 bool 是 int 子类）。
    /// 直接读 `PyObject_HEAD.ob_type`，再用导出的 `PyType_IsSubtype`。
    #[inline]
    pub unsafe fn is_type(&self, obj: *mut PyObject, ty: *mut c_void) -> bool {
        if obj.is_null() {
            return false;
        }
        let ob_type = (*(obj as *const PyObjectHead)).ob_type;
        (self.PyType_IsSubtype)(ob_type, ty) != 0
    }
    #[inline]
    pub unsafe fn bool_check(&self, o: *mut PyObject) -> bool {
        self.is_type(o, self.PyBool_Type)
    }
    #[inline]
    pub unsafe fn long_check(&self, o: *mut PyObject) -> bool {
        self.is_type(o, self.PyLong_Type)
    }
    #[inline]
    pub unsafe fn float_check(&self, o: *mut PyObject) -> bool {
        self.is_type(o, self.PyFloat_Type)
    }
    #[inline]
    pub unsafe fn unicode_check(&self, o: *mut PyObject) -> bool {
        self.is_type(o, self.PyUnicode_Type)
    }
    #[inline]
    pub unsafe fn list_check(&self, o: *mut PyObject) -> bool {
        self.is_type(o, self.PyList_Type)
    }
    #[inline]
    pub unsafe fn tuple_check(&self, o: *mut PyObject) -> bool {
        self.is_type(o, self.PyTuple_Type)
    }
    #[inline]
    pub unsafe fn dict_check(&self, o: *mut PyObject) -> bool {
        self.is_type(o, self.PyDict_Type)
    }
}

/// 运行时解包目录候选（按优先级）。
pub fn runtime_home() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Ok(p) = std::env::var("BECF_PYTHON_HOME") {
        if !p.trim().is_empty() {
            // 显式指定即权威：只使用该目录，不再回退到开发/固定路径。
            // 这样测试可用一个不存在的目录稳定模拟"运行时未安装"。
            return Some(PathBuf::from(p));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("runtime").join("python"));
        }
    }
    // 开发态：<cwd|exe>/third_party/python/3.11.9 逐级上溯寻找。
    // 不使用 `env!("CARGO_MANIFEST_DIR")` 或手写绝对路径：编译期路径会留在
    // `.rdata` 里成为构建机指纹（pack_gate 判据 A）。
    candidates.push(becf_core::dev_dir(None, "third_party/python/3.11.9"));

    candidates
        .into_iter()
        .find(|p| p.join("python311.dll").is_file())
}

static API: OnceLock<Result<PyApi, String>> = OnceLock::new();

// `Py_Initialize` 期间（模块 init 回调内）使用的临时 API 指针。
// 不能在 init 回调里再调 [`ensure`]（OnceLock 重入死锁），故用线程局部传递。
thread_local! {
    static INIT_API: std::cell::Cell<*const PyApi> = const { std::cell::Cell::new(std::ptr::null()) };
}

/// 初始化回调（`becf_module_init`）取 API：优先线程局部，其次已完成的全局。
pub(crate) fn init_api() -> Option<&'static PyApi> {
    let p = INIT_API.with(|c| c.get());
    if !p.is_null() {
        return Some(unsafe { &*p });
    }
    ensure().ok()
}

/// 取得已初始化的 CPython API；运行时缺失/初始化失败返回人话错误。
pub fn ensure() -> Result<&'static PyApi, String> {
    let result = API.get_or_init(|| {
        let home = runtime_home().ok_or_else(|| {
            "未找到 Python 运行时（python311.dll）：请把官方 embeddable 包解到 \
             third_party/python/3.11.9，或设置 BECF_PYTHON_HOME；dist 布局为 runtime/python/"
                .to_string()
        })?;
        let api = PyApi::load(&home)?;
        INIT_API.with(|c| c.set(&api as *const PyApi));
        let init_res = unsafe { initialize(&api, &home) };
        INIT_API.with(|c| c.set(std::ptr::null()));
        init_res?;
        Ok(api)
    });
    match result {
        Ok(api) => Ok(api),
        Err(e) => Err(e.clone()),
    }
}

unsafe fn initialize(api: &PyApi, home: &Path) -> Result<(), String> {
    if (api.Py_IsInitialized)() != 0 {
        return Ok(());
    }

    // 必须在 Py_InitializeEx 之前设置：embed 包以 python311._pth + python311.zip
    // 为准（无松散 Lib\）；显式 PYTHONHOME/PYTHONPATH 同时兼容非 ._pth 的 dist 布局。
    // 初始化之后再改这些环境变量对解释器无效。
    std::env::set_var("PYTHONHOME", home);
    let pythonpath = format!(
        "{};{}",
        home.join("python311.zip").display(),
        home.display()
    );
    std::env::set_var("PYTHONPATH", &pythonpath);

    // `becf` 模块必须在 Py_InitializeEx 前登记（PyImport_AppendInittab 约束）。
    let name = CString::new("becf").map_err(|e| e.to_string())?;
    let rc = (api.PyImport_AppendInittab)(
        name.as_ptr(),
        Some(crate::pyhost::bridge::becf_module_init),
    );
    if rc != 0 {
        return Err("PyImport_AppendInittab(becf) 失败".into());
    }

    // flags=0：不安装 Python 信号处理器，避免与宿主（游戏/测试）信号处理冲突。
    (api.Py_InitializeEx)(0);
    if (api.Py_IsInitialized)() == 0 {
        return Err("Py_InitializeEx 后解释器仍未初始化".into());
    }

    // 显式 sys.path：官方 embed 标准库是 python311.zip（无松散 Lib\ 目录），
    // 解包目录 "." 用于 python311._pth 与未来随包脚本/模块。
    // 不硬编码 Lib\（安装版才有，embed 包没有）。
    let parts: Vec<PathBuf> = vec![home.join("python311.zip"), home.to_path_buf()];
    let joined = parts
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(";");
    let wide: Vec<u16> = OsStr::new(&joined)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    if let Some(set_path) = api.PySys_SetPath {
        set_path(wide.as_ptr());
    }

    // 冒烟：导入标准库与内置 becf 模块（失败则初始化直接报错，不把问题留到首个脚本）。
    // 用 PyRun_StringFlags + 独立 globals，而非 PyRun_SimpleStringFlags：
    // 后者失败时会自行 PyErr_Print 并清空异常，外层拿不到真实错误文本。
    // CString 保证 NUL 结尾；PY_FILE_INPUT=257（CPython3，切勿用 Python2 的 2）。
    const PY_FILE_INPUT: c_int = 257;
    let smoke = CString::new("import json, sys, becf\n").map_err(|e| e.to_string())?;
    let smoke_globals = unsafe { (api.PyDict_New)() };
    if smoke_globals.is_null() {
        return Err("初始化冒烟：PyDict_New 失败".into());
    }
    let mut flags = PyCompilerFlags::zero();
    let smoke_result = unsafe {
        (api.PyRun_StringFlags)(
            smoke.as_ptr(),
            PY_FILE_INPUT,
            smoke_globals,
            smoke_globals,
            &mut flags,
        )
    };
    if smoke_result.is_null() {
        let info = crate::pyhost::error::fetch(api);
        unsafe { (api.Py_DecRef)(smoke_globals) };
        return Err(format!(
            "Python 初始化冒烟失败（import json/sys/becf）: {}",
            info.map(|i| i.message).unwrap_or_else(|| "未知错误".into())
        ));
    }
    unsafe {
        (api.Py_DecRef)(smoke_result);
        (api.Py_DecRef)(smoke_globals);
    }

    // 排障证据（仅 BECF_PY_DEBUG=1 时输出）：实际 PYTHONHOME/PYTHONPATH、
    // python311.dll 模块句柄、冒烟源码。供 docs/验收/E-python运行时.md 取证。
    if std::env::var_os("BECF_PY_DEBUG").is_some() {
        eprintln!(
            "[py-init] home={} PYTHONHOME={} PYTHONPATH={} dll_handle={:p} smoke=\"import json, sys, becf\\n\" start=257",
            home.display(),
            std::env::var("PYTHONHOME").unwrap_or_default(),
            std::env::var("PYTHONPATH").unwrap_or_default(),
            api._hmodule,
        );
    }

    // 初始化与冒烟在当前线程 GIL 内完成；随后释放 GIL。
    // 之后每次进入 Python 都由 GilGuard::ensure 独立 Ensure、退出 Release，
    // 不在 ensure() 中长期持有 GIL（避免并行测试/看门狗线程互相阻塞）。
    // 返回的线程状态指针无需恢复：PyGILState 会按线程自行管理。
    let _saved_thread_state = (api.PyEval_SaveThread)();
    Ok(())
}

/// GIL 守卫：进入时 Ensure，离开时 Release。
pub struct GilGuard {
    state: c_int,
}

impl GilGuard {
    pub fn ensure(api: &PyApi) -> Self {
        let state = unsafe { (api.PyGILState_Ensure)() };
        GilGuard { state }
    }
}

impl Drop for GilGuard {
    fn drop(&mut self) {
        if let Ok(api) = ensure() {
            unsafe { (api.PyGILState_Release)(self.state) };
        }
    }
}

/// 把 Rust `&str` 转成 Python str（新引用）。
pub fn py_str_new(api: &PyApi, s: &str) -> *mut PyObject {
    unsafe {
        (api.PyUnicode_FromStringAndSize)(s.as_ptr() as *const c_char, s.len() as isize)
    }
}

/// 读取 Python str 对象为 Rust String（失败返回 None）。
pub fn py_str_to_rust(api: &PyApi, obj: *mut PyObject) -> Option<String> {
    if obj.is_null() || unsafe { !api.unicode_check(obj) } {
        return None;
    }
    let mut size: isize = 0;
    let ptr = unsafe { (api.PyUnicode_AsUTF8AndSize)(obj, &mut size) };
    if ptr.is_null() {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size as usize) };
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// 读取对象的字符串属性（新引用由内部释放）。
pub fn attr_str(api: &PyApi, obj: *mut PyObject, name: &str) -> Option<String> {
    if obj.is_null() {
        return None;
    }
    let cname = CString::new(name).ok()?;
    let attr = unsafe { (api.PyObject_GetAttrString)(obj, cname.as_ptr()) };
    if attr.is_null() {
        unsafe { (api.PyErr_Clear)() };
        return None;
    }
    let s = py_str_to_rust(api, attr);
    unsafe { (api.Py_DecRef)(attr) };
    s
}

/// 读取对象的整数属性。
pub fn attr_i64(api: &PyApi, obj: *mut PyObject, name: &str) -> Option<i64> {
    if obj.is_null() {
        return None;
    }
    let cname = CString::new(name).ok()?;
    let attr = unsafe { (api.PyObject_GetAttrString)(obj, cname.as_ptr()) };
    if attr.is_null() {
        unsafe { (api.PyErr_Clear)() };
        return None;
    }
    let v = if unsafe { api.long_check(attr) } {
        Some(unsafe { (api.PyLong_AsLongLong)(attr) })
    } else {
        None
    };
    unsafe { (api.Py_DecRef)(attr) };
    v
}
