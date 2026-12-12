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
#[cfg(not(feature = "game_only"))]
use becf_engine::{run_with_hub, Hub, HubProjectGame};
use becf_engine::{run, AppConfig};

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

#[no_mangle]
pub extern "C" fn becf_run(start_in_editor: i32) -> i32 {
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
        let factory = Box::new(build_project_game);
        // 占位游戏：hub 激活期间不 update/draw，仅满足 App 持有 Game 的类型要求。
        let placeholder = empty_game();
        return match run_with_hub(placeholder, cfg, hub, factory) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("[mainstream] 项目中心启动失败: {e}");
                2
            }
        };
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
        eprintln!("[mainstream] 启动空白游戏占位：{game_name}");
        empty_game()
    };

    cfg.capture = Some(capture);

    if std::env::var("BECF_VIEW3D").is_ok() {
        game.set_3d(true);
    }
    match run(game, cfg) {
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
    }
}

#[no_mangle]
pub extern "C" fn becf_version() -> u32 {
    1
}

#[no_mangle]
pub extern "C" fn becf_engine_id() -> *const u8 {
    b"becf\0".as_ptr()
}
