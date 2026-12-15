//! pyflow 最小复现探针：只加载 pyflow.dll / 注册 mock 宿主 vtable / 反复跑 eval 源码。
//!
//! 目的：证明 `pyflow_run_source(mode=258)` 每次都多扣一次返回值引用，
//! 当返回值是 None 时会把 Py_None 引用计数一路打到 0，触发
//! `Fatal Python error: none_dealloc`。
//!
//! 编译：rustc --edition 2021 -O probe.rs -o probe.exe
//! 用法：probe.exe <pyflow.dll 绝对路径> [迭代次数]

use std::ffi::{c_char, c_int, c_void, CStr, CString};

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(path: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    fn LocalAlloc(flags: u32, bytes: usize) -> *mut c_void;
    fn LocalFree(ptr: *mut c_void) -> *mut c_void;
}

const LMEM_FIXED: u32 = 0x0000;
const PY_EVAL_INPUT: c_int = 258;
const PY_FILE_INPUT: c_int = 257;

type LogFn = unsafe extern "C" fn(c_int, *const c_char) -> c_int;
type RectFn = unsafe extern "C" fn(f64, f64, f64, f64, u32) -> c_int;
type TextFn = unsafe extern "C" fn(f64, f64, *const c_char, f64, u32) -> c_int;
type SpriteFn = unsafe extern "C" fn(*const c_char, f64, f64, f64, f64, f64, f64) -> c_int;
type TextureFn = unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;
type HudCreateFn = unsafe extern "C" fn(*const c_char, *const c_char, f64, f64, f64, f64) -> c_int;
type IdTextFn = unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;
type IdBoolFn = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
type NodeCreateFn = unsafe extern "C" fn(*const c_char, *const c_char, f64, f64) -> c_int;
type IdFn = unsafe extern "C" fn(*const c_char) -> c_int;
type IdXYFn = unsafe extern "C" fn(*const c_char, f64, f64) -> c_int;
type IdLayerFn = unsafe extern "C" fn(*const c_char, c_int) -> c_int;
type EmitEventFn = unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;
type HostCallFn = unsafe extern "C" fn(*const c_char, *const c_char, *mut *mut c_char) -> c_int;

#[repr(C)]
struct VTable {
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

unsafe fn alloc_c(text: &str) -> *mut c_char {
    let bytes = text.as_bytes();
    let p = LocalAlloc(LMEM_FIXED, bytes.len() + 1) as *mut u8;
    if p.is_null() {
        return std::ptr::null_mut();
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
    *p.add(bytes.len()) = 0;
    p as *mut c_char
}

unsafe extern "C" fn mock_log(_level: c_int, message: *const c_char) -> c_int {
    if message.is_null() {
        return -1;
    }
    println!("[probe-log] {}", CStr::from_ptr(message).to_string_lossy());
    0
}

/// 模拟引擎的 host_call：一律返回 JSON null（失败/空值路径）。
unsafe extern "C" fn mock_host_call(
    name: *const c_char,
    _args: *const c_char,
    out_json: *mut *mut c_char,
) -> c_int {
    let name = if name.is_null() {
        "<null>".to_string()
    } else {
        CStr::from_ptr(name).to_string_lossy().into_owned()
    };
    println!("[probe-host] {name} -> null");
    if !out_json.is_null() {
        *out_json = alloc_c("null");
    }
    0
}

fn wide(path: &str) -> Vec<u16> {
    path.encode_utf16().chain(std::iter::once(0)).collect()
}

fn sym(module: *mut c_void, name: &str) -> *mut c_void {
    let c = CString::new(name).unwrap();
    let p = unsafe { GetProcAddress(module, c.as_ptr()) };
    if p.is_null() {
        eprintln!("符号缺失: {name}");
        std::process::exit(2);
    }
    p
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dll = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| r"E:\becf\crates\pyflow\target\release\pyflow.dll".to_string());
    let iters: usize = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(20000);

    unsafe {
        let module = LoadLibraryW(wide(&dll).as_ptr());
        if module.is_null() {
            eprintln!("LoadLibraryW 失败: {dll}");
            std::process::exit(2);
        }
        let version: unsafe extern "C" fn() -> *const c_char =
            std::mem::transmute(sym(module, "pyflow_version"));
        let init: unsafe extern "C" fn() -> c_int = std::mem::transmute(sym(module, "pyflow_init"));
        let register_host: unsafe extern "C" fn(*const c_void) -> c_int =
            std::mem::transmute(sym(module, "pyflow_register_host"));
        let run_source: unsafe extern "C" fn(
            *const c_char,
            *const c_char,
            c_int,
            *mut *mut c_char,
        ) -> c_int = std::mem::transmute(sym(module, "pyflow_run_source"));
        let shutdown: unsafe extern "C" fn() = std::mem::transmute(sym(module, "pyflow_shutdown"));

        println!("[probe] dll={dll}");
        println!(
            "[probe] version={}",
            CStr::from_ptr(version()).to_string_lossy()
        );
        if init() != 0 {
            eprintln!("pyflow_init 失败");
            std::process::exit(3);
        }

        let vtable = VTable {
            abi_version: 1,
            size: std::mem::size_of::<VTable>() as u32,
            log: Some(mock_log),
            rect: None,
            text: None,
            sprite: None,
            texture: None,
            hud_create: None,
            hud_set_text: None,
            hud_set_visible: None,
            node_create: None,
            node_destroy: None,
            node_set_visible: None,
            node_set_position: None,
            node_set_layer: None,
            emit_event: None,
            host_call: Some(mock_host_call),
        };
        println!(
            "[probe] vtable size={} register={}",
            vtable.size,
            register_host(&vtable as *const VTable as *const c_void)
        );

        let mut run = |src: &str, mode: c_int| -> (c_int, String) {
            let cs = CString::new(src).unwrap();
            let file = CString::new("<probe>").unwrap();
            let mut out: *mut c_char = std::ptr::null_mut();
            let rc = run_source(cs.as_ptr(), file.as_ptr(), mode, &mut out);
            let text = if out.is_null() {
                String::new()
            } else {
                let t = CStr::from_ptr(out).to_string_lossy().into_owned();
                LocalFree(out as *mut c_void);
                t
            };
            (rc, text)
        };

        // 引用计数一律用 file 模式 print 到 stdout 量，避免测量本身走 eval 路径。
        let _ = run("import sys", PY_FILE_INPUT);
        println!("[probe] 基线：");
        let _ = run("sys.stdout.write('REF None=%d\\n' % sys.getrefcount(None))", PY_FILE_INPUT);

        let mut last = String::new();
        for i in 1..=iters {
            // 最小 case：eval 一个返回 None 的表达式，与引擎 on_tick(dt) 返回 None 等价。
            let (rc, out) = run("None", PY_EVAL_INPUT);
            if rc != 0 {
                eprintln!("[probe] 第 {i} 次 eval 返回错误: {out}");
                std::process::exit(4);
            }
            last = out;
            if i % 500 == 0 {
                println!("[probe] iter={i}：");
                let _ = run(
                    "sys.stdout.write('REF None=%d\\n' % sys.getrefcount(None))",
                    PY_FILE_INPUT,
                );
            }
        }
        println!("[probe] 结束 iter={iters} 最后结果={last}：");
        let _ = run("sys.stdout.write('REF None=%d\\n' % sys.getrefcount(None))", PY_FILE_INPUT);
        shutdown();
    }
}
