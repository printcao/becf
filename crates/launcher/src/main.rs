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

#[cfg(not(windows))]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = maybe_validate(&args) {
        std::process::exit(code);
    }
    eprintln!("becf 启动器目前只支持 Windows（LoadLibrary + mainstream.dll）");
}
