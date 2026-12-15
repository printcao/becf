//! mainstream.dll —— 引擎主体。
//!
//! 导出：
//!   becf_run(start_in_editor: i32) -> i32   0 = 引擎错误
//!   becf_version() -> u32                   接口版本，供 becf.exe 校验
//!
//! 玩法内容不编译进本仓库。未显式指定入口时进入项目中心；显式指定入口时
//! 使用空白游戏占位，具体玩法由项目资源与脚本提供。

#[cfg(not(feature = "game_only"))]
use std::path::Path;

use becf_engine::capture::CaptureConfig;
#[cfg(not(feature = "game_only"))]
use becf_engine::hub::ProjectManifest;
use becf_engine::runlog;
#[cfg(not(feature = "game_only"))]
use becf_engine::{run_with_hub, Hub, HubProjectGame};
use becf_engine::{run, AppConfig};

// 2026-12-15 Android NativeActivity 入口（仅 android 编译；Windows 不参与）。
#[cfg(target_os = "android")]
mod android_entry;

/// 引擎自带的空白游戏，用于项目中心占位和未启用玩法模块时的启动。
fn empty_game() -> Box<dyn becf_engine::game::Game> {
    Box::new(becf_engine::game::EmptyGame::new())
}

/// 仅当显式指定游戏时返回名称：`--game <name>` / `--game=<name>` / 环境变量 `BECF_GAME`。
/// 未指定时返回 `None`，此时进入项目中心。
fn explicit_game() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if let Some(v) = a.strip_prefix("--game=") {
            return Some(v.to_ascii_lowercase());
        }
        if a == "--game" {
            if let Some(v) = args.next() {
                return Some(v.to_ascii_lowercase());
            }
        }
    }
    std::env::var("BECF_GAME").ok().map(|s| s.to_ascii_lowercase())
}

/// 通用参数取值：`--flag value` 或 `--flag=value`。
fn arg_value(flag: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if let Some(v) = a.strip_prefix(&format!("{flag}=")) {
            return Some(v.to_string());
        }
        if a == flag {
            return args.next();
        }
    }
    None
}

/// 打开项目时按 `project.json` 构造空白游戏，并给出窗口尺寸/标题。
/// 具体场景、模型和脚本由项目目录提供，引擎不内置玩法。
#[cfg(not(feature = "game_only"))]
fn build_project_game(path: &Path, backend: &str) -> Result<HubProjectGame, String> {
    let manifest = ProjectManifest::load(path);
    let name = manifest
        .as_ref()
        .map(|m| m.name.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("未命名项目")
                .to_string()
        });
    let title = format!("{name} · {backend}");
    Ok(HubProjectGame {
        game: empty_game(),
        width: 1180.0,
        height: 800.0,
        title,
    })
}

/// 正式版（只发运行时）判定：包目录里存在 `game.release` 标记，或设了
/// `BECF_RELEASE=1`。正式版不暴露编辑器/项目中心。
fn release_build() -> bool {
    // game-only 编译产物本身就是正式版：不依赖包目录标记也必须剥离编辑器。
    if cfg!(feature = "game_only") {
        return true;
    }
    if std::env::var_os("BECF_RELEASE").is_some() {
        return true;
    }
    let mut cands = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("game.release"));
        }
    }
    cands.push(std::path::PathBuf::from("game.release"));
    cands.iter().any(|p| p.exists())
}

/// 正式版要跑的游戏 id：`game.release` 里写了内容就用它。
/// 找不到标记返回 `None`，调用方使用空白游戏。
fn release_game_id() -> Option<String> {
    let mut cands = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("game.release"));
        }
    }
    cands.push(std::path::PathBuf::from("game.release"));
    for p in cands {
        if let Ok(text) = std::fs::read_to_string(&p) {
            let t = text.trim();
            if !t.is_empty() {
                return Some(t.to_ascii_lowercase());
            }
            return None;
        }
    }
    None
}

/// 项目主场景：`project.json` 的 `main_scene` > `scenes/*.bscene` > `scenes/*.scene`。
fn main_scene_of(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Ok(text) = std::fs::read_to_string(dir.join("project.json")) {
        if let Ok(j) = becf_json::parse(&text) {
            if let Some(rel) = j.get("main_scene").and_then(becf_json::Json::as_str) {
                let p = dir.join(rel);
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }
    let scenes = dir.join("scenes");
    for ext in ["bscene", "scene"] {
        let Ok(rd) = std::fs::read_dir(&scenes) else {
            continue;
        };
        let mut cands: Vec<std::path::PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case(ext))
                    .unwrap_or(false)
            })
            .collect();
        cands.sort();
        if let Some(p) = cands.into_iter().next() {
            return Some(p);
        }
    }
    None
}

/// 启动运行日志（P1）：release 默认关闭；显式 `--runlog` 或调试环境变量开启，
/// 且 release 的日志固定写 `%LOCALAPPDATA%\BECF\logs\run`，绝不落进正式包目录。
fn start_runlog(project: Option<std::path::PathBuf>, game: &str, release: bool) {
    let explicit = std::env::args().any(|a| a == "--runlog" || a.starts_with("--runlog="))
        || std::env::var("BECF_RUNLOG")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on"))
            .unwrap_or(false)
        || std::env::var("BECF_RUNLOG_DIR")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
    if release && !explicit {
        return;
    }
    // release 包内禁止落日志：即使用 --runlog，也只写用户本地日志目录。
    let release_dir = if release {
        std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .map(|p| p.join("BECF").join("logs").join("run"))
    } else {
        None
    };
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let cmdline = std::env::args().collect::<Vec<_>>().join(" ");
    let project = project.or_else(|| {
        let cwd = std::env::current_dir().ok()?;
        // 开发期：项目根有 project.json；正式包：根目录直接带 scenes/*.bscene。
        let has_scene_dir = cwd.join("scenes").is_dir();
        (cwd.join("project.json").exists() || has_scene_dir).then_some(cwd)
    });
    let scene = project.as_deref().and_then(main_scene_of);
    let name = project
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| game.to_string());
    let ctx = runlog::StartCtx {
        dir: release_dir,
        name,
        exe,
        cmdline,
        cwd,
        project_root: project.clone(),
        scene: scene.clone(),
        game: Some(game.to_string()),
        release,
    };
    if let Err(e) = runlog::start(&ctx) {
        eprintln!("[runlog] 启动失败：{e}");
        return;
    }
    runlog::install_panic_hook();
    // 扫描场景清单前先把内嵌脚本尾块（BECFSCR1/BECFPKG1）装填好，
    // 否则清单阶段可能把“磁盘无文件但内嵌命中”的脚本误报成 file_missing。
    // preload 幂等（OnceLock），失败也不影响后续磁盘回退。
    let _ = becf_engine::embedded_scripts::preload();
    if let Some(sc) = scene {
        runlog::inventory_from_path(&sc, project.as_deref());
    }
}

#[no_mangle]
pub extern "C" fn becf_run(start_in_editor: i32) -> i32 {
    // 无头全链（P0）：一条命令 创建项目/场景→建模型与空对象→挂组件与脚本→存 .bscene
    // →调用项目打包→无头运行（离屏抓帧）→退出。不建编辑器窗口、不建 GL。
    // 从无头模式创建项目（正式入口）：`--new-project <dir> [--name N] [--template 3d|2d|empty]
    // [--scripts becf,lua,py,cs] [--force]`。项目/场景/脚本模板落盘由引擎 scaffold 负责。
    #[cfg(not(feature = "game_only"))]
    if let Some(dir) = arg_value("--new-project") {
        let name = arg_value("--name");
        let template = arg_value("--template").unwrap_or_else(|| "3d".to_string());
        let scripts = arg_value("--scripts")
            .map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| {
                becf_engine::scaffold::DEFAULT_SCRIPTS
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            });
        let refs: Vec<&str> = scripts.iter().map(|s| s.as_str()).collect();
        let force = std::env::args().any(|a| a == "--force" || a == "--force=true");
        return match becf_engine::scaffold::new_project(
            std::path::Path::new(&dir),
            name.as_deref(),
            &template,
            &refs,
            force,
        ) {
            Ok(r) => {
                println!(
                    "[new-project] {} ({} 个新文件，{} 个已存在跳过)",
                    r.project.display(),
                    r.created.len(),
                    r.skipped.len()
                );
                for p in &r.created {
                    println!("[new-project]   + {}", p.display());
                }
                for p in &r.skipped {
                    println!("[new-project]   = {}", p.display());
                }
                println!("[new-project] scene {}", r.main_scene.display());
                0
            }
            Err(e) => {
                eprintln!("[new-project] 失败：{e}");
                2
            }
        };
    }

    #[cfg(not(feature = "game_only"))]
    if let Some(spec) = arg_value("--pipeline") {
        let path = std::path::PathBuf::from(&spec);
        return match becf_engine::headless_pipeline::run_file(&path) {
            Ok(r) => {
                becf_engine::headless_pipeline::print_report(&r);
                0
            }
            Err(e) => {
                eprintln!("[pipeline] 失败：{e}");
                2
            }
        };
    }
    // 音频自检入口（2026-12-11）：`BECF_AUDIO_TEST=<ogg>` 时只跑解码→出声→音量/时长核对，
    // 不建窗口。这样验证的是 mainstream.dll 本体（依赖已静态链入），不是旁路工具。
    if let Some(code) = becf_engine::audio::selftest_from_env() {
        return code;
    }

    let release = release_build();
    let start_in_editor = if release { 0 } else { start_in_editor };
    // 正式版优先读 game.release；没有标记时使用空白游戏。
    // 非正式版若显式指定 --game，也使用空白游戏，具体玩法由项目提供。
    let game_name = if release {
        Some(release_game_id().unwrap_or_else(|| "empty".to_string()))
    } else {
        explicit_game()
    };

    // G18：pyflow.dll 是唯一 Python 后端。版本不匹配属于启动致命错误；
    // DLL/符号缺失只记录 Unsupported，由脚本层映射为 py-off，不回退旧 runtime。
    if let Err(e) = becf_script::pyhost::runtime_status() {
        if e.contains("version mismatch") {
            eprintln!("{e}");
            return 1;
        }
        eprintln!("[py] {e}");
    }

    // SDF 文字验收台：三档截图 + 12px 像素对比 + 60 行面板耗时。
    if let Some(dir) = arg_value("--sdf-bench") {
        let out = std::path::PathBuf::from(&dir);
        return match becf_engine::text_bench::run(&out) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("[sdf] 失败：{e}");
                2
            }
        };
    }

    // 无头 UI 抓帧：Canvas 三模式 / 脚本驱动文本 / 相机绑定 HUD / .bscene 重开。
    // 与 --play-script 同一条场景/脚本链路，最后一步把 UI 画进帧缓冲并写 PNG。
    if let Some(spec) = arg_value("--ui-capture") {
        let path = std::path::PathBuf::from(&spec);
        return match becf_engine::ui_capture::run_file(&path) {
            Ok(r) => {
                for line in &r.log {
                    eprintln!("{line}");
                }
                eprintln!(
                    "[ui] 完成：canvases={} nodes={} frames={} shots={} reload_ui={:?} reload_canvases={:?}",
                    r.canvases,
                    r.nodes,
                    r.frames,
                    r.pngs.len(),
                    r.reload_ui_entities,
                    r.reload_canvases
                );
                for p in &r.pngs {
                    eprintln!("[ui] png {}", p.display());
                }
                if let Some(p) = &r.report_path {
                    eprintln!("[ui] report {}", p.display());
                }
                0
            }
            Err(e) => {
                eprintln!("[ui] 失败：{e}");
                2
            }
        };
    }

    // 无头 Play：同一条命令链建场景 → 进 Play 跑 N 帧 → 打印 start/update 次数。
    // 与 `--edit-script` 的区别只是最后一步不存盘走人（编辑器 Play 走同一个 SceneRuntime）。
    if let Some(script) = arg_value("--play-script") {
        let path = std::path::PathBuf::from(&script);
        match becf_engine::headless_play::run_file(&path) {
            Ok(r) => {
                for line in &r.commands {
                    eprintln!("[play] {line}");
                }
                for line in &r.log {
                    eprintln!("[play] {line}");
                }
                eprintln!(
                    "[play] 完成：entities={} scripts={} started={} skipped_disabled={} \
                     skipped_inactive={} failed={} frames={} update_calls={}",
                    r.entities,
                    r.scripts,
                    r.started,
                    r.skipped_disabled,
                    r.skipped_inactive,
                    r.failed.len(),
                    r.frames,
                    r.per_frame_calls.iter().sum::<usize>()
                );
                for (name, pos) in &r.final_positions {
                    eprintln!("[play] pos {name} = ({:.3}, {:.3}, {:.3})", pos[0], pos[1], pos[2]);
                }
                if let Some(p) = &r.save_path {
                    eprintln!("[play] 已保存 {}", p.display());
                }
                print!("[play] 场景树:\n{}", r.tree);
                return 0;
            }
            Err(e) => {
                eprintln!("[play] 失败：{e}");
                return 2;
            }
        }
    }

    // 打包前的 C# 预编译闸：`--precompile-csharp <项目目录>`。
    // 全部 .cs 用 csc 编一遍，错误带 文件:行:列，退出码 2；不建窗口、不建 GL。
    if let Some(dir) = arg_value("--precompile-csharp") {
        let code = becf_engine::csharp_precheck::run_cli(std::path::Path::new(&dir));
        return code;
    }

    // 打包前的 C# 预编译闸（闭包版）：`--precompile-csharp-list <清单 json>`，
    // 只编 main_scene 引用闭包里的脚本；清单：{"project":"...","files":["scripts/a.cs"]}。
    if let Some(list) = arg_value("--precompile-csharp-list") {
        let code = becf_engine::csharp_precheck::run_cli_list(std::path::Path::new(&list));
        return code;
    }

    // 正式包 C# 预编译：把闭包里的 .cs 编成包内 .dll（包内不再保留源码）。
    // 清单：{"project":"...","out":"<staging>","files":["scripts/a.cs"]}。
    if let Some(list) = arg_value("--pack-csharp-list") {
        let code = becf_engine::csharp_precheck::run_cli_pack_list(std::path::Path::new(&list));
        return code;
    }

    // 无头编辑：执行 JSON 命令脚本建/改场景并存盘，不进窗口、不建 GL。
    if let Some(script) = arg_value("--edit-script") {
        let path = std::path::PathBuf::from(&script);
        match becf_engine::headless_edit::run_script_file(&path) {
            Ok(r) => {
                for line in &r.log {
                    eprintln!("[edit] {line}");
                }
                eprintln!(
                    "[edit] 完成：实体 {} 个 → {}",
                    r.entities,
                    r.save_path.display()
                );
                print!("[edit] 场景树:\n{}", r.tree);
                return 0;
            }
            Err(e) => {
                eprintln!("[edit] 失败：{e}");
                return 2;
            }
        }
    }

    // 音频资产导入：`--import-audio <请求 json>`（与模型同一套 v2 契约）。
    // 请求字段：project / source / asset_id / overwrite / display_name / test_only /
    //           settings{looping,volume,normalize}。
    if let Some(path) = arg_value("--import-audio") {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("[audio] 读请求失败 {path}：{e}");
                return 2;
            }
        };
        let v = match becf_engine::editor_assetdb::parse_json(&text) {
            Some(v) => v,
            None => {
                eprintln!("[audio] 请求 JSON 解析失败：{path}");
                return 2;
            }
        };
        let s = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string()
        };
        let (project, source, id) = (s("project"), s("source"), s("asset_id"));
        if project.is_empty() || source.is_empty() || id.is_empty() {
            eprintln!("[audio] 请求缺少 project / source / asset_id：{path}");
            return 2;
        }
        let mut req = becf_engine::asset_import::ImportRequest::new(project, source, id);
        req.overwrite = v
            .get("overwrite")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        req.display_name = s("display_name");
        req.test_only = v
            .get("test_only")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        if let Some(set) = v.get("settings") {
            req.audio_settings.looping = set
                .get("looping")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            req.audio_settings.volume = set
                .get("volume")
                .and_then(|x| x.as_f64())
                .unwrap_or(1.0) as f32;
            req.audio_settings.normalize = set
                .get("normalize")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
        }
        return match becf_engine::asset_import::import_audio(&req) {
            Ok(rec) => {
                eprintln!("[audio] {}", rec.line());
                println!("{}", rec.manifest_rel);
                0
            }
            Err(e) => {
                eprintln!("[audio] 失败：{e}");
                2
            }
        };
    }

    // G 线诊断抓帧/转储 CLI（--capture/--capture-json/--capture-after/--capture-cam/
    // --dump-scene/--dump-scripts/--log-file）。无参数时 from_args 返回默认值，
    // install_log_file/apply_camera_env 均为 no-op，cfg.capture 仍为 Some 但引擎侧
    // 仅在 enabled 时建逐帧会话，热循环零额外开销。
    let capture = match CaptureConfig::from_args(std::env::args()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[capture] 参数错误: {e}");
            return 2;
        }
    };
    if let Err(e) = capture.install_log_file() {
        eprintln!("[capture] 日志文件重定向失败: {e}");
        return 2;
    }
    // 相机环境变量必须在游戏 new_game() 之前写入。
    capture.apply_camera_env();

    let mut cfg = AppConfig::default();
    cfg.start_in_editor = start_in_editor != 0;
    cfg.release_only = release;

    // 无显式游戏且非正式版：进入项目中心。
    #[cfg(not(feature = "game_only"))]
    let Some(game_name) = game_name else {
        cfg.title = "becf — 项目中心".to_string();
        cfg.width = 1280.0;
        cfg.height = 800.0;
        // 项目中心只做 2D 绘制，默认 gl（与 Hub 新建对话框默认后端一致）。
        cfg.render_backend =
            std::env::var("BECF_RENDER_BACKEND").unwrap_or_else(|_| "gl".to_string());
        cfg.capture = Some(capture);

        let hub = Hub::with_default_paths();
        start_runlog(
            std::env::var("BECF_PROJECT_ROOT")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(std::path::PathBuf::from),
            "hub",
            false,
        );
        let factory = Box::new(build_project_game);
        // 占位游戏：hub 激活期间不 update/draw，仅满足 App 持有 Game 的类型要求。
        let placeholder = empty_game();
        let rc = match run_with_hub(placeholder, cfg, hub, factory) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("[mainstream] 项目中心启动失败: {e}");
                2
            }
        };
        runlog::finish(rc, if rc == 0 { "hub exit" } else { "hub error" });
        return rc;
    };

    #[cfg(feature = "game_only")]
    let game_name = game_name.expect("正式版必须由 game.release / BECF_GAME 指定游戏 id");

    let mut game: Box<dyn becf_engine::Game> = {
        cfg.title = if cfg.start_in_editor {
            format!("becf — 编辑器 · {game_name}")
        } else {
            format!("{game_name} · becf")
        };
        cfg.width = 1180.0;
        cfg.height = 800.0;
        if let Ok(v) = std::env::var("BECF_RENDER_BACKEND") {
            let v = v.trim().to_ascii_lowercase();
            if v == "rust" || v == "cpp" {
                cfg.render_backend = v;
            }
        }
        // 通用 `.level` 宿主：项目内容（关卡 + BECF/Lua/Python 脚本 + HUD）直接跑，
        // 不再给正式包一个“空白占位”黑屏。加载失败才退回 EmptyGame，并打印原因。
        let root = std::env::var_os("BECF_PROJECT_ROOT")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_dir())
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|e| e.parent().map(|d| d.to_path_buf()))
            })
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        match becf_engine::level_game::LevelGame::load(&root) {
            Ok(g) => {
                eprintln!("[mainstream] 启动 .level 玩法宿主：{}", root.display());
                #[cfg(target_os = "android")]
                becf_engine::android_log::info(&format!(
                    "[level] load OK root={}",
                    root.display()
                ));
                Box::new(g)
            }
            Err(e) => {
                eprintln!("[mainstream] .level 宿主加载失败：{e}；退回空白占位");
                #[cfg(target_os = "android")]
                becf_engine::android_log::error(&format!(
                    "[level] load FAIL root={} err={e}；退回空白占位",
                    root.display()
                ));
                empty_game()
            }
        }
    };

    cfg.capture = Some(capture);

    if std::env::var("BECF_VIEW3D").is_ok() {
        game.set_3d(true);
    }
    // P1 运行日志：release 默认关；显式 --runlog / 调试环境变量才开，
    // 且 release 固定写 %LOCALAPPDATA%\BECF\logs\run，不落正式包目录。
    start_runlog(
        std::env::var("BECF_PROJECT_ROOT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from),
        &game_name,
        release,
    );
    let rc = match run(game, cfg) {
        Ok(()) => {
            // 退出前主动停音频流：否则音频线程在进程退出时被强拆（实测 0xC0000602）。
            becf_engine::audio::shutdown();
            0
        }
        Err(e) => {
            becf_engine::audio::shutdown();
            eprintln!("[mainstream] 引擎启动失败: {e}");
            2
        }
    };
    runlog::finish(rc, if rc == 0 { "run exit" } else { "engine error" });
    rc
}

#[no_mangle]
pub extern "C" fn becf_version() -> u32 {
    1
}

#[no_mangle]
pub extern "C" fn becf_engine_id() -> *const u8 {
    b"becf\0".as_ptr()
}

/// 无头打包入口：`becf.exe --build --project <P> …` 的落点。
///
/// launcher 只是 dll 加载器（不链接引擎），所以参数以 C 字符串数组传进来，
/// 由这里还原成 `Vec<String>` 交给 `becf_engine::pack::build_cli` ——
/// 编辑器弹窗 / 项目面板 / 无头命令行因此共用同一套打包实现。
#[no_mangle]
pub extern "C" fn becf_pack_cli(argc: i32, argv: *const *const u8) -> i32 {
    let mut args: Vec<String> = Vec::new();
    if !argv.is_null() && argc > 0 {
        for i in 0..argc as usize {
            let p = unsafe { *argv.add(i) };
            if p.is_null() {
                continue;
            }
            let mut len = 0usize;
            while unsafe { *p.add(len) } != 0 {
                len += 1;
            }
            let bytes = unsafe { std::slice::from_raw_parts(p, len) };
            args.push(String::from_utf8_lossy(bytes).into_owned());
        }
    }
    becf_engine::pack::build_cli(&args)
}

/// C# → 宿主 反向调用入口（2026-12-13）。
///
/// C# harness 用 `[DllImport("mainstream.dll")]` 解析本符号；`mainstream.dll`
/// 是进程里**已经加载**且静态链接了 `becf-script` 的模块，所以 C# 回调与
/// Rust 侧 `csharp::bridge::with_host` 用的是同一份线程本地 Host 指针。
///
/// 参数/返回协议见 `becf_script::csharp::bridge` 模块文档；返回指针只在下一次
/// 调用前有效，C# 侧必须立刻 `Marshal.PtrToStringAnsi` 拷走。
///
/// 诊断：`BECF_CS_DIAG=1` 时每次调用打印 `[cs-host] <name> <args> -> <reply>`。
#[no_mangle]
pub extern "C" fn becf_cs_host_call(
    name: *const std::os::raw::c_char,
    args_json: *const std::os::raw::c_char,
) -> *const std::os::raw::c_char {
    let name_s = unsafe { c_str(name) }.unwrap_or_default();
    let args_s = unsafe { c_str(args_json) }.unwrap_or_else(|| "[]".to_string());
    let reply = becf_script::csharp::bridge::dispatch(&name_s, &args_s);
    if std::env::var_os("BECF_CS_DIAG").is_some() {
        eprintln!("[cs-host] {name_s} {args_s} -> {reply}");
    }
    unsafe { becf_script::csharp::bridge::to_c_ptr(&reply) }
}

/// # Safety
/// 指针必须是有效 NUL 结尾字符串或空指针。
unsafe fn c_str(p: *const std::os::raw::c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    Some(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
}
