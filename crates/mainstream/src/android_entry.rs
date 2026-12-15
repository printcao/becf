//! Android NativeActivity 入口适配层（仅 `target_os = "android"` 编译）。
//!
//! 这是"加载层接线"，不修改任何既有引擎逻辑：
//! 1. `android_main` 由 android-activity 的 native-activity 胶水调用
//!    （`ANativeActivity_onCreate` 由 android-activity 提供，见 APK manifest）；
//! 2. 在 `becf_run` 读取环境变量前设置 `BECF_RELEASE/BECF_GAME/BECF_PROJECT_ROOT`；
//! 3. 把 `AndroidApp` 注入 becf-engine 事件循环桥；
//! 4. 等待首窗并做一次 EGL/GLES 链路探针（证明 ANativeWindow→EGL surface→swap）；
//! 5. 调用既有 `becf_run(0)`，返回码写 logcat。
//!
//! 已知 GAP：游戏真实帧尚未从 WGL 迁到 EGL（becf-gpu），本探针只清屏交换，
//! 不是游戏画面，也不使用 CPU 软光栅冒充。

use std::ffi::{c_void, CString};
use std::path::Path;
use std::time::{Duration, Instant};

use android_activity::{AndroidApp, MainEvent, PollEvent};
use ndk::asset::AssetManager;

/// 统一日志出口：logcat tag 固定大写 `BECF`，并追加到
/// `/sdcard/Android/data/<pkg>/files/becf.log`（带 HH:MM:SS.mmm 与级别）。
/// 日志文件初始化之前调用也安全：仅写 logcat。
fn alog(prio: i32, msg: &str) {
    becf_engine::android_log::log(prio, msg);
}

/// 全局 panic hook：把 panic 载荷、位置和 backtrace 打到 logcat（tag=becf）。
/// android_main 是 C ABI 边界，panic 若不被捕获会直接 abort，默认 hook 只走 stderr
/// （在 Android 上常被吞掉），因此必须显式用 `__android_log_print` 落 logcat。
fn install_panic_hook() {
    std::env::set_var("RUST_BACKTRACE", "1");
    std::panic::set_hook(Box::new(|info| {
        let payload = info.payload();
        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());
        let bt = std::backtrace::Backtrace::force_capture();
        let full = format!("[becf-panic] {msg} @ {loc}\n{bt}");
        alog(6, &full);
        // 同步落 becf.log（若文件日志已初始化）。
        becf_engine::android_log::error(&full);
    }));
}

/// NativeActivity 原生线程入口（Rust ABI；android-activity 胶水负责转发）。
#[no_mangle]
pub fn android_main(app: AndroidApp) {
    alog(4, "[becf-android] android_main enter");

    // 正式版判定：Windows 靠 current_exe() 同目录 game.release；安卓 current_exe()
    // 指向 apk/系统路径，该判定失效，故直接用 BECF_RELEASE=1（见 docs/android）。
    std::env::set_var("BECF_RELEASE", "1");
    // game.release 文件内容就是 12 字节 ASCII "game.release"（无换行）；显式兜底。
    std::env::set_var("BECF_GAME", "game.release");

    // 应用私有 files 目录（/data/data/<pkg>/files），作为 BECF_PROJECT_ROOT。
    if let Some(root) = app.internal_data_path() {
        std::env::set_var("BECF_PROJECT_ROOT", &root);
        alog(4, &format!("[becf-android] BECF_PROJECT_ROOT={}", root.display()));
    } else {
        alog(6, "[becf-android] internal_data_path=None（BECF_PROJECT_ROOT 未设置）");
    }

    // 统一日志：优先外部 files（/sdcard/Android/data/<pkg>/files/becf.log，
    // adb pull 可直接取证），不可用时退回内部 files。先建目录、tee、装信号，
    // 再装 panic hook，保证早期崩溃也能落文件。
    {
        let log_dir = app
            .external_data_path()
            .or_else(|| app.internal_data_path());
        if let Some(dir) = log_dir {
            let _ = std::fs::create_dir_all(&dir);
            let log_path = dir.join("becf.log");
            becf_engine::android_log::set_log_path(log_path.clone());
            becf_engine::android_log::tee_stdio_to_file();
            becf_engine::android_log::install_signal_handlers();
            becf_engine::android_log::info(&format!(
                "[becf-android] logging ready tag=BECF file={}",
                log_path.display()
            ));
        } else {
            alog(6, "[becf-android] 无可用 files 目录，文件日志未启用");
        }
    }
    install_panic_hook();

    // 首启 assets 解压（递归 + 逐文件长度比对，幂等）。
    becf_engine::android_log::set_pass("assets");
    extract_assets_if_needed(&app);

    // 解压后选择真正的玩法工程根（含 project.json + scenes/*.level），
    // 改写 BECF_PROJECT_ROOT。LevelGame::load 要求 root 是“工程根”，
    // 不是 files 总根。无可用工程时保留 files 根（引擎会退回空白占位并记录原因）。
    if let Some(root) = app.internal_data_path() {
        select_project_root(&root);
    }

    // C 阶段：若带了 python3.11 标准库，设置 PYTHONHOME/PYTHONPATH 并跑最小冒烟。
    if let Some(root) = app.internal_data_path() {
        setup_python_and_smoke(&root);
    }

    // 注入事件循环桥，供 becf-engine play.rs 构造 winit EventLoop。
    becf_engine::android_bridge::set_android_app(app.clone());

    // ── EGL 链路探针：等窗口 → 建 EGL/GLES → 首帧耗时 + 若干帧 fps ──
    run_egl_probe(&app);

    alog(4, "[becf-android] calling becf_run(0)");
    // 捕获主线程 panic，避免穿过 C ABI 边界触发 "cannot unwind -> abort"；
    // panic hook 已先把载荷+backtrace 打到 logcat。winit 自建线程上的 panic
    // 无法在此捕获，但 hook 仍会记录。
    let rc = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::becf_run(0)
    })) {
        Ok(rc) => rc,
        Err(_) => {
            alog(6, "[becf-android] becf_run panicked and was caught (see [becf-panic] above)");
            -1
        }
    };
    alog(4, &format!("[becf-android] becf_run returned {rc}"));
}

fn run_egl_probe(app: &AndroidApp) {
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut window_ready = false;

    while !window_ready && Instant::now() < deadline {
        let mut got_init = false;
        app.poll_events(Some(Duration::from_millis(16)), |event| {
            if let PollEvent::Main(MainEvent::InitWindow { .. }) = event {
                got_init = true;
            }
        });
        if got_init {
            window_ready = true;
        }
    }

    let Some(nw) = app.native_window() else {
        alog(6, "[becf-android] 6s 内未拿到 ANativeWindow，跳过 EGL 探针");
        return;
    };
    let anw = nw.ptr().as_ptr() as *mut c_void;

    // 把 ANativeWindow 注入 bridge，供 becf-gpu 的 Android EGL 后端在
    // App::new（winit resumed 之前）创建 window surface。
    becf_engine::android_bridge::set_android_native_window(anw);

    let mut egl = match becf_engine::android_egl::AndroidEgl::from_native_window(anw, 1080, 2400)
    {
        Ok(e) => e,
        Err(err) => {
            alog(6, &format!("[becf-android] EGL init failed: {err}"));
            return;
        }
    };

    alog(
        4,
        &format!(
            "[becf-android] EGL surface {}x{} egl={} gl={}",
            egl.width,
            egl.height,
            egl.egl_version,
            egl.gl_version.as_deref().unwrap_or("?")
        ),
    );

    // 首帧（清屏+交换）耗时。
    let t0 = Instant::now();
    let ok = egl.probe_clear_and_swap(0.10, 0.30, 0.60);
    alog(
        4,
        &format!(
            "[becf-android] first EGL swap ok={} elapsed={:?}",
            ok,
            t0.elapsed()
        ),
    );

    // 连续 120 帧心跳，统计 EGL swap fps（注意：这是清屏探针帧率，非游戏渲染帧率）。
    let frames = 120u32;
    let t = Instant::now();
    for i in 0..frames {
        let b = 0.30 + 0.001 * (i % 100) as f32;
        egl.probe_clear_and_swap(0.10, b, 0.60);
    }
    let dt = t.elapsed();
    alog(
        4,
        &format!(
            "[becf-android] EGL probe {frames} frames in {:.2?} = {:.1} fps（清屏探针，非游戏帧）",
            dt,
            frames as f64 / dt.as_secs_f64()
        ),
    );
}

/// 首启把 APK assets 递归解压到应用私有 filesDir。
///
/// 参考 `E:\AndroidSim\android\app\src\main\java\...\MainActivity.java`
/// `extractEmbedded/copyAsset/writeMarker` 的思路：逐文件比对长度，一致则跳过，
/// 否则重写（APK 升级后内容变化能被发现，不依赖单独的版本标记）。
/// 与 AndroidSim 不同：BECF 是 `hasCode=false` 的纯 NativeActivity，没有 Java 层，
/// 因此用 ndk 的 AAssetManager 在 Rust 侧完成；目标目录是 internal filesDir。
fn extract_assets_if_needed(app: &AndroidApp) {
    let Some(root) = app.internal_data_path() else {
        alog(6, "[becf-android] internal_data_path=None，跳过 assets 解压");
        return;
    };
    let am = app.asset_manager();

    // 优先：打包侧生成的 asset-manifest.txt（全部资产相对路径）。
    // 背景：ndk 0.9 的 AssetManager 没有 list()，且 AAssetDir_getNextFileName
    // 只返回文件、不返回子目录名；根目录 open_dir("") 在部分 ROM（实测 Android15/16）
    // 上迭代为空，旧的递归枚举因此 copied=0。清单方式天然支持任意层级。
    match extract_by_manifest(&am, &root) {
        Ok((copied, skipped, failed)) => {
            let msg = format!(
                "[becf-android] assets ready copied={copied} skipped={skipped} failed={failed} root={}",
                root.display()
            );
            alog(4, &msg);
            becf_engine::android_log::info(&msg);
            return;
        }
        Err(e) => alog(6, &format!("[becf-android] 清单解压失败({e})，回退散文件")),
    }

    // 兜底：清单缺失时至少拷贝顶层 game.release（深层目录仍需清单）。
    let mut copied = 0u32;
    let mut skipped = 0u32;
    for name in ["game.release"] {
        if let Err(e) = copy_one_asset(&am, name, &root, &mut copied, &mut skipped) {
            alog(6, &format!("[becf-android] fallback {name}: {e}"));
        }
    }
    alog(
        4,
        &format!("[becf-android] whitelist fallback copied={copied} skipped={skipped}"),
    );
}

/// 解压完成后选择玩法工程根。
///
/// 官方同构打包/手工准备的可加载内容统一放在 `<files>/project/`（含
/// `project.json` 与 `scenes/*.level`）。`project.json.main_scene` 通常指向
/// `scenes/*.bscene`，但 `level::detect_for_project` 会取文件主干去找同名
/// `.level`（如 main.bscene → scenes/main.level），这里只做同样的探测并打印，
/// 不要求 main_scene 直接是 .level。
///
/// 若 `<files>/project/project.json` 不存在，则保留 files 总根（入口早先设置），
/// 由引擎退回空白占位并在 becf.log 记录原因；绝不伪造关卡。
fn select_project_root(files_root: &Path) {
    use becf_engine::android_log;

    let project_dir = files_root.join("project");
    let pj = project_dir.join("project.json");
    if !pj.is_file() {
        android_log::info(&format!(
            "[becf-android] 无 {}，BECF_PROJECT_ROOT 保持 files 根 {}",
            pj.display(),
            files_root.display()
        ));
        return;
    }

    // 提取 main_scene（受控 JSON，避免额外 serde 依赖）。
    let main_scene = (|| -> Option<String> {
        let text = std::fs::read_to_string(&pj).ok()?;
        let key = "\"main_scene\"";
        let i = text.find(key)?;
        let rest = &text[i + key.len()..];
        let colon = rest.find(':')?;
        let after = &rest[colon + 1..];
        let q1 = after.find('"')? + 1;
        let q2 = after[q1..].find('"')? + q1;
        Some(after[q1..q2].to_string())
    })()
    .unwrap_or_default();

    let scenes_dir = project_dir.join("scenes");
    let mut levels: Vec<std::path::PathBuf> = Vec::new();
    let mut scene_files: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&scenes_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() {
                scene_files.push(e.file_name().to_string_lossy().into_owned());
            }
            if p.is_file()
                && p.extension()
                    .and_then(|x| x.to_str())
                    .map(|x| x.eq_ignore_ascii_case("level"))
                    .unwrap_or(false)
            {
                levels.push(p);
            }
        }
    }
    scene_files.sort();
    levels.sort();

    let stem = Path::new(&main_scene)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let main_level = if !stem.is_empty() {
        scenes_dir.join(format!("{stem}.level"))
    } else {
        std::path::PathBuf::new()
    };
    let main_level_ok = main_level.is_file();
    let main_level_disp = if main_level.as_os_str().is_empty() {
        "<none>".to_string()
    } else {
        main_level.display().to_string()
    };

    android_log::info(&format!(
        "[becf-android] root={} main_scene={main_scene} main_level={main_level_disp} \
         main_level_ok={main_level_ok} levels={}",
        project_dir.display(),
        levels.len()
    ));

    if !main_level_ok {
        // 探测失败：把 scenes/ 实际文件名打出来，便于对照 main_scene 与缺件。
        android_log::error(&format!(
            "[becf-android] main_level 未命中；scenes/ 实际文件=[{}]",
            scene_files.join(", ")
        ));
        for lv in &levels {
            android_log::info(&format!("[becf-android] 可用 level: {}", lv.display()));
        }
    }

    // 只要 project.json 存在就把根指到工程目录；LevelGame 内部再做 level 探测，
    // 失败会打印原文并退回空白占位。
    std::env::set_var("BECF_PROJECT_ROOT", &project_dir);
    becf_engine::android_log::set_pass("level-load");
}

/// 读取 asset-manifest.txt，逐行解压；返回 (copied, skipped, failed)。
fn extract_by_manifest(am: &AssetManager, root: &Path) -> Result<(u32, u32, u32), String> {
    let manifest_c = CString::new("asset-manifest.txt").map_err(|e| e.to_string())?;
    let mut asset = am
        .open(&manifest_c)
        .ok_or_else(|| "asset-manifest.txt 不存在".to_string())?;
    let data = asset
        .buffer()
        .map_err(|e| format!("读 manifest: {e}"))?;
    let text = std::str::from_utf8(data).map_err(|e| format!("manifest 非 UTF-8: {e}"))?;

    let mut copied = 0u32;
    let mut skipped = 0u32;
    let mut failed = 0u32;
    for raw in text.lines() {
        let rel = raw.trim();
        if rel.is_empty() || rel.starts_with('#') {
            continue;
        }
        if let Err(e) = copy_one_asset(am, rel, root, &mut copied, &mut skipped) {
            failed += 1;
            if failed <= 20 {
                alog(6, &format!("[becf-android] 解压失败 {rel}: {e}"));
            }
        }
    }
    Ok((copied, skipped, failed))
}

/// 拷贝单个资产到 `root/rel`；目标已存在且长度一致则跳过（幂等）。
/// AAsset 不暴露源文件 mtime，故以长度作为内容一致性判据。
fn copy_one_asset(
    am: &AssetManager,
    rel: &str,
    root: &Path,
    copied: &mut u32,
    skipped: &mut u32,
) -> Result<(), String> {
    let rel_c = CString::new(rel).map_err(|e| format!("非法路径 {rel}: {e}"))?;
    let mut asset = am
        .open(&rel_c)
        .ok_or_else(|| format!("open asset 失败: {rel}"))?;
    let len = asset.length();

    let target = root.join(rel);
    if let Ok(meta) = std::fs::metadata(&target) {
        if meta.is_file() && meta.len() as usize == len {
            *skipped += 1;
            return Ok(());
        }
        // 旧版递归枚举可能把同名文件误建成空目录（如 game.release/）；
        // 资产本身是文件，这里清掉遗留目录后重写。
        if meta.is_dir() {
            let _ = std::fs::remove_dir_all(&target);
        }
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("建目录 {}: {e}", parent.display()))?;
    }
    let data = asset.buffer().map_err(|e| format!("读 {rel}: {e}"))?;
    std::fs::write(&target, data).map_err(|e| format!("写 {}: {e}", target.display()))?;
    *copied += 1;
    Ok(())
}

// ── C 阶段：CPython 3.11 环境变量 + 最小冒烟（不依赖 pyflow crate） ──

#[link(name = "dl")]
extern "C" {
    fn dlopen(filename: *const c_void, flag: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const u8) -> *mut c_void;
}

/// 若 files/python3.11 存在：设置 PYTHONHOME/PYTHONPATH，dlopen libpython3.11.so，
/// 跑 `import json, math; print(1+1)`，结果写 files/python_smoke.txt 并回读 logcat。
/// 任何失败都只记录、不 panic、不阻断游戏启动（pyflow 由独立 worker 接线）。
fn setup_python_and_smoke(root: &Path) {
    let pyhome = root.join("python3.11");
    if !pyhome.is_dir() {
        alog(4, "[becf-android] 无 python3.11 资产，跳过 Python 冒烟（4so 版）");
        return;
    }
    let dynload = pyhome.join("lib-dynload");
    std::env::set_var("PYTHONHOME", &pyhome);
    std::env::set_var(
        "PYTHONPATH",
        format!("{}:{}", pyhome.display(), dynload.display()),
    );
    alog(
        4,
        &format!(
            "[becf-android] PYTHONHOME={} PYTHONPATH={}:{}",
            pyhome.display(),
            pyhome.display(),
            dynload.display()
        ),
    );

    let out_file = root.join("python_smoke.txt");
    std::env::set_var("BECF_SMOKE_OUT", &out_file);

    unsafe {
        // RTLD_NOW(2) | RTLD_GLOBAL(0x100)：让 lib-dynload 扩展能解析主解释器符号。
        let name = CString::new("libpython3.11.so").unwrap();
        let handle = dlopen(name.as_ptr() as *const c_void, 2 | 0x100);
        if handle.is_null() {
            alog(6, "[becf-android] dlopen libpython3.11.so 失败（冒烟跳过）");
            return;
        }
        let sym = |s: &str| {
            let c = CString::new(s).unwrap();
            dlsym(handle, c.as_ptr() as *const u8)
        };
        let py_init = sym("Py_Initialize");
        if py_init.is_null() {
            alog(6, "[becf-android] 找不到 Py_Initialize");
            return;
        }
        let py_run = sym("PyRun_SimpleString");
        if py_run.is_null() {
            alog(6, "[becf-android] 找不到 PyRun_SimpleString");
            return;
        }
        let init: extern "C" fn() = std::mem::transmute(py_init);
        let run: extern "C" fn(*const u8) -> i32 = std::mem::transmute(py_run);
        init();

        let script = "import os,json,math\n\
                      open(os.environ['BECF_SMOKE_OUT'],'w').write('OK '+str(1+1))\n";
        let cs = CString::new(script).unwrap();
        let rc = run(cs.as_ptr() as *const u8);
        alog(4, &format!("[becf-android] PyRun_SimpleString rc={rc}"));
        if rc != 0 {
            // 独立缺陷取证（本轮不修）：PyErr_Print 把 CPython 错误原文写到
            // stderr，stderr 已被 tee 进 becf.log；再显式记录 sys.path。
            let perr = sym("PyErr_Print");
            if !perr.is_null() {
                let print_err: extern "C" fn() = std::mem::transmute(perr);
                print_err();
            }
            let gpath = sym("Py_GetPath");
            if !gpath.is_null() {
                let get_path: extern "C" fn() -> *const std::ffi::c_char =
                    std::mem::transmute(gpath);
                let p = get_path();
                let path = if p.is_null() {
                    "<null>".to_string()
                } else {
                    std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
                };
                becf_engine::android_log::error(&format!(
                    "[python] PyRun_SimpleString rc={rc} Py_GetPath={path}（PyErr_Print 原文见 becf.log 上文）"
                ));
            }
        }
    }

    match std::fs::read_to_string(&out_file) {
        Ok(s) => alog(4, &format!("[becf-android] python smoke 结果: {s}")),
        Err(e) => alog(6, &format!("[becf-android] 未读到冒烟输出 {out_file:?}: {e}")),
    }
}
