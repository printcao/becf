//! 无头全链（P0）：一条命令完成
//! 「创建项目/场景 → 建模型与空对象 → 挂组件与脚本 → 保存 `.bscene`
//!  → 调用项目打包 → 无头运行（离屏抓帧）→ 退出」。
//!
//! 入口：`becf.exe --pipeline <pipeline.json>`（由 mainstream 转发到本模块）。
//! 不改 GUI、不建编辑器窗口：前两段纯磁盘 + 实体命令链，打包段调用
//! `tools/pack-project.ps1`，运行段拉起产物 exe 并带 `--capture` 离屏出帧。
//!
//! pipeline.json（UTF-8）：
//! ```json
//! {
//!   "schema": "becf.pipeline/v1",
//!   "project": "E:\\becf\\projects\\3D贪吃蛇",
//!   "create":  { "name": "3D贪吃蛇", "template": "3d", "backend": "gl" },
//!   "scene":   { "load": "scenes/snake3d.bscene", "save": "scenes/headless.bscene" },
//!   "commands":[ {"op":"create","name":"Probe","kind":"mesh"}, ... ],
//!   "pack":    { "enabled": true, "out": "dist_headless", "backend": "gl",
//!                "features": "game_only", "no_strip": true },
//!   "run":     { "target": "package", "capture": "logs/run/snake.png",
//!                "after": 60, "res": "1180x800", "timeout_sec": 300 }
//! }
//! ```
//! * `create` 可选：项目缺 `project.json` 时才需要；已有项目直接给 `project` 即可。
//! * `scene.load` 可选（不给 = 新建空场景）；`scene.save` 必填。
//! * `commands` 与 `--edit-script` 的命令集完全一致（见 `headless_edit`）。
//! * `pack.enabled=false` 时跳过打包；`run` 段仍可指向已有产物 exe。
//! * `run.target`：`package`（默认，跑打包产物）/ `editor`（跑开发版编辑器 + 打开场景）。
//!
//! 产物：`<项目>/logs/run/<name>-<ts>.pipeline.log|.json`（阶段日志 + 机读报告）。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use becf_json::{parse, Json};

#[derive(Clone, Debug, Default)]
struct PackSpec {
    enabled: bool,
    out: Option<String>,
    backend: String,
    features: String,
    no_strip: bool,
    skip_build: bool,
}

#[derive(Clone, Debug)]
struct RunSpec {
    target: String,
    capture: PathBuf,
    after: u64,
    res: String,
    timeout_sec: u64,
    exe: Option<PathBuf>,
    /// 抓帧用的场景（默认 pipeline 保存的场景；P0-E 用运行期副本）。
    scene: Option<PathBuf>,
    /// 抓帧相机：`"entity:<名>"` / `"main"` / `[ex,ey,ez,tx,ty,tz]`；空 = 编辑器默认机位。
    camera: Option<Json>,
    /// 已解析的相机位姿表路径（写 `BECF_EDITOR_CAM_JSON`，编辑器无头抓帧按它摆机位）。
    pose_file: Option<PathBuf>,
    /// 已解析相机的人读描述（写日志 + 报告）。
    camera_desc: Option<String>,
}

/// 无头验收判据。`exit=0` 只说明进程没崩，不等于画面/脚本/像素通过。
///
/// 2D pipeline 可在 JSON 顶层写：
/// ```json
/// "acceptance": {
///   "direct_present": true,
///   "frame": true,
///   "languages": ["becf", "lua", "py"],
///   "black_events_zero": true,
///   "sprite": true
/// }
/// ```
#[derive(Clone, Debug, Default)]
struct AcceptSpec {
    enabled: bool,
    direct_present: bool,
    frame: bool,
    languages: Vec<String>,
    black_events_zero: bool,
    sprite: bool,
}

#[derive(Clone, Debug)]
struct RunEvidence {
    png: PathBuf,
    runlog: Option<PathBuf>,
    stdout: String,
    stderr: String,
    runlog_text: String,
}

/// 全链报告。
#[derive(Clone, Debug)]
pub struct PipelineReport {
    pub project: PathBuf,
    pub scene: Option<PathBuf>,
    pub packed: Option<PathBuf>,
    pub frame_png: Option<PathBuf>,
    pub runlog: Option<PathBuf>,
    /// 抓帧相机人读描述（`run.camera` 解析结果；缺省=编辑器默认机位）。
    pub camera: Option<String>,
    /// UI 运行时抓帧产物（`ui_capture` 阶段）。
    pub ui_pngs: Vec<PathBuf>,
    /// P0-I：本次导入的资产 id（按导入顺序）。
    pub assets: Vec<String>,
    /// 2D/无头验收判据的人读结果；未启用为空。
    pub acceptance: Vec<String>,
    pub stages: Vec<String>,
    pub report_log: PathBuf,
    pub report_json: PathBuf,
}

fn s_of(v: &Json, k: &str) -> Option<String> {
    v.get(k).and_then(Json::as_str).map(|s| s.to_string())
}
fn n_of(v: &Json, k: &str) -> Option<f64> {
    v.get(k).and_then(Json::as_f64)
}
fn b_of(v: &Json, k: &str) -> Option<bool> {
    v.get(k).and_then(Json::as_bool)
}

/// 读 pipeline.json 并执行。
pub fn run_file(path: &Path) -> Result<PipelineReport, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读 pipeline 脚本失败 {}：{e}", path.display()))?;
    let root = parse(&text).map_err(|e| format!("pipeline JSON 解析失败：{e}"))?;
    run(&root, path)
}

fn run(root: &Json, spec_path: &Path) -> Result<PipelineReport, String> {
    let base = spec_path.parent().unwrap_or_else(|| Path::new("."));
    let project_raw = s_of(root, "project").ok_or("pipeline 缺少 project（项目目录）")?;
    let project = resolve(base, &project_raw);
    std::fs::create_dir_all(&project)
        .map_err(|e| format!("创建项目目录失败 {}：{e}", project.display()))?;

    let logs_dir = project.join("logs").join("run");
    std::fs::create_dir_all(&logs_dir)
        .map_err(|e| format!("创建日志目录失败 {}：{e}", logs_dir.display()))?;

    let name = s_of(root, "create")
        .and_then(|_| None::<String>)
        .unwrap_or_else(|| {
            project
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("pipeline")
                .to_string()
        });
    let ts = now_stamp();
    let stem = logs_dir.join(format!("{name}-{ts}.pipeline"));
    let mut log = Plog::new(&stem)?;
    let accept = parse_accept(root.get("acceptance"));
    let is_2d = root
        .get("create")
        .and_then(|c| s_of(c, "template"))
        .map(|t| t.eq_ignore_ascii_case("2d"))
        .unwrap_or(false)
        || root.get("2d").is_some();

    let mut report = PipelineReport {
        project: project.clone(),
        scene: None,
        packed: None,
        frame_png: None,
        runlog: None,
        camera: None,
        ui_pngs: Vec::new(),
        assets: Vec::new(),
        acceptance: Vec::new(),
        stages: Vec::new(),
        report_log: PathBuf::from(format!("{}.log", stem.display())),
        report_json: PathBuf::from(format!("{}.json", stem.display())),
    };

    log.line(&format!("pipeline = {}", spec_path.display()));
    log.line(&format!("project  = {}", project.display()));

    // ---- 1. 创建项目（可选） ----
    if let Some(create) = root.get("create") {
        let pname = s_of(create, "name").unwrap_or_else(|| name.clone());
        let template = s_of(create, "template").unwrap_or_else(|| "3d".to_string());
        let backend = s_of(create, "backend").unwrap_or_else(|| "gl".to_string());
        create_project(&project, &pname, &template, &backend, &mut log)?;
        report.stages.push("create".into());
        if template.eq_ignore_ascii_case("2d") {
            report.stages.push("2d".into());
            log.line("[2d] 项目模板=2d（命令层 create kind=sprite/sprite/anim/component 由 headless_edit 执行）");
        }
    }

    if is_2d && !report.stages.iter().any(|s| s == "2d") {
        report.stages.push("2d".into());
        log.line("[2d] 项目标记为 2D（顶层 2d 段）");
    }

    // ---- 1b. 资产导入（外部模型 → assets/models/<asset>/ + asset.json） ----
    if let Some(list) = root.get("imports").and_then(Json::as_arr) {
        for (i, item) in list.iter().enumerate() {
            // `{ "asset": "x", "reimport": true }`：按 asset.json 记录的源副本重导（不要求 source）。
            if b_of(item, "reimport").unwrap_or(false) {
                let asset = s_of(item, "asset")
                    .ok_or_else(|| format!("imports[{i}] reimport 缺少 asset"))?;
                match crate::asset_import::reimport(&project, &asset) {
                    Ok(rec) => {
                        log.line(&format!("[reimport] {}", rec.line()));
                        report.assets.push(rec.asset_id.clone());
                    }
                    Err(e) => {
                        log.line(&format!("[reimport] 失败：{e}"));
                        log.flush_json(&report, false, Some(&e))?;
                        return Err(format!("资产重导失败：{e}"));
                    }
                }
                continue;
            }
            let source_raw = s_of(item, "source")
                .ok_or_else(|| format!("imports[{i}] 缺少 source"))?;
            let source = resolve(base, &source_raw);
            let asset = s_of(item, "asset").unwrap_or_else(|| {
                source
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("asset")
                    .to_string()
            });
            let mut req =
                crate::asset_import::ImportRequest::new(project.clone(), source.clone(), asset.clone());
            req.overwrite = b_of(item, "overwrite").unwrap_or(false);
            req.test_only = b_of(item, "test_only").unwrap_or(false);
            match crate::asset_import::import_model(&req) {
                Ok(rec) => {
                    log.line(&format!("[import] {}", rec.line()));
                    report.assets.push(rec.asset_id.clone());
                }
                Err(e) => {
                    log.line(&format!("[import] 失败：{e}"));
                    log.flush_json(&report, false, Some(&e))?;
                    return Err(format!("资产导入失败：{e}"));
                }
            }
        }
        if !report.assets.is_empty() {
            report.stages.push("import".into());
        }
    }

    // ---- 2. 场景编辑（建模型/空对象/组件/脚本 → 存 .bscene） ----
    let scene_cfg = root.get("scene");
    let save_rel = scene_cfg
        .and_then(|s| s_of(s, "save"))
        .ok_or("pipeline 缺少 scene.save（保存路径）")?;
    let save_path = project.join(&save_rel);
    if let Some(parent) = save_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建场景目录失败 {}：{e}", parent.display()))?;
    }
    let load_rel = scene_cfg.and_then(|s| s_of(s, "load"));
    let commands: Vec<Json> = root
        .get("commands")
        .and_then(Json::as_arr)
        .map(|a| a.to_vec())
        .unwrap_or_default();

    let mut edit = vec![
        ("name".to_string(), Json::Str(strip_ext(&save_rel))),
        ("save".to_string(), Json::Str(save_path.display().to_string())),
    ];
    if let Some(load) = &load_rel {
        edit.push(("scene".to_string(), Json::Str(project.join(load).display().to_string())));
    }
    edit.push(("commands".to_string(), Json::Arr(commands.clone())));
    let edit_found = root.get("commands").is_some() || load_rel.is_some();
    if edit_found {
        let edit_path = logs_dir.join(format!("{name}-{ts}.edit.json"));
        write_json(&edit_path, &Json::Obj(edit))?;
        log.line(&format!("[edit] 命令脚本 {}", edit_path.display()));
        match crate::headless_edit::run_script_file(&edit_path) {
            Ok(r) => {
                for l in &r.log {
                    log.line(&format!("[edit] {l}"));
                }
                log.line(&format!("[edit] 场景树:\n{}", r.tree));
                report.scene = Some(r.save_path.clone());
                report.stages.push("edit".into());
            }
            Err(e) => {
                log.line(&format!("[edit] 失败：{e}"));
                log.flush_json(&report, false, Some(&e))?;
                return Err(format!("无头编辑失败：{e}"));
            }
        }
    } else {
        // 没有命令也要保证场景存在（新建空场景 = 主相机 + 平行光）
        if !save_path.exists() {
            let mut m = crate::entity_ui::EditorModel::new(strip_ext(&save_rel));
            m.world = crate::entity::EntityWorld::new(strip_ext(&save_rel));
            crate::scene_io::save_world_to_path(&m.world, &save_path)?;
        }
        report.scene = Some(save_path.clone());
        report.stages.push("scene".into());
        log.line(&format!("[scene] 直接使用 {}", save_path.display()));
    }
    // 场景保存后回读校验：文件必须存在且能解析。
    crate::scene_io::load_world_from_path(&save_path)
        .map_err(|e| format!("场景回读失败 {}：{e}", save_path.display()))?;
    log.line(&format!("[scene] 回读 OK {}", save_path.display()));

    // ---- 2b. 无头运行期生成（P0-E：空对象 + 脚本 → 地形/相机/体积云） ----
    // 运行期对象**不**写回上面保存的初始场景；只有显式 save_runtime 才落一份新 .bscene。
    let mut runtime_scene: Option<PathBuf> = None;
    if let Some(rt_cfg) = root.get("runtime") {
        if b_of(rt_cfg, "enabled").unwrap_or(true) {
            let frames = n_of(rt_cfg, "frames").map(|v| v.max(1.0) as u64).unwrap_or(90);
            let strict = b_of(rt_cfg, "strict").unwrap_or(false);
            let require_spawn = b_of(rt_cfg, "require_spawn").unwrap_or(true);
            let dt = n_of(rt_cfg, "dt").unwrap_or(1.0 / 60.0);
            let save_runtime_rel = s_of(rt_cfg, "save_runtime");
            let inv_rel = s_of(rt_cfg, "inventory")
                .unwrap_or_else(|| format!("logs/run/{name}-{ts}.runtime.entities.json"));
            let base_rel = s_of(rt_cfg, "base").unwrap_or_else(|| ".".to_string());
            let rt_commands: Vec<Json> = rt_cfg
                .get("commands")
                .and_then(Json::as_arr)
                .map(|a| a.to_vec())
                .unwrap_or_default();

            let mut play = vec![
                ("name".to_string(), Json::Str(strip_ext(&save_rel))),
                (
                    "scene".to_string(),
                    Json::Str(save_path.display().to_string()),
                ),
                (
                    "base".to_string(),
                    Json::Str(project.join(&base_rel).display().to_string()),
                ),
                ("frames".to_string(), Json::Num(frames as f64)),
                ("dt".to_string(), Json::Num(dt)),
                (
                    "inventory".to_string(),
                    Json::Str(project.join(&inv_rel).display().to_string()),
                ),
                ("commands".to_string(), Json::Arr(rt_commands)),
            ];
            if let Some(rel) = &save_runtime_rel {
                play.push((
                    "save_runtime".to_string(),
                    Json::Str(project.join(rel).display().to_string()),
                ));
            }
            let play_path = logs_dir.join(format!("{name}-{ts}.runtime.json"));
            write_json(&play_path, &Json::Obj(play))?;
            log.line(&format!("[runtime] 运行期脚本 {}", play_path.display()));
            // C# 脚本宿主 DLL 必须以**绝对路径**交给 CLR：`ExecuteInDefaultAppDomain`
            // 收到相对路径 `target/csharp_cache\...` 时返回 0x80070002（文件未找到，实测
            // 2026-12-13，four_lang 用例）。进程 cwd = 引擎根，据此换成绝对目录。
            if std::env::var_os("BECF_CSHARP_CACHE").is_none() {
                if let Ok(cwd) = std::env::current_dir() {
                    let abs = cwd.join("target").join("csharp_cache");
                    std::env::set_var("BECF_CSHARP_CACHE", &abs);
                    log.line(&format!("[runtime] C# 缓存目录 {}", abs.display()));
                }
            }
            match crate::headless_play::run_file(&play_path) {
                Ok(rr) => {
                    for l in &rr.log {
                        log.line(&format!("[runtime] {l}"));
                    }
                    log.line(&format!(
                        "[runtime] frames={} scripts={} started={} failed={} spawned={}",
                        rr.frames,
                        rr.scripts,
                        rr.started,
                        rr.failed.len(),
                        rr.spawned
                    ));
                    for l in &rr.spawn_lines {
                        log.line(&format!("[runtime] [spawn] {l}"));
                    }
                    for l in &rr.hierarchy {
                        log.line(&format!("[runtime] [hierarchy] {l}"));
                    }
                    // 失败一律写日志；是否致命由 `runtime.strict`（默认 false）与生成结果决定。
                    if !rr.failed.is_empty() {
                        let msg = format!("运行期脚本失败：{}", rr.failed.join(" | "));
                        crate::runlog::error("runtime_script_failed", &msg);
                        if strict {
                            log.line(&format!("[runtime] {msg}（strict=true → 失败退出）"));
                            log.flush_json(&report, false, Some(&msg))?;
                            return Err(msg);
                        }
                        log.line(&format!(
                            "[runtime] 警告 {msg}（strict=false：已记 error 日志，继续）"
                        ));
                    }
                    if require_spawn && rr.spawned == 0 {
                        let msg = "运行期没有生成任何对象（脚本未调用 spawn_* 或全部失败）".to_string();
                        log.line(&format!("[runtime] {msg}"));
                        log.flush_json(&report, false, Some(&msg))?;
                        return Err(msg);
                    }
                    if let Some(p) = &rr.inventory_path {
                        log.line(&format!("[runtime] 清单 {}", p.display()));
                    }
                    if let Some(p) = &rr.save_runtime_path {
                        log.line(&format!("[runtime] 运行期场景 {}", p.display()));
                        runtime_scene = Some(p.clone());
                    }
                    report.stages.push("runtime".into());
                }
                Err(e) => {
                    log.line(&format!("[runtime] 失败：{e}"));
                    log.flush_json(&report, false, Some(&e))?;
                    return Err(format!("无头运行期失败：{e}"));
                }
            }
        }
    }

    // ---- 2.9 单独编译关卡（可选；2D/3D 共用） ----
    // `exit=0` 不算通过：必须产出非空 `.level` 且魔数为 BECFLV01。
    if let Some(bl) = root.get("build_level") {
        if b_of(bl, "enabled").unwrap_or(true) {
            let scene_rel = s_of(bl, "scene").unwrap_or_else(|| save_rel.clone());
            let scene_path = project.join(&scene_rel);
            let out_rel = s_of(bl, "out").unwrap_or_else(|| {
                let stem = Path::new(&scene_rel)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("main");
                format!("scenes/{stem}.level")
            });
            let out_path = project.join(&out_rel);
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("创建关卡目录失败 {}：{e}", parent.display()))?;
            }
            let exe = std::env::current_exe()
                .map_err(|e| format!("取当前 exe 失败：{e}"))?;
            let mut cmd = Command::new(&exe);
            cmd.arg("--build-level")
                .arg("--project")
                .arg(&project)
                .arg("--scene")
                .arg(&scene_rel)
                .arg("--out")
                .arg(&out_path);
            if b_of(bl, "include_test_only").unwrap_or(false) {
                cmd.arg("--include-test-only");
            }
            log.line(&format!(
                "[build-level] {} --build-level --project {} --scene {} --out {}",
                exe.display(),
                project.display(),
                scene_rel,
                out_path.display()
            ));
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            let out = run_captured(cmd, Duration::from_secs(300))
                .map_err(|e| format!("启动 build-level 失败：{e}"))?;
            for l in String::from_utf8_lossy(&out.stdout)
                .lines()
                .chain(String::from_utf8_lossy(&out.stderr).lines())
            {
                log.line(&format!("[build-level] {l}"));
            }
            if out.code != 0 {
                log.flush_json(&report, false, Some("build-level 失败"))?;
                return Err(format!("build-level 失败（exit={}）", out.code));
            }
            let bytes = std::fs::read(&out_path)
                .map_err(|e| format!("build-level 产物不可读 {}：{e}", out_path.display()))?;
            if bytes.len() < 8 || &bytes[0..8] != b"BECFLV01" {
                log.flush_json(&report, false, Some("build-level 魔数错误"))?;
                return Err(format!(
                    "build-level 产物不是 BECFLV01：{}",
                    out_path.display()
                ));
            }
            log.line(&format!(
                "[build-level] OK path={} bytes={} magic=BECFLV01",
                out_path.display(),
                bytes.len()
            ));
            report.stages.push("build_level".into());
        }
    }

    // ---- 3. 打包 ----
    let pack = parse_pack(root.get("pack"));
    let mut packed_dir: Option<PathBuf> = None;
    if pack.enabled {
        let engine_root = find_engine_root().ok_or(
            "找不到引擎根（需要 tools/pack-project.ps1；可设 BECF_ENGINE_ROOT）".to_string(),
        )?;
        let script = engine_root.join("tools").join("pack-project.ps1");
        if !script.exists() {
            return Err(format!("打包脚本不存在：{}", script.display()));
        }
        let out_dir = pack
            .out
            .clone()
            .map(|o| project.join(o))
            .unwrap_or_else(|| project.join("dist"));
        let mut cmd = Command::new(pwsh_exe());
        cmd.arg("-NoProfile")
            .arg("-File")
            .arg(&script)
            .arg("-Project")
            .arg(&project)
            .arg("-OutDir")
            .arg(&out_dir)
            .arg("-Backend")
            .arg(if pack.backend.is_empty() { "gl" } else { &pack.backend });
        if !pack.features.is_empty() {
            cmd.arg("-Features").arg(&pack.features);
        }
        if pack.skip_build {
            cmd.arg("-SkipBuild");
        }
        if pack.no_strip {
            cmd.arg("-NoStrip");
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        log.line(&format!(
            "[pack] {} {} -Project {} -OutDir {}",
            pwsh_exe(),
            script.display(),
            project.display(),
            out_dir.display()
        ));
        let t0 = Instant::now();
        let out = run_captured(cmd, Duration::from_secs(3600))
            .map_err(|e| format!("启动打包进程失败：{e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        for l in stdout.lines().chain(stderr.lines()) {
            log.line(&format!("[pack] {l}"));
        }
        log.line(&format!(
            "[pack] exit={} ms={}",
            out.code,
            t0.elapsed().as_millis()
        ));
        if out.code != 0 {
            log.flush_json(&report, false, Some("打包失败"))?;
            return Err(format!("项目打包失败（exit={}）", out.code));
        }
        packed_dir = Some(out_dir);
        report.packed = packed_dir.clone();
        report.stages.push("pack".into());
    }

    // ---- 3.5 UI 运行时出帧（可选；`ui_capture`，不打包不建窗） ----
    // 只声明 `ui_capture` 而没有 `run` 时，本阶段就是终点（UI-only pipeline）。
    if let Some(rel) = s_of(root, "ui_capture") {
        let spec = project.join(&rel);
        match crate::ui_capture::run_file(&spec) {
            Ok(r) => {
                for l in &r.log {
                    log.line(l);
                }
                log.line(&format!(
                    "[ui] canvases={} nodes={} shots={} reload_ui={:?}",
                    r.canvases,
                    r.nodes,
                    r.pngs.len(),
                    r.reload_ui_entities
                ));
                for p in &r.pngs {
                    report.ui_pngs.push(p.clone());
                }
                report.stages.push("ui".into());
                if root.get("run").is_none() {
                    log.flush_json(&report, true, None)?;
                    return Ok(report);
                }
            }
            Err(e) => {
                log.line(&format!("[ui] 失败：{e}"));
                log.flush_json(&report, false, Some(&e))?;
                return Err(e);
            }
        }
    }

    // ---- 4. 无头运行 + 离屏抓帧 ----
    let mut run_spec = parse_run(root.get("run"), &project, &logs_dir)?;
    // P0-E：未显式指定 run.scene 时，抓帧抓运行期场景（生成对象才会入画）。
    let cap_scene = run_spec
        .scene
        .clone()
        .or_else(|| runtime_scene.clone())
        .or_else(|| report.scene.clone());
    if run_spec.camera.is_some() {
        resolve_camera(
            &mut run_spec,
            &project,
            cap_scene.as_deref(),
            &logs_dir,
            &name,
            &ts,
            &mut log,
        )?;
        report.camera = run_spec.camera_desc.clone();
    }
    if let Some(parent) = run_spec.capture.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建抓帧目录失败 {}：{e}", parent.display()))?;
    }
    let run_result = match run_spec.target.as_str() {
        "editor" => run_editor(&project, cap_scene.as_deref(), &run_spec, &mut log),
        _ => {
            let dir = packed_dir
                .clone()
                .or_else(|| Some(project.join("dist")))
                .unwrap_or_else(|| project.join("dist"));
            run_package(&project, &dir, &run_spec, &mut log)
        }
    };
    match run_result {
        Ok(ev) => {
            match check_acceptance(&accept, &ev, &project) {
                Ok(checks) => {
                    for c in &checks {
                        log.line(&format!("[accept] {c}"));
                    }
                    report.acceptance = checks;
                }
                Err(e) => {
                    log.line(&format!("[accept] 失败：{e}"));
                    log.flush_json(&report, false, Some(&e))?;
                    return Err(e);
                }
            }
            report.frame_png = Some(ev.png);
            report.runlog = ev.runlog;
            report.stages.push("run".into());
        }
        Err(e) => {
            log.line(&format!("[run] 失败：{e}"));
            log.flush_json(&report, false, Some(&e))?;
            return Err(e);
        }
    }

    log.flush_json(&report, true, None)?;
    Ok(report)
}

/// 由 look-at 反解 (yaw, pitch)（弧度，编辑器相机口径）。
fn yaw_pitch_from_look(eye: [f32; 3], target: [f32; 3]) -> (f32, f32) {
    let d = [eye[0] - target[0], eye[1] - target[1], eye[2] - target[2]];
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-6);
    (d[0].atan2(d[2]), (d[1] / len).clamp(-1.5533, 1.5533).asin())
}

/// 解析 `run.camera` 为编辑器位姿表（`BECF_EDITOR_CAM_JSON` 口径）。
///
/// 支持：`"main"`（主相机，缺失时退回第一个相机）/ `"entity:<名>"` / 6 浮点数组。
/// 位姿表 key 同时写场景名与场景文件 stem（编辑器按场景 key 恢复机位）。
#[allow(clippy::too_many_arguments)]
fn resolve_camera(
    spec: &mut RunSpec,
    project: &Path,
    scene: Option<&Path>,
    logs_dir: &Path,
    name: &str,
    ts: &str,
    log: &mut Plog,
) -> Result<(), String> {
    let Some(cam) = spec.camera.clone() else {
        return Ok(());
    };
    let (eye, target, desc) = match &cam {
        Json::Arr(a) if a.len() == 6 => {
            let v: Vec<f32> = a.iter().filter_map(|x| x.as_f64()).map(|x| x as f32).collect();
            if v.len() != 6 {
                return Err("run.camera 数组必须是 6 个数字（ex,ey,ez,tx,ty,tz）".into());
            }
            let eye = [v[0], v[1], v[2]];
            let target = [v[3], v[4], v[5]];
            (eye, target, format!("raw eye={eye:?} target={target:?}"))
        }
        Json::Str(s) => {
            let scene = scene.ok_or("run.camera 用实体选择时必须能确定场景（run.scene/scene.save）")?;
            let world = crate::scene_io::load_world_from_path(scene)
                .map_err(|e| format!("相机解析读场景失败 {}：{e}", scene.display()))?;
            let ent = if s == "main" || s.eq_ignore_ascii_case("scene") {
                world
                    .entities
                    .iter()
                    .find(|e| e.cameras.iter().any(|c| c.main && c.enabled))
                    .or_else(|| world.entities.iter().find(|e| e.cameras.iter().any(|c| c.enabled)))
                    .ok_or_else(|| format!("场景里没有可用相机：{}", scene.display()))?
            } else if let Some(want) = s.strip_prefix("entity:").or_else(|| s.strip_prefix("entity=")) {
                world
                    .entities
                    .iter()
                    .find(|e| e.name == want)
                    .ok_or_else(|| {
                        let names: Vec<&str> =
                            world.entities.iter().map(|e| e.name.as_str()).collect();
                        format!("找不到相机实体「{want}」；候选实体：{}", names.join(", "))
                    })?
            } else {
                return Err(format!(
                    "run.camera 只支持 \"main\" / \"entity:<名>\" / 6 浮点数组，收到「{s}」"
                ));
            };
            let c = ent
                .cameras
                .iter()
                .find(|c| c.enabled)
                .or_else(|| ent.cameras.first())
                .ok_or_else(|| format!("实体「{}」没有 Camera 组件", ent.name))?;
            let (wpos, wyaw, _) = world
                .world_transform(ent.id)
                .unwrap_or((ent.transform.pos, ent.transform.yaw, ent.transform.scale));
            let pos = wpos;
            let eye = c.eye.unwrap_or(pos);
            // 相机朝向取 **世界** yaw（子相机跟着父级的位移/旋转走）。
            let target = c.target.unwrap_or([
                eye[0] - wyaw.sin(),
                eye[1],
                eye[2] - wyaw.cos(),
            ]);
            let d = format!(
                "entity={} id=#{} type=camera pos={:.3},{:.3},{:.3} fov={:.1} near={:.3} far={:.1} \
                 main={} target={:.3},{:.3},{:.3}",
                ent.name,
                ent.id.0,
                eye[0],
                eye[1],
                eye[2],
                c.fov_y.to_degrees(),
                c.near,
                c.far,
                c.main,
                target[0],
                target[1],
                target[2]
            );
            crate::runlog::camera(
                ent.id.0,
                &ent.name,
                eye,
                yaw_pitch_from_look(eye, target).0.to_degrees(),
                yaw_pitch_from_look(eye, target).1.to_degrees(),
                c.fov_y.to_degrees(),
                c.near,
                c.far,
                c.main,
                c.eye,
                c.target,
            );
            (eye, target, d)
        }
        other => {
            return Err(format!("run.camera 类型不支持：{other:?}（字符串或 6 浮点数组）"))
        }
    };
    let (yaw, pitch) = yaw_pitch_from_look(eye, target);
    let pose = Json::Obj(vec![
        ("pos".into(), Json::Arr(eye.iter().map(|v| Json::Num(*v as f64)).collect())),
        ("yaw".into(), Json::Num(yaw as f64)),
        ("pitch".into(), Json::Num(pitch as f64)),
        ("pivot".into(), Json::Arr(target.iter().map(|v| Json::Num(*v as f64)).collect())),
    ]);
    let mut poses: Vec<(String, Json)> = Vec::new();
    let scene_label = scene.as_ref().map(|p| p.display().to_string());
    if let Some(sc) = scene {
        // 编辑器位姿表的 key = 它自己打开的 scene_path 字符串（与 BECF_EDITOR_OPEN_SCENE 同串）。
        poses.push((sc.display().to_string(), pose.clone()));
        if let Some(stem) = sc.file_stem().and_then(|s| s.to_str()) {
            poses.push((stem.to_string(), pose.clone()));
        }
        if let Ok(w) = crate::scene_io::load_world_from_path(sc) {
            if !w.scene_name.is_empty() {
                poses.push((w.scene_name.clone(), pose.clone()));
            }
        }
    }
    poses.push((strip_ext(name), pose.clone()));
    let doc = Json::Obj(vec![
        ("version".into(), Json::Num(1.0)),
        ("poses".into(), Json::Obj(poses)),
    ]);
    let path = logs_dir.join(format!("{name}-{ts}.camera.json"));
    write_json(&path, &doc)?;
    spec.pose_file = Some(path.clone());
    spec.camera_desc = Some(desc.clone());
    log.line(&format!(
        "[camera] {desc} rot=yaw={:.2},pitch={:.2} pose={}",
        yaw.to_degrees(),
        pitch.to_degrees(),
        path.display()
    ));
    let _ = project;
    Ok(())
}

fn strip_ext(rel: &str) -> String {
    let p = Path::new(rel);
    p.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("scene")
        .to_string()
}

fn resolve(base: &Path, rel: &str) -> PathBuf {
    let p = PathBuf::from(rel);
    if p.is_absolute() {
        p
    } else {
        base.join(p)
    }
}

/// 建项目：project.json（含 main_scene）+ build.json + scenes/ + scripts/。
fn create_project(
    dir: &Path,
    name: &str,
    template: &str,
    backend: &str,
    log: &mut Plog,
) -> Result<(), String> {
    let manifest = dir.join("project.json");
    if !manifest.exists() {
        let m = crate::hub::ProjectManifest::new(
            name.to_string(),
            dir.display().to_string(),
            template.to_string(),
            backend.to_string(),
            unix_now(),
        );
        m.save(dir)?;
        log.line(&format!("[create] 写 {}", manifest.display()));
    }
    crate::hub::ProjectManifest::scaffold(dir, name, template, backend)?;
    log.line(&format!(
        "[create] 脚手架 OK（project.json/build.json/scenes/scripts） dir={}",
        dir.display()
    ));
    Ok(())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_stamp() -> String {
    // 文件名时间戳：本地时间（UTC+8）到秒。
    let secs = unix_now() as i64 + 8 * 3600;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}-{h:02}{mi:02}{s:02}")
}

fn parse_pack(v: Option<&Json>) -> PackSpec {
    let mut p = PackSpec {
        enabled: false,
        out: None,
        backend: "gl".to_string(),
        features: String::new(),
        no_strip: false,
        skip_build: false,
    };
    if let Some(v) = v {
        p.enabled = b_of(v, "enabled").unwrap_or(true);
        p.out = s_of(v, "out");
        if let Some(b) = s_of(v, "backend") {
            p.backend = b;
        }
        if let Some(f) = s_of(v, "features") {
            p.features = f;
        }
        p.no_strip = b_of(v, "no_strip").unwrap_or(false);
        p.skip_build = b_of(v, "skip_build").unwrap_or(false);
    }
    p
}

/// 解析 `acceptance`；只有写了这个对象才启用。2D 项目建议全开。
fn parse_accept(v: Option<&Json>) -> AcceptSpec {
    let mut a = AcceptSpec::default();
    let Some(v) = v else {
        return a;
    };
    a.enabled = b_of(v, "enabled").unwrap_or(true);
    a.direct_present = b_of(v, "direct_present").unwrap_or(false);
    a.frame = b_of(v, "frame").unwrap_or(false);
    a.black_events_zero = b_of(v, "black_events_zero").unwrap_or(false);
    a.sprite = b_of(v, "sprite").unwrap_or(false);
    if let Some(list) = v.get("languages").and_then(Json::as_arr) {
        a.languages = list
            .iter()
            .filter_map(Json::as_str)
            .map(|s| s.to_ascii_lowercase())
            .collect();
    }
    a
}

fn kv_f32(line: &str, key: &str) -> Option<f32> {
    let pat = format!("{key}=");
    let i = line.find(&pat)? + pat.len();
    let rest = &line[i..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+'))
        .unwrap_or(rest.len());
    rest[..end].parse::<f32>().ok()
}

fn kv_bool(line: &str, key: &str) -> Option<bool> {
    let pat = format!("{key}=");
    let i = line.find(&pat)? + pat.len();
    let rest = &line[i..];
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    match rest[..end].to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "ok" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn sprite_line_ok(line: &str) -> bool {
    line.contains("[sprite]")
        && ["entity=", "clip=", "frame=", "fps=", "playing="]
            .iter()
            .all(|k| line.contains(k))
}

/// 检查 2D 画面/脚本/像素/精灵日志；返回人读结果，任一必需项不满足即失败。
fn check_acceptance(
    spec: &AcceptSpec,
    ev: &RunEvidence,
    project: &Path,
) -> Result<Vec<String>, String> {
    if !spec.enabled {
        return Ok(Vec::new());
    }
    let all = format!("{}\n{}\n{}", ev.stdout, ev.stderr, ev.runlog_text);
    let lines: Vec<&str> = all.lines().collect();
    let mut out = Vec::new();

    if spec.direct_present {
        let ok = lines.iter().any(|l| l.contains("direct_present=1"));
        out.push(format!("direct_present={}", if ok { "1" } else { "0" }));
        if !ok {
            return Err(format!(
                "验收失败：没有 [render] direct_present=1\n{}",
                out.join("\n")
            ));
        }
    }

    if spec.frame {
        let frame_line = lines
            .iter()
            .rev()
            .find(|l| l.contains("[frame]") && l.contains("tris=") && l.contains("draws="));
        let Some(line) = frame_line else {
            return Err("验收失败：没有 [frame] tris=... draws=... 行".into());
        };
        let tris = kv_f32(line, "tris").unwrap_or(0.0);
        let draws = kv_f32(line, "draws").unwrap_or(0.0);
        let black = kv_bool(line, "black").unwrap_or(false);
        out.push(format!(
            "frame tris={tris:.0} draws={draws:.0} black={}",
            black as u8
        ));
        if tris <= 0.0 || draws <= 0.0 || black {
            return Err(format!("验收失败：帧判据不满足（{line}）"));
        }
    }

    if !spec.languages.is_empty() {
        let mut got = Vec::new();
        for want in &spec.languages {
            let ok = lines.iter().any(|l| {
                l.contains("[script-lang]")
                    && l.contains(&format!("language={want}"))
                    && l.contains("exec=ok")
            });
            got.push(format!("{want}={}", if ok { "ok" } else { "missing" }));
            if !ok {
                return Err(format!(
                    "验收失败：语言 {} 没有 exec=ok（现在：{}）",
                    want,
                    got.join(",")
                ));
            }
        }
        out.push(format!("languages {}", got.join(",")));
    }

    if spec.black_events_zero {
        let mut black_events = None;
        for l in &lines {
            if let Some(v) = kv_f32(l, "black_events") {
                black_events = Some(v);
            }
        }
        let Some(v) = black_events else {
            return Err("验收失败：日志没有 black_events=0（包内运行日志未给出黑帧统计）".into());
        };
        out.push(format!("black_events={v:.0}"));
        if v > 0.0 {
            return Err(format!("验收失败：black_events={v:.0}"));
        }
    }

    if spec.sprite {
        let sprite_lines: Vec<&&str> = lines.iter().filter(|l| sprite_line_ok(l)).collect();
        out.push(format!("sprite_lines={}", sprite_lines.len()));
        if sprite_lines.is_empty() {
            return Err(
                "验收失败：没有 [sprite] entity=... clip=... frame=... fps=... playing=... 行"
                    .into(),
            );
        }
    }

    // 帧文件必须真实存在且非空，避免“exit 0 但没出图”。
    let n = std::fs::metadata(&ev.png).map(|m| m.len()).unwrap_or(0);
    out.push(format!("png={} bytes={n}", ev.png.display()));
    if n == 0 {
        return Err(format!("验收失败：抓帧为空 {}", ev.png.display()));
    }
    let _ = project;
    Ok(out)
}

fn parse_run(v: Option<&Json>, project: &Path, logs_dir: &Path) -> Result<RunSpec, String> {
    let mut r = RunSpec {
        target: "package".to_string(),
        capture: logs_dir.join("frame.png"),
        after: 60,
        res: "1180x800".to_string(),
        timeout_sec: 300,
        exe: None,
        scene: None,
        camera: None,
        pose_file: None,
        camera_desc: None,
    };
    if let Some(v) = v {
        if let Some(t) = s_of(v, "target") {
            r.target = t.to_ascii_lowercase();
        }
        if let Some(c) = s_of(v, "capture") {
            r.capture = project.join(c);
        }
        if let Some(a) = n_of(v, "after") {
            r.after = a.max(1.0) as u64;
        }
        if let Some(res) = s_of(v, "res") {
            r.res = res;
        }
        if let Some(t) = n_of(v, "timeout_sec") {
            r.timeout_sec = t.max(10.0) as u64;
        }
        if let Some(e) = s_of(v, "exe") {
            r.exe = Some(project.join(e));
        }
        if let Some(s) = s_of(v, "scene") {
            r.scene = Some(project.join(s));
        }
        if let Some(c) = v.get("camera") {
            r.camera = Some(c.clone());
        }
    }
    Ok(r)
}

struct CmdOut {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// 跑子进程并收集输出（stdout/stderr 分别线程读，避免管道塞满）。
fn run_captured(mut cmd: Command, timeout: Duration) -> std::io::Result<CmdOut> {
    use std::io::Read as _;
    cmd.stdin(Stdio::null());
    let mut child = cmd.spawn()?;
    let mut so = child.stdout.take();
    let mut se = child.stderr.take();
    let h1 = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = so.take() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let h2 = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = se.take() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let t0 = Instant::now();
    let code = loop {
        if let Some(st) = child.try_wait()? {
            break st.code().unwrap_or(-1);
        }
        if t0.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            break -9;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = h1.join().unwrap_or_default();
    let stderr = h2.join().unwrap_or_default();
    Ok(CmdOut { code, stdout, stderr })
}

fn find_engine_root() -> Option<PathBuf> {
    if let Ok(r) = std::env::var("BECF_ENGINE_ROOT") {
        let p = PathBuf::from(r);
        if p.join("tools").join("pack-project.ps1").exists() {
            return Some(p);
        }
    }
    let mut dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    loop {
        if dir.join("tools").join("pack-project.ps1").exists() {
            return Some(dir);
        }
        dir = dir.parent()?.to_path_buf();
    }
}

/// 找 pwsh 7：PATH 里的 `pwsh` 可能被 5.1 包装器遮蔽（pack-project 要求 pwsh 7）。
fn pwsh_exe() -> String {
    if let Ok(p) = std::env::var("BECF_PWSH") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        cands.push(PathBuf::from(local).join("Microsoft/WindowsApps/pwsh.exe"));
    }
    if let Ok(pf) = std::env::var("ProgramFiles") {
        cands.push(PathBuf::from(pf).join("PowerShell/7/pwsh.exe"));
    }
    for p in cands {
        if p.exists() {
            return p.display().to_string();
        }
    }
    "pwsh".to_string()
}

fn read_build_json(dir: &Path) -> Json {
    let p = dir.join("build.json");
    std::fs::read_to_string(&p)
        .ok()
        .and_then(|t| parse(&t).ok())
        .unwrap_or(Json::Null)
}

fn log_run_lines(prefix: &str, stdout: &str, stderr: &str, log: &mut Plog) {
    for l in stdout.lines().chain(stderr.lines()) {
        if l.contains("[sprite]") {
            log.line(l.trim_start());
        } else {
            log.line(&format!("[{prefix}] {l}"));
        }
    }
}

fn run_package(
    project: &Path,
    out_dir: &Path,
    spec: &RunSpec,
    log: &mut Plog,
) -> Result<RunEvidence, String> {
    let build = read_build_json(project);
    let exe_name = s_of(&build, "name").unwrap_or_else(|| {
        project
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("game")
            .to_string()
    });
    let exe = spec
        .exe
        .clone()
        .unwrap_or_else(|| out_dir.join(format!("{exe_name}.exe")));
    if !exe.exists() {
        return Err(format!("产物 exe 不存在：{}", exe.display()));
    }
    let mut cmd = Command::new(&exe);
    cmd.current_dir(out_dir)
        .arg("--capture")
        .arg(&spec.capture)
        .arg("--capture-after")
        .arg(spec.after.to_string())
        .arg("--res")
        .arg(&spec.res)
        .arg("--capture-timeout")
        .arg(spec.timeout_sec.to_string())
        .env("BECF_RUNLOG", "1")
        .env("BECF_RUNLOG_DIR", project.join("logs").join("run"));
    log.line(&format!(
        "[run] {} --capture {} --capture-after {} --res {}",
        exe.display(),
        spec.capture.display(),
        spec.after,
        spec.res
    ));
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let t0 = Instant::now();
    let out = run_captured(cmd, Duration::from_secs(spec.timeout_sec + 30))
        .map_err(|e| format!("启动产物失败：{e}"))?;
    let so = String::from_utf8_lossy(&out.stdout).to_string();
    let se = String::from_utf8_lossy(&out.stderr).to_string();
    log_run_lines("game", &so, &se, log);
    log.line(&format!(
        "[run] exit={} ms={}",
        out.code,
        t0.elapsed().as_millis()
    ));
    if out.code != 0 {
        return Err(format!("无头运行失败（exit={}）", out.code));
    }
    let png = locate_png(&spec.capture)?;
    let runlog = se
        .lines()
        .chain(so.lines())
        .find_map(|l| l.split("本次运行日志：").nth(1))
        .map(|rest| PathBuf::from(rest.split('（').next().unwrap_or(rest).trim()))
        .map(|p| {
            if p.is_absolute() {
                p
            } else {
                out_dir.join(p)
            }
        });
    let runlog_text = runlog
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    log.line(&format!("[run] 帧 {}", png.display()));
    if let Some(r) = &runlog {
        log.line(&format!("[run] 运行日志 {}", r.display()));
    }
    Ok(RunEvidence {
        png,
        runlog,
        stdout: so,
        stderr: se,
        runlog_text,
    })
}

fn run_editor(
    project: &Path,
    scene: Option<&Path>,
    spec: &RunSpec,
    log: &mut Plog,
) -> Result<RunEvidence, String> {
    let root = find_engine_root().ok_or("找不到引擎根（tools/pack-project.ps1）".to_string())?;
    let exe = spec.exe.clone().unwrap_or_else(|| root.join("target").join("debug").join("becf.exe"));
    let dll = exe.with_file_name("mainstream.dll");
    if !exe.exists() || !dll.exists() {
        return Err(format!(
            "开发版入口不存在：{} / {}（先 cargo build -p becf -p mainstream）",
            exe.display(),
            dll.display()
        ));
    }
    let scene = scene
        .map(|p| p.to_path_buf())
        .or_else(|| {
            std::fs::read_to_string(project.join("project.json"))
                .ok()
                .and_then(|t| parse(&t).ok())
                .and_then(|j| s_of(&j, "main_scene"))
                .map(|s| project.join(s))
        });
    let mut cmd = Command::new(&exe);
    cmd.arg("--dll")
        .arg(&dll)
        .arg("--game")
        .arg("empty")
        .arg("--capture")
        .arg(&spec.capture)
        .arg("--capture-after")
        .arg(spec.after.to_string())
        .arg("--res")
        .arg(&spec.res)
        .arg("--capture-timeout")
        .arg(spec.timeout_sec.to_string())
        .env("BECF_PROJECT_ROOT", project)
        .env("BECF_RUNLOG", "1")
        .env("BECF_RUNLOG_DIR", project.join("logs").join("run"));
    if let Some(pose) = &spec.pose_file {
        cmd.env("BECF_EDITOR_CAM_JSON", pose);
    }
    if let Some(sc) = &scene {
        if sc.exists() {
            cmd.env("BECF_EDITOR_OPEN_SCENE", sc);
        }
    }
    log.line(&format!(
        "[run:editor] {} --capture {} --capture-after {} scene={} camera={}",
        exe.display(),
        spec.capture.display(),
        spec.after,
        scene
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(main)".into()),
        spec.camera_desc.clone().unwrap_or_else(|| "(editor-default)".into())
    ));
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = run_captured(cmd, Duration::from_secs(spec.timeout_sec + 30))
        .map_err(|e| format!("启动开发版失败：{e}"))?;
    let so = String::from_utf8_lossy(&out.stdout).to_string();
    let se = String::from_utf8_lossy(&out.stderr).to_string();
    log_run_lines("editor", &so, &se, log);
    log.line(&format!("[run:editor] exit={}", out.code));
    if out.code != 0 {
        return Err(format!("编辑器无头运行失败（exit={}）", out.code));
    }
    let png = locate_png(&spec.capture)?;
    let runlog = se
        .lines()
        .chain(so.lines())
        .find_map(|l| l.split("本次运行日志：").nth(1))
        .map(|rest| PathBuf::from(rest.split('（').next().unwrap_or(rest).trim()))
        .map(|p| {
            if p.is_absolute() {
                p
            } else {
                project.join(p)
            }
        });
    let runlog_text = runlog
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    Ok(RunEvidence {
        png,
        runlog,
        stdout: so,
        stderr: se,
        runlog_text,
    })
}

/// capture 实际文件名会追加 `_<backend>_fNNNN`；按 stem 找最新 PNG。
fn locate_png(want: &Path) -> Result<PathBuf, String> {
    if want.exists() {
        return Ok(want.to_path_buf());
    }
    let dir = want.parent().unwrap_or_else(|| Path::new("."));
    let stem = want
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("frame");
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for e in std::fs::read_dir(dir)
        .map_err(|e| format!("读抓帧目录失败 {}：{e}", dir.display()))?
        .filter_map(|e| e.ok())
    {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else { continue };
        if name.starts_with(stem) && name.ends_with(".png") {
            let t = e.metadata().and_then(|m| m.modified()).ok();
            if let Some(t) = t {
                if best.as_ref().map(|(bt, _)| t > *bt).unwrap_or(true) {
                    best = Some((t, p));
                }
            }
        }
    }
    best.map(|(_, p)| p)
        .ok_or_else(|| format!("没有找到抓帧 PNG（期望 {} 前缀）", want.display()))
}

fn write_json(path: &Path, j: &Json) -> Result<(), String> {
    std::fs::write(path, j.dump_pretty()).map_err(|e| format!("写 {} 失败：{e}", path.display()))
}

struct Plog {
    stem: PathBuf,
    lines: Vec<String>,
}

impl Plog {
    fn new(stem: &Path) -> Result<Self, String> {
        Ok(Self {
            stem: stem.to_path_buf(),
            lines: Vec::new(),
        })
    }
    fn line(&mut self, s: &str) {
        println!("[pipeline] {s}");
        self.lines.push(s.to_string());
    }
    fn flush_json(
        &mut self,
        r: &PipelineReport,
        ok: bool,
        err: Option<&str>,
    ) -> Result<(), String> {
        let log_path = self.stem.with_extension("log");
        std::fs::write(&log_path, self.lines.join("\n") + "\n")
            .map_err(|e| format!("写 {} 失败：{e}", log_path.display()))?;
        let mut stages = String::new();
        for s in &r.stages {
            if !stages.is_empty() {
                stages.push(',');
            }
            stages.push_str(&format!("\"{s}\""));
        }
        let esc = |p: &Option<PathBuf>| {
            p.as_ref()
                .map(|p| p.display().to_string().replace('\\', "\\\\"))
                .unwrap_or_default()
        };
        let mut assets = String::new();
        for a in &r.assets {
            if !assets.is_empty() {
                assets.push(',');
            }
            assets.push_str(&format!("\"{}\"", a.replace('"', "'")));
        }
        let mut acceptance = String::new();
        for a in &r.acceptance {
            if !acceptance.is_empty() {
                acceptance.push(',');
            }
            acceptance.push_str(&format!(
                "\"{}\"",
                a.replace('\\', "\\\\").replace('"', "'")
            ));
        }
        let json = format!(
            "{{\n  \"schema\": \"becf.pipeline.report/v1\",\n  \"ok\": {},\n  \"error\": \"{}\",\n  \
             \"project\": \"{}\",\n  \"scene\": \"{}\",\n  \"packed\": \"{}\",\n  \
             \"frame_png\": \"{}\",\n  \"runlog\": \"{}\",\n  \"camera\": \"{}\",\n  \"assets\": [{}],\n  \
             \"acceptance\": [{}],\n  \"stages\": [{}],\n  \"log\": \"{}\"\n}}\n",
            ok,
            err.unwrap_or("").replace('\\', "\\\\").replace('"', "'"),
            r.project.display().to_string().replace('\\', "\\\\"),
            esc(&r.scene),
            esc(&r.packed),
            esc(&r.frame_png),
            esc(&r.runlog),
            r.camera
                .clone()
                .unwrap_or_default()
                .replace('\\', "\\\\")
                .replace('"', "'"),
            assets,
            acceptance,
            stages,
            log_path.display().to_string().replace('\\', "\\\\"),
        );
        let json_path = self.stem.with_extension("json");
        std::fs::write(&json_path, json)
            .map_err(|e| format!("写 {} 失败：{e}", json_path.display()))?;
        println!("[pipeline] 报告 {} / {}", log_path.display(), json_path.display());
        Ok(())
    }
}

/// 供 `becf --pipeline` 直接打印报告。
pub fn print_report(r: &PipelineReport) {
    println!("[pipeline] OK stages={:?}", r.stages);
    println!("[pipeline] 场景 {}", r.scene.as_ref().map(|p| p.display().to_string()).unwrap_or_default());
    println!("[pipeline] 包   {}", r.packed.as_ref().map(|p| p.display().to_string()).unwrap_or_default());
    println!("[pipeline] 帧   {}", r.frame_png.as_ref().map(|p| p.display().to_string()).unwrap_or_default());
    println!("[pipeline] 日志 {}", r.runlog.as_ref().map(|p| p.display().to_string()).unwrap_or_default());
    if let Some(c) = &r.camera {
        println!("[pipeline] 相机 {c}");
    }
    for a in &r.acceptance {
        println!("[pipeline] 验收 {a}");
    }
}

/// 未用但保留：把 Reader 读完（诊断用）。
#[allow(dead_code)]
fn read_all(mut r: impl Read) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = r.read_to_end(&mut buf);
    buf
}



