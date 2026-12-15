#![cfg_attr(windows, windows_subsystem = "windows")]
//! becf.exe —— 极小加载器。
//! 只做三件事：LoadLibrary("mainstream.dll")、GetProcAddress("becf_run")、调用入口。
//! 本身不含引擎或游戏逻辑。

use std::ffi::c_void;

/// 引擎仓库不内置场景校验器；保留参数入口，明确返回“不支持”。
fn maybe_validate(args: &[String]) -> Option<i32> {
    if args.iter().any(|a| a == "--validate-config") {
        eprintln!("becf: 当前构建不提供场景配置校验");
        Some(2)
    } else {
        None
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(name: *const u8) -> *mut c_void;
    fn GetProcAddress(handle: *mut c_void, name: *const u8) -> *const c_void;
    fn FreeLibrary(handle: *mut c_void) -> i32;
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if let Some(code) = maybe_validate(&args) {
        std::process::exit(code);
    }

    // --build / --check-cs / --build-level / --inspect-level / --help：
    // 打包与关卡容器 CLI 在引擎侧（becf_engine::pack），launcher 只转发，
    // 不自己解析 build.json、不自己拼 cargo 命令（三入口共用一份实现）。
    if args.iter().any(|a| {
        a == "--build"
            || a == "--check-cs"
            || a == "--build-level"
            || a == "--inspect-level"
            || a == "--guide"
            || a == "--help"
            || a == "-help"
            || a == "-h"
            || a == "/?"
    }) {
        std::process::exit(forward_pack(&args));
    }

    let start_in_editor = !args.iter().any(|a| a == "--play" || a == "-p");

    let dll = args
        .iter()
        .position(|a| a == "--dll")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| "mainstream.dll".to_string());

    let dll_c = format!("{dll}\0");
    let entry_c = "becf_run\0";

    unsafe {
        let handle = LoadLibraryA(dll_c.as_ptr() as *const u8);
        if handle.is_null() {
            eprintln!("becf: 找不到 {dll}，请把 becf.exe / mainstream.dll / Secondaryflow.dll 放在同一目录");
            std::process::exit(3);
        }
        let proc = GetProcAddress(handle, entry_c.as_ptr() as *const u8);
        if proc.is_null() {
            eprintln!("becf: {dll} 没有导出 becf_run");
            FreeLibrary(handle);
            std::process::exit(4);
        }
        let run: unsafe extern "C" fn(i32) -> i32 = std::mem::transmute(proc);
        let code = run(if start_in_editor { 1 } else { 0 });
        // 不调 FreeLibrary：引擎一旦初始化过音频（cpal/WASAPI，COM 公寓 +
        // 系统线程），显式卸载会把 mainstream.dll 在 combase 仍有线程状态时拆掉，
        // 进程以 0xC0000602 (fail-fast, combase.dll) 结束。
        // 实测：FreeLibrary → -1073740286；不 FreeLibrary → 0（见 _spike/dll-host）。
        // 进程马上就要结束，模块由系统回收，主动卸载没有任何收益。
        if code != 0 {
            std::process::exit(code);
        }
    }
}

/// 把 `--build` 参数原样转给 `mainstream.dll` 的 `becf_pack_cli`。
fn forward_pack(args: &[String]) -> i32 {
    let dll = args
        .iter()
        .position(|a| a == "--dll")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| "mainstream.dll".to_string());
    let dll_c = format!("{dll}\0");
    unsafe {
        let handle = LoadLibraryA(dll_c.as_ptr() as *const u8);
        if handle.is_null() {
            eprintln!("becf: 找不到 {dll}，--build 需要 mainstream.dll 与 becf.exe 同目录");
            return 3;
        }
        let sym = GetProcAddress(handle, b"becf_pack_cli\0".as_ptr() as *const u8);
        if sym.is_null() {
            eprintln!("becf: {dll} 没有导出 becf_pack_cli（版本过旧，请重新编译）");
            return 4;
        }
        let f: unsafe extern "C" fn(i32, *const *const u8) -> i32 = std::mem::transmute(sym);
        let owned: Vec<std::ffi::CString> = args
            .iter()
            .map(|a| std::ffi::CString::new(a.as_str()).unwrap_or_else(|_| std::ffi::CString::new("").unwrap()))
            .collect();
        let ptrs: Vec<*const u8> = owned.iter().map(|c| c.as_ptr() as *const u8).collect();
        f(ptrs.len() as i32, ptrs.as_ptr())
    }
}

#[cfg(not(windows))]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = maybe_validate(&args) {
        std::process::exit(code);
    }

    // --build / --check-cs / --build-level / --inspect-level：打包与关卡 CLI 转发。
    if args.iter().any(|a| {
        a == "--build"
            || a == "--check-cs"
            || a == "--build-level"
            || a == "--inspect-level"
            || a == "--guide"
            || a == "--help"
            || a == "-help"
            || a == "-h"
            || a == "/?"
    }) {
        std::process::exit(forward_pack(&args));
    }
    eprintln!("becf 启动器目前只支持 Windows（LoadLibrary + mainstream.dll）");
}
