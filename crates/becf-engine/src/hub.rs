//! 项目中心（Unity Hub 风格）：无参启动时的项目列表 / 新建 / 打开 / 持久化。
//!
//! 设计约束（2026-12-09，C 线 UI 组）：
//! - **逐帧驱动、不自建窗口/事件循环**：宿主（B 线 app.rs）在主循环里每帧调用
//!   [`Hub::frame`]，用返回的 [`HubOutcome`] 决定是否进入编辑器。
//! - 所有可点控件都有真实动作；暂未实现的能力一律禁用并给悬停说明，不画死按钮。
//! - 项目数据默认落 `<cwd|exe>/user/projects.json`，新项目默认落 `<cwd|exe>/projects/<name>`，
//!   严禁写 C 盘（测试临时目录走 `CARGO_TARGET_TMPDIR`，即 target 盘）。
//!
//! 持久化用引擎自带的 `becf-json`（零第三方依赖），不引入 serde/chrono。

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Rect, Vec2};
use becf_core::text::FontSet;
use becf_core::VERSION;
use becf_json::Json;

use crate::input::Input;
use crate::theme::*;
use crate::ui::{Btn, Ui, UiState};

/// projects.json 的 schema 版本。
pub const STORE_SCHEMA_VERSION: u32 = 1;
/// 每个项目目录内的清单文件名。
pub const PROJECT_MANIFEST_NAME: &str = "project.json";
/// 用户级项目列表文件名。
pub const PROJECTS_STORE_NAME: &str = "projects.json";

/// 允许的渲染后端（与 app.rs 的解析口径一致：gl 稳定默认，vk 实验，cpp/rust 备选）。
pub const BACKENDS: [&str; 4] = ["gl", "vk", "cpp", "rust"];
/// 项目模板（空 / 2D / 3D）。
pub const TEMPLATES: [&str; 3] = ["empty", "2d", "3d"];
/// 模板中文显示。顺序与 [`TEMPLATES`] 对齐（索引即 template 序号）。
///
/// Unity 语义：2D / 3D 是**项目类型**（决定编辑器视图维度），不是可选皮肤。
pub const TEMPLATE_LABELS: [&str; 3] = ["空项目", "2D 游戏", "3D 游戏"];
/// 后端中文显示（vk 标注实验）。
pub const BACKEND_LABELS: [&str; 4] = ["gl 稳定", "vk 实验", "cpp", "rust"];

/// 默认用户数据目录：`BECF_USER_DIR` 覆盖，否则运行期解析 `<cwd|exe>/user`
/// （运行期相对解析，不写死构建机绝对路径）。
pub fn default_user_dir() -> PathBuf {
    becf_core::dev_dir(Some("BECF_USER_DIR"), "user")
}

/// 默认新项目根目录：`BECF_PROJECTS_ROOT` 覆盖，否则运行期解析 `<cwd|exe>/projects`。
pub fn default_projects_root() -> PathBuf {
    becf_core::dev_dir(Some("BECF_PROJECTS_ROOT"), "projects")
}

/// 打包默认输出目录：开发包 `<cwd|exe>/dist_gl`，正式包 `<cwd|exe>/dist`。
pub fn default_pack_dir(mode: PackMode) -> String {
    match mode {
        PackMode::Release => becf_core::dev_dir(Some("BECF_PACK_DIR"), "dist")
            .display()
            .to_string(),
        PackMode::Dev => becf_core::dev_dir(Some("BECF_PACK_DIR"), "dist_gl")
            .display()
            .to_string(),
    }
}

/// 定位仓库根（含 `tools/pack-project.ps1`）。优先 `BECF_ROOT`，其次从当前 exe 向上找，
/// 最后回退当前工作目录。正式安装目录不含 tools，此时返回 None（UI 会明确报错）。
pub fn repo_root() -> Option<PathBuf> {
    if let Ok(r) = std::env::var("BECF_ROOT") {
        let p = PathBuf::from(r);
        if p.join("tools").join("pack-project.ps1").is_file() {
            return Some(p);
        }
    }
    let mut dir = std::env::current_exe().ok()?;
    dir.pop(); // file
    for _ in 0..8 {
        if dir.join("tools").join("pack-project.ps1").is_file() {
            return Some(dir);
        }
        if !dir.pop() {
            break;
        }
    }
    let cwd = std::env::current_dir().ok()?;
    if cwd.join("tools").join("pack-project.ps1").is_file() {
        Some(cwd)
    } else {
        None
    }
}

/// 一条最近/已登记项目记录（projects.json 的 `projects[]` 元素）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRecord {
    pub name: String,
    /// 绝对路径（规范化后的字符串，比较时忽略大小写）。
    pub path: String,
    /// 渲染后端短标识：gl/vk/cpp/rust。
    pub backend: String,
    /// 模板：empty/2d/3d。
    pub template: String,
    /// 创建时间（Unix 秒）。
    pub created_at: u64,
    /// 最近打开时间（Unix 秒）。
    pub last_opened: u64,
    pub starred: bool,
}

impl ProjectRecord {
    fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("name".into(), Json::Str(self.name.clone())),
            ("path".into(), Json::Str(self.path.clone())),
            ("backend".into(), Json::Str(self.backend.clone())),
            ("template".into(), Json::Str(self.template.clone())),
            ("created_at".into(), Json::Num(self.created_at as f64)),
            ("last_opened".into(), Json::Num(self.last_opened as f64)),
            ("starred".into(), Json::Bool(self.starred)),
        ])
    }

    fn from_json(v: &Json) -> Option<Self> {
        let name = v.get("name").and_then(Json::as_str)?.to_string();
        let path = v.get("path").and_then(Json::as_str)?.to_string();
        Some(ProjectRecord {
            name,
            path,
            backend: v
                .get("backend")
                .and_then(Json::as_str)
                .unwrap_or("gl")
                .to_string(),
            template: v
                .get("template")
                .and_then(Json::as_str)
                .unwrap_or("empty")
                .to_string(),
            created_at: v.get("created_at").and_then(Json::as_f64).unwrap_or(0.0) as u64,
            last_opened: v
                .get("last_opened")
                .and_then(Json::as_f64)
                .unwrap_or(0.0) as u64,
            starred: v.get("starred").and_then(Json::as_bool).unwrap_or(false),
        })
    }
}

/// `<cwd|exe>/user/projects.json` 的内存模型。
#[derive(Clone, Debug, Default)]
pub struct ProjectStore {
    pub version: u32,
    /// 最近打开的项目路径（冗余字段，便于宿主快速恢复）。
    pub last_opened: Option<String>,
    pub projects: Vec<ProjectRecord>,
}

impl ProjectStore {
    /// 从文件加载；文件缺失/损坏时返回空列表（不 panic，损坏文件不覆盖，由 save 时重建）。
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(root) = becf_json::parse(&text) else {
            return Self::default();
        };
        let version = root
            .get("version")
            .and_then(Json::as_f64)
            .unwrap_or(1.0) as u32;
        let last_opened = root
            .get("last_opened")
            .and_then(Json::as_str)
            .map(str::to_string);
        let mut projects = Vec::new();
        if let Some(arr) = root.get("projects").and_then(Json::as_arr) {
            for item in arr {
                if let Some(rec) = ProjectRecord::from_json(item) {
                    projects.push(rec);
                }
            }
        }
        ProjectStore {
            version,
            last_opened,
            projects,
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建用户目录失败：{e}"))?;
        }
        let arr: Vec<Json> = self.projects.iter().map(ProjectRecord::to_json).collect();
        let root = Json::Obj(vec![
            ("version".into(), Json::Num(self.version as f64)),
            (
                "last_opened".into(),
                self.last_opened
                    .clone()
                    .map(Json::Str)
                    .unwrap_or(Json::Null),
            ),
            ("projects".into(), Json::Arr(arr)),
        ]);
        std::fs::write(path, root.dump_pretty()).map_err(|e| format!("写入 projects.json 失败：{e}"))
    }

    /// 按路径 upsert；已存在时保留原 starred（新建记录的 starred 不覆盖既有收藏）。
    pub fn upsert(&mut self, rec: ProjectRecord) {
        if let Some(i) = self
            .projects
            .iter()
            .position(|p| p.path.eq_ignore_ascii_case(&rec.path))
        {
            let starred = self.projects[i].starred || rec.starred;
            let mut merged = rec;
            merged.starred = starred;
            self.projects[i] = merged;
        } else {
            self.projects.push(rec);
        }
    }

    pub fn remove_path(&mut self, path: &str) {
        self.projects
            .retain(|p| !p.path.eq_ignore_ascii_case(path));
        if self.last_opened.as_deref() == Some(path) {
            self.last_opened = None;
        }
    }

    pub fn touch_opened(&mut self, path: &str, now: u64) {
        if let Some(p) = self
            .projects
            .iter_mut()
            .find(|p| p.path.eq_ignore_ascii_case(path))
        {
            p.last_opened = now;
        }
        self.last_opened = Some(path.to_string());
    }

    pub fn find_by_path(&self, path: &str) -> Option<&ProjectRecord> {
        self.projects
            .iter()
            .find(|p| p.path.eq_ignore_ascii_case(path))
    }
}

/// 项目目录内 `project.json` 清单（创建项目时写入；打开已有项目时读取后端/模板）。
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectManifest {
    pub schema: String,
    pub name: String,
    pub path: String,
    pub template: String,
    pub backend: String,
    pub engine_version: String,
    pub created_at: u64,
    /// 新建 UI 节点时的默认 `pivot`（项目级口径）。
    ///
    /// 新项目写 `[0.5, 0.5]`（Unity RectTransform 口径）；旧 `project.json` 没有该字段时
    /// 读成 `[0.0, 1.0]`（左上），与旧 `.bscene` 的 `anchor`＝矩形左上角语义一致。
    /// **读取旧项目时不回写**，避免静默改动旧数据。
    pub ui_pivot: [f32; 2],
    /// 项目级默认天空（新场景/正式包缺省用；场景自己有 sky 行时以场景为准）。
    /// 旧 project.json 没有该字段 → 默认 procedural。
    pub skybox: crate::skybox::SkyboxSettings,
}

/// 新项目的 UI 默认 pivot（Unity 口径）。
pub const UI_PIVOT_NEW_PROJECT: [f32; 2] = [0.5, 0.5];
/// 旧项目（清单里没有 `ui_pivot`）的 UI 默认 pivot（左上角，兼容旧 `anchor` 语义）。
pub const UI_PIVOT_LEGACY: [f32; 2] = [0.0, 1.0];

/// 读 `project.json` 的 `ui_pivot`：数组 `[x,y]`、字符串 `"x,y"`、对象 `{"x":..,"y":..}` 都收；
/// 缺失/非法 → `UI_PIVOT_LEGACY`（旧项目保持左上，不改旧数据）。
fn parse_ui_pivot(v: Option<&Json>) -> [f32; 2] {
    let Some(v) = v else {
        return UI_PIVOT_LEGACY;
    };
    match v {
        Json::Arr(a) if a.len() >= 2 => match (a[0].as_f64(), a[1].as_f64()) {
            (Some(x), Some(y)) => [x as f32, y as f32],
            _ => UI_PIVOT_LEGACY,
        },
        Json::Str(s) => {
            let parts: Vec<&str> = s.split(',').map(str::trim).collect();
            if parts.len() == 2 {
                if let (Ok(x), Ok(y)) = (parts[0].parse::<f32>(), parts[1].parse::<f32>()) {
                    return [x, y];
                }
            }
            UI_PIVOT_LEGACY
        }
        Json::Obj(_) => {
            let x = v.get("x").and_then(Json::as_f64);
            let y = v.get("y").and_then(Json::as_f64);
            match (x, y) {
                (Some(x), Some(y)) => [x as f32, y as f32],
                _ => UI_PIVOT_LEGACY,
            }
        }
        _ => UI_PIVOT_LEGACY,
    }
}

/// 读 `project.json` 的 `sky`：可以是完整 `sky …` 行，也可以只是 `mode …` 尾巴；
/// 缺失/非法 → 默认 procedural（旧项目不回写，避免静默改旧数据）。
fn parse_manifest_sky(v: Option<&Json>) -> crate::skybox::SkyboxSettings {
    let Some(Json::Str(s)) = v else {
        return crate::skybox::SkyboxSettings::default();
    };
    let line = if s.trim_start().starts_with("sky ") {
        s.trim().to_string()
    } else {
        format!("sky {}", s.trim())
    };
    crate::skybox::SkyboxSettings::from_scene_line(&line)
        .ok()
        .and_then(|s| s.sanitized().ok())
        .unwrap_or_default()
}

impl ProjectManifest {
    /// 便捷读取：项目级默认天空（清单缺失/非法 = 默认 procedural）。
    pub fn skybox_of(dir: &Path) -> crate::skybox::SkyboxSettings {
        Self::load(dir)
            .map(|m| m.skybox)
            .unwrap_or_default()
    }
    /// 便捷读取：项目目录的 UI 默认 pivot（清单缺失 = 旧项目 = `[0,1]`）。
    ///
    /// 编辑器 Create UI、Project 面板拖放 UI 预制体、无头创建都应走这里，
    /// 保证同一项目里新建 UI 的默认轴心一致。
    pub fn ui_pivot_of(dir: &Path) -> [f32; 2] {
        Self::load(dir)
            .map(|m| m.ui_pivot)
            .unwrap_or(UI_PIVOT_LEGACY)
    }
    pub fn new(name: String, path: String, template: String, backend: String, now: u64) -> Self {
        ProjectManifest {
            schema: "becf.project/v1".into(),
            name,
            path,
            template,
            backend,
            engine_version: VERSION.to_string(),
            created_at: now,
            ui_pivot: UI_PIVOT_NEW_PROJECT,
            skybox: crate::skybox::SkyboxSettings::default(),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<PathBuf, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建项目目录失败：{e}"))?;
        let file = dir.join(PROJECT_MANIFEST_NAME);
        let root = Json::Obj(vec![
            ("schema".into(), Json::Str(self.schema.clone())),
            ("name".into(), Json::Str(self.name.clone())),
            ("path".into(), Json::Str(self.path.clone())),
            ("template".into(), Json::Str(self.template.clone())),
            ("backend".into(), Json::Str(self.backend.clone())),
            (
                "engine_version".into(),
                Json::Str(self.engine_version.clone()),
            ),
            ("created_at".into(), Json::Num(self.created_at as f64)),
            (
                "sky".into(),
                Json::Str(
                    self.skybox
                        .to_scene_line()
                        .trim_start_matches("sky ")
                        .to_string(),
                ),
            ),
            (
                "ui_pivot".into(),
                Json::Arr(vec![
                    Json::Num(self.ui_pivot[0] as f64),
                    Json::Num(self.ui_pivot[1] as f64),
                ]),
            ),
        ]);
        std::fs::write(&file, root.dump_pretty())
            .map_err(|e| format!("写入 {} 失败：{e}", file.display()))?;
        Ok(file)
    }

    pub fn load(dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(PROJECT_MANIFEST_NAME)).ok()?;
        let root = becf_json::parse(&text).ok()?;
        Some(ProjectManifest {
            schema: root
                .get("schema")
                .and_then(Json::as_str)
                .unwrap_or("becf.project/v1")
                .to_string(),
            name: root.get("name").and_then(Json::as_str)?.to_string(),
            path: root
                .get("path")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string(),
            template: root
                .get("template")
                .and_then(Json::as_str)
                .unwrap_or("empty")
                .to_string(),
            backend: root
                .get("backend")
                .and_then(Json::as_str)
                .unwrap_or("gl")
                .to_string(),
            engine_version: root
                .get("engine_version")
                .and_then(Json::as_str)
                .unwrap_or(VERSION)
                .to_string(),
            created_at: root.get("created_at").and_then(Json::as_f64).unwrap_or(0.0) as u64,
            ui_pivot: parse_ui_pivot(root.get("ui_pivot")),
            skybox: parse_manifest_sky(root.get("sky")),
        })
    }

    /// 新建 UI 节点应使用的默认 pivot（编辑器 Create UI / 拖放 UI 预制体 / 无头创建同源）。
    pub fn ui_pivot(&self) -> [f32; 2] {
        self.ui_pivot
    }

    /// 新项目骨架：`project.json` 补主场景、写 `build.json` 构建模板清单、
    /// `scripts/` 与 `scenes/main.bscene`。
    ///
    /// 场景内容按模板走 [`crate::scaffold::default_world_for`]：
    /// 3D = 主相机 + 平行光 + **无太阳**的程序化天空；2D = 正交主相机 + Sprite +
    /// 中性纯色背景（不建平行光）。
    pub fn scaffold(dir: &Path, name: &str, template: &str, backend: &str) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建项目目录失败：{e}"))?;
        std::fs::create_dir_all(dir.join("scripts"))
            .map_err(|e| format!("创建 scripts 目录失败：{e}"))?;
        std::fs::create_dir_all(dir.join("scenes"))
            .map_err(|e| format!("创建 scenes 目录失败：{e}"))?;

        // 默认场景用引擎自带格式，任何宿主都能打开，无头工具也能直接建/改。
        // 模板口径与 `becf.exe --new-project` 完全一致（同一实现 `scaffold::default_world_for`）：
        // 3D = 主相机 + 平行光 + 无太阳天空；2D = 正交主相机 + Sprite + 中性纯色背景、无太阳。
        let scene = dir.join("scenes").join("main.bscene");
        if !scene.exists() {
            new_default_scene(&scene, template)?;
        }

        // project.json 由调用方先写；这里补 main_scene（已存在则不覆盖）。
        let pj = dir.join("project.json");
        if let Ok(text) = std::fs::read_to_string(&pj) {
            if let Ok(Json::Obj(mut entries)) = becf_json::parse(&text) {
                if !entries.iter().any(|(k, _)| k == "main_scene") {
                    entries.push(("main_scene".into(), Json::Str("scenes/main.bscene".into())));
                    let _ = std::fs::write(&pj, Json::Obj(entries).dump_pretty());
                }
            }
        }

        let build = dir.join("build.json");
        if !build.exists() {
            let root = Json::Obj(vec![
                ("schema".into(), Json::Str("becf.build/v1".into())),
                ("name".into(), Json::Str(name.to_string())),
                ("game".into(), Json::Str(template.to_string())),
                ("backend".into(), Json::Str(backend.to_string())),
                ("profile".into(), Json::Str("full".into())),
                (
                    "dlls".into(),
                    Json::Arr(vec![
                        Json::Str("mainstream.dll".into()),
                        Json::Str("Secondaryflow.dll".into()),
                        Json::Str("modelflowpoint.dll".into()),
                        Json::Str("renderflow.dll".into()),
                    ]),
                ),
                (
                    "assets".into(),
                    Json::Arr(vec![
                        Json::Str("scenes".into()),
                        Json::Str("scripts".into()),
                    ]),
                ),
                ("out".into(), Json::Str("dist".into())),
                (
                    "csharp".into(),
                    Json::Obj(vec![("mode".into(), Json::Str("il".into()))]),
                ),
                (
                    "becf".into(),
                    Json::Obj(vec![("mode".into(), Json::Str("bytecode".into()))]),
                ),
            ]);
            std::fs::write(&build, root.dump_pretty())
                .map_err(|e| format!("写入 build.json 失败：{e}"))?;
        }
        Ok(())
    }
}

/// 新建项目的默认场景：直接复用脚手架（`scaffold::default_world_for`）。
///
/// 之前这里自己内联建「主相机 + 平行光」，和 `--new-project` 各写一套；2D 模板
/// 也会拿到 3D 天空盒 + 太阳。现在两者同源：
/// * 3D：主相机 + 平行光，天空无太阳；
/// * 2D：正交主相机 + Sprite 玩家，中性纯色背景、不建平行光。
fn new_default_scene(path: &Path, template: &str) -> Result<(), String> {
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "main".to_string());
    let world = crate::scaffold::default_world_for(template, &name);
    crate::scene_io::save_world_to_path(&world, path)
}

/// 宿主每帧从 [`Hub::frame`] 取得的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubOutcome {
    /// 继续停留在项目中心。
    Continue,
    /// 用户请求退出应用（窗口关闭按钮由宿主处理；这里仅在显式“退出”动作时返回）。
    Exit,
    /// 打开某个项目；宿主应据此进入编辑器/游戏，并使用指定渲染后端。
    OpenProject {
        path: PathBuf,
        backend: String,
    },
}

/// 打包形态：开发包（带编辑器/项目中心/开发目录）或正式运行时包（纯运行、严格清单）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackMode {
    /// 开发包：允许项目资源，含编辑器与 Hub。
    Dev,
    /// 正式运行时包：只含运行所需文件，不暴露编辑器与项目中心。
    Release,
}

impl PackMode {
    pub fn label(self) -> &'static str {
        match self {
            PackMode::Dev => "开发包（含编辑器/项目中心）",
            PackMode::Release => "正式版：仅运行时",
        }
    }
}

/// 打包对话框里可选的类型。引擎仓库只打包当前项目，不内置任何游戏模板。
#[derive(Clone, Debug)]
pub struct PackGameOption {
    pub id: &'static str,
    pub label: &'static str,
    pub release_ok: bool,
    /// 无法出正式版时的悬停原因（release_ok=false 时必有）。
    pub release_reason: Option<&'static str>,
}

/// 正式版当前可出包的类型：只有按项目打包。
pub fn pack_game_options() -> Vec<PackGameOption> {
    vec![PackGameOption {
        id: "project",
        label: "当前项目",
        release_ok: true,
        release_reason: None,
    }]
}

/// 一次打包动作的纯描述（测试可断言命令行，不真正启动 cargo）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackRequest {
    pub mode: PackMode,
    pub game_id: String,
    pub target_dir: PathBuf,
    pub backend: String,
    /// `il` / `native`（开发包恒 il）。
    pub csharp_mode: String,
    /// BECF 脚本编译方式：`bytecode` / `native`（开发包恒 bytecode）。
    pub becf_mode: String,
    /// 脚本绝对路径（repo/tools/<script>）。
    pub script: PathBuf,
    /// 传给脚本的参数。
    pub args: Vec<String>,
    /// 被打包的项目根（`run_pack` 的输入；`None` = 没有可打包项目）。
    pub project_root: Option<PathBuf>,
}

/// 后台打包线程 → UI 线程的消息单。
///
/// 2026-12-13：打包不再 `spawn pwsh` 后只弹 toast —— 后台线程跑 [`crate::pack::run_pack`]，
/// 它通过 [`crate::pack::PackSink`] 把每个阶段与每一行 stdout/stderr 送到这里，
/// UI 每帧 [`Hub::poll_pack`] 收消息刷新进度窗/日志面板。
enum PackMsg {
    Stage {
        index: usize,
        total: usize,
        label: String,
    },
    Log {
        line: String,
        is_err: bool,
    },
    Done(Result<PackDone, String>),
}

/// 打包成功的摘要（成功时在同一窗口底部显示包路径 / 文件数 / 体积）。
struct PackDone {
    out_dir: PathBuf,
    cs_files: usize,
    cs_diags: usize,
    /// 产物文件数与总字节（后台线程里统计，不卡 UI）。
    files: usize,
    bytes: u64,
    /// 300 帧冒烟摘要（脚本 run_smoke；旧脚本缺字段时为 None）。
    smoke: Option<crate::pack::PackSmoke>,
    /// MINIMAL_EXPOSURE 命中数（脚本 minimal_exposure.hit_count）。
    me_hits: Option<u64>,
    /// BECF 脚本编译方式与 native→字节码回退摘要。
    becf: Option<crate::pack::PackBecfMode>,
}

impl PackDone {
    fn from_report(r: crate::pack::PackReport) -> Self {
        let out = r.out_dir.clone().unwrap_or_else(|| r.project_root.clone());
        let (files, bytes) = dir_stats(&out);
        PackDone {
            out_dir: out,
            cs_files: r.cs.files,
            cs_diags: r.cs.diags.len(),
            files,
            bytes,
            smoke: r.smoke,
            me_hits: r.minimal_exposure_hits,
            becf: Some(r.becf_mode),
        }
    }
}

/// 正在跑的打包任务：消息接收端 + 粗阶段（pack.rs 的 stage）+ UI 五阶段。
struct PackJob {
    rx: Receiver<PackMsg>,
    started: Instant,
    mode: PackMode,
    out_dir: PathBuf,
    /// pack.rs 的粗阶段（1..=STAGE_TOTAL）。
    stage: usize,
    total: usize,
    stage_label: String,
    /// UI 五阶段：1 C# 预检 / 2 编译正式版 / 3 装配产物 / 4 清理 / 校验 / 5 完成。
    ui_stage: usize,
    /// 当前阶段开始时间（不确定态动画 + 已用时长用）。
    stage_started: Instant,
}

/// 明细日志保留的最大行数（`pack.rs` 只有粗阶段，长编译能刷几千行）。
const PACK_LOG_KEEP: usize = 400;
/// 失败对话框里带的日志尾部行数（完整日志另有文件）。
const PACK_LOG_TAIL: usize = 40;
/// 结果对话框明细区的行高（FS_XS 10px + 行距）。
const PACK_LINE_H: f32 = 15.0;
/// 明细日志面板的行高。
const PACK_LOG_LINE_H: f32 = 13.0;

/// UI 五阶段（`pack.rs` 只发 3 个真阶段，后两个由日志/终态推导，见文档 §3）。
const PACK_UI_STAGES: [&str; 5] = [
    "C# 预检查",
    "编译正式版",
    "装配产物",
    "清理/校验",
    "完成",
];

/// 明细日志的一行：`[时间] [阶段] 原文`。
#[derive(Clone, Debug)]
struct PackLogLine {
    /// 相对任务开始的 `mm:ss`。
    ts: String,
    /// 阶段前缀（`2/5 编译正式版`）。
    stage: String,
    is_err: bool,
    text: String,
}

/// 只读、可滚动、跟随末尾、只留最后 N 行的明细日志。
#[derive(Default)]
struct PackLog {
    lines: std::collections::VecDeque<PackLogLine>,
    /// 因超出上限被淘汰的行数（完整内容在日志文件里）。
    dropped: usize,
    /// 距离末尾的行数：0 = 自动跟随末尾。
    from_bottom: usize,
}

impl PackLog {
    fn clear(&mut self) {
        self.lines.clear();
        self.dropped = 0;
        self.from_bottom = 0;
    }

    fn push(&mut self, line: PackLogLine) {
        if self.lines.len() >= PACK_LOG_KEEP {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(line);
    }

    /// 滚轮：`up=true` 往历史翻；翻到最底自动恢复“跟随末尾”。
    fn scroll(&mut self, up: bool, visible: usize) {
        let max = self.lines.len().saturating_sub(visible);
        if up {
            self.from_bottom = (self.from_bottom + 3).min(max);
        } else {
            self.from_bottom = self.from_bottom.saturating_sub(3);
        }
    }

    fn tail(&self, n: usize) -> Vec<String> {
        let skip = self.lines.len().saturating_sub(n);
        self.lines
            .iter()
            .skip(skip)
            .map(|l| {
                format!(
                    "[{}] [{}] {}{}",
                    l.ts,
                    l.stage,
                    if l.is_err { "[err] " } else { "" },
                    l.text
                )
            })
            .collect()
    }
}

/// 结果对话框列表里一行文字的语气。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackLineKind {
    /// 小节标题。
    Header,
    /// 普通信息。
    Text,
    /// 错误 / C# 诊断。
    Err,
}

/// 结果对话框列表里的一行。
#[derive(Clone, Debug)]
pub struct PackLine {
    pub kind: PackLineKind,
    pub text: String,
}

/// 失败对话框（成功不再弹窗，摘要直接显示在打包窗口里）。
///
/// 失败时 `detail` 里必有 C# 诊断原文（`文件:行:列: error CSxxxx: 说明`），
/// 不再只弹 toast —— 用户能直接看到是哪个文件的哪一行哪一列出错。
#[derive(Clone, Debug, Default)]
pub struct PackResult {
    pub ok: bool,
    pub headline: String,
    /// 顶部关键信息（失败原因 / 形态 / 目标 / 耗时）。
    pub info: Vec<String>,
    /// 可滚动明细：小节标题 + C# 诊断 + 日志尾部。
    pub detail: Vec<PackLine>,
    pub out_dir: Option<PathBuf>,
    pub log_file: Option<PathBuf>,
    pub scroll: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    None,
    Search,
    Name,
    Location,
    OpenPath,
}

#[derive(Clone, Debug)]
struct CreateDraft {
    name: String,
    location: String,
    template: usize,
    backend: usize,
    /// 用户是否手动改过位置；未改时随名称自动联动。
    loc_touched: bool,
    error: Option<String>,
}

impl Default for CreateDraft {
    fn default() -> Self {
        CreateDraft {
            name: String::new(),
            location: String::new(),
            template: 0,
            backend: 0,
            loc_touched: false,
            error: None,
        }
    }
}

/// 单行项目的可点区域（布局纯数据，供点击序列测试断言）。
#[derive(Clone, Debug, Default)]
pub struct RowLayout {
    /// 对应 `Hub::filtered` 的下标。
    pub filtered: usize,
    pub row: Rect,
    pub star: Rect,
    pub name: Rect,
    pub path: Rect,
    pub cloud: Rect,
    pub modified: Rect,
    pub version: Rect,
    pub menu: Rect,
    /// 路径缺失时的“重新定位”按钮。
    pub relocate: Option<Rect>,
    /// 路径缺失时的“从列表移除”按钮。
    pub remove: Option<Rect>,
}

/// 新建项目对话框布局。
#[derive(Clone, Debug, Default)]
pub struct CreateModalLayout {
    pub panel: Rect,
    pub name: Rect,
    pub location: Rect,
    pub reset_location: Rect,
    pub template_bar: Rect,
    pub backend_bar: Rect,
    pub template_cells: Vec<Rect>,
    pub backend_cells: Vec<Rect>,
    pub create: Rect,
    pub cancel: Rect,
    pub error: Option<Rect>,
}

/// “打开本地文件夹 / 重新定位”对话框布局。
#[derive(Clone, Debug, Default)]
pub struct OpenModalLayout {
    pub panel: Rect,
    pub path: Rect,
    pub open: Rect,
    pub cancel: Rect,
    pub error: Option<Rect>,
}

/// 打包窗口布局（配置 / 运行 / 成功三态共用同一个面板）。
#[derive(Clone, Debug, Default)]
pub struct PackModalLayout {
    pub panel: Rect,
    pub mode_dev: Rect,
    pub mode_release: Rect,
    /// (游戏/模板 id, 单元格矩形)；不可发布的模板仍有矩形，用于悬停原因。
    pub game_cells: Vec<(String, Rect)>,
    /// 开发包后端选择（gl/vk）；正式版不渲染可点后端。
    pub backend_cells: Vec<(String, Rect)>,
    /// C# 编译方式：IL（默认）/ 机器码（NativeAOT，实验）。
    pub csharp_il: Rect,
    pub csharp_native: Rect,
    /// BECF 脚本编译方式：字节码（默认）/ Cranelift AOT（实验，未接入会回退）。
    pub becf_bytecode: Rect,
    pub becf_native: Rect,
    /// 导出目录只读回显框（只能由原生选目录写入）。
    pub dir: Rect,
    /// 「选择文件夹…」原生选目录按钮。
    pub browse: Rect,
    /// 「导出」主按钮（= 开始打包）。
    pub start: Rect,
    /// 「关闭」按钮（运行中关窗不杀任务）。
    pub cancel: Rect,
    /// 阶段文字行（`阶段 2/5 编译正式版`）。
    pub stage: Rect,
    /// 进度条（按阶段推进；编译中为不确定态）。
    pub bar: Rect,
    /// 明细日志面板（只读、可滚动、跟随末尾）。
    pub log: Rect,
    /// 底部状态/摘要行（成功显示包路径·文件数·体积）。
    pub footer: Rect,
    pub open_dir: Rect,
    pub run: Rect,
    pub error: Option<Rect>,
}

/// 失败对话框布局。
#[derive(Clone, Debug, Default)]
pub struct PackResultLayout {
    pub panel: Rect,
    /// 可滚动明细区（C# 诊断 + 日志尾部）。
    pub list: Rect,
    pub open_dir: Rect,
    pub log_btn: Rect,
    pub close: Rect,
}

/// 一帧的完整布局（渲染与点击共用，避免“画的位置”和“点的位置”漂移）。
#[derive(Clone, Debug, Default)]
pub struct HubLayout {
    pub w: f32,
    pub h: f32,
    pub x: f32,
    pub cw: f32,
    pub title: Rect,
    pub open_btn: Rect,
    pub new_btn: Rect,
    pub pack_btn: Rect,
    pub search: Rect,
    pub col_y: f32,
    pub list_top: f32,
    pub list_h: f32,
    pub rows: Vec<RowLayout>,
    pub open_drop: Option<Rect>,
    pub open_item_rects: Vec<Rect>,
    pub row_drop: Option<Rect>,
    /// (动作 id, 矩形)；动作：open / reveal / relocate / remove。
    pub row_item_rects: Vec<(String, Rect)>,
    pub create: Option<CreateModalLayout>,
    pub open_modal: Option<OpenModalLayout>,
    /// 打包窗口（配置 / 运行 / 成功三态同一个面板）。
    pub pack: Option<PackModalLayout>,
    /// 失败对话框。
    pub pack_result: Option<PackResultLayout>,
}

/// 项目中心状态机。宿主在 app 主循环里持有一个实例并逐帧驱动。
pub struct Hub {
    user_dir: PathBuf,
    projects_root: PathBuf,
    engine_version: String,
    store: ProjectStore,
    search: String,
    field: Field,
    open_drop: bool,
    /// 当前展开行菜单的 filtered 下标。
    row_menu: Option<usize>,
    create_open: bool,
    /// 上次新建时选的模板下标（下次打开弹窗默认选中它；只是记忆，不预设维度）。
    last_template: usize,
    draft: CreateDraft,
    open_path_open: bool,
    open_path: String,
    /// 重新定位模式下，目标记录在 `store.projects` 的下标。
    relocate_target: Option<usize>,
    toast: Option<(String, bool)>,
    toast_ttl: u32,
    scroll: f32,
    filtered: Vec<usize>,
    layout: HubLayout,
    pending: Option<HubOutcome>,
    now_secs: u64,
    /// 宿主可强制默认后端（如 CLI `--backend`）；新建对话框默认选中它。
    default_backend: String,
    // ---- 打包对话框 ----
    pack_open: bool,
    pack_mode: PackMode,
    pack_game: String,
    pack_dir: String,
    pack_backend: String,
    /// C# 编译方式：`il`（默认）/ `native`（实验）。开发包固定 IL。
    pack_csharp_mode: String,
    /// BECF 脚本编译方式：`bytecode`（默认）/ `native`（Cranelift AOT 实验）。开发包固定字节码。
    pack_becf_mode: String,
    pack_error: Option<String>,
    /// 测试缝：true 时“导出”只记录 PackRequest，不真正 spawn 线程。
    pack_dry_run: bool,
    last_pack: Option<PackRequest>,
    /// 正在后台跑的打包任务（`run_pack`），每帧 `poll_pack` 收进度。
    pack_job: Option<PackJob>,
    /// 明细日志（只读面板；线程消息在这里累积）。
    pack_log: PackLog,
    /// 成功摘要（窗口底部显示包路径 / 文件数 / 体积）。
    pack_summary: Option<PackDone>,
    /// 失败对话框内容（C# 诊断 `文件:行:列 CSxxxx`）。
    pack_result: Option<PackResult>,
}

impl Hub {
    /// 使用默认路径（`<cwd|exe>/user` 与 `<cwd|exe>/projects`，支持环境变量覆盖）。
    pub fn with_default_paths() -> Self {
        Self::new(default_user_dir(), default_projects_root())
    }

    pub fn new(user_dir: PathBuf, projects_root: PathBuf) -> Self {
        let store_path = user_dir.join(PROJECTS_STORE_NAME);
        let store = ProjectStore::load(&store_path);
        let now = now_unix_secs();
        Hub {
            user_dir,
            projects_root,
            engine_version: VERSION.to_string(),
            store,
            search: String::new(),
            field: Field::None,
            open_drop: false,
            row_menu: None,
            create_open: false,
            last_template: 1,
            draft: CreateDraft::default(),
            open_path_open: false,
            open_path: String::new(),
            relocate_target: None,
            toast: None,
            toast_ttl: 0,
            scroll: 0.0,
            filtered: Vec::new(),
            layout: HubLayout::default(),
            pending: None,
            now_secs: now,
            default_backend: "gl".to_string(),
            pack_open: false,
            pack_mode: PackMode::Release,
            pack_game: "project".to_string(),
            pack_dir: String::new(),
            pack_backend: "gl".to_string(),
            pack_csharp_mode: "il".to_string(),
            pack_becf_mode: "bytecode".to_string(),
            pack_error: None,
            pack_dry_run: false,
            last_pack: None,
            pack_job: None,
            pack_log: PackLog::default(),
            pack_summary: None,
            pack_result: None,
        }
    }

    /// 宿主设置新建对话框的默认后端（gl/vk/cpp/rust）。
    pub fn set_default_backend(&mut self, backend: impl Into<String>) {
        let b = backend.into();
        if BACKENDS.contains(&b.as_str()) {
            self.default_backend = b;
        }
    }

    pub fn project_count(&self) -> usize {
        self.store.projects.len()
    }

    pub fn visible_count(&self) -> usize {
        self.filtered.len()
    }

    pub fn search_text(&self) -> &str {
        &self.search
    }

    pub fn is_create_open(&self) -> bool {
        self.create_open
    }

    pub fn is_open_modal(&self) -> bool {
        self.open_path_open
    }

    /// 测试/宿主可注入时钟（相对时间显示用）。
    pub fn set_clock(&mut self, secs: u64) {
        self.now_secs = secs;
    }

    /// 取出待处理结果（一般直接用 [`Hub::frame`] 返回值即可）。
    pub fn take_outcome(&mut self) -> Option<HubOutcome> {
        self.pending.take()
    }

    // ---------- 打包对话框 ----------

    pub fn is_pack_open(&self) -> bool {
        self.pack_open
    }

    pub fn pack_mode(&self) -> PackMode {
        self.pack_mode
    }

    pub fn pack_game(&self) -> &str {
        &self.pack_game
    }

    pub fn pack_dir(&self) -> &str {
        &self.pack_dir
    }

    pub fn pack_backend(&self) -> &str {
        &self.pack_backend
    }

    pub fn pack_error(&self) -> Option<&str> {
        self.pack_error.as_deref()
    }

    /// 测试缝：true 时“开始打包”只记录请求，不真正 spawn 脚本。
    pub fn set_pack_dry_run(&mut self, dry: bool) {
        self.pack_dry_run = dry;
    }

    pub fn last_pack_request(&self) -> Option<&PackRequest> {
        self.last_pack.as_ref()
    }

    /// 是否已有打包任务在后台跑。
    pub fn pack_running(&self) -> bool {
        self.pack_job.is_some()
    }

    /// 当前进度：`(阶段, 总阶段, 阶段名)`；没有任务时 `None`。
    pub fn pack_stage(&self) -> Option<(usize, usize, &str)> {
        self.pack_job
            .as_ref()
            .map(|j| (j.stage, j.total, j.stage_label.as_str()))
    }

    /// UI 五阶段里的当前阶段（1..=5；没跑过为 0）。
    pub fn pack_ui_stage(&self) -> usize {
        if let Some(j) = self.pack_job.as_ref() {
            j.ui_stage
        } else if self.pack_summary.is_some() {
            PACK_UI_STAGES.len()
        } else {
            0
        }
    }

    /// 成功摘要（包路径 / 文件数 / 体积）；未成功时 `None`。
    pub fn pack_summary(&self) -> Option<(String, usize, u64)> {
        self.pack_summary
            .as_ref()
            .map(|d| (d.out_dir.to_string_lossy().into_owned(), d.files, d.bytes))
    }

    /// 明细日志快照（测试断言 stderr 标红/行数上限/自动跟随）。
    pub fn pack_log_lines(&self) -> Vec<(bool, String)> {
        self.pack_log
            .lines
            .iter()
            .map(|l| (l.is_err, format!("[{}] [{}] {}", l.ts, l.stage, l.text)))
            .collect()
    }

    /// 失败对话框是否打开。
    pub fn pack_result_open(&self) -> bool {
        self.pack_result.is_some()
    }

    /// 只读查看失败内容（测试断言 C# 诊断是否真的写进对话框）。
    pub fn pack_result(&self) -> Option<&PackResult> {
        self.pack_result.as_ref()
    }

    /// 关闭失败对话框。
    pub fn close_pack_result(&mut self) {
        self.pack_result = None;
    }

    /// 收起打包窗口（运行中收起不杀任务；完成时会自动再弹出来）。
    pub fn hide_pack(&mut self) {
        if self.pack_job.is_some() {
            self.pack_open = false;
            self.show_toast("打包在后台继续，完成后窗口会自动弹出", false);
        } else {
            self.close_pack();
        }
    }

    /// Enter 是否被独占层吃掉（失败对话框打开、或正在跑打包时不再触发「导出」）。
    fn any_modal_blocking_enter(&self) -> bool {
        self.pack_result.is_some() || self.pack_job.is_some()
    }

    /// 明细日志面板能同时显示多少行（按布局里的面板高度算）。
    fn pack_log_visible_lines(&self) -> usize {
        let h = self
            .layout
            .pack
            .as_ref()
            .map(|l| l.log.h)
            .unwrap_or(240.0);
        ((h - 12.0) / PACK_LOG_LINE_H).floor().max(1.0) as usize
    }

    /// 结果对话框明细滚动（wheel：正值向上）。
    fn scroll_pack_result(&mut self, wheel: f32) {
        let lines = self
            .pack_result
            .as_ref()
            .map(|r| r.detail.len())
            .unwrap_or(0);
        let visible = self.pack_result_visible_lines().max(1);
        let max = (lines as f32 - visible as f32).max(0.0);
        if let Some(r) = self.pack_result.as_mut() {
            r.scroll = (r.scroll - wheel * 3.0).clamp(0.0, max);
        }
    }

    /// 结果对话框明细区能同时显示多少行（按布局里的列表高度算）。
    fn pack_result_visible_lines(&self) -> usize {
        let h = self
            .layout
            .pack_result
            .as_ref()
            .map(|l| l.list.h)
            .unwrap_or(240.0);
        ((h - 12.0) / PACK_LINE_H).floor().max(1.0) as usize
    }

    /// 产物 exe 的候选路径（`build.json` 的 name → 项目目录名 → becf.exe）。
    fn pack_exe_path(&self, out_dir: &Path) -> Option<PathBuf> {
        let mut cands: Vec<PathBuf> = Vec::new();
        if let Some(proj) = self.latest_project_path() {
            let proj_path = PathBuf::from(&proj);
            let leaf = proj_path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let bj = std::fs::read_to_string(proj_path.join("build.json"))
                .ok()
                .and_then(|t| becf_json::parse(&t).ok());
            let name = bj
                .as_ref()
                .and_then(|j| j.get("name").and_then(Json::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(leaf.as_str())
                .to_string();
            if !name.is_empty() {
                cands.push(out_dir.join(format!("{name}.exe")));
            }
            if !leaf.is_empty() && leaf != name {
                cands.push(out_dir.join(format!("{leaf}.exe")));
            }
        }
        cands.push(out_dir.join("becf.exe"));
        cands.into_iter().find(|p| p.is_file())
    }

    /// 打开打包窗口。引擎仓库只有“当前项目”一种打包对象。
    pub fn open_pack(&mut self, _template_hint: Option<&str>) {
        self.pack_open = true;
        self.pack_error = None;
        self.field = Field::None;
        self.pack_game = "project".to_string();
        // 正式版打开时用 build.json 的 becf.mode 初始化（开发包固定字节码）。
        self.sync_pack_becf_from_build();
        if self.pack_dir.is_empty() {
            self.pack_dir = default_pack_dir(self.pack_mode);
        }
        // 从项目行带入的模板若在当前形态下不可发布，立即在错误行说明（同时单元格置灰）。
        if self.pack_mode == PackMode::Release {
            self.pack_error = pack_game_options()
                .into_iter()
                .find(|o| o.id == self.pack_game)
                .and_then(|o| {
                    if o.release_ok {
                        None
                    } else {
                        o.release_reason.map(str::to_string)
                    }
                });
        }
    }

    pub fn close_pack(&mut self) {
        self.pack_open = false;
        self.pack_error = None;
        self.field = Field::None;
        // 没有任务在跑时关窗 = 结束这一轮：清掉上一轮摘要与日志，下次打开是干净的配置页。
        if self.pack_job.is_none() {
            self.pack_summary = None;
            self.pack_log.clear();
        }
    }

    pub fn set_pack_mode(&mut self, mode: PackMode) {
        if self.pack_mode == mode {
            return;
        }
        self.pack_mode = mode;
        self.pack_error = None;
        // 切换形态时把目标目录换成该形态的默认值（用户已手改则保留）。
        if self.pack_dir.is_empty() || self.pack_dir == default_pack_dir(PackMode::Dev)
            || self.pack_dir == default_pack_dir(PackMode::Release)
        {
            self.pack_dir = default_pack_dir(mode);
        }
        // 正式版只支持 gl；切到正式版时强制 gl。
        if mode == PackMode::Release {
            self.pack_backend = "gl".to_string();
        } else {
            // 开发包固定 IL（编辑器/热重载）。
            self.pack_csharp_mode = "il".to_string();
            // BECF 开发包固定字节码（Cranelift AOT 无热重载/动态加载）。
            self.pack_becf_mode = "bytecode".to_string();
        }
    }

    pub fn set_pack_backend(&mut self, backend: &str) {
        if self.pack_mode == PackMode::Release {
            // 正式脚本当前固定 gl，其它后端不提供（UI 也不渲染为可点）。
            return;
        }
        if matches!(backend, "gl" | "vk") {
            self.pack_backend = backend.to_string();
        }
    }

    /// C# 编译方式：正式版可选 IL/native；开发包固定 IL。
    pub fn pack_csharp_mode(&self) -> &str {
        &self.pack_csharp_mode
    }

    pub fn set_pack_csharp_mode(&mut self, mode: &str) {
        if self.pack_mode == PackMode::Dev {
            self.pack_csharp_mode = "il".to_string();
            return;
        }
        if matches!(mode, "il" | "native") {
            self.pack_csharp_mode = mode.to_string();
            self.pack_error = None;
        }
    }

    /// BECF 脚本编译方式：正式版可选 bytecode/native；开发包固定字节码。
    pub fn pack_becf_mode(&self) -> &str {
        &self.pack_becf_mode
    }

    pub fn set_pack_becf_mode(&mut self, mode: &str) {
        if self.pack_mode == PackMode::Dev {
            self.pack_becf_mode = "bytecode".to_string();
            return;
        }
        if matches!(mode, "bytecode" | "native") {
            self.pack_becf_mode = mode.to_string();
            self.pack_error = None;
        }
    }

    /// 打开打包窗时，从当前项目 `build.json` 的 `becf.mode` 同步正式版默认选项。
    /// 开发包恒字节码；读不到/非法值都保持字节码（非法值在真正打包时由 pack.rs 明确报错）。
    fn sync_pack_becf_from_build(&mut self) {
        if self.pack_mode == PackMode::Dev {
            self.pack_becf_mode = "bytecode".to_string();
            return;
        }
        let Some(proj) = self.latest_project_path() else {
            return;
        };
        let build_path = std::path::Path::new(&proj).join("build.json");
        let Ok(text) = std::fs::read_to_string(build_path) else {
            return;
        };
        let Ok(j) = becf_json::parse(&text) else {
            return;
        };
        let raw = j
            .get("becf")
            .and_then(|b| {
                b.as_str()
                    .map(str::to_string)
                    .or_else(|| b.get("mode").and_then(|m| m.as_str()).map(str::to_string))
            })
            .unwrap_or_default();
        if let Some(m) = crate::pack::BecfMode::parse(&raw) {
            self.pack_becf_mode = m.as_str().to_string();
        }
    }

    /// 选择游戏/模板。不可发布的选项不切换选中，只写错误原因（悬停也会显示）。
    pub fn select_pack_game(&mut self, id: &str) {
        let Some(opt) = pack_game_options().into_iter().find(|o| o.id == id) else {
            return;
        };
        if self.pack_mode == PackMode::Release && !opt.release_ok {
            self.pack_error = opt.release_reason.map(str::to_string);
            return;
        }
        self.pack_game = id.to_string();
        self.pack_error = None;
    }

    pub fn set_pack_dir(&mut self, dir: String) {
        self.pack_dir = dir;
    }

    /// 弹出原生「选择文件夹」对话框，选中后写回目标目录字段（文本框只做只读回显）。
    ///
    /// * 用户取消：不改字段，保留原目录并提示一句（不阻塞打包）。
    /// * 选了空路径 / 拿不到路径：同样保留原目录，错误行说明，绝不把空值写进字段。
    ///
    /// 这是「浏览…」按钮、点击目录输入框、以及点「打包」自动弹一次的同一入口。
    pub fn browse_pack_dir(&mut self) -> Option<String> {
        // 测试缝/无头：dry-run 下不弹原生对话框（否则 cargo test 会卡在窗口上）。
        if self.pack_dry_run {
            return None;
        }
        let initial = if self.pack_dir.trim().is_empty() {
            default_pack_dir(self.pack_mode)
        } else {
            self.pack_dir.clone()
        };
        let picked = match crate::folder_picker::pick_folder("选择打包导出文件夹", &initial) {
            Some(p) => p,
            None => {
                // 取消：字段不动，只给一句提示（用户可能只是关掉对话框）。
                self.show_toast("已取消选择，保留当前导出目录", false);
                return None;
            }
        };
        let dir = crate::folder_picker::normalize_dir(&picked);
        if dir.trim().is_empty() {
            let msg = "选择的目录为空，已保留原导出目录".to_string();
            self.pack_error = Some(msg.clone());
            self.show_toast(&msg, true);
            return None;
        }
        self.pack_dir = dir.clone();
        self.pack_error = None;
        Some(dir)
    }

    /// 最近打开、且目录里仍有 `project.json` 的项目路径（打包面板「当前项目」用）。
    fn latest_project_path(&self) -> Option<String> {
        self.store
            .projects
            .iter()
            .filter(|p| Path::new(&p.path).join(PROJECT_MANIFEST_NAME).is_file())
            .max_by_key(|p| p.last_opened)
            .map(|p| p.path.clone())
    }

    /// 构造一次打包请求（不启动进程）。
    pub fn build_pack_request(&self) -> Result<PackRequest, String> {
        let dir = self.pack_dir.trim().to_string();
        if dir.is_empty() {
            return Err("请先点「浏览…」选择导出文件夹（目标目录不能为空）".into());
        }
        if is_on_c_drive(&dir) {
            return Err("打包目标禁止放在 C 盘，请选择 E 盘或其他数据盘".into());
        }
        // 只支持按项目打包：产物名/游戏 id/输出目录来自项目 build.json。
        let proj = self
            .latest_project_path()
            .ok_or_else(|| "还没有打开过项目：先新建或打开一个项目再打包".to_string())?;
        let root = repo_root().ok_or_else(|| {
            "未找到仓库根（tools 目录）；正式安装目录不含打包脚本，请在开发仓库内运行".to_string()
        })?;
        let script = root.join("tools").join("pack-project.ps1");
        if !script.is_file() {
            return Err(format!("打包脚本不存在：{}", script.display()));
        }
        let mut args = vec![
            "-NoProfile".to_string(),
            script.to_string_lossy().into_owned(),
            "-File".to_string(),
            "-Project".to_string(),
            proj.clone(),
            "-OutDir".to_string(),
            dir.clone(),
            "-Backend".to_string(),
            self.pack_backend.clone(),
            "-CSharpMode".to_string(),
            if self.pack_mode == PackMode::Dev {
                "il".to_string()
            } else {
                self.pack_csharp_mode.clone()
            },
        ];
        if self.pack_mode == PackMode::Dev {
            args.push("-FullBuild".to_string());
        }
        Ok(PackRequest {
            mode: self.pack_mode,
            game_id: "project".to_string(),
            target_dir: PathBuf::from(dir),
            backend: self.pack_backend.clone(),
            csharp_mode: if self.pack_mode == PackMode::Dev {
                "il".to_string()
            } else {
                self.pack_csharp_mode.clone()
            },
            becf_mode: if self.pack_mode == PackMode::Dev {
                "bytecode".to_string()
            } else {
                self.pack_becf_mode.clone()
            },
            script,
            args,
            project_root: Some(PathBuf::from(proj)),
        })
    }

    /// 点“导出”：校验后在**后台线程**跑 [`crate::pack::run_pack`]，`PackSink` 把阶段与
    /// stdout/stderr 逐行推进同一窗口的进度区 + 明细日志，结束就地显示成功摘要或弹失败对话框。
    pub fn start_pack(&mut self) -> Result<PackRequest, String> {
        if self.pack_job.is_some() {
            let msg = "已有打包任务在后台运行，请等它完成".to_string();
            self.pack_error = Some(msg.clone());
            self.show_toast(&msg, true);
            self.pack_open = true;
            return Err(msg);
        }
        let req = match self.build_pack_request() {
            Ok(r) => r,
            Err(e) => {
                // 校验失败必须落到窗口错误行 + toast，不能静默吞掉。
                self.pack_error = Some(e.clone());
                self.show_toast(&e, true);
                return Err(e);
            }
        };
        self.pack_error = None;
        self.last_pack = Some(req.clone());
        if self.pack_dry_run {
            return Ok(req);
        }

        let Some(project_root) = req.project_root.clone() else {
            let msg = "没有可打包的项目根".to_string();
            self.pack_error = Some(msg.clone());
            self.show_toast(&msg, true);
            return Err(msg);
        };
        let opts = crate::pack::PackOptions {
            project_root,
            out_dir: Some(req.target_dir.clone()),
            profile: match req.mode {
                PackMode::Dev => crate::pack::PackProfile::Full,
                PackMode::Release => crate::pack::PackProfile::Release,
            },
            backend: req.backend.clone(),
            game: None,
            skip_build: false,
            no_strip: false,
            target_dir: None,
            script: Some(req.script.clone()),
            csharp_mode: crate::pack::CSharpMode::parse(&req.csharp_mode)
                .unwrap_or(crate::pack::CSharpMode::Il),
            becf_mode: Some(
                crate::pack::BecfMode::parse(&req.becf_mode)
                    .unwrap_or(crate::pack::BecfMode::Bytecode),
            ),
        };

        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("becf-pack".to_string())
            .spawn(move || {
                // 通道 sink：stage/log 全部转成消息，UI 每帧 poll_pack 消费（绝不阻塞 UI）。
                struct ChanSink {
                    tx: mpsc::Sender<PackMsg>,
                }
                impl crate::pack::PackSink for ChanSink {
                    fn stage(&mut self, index: usize, total: usize, label: &str) {
                        let _ = self.tx.send(PackMsg::Stage {
                            index,
                            total,
                            label: label.to_string(),
                        });
                    }
                    fn log(&mut self, line: &str, is_err: bool) {
                        let _ = self.tx.send(PackMsg::Log {
                            line: line.to_string(),
                            is_err,
                        });
                    }
                }
                let mut sink = ChanSink { tx: tx.clone() };
                // 成功时顺便统计产物文件数/体积（在后台线程里做，UI 不卡）。
                let done = crate::pack::run_pack(&opts, &mut sink).map(PackDone::from_report);
                let _ = tx.send(PackMsg::Done(done));
            });
        match spawned {
            Ok(_) => {
                let now = Instant::now();
                self.pack_log.clear();
                self.pack_summary = None;
                self.pack_job = Some(PackJob {
                    rx,
                    started: now,
                    mode: req.mode,
                    out_dir: req.target_dir.clone(),
                    stage: 0,
                    total: crate::pack::STAGE_TOTAL,
                    stage_label: "已提交，等待第一步".to_string(),
                    ui_stage: 0,
                    stage_started: now,
                });
                self.pack_open = true;
                self.field = Field::None;
                self.show_toast("打包已在后台启动，进度见窗口", false);
            }
            Err(e) => {
                let msg = format!("启动打包线程失败：{e}");
                self.pack_error = Some(msg.clone());
                self.show_toast(&msg, true);
                return Err(msg);
            }
        }
        Ok(req)
    }

    /// 每帧收取后台打包消息（宿主经由 [`Hub::frame`] 自动调用；测试可直接调）。
    ///
    /// 收齐 `Done` 后：成功 → 窗口里显示摘要（包路径/文件数/体积）；失败 → 弹失败对话框
    /// （含 C# `文件:行:列 CSxxxx`）。两种情况都写一份完整日志到 `<user>/pack-logs/`。
    pub fn poll_pack(&mut self) {
        if self.pack_job.is_none() {
            return;
        }
        let mut done: Option<Result<PackDone, String>> = None;
        {
            let Some(job) = self.pack_job.as_mut() else {
                return;
            };
            loop {
                match job.rx.try_recv() {
                    Ok(PackMsg::Stage {
                        index,
                        total,
                        label,
                    }) => {
                        let elapsed = job.started.elapsed();
                        job.ui_stage = ui_stage_for_pack_stage(index);
                        job.stage = index;
                        job.total = total.max(1);
                        job.stage_label = label.clone();
                        job.stage_started = Instant::now();
                        let stage_no = job.ui_stage.max(1);
                        self.pack_log.push(PackLogLine {
                            ts: fmt_elapsed(elapsed),
                            stage: format!(
                                "{stage_no}/{} {}",
                                PACK_UI_STAGES.len(),
                                PACK_UI_STAGES[(stage_no - 1).min(PACK_UI_STAGES.len() - 1)]
                            ),
                            is_err: false,
                            text: format!("—— {label} ——"),
                        });
                    }
                    Ok(PackMsg::Log { line, is_err }) => {
                        let elapsed = job.started.elapsed();
                        // 日志里出现「清理/校验」类字样时，把 UI 阶段推进到 4
                        // （pack.rs 只发 3 个阶段，第 4 阶段由日志推导）。
                        if !is_err
                            && job.ui_stage == 3
                            && looks_like_cleanup_or_verify(&line)
                        {
                            job.ui_stage = 4;
                            job.stage_started = Instant::now();
                        }
                        let stage_no = job.ui_stage.max(1);
                        let stage_name = PACK_UI_STAGES[(stage_no - 1).min(PACK_UI_STAGES.len() - 1)];
                        self.pack_log.push(PackLogLine {
                            ts: fmt_elapsed(elapsed),
                            stage: format!("{stage_no}/{} {stage_name}", PACK_UI_STAGES.len()),
                            is_err,
                            text: line,
                        });
                    }
                    Ok(PackMsg::Done(res)) => {
                        done = Some(res);
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        // 线程没发 Done 就断了：不能当成功。
                        done = Some(Err("打包线程异常退出（未返回结果）".to_string()));
                        break;
                    }
                }
            }
        }
        let Some(done) = done else {
            return;
        };
        let Some(job) = self.pack_job.take() else {
            return;
        };
        match done {
            Ok(d) => {
                let secs = job.started.elapsed().as_secs();
                // 冒烟/暴露结果拼进成功日志，编辑器日志文件里即可复核 300 帧与 MINIMAL_EXPOSURE。
                let mut gate = String::new();
                if let Some(sm) = &d.smoke {
                    gate.push_str(&format!(
                        "；冒烟 status={} exit={} started={} failed={} models={} level_mounted={}",
                        sm.status, sm.exit, sm.started, sm.failed, sm.models_loaded, sm.level_mounted
                    ));
                }
                if let Some(hits) = d.me_hits {
                    gate.push_str(&format!("；MINIMAL_EXPOSURE 命中 {hits}"));
                }
                if let Some(b) = &d.becf {
                    if b.fallback {
                        gate.push_str(&format!(
                            "；BECF {}→{} 已回退（{}）",
                            b.requested,
                            b.effective,
                            b.fallback_reason.as_deref().unwrap_or("")
                        ));
                    } else {
                        gate.push_str(&format!("；BECF {}", b.effective));
                    }
                }
                self.pack_log.push(PackLogLine {
                    ts: fmt_elapsed(job.started.elapsed()),
                    stage: format!("5/5 {}", PACK_UI_STAGES[4]),
                    is_err: false,
                    text: format!(
                        "打包完成：{} 个文件，{}（C# 预检查 {} 个文件 / {} 条诊断，耗时 {secs} 秒{}）",
                        d.files,
                        fmt_bytes(d.bytes),
                        d.cs_files,
                        d.cs_diags,
                        gate
                    ),
                });
                self.pack_summary = Some(d);
                self.pack_open = true;
                self.pack_error = None;
                self.show_toast("打包成功", false);
                let log_file = self.write_pack_log(&job, true, "");
                // 成功也留一份日志路径（便于用户在资源管理器里查），失败对话框才显示它。
                let _ = log_file;
            }
            Err(e) => {
                self.pack_log.push(PackLogLine {
                    ts: fmt_elapsed(job.started.elapsed()),
                    stage: format!("5/5 {}", PACK_UI_STAGES[4]),
                    is_err: true,
                    text: format!("打包失败：{e}"),
                });
                let result = self.build_pack_failure(&job, &e);
                self.pack_open = true;
                // 错误行/底部摘要也留一份，关掉对话框后窗口里仍看得见失败原因。
                self.pack_error = Some(format!("打包失败：{e}"));
                self.pack_result = Some(result);
            }
        }
    }

    /// 把失败结果整理成对话框内容（含 C# 诊断 `文件:行:列 CSxxxx` + 日志尾部）。
    fn build_pack_failure(&self, job: &PackJob, err: &str) -> PackResult {
        let secs = job.started.elapsed().as_secs();
        // C# 诊断：run_pack 把每条诊断以 `[C# ] file:line:col: error CSxxxx: msg` 写进日志。
        let diags: Vec<String> = self
            .pack_log
            .lines
            .iter()
            .filter(|l| l.is_err && l.text.starts_with("[C# ] "))
            .map(|l| l.text.trim_start_matches("[C# ] ").to_string())
            .collect();

        let info = vec![
            format!("失败原因：{err}"),
            format!(
                "形态：{} · 目标：{} · 耗时 {secs} 秒",
                if job.mode == PackMode::Release {
                    "正式版（仅运行时）"
                } else {
                    "开发包（含编辑器/项目中心）"
                },
                job.out_dir.display()
            ),
            "下面按「文件:行:列 CSxxxx」列出 C# 诊断（若有），其后是日志尾部。".to_string(),
        ];

        let mut detail: Vec<PackLine> = Vec::new();
        if !diags.is_empty() {
            detail.push(PackLine {
                kind: PackLineKind::Header,
                text: format!("C# 诊断（文件:行:列 CSxxxx，共 {} 条）", diags.len()),
            });
            for d in &diags {
                detail.push(PackLine {
                    kind: PackLineKind::Err,
                    text: d.clone(),
                });
            }
        } else {
            detail.push(PackLine {
                kind: PackLineKind::Header,
                text: "C# 诊断：无（本次失败不在 C# 预检查阶段）".to_string(),
            });
        }
        let tail = self.pack_log.tail(PACK_LOG_TAIL);
        if !tail.is_empty() {
            detail.push(PackLine {
                kind: PackLineKind::Header,
                text: format!(
                    "日志尾部（最后 {} 行；窗口内日志面板保留完整上下文）",
                    tail.len()
                ),
            });
            for line in tail {
                detail.push(PackLine {
                    kind: PackLineKind::Text,
                    text: line,
                });
            }
        }
        if self.pack_log.dropped > 0 {
            detail.push(PackLine {
                kind: PackLineKind::Text,
                text: format!("（日志超过 {} 行上限，已淘汰 {} 行）", PACK_LOG_KEEP, self.pack_log.dropped),
            });
        }

        let mut result = PackResult {
            ok: false,
            headline: "打包失败".to_string(),
            info,
            detail,
            out_dir: Some(job.out_dir.clone()),
            log_file: None,
            scroll: 0.0,
        };
        result.log_file = self.write_pack_log(job, false, err);
        result
    }

    /// 把本次打包的完整日志落盘到 `<user>/pack-logs/pack-<时间>.log`；失败不影响 UI。
    fn write_pack_log(&self, job: &PackJob, ok: bool, err: &str) -> Option<PathBuf> {
        let dir = self.user_dir.join("pack-logs");
        std::fs::create_dir_all(&dir).ok()?;
        let secs = now_unix_secs();
        let (y, m, d) = civil_from_days((secs / 86400) as i64);
        let t = secs % 86400;
        let path = dir.join(format!(
            "pack-{y:04}{m:02}{d:02}-{:02}{:02}{:02}.log",
            t / 3600,
            (t % 3600) / 60,
            t % 60
        ));
        let mut text = String::new();
        text.push_str(&format!(
            "# becf pack log\n# mode={:?} out={}\n# result={}\n",
            job.mode,
            job.out_dir.display(),
            if ok { "ok".to_string() } else { format!("fail: {err}") }
        ));
        for line in &self.pack_log.lines {
            text.push_str(&format!(
                "[{}] [{}] {}{}\n",
                line.ts,
                line.stage,
                if line.is_err { "[err] " } else { "" },
                line.text
            ));
        }
        if self.pack_log.dropped > 0 {
            text.push_str(&format!("# dropped {} lines\n", self.pack_log.dropped));
        }
        std::fs::write(&path, text).ok()?;
        Some(path)
    }

    /// 计算过滤结果与布局（不绘制）。测试点击序列前先调用。
    /// 注意：不覆盖 `now_secs`，以便测试用 [`Hub::set_clock`] 注入确定时间。
    pub fn prepare(&mut self, w: f32, h: f32) {
        self.filtered = self.compute_filtered();
        self.layout = self.compute_layout(w, h);
    }

    /// 一帧：处理输入 → 计算布局 → 绘制。返回是否要进入项目/退出。
    pub fn frame(
        &mut self,
        fb: &mut Framebuffer,
        font: &mut FontSet,
        input: &Input,
        ui_state: &mut UiState,
    ) -> HubOutcome {
        let w = fb.width as f32;
        let h = fb.height as f32;
        self.now_secs = now_unix_secs();

        // 后台打包终态与进度先收干净，本帧就能画出来。
        self.poll_pack();

        // Esc：优先关最上层弹层，再关下拉。
        if input.just_pressed(crate::input::Key::Escape) {
            if self.pack_result.is_some() {
                self.close_pack_result();
            } else if self.pack_open {
                // 运行中关窗不杀任务：后台继续，完成时窗口会自动再弹出来。
                self.hide_pack();
            } else if self.create_open {
                self.create_open = false;
            } else if self.open_path_open {
                self.open_path_open = false;
                self.relocate_target = None;
            } else if self.row_menu.is_some() {
                self.row_menu = None;
            } else if self.open_drop {
                self.open_drop = false;
            }
        }

        // 文本输入（含 WM_CHAR 退格 '\u{08}'）。
        if !input.text.is_empty() {
            self.type_text(&input.text);
        }
        // Enter：确认当前模态（打包运行中/结果对话框打开时不重入）。
        if input.just_pressed(crate::input::Key::Enter) && !self.any_modal_blocking_enter() {
            if self.pack_open {
                let _ = self.start_pack();
            } else if self.create_open {
                self.confirm_create();
            } else if self.open_path_open {
                self.confirm_open_path();
            }
        }
        // 滚轮：失败对话框明细 → 打包窗口日志面板（指针在面板内）→ 项目列表。
        if input.wheel != 0.0 {
            let over_log = self
                .layout
                .pack
                .as_ref()
                .map(|l| self.pack_open && l.log.contains(input.mouse))
                .unwrap_or(false);
            if self.pack_result.is_some() {
                self.scroll_pack_result(input.wheel);
            } else if over_log {
                let visible = self.pack_log_visible_lines();
                self.pack_log.scroll(input.wheel > 0.0, visible);
            } else {
                self.scroll -= input.wheel * 48.0;
            }
        }

        self.prepare(w, h);

        if input.mouse_pressed[0] {
            let p = input.mouse;
            if let Some(o) = self.click_at(p.x, p.y) {
                self.pending = Some(o);
            }
        }

        let mut ui = Ui::new(fb, font, input, ui_state);
        self.render(&mut ui);

        if self.toast_ttl > 0 {
            self.toast_ttl -= 1;
            if self.toast_ttl == 0 {
                self.toast = None;
            }
        }

        self.pending.take().unwrap_or(HubOutcome::Continue)
    }

    // ---------- 纯逻辑：过滤 / 布局 ----------

    fn compute_filtered(&self) -> Vec<usize> {
        let q = self.search.trim().to_lowercase();
        let mut idxs: Vec<usize> = self
            .store
            .projects
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                q.is_empty()
                    || p.name.to_lowercase().contains(&q)
                    || p.path.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect();
        // 收藏优先，其次最近打开。
        idxs.sort_by(|&a, &b| {
            let pa = &self.store.projects[a];
            let pb = &self.store.projects[b];
            pb.starred
                .cmp(&pa.starred)
                .then_with(|| pb.last_opened.cmp(&pa.last_opened))
        });
        idxs
    }

    fn compute_layout(&self, w: f32, h: f32) -> HubLayout {
        let x = ((w - 980.0) / 2.0).max(24.0);
        let cw = (w - x * 2.0).max(560.0);

        let title = Rect::new(x, 20.0, 220.0, 30.0);
        let new_btn = Rect::new(x + cw - 132.0, 18.0, 132.0, 34.0);
        let open_btn = Rect::new(x + cw - 248.0, 18.0, 104.0, 34.0);
        let pack_btn = Rect::new(x + cw - 352.0, 18.0, 96.0, 34.0);
        let search = Rect::new(x, 64.0, cw, 34.0);

        let col_y = 112.0;
        let list_top = 142.0;
        let list_h = (h - list_top - 24.0).max(120.0);

        let row_h = 64.0;
        let gap = 8.0;
        let n = self.filtered.len();
        let content_h = n as f32 * (row_h + gap);
        let max_scroll = (content_h - list_h).max(0.0);
        let scroll = self.scroll.clamp(0.0, max_scroll);

        // 列宽（从右往左排）。
        let menu_w = 34.0;
        let version_w = 128.0;
        let modified_w = 120.0;
        let cloud_w = 104.0;
        let star_w = 30.0;
        let col_gap = 8.0;
        let right_cluster = menu_w + version_w + modified_w + cloud_w + col_gap * 3.0;
        let name_w = (cw - star_w - right_cluster).max(160.0);

        let mut rows = Vec::new();
        for (fi, &store_idx) in self.filtered.iter().enumerate() {
            let y = list_top + fi as f32 * (row_h + gap) - scroll;
            if y + row_h < list_top || y > list_top + list_h {
                continue; // 视口外不绘制、不参与点击
            }
            let row = Rect::new(x, y, cw, row_h);
            let star = Rect::new(x + 2.0, y + 20.0, star_w, 24.0);
            let name = Rect::new(x + star_w + 6.0, y + 10.0, name_w, 18.0);
            let path = Rect::new(x + star_w + 6.0, y + 32.0, name_w, 16.0);
            let mut rx = x + cw;
            let menu = Rect::new(rx - menu_w, y + (row_h - 28.0) / 2.0, menu_w, 28.0);
            rx -= menu_w + col_gap;

            let missing = !Path::new(&self.store.projects[store_idx].path).is_dir();
            let (version, modified, cloud, relocate, remove) = if missing {
                // 缺失：用“重新定位 / 移除”替换版本列。
                let remove_w = 56.0;
                let relocate_w = 72.0;
                let remove = Rect::new(rx - remove_w, y + (row_h - 24.0) / 2.0, remove_w, 24.0);
                rx -= remove_w + col_gap;
                let relocate =
                    Rect::new(rx - relocate_w, y + (row_h - 24.0) / 2.0, relocate_w, 24.0);
                rx -= relocate_w + col_gap;
                let version = Rect::new(0.0, 0.0, 0.0, 0.0);
                let modified = Rect::new(rx - modified_w, y + 24.0, modified_w, 16.0);
                rx -= modified_w + col_gap;
                let cloud = Rect::new(rx - cloud_w, y + 24.0, cloud_w, 16.0);
                (version, modified, cloud, Some(relocate), Some(remove))
            } else {
                let version = Rect::new(rx - version_w, y + 24.0, version_w, 16.0);
                rx -= version_w + col_gap;
                let modified = Rect::new(rx - modified_w, y + 24.0, modified_w, 16.0);
                rx -= modified_w + col_gap;
                let cloud = Rect::new(rx - cloud_w, y + 24.0, cloud_w, 16.0);
                (version, modified, cloud, None, None)
            };

            rows.push(RowLayout {
                filtered: fi,
                row,
                star,
                name,
                path,
                cloud,
                modified,
                version,
                menu,
                relocate,
                remove,
            });
        }

        // 顶部“打开”下拉。
        let mut open_drop = None;
        let mut open_item_rects = Vec::new();
        if self.open_drop {
            let recent: Vec<&ProjectRecord> = self
                .store
                .projects
                .iter()
                .filter(|p| p.last_opened > 0)
                .collect();
            let item_h = 28.0;
            let dh = 34.0 + recent.len().min(5) as f32 * item_h + 8.0;
            let dd = Rect::new(open_btn.right() - 240.0, open_btn.bottom() + 4.0, 240.0, dh);
            open_drop = Some(dd);
            for i in 0..recent.len().min(5) {
                open_item_rects.push(Rect::new(
                    dd.x + 4.0,
                    dd.y + 30.0 + i as f32 * item_h,
                    dd.w - 8.0,
                    item_h - 2.0,
                ));
            }
        }

        // 行菜单。
        let mut row_drop = None;
        let mut row_item_rects = Vec::new();
        if let Some(fi) = self.row_menu {
            if let Some(rr) = rows.iter().find(|r| r.filtered == fi) {
                let item_h = 28.0;
                let dd = Rect::new(
                    rr.menu.right() - 168.0,
                    rr.menu.bottom() + 4.0,
                    168.0,
                    4.0 * item_h + 8.0,
                );
                row_drop = Some(dd);
                for (i, action) in ["open", "pack", "reveal", "remove"].iter().enumerate() {
                    row_item_rects.push((
                        (*action).to_string(),
                        Rect::new(
                            dd.x + 4.0,
                            dd.y + 4.0 + i as f32 * item_h,
                            dd.w - 8.0,
                            item_h - 2.0,
                        ),
                    ));
                }
            }
        }

        // 新建项目模态。
        let create = if self.create_open {
            let pw = 540.0;
            let ph = 430.0;
            let px = (w - pw) / 2.0;
            let py = (h - ph) / 2.0;
            let panel = Rect::new(px, py, pw, ph);
            let ix = px + 24.0;
            let iw = pw - 48.0;
            let name = Rect::new(ix, py + 78.0, iw, 32.0);
            let location = Rect::new(ix, py + 138.0, iw - 96.0, 32.0);
            let reset_location = Rect::new(location.right() + 8.0, py + 138.0, 88.0, 32.0);
            let template = Rect::new(ix, py + 200.0, iw, 30.0);
            // 2026-12-14：后端行整体下移 24px —— 模板行的说明文字原来压在
            // 三个模板按钮上（py+214 落在 200..230 的条里），字叠字。
            let backend = Rect::new(ix, py + 282.0, iw, 30.0);
            let create = Rect::new(px + pw - 24.0 - 120.0, py + ph - 56.0, 120.0, 34.0);
            let cancel = Rect::new(create.x - 96.0, py + ph - 56.0, 88.0, 34.0);
            let error = self
                .draft
                .error
                .as_ref()
                .map(|_| Rect::new(ix, py + 326.0, iw, 30.0));
            let cells = |r: Rect, n: usize| -> Vec<Rect> {
                let cw = r.w / n as f32;
                (0..n)
                    .map(|i| Rect::new(r.x + i as f32 * cw, r.y, cw, r.h))
                    .collect()
            };
            Some(CreateModalLayout {
                panel,
                name,
                location,
                reset_location,
                template_bar: template,
                backend_bar: backend,
                template_cells: cells(template, TEMPLATES.len()),
                backend_cells: cells(backend, BACKENDS.len()),
                create,
                cancel,
                error,
            })
        } else {
            None
        };

        // 打开/重新定位模态。
        let open_modal = if self.open_path_open {
            let pw = 500.0;
            let ph = 200.0;
            let px = (w - pw) / 2.0;
            let py = (h - ph) / 2.0;
            let panel = Rect::new(px, py, pw, ph);
            let ix = px + 24.0;
            let iw = pw - 48.0;
            let path = Rect::new(ix, py + 70.0, iw, 32.0);
            let open = Rect::new(px + pw - 24.0 - 110.0, py + ph - 54.0, 110.0, 34.0);
            let cancel = Rect::new(open.x - 88.0, py + ph - 54.0, 80.0, 34.0);
            let error = self
                .toast
                .as_ref()
                .filter(|(_, is_err)| *is_err)
                .map(|_| Rect::new(ix, py + 112.0, iw, 24.0));
            Some(OpenModalLayout {
                panel,
                path,
                open,
                cancel,
                error,
            })
        } else {
            None
        };

        // 打包窗口：配置 / 运行 / 成功三态同一个面板（用户验收：选文件夹 → 导出 → 进度条 → 明细）。
        let pack = if self.pack_open {
            let pw = 880.0_f32.min((w - 48.0).max(620.0));
            // 多一行 BECF 编译选择，窗高从 672 增到 700（小屏仍可收缩，日志区自适应）。
            let ph = 700.0_f32.min((h - 32.0).max(520.0));
            let px = (w - pw) / 2.0;
            let py = (h - ph) / 2.0;
            let panel = Rect::new(px, py, pw, ph);
            let ix = px + 24.0;
            let iw = pw - 48.0;
            // 形态切换（右上角两个分段按钮）。
            let mode_w = 112.0;
            let mode_release = Rect::new(px + pw - 24.0 - mode_w, py + 40.0, mode_w, 30.0);
            let mode_dev = Rect::new(mode_release.x - 8.0 - mode_w, py + 40.0, mode_w, 30.0);
            // 打包对象（纵向列表，不可发布项也保留矩形，用于悬停原因）。
            let mut game_cells = Vec::new();
            let mut gy = py + 104.0;
            for opt in pack_game_options() {
                game_cells.push((opt.id.to_string(), Rect::new(ix, gy, iw, 26.0)));
                gy += 30.0;
            }
            // 导出目录：只读回显 + 「选择文件夹…」+「导出」主按钮（同一行）。
            let row_y = py + 158.0;
            let start_w = 104.0;
            let browse_w = 128.0;
            let start = Rect::new(px + pw - 24.0 - start_w, row_y, start_w, 32.0);
            let browse = Rect::new(start.x - 8.0 - browse_w, row_y, browse_w, 32.0);
            let dir = Rect::new(ix, row_y, browse.x - 8.0 - ix, 32.0);
            // 开发包后端 gl/vk；正式版该行显示固定 gl 说明（不可点）。
            let backend_cells = if self.pack_mode == PackMode::Dev {
                vec![
                    ("gl".to_string(), Rect::new(ix + 64.0, py + 216.0, 104.0, 26.0)),
                    ("vk".to_string(), Rect::new(ix + 176.0, py + 216.0, 104.0, 26.0)),
                ]
            } else {
                Vec::new()
            };
            let cs_y = if self.pack_mode == PackMode::Dev { py + 252.0 } else { py + 204.0 };
            let csharp_il = Rect::new(ix + 104.0, cs_y, 128.0, 26.0);
            let csharp_native = Rect::new(ix + 240.0, cs_y, 168.0, 26.0);
            // BECF 编译行与 C# 行并列；开发包多占一行，进度/日志区整体下移。
            let becf_y = if self.pack_mode == PackMode::Dev { py + 284.0 } else { py + 236.0 };
            let becf_bytecode = Rect::new(ix + 104.0, becf_y, 128.0, 26.0);
            let becf_native = Rect::new(ix + 240.0, becf_y, 208.0, 26.0);
            let stage_off = if self.pack_mode == PackMode::Dev { 320.0 } else { 286.0 };
            let stage = Rect::new(ix, py + stage_off, iw, 18.0);
            let bar = Rect::new(ix, py + stage_off + 24.0, iw, 12.0);
            let log_off = stage_off + 58.0;
            let log = Rect::new(ix, py + log_off, iw, ph - log_off - 82.0);
            let footer = Rect::new(ix, py + ph - 70.0, iw - 300.0, 20.0);
            // 底部按钮：成功时点亮「打开目录」「运行」，始终有「关闭」。
            let cancel = Rect::new(px + pw - 24.0 - 84.0, py + ph - 46.0, 84.0, 32.0);
            let run = Rect::new(cancel.x - 8.0 - 76.0, py + ph - 46.0, 76.0, 32.0);
            let open_dir = Rect::new(run.x - 8.0 - 96.0, py + ph - 46.0, 96.0, 32.0);
            let error = self
                .pack_error
                .as_ref()
                .map(|_| Rect::new(ix, py + stage_off - 6.0, iw, 20.0));
            Some(PackModalLayout {
                panel,
                mode_dev,
                mode_release,
                game_cells,
                backend_cells,
                csharp_il,
                csharp_native,
                becf_bytecode,
                becf_native,
                dir,
                browse,
                start,
                cancel,
                stage,
                bar,
                log,
                footer,
                open_dir,
                run,
                error,
            })
        } else {
            None
        };

        // 失败对话框（必列 C# `文件:行:列 CSxxxx`；成功不弹窗，摘要就在窗口里）。
        let pack_result = if self.pack_result.is_some() {
            let pw = 780.0_f32.min((w - 48.0).max(560.0));
            let ph = 470.0_f32.min((h - 48.0).max(360.0));
            let px = (w - pw) / 2.0;
            let py = (h - ph) / 2.0;
            let panel = Rect::new(px, py, pw, ph);
            let ix = px + 24.0;
            let iw = pw - 48.0;
            let row_y = py + ph - 50.0;
            let close = Rect::new(px + pw - 24.0 - 84.0, row_y, 84.0, 32.0);
            let log_btn = Rect::new(close.x - 8.0 - 96.0, row_y, 96.0, 32.0);
            let open_dir = Rect::new(log_btn.x - 8.0 - 96.0, row_y, 96.0, 32.0);
            Some(PackResultLayout {
                panel,
                list: Rect::new(ix, py + 134.0, iw, ph - 134.0 - 62.0),
                open_dir,
                log_btn,
                close,
            })
        } else {
            None
        };

        HubLayout {
            w,
            h,
            x,
            cw,
            title,
            open_btn,
            new_btn,
            pack_btn,
            search,
            col_y,
            list_top,
            list_h,
            rows,
            open_drop,
            open_item_rects,
            row_drop,
            row_item_rects,
            create,
            open_modal,
            pack,
            pack_result,
        }
    }

    // ---------- 输入 / 状态变更 ----------

    pub fn set_search(&mut self, s: String) {
        self.search = s;
        self.scroll = 0.0;
    }

    /// 向当前聚焦的文本框追加字符（'\u{08}' 视为退格）。
    pub fn type_text(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let field = self.field;
        let is_name = field == Field::Name && self.create_open;
        let mut changed_name = false;
        match field {
            Field::Search => {
                for ch in s.chars() {
                    if ch == '\u{08}' {
                        self.search.pop();
                    } else if !ch.is_control() {
                        self.search.push(ch);
                    }
                }
            }
            Field::Name if self.create_open => {
                for ch in s.chars() {
                    if ch == '\u{08}' {
                        self.draft.name.pop();
                        changed_name = true;
                    } else if !ch.is_control() {
                        self.draft.name.push(ch);
                        changed_name = true;
                    }
                }
            }
            Field::Location if self.create_open => {
                for ch in s.chars() {
                    if ch == '\u{08}' {
                        self.draft.location.pop();
                    } else if !ch.is_control() {
                        self.draft.location.push(ch);
                    }
                }
                self.draft.loc_touched = true;
            }
            Field::OpenPath if self.open_path_open => {
                for ch in s.chars() {
                    if ch == '\u{08}' {
                        self.open_path.pop();
                    } else if !ch.is_control() {
                        self.open_path.push(ch);
                    }
                }
            }
            _ => {}
        }
        if changed_name && is_name && !self.draft.loc_touched {
            self.draft.location = self.default_location();
        }
    }

    /// 屏上退格按钮（无键盘 Backspace 映射时的兜底，保证可点）。
    pub fn backspace(&mut self) {
        match self.field {
            Field::Search => {
                self.search.pop();
            }
            Field::Name if self.create_open => {
                self.draft.name.pop();
                if !self.draft.loc_touched {
                    self.draft.location = self.default_location();
                }
            }
            Field::Location if self.create_open => {
                self.draft.location.pop();
                self.draft.loc_touched = true;
            }
            Field::OpenPath if self.open_path_open => {
                self.open_path.pop();
            }
            _ => {}
        }
    }

    fn default_location(&self) -> String {
        let safe = sanitize_name(&self.draft.name);
        let name = if safe.is_empty() {
            "NewProject".to_string()
        } else {
            safe
        };
        self.projects_root.join(name).to_string_lossy().into_owned()
    }

    fn show_toast(&mut self, msg: &str, is_err: bool) {
        self.toast = Some((msg.to_string(), is_err));
        self.toast_ttl = 180; // 约 3 秒（60fps）
    }

    /// 鼠标点击分发（测试可直接调用，无需字体/窗口）。返回需要宿主处理的结果。
    pub fn click_at(&mut self, x: f32, y: f32) -> Option<HubOutcome> {
        let p = Vec2::new(x, y);

        // 模态打开时，背景一律不响应。
        if self.create_open {
            return self.click_create_modal(p);
        }
        if self.open_path_open {
            return self.click_open_modal(p);
        }
        // 失败对话框是最高层，先吃点击；其次是打包窗口。
        if self.pack_result.is_some() {
            return self.click_pack_result(p);
        }
        if self.pack_open {
            return self.click_pack_modal(p);
        }

        // 顶部“打开”下拉。
        if self.open_drop {
            if self.layout.open_btn.contains(p) {
                self.open_drop = false;
                return None;
            }
            if let Some(dd) = self.layout.open_drop {
                if dd.contains(p) {
                    for (i, r) in self.layout.open_item_rects.iter().enumerate() {
                        if r.contains(p) {
                            let recent: Vec<String> = self
                                .store
                                .projects
                                .iter()
                                .filter(|q| q.last_opened > 0)
                                .map(|q| q.path.clone())
                                .collect();
                            if let Some(path) = recent.get(i) {
                                return self.try_open(path);
                            }
                        }
                    }
                    return None;
                }
            }
            self.open_drop = false;
            return None;
        }

        // 行菜单。
        if let Some(fi) = self.row_menu {
            if let Some(dd) = self.layout.row_drop {
                if dd.contains(p) {
                    for (action, r) in &self.layout.row_item_rects {
                        if r.contains(p) {
                            let store_idx = self.filtered.get(fi).copied();
                            self.row_menu = None;
                            if let Some(si) = store_idx {
                                let path = self.store.projects[si].path.clone();
                                match action.as_str() {
                                    "open" => return self.try_open(&path),
                                    "reveal" => {
                                        // 路径缺失时，第二项语义改为“重新定位”。
                                        if Path::new(&path).is_dir() {
                                            self.reveal_in_explorer(&path);
                                        } else {
                                            self.begin_relocate(si);
                                        }
                                    }
                                    "relocate" => self.begin_relocate(si),
                                    "remove" => self.remove_project(&path),
                                    "pack" => {
                                        let tpl = self.store.projects[si].template.clone();
                                        self.open_pack(Some(&tpl));
                                    }
                                    _ => {}
                                }
                            }
                            return None;
                        }
                    }
                    return None;
                }
            }
            // 点到菜单外：关闭菜单（不触发底层行）。
            self.row_menu = None;
            return None;
        }

        // 搜索框。
        if self.layout.search.contains(p) {
            self.field = Field::Search;
            return None;
        }

        // 新建 / 打开按钮。
        if self.layout.new_btn.contains(p) {
            self.open_create();
            return None;
        }
        if self.layout.open_btn.contains(p) {
            self.open_drop = !self.open_drop;
            self.row_menu = None;
            return None;
        }
        if self.layout.pack_btn.contains(p) {
            // 已有任务在跑：点「打包」把窗口叫回来（进度/日志还在原窗口里）。
            if self.pack_job.is_some() {
                self.pack_open = true;
                self.open_drop = false;
                self.row_menu = None;
                return None;
            }
            self.open_pack(None);
            // 用户口径（2026-12-13）：点「打包」就弹出选择导出文件夹；
            // 取消时保留窗口里的默认目录（不阻塞打包）。
            self.browse_pack_dir();
            self.open_drop = false;
            self.row_menu = None;
            return None;
        }

        // 行。
        for rr in &self.layout.rows {
            if !rr.row.contains(p) {
                continue;
            }
            let si = match self.filtered.get(rr.filtered) {
                Some(&i) => i,
                None => continue,
            };
            let path = self.store.projects[si].path.clone();

            if rr.star.contains(p) {
                if let Some(rec) = self.store.projects.get_mut(si) {
                    rec.starred = !rec.starred;
                    let _ = self.persist();
                }
                return None;
            }
            if let Some(r) = rr.relocate {
                if r.contains(p) {
                    self.begin_relocate(si);
                    return None;
                }
            }
            if let Some(r) = rr.remove {
                if r.contains(p) {
                    self.remove_project(&path);
                    return None;
                }
            }
            if rr.menu.contains(p) {
                self.row_menu = if self.row_menu == Some(rr.filtered) {
                    None
                } else {
                    Some(rr.filtered)
                };
                self.open_drop = false;
                return None;
            }
            // 行其余区域 = 打开项目。
            return self.try_open(&path);
        }

        // 点空白处：清除文本焦点与下拉。
        self.field = Field::None;
        None
    }

    fn click_create_modal(&mut self, p: Vec2) -> Option<HubOutcome> {
        let Some(l) = self.layout.create.clone() else {
            return None;
        };
        if l.cancel.contains(p) {
            self.create_open = false;
            self.draft.error = None;
            return None;
        }
        if l.create.contains(p) {
            return self.confirm_create();
        }
        if l.name.contains(p) {
            self.field = Field::Name;
            return None;
        }
        if l.location.contains(p) {
            self.field = Field::Location;
            return None;
        }
        if l.reset_location.contains(p) {
            self.draft.loc_touched = false;
            self.draft.location = self.default_location();
            return None;
        }
        for (i, r) in l.template_cells.iter().enumerate() {
            if r.contains(p) {
                self.draft.template = i;
                self.last_template = i;
                return None;
            }
        }
        for (i, r) in l.backend_cells.iter().enumerate() {
            if r.contains(p) {
                self.draft.backend = i;
                return None;
            }
        }
        // 模态内空白不关闭（避免误触丢失输入）。
        None
    }

    fn click_open_modal(&mut self, p: Vec2) -> Option<HubOutcome> {
        let Some(l) = self.layout.open_modal.clone() else {
            return None;
        };
        if l.cancel.contains(p) {
            self.open_path_open = false;
            self.relocate_target = None;
            return None;
        }
        if l.open.contains(p) {
            return self.confirm_open_path();
        }
        if l.path.contains(p) {
            self.field = Field::OpenPath;
        }
        None
    }

    fn click_pack_modal(&mut self, p: Vec2) -> Option<HubOutcome> {
        let Some(l) = self.layout.pack.clone() else {
            return None;
        };
        // 底部按钮：关闭 / 打开目录 / 运行（后两者只在成功后点亮）。
        if l.cancel.contains(p) {
            self.hide_pack();
            return None;
        }
        if l.open_dir.contains(p) {
            if let Some(d) = self.pack_summary.as_ref().map(|s| s.out_dir.clone()) {
                if d.is_dir() {
                    self.reveal_in_explorer(&d.to_string_lossy());
                } else {
                    self.show_toast("导出目录不存在（可能已被清理）", true);
                }
            }
            return None;
        }
        if l.run.contains(p) {
            self.run_packed();
            return None;
        }
        // 运行中只允许滚动日志 / 关窗，不响应配置项（避免拖拽改形态）。
        if self.pack_job.is_some() {
            return None;
        }
        // 成功后再点配置项 → 清掉上一次摘要，进入下一次配置。
        if self.pack_summary.is_some() {
            self.pack_summary = None;
            self.pack_log.clear();
        }
        if l.mode_dev.contains(p) {
            self.set_pack_mode(PackMode::Dev);
            return None;
        }
        if l.mode_release.contains(p) {
            self.set_pack_mode(PackMode::Release);
            return None;
        }
        for (id, r) in &l.game_cells {
            if r.contains(p) {
                self.select_pack_game(id);
                return None;
            }
        }
        if l.csharp_il.contains(p) {
            self.set_pack_csharp_mode("il");
            return None;
        }
        if l.csharp_native.contains(p) {
            if self.pack_mode == PackMode::Dev {
                self.show_toast("开发包固定 IL：编辑器/热重载需要动态加载", false);
            } else {
                self.set_pack_csharp_mode("native");
            }
            return None;
        }
        if l.becf_bytecode.contains(p) {
            self.set_pack_becf_mode("bytecode");
            return None;
        }
        if l.becf_native.contains(p) {
            if self.pack_mode == PackMode::Dev {
                self.show_toast("开发包固定字节码：编辑器/热重载需要动态加载", false);
            } else {
                self.set_pack_becf_mode("native");
            }
            return None;
        }
        for (id, r) in &l.backend_cells {
            if r.contains(p) {
                self.set_pack_backend(id);
                return None;
            }        }
        // 目录框只读：点它不聚焦、不弹窗（弹原生对话框只由「选择文件夹…」触发，
        // 避免误点一下就把模态目录选择器拉起来）。
        if l.dir.contains(p) {
            self.show_toast("导出目录只读：点「选择文件夹…」用原生对话框选", false);
            return None;
        }
        if l.browse.contains(p) {
            self.browse_pack_dir();
            return None;
        }
        if l.start.contains(p) {
            let _ = self.start_pack();
            return None;
        }
        None
    }

    /// 失败对话框：打开目录 / 打开日志 / 关闭。
    fn click_pack_result(&mut self, p: Vec2) -> Option<HubOutcome> {
        let Some(l) = self.layout.pack_result.clone() else {
            return None;
        };
        if l.close.contains(p) {
            self.close_pack_result();
            return None;
        }
        if l.open_dir.contains(p) {
            if let Some(dir) = self.pack_result.as_ref().and_then(|r| r.out_dir.clone()) {
                if dir.is_dir() {
                    self.reveal_in_explorer(&dir.to_string_lossy());
                } else {
                    self.show_toast("导出目录还不存在（可能已回滚），看日志确认失败原因", true);
                }
            }
            return None;
        }
        if l.log_btn.contains(p) {
            if let Some(f) = self.pack_result.as_ref().and_then(|r| r.log_file.clone()) {
                self.reveal_file(&f);
            }
            return None;
        }
        None
    }

    /// 「运行」：启动刚打出的包（产物 exe 自带窗口，detached）。
    fn run_packed(&mut self) {
        let out_dir = self
            .pack_summary
            .as_ref()
            .map(|s| s.out_dir.clone())
            .or_else(|| self.pack_job.as_ref().map(|j| j.out_dir.clone()));
        let Some(out_dir) = out_dir else {
            self.show_toast("还没有可运行的导出目录", true);
            return;
        };
        let Some(exe) = self.pack_exe_path(&out_dir) else {
            self.show_toast("导出目录里没找到可执行文件（.exe）", true);
            return;
        };
        match std::process::Command::new(&exe)
            .current_dir(&out_dir)
            .spawn()
        {
            Ok(_) => self.show_toast(&format!("已启动 {}", exe.display()), false),
            Err(e) => self.show_toast(&format!("启动失败：{e}"), true),
        }
    }

    /// 在资源管理器中选中某个文件（用于「打开日志」）。
    fn reveal_file(&mut self, path: &Path) {
        if !path.is_file() {
            self.show_toast("日志文件不存在", true);
            return;
        }
        #[cfg(windows)]
        {
            let res = std::process::Command::new("explorer")
                .arg(format!("/select,{}", path.display()))
                .spawn();
            if let Err(e) = res {
                self.show_toast(&format!("无法打开日志位置：{e}"), true);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            self.show_toast("当前平台未实现打开日志位置", true);
        }
    }

    fn open_create(&mut self) {
        self.create_open = true;
        self.open_drop = false;
        self.row_menu = None;
        self.field = Field::Name;
        // 模板默认选中"上次用的类型"（本次会话记忆），且弹窗里始终可见可改。
        let last = self.last_template.min(TEMPLATES.len() - 1);
        self.draft = CreateDraft {
            template: last,
            backend: BACKENDS
                .iter()
                .position(|b| *b == self.default_backend)
                .unwrap_or(0),
            ..CreateDraft::default()
        };
        self.draft.location = self.default_location();
    }

    fn confirm_create(&mut self) -> Option<HubOutcome> {
        let name = self.draft.name.trim().to_string();
        let location = self.draft.location.trim().to_string();
        if name.is_empty() {
            self.draft.error = Some("请填写项目名称".into());
            return None;
        }
        if location.is_empty() {
            self.draft.error = Some("请填写项目位置".into());
            return None;
        }
        if is_on_c_drive(&location) {
            self.draft.error = Some("禁止把项目建在 C 盘，请选择 E 盘或其他数据盘".into());
            return None;
        }
        let template = TEMPLATES[self.draft.template].to_string();
        let backend = BACKENDS[self.draft.backend].to_string();
        let path = PathBuf::from(&location);

        // 已存在目录：非空且无 project.json 时拒绝覆盖；已有清单则直接打开。
        if path.exists() {
            if path.is_dir() && ProjectManifest::load(&path).is_some() {
                let _ = self.persist();
                self.create_open = false;
                return self.try_open(location.trim_end_matches('\\').to_string().as_str());
            }
            let nonempty = std::fs::read_dir(&path)
                .map(|mut it| it.next().is_some())
                .unwrap_or(false);
            if nonempty {
                self.draft.error =
                    Some("目标目录已存在且非空、又没有 project.json，拒绝覆盖".into());
                return None;
            }
        }

        let now = self.now_secs;
        let manifest = ProjectManifest::new(
            name.clone(),
            location.clone(),
            template.clone(),
            backend.clone(),
            now,
        );
        if let Err(e) = manifest.save(&path) {
            self.draft.error = Some(e);
            return None;
        }
        // 2026-12-12：新建项目同时落 build.json（构建模板清单）与 scripts/，
        // 让「新建 → 构建」不需要再手工建工程骨架。
        if let Err(e) = ProjectManifest::scaffold(&path, &name, &template, &backend) {
            self.draft.error = Some(e);
            return None;
        }
        let rec = ProjectRecord {
            name,
            path: location.clone(),
            backend: backend.clone(),
            template,
            created_at: now,
            last_opened: now,
            starred: false,
        };
        self.store.upsert(rec);
        self.store.touch_opened(&location, now);
        if let Err(e) = self.persist() {
            self.show_toast(&format!("项目已创建，但列表持久化失败：{e}"), true);
        }
        self.create_open = false;
        self.field = Field::None;
        self.show_toast("项目已创建", false);
        Some(HubOutcome::OpenProject {
            path,
            backend,
        })
    }

    fn begin_relocate(&mut self, store_idx: usize) {
        self.relocate_target = Some(store_idx);
        self.open_path = self
            .store
            .projects
            .get(store_idx)
            .map(|p| p.path.clone())
            .unwrap_or_default();
        self.open_path_open = true;
        self.field = Field::OpenPath;
        self.row_menu = None;
    }

    fn confirm_open_path(&mut self) -> Option<HubOutcome> {
        let raw = self.open_path.trim().to_string();
        if raw.is_empty() {
            self.show_toast("请输入项目目录路径", true);
            return None;
        }
        let path = PathBuf::from(&raw);
        let manifest = match ProjectManifest::load(&path) {
            Some(m) => m,
            None => {
                self.show_toast("该目录没有 project.json，不是有效 BECF 项目", true);
                return None;
            }
        };

        if let Some(si) = self.relocate_target.take() {
            // 重新定位：更新既有记录路径/后端。
            if let Some(rec) = self.store.projects.get_mut(si) {
                rec.path = raw.clone();
                rec.backend = manifest.backend.clone();
                if rec.name.is_empty() {
                    rec.name = manifest.name.clone();
                }
            }
            let _ = self.persist();
            self.open_path_open = false;
            self.field = Field::None;
            self.show_toast("已重新定位项目", false);
            return None;
        }

        // 普通“打开本地文件夹”：登记到列表并进入。
        let now = self.now_secs;
        let name = if manifest.name.is_empty() {
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("未命名项目")
                .to_string()
        } else {
            manifest.name.clone()
        };
        let rec = ProjectRecord {
            name,
            path: raw.clone(),
            backend: manifest.backend.clone(),
            template: manifest.template.clone(),
            created_at: manifest.created_at,
            last_opened: now,
            starred: false,
        };
        self.store.upsert(rec);
        self.store.touch_opened(&raw, now);
        let _ = self.persist();
        self.open_path_open = false;
        self.field = Field::None;
        Some(HubOutcome::OpenProject {
            path,
            backend: manifest.backend,
        })
    }

    fn try_open(&mut self, path: &str) -> Option<HubOutcome> {
        let p = PathBuf::from(path);
        if !p.is_dir() {
            self.show_toast("项目路径不存在，可“重新定位”或从列表移除", true);
            return None;
        }
        let backend = self
            .store
            .find_by_path(path)
            .map(|r| r.backend.clone())
            .unwrap_or_else(|| {
                ProjectManifest::load(&p)
                    .map(|m| m.backend)
                    .unwrap_or_else(|| self.default_backend.clone())
            });
        let now = self.now_secs;
        self.store.touch_opened(path, now);
        let _ = self.persist();
        Some(HubOutcome::OpenProject {
            path: p,
            backend,
        })
    }

    fn remove_project(&mut self, path: &str) {
        self.store.remove_path(path);
        if let Err(e) = self.persist() {
            self.show_toast(&format!("移除失败（持久化）：{e}"), true);
        } else {
            // 只从列表移除，不删除磁盘文件。
            self.show_toast("已从列表移除（磁盘文件未删除）", false);
        }
    }

    fn reveal_in_explorer(&mut self, path: &str) {
        let p = Path::new(path);
        if !p.exists() {
            self.show_toast("路径不存在，无法在资源管理器中定位", true);
            return;
        }
        #[cfg(windows)]
        {
            let res = std::process::Command::new("explorer").arg(path).spawn();
            match res {
                Ok(_) => self.show_toast("已在资源管理器中打开", false),
                Err(e) => self.show_toast(&format!("无法打开资源管理器：{e}"), true),
            }
        }
        #[cfg(not(windows))]
        {
            let opener = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            let _ = std::process::Command::new(opener).arg(path).spawn();
        }
    }

    fn persist(&self) -> Result<(), String> {
        self.store
            .save(&self.user_dir.join(PROJECTS_STORE_NAME))
    }

    // ---------- 渲染 ----------

    fn render(&mut self, ui: &mut Ui) {
        ui.fb.clear(BG_DEEP);
        let l = &self.layout;

        // 标题。
        ui.text(l.x, 26.0, "项目", 20.0, TEXT);
        ui.text(l.x + 52.0, 30.0, "BECF 项目中心", 12.0, TEXT_FAINT);

        // 右上：打开下拉 + 新项目。
        ui.button_named(
            l.open_btn,
            "打开 ▾",
            Btn::Ghost,
            "hub.open",
            !self.any_modal(),
        );
        ui.button_named(
            l.new_btn,
            "+ 新项目",
            Btn::Primary,
            "hub.new",
            !self.any_modal(),
        );
        ui.button_named(
            l.pack_btn,
            "打包",
            Btn::Ghost,
            "hub.pack",
            !self.any_modal(),
        );

        // 搜索框。
        self.render_search(ui);

        // 表头。
        let hy = l.col_y;
        ui.text(l.x + 2.0, hy, "★", 11.0, TEXT_FAINT);
        ui.text(l.x + 44.0, hy, "名称 / 路径", 11.0, TEXT_FAINT);
        ui.text(l.x + l.cw - 330.0, hy, "CLOUD", 10.0, TEXT_FAINT);
        ui.text(l.x + l.cw - 214.0, hy, "已修改", 11.0, TEXT_FAINT);
        ui.text(l.x + l.cw - 92.0, hy, "编辑器版本", 11.0, TEXT_FAINT);
        ui.fb
            .rect_xywh(l.x, l.list_top - 10.0, l.cw, 1.0, BORDER);

        // 行。
        for rr in &l.rows {
            self.render_row(ui, rr);
        }

        if self.filtered.is_empty() {
            let msg = if self.search.is_empty() {
                "还没有项目。点击右上角“新项目”创建，或“打开”已有项目目录。"
            } else {
                "没有匹配的项目。"
            };
            ui.text_center(
                l.x + l.cw / 2.0,
                l.list_top + 60.0,
                msg,
                13.0,
                TEXT_MUTED,
            );
        }

        // 顶部“打开”下拉。
        if let Some(dd) = l.open_drop {
            self.render_open_dropdown(ui, dd);
        }
        // 行菜单。
        if let Some(dd) = l.row_drop {
            self.render_row_dropdown(ui, dd);
        }

        // 模态（最后绘制，覆盖背景）。
        if let Some(m) = l.create.clone() {
            self.render_create_modal(ui, m);
        }
        if let Some(m) = l.open_modal.clone() {
            self.render_open_modal(ui, m);
        }
        if let Some(m) = l.pack.clone() {
            self.render_pack_modal(ui, m);
        }
        if let Some(m) = l.pack_result.clone() {
            self.render_pack_result(ui, m);
        }

        // Toast。
        if let Some((msg, is_err)) = &self.toast {
            let w = ui.text_w(msg, FS_SM) + 28.0;
            let r = Rect::new(l.x + l.cw / 2.0 - w / 2.0, l.h - 56.0, w, 30.0);
            ui.fb.rounded_rect(r, RADIUS_SM, BG_RAISED);
            ui.fb.round_outline(r, RADIUS_SM, 1.0, if *is_err { ERR } else { BORDER_STRONG });
            ui.text_center(
                r.center().x,
                r.y + (r.h - FS_SM) / 2.0 - 1.0,
                msg,
                FS_SM,
                if *is_err { ERR } else { TEXT_DIM },
            );
        }
    }

    fn any_modal(&self) -> bool {
        self.create_open
            || self.open_path_open
            || self.pack_open
            || self.pack_result.is_some()
    }

    fn render_search(&self, ui: &mut Ui) {
        let r = self.layout.search;
        let focused = self.field == Field::Search;
        ui.fb.rounded_rect(r, RADIUS_SM, BG_INPUT);
        ui.fb.round_outline(
            r,
            RADIUS_SM,
            1.0,
            if focused { ACCENT } else { BORDER },
        );
        // 放大镜（用线段手绘，避免依赖字体图标）。
        let cx = r.x + 16.0;
        let cy = r.center().y;
        ui.fb.circle(Vec2::new(cx, cy - 1.0), 4.0, TEXT_FAINT);
        ui.fb.line(
            Vec2::new(cx + 3.0, cy + 2.0),
            Vec2::new(cx + 6.0, cy + 5.0),
            TEXT_FAINT,
        );
        let tx = r.x + 30.0;
        if self.search.is_empty() {
            ui.text(tx, r.y + 10.0, "搜索项目名称或路径", FS_BASE, TEXT_FAINT);
        } else {
            ui.text(tx, r.y + 10.0, &self.search, FS_BASE, TEXT);
        }
        // 清空按钮（有文本时）。
        if !self.search.is_empty() {
            let clear = Rect::new(r.right() - 28.0, r.y + 6.0, 22.0, 22.0);
            if clear.contains(ui.input.mouse) {
                ui.fb.rounded_rect(clear, RADIUS_SM, BG_HOVER);
            }
            ui.text_center(clear.center().x, clear.y + 5.0, "×", 14.0, TEXT_MUTED);
        }
    }

    fn render_row(&self, ui: &mut Ui, rr: &RowLayout) {
        let Some(&si) = self.filtered.get(rr.filtered) else {
            return;
        };
        let rec = &self.store.projects[si];
        let exists = Path::new(&rec.path).is_dir();
        let hover = rr.row.contains(ui.input.mouse) && !self.any_modal();
        if hover {
            ui.fb.rounded_rect(rr.row, RADIUS, BG_HOVER);
        } else {
            ui.fb.rounded_rect(rr.row, RADIUS, BG_PANEL);
        }
        ui.fb.round_outline(rr.row, RADIUS, 1.0, BORDER);

        // 收藏星。
        let star_col = if rec.starred { WARN } else { TEXT_FAINT };
        ui.text_center(
            rr.star.center().x,
            rr.star.y + 5.0,
            if rec.starred { "★" } else { "☆" },
            15.0,
            star_col,
        );

        // 名称 + 缺失警告。
        let name_col = if exists { TEXT } else { TEXT_MUTED };
        let mut name_x = rr.name.x;
        if !exists {
            ui.text(rr.name.x - 2.0, rr.name.y + 1.0, "⚠", 13.0, WARN);
            name_x += 18.0;
        }
        ui.text_ellipsis(
            name_x,
            rr.name.y + 1.0,
            rr.name.right() - name_x,
            &rec.name,
            FS_MD,
            name_col,
        );
        ui.text_ellipsis(
            rr.path.x,
            rr.path.y + 1.0,
            rr.path.w,
            &rec.path,
            FS_XS,
            TEXT_FAINT,
        );

        // CLOUD（本地项目恒为“未连接”）。
        ui.text(rr.cloud.x, rr.cloud.y - 2.0, "CLOUD", 9.0, TEXT_FAINT);
        ui.text(rr.cloud.x, rr.cloud.y + 10.0, "未连接", FS_XS, TEXT_MUTED);

        // 已修改（取目录 mtime 与最近打开的较大值）。
        let mtime = dir_mtime_secs(Path::new(&rec.path));
        let modified = mtime.max(rec.last_opened);
        ui.text(
            rr.modified.x,
            rr.modified.y + 2.0,
            &format_relative(self.now_secs, modified),
            FS_XS,
            TEXT_MUTED,
        );

        if exists {
            ui.text(
                rr.version.x,
                rr.version.y + 2.0,
                &format!("{} · v{}", rec.backend, self.engine_version),
                FS_XS,
                TEXT_MUTED,
            );
        } else {
            // 缺失行：重新定位 / 移除。
            if let Some(r) = rr.relocate {
                ui.button_named(
                    r,
                    "定位",
                    Btn::Ghost,
                    &format!("hub.relocate:{}", rr.filtered),
                    true,
                );
            }
            if let Some(r) = rr.remove {
                ui.button_named(
                    r,
                    "移除",
                    Btn::Danger,
                    &format!("hub.remove:{}", rr.filtered),
                    true,
                );
            }
        }

        // ⋯ 菜单（手绘三点，避免字体缺字形）。
        let menu_hover = rr.menu.contains(ui.input.mouse);
        if menu_hover || self.row_menu == Some(rr.filtered) {
            ui.fb.rounded_rect(rr.menu, RADIUS_SM, BG_ACTIVE);
        }
        let cy = rr.menu.center().y;
        for dx in [-5.0, 0.0, 5.0] {
            ui.fb.circle(Vec2::new(rr.menu.center().x + dx, cy), 1.4, TEXT_DIM);
        }
    }

    fn render_open_dropdown(&self, ui: &mut Ui, dd: Rect) {
        ui.fb.rounded_rect(dd, RADIUS_SM, BG_PANEL);
        ui.fb.round_outline(dd, RADIUS_SM, 1.0, BORDER_STRONG);
        ui.text(dd.x + 12.0, dd.y + 8.0, "打开本地文件夹…", FS_BASE, TEXT_DIM);
        let recent: Vec<&ProjectRecord> = self
            .store
            .projects
            .iter()
            .filter(|p| p.last_opened > 0)
            .collect();
        for (i, r) in self.layout.open_item_rects.iter().enumerate() {
            if let Some(rec) = recent.get(i) {
                let hover = r.contains(ui.input.mouse);
                if hover {
                    ui.fb.rounded_rect(*r, RADIUS_SM, BG_HOVER);
                }
                ui.text_ellipsis(
                    r.x + 10.0,
                    r.y + 6.0,
                    r.w - 20.0,
                    &rec.name,
                    FS_SM,
                    TEXT_MUTED,
                );
            }
        }
    }

    fn render_row_dropdown(&self, ui: &mut Ui, dd: Rect) {
        ui.fb.rounded_rect(dd, RADIUS_SM, BG_PANEL);
        ui.fb.round_outline(dd, RADIUS_SM, 1.0, BORDER_STRONG);
        let missing = self
            .row_menu
            .and_then(|fi| self.filtered.get(fi))
            .map(|&si| !Path::new(&self.store.projects[si].path).is_dir())
            .unwrap_or(false);
        let reveal_label = if missing {
            "重新定位…"
        } else {
            "在资源管理器中显示"
        };
        for (action, r) in &self.layout.row_item_rects {
            let hover = r.contains(ui.input.mouse);
            if hover {
                ui.fb.rounded_rect(*r, RADIUS_SM, BG_HOVER);
            }
            let label = match action.as_str() {
                "open" => "打开项目",
                "pack" => "打包此项目…",
                "reveal" => reveal_label,
                "remove" => "从列表移除",
                _ => "",
            };
            let col = if action == "remove" { ERR } else { TEXT_DIM };
            ui.text(r.x + 10.0, r.y + 6.0, label, FS_SM, col);
        }
    }

    fn render_create_modal(&self, ui: &mut Ui, m: CreateModalLayout) {
        // 遮罩。
        ui.fb.rect_xywh(0.0, 0.0, self.layout.w, self.layout.h, 0x000000);
        ui.fb.rounded_rect(m.panel, RADIUS_LG, BG_PANEL);
        ui.fb.round_outline(m.panel, RADIUS_LG, 1.0, BORDER_STRONG);
        ui.text(m.panel.x + 24.0, m.panel.y + 20.0, "新建项目", 16.0, TEXT);

        let ix = m.panel.x + 24.0;
        ui.text(ix, m.panel.y + 58.0, "项目名称", FS_SM, TEXT_MUTED);
        self.render_text_field(ui, m.name, &self.draft.name, "例如：MyGame", Field::Name);

        ui.text(ix, m.panel.y + 118.0, "位置（默认 E 盘，禁止 C 盘）", FS_SM, TEXT_MUTED);
        self.render_text_field(
            ui,
            m.location,
            &self.draft.location,
            "<盘符>:\\<工程目录>\\<名称>",
            Field::Location,
        );
        ui.button_named(
            m.reset_location,
            "重置",
            Btn::Ghost,
            "hub.reset_location",
            true,
        );

        ui.text(ix, m.panel.y + 180.0, "模板", FS_SM, TEXT_MUTED);
        ui.segmented_named(
            m.template_bar,
            &TEMPLATE_LABELS,
            self.draft.template,
            FS_SM,
            "hub.template",
            true,
        );

        // 项目类型说明：维度是项目属性，创建后编辑器里不可改。
        // 2026-12-14：y 从 214 挪到 236 —— 214 落在模板按钮条（200..230）里会字叠字。
        ui.text(
            ix,
            m.panel.y + 236.0,
            "2D/3D 是项目类型：2D 项目的场景视图锁定正交 2D（创建后不可改）。",
            FS_XS,
            TEXT_FAINT,
        );

        ui.text(ix, m.panel.y + 262.0, "渲染后端", FS_SM, TEXT_MUTED);
        ui.segmented_named(
            m.backend_bar,
            &BACKEND_LABELS,
            self.draft.backend,
            FS_SM,
            "hub.backend",
            true,
        );
        ui.text(
            ix,
            m.panel.y + 310.0,
            "gl 为稳定默认；vk 为实验后端，初始化失败会自动回退 gl；cpp/rust 为备选。",
            FS_XS,
            TEXT_FAINT,
        );

        if let Some(err) = &self.draft.error {
            if let Some(er) = m.error {
                ui.text(er.x, er.y + 4.0, err, FS_SM, ERR);
            }
        }

        ui.button_named(m.cancel, "取消", Btn::Ghost, "hub.create_cancel", true);
        ui.button_named(m.create, "创建并打开", Btn::Primary, "hub.create_ok", true);
    }

    fn render_open_modal(&self, ui: &mut Ui, m: OpenModalLayout) {
        ui.fb.rect_xywh(0.0, 0.0, self.layout.w, self.layout.h, 0x000000);
        ui.fb.rounded_rect(m.panel, RADIUS_LG, BG_PANEL);
        ui.fb.round_outline(m.panel, RADIUS_LG, 1.0, BORDER_STRONG);
        let title = if self.relocate_target.is_some() {
            "重新定位项目目录"
        } else {
            "打开本地项目"
        };
        ui.text(m.panel.x + 24.0, m.panel.y + 20.0, title, 16.0, TEXT);
        let ix = m.panel.x + 24.0;
        ui.text(ix, m.panel.y + 52.0, "项目目录（需包含 project.json）", FS_SM, TEXT_MUTED);
        self.render_text_field(ui, m.path, &self.open_path, "<盘符>:\\<工程目录>\\MyGame", Field::OpenPath);
        if let Some((msg, true)) = &self.toast {
            if let Some(er) = m.error {
                ui.text(er.x, er.y + 4.0, msg, FS_XS, ERR);
            }
        }
        ui.button_named(m.cancel, "取消", Btn::Ghost, "hub.open_cancel", true);
        ui.button_named(m.open, "打开", Btn::Primary, "hub.open_ok", true);
    }

    fn render_text_field(
        &self,
        ui: &mut Ui,
        r: Rect,
        value: &str,
        placeholder: &str,
        field: Field,
    ) {
        let focused = self.field == field;
        ui.fb.rounded_rect(r, RADIUS_SM, BG_INPUT);
        ui.fb.round_outline(
            r,
            RADIUS_SM,
            1.0,
            if focused { ACCENT } else { BORDER },
        );
        if value.is_empty() {
            ui.text(r.x + 10.0, r.y + 9.0, placeholder, FS_BASE, TEXT_FAINT);
        } else {
            ui.text_ellipsis(r.x + 10.0, r.y + 9.0, r.w - 20.0, value, FS_BASE, TEXT);
        }
    }

    /// 打包窗口：配置 → 进度 → 明细日志 → 成功摘要，全部在同一个面板里完成。
    ///
    /// 用户验收（2026-12-13）：顶部只读导出目录 + 「选择文件夹…」+「导出」；开始后同一窗口
    /// 显示进度条/阶段/百分比（编译期是不确定态，不伪造精确百分比）；下方是只读、可滚动、
    /// 跟随末尾的明细日志（stderr 红、带时间戳与阶段前缀）；成功给包路径/文件数/体积 +
    /// 「打开目录」「运行」，失败弹对话框列 C# `文件:行:列 CSxxxx`。
    fn render_pack_modal(&self, ui: &mut Ui, m: PackModalLayout) {
        ui.fb.rect_xywh(0.0, 0.0, self.layout.w, self.layout.h, 0x000000);
        ui.fb.rounded_rect(m.panel, RADIUS_LG, BG_PANEL);
        ui.fb.round_outline(m.panel, RADIUS_LG, 1.0, BORDER_STRONG);
        let ix = m.panel.x + 24.0;
        let py = m.panel.y;
        let running = self.pack_job.is_some();
        let done = self.pack_summary.is_some();

        // 标题 + 形态分段。
        ui.text(ix, py + 20.0, "打包项目", 16.0, TEXT);
        if running {
            ui.text_right(
                m.mode_release.x - 12.0,
                py + 26.0,
                "后台打包中…",
                FS_SM,
                WARN,
            );
        }
        ui.text(ix, py + 48.0, "形态", FS_SM, TEXT_MUTED);
        ui.button_named(
            m.mode_dev,
            "开发包",
            if self.pack_mode == PackMode::Dev {
                Btn::Primary
            } else {
                Btn::Ghost
            },
            "hub.pack.dev",
            !running,
        );
        ui.button_named(
            m.mode_release,
            "正式版",
            if self.pack_mode == PackMode::Release {
                Btn::Primary
            } else {
                Btn::Ghost
            },
            "hub.pack.release",
            !running,
        );
        ui.text(
            ix,
            py + 84.0,
            "打包对象",
            FS_SM,
            TEXT_MUTED,
        );
        ui.text_right(
            m.panel.right() - 24.0,
            py + 86.0,
            if self.pack_mode == PackMode::Release {
                "正式版=仅运行时（不带编辑器/项目中心/开发目录）"
            } else {
                "开发包=含编辑器与项目中心（内部演示/调试）"
            },
            FS_XS,
            TEXT_FAINT,
        );

        // 打包对象（只有“当前项目”一项；保留列表结构便于以后扩模板）。
        ui.text(ix, py + 84.0, "打包对象", FS_SM, TEXT_MUTED);
        let options = pack_game_options();
        let mut hover_reason: Option<&str> = None;
        for (id, r) in &m.game_cells {
            let opt = options.iter().find(|o| o.id == id);
            let selected = self.pack_game == *id;
            let disabled_release =
                self.pack_mode == PackMode::Release && opt.map(|o| !o.release_ok).unwrap_or(false);
            let hover = r.contains(ui.input.mouse);
            let fill = if selected || hover { BG_HOVER } else { BG_INPUT };
            ui.fb.rounded_rect(*r, RADIUS_SM, fill);
            ui.fb.round_outline(
                *r,
                RADIUS_SM,
                1.0,
                if selected {
                    ACCENT
                } else if disabled_release {
                    BORDER
                } else {
                    BORDER_STRONG
                },
            );
            let label = match opt {
                Some(o) => {
                    if disabled_release {
                        format!("{}（正式版不可用）", o.label)
                    } else {
                        o.label.to_string()
                    }
                }
                None => id.clone(),
            };
            let col = if disabled_release {
                TEXT_FAINT
            } else if selected {
                TEXT
            } else {
                TEXT_DIM
            };
            ui.text(r.x + 10.0, r.y + 7.0, &label, FS_SM, col);
            if disabled_release && hover {
                hover_reason = opt.and_then(|o| o.release_reason);
            }
        }

        // 导出目录：只读回显（路径只能由原生「选择文件夹…」写入）。
        ui.text(
            ix,
            py + 136.0,
            "导出文件夹（只读回显）",
            FS_SM,
            TEXT_MUTED,
        );
        self.render_readonly_field(
            ui,
            m.dir,
            &self.pack_dir,
            if self.pack_mode == PackMode::Release {
                r"<盘符>:\<工程目录>\dist（尚未选择，点右侧「选择文件夹…」）"
            } else {
                "<盘符>:\\<工程目录>\\dist_gl（尚未选择，点右侧「选择文件夹…」）"
            },
            self.pack_dir.trim().is_empty(),
        );
        ui.button_named(
            m.browse,
            "选择文件夹…",
            Btn::Ghost,
            "hub.pack.browse",
            !running,
        );
        ui.button_named(
            m.start,
            if running {
                "打包中…"
            } else if done {
                "重新导出"
            } else {
                "导出"
            },
            Btn::Primary,
            "hub.pack.start",
            !running,
        );

        // 后端：开发包可选 gl/vk；正式版固定 gl 并说明。
        if self.pack_mode == PackMode::Dev {
            ui.text(ix, py + 200.0, "后端", FS_SM, TEXT_MUTED);
            for (id, r) in &m.backend_cells {
                let selected = self.pack_backend == *id;
                ui.button_named(
                    *r,
                    if id == "gl" { "gl 稳定" } else { "vk 实验" },
                    if selected { Btn::Primary } else { Btn::Ghost },
                    &format!("hub.pack.backend.{id}"),
                    !running,
                );
            }
        } else {
            ui.text(
                ix,
                py + 182.0,
                "后端固定 gl（稳定）；正式包不携带编辑器、项目中心与开发目录。",
                FS_XS,
                TEXT_FAINT,
            );
        }

        // C# 编译方式：正式版可选 IL/机器码；开发包固定 IL（热重载/动态加载）。
        let cs_y = m.csharp_il.y;
        ui.text(ix, cs_y + 5.0, "C# 编译", FS_SM, TEXT_MUTED);
        ui.button_named(
            m.csharp_il,
            "IL 兼容（默认）",
            if self.pack_csharp_mode == "il" { Btn::Primary } else { Btn::Ghost },
            "hub.pack.csharp.il",
            !running,
        );
        ui.button_named(
            m.csharp_native,
            "机器码 NativeAOT（实验）",
            if self.pack_csharp_mode == "native" { Btn::Primary } else { Btn::Ghost },
            "hub.pack.csharp.native",
            !running && self.pack_mode == PackMode::Release,
        );
        if self.pack_mode == PackMode::Dev {
            ui.text(
                m.csharp_native.right() + 8.0,
                cs_y + 6.0,
                "开发包固定 IL",
                FS_XS,
                TEXT_FAINT,
            );
        } else if self.pack_csharp_mode == "native" {
            ui.text_right(
                m.panel.right() - 24.0,
                cs_y + 6.0,
                "实验：PoC 未接入时自动回退 IL，报告会标 fallback",
                FS_XS,
                WARN,
            );
        }

        // BECF 脚本编译方式：正式版可选字节码/Cranelift AOT；开发包固定字节码（热重载）。
        let bc_y = m.becf_bytecode.y;
        ui.text(ix, bc_y + 5.0, "BECF 编译", FS_SM, TEXT_MUTED);
        ui.button_named(
            m.becf_bytecode,
            "字节码（默认）",
            if self.pack_becf_mode == "bytecode" {
                Btn::Primary
            } else {
                Btn::Ghost
            },
            "hub.pack.becf.bytecode",
            !running,
        );
        ui.button_named(
            m.becf_native,
            "Cranelift AOT（实验）",
            if self.pack_becf_mode == "native" {
                Btn::Primary
            } else {
                Btn::Ghost
            },
            "hub.pack.becf.native",
            !running && self.pack_mode == PackMode::Release,
        );
        if self.pack_mode == PackMode::Dev {
            ui.text(
                m.becf_native.right() + 8.0,
                bc_y + 6.0,
                "开发包固定字节码",
                FS_XS,
                TEXT_FAINT,
            );
        } else if self.pack_becf_mode == "native" {
            ui.text_right(
                m.panel.right() - 24.0,
                bc_y + 6.0,
                "实验：Cranelift AOT 未接入时自动回退字节码，报告会标 fallback",
                FS_XS,
                WARN,
            );
        }

        // 错误行（校验失败 / 空目录 / 不可发布模板）。
        if let Some(er) = m.error {
            ui.text(
                er.x,
                er.y + 4.0,
                self.pack_error.as_deref().unwrap_or(""),
                FS_XS,
                ERR,
            );
        }

        // ---- 进度区：阶段文字 + 进度条 + 百分比（编译期不确定态）----
        self.render_pack_progress_area(ui, &m);

        // ---- 明细日志：只读、可滚动、跟随末尾 ----
        ui.text(
            ix,
            py + 328.0,
            &format!(
                "明细日志（只读 · 滚轮上翻 · {} 行）",
                self.pack_log.lines.len()
            ),
            FS_XS,
            TEXT_FAINT,
        );
        self.render_pack_log_panel(ui, m.log);

        // ---- 底部：状态/摘要 + 「打开目录」「运行」「关闭」----
        let (footer_text, footer_col) = if let Some(s) = self.pack_summary.as_ref() {
            (
                format!(
                    "包路径：{} · {} 个文件 · {}",
                    s.out_dir.display(),
                    s.files,
                    fmt_bytes(s.bytes)
                ),
                OK,
            )
        } else if let Some(e) = self.pack_error.as_ref() {
            (e.clone(), ERR)
        } else if running {
            let secs = self
                .pack_job
                .as_ref()
                .map(|j| j.started.elapsed().as_secs())
                .unwrap_or(0);
            (
                format!(
                    "后台运行中：{} 秒 · 阶段 {}/{} · 关窗不中断任务",
                    secs,
                    self.pack_ui_stage().max(1),
                    PACK_UI_STAGES.len()
                ),
                TEXT_MUTED,
            )
        } else {
            (
                "选好导出文件夹后点「导出」；打包在后台线程跑，界面不会卡。".to_string(),
                TEXT_FAINT,
            )
        };
        ui.text_ellipsis(
            m.footer.x,
            m.footer.y + 3.0,
            m.footer.w,
            &footer_text,
            FS_XS,
            footer_col,
        );

        ui.button_named(m.cancel, "关闭", Btn::Ghost, "hub.pack.cancel", true);
        let exe_ok = self
            .pack_summary
            .as_ref()
            .map(|s| self.pack_exe_path(&s.out_dir).is_some())
            .unwrap_or(false);
        ui.button_named(m.run, "运行", Btn::Ghost, "hub.pack.run", done && exe_ok);
        ui.button_named(
            m.open_dir,
            "打开目录",
            Btn::Ghost,
            "hub.pack.dir",
            done && self.pack_summary.as_ref().map(|s| s.out_dir.is_dir()).unwrap_or(false),
        );

        // 置灰项悬停原因（跟随鼠标，限制在面板内）。
        if let Some(reason) = hover_reason {
            let tw = ui.text_w(reason, FS_XS) + 20.0;
            let tx = (ui.input.mouse.x + 14.0).min(m.panel.right() - tw - 8.0);
            let ty = (ui.input.mouse.y + 16.0).min(m.panel.bottom() - 40.0);
            let tr = Rect::new(tx, ty, tw, 28.0);
            ui.fb.rounded_rect(tr, RADIUS_SM, BG_RAISED);
            ui.fb.round_outline(tr, RADIUS_SM, 1.0, WARN);
            ui.text(tr.x + 10.0, tr.y + 8.0, reason, FS_XS, WARN);
        }
    }

    /// 进度区：五阶段文字 + 进度条 + 百分比。
    ///
    /// `PackSink` 只有粗阶段（`stage(index,total,label)`，没有细粒度百分比），所以：
    /// * 阶段进度按「已完成阶段/总阶段」换算，标注为“阶段进度”；
    /// * 编译/装配这类长阶段一律走**不确定态**动画 + 已用时长，绝不伪造精确百分比。
    fn render_pack_progress_area(&self, ui: &mut Ui, m: &PackModalLayout) {
        let total_stages = PACK_UI_STAGES.len();
        let ui_stage = self.pack_ui_stage();
        let running = self.pack_job.is_some();
        let stage_label = PACK_UI_STAGES[(ui_stage.max(1) - 1).min(total_stages - 1)];
        let elapsed = self
            .pack_job
            .as_ref()
            .map(|j| j.started.elapsed())
            .unwrap_or_default();
        let stage_elapsed = self
            .pack_job
            .as_ref()
            .map(|j| j.stage_started.elapsed())
            .unwrap_or_default();
        // 编译正式版 / 装配产物两个长阶段：无精确进度。
        let indeterminate =
            running && matches!(ui_stage, 2 | 3 | 4) && stage_elapsed.as_secs() >= 3;

        ui.text(
            m.stage.x,
            m.stage.y,
            &if running {
                format!("阶段 {ui_stage}/{total_stages} · {stage_label}")
            } else if self.pack_summary.is_some() {
                format!("阶段 {total_stages}/{total_stages} · 完成")
            } else if self.pack_error.is_some() {
                format!("上次未完成（阶段 {}/{} {stage_label}）", ui_stage.max(1), total_stages)
            } else {
                "尚未开始（点「导出」）".to_string()
            },
            FS_SM,
            if running { TEXT } else { TEXT_MUTED },
        );
        let right = if !running {
            if self.pack_summary.is_some() {
                "100%".to_string()
            } else {
                String::new()
            }
        } else if indeterminate {
            format!("编译中 · 已用 {} 秒（无精确百分比）", stage_elapsed.as_secs())
        } else {
            format!(
                "阶段进度 {:.0}% · 已用 {} 秒",
                (ui_stage as f32 / total_stages as f32) * 100.0,
                elapsed.as_secs()
            )
        };
        ui.text_right(m.stage.right(), m.stage.y, &right, FS_SM, TEXT_MUTED);

        // 进度条。
        ui.fb.rounded_rect(m.bar, 6.0, BG_INPUT);
        ui.fb.round_outline(m.bar, 6.0, 1.0, BORDER);
        let frac = if !running && self.pack_summary.is_some() {
            1.0
        } else {
            (ui_stage as f32 / total_stages as f32).clamp(0.0, 1.0)
        };
        if indeterminate {
            // 不确定态：一段 28% 宽的高亮在轨道上来回移动（不表示真实百分比）。
            let seg = (m.bar.w * 0.28).max(24.0);
            let period = 1400.0_f32;
            let t = (elapsed.as_millis() % period as u128) as f32 / period;
            let travel = (m.bar.w - seg).max(0.0);
            let phase = if t < 0.5 { t * 2.0 } else { (1.0 - t) * 2.0 };
            let x = m.bar.x + travel * phase;
            // 先把已完成的阶段画成实色，再叠不确定段。
            if frac > 0.0 {
                let fw = (m.bar.w * frac).max(4.0);
                ui.fb
                    .rounded_rect(Rect::new(m.bar.x, m.bar.y, fw, m.bar.h), 6.0, ACCENT_DIM);
            }
            ui.fb
                .rounded_rect(Rect::new(x, m.bar.y, seg, m.bar.h), 6.0, ACCENT);
        } else if frac > 0.0 {
            let fw = (m.bar.w * frac).max(4.0);
            ui.fb
                .rounded_rect(Rect::new(m.bar.x, m.bar.y, fw, m.bar.h), 6.0, ACCENT);
        }
    }

    /// 明细日志面板：只读、可滚动、默认跟随末尾；stderr 红色。
    fn render_pack_log_panel(&self, ui: &mut Ui, r: Rect) {
        ui.fb.rounded_rect(r, RADIUS_SM, BG_INPUT);
        ui.fb.round_outline(r, RADIUS_SM, 1.0, BORDER);
        let visible = ((r.h - 12.0) / PACK_LOG_LINE_H).floor().max(1.0) as usize;
        let total = self.pack_log.lines.len();
        let from_bottom = self.pack_log.from_bottom.min(total);
        let end = total - from_bottom;
        let start = end.saturating_sub(visible);
        let max_w = r.w - 24.0;
        for (i, line) in self.pack_log.lines.iter().skip(start).take(end - start).enumerate() {
            let text = format!("[{}] [{}] {}", line.ts, line.stage, line.text);
            ui.text_ellipsis(
                r.x + 10.0,
                r.y + 6.0 + i as f32 * PACK_LOG_LINE_H,
                max_w,
                &text,
                FS_XS,
                if line.is_err { ERR } else { TEXT_MUTED },
            );
        }
        if total == 0 {
            ui.text(
                r.x + 10.0,
                r.y + 6.0,
                "等待打包输出（stdout/stderr 会逐行出现在这里）…",
                FS_XS,
                TEXT_FAINT,
            );
        }
        // 滚动条 / 跟随提示。
        if total > visible {
            let frac = if total > visible {
                (start as f32 / (total - visible) as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let bar_h = (r.h * (visible as f32 / total as f32)).max(24.0);
            let bar_y = r.y + (r.h - bar_h) * frac;
            ui.fb.rounded_rect(
                Rect::new(r.right() - 6.0, bar_y, 3.0, bar_h),
                2.0,
                BORDER_STRONG,
            );
            if from_bottom == 0 {
                ui.text_right(
                    r.right() - 12.0,
                    r.bottom() - 14.0,
                    "跟随末尾",
                    FS_XS,
                    TEXT_FAINT,
                );
            } else {
                ui.text_right(
                    r.right() - 12.0,
                    r.bottom() - 14.0,
                    &format!("上翻 {from_bottom} 行（滚回底部恢复跟随）"),
                    FS_XS,
                    WARN,
                );
            }
        }
    }

    /// 只读字段：背景/边框与输入框一致，但不可聚焦、不给光标，只做回显。
    fn render_readonly_field(
        &self,
        ui: &mut Ui,
        r: Rect,
        value: &str,
        placeholder: &str,
        empty: bool,
    ) {
        ui.fb.rounded_rect(r, RADIUS_SM, BG_INPUT);
        ui.fb.round_outline(r, RADIUS_SM, 1.0, if empty { BORDER } else { BORDER_STRONG });
        if value.trim().is_empty() {
            ui.text_ellipsis(r.x + 10.0, r.y + 9.0, r.w - 20.0, placeholder, FS_BASE, TEXT_FAINT);
        } else {
            ui.text_ellipsis(r.x + 10.0, r.y + 9.0, r.w - 20.0, value, FS_BASE, TEXT_DIM);
        }
        // 只读标识（右上角小锁），避免用户以为能敲进去。
        ui.text_right(r.right() - 8.0, r.y + 10.0, "只读", FS_XS, TEXT_FAINT);
    }


    /// 打包结果对话框：成功给「打开目录 / 运行」，失败必列 C# `文件:行:列 CSxxxx`。
    fn render_pack_result(&self, ui: &mut Ui, m: PackResultLayout) {
        ui.fb.rect_xywh(0.0, 0.0, self.layout.w, self.layout.h, 0x000000);
        ui.fb.rounded_rect(m.panel, RADIUS_LG, BG_PANEL);
        ui.fb.round_outline(m.panel, RADIUS_LG, 1.0, BORDER_STRONG);
        let ix = m.panel.x + 24.0;
        let py = m.panel.y;

        let Some(res) = self.pack_result.as_ref() else {
            return;
        };
        ui.text(
            ix,
            py + 18.0,
            &res.headline,
            16.0,
            if res.ok { OK } else { ERR },
        );
        if let Some(log) = &res.log_file {
            ui.text_right(
                m.panel.right() - 24.0,
                py + 22.0,
                &format!("完整日志：{}", log.display()),
                FS_XS,
                TEXT_FAINT,
            );
        }
        for (i, line) in res.info.iter().take(3).enumerate() {
            ui.text_ellipsis(
                ix,
                py + 50.0 + i as f32 * 18.0,
                m.panel.w - 48.0,
                line,
                FS_SM,
                if i == 0 && !res.ok { ERR } else { TEXT_MUTED },
            );
        }

        // 明细（C# 诊断 + 日志尾部）：统一滚动。
        ui.fb.rounded_rect(m.list, RADIUS_SM, BG_INPUT);
        ui.fb.round_outline(m.list, RADIUS_SM, 1.0, BORDER);
        let visible = self.pack_result_visible_lines();
        let max_scroll = (res.detail.len() as f32 - visible as f32).max(0.0);
        let scroll = res.scroll.clamp(0.0, max_scroll);
        let start = scroll as usize;
        let max_w = m.list.w - 24.0;
        for (i, line) in res.detail.iter().skip(start).take(visible).enumerate() {
            let y = m.list.y + 6.0 + i as f32 * PACK_LINE_H;
            let (col, px) = match line.kind {
                PackLineKind::Header => (TEXT_DIM, FS_SM),
                PackLineKind::Text => (TEXT_MUTED, FS_XS),
                PackLineKind::Err => (ERR, FS_XS),
            };
            ui.text_ellipsis(m.list.x + 10.0, y, max_w, &line.text, px, col);
        }
        if res.detail.is_empty() {
            ui.text(m.list.x + 10.0, m.list.y + 6.0, "（无明细）", FS_XS, TEXT_FAINT);
        }
        // 滚动条（有溢出时才画）。
        if max_scroll > 0.0 {
            let frac = (scroll / max_scroll).clamp(0.0, 1.0);
            let bar_h = (m.list.h * (visible as f32 / res.detail.len() as f32)).max(24.0);
            let bar_y = m.list.y + (m.list.h - bar_h) * frac;
            ui.fb.rounded_rect(
                Rect::new(m.list.right() - 6.0, bar_y, 3.0, bar_h),
                2.0,
                BORDER_STRONG,
            );
        }

        let dir_ok = res.out_dir.as_ref().map(|d| d.is_dir()).unwrap_or(false);
        let log_ok = res.log_file.as_ref().map(|f| f.is_file()).unwrap_or(false);
        ui.button_named(m.close, "关闭", Btn::Ghost, "hub.packr.close", true);
        ui.button_named(m.log_btn, "打开日志", Btn::Ghost, "hub.packr.log", log_ok);
        ui.button_named(
            m.open_dir,
            "打开目录",
            Btn::Ghost,
            "hub.packr.dir",
            dir_ok,
        );
        ui.text_ellipsis(
            m.panel.x + 24.0,
            m.close.y + 10.0,
            (m.open_dir.x - m.panel.x - 32.0).max(120.0),
            "按「文件:行:列」改完 C# 脚本后回窗口点「导出」重试",
            FS_XS,
            TEXT_FAINT,
        );
    }
}

// ---------- 自由函数 ----------

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 任务内相对时间 `mm:ss`（日志行时间戳用）。
fn fmt_elapsed(d: std::time::Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}", s / 60, s % 60)
}

/// 字节数 → `12.3 MB`。
fn fmt_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let f = b as f64;
    if f >= GB {
        format!("{:.2} GB", f / GB)
    } else if f >= MB {
        format!("{:.1} MB", f / MB)
    } else if f >= KB {
        format!("{:.0} KB", f / KB)
    } else {
        format!("{b} B")
    }
}

/// 统计目录里的文件数与总字节（打包成功后显示产物规模；深度限 8，防符号链接环）。
fn dir_stats(dir: &Path) -> (usize, u64) {
    fn walk(dir: &Path, depth: usize, files: &mut usize, bytes: &mut u64) {
        if depth > 8 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                walk(&e.path(), depth + 1, files, bytes);
            } else if m.is_file() {
                *files += 1;
                *bytes += m.len();
            }
        }
    }
    let mut files = 0usize;
    let mut bytes = 0u64;
    walk(dir, 0, &mut files, &mut bytes);
    (files, bytes)
}

/// `pack.rs` 的粗阶段（1 C# 预检 / 2 编译 / 3 装配）→ UI 五阶段编号。
fn ui_stage_for_pack_stage(index: usize) -> usize {
    match index {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 3,
    }
}

/// 日志里出现这些字样 → 认为进入「清理/校验」阶段（pack.rs 没有该阶段，只能推导）。
fn looks_like_cleanup_or_verify(line: &str) -> bool {
    const KEYS: [&str; 8] = [
        "清理", "校验", "verify", "Verify", "strip", "Strip", "回滚", "rollback",
    ];
    KEYS.iter().any(|k| line.contains(k))
}

fn dir_mtime_secs(p: &Path) -> u64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 清洗项目名里的非法文件名字符。
fn sanitize_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out.trim().trim_matches('.').to_string()
}

/// 拒绝 C 盘（大小写不敏感）。仅拦截 `C:\` / `C:/` 前缀；其他盘放行。
fn is_on_c_drive(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/')
        && b[0].to_ascii_uppercase() == b'C'
}

/// 相对时间：刚刚 / N 分钟前 / N 小时前 / N 天前 / 日期。
fn format_relative(now: u64, then: u64) -> String {
    if then == 0 {
        return "从未".to_string();
    }
    let d = now.saturating_sub(then);
    if d < 60 {
        "刚刚".to_string()
    } else if d < 3600 {
        format!("{} 分钟前", d / 60)
    } else if d < 86400 {
        format!("{} 小时前", d / 3600)
    } else if d < 86400 * 30 {
        format!("{} 天前", d / 86400)
    } else {
        let (y, m, day) = civil_from_days((then / 86400) as i64);
        format!("{y:04}-{m:02}-{day:02}")
    }
}

/// 公历日期（Howard Hinnant 算法），把 Unix 天数转成 (年,月,日)。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as i64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn test_root() -> PathBuf {
        let base = std::env::var("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default().join("target").join("tmp"));
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let p = base.join(format!(
            "hub_test_{}_{}_{}",
            std::process::id(),
            n,
            now_unix_secs()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn click_center(hub: &mut Hub, r: Rect) {
        hub.click_at(r.center().x, r.center().y);
    }

    /// pivot 项目级默认：新项目写 `[0.5,0.5]`（Unity 口径），旧清单缺字段读 `[0,1]` 且不改文件。
    #[test]
    fn ui_pivot_default_new_vs_legacy_project() {
        let root = test_root();
        // 新项目
        let dir = seed_project(&root, "new_proj", "gl", 1);
        let m = ProjectManifest::load(&dir).expect("清单应可读");
        assert_eq!(m.ui_pivot(), UI_PIVOT_NEW_PROJECT);
        let text = std::fs::read_to_string(dir.join(PROJECT_MANIFEST_NAME)).unwrap();
        assert!(text.contains("\"ui_pivot\""), "新项目应落盘 ui_pivot");

        // 旧项目：手写一份没有 ui_pivot 的清单（v1 老格式）
        let old = root.join("old_proj");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(
            old.join(PROJECT_MANIFEST_NAME),
            "{\"schema\":\"becf.project/v1\",\"name\":\"old_proj\",\"path\":\"\",\
             \"template\":\"empty\",\"backend\":\"gl\",\"engine_version\":\"0.1.0\",\"created_at\":1}",
        )
        .unwrap();
        let m = ProjectManifest::load(&old).expect("旧清单应可读");
        assert_eq!(m.ui_pivot(), UI_PIVOT_LEGACY, "旧项目保持左上 pivot");
        let after = std::fs::read_to_string(old.join(PROJECT_MANIFEST_NAME)).unwrap();
        assert!(!after.contains("ui_pivot"), "读旧项目不应静默回写");

        // 字符串/对象写法也收
        std::fs::write(
            old.join(PROJECT_MANIFEST_NAME),
            "{\"schema\":\"becf.project/v1\",\"name\":\"old_proj\",\"ui_pivot\":\"0.5, 0.5\"}",
        )
        .unwrap();
        assert_eq!(ProjectManifest::load(&old).unwrap().ui_pivot(), [0.5, 0.5]);
        std::fs::write(
            old.join(PROJECT_MANIFEST_NAME),
            "{\"schema\":\"becf.project/v1\",\"name\":\"old_proj\",\"ui_pivot\":{\"x\":0.5,\"y\":0.5}}",
        )
        .unwrap();
        assert_eq!(ProjectManifest::load(&old).unwrap().ui_pivot(), [0.5, 0.5]);
    }

    fn seed_project(root: &Path, name: &str, backend: &str, last: u64) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let m = ProjectManifest::new(
            name.to_string(),
            dir.to_string_lossy().into_owned(),
            "empty".into(),
            backend.into(),
            last,
        );
        m.save(&dir).unwrap();
        dir
    }

    #[test]
    fn layout_is_bounded_and_modal_centered() {
        let root = test_root();
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.prepare(1280.0, 800.0);
        let l = &hub.layout;
        assert!(l.x >= 24.0);
        assert!(l.cw <= 980.0);
        assert!(l.search.right() <= l.x + l.cw + 1.0);
        assert!(l.new_btn.right() <= l.x + l.cw + 1.0);

        hub.open_create();
        hub.prepare(1280.0, 800.0);
        let m = hub.layout.create.clone().unwrap();
        assert!(m.panel.x >= 0.0 && m.panel.right() <= 1280.0);
        assert!(m.panel.y >= 0.0 && m.panel.bottom() <= 800.0);
        assert_eq!(m.template_cells.len(), TEMPLATES.len());
        assert_eq!(m.backend_cells.len(), BACKENDS.len());
    }

    #[test]
    fn store_roundtrip_and_upsert_preserves_star() {
        let root = test_root();
        let path = root.join("projects.json");
        let mut store = ProjectStore::default();
        store.version = STORE_SCHEMA_VERSION;
        store.upsert(ProjectRecord {
            name: "A".into(),
            path: r"D:\projects\A".into(),
            backend: "gl".into(),
            template: "2d".into(),
            created_at: 1,
            last_opened: 10,
            starred: true,
        });
        store.touch_opened(r"D:\projects\A", 11);
        store.save(&path).unwrap();

        let loaded = ProjectStore::load(&path);
        assert_eq!(loaded.projects.len(), 1);
        assert_eq!(loaded.last_opened.as_deref(), Some(r"D:\projects\A"));
        assert!(loaded.projects[0].starred);

        // 同路径 upsert 不丢收藏。
        let mut again = loaded;
        again.upsert(ProjectRecord {
            name: "A2".into(),
            path: r"D:\projects\a".into(), // 大小写不同
            backend: "vk".into(),
            template: "3d".into(),
            created_at: 1,
            last_opened: 12,
            starred: false,
        });
        assert_eq!(again.projects.len(), 1);
        assert!(again.projects[0].starred);
        assert_eq!(again.projects[0].name, "A2");
    }

    #[test]
    fn create_project_click_sequence_writes_manifest_and_opens() {
        let root = test_root();
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.prepare(1280.0, 800.0);

        // 1) 点“新项目”打开对话框。
        let new_btn = hub.layout.new_btn;
        click_center(&mut hub, new_btn);
        assert!(hub.create_open);
        hub.prepare(1280.0, 800.0);

        // 2) 名称输入（先点名称框聚焦）。
        let name_r = hub.layout.create.as_ref().unwrap().name;
        click_center(&mut hub, name_r);
        hub.type_text("DemoProj");
        assert_eq!(hub.draft.name, "DemoProj");
        // 位置随名称联动到 projects 根。
        assert!(hub.draft.location.ends_with("DemoProj"));

        // 3) 选 3D 模板（第 3 格，下标 2）。
        let tcell = hub.layout.create.as_ref().unwrap().template_cells[2];
        click_center(&mut hub, tcell);
        assert_eq!(hub.draft.template, 2);

        // 4) 后端选 vk（下标 1）。
        let bcell = hub.layout.create.as_ref().unwrap().backend_cells[1];
        click_center(&mut hub, bcell);
        assert_eq!(hub.draft.backend, 1);

        // 5) 点“创建并打开”。
        let ok = hub.layout.create.as_ref().unwrap().create;
        let outcome = hub
            .click_at(ok.center().x, ok.center().y)
            .expect("应返回打开结果");
        let HubOutcome::OpenProject { path, backend } = outcome else {
            panic!("期望 OpenProject");
        };
        assert_eq!(backend, "vk");
        assert!(path.is_dir());
        let manifest = ProjectManifest::load(&path).expect("project.json 应存在");
        assert_eq!(manifest.name, "DemoProj");
        assert_eq!(manifest.template, "3d");
        assert_eq!(manifest.backend, "vk");

        // projects.json 已持久化。
        let store = ProjectStore::load(&root.join("user").join(PROJECTS_STORE_NAME));
        assert_eq!(store.projects.len(), 1);
        assert_eq!(store.projects[0].name, "DemoProj");

        // 2026-12-12：新建项目要同时落构建模板清单，否则「新建 → 构建」断链。
        let build = path.join("build.json");
        assert!(build.is_file(), "新建项目应生成 build.json");
        let b = becf_json::parse(&std::fs::read_to_string(&build).unwrap()).unwrap();
        assert_eq!(b.get("schema").and_then(Json::as_str), Some("becf.build/v1"));
        assert_eq!(b.get("game").and_then(Json::as_str), Some("3d"));
        assert_eq!(b.get("backend").and_then(Json::as_str), Some("vk"));
        assert!(path.join("scripts").is_dir(), "新建项目应生成 scripts 目录");
    }

    #[test]
    fn pack_request_project_mode_uses_project_script() {
        let root = test_root();
        let proj = seed_project(&root, "PackMe", "gl", 100);
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.store.upsert(ProjectRecord {
            name: "PackMe".into(),
            path: proj.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 900,
            starred: false,
        });
        hub.set_pack_dir("E:\\_becf_pack_test".into());
        hub.select_pack_game("project");
        let req = hub
            .build_pack_request()
            .expect("应构造出按项目打包的请求");
        assert_eq!(req.game_id, "project");
        assert!(req
            .script
            .to_string_lossy()
            .ends_with("pack-project.ps1"));
        assert!(req.args.iter().any(|a| a == "-Project"));
        assert!(req
            .args
            .iter()
            .any(|a| a.ends_with("PackMe")));
    }

    #[test]
    fn open_existing_row_updates_last_opened() {
        let root = test_root();
        let proj = seed_project(&root, "Existing", "gl", 100);
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        // 预置一条记录。
        hub.store.upsert(ProjectRecord {
            name: "Existing".into(),
            path: proj.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 100,
            starred: false,
        });
        hub.set_clock(500);
        hub.prepare(1280.0, 800.0);
        assert_eq!(hub.visible_count(), 1);

        let row = hub.layout.rows[0].row;
        let outcome = hub
            .click_at(row.center().x, row.center().y)
            .expect("点行应打开");
        let HubOutcome::OpenProject { path, backend } = outcome else {
            panic!("点行应返回 OpenProject");
        };
        assert_eq!(path, proj);
        assert_eq!(backend, "gl");
        assert_eq!(hub.store.projects[0].last_opened, 500);
    }

    #[test]
    fn missing_path_can_be_removed_and_relocated() {
        let root = test_root();
        let missing = root.join("ghost");
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.store.upsert(ProjectRecord {
            name: "Ghost".into(),
            path: missing.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 1,
            starred: false,
        });
        hub.prepare(1280.0, 800.0);
        let rr = hub.layout.rows[0].clone();
        assert!(rr.remove.is_some(), "缺失行应有移除按钮");
        assert!(rr.relocate.is_some(), "缺失行应有定位按钮");

        // 点“移除”：列表清空，磁盘不删（本就不存在）。
        let remove = rr.remove.unwrap();
        hub.click_at(remove.center().x, remove.center().y);
        assert_eq!(hub.project_count(), 0);

        // 重新加回，测“定位”打开模态。
        hub.store.upsert(ProjectRecord {
            name: "Ghost".into(),
            path: missing.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 1,
            starred: false,
        });
        hub.prepare(1280.0, 800.0);
        let relocate = hub.layout.rows[0].relocate.unwrap();
        hub.click_at(relocate.center().x, relocate.center().y);
        assert!(hub.is_open_modal());
        assert_eq!(hub.relocate_target, Some(0));
    }

    #[test]
    fn search_filters_by_name_and_path() {
        let root = test_root();
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        for (name, path) in [
            ("Alpha", r"D:\projects\alpha"),
            ("Beta", r"D:\projects\beta"),
            ("DemoTwo", r"D:\projects\demo2"),
        ] {
            hub.store.upsert(ProjectRecord {
                name: name.into(),
                path: path.into(),
                backend: "gl".into(),
                template: "empty".into(),
                created_at: 1,
                last_opened: 1,
                starred: false,
            });
        }
        hub.prepare(1280.0, 800.0);
        assert_eq!(hub.visible_count(), 3);

        hub.set_search("demo2".into());
        hub.prepare(1280.0, 800.0);
        assert_eq!(hub.visible_count(), 1);
        // RowLayout.filtered 是“过滤后列表的位置”，唯一命中行位置为 0；
        // 其对应的存储下标通过 Hub::filtered[0] 取得（应为 2）。
        assert_eq!(hub.layout.rows[0].filtered, 0);
        assert_eq!(hub.filtered[0], 2);

        hub.set_search("D:\\projects\\beta".into());
        hub.prepare(1280.0, 800.0);
        assert_eq!(hub.visible_count(), 1);
    }

    #[test]
    fn star_toggle_persists_and_sorts_first() {
        let root = test_root();
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        for (name, last) in [("A", 100u64), ("B", 200)] {
            hub.store.upsert(ProjectRecord {
                name: name.into(),
                path: format!(r"D:\projects\{name}"),
                backend: "gl".into(),
                template: "empty".into(),
                created_at: 1,
                last_opened: last,
                starred: false,
            });
        }
        hub.prepare(1280.0, 800.0);
        // 默认按最近打开：B 在前。
        assert_eq!(hub.filtered[0], 1);
        // 点第一行（B）的星。
        let star = hub.layout.rows[0].star;
        hub.click_at(star.center().x, star.center().y);
        assert!(hub.store.projects[1].starred);
        hub.prepare(1280.0, 800.0);
        // 收藏的 B 仍在第一（且排序稳定）。
        assert_eq!(hub.filtered[0], 1);
        // 持久化文件存在且 starred=true。
        let loaded = ProjectStore::load(&root.join("user").join(PROJECTS_STORE_NAME));
        assert!(loaded.projects.iter().any(|p| p.starred));
    }

    #[test]
    fn c_drive_rejected_and_relative_time() {
        assert!(is_on_c_drive(r"C:\Users\me\proj"));
        assert!(is_on_c_drive("c:/x"));
        assert!(!is_on_c_drive(r"D:\projects\x"));
        assert!(!is_on_c_drive(r"D:\x"));

        assert_eq!(format_relative(1000, 990), "刚刚");
        assert_eq!(format_relative(1000, 900), "1 分钟前");
        assert_eq!(format_relative(100000, 1000), "1 天前");
        assert_eq!(format_relative(0, 0), "从未");
    }

    #[test]
    fn frame_renders_list_missing_row_and_create_modal() {
        // 真实 Framebuffer + 系统字体走一遍渲染路径（不依赖窗口/GL），
        // 主要防止布局/文本/模态绘制在运行期 panic。
        let root = test_root();
        let existing = seed_project(&root, "Rendered", "gl", 100);
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.store.upsert(ProjectRecord {
            name: "Rendered".into(),
            path: existing.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "3d".into(),
            created_at: 1,
            last_opened: 100,
            starred: true,
        });
        hub.store.upsert(ProjectRecord {
            name: "Ghost".into(),
            path: root.join("missing").to_string_lossy().into_owned(),
            backend: "vk".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 50,
            starred: false,
        });

        let mut fb = Framebuffer::new(1280, 800);
        let mut font = FontSet::load_system();
        let input = Input::new();
        let mut ui_state = UiState::new();

        ui_state.begin();
        let out = hub.frame(&mut fb, &mut font, &input, &mut ui_state);
        assert!(matches!(out, HubOutcome::Continue));
        assert_eq!(hub.visible_count(), 2);

        // 打开新建模态再画一帧。
        hub.open_create();
        ui_state.begin();
        let out = hub.frame(&mut fb, &mut font, &input, &mut ui_state);
        assert!(matches!(out, HubOutcome::Continue));
        assert!(hub.is_create_open());
    }

    // ---------- 打包对话框 ----------

    #[test]
    fn pack_eligibility_table_only_has_current_project() {
        let opts = pack_game_options();
        assert_eq!(opts.len(), 1);
        let proj = opts.iter().find(|o| o.id == "project").unwrap();
        assert!(proj.release_ok, "按项目打包读项目 build.json，可出正式版");
        assert!(proj.release_reason.is_none());
    }

    #[test]
    fn release_and_dev_pack_request_args_and_c_drive_guard() {
        let root = test_root();
        let proj = seed_project(&root, "Demo", "gl", 100);
        let out = root.join("release_out");
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.store.upsert(ProjectRecord {
            name: "Demo".into(),
            path: proj.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 100,
            starred: false,
        });
        hub.set_pack_dry_run(true);

        // 默认正式版：当前项目 + dist。
        hub.open_pack(None);
        assert!(hub.is_pack_open());
        assert_eq!(hub.pack_mode(), PackMode::Release);
        assert_eq!(hub.pack_game(), "project");
        assert!(hub.pack_dir().ends_with("dist"));

        hub.set_pack_dir(out.to_string_lossy().into_owned());
        let req = hub.start_pack().expect("正式版当前项目应可构造请求");
        assert_eq!(req.mode, PackMode::Release);
        assert_eq!(req.game_id, "project");
        assert_eq!(req.backend, "gl");
        assert!(req.script.ends_with("pack-project.ps1"));
        assert!(req.args.contains(&"-OutDir".to_string()));
        assert!(req.args.contains(&out.to_string_lossy().into_owned()));
        assert!(req.args.contains(&"-Backend".to_string()));
        assert_eq!(hub.last_pack_request().unwrap().target_dir, out);

        // 切开发包：默认 gl，可切 vk，追加 -FullBuild。
        hub.set_pack_mode(PackMode::Dev);
        assert_eq!(hub.pack_mode(), PackMode::Dev);
        assert_eq!(hub.pack_backend(), "gl");
        hub.set_pack_backend("vk");
        assert_eq!(hub.pack_backend(), "vk");
        let dev_out = root.join("dev_out");
        hub.set_pack_dir(dev_out.to_string_lossy().into_owned());
        let req = hub.start_pack().expect("开发包应可构造请求");
        assert_eq!(req.mode, PackMode::Dev);
        assert!(req.script.ends_with("pack-project.ps1"));
        assert!(req.args.contains(&"-Backend".to_string()));
        assert!(req.args.contains(&"vk".to_string()));
        assert!(req.args.contains(&"-FullBuild".to_string()));

        // C 盘目标一律拒绝（两种形态）。
        hub.set_pack_mode(PackMode::Release);
        hub.set_pack_dir(r"C:\Users\me\out".to_string());
        assert!(hub.start_pack().is_err());
        assert!(hub.pack_error().unwrap_or("").contains("C 盘"));
    }

    #[test]
    fn pack_click_sequence_open_switch_select_type_start_cancel() {
        let root = test_root();
        let proj = seed_project(&root, "DemoClick", "gl", 100);
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.store.upsert(ProjectRecord {
            name: "DemoClick".into(),
            path: proj.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 100,
            starred: false,
        });
        hub.set_pack_dry_run(true);
        hub.prepare(1280.0, 800.0);

        // 顶部“打包”按钮打开对话框。
        let pack_btn = hub.layout.pack_btn;
        click_center(&mut hub, pack_btn);
        assert!(hub.is_pack_open());
        hub.prepare(1280.0, 800.0);
        let m = hub.layout.pack.clone().unwrap();
        assert!(m.panel.x >= 0.0 && m.panel.right() <= 1280.0);
        assert!(m.panel.y >= 0.0 && m.panel.bottom() <= 800.0);
        assert_eq!(m.game_cells.len(), 1);
        assert!(m.backend_cells.is_empty(), "正式版不渲染可点后端");

        // 切到开发包：出现 gl/vk 两个后端格。
        click_center(&mut hub, m.mode_dev);
        assert_eq!(hub.pack_mode(), PackMode::Dev);
        hub.prepare(1280.0, 800.0);
        let m = hub.layout.pack.clone().unwrap();
        assert_eq!(m.backend_cells.len(), 2);

        // 选 vk。
        let vk = m.backend_cells[1].1;
        click_center(&mut hub, vk);
        assert_eq!(hub.pack_backend(), "vk");

        // 目标目录：只读回显 —— 点击不会聚焦、键入/退格都不改内容。
        click_center(&mut hub, m.dir);
        for _ in 0..8 {
            hub.backspace();
        }
        hub.type_text("D:\\hacked");
        assert!(hub.pack_dir().ends_with("dist_gl") || hub.pack_dir().ends_with("dist"));
        // 路径只能由原生对话框（browse_pack_dir）或宿主 set_pack_dir 写入。
        let dir = root.join("click_out");
        hub.set_pack_dir(dir.to_string_lossy().into_owned());

        // 开始打包：记录请求（dry-run 不 spawn、不起线程）。
        let start = m.start;
        click_center(&mut hub, start);
        let req = hub.last_pack_request().expect("应记录打包请求");
        assert_eq!(req.mode, PackMode::Dev);
        assert_eq!(req.backend, "vk");
        assert_eq!(req.target_dir, dir);
        assert!(!hub.pack_running(), "dry-run 不应真的起后台线程");
        assert!(req.project_root.is_some(), "请求要带项目根给 run_pack");

        // 取消关闭。
        hub.prepare(1280.0, 800.0);
        let cancel = hub.layout.pack.as_ref().unwrap().cancel;
        click_center(&mut hub, cancel);
        assert!(!hub.is_pack_open());
    }

    #[test]
    fn pack_row_menu_opens_with_current_project() {
        let root = test_root();
        let proj = seed_project(&root, "Demo", "gl", 100);
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.store.upsert(ProjectRecord {
            name: "Demo".into(),
            path: proj.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 100,
            starred: false,
        });
        hub.prepare(1280.0, 800.0);

        // 打开行 ⋯ 菜单。
        let menu = hub.layout.rows[0].menu;
        click_center(&mut hub, menu);
        hub.prepare(1280.0, 800.0);
        let pack_rect = hub
            .layout
            .row_item_rects
            .iter()
            .find(|(a, _)| a == "pack")
            .map(|(_, r)| *r)
            .expect("行菜单必须有“打包此项目”");
        click_center(&mut hub, pack_rect);

        assert!(hub.is_pack_open());
        assert_eq!(hub.pack_game(), "project");
        assert_eq!(hub.pack_mode(), PackMode::Release);
        assert!(hub.pack_error().is_none());
    }

    /// 造一个"后台任务"（通道由测试自己发消息），省掉真跑 cargo。
    fn fake_pack_job(hub: &mut Hub, out: PathBuf, mode: PackMode) -> mpsc::Sender<PackMsg> {
        let (tx, rx) = mpsc::channel();
        hub.pack_job = Some(PackJob {
            rx,
            started: Instant::now(),
            mode,
            out_dir: out,
            stage: 0,
            total: crate::pack::STAGE_TOTAL,
            stage_label: String::new(),
            ui_stage: 0,
            stage_started: Instant::now(),
        });
        hub.pack_log.clear();
        hub.pack_summary = None;
        hub.pack_open = true;
        tx
    }

    #[test]
    fn pack_poll_collects_stage_logs_and_failure_dialog_has_cs_diag() {
        let root = test_root();
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        let out = root.join("dist");
        let tx = fake_pack_job(&mut hub, out.clone(), PackMode::Release);
        tx.send(PackMsg::Stage {
            index: 1,
            total: crate::pack::STAGE_TOTAL,
            label: "C# 脚本预检查".to_string(),
        })
        .unwrap();
        tx.send(PackMsg::Log {
            line: "C# 预检查：1 个文件，1 条诊断".to_string(),
            is_err: false,
        })
        .unwrap();
        // run_pack 的真实诊断格式：`[C# ] file:line:col: error CSxxxx: msg`
        tx.send(PackMsg::Log {
            line: r"[C# ] E:\proj\scripts\a.cs:7:13: error CS0103: 名称“foo”不存在".to_string(),
            is_err: true,
        })
        .unwrap();
        tx.send(PackMsg::Done(Err("C# 预检查失败：1 条诊断".to_string())))
            .unwrap();

        hub.poll_pack();

        assert!(!hub.pack_running(), "收到 Done 后任务要收口");
        assert!(hub.pack_result_open(), "失败必须弹对话框");
        assert_eq!(hub.pack_stage(), None);
        let r = hub.pack_result().expect("对话框内容");
        assert!(!r.ok);
        assert!(r.headline.contains("失败"));
        // 失败对话框必须给「文件:行:列 CSxxxx」，不是只有 toast。
        assert!(
            r.detail
                .iter()
                .any(|l| l.text.contains("a.cs:7:13") && l.text.contains("CS0103")),
            "C# 诊断必须带 文件:行:列 与错误码"
        );
        assert!(r
            .detail
            .iter()
            .any(|l| l.kind == PackLineKind::Header && l.text.contains("C# 诊断")));
        // 完整日志落盘（可事后翻）。
        let log = r.log_file.clone().expect("应写一份完整日志");
        assert!(log.is_file());
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("CS0103"), "日志文件里要有诊断原文");

        // 窗口里的日志面板保留上下文（stderr 行标红 = is_err；阶段行带前缀）。
        let lines = hub.pack_log_lines();
        assert!(lines
            .iter()
            .any(|(is_err, t)| *is_err && t.contains("a.cs:7:13")));
        assert!(lines
            .iter()
            .any(|(_, t)| t.contains("1/5 C# 预检查") && t.contains("—— C# 脚本预检查 ——")));

        hub.close_pack_result();
        assert!(!hub.pack_result_open());
    }

    #[test]
    fn pack_success_shows_summary_in_window_without_dialog() {
        let root = test_root();
        let proj = seed_project(&root, "Demo", "gl", 100);
        std::fs::write(proj.join("build.json"), "{\"name\":\"Demo\"}").unwrap();
        let out = root.join("dist_ok");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("Demo.exe"), vec![0u8; 2048]).unwrap();

        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.store.upsert(ProjectRecord {
            name: "Demo".into(),
            path: proj.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 100,
            starred: false,
        });
        let tx = fake_pack_job(&mut hub, out.clone(), PackMode::Release);
        tx.send(PackMsg::Done(Ok(PackDone {
            out_dir: out.clone(),
            cs_files: 2,
            cs_diags: 0,
            files: 1,
            bytes: 2048,
            smoke: None,
            me_hits: None,
            becf: None,
        })))
        .unwrap();
        hub.poll_pack();

        // 成功不弹窗，摘要留在窗口里。
        assert!(!hub.pack_result_open(), "成功不弹失败对话框");
        assert!(hub.is_pack_open(), "窗口留在原地显示摘要");
        let (path, files, bytes) = hub.pack_summary().expect("成功摘要");
        assert_eq!(path, out.to_string_lossy());
        assert_eq!(files, 1);
        assert_eq!(bytes, 2048);
        // UI 五阶段走到“完成”。
        assert_eq!(hub.pack_ui_stage(), PACK_UI_STAGES.len());
        // 「运行」按 build.json 的 name 找 exe。
        assert_eq!(
            hub.pack_exe_path(&out),
            Some(out.join("Demo.exe")),
            "运行目标应是 <name>.exe"
        );
    }

    #[test]
    fn pack_window_layout_fits_viewport_and_buttons_do_not_overlap_log() {
        let root = test_root();
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        fake_pack_job(&mut hub, root.join("dist"), PackMode::Dev);
        hub.prepare(1280.0, 800.0);
        let l = hub.layout.pack.clone().expect("打包窗口布局");
        assert!(l.panel.x >= 0.0 && l.panel.right() <= 1280.0);
        assert!(l.panel.y >= 0.0 && l.panel.bottom() <= 800.0);
        assert!(l.log.bottom() < l.footer.y, "日志面板不能压到底部摘要");
        assert!(l.footer.bottom() <= l.open_dir.y + 2.0, "摘要行不能压到按钮");
        assert!(l.dir.right() < l.browse.x, "只读目录框与「选择文件夹…」不能重叠");
        assert!(l.browse.right() < l.start.x);
        assert!(l.bar.bottom() < l.log.y, "进度条在日志面板上方");

        // 任务在跑时点顶部「打包」：把窗口叫回来，而不是重开配置。
        hub.pack_open = false;
        hub.prepare(1280.0, 800.0);
        assert!(hub.layout.pack.is_none());
        let btn = hub.layout.pack_btn;
        click_center(&mut hub, btn);
        assert!(hub.is_pack_open(), "打包按钮应重新打开窗口");

        // 失败对话框布局同样在视口内。
        hub.pack_result = Some(PackResult {
            ok: false,
            headline: "打包失败".into(),
            info: vec!["失败原因：x".into()],
            detail: vec![PackLine {
                kind: PackLineKind::Err,
                text: "a.cs:1:1: error CS1002: 应输入 ;".into(),
            }],
            out_dir: None,
            log_file: None,
            scroll: 0.0,
        });
        hub.prepare(1280.0, 800.0);
        let pr = hub.layout.pack_result.clone().expect("失败对话框布局");
        assert!(pr.panel.x >= 0.0 && pr.panel.right() <= 1280.0);
        assert!(pr.panel.y >= 0.0 && pr.panel.bottom() <= 800.0);
        assert!(pr.list.bottom() < pr.close.y, "明细区不能压到按钮");
    }

    #[test]
    fn pack_log_keeps_last_n_lines_and_scrolls_back() {
        let root = test_root();
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        let tx = fake_pack_job(&mut hub, root.join("dist"), PackMode::Release);
        for i in 0..(PACK_LOG_KEEP + 50) {
            tx.send(PackMsg::Log {
                line: format!("line-{i}"),
                is_err: i % 7 == 0,
            })
            .unwrap();
        }
        hub.poll_pack();
        // 只留最后 N 行（线程已断开 → 任务以失败收口，但日志内容已消费）。
        assert!(hub.pack_log.lines.len() <= PACK_LOG_KEEP);
        assert!(hub.pack_log.dropped >= 50, "超上限的行要计数，不能无限增长");
        let last = hub.pack_log_lines().last().cloned().unwrap();
        assert!(last.1.contains(&format!("line-{}", PACK_LOG_KEEP + 49)));

        // 滚轮上翻：from_bottom 增大；滚回底部恢复跟随。
        let visible = 10;
        hub.pack_log.scroll(true, visible);
        assert!(hub.pack_log.from_bottom > 0);
        for _ in 0..40 {
            hub.pack_log.scroll(false, visible);
        }
        assert_eq!(hub.pack_log.from_bottom, 0, "滚到底部要恢复跟随末尾");
    }

    /// 离屏截图（默认跳过；`cargo test -p becf-engine --lib pack_ui_shots -- --ignored` 生成）。
    ///
    /// 走的是与真实窗口完全相同的 `Hub::frame` → `render` 路径（CPU 光栅 + 系统字体），
    /// 所以图里能直接看到：只读导出目录 + 「选择文件夹…」+「导出」、五阶段进度条、
    /// 明细日志（stderr 红行）、成功摘要与「打开目录/运行」、失败对话框的 C# `文件:行:列 CSxxxx`。
    #[test]
    #[ignore = "生成打包 UI 截图（需要写文件）"]
    fn pack_ui_shots() {
        let dir = std::env::var("BECF_HUB_SHOT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("becf-hub-shots"));
        std::fs::create_dir_all(&dir).unwrap();

        let root = test_root();
        let proj = seed_project(&root, "Demo", "gl", 100);
        std::fs::write(proj.join("build.json"), "{\"name\":\"Demo\"}").unwrap();
        let out = root.join("dist_gl");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("Demo.exe"), vec![0u8; 4096]).unwrap();
        std::fs::write(out.join("mainstream.dll"), vec![0u8; 65536]).unwrap();

        let mut fb = Framebuffer::new(1280, 800);
        let mut font = FontSet::load_system();
        let input = Input::new();
        let mut ui_state = UiState::new();
        let shot = |hub: &mut Hub, fb: &mut Framebuffer, font: &mut FontSet, ui_state: &mut UiState, name: &str| {
            ui_state.begin();
            let _ = hub.frame(fb, font, &input, ui_state);
            let path = dir.join(format!("{name}.png"));
            crate::capture::write_png(&path, fb.width, fb.height, &fb.pixels).unwrap();
            path
        };

        // 1) 配置态：正式版 + 已选目录。
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.store.upsert(ProjectRecord {
            name: "Demo".into(),
            path: proj.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 100,
            starred: false,
        });
        hub.set_pack_mode(PackMode::Release);
        hub.open_pack(None);
        hub.set_pack_dir(out.to_string_lossy().into_owned());
        let p1 = shot(&mut hub, &mut fb, &mut font, &mut ui_state, "01_config");

        // 2) 运行态：阶段 2/5 编译中（不确定态）+ 逐行日志（stderr 红）。
        let _tx = fake_pack_job(&mut hub, out.clone(), PackMode::Release);
        hub.set_pack_dir(out.to_string_lossy().into_owned());
        {
            let job = hub.pack_job.as_mut().unwrap();
            job.ui_stage = 2;
            job.stage = 2;
            job.stage_started = Instant::now() - std::time::Duration::from_secs(11);
            job.started = Instant::now() - std::time::Duration::from_secs(48);
        }
        for (i, (is_err, text)) in [
            (false, "—— C# 脚本预检查 ——"),
            (false, "C# 预检查：3 个文件，0 条诊断"),
            (false, "—— 编译正式版（cargo，由打包脚本执行）——"),
            (false, "Compiling becf-core v0.1.0"),
            (false, "Compiling becf-gpu v0.1.0"),
            (false, "Compiling mainstream v0.1.0"),
            (false, "warning: unused variant `IconLabel` (becf-engine)"),
            (true, "error: linking with `link.exe` failed: exit code: 1120"),
            (true, "  = note: LINK : fatal error LNK1120: 1 unresolved externals"),
            (false, "Building [=============>       ] 42/80 crates"),
        ]
        .iter()
        .enumerate()
        {
            let stage_no = if i < 2 { 1 } else { 2 };
            hub.pack_log.push(PackLogLine {
                ts: format!("00:{:02}", i * 4),
                stage: format!("{stage_no}/5 {}", PACK_UI_STAGES[stage_no - 1]),
                is_err: *is_err,
                text: text.to_string(),
            });
        }
        let p2 = shot(&mut hub, &mut fb, &mut font, &mut ui_state, "02_running");

        // 3) 成功态：摘要 + 「打开目录」「运行」点亮。
        hub.pack_job = None;
        hub.pack_summary = Some(PackDone {
            out_dir: out.clone(),
            cs_files: 3,
            cs_diags: 0,
            files: 42,
            bytes: 38 * 1024 * 1024,
            smoke: None,
            me_hits: None,
            becf: None,
        });
        for (is_err, text) in [
            (false, "—— 装配产物目录 ——"),
            (false, "已复制 42 个文件到 dist_gl"),
            (false, "打包完成：42 个文件，38.0 MB（耗时 63 秒）"),
        ] {
            hub.pack_log.push(PackLogLine {
                ts: "01:03".to_string(),
                stage: format!("3/5 {}", PACK_UI_STAGES[2]),
                is_err,
                text: text.to_string(),
            });
        }
        let p3 = shot(&mut hub, &mut fb, &mut font, &mut ui_state, "03_success");

        // 4) 失败对话框：C# 诊断 `文件:行:列 CSxxxx`。
        hub.pack_result = Some(PackResult {
            ok: false,
            headline: "打包失败".to_string(),
            info: vec![
                "失败原因：C# 预检查失败：2 条诊断（首条 Player.cs:7:13: error CS0103）".to_string(),
                format!("形态：正式版（仅运行时） · 目标：{} · 耗时 12 秒", out.display()),
                "下面按「文件:行:列 CSxxxx」列出 C# 诊断（若有），其后是日志尾部。".to_string(),
            ],
            detail: vec![
                PackLine {
                    kind: PackLineKind::Header,
                    text: "C# 诊断（文件:行:列 CSxxxx，共 2 条）".to_string(),
                },
                PackLine {
                    kind: PackLineKind::Err,
                    text: r"E:\becf\projects\Demo\scripts\Player.cs:7:13: error CS0103: 当前上下文中不存在名称“Speed”".to_string(),
                },
                PackLine {
                    kind: PackLineKind::Err,
                    text: r"E:\becf\projects\Demo\scripts\Hud.cs:22:5: error CS1002: 应输入 ;".to_string(),
                },
                PackLine {
                    kind: PackLineKind::Header,
                    text: "日志尾部（最后 6 行；窗口内日志面板保留完整上下文）".to_string(),
                },
                PackLine {
                    kind: PackLineKind::Text,
                    text: "[00:00] [1/5 C# 预检查] —— C# 脚本预检查 ——".to_string(),
                },
                PackLine {
                    kind: PackLineKind::Text,
                    text: "[00:01] [1/5 C# 预检查] C# 预检查：3 个文件，2 条诊断".to_string(),
                },
                PackLine {
                    kind: PackLineKind::Text,
                    text: "[00:01] [1/5 C# 预检查] [err] [C# ] Player.cs:7:13: error CS0103".to_string(),
                },
                PackLine {
                    kind: PackLineKind::Text,
                    text: "[00:01] [1/5 C# 预检查] 打包失败：C# 预检查失败：2 条诊断".to_string(),
                },
            ],
            out_dir: Some(out.clone()),
            log_file: None,
            scroll: 0.0,
        });
        let p4 = shot(&mut hub, &mut fb, &mut font, &mut ui_state, "04_failed");

        for p in [p1, p2, p3, p4] {
            assert!(p.is_file(), "截图没写出来: {}", p.display());
            println!("shot: {}", p.display());
        }
    }

    #[test]
    fn pack_start_refuses_second_job_and_reports_empty_dir() {
        let root = test_root();
        let proj = seed_project(&root, "Demo", "gl", 100);
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.store.upsert(ProjectRecord {
            name: "Demo".into(),
            path: proj.to_string_lossy().into_owned(),
            backend: "gl".into(),
            template: "empty".into(),
            created_at: 1,
            last_opened: 100,
            starred: false,
        });
        // 空目录：错误行必须说清要选文件夹。
        hub.open_pack(None);
        hub.set_pack_dir(String::new());
        let err = hub.start_pack().expect_err("空目录必须被拒");
        assert!(err.contains("导出文件夹"));
        assert!(hub.pack_error().unwrap_or("").contains("导出文件夹"));

        // 已有任务在跑：第二次启动要被拒，且窗口保持打开。
        fake_pack_job(&mut hub, root.join("dist"), PackMode::Release);
        hub.pack_open = false;
        hub.set_pack_dir(root.join("dist2").to_string_lossy().into_owned());
        let err = hub.start_pack().expect_err("任务在跑不能再起一个");
        assert!(err.contains("后台运行"));
        assert!(hub.is_pack_open());
    }

    /// 新建项目对话框离屏截图（视觉回归）：`--lib create_modal_shots -- --ignored`。
    ///
    /// 走真实 `Hub::frame` → `render`（CPU 光栅 + 系统字体），用来复查
    /// 「模板行说明文字是否压在模板按钮上」这类纯布局问题。
    #[test]
    #[ignore = "生成新建项目对话框截图（需要写文件）"]
    fn create_modal_shots() {
        let dir = std::env::var("BECF_HUB_SHOT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("becf-hub-shots"));
        std::fs::create_dir_all(&dir).ok();

        let root = test_root();
        let mut fb = Framebuffer::new(1180, 800);
        let mut font = FontSet::load_system();
        let input = Input::new();
        let mut ui_state = UiState::new();
        let mut hub = Hub::new(root.join("user"), root.join("projects"));
        hub.open_create();
        ui_state.begin();
        let _ = hub.frame(&mut fb, &mut font, &input, &mut ui_state);
        let p = dir.join("create_modal.png");
        crate::capture::write_png(&p, fb.width, fb.height, &fb.pixels).unwrap();
        eprintln!("[shot] {}", p.display());
    }
}
