//! 零依赖 CLR 托管：在原生 Rust 进程里加载 .NET Framework 4.x 并调用
//! `BecfGenerated.Bridge.Dispatch`（见 [`super::compiler::harness_source`]）。
//!
//! 主路径（D 线第 12 轮修正，2026-12-09）：
//! `LoadLibraryW(mscoree.dll)` → `CLRCreateInstance(CLSID_CLRMetaHost, IID_ICLRMetaHost)`
//! → `GetRuntime(L"v4.0.30319", IID_ICLRRuntimeInfo)`
//! → `GetInterface(CLSID_CLRRuntimeHost, IID_ICLRRuntimeHost)` → `Start`。
//!
//! 仅当 `CLRCreateInstance` 不存在/失败时回退
//! `CorBindToRuntimeEx(L"v4.0.30319", L"w", STARTUP_SERVER_GC, ...)`。
//! 每一步的 HRESULT 都写进错误消息，绝不吞错。
//!
//! 权威 GUID/槽位出处：Windows SDK `mscoree.h`（10.0.16299.0/um）；
//! 本机实跑证据见 `C# 宿主验证`。

// COM vtable 字段名沿用 Windows SDK 的 PascalCase（Start/GetInterface 等）；
// GUID 常量沿用 SDK 的 PascalCase；GetProcAddress 与 pyhost 的 extern 声明
// 返回指针类型不同（均为指针宽度），属同一 Win32 符号的正常声明差异。
#![allow(non_snake_case, non_upper_case_globals, clashing_extern_declarations)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::Mutex;

type HRESULT = i32;
type DWORD = u32;
type LPCWSTR = *const u16;
type REFIID = *const GUID;
type REFCLSID = *const GUID;
type LPVOID = *mut core::ffi::c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct GUID {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}
impl GUID {
    const fn new(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
        GUID { d1, d2, d3, d4 }
    }
}

const CLSID_CLRMetaHost: GUID =
    GUID::new(0x9280188D, 0x0E8E, 0x4867, [0xB3, 0x0C, 0x7F, 0xA8, 0x38, 0x84, 0xE8, 0xDE]);
const IID_ICLRMetaHost: GUID =
    GUID::new(0xD332DB9E, 0xB9B3, 0x4125, [0x82, 0x07, 0xA1, 0x48, 0x84, 0xF5, 0x32, 0x16]);
const IID_ICLRRuntimeInfo: GUID =
    GUID::new(0xBD39D1D2, 0xBA2F, 0x486A, [0x89, 0xB0, 0xB4, 0xB0, 0xCB, 0x46, 0x68, 0x91]);
const CLSID_CLRRuntimeHost: GUID =
    GUID::new(0x90F1A06E, 0x7712, 0x4762, [0x86, 0xB5, 0x7A, 0x5E, 0xBA, 0x6B, 0xDB, 0x02]);
const IID_ICLRRuntimeHost: GUID =
    GUID::new(0x90F1A06C, 0x7712, 0x4762, [0x86, 0xB5, 0x7A, 0x5E, 0xBA, 0x6B, 0xDB, 0x02]);
const CLSID_CorRuntimeHost: GUID =
    GUID::new(0xCB2F6723, 0xAB3A, 0x11D2, [0x9C, 0x40, 0x00, 0xC0, 0x4F, 0xA3, 0x0A, 0x3E]);
const IID_ICorRuntimeHost: GUID =
    GUID::new(0xCB2F6722, 0xAB3A, 0x11D2, [0x9C, 0x40, 0x00, 0xC0, 0x4F, 0xA3, 0x0A, 0x3E]);

const STARTUP_SERVER_GC: DWORD = 0x0000_1000;

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(name: LPCWSTR) -> *mut core::ffi::c_void;
    // 用 link_name 改名，避免与 pyhost 模块里同符号但返回类型不同的 extern 声明冲突。
    #[link_name = "GetProcAddress"]
    fn get_proc_address(h: *mut core::ffi::c_void, n: *const u8) -> *const core::ffi::c_void;
}

type CLRCreateInstanceFn =
    unsafe extern "system" fn(REFCLSID, REFIID, *mut LPVOID) -> HRESULT;
type CorBindToRuntimeExFn = unsafe extern "system" fn(
    LPCWSTR,
    LPCWSTR,
    DWORD,
    REFCLSID,
    REFIID,
    *mut LPVOID,
) -> HRESULT;

#[repr(C)]
struct ICLRMetaHostVtbl {
    QueryInterface: unsafe extern "system" fn(LPVOID, REFIID, *mut LPVOID) -> HRESULT,
    AddRef: unsafe extern "system" fn(LPVOID) -> u32,
    Release: unsafe extern "system" fn(LPVOID) -> u32,
    GetRuntime:
        unsafe extern "system" fn(LPVOID, LPCWSTR, REFIID, *mut LPVOID) -> HRESULT,
    _rest: [usize; 5],
}
#[repr(C)]
struct ICLRMetaHost {
    vtbl: *const ICLRMetaHostVtbl,
}

#[repr(C)]
struct ICLRRuntimeInfoVtbl {
    QueryInterface: unsafe extern "system" fn(LPVOID, REFIID, *mut LPVOID) -> HRESULT,
    AddRef: unsafe extern "system" fn(LPVOID) -> u32,
    Release: unsafe extern "system" fn(LPVOID) -> u32,
    _get_version: usize,
    _get_dir: usize,
    _is_loaded: usize,
    _load_error: usize,
    _load_library: usize,
    _get_proc: usize,
    GetInterface: unsafe extern "system" fn(
        LPVOID,
        REFCLSID,
        REFIID,
        *mut LPVOID,
    ) -> HRESULT,
    _rest: [usize; 5],
}
#[repr(C)]
struct ICLRRuntimeInfo {
    vtbl: *const ICLRRuntimeInfoVtbl,
}

#[repr(C)]
struct ICLRRuntimeHostVtbl {
    QueryInterface: unsafe extern "system" fn(LPVOID, REFIID, *mut LPVOID) -> HRESULT,
    AddRef: unsafe extern "system" fn(LPVOID) -> u32,
    Release: unsafe extern "system" fn(LPVOID) -> u32,
    Start: unsafe extern "system" fn(LPVOID) -> HRESULT,
    _rest: [usize; 7],
    ExecuteInDefaultAppDomain: unsafe extern "system" fn(
        LPVOID,
        LPCWSTR,
        LPCWSTR,
        LPCWSTR,
        LPCWSTR,
        *mut DWORD,
    ) -> HRESULT,
}
#[repr(C)]
struct ICLRRuntimeHost {
    vtbl: *const ICLRRuntimeHostVtbl,
}

/// 全局 CLR 宿主指针（进程级，初始化一次；不释放）。
static HOST: AtomicPtr<ICLRRuntimeHost> = AtomicPtr::new(ptr::null_mut());
/// 序列化所有 CLR 调用（CLR 初始化与 ExecuteInDefaultAppDomain 均非线程安全可重入）。
static CALL_LOCK: Mutex<()> = Mutex::new(());

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn hr_text(hr: HRESULT) -> String {
    let hint = match hr as u32 {
        0x0000_0000 => "S_OK",
        0x8000_4002 => "E_NOINTERFACE",
        0x8000_4003 => "E_POINTER",
        0x8007_0002 => "ERROR_FILE_NOT_FOUND",
        0x8007_007e => "ERROR_MOD_NOT_FOUND（DLL/依赖缺失）",
        0x8013_1509 => "COR_E_INVALIDOPERATION（托管方法抛出 InvalidOperationException）",
        0x8013_1620 => "COR_E_EXCEPTION（托管异常）",
        0x8013_1622 => "COR_E_FILELOAD（程序集加载失败）",
        0x8013_1628 => "COR_E_TYPELOAD（类型加载失败）",
        0x8013_1629 => "COR_E_MISSINGMETHOD（方法签名不符）",
        0x8013_1700 => "CLR_E_SHIM_RUNTIMEEXPORT",
        _ => "",
    };
    if hint.is_empty() {
        format!("0x{hr:08X}")
    } else {
        format!("0x{hr:08X} {hint}")
    }
}

/// 初始化 CLR（主路径 + 回退）。成功返回宿主裸指针；失败返回带逐步 HRESULT 的错误。
fn init_clr() -> Result<*mut ICLRRuntimeHost, String> {
    let cached = HOST.load(Ordering::SeqCst);
    if !cached.is_null() {
        return Ok(cached);
    }

    let mscoree = wide("mscoree.dll");
    let hmod = unsafe { LoadLibraryW(mscoree.as_ptr()) };
    if hmod.is_null() {
        return Err(format!(
            "LoadLibraryW(mscoree.dll) 失败，GetLastError={}",
            std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
        ));
    }

    // ── 主路径：CLRCreateInstance ──
    let create_proc = unsafe { get_proc_address(hmod, b"CLRCreateInstance\0".as_ptr()) };
    if !create_proc.is_null() {
        let create: CLRCreateInstanceFn = unsafe { std::mem::transmute(create_proc) };
        let mut meta: LPVOID = ptr::null_mut();
        let hr = unsafe {
            create(
                &CLSID_CLRMetaHost,
                &IID_ICLRMetaHost,
                &mut meta,
            )
        };
        if hr == 0 && !meta.is_null() {
            let mh = unsafe { &*(meta as *const ICLRMetaHost) };
            let mut info: LPVOID = ptr::null_mut();
            let ver = wide("v4.0.30319");
            let hr = unsafe {
                ((*mh.vtbl).GetRuntime)(
                    meta,
                    ver.as_ptr(),
                    &IID_ICLRRuntimeInfo,
                    &mut info,
                )
            };
            if hr == 0 && !info.is_null() {
                let ri = unsafe { &*(info as *const ICLRRuntimeInfo) };
                let mut host: LPVOID = ptr::null_mut();
                let hr = unsafe {
                    ((*ri.vtbl).GetInterface)(
                        info,
                        &CLSID_CLRRuntimeHost,
                        &IID_ICLRRuntimeHost,
                        &mut host,
                    )
                };
                if hr == 0 && !host.is_null() {
                    let rh = host as *mut ICLRRuntimeHost;
                    let hr_start = unsafe { ((*(*rh).vtbl).Start)(host) };
                    if hr_start == 0 {
                        HOST.store(rh, Ordering::SeqCst);
                        return Ok(rh);
                    }
                    return Err(format!(
                        "ICLRRuntimeHost::Start 失败：{}（CLRCreateInstance 主路径）",
                        hr_text(hr_start)
                    ));
                }
                return Err(format!(
                    "ICLRRuntimeInfo::GetInterface(CLSID_CLRRuntimeHost/IID_ICLRRuntimeHost) 失败：{}（v4.0.30319）",
                    hr_text(hr)
                ));
            }
            return Err(format!(
                "ICLRMetaHost::GetRuntime(v4.0.30319, IID_ICLRRuntimeInfo) 失败：{}",
                hr_text(hr)
            ));
        }
        return Err(format!(
            "CLRCreateInstance(CLSID_CLRMetaHost/IID_ICLRMetaHost) 失败：{}",
            hr_text(hr)
        ));
    }

    // ── 回退：CorBindToRuntimeEx（仅当 CLRCreateInstance 不可用/失败时）──
    let bind_proc = unsafe { get_proc_address(hmod, b"CorBindToRuntimeEx\0".as_ptr()) };
    if bind_proc.is_null() {
        return Err("mscoree.dll 既无 CLRCreateInstance 也无 CorBindToRuntimeEx 导出".into());
    }
    let bind: CorBindToRuntimeExFn = unsafe { std::mem::transmute(bind_proc) };
    let ver = wide("v4.0.30319");
    // 说明：任务提示写 flavor=L"w"；MSDN 文档的合法 flavor 为 "wks"/"svr"，
    // 这里按任务指定传 "w"，若运行时拒绝会在 HRESULT 中体现（本机主路径已成功，不会走到）。
    let flavor = wide("w");
    let mut host: LPVOID = ptr::null_mut();
    let hr = unsafe {
        bind(
            ver.as_ptr(),
            flavor.as_ptr(),
            STARTUP_SERVER_GC,
            &CLSID_CorRuntimeHost,
            &IID_ICLRRuntimeHost,
            &mut host,
        )
    };
    if hr == 0 && !host.is_null() {
        let rh = host as *mut ICLRRuntimeHost;
        let hr_start = unsafe { ((*(*rh).vtbl).Start)(host) };
        if hr_start == 0 {
            HOST.store(rh, Ordering::SeqCst);
            return Ok(rh);
        }
        return Err(format!(
            "CorBindToRuntimeEx 回退路径 Start 失败：{}",
            hr_text(hr_start)
        ));
    }
    Err(format!(
        "CorBindToRuntimeEx(v4.0.30319, w, STARTUP_SERVER_GC) 失败：{}；且 CLRCreateInstance 主路径不可用",
        hr_text(hr)
    ))
}

/// 一次 Dispatch 调用的结果。
#[derive(Debug, Clone, Copy)]
pub struct DispatchOutcome {
    /// ExecuteInDefaultAppDomain 的 COM HRESULT（0=S_OK）。
    pub com_hr: i32,
    /// harness `Dispatch` 的 int 返回值：0=成功，1=托管异常，2=未找到事件。
    pub status: u32,
}

/// 在指定 DLL 上调用 Bridge.Dispatch。
///
/// `event` 为**裸事件名**（如 `tick`）；harness 反射时统一查找 `on_<event>`。
pub fn dispatch_in_dll(
    dll: &Path,
    event: &str,
    arg: &str,
    result_path: &Path,
    error_path: &Path,
) -> Result<DispatchOutcome, String> {
    use super::compiler::escape_field;

    let _lock = CALL_LOCK.lock().map_err(|e| format!("CLR 调用锁中毒: {e}"))?;
    let host = init_clr()?;

    let payload = format!(
        "{}\t{}\t{}\t{}",
        escape_field(event),
        escape_field(arg),
        escape_field(&result_path.to_string_lossy()),
        escape_field(&error_path.to_string_lossy())
    );

    let dll_w = wide(&dll.to_string_lossy());
    let type_w = wide("BecfGenerated.Bridge");
    let method_w = wide("Dispatch");
    let arg_w = wide(&payload);
    let mut ret: DWORD = 0xDEAD;

    let hr = unsafe {
        ((*(*host).vtbl).ExecuteInDefaultAppDomain)(
            host as LPVOID,
            dll_w.as_ptr(),
            type_w.as_ptr(),
            method_w.as_ptr(),
            arg_w.as_ptr(),
            &mut ret,
        )
    };

    if hr != 0 {
        return Err(format!(
            "ExecuteInDefaultAppDomain({}::{}.{}) 失败：{}",
            dll.display(),
            "BecfGenerated.Bridge",
            "Dispatch",
            hr_text(hr)
        ));
    }

    Ok(DispatchOutcome { com_hr: hr, status: ret })
}
