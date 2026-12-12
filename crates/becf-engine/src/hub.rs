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
use std::time::{SystemTime, UNIX_EPOCH};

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
/// 模板中文显示。
pub const TEMPLATE_LABELS: [&str; 3] = ["空项目", "2D", "3D"];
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectManifest {
    pub schema: String,
    pub name: String,
    pub path: String,
    pub template: String,
    pub backend: String,
    pub engine_version: String,
    pub created_at: u64,
}

impl ProjectManifest {
    pub fn new(name: String, path: String, template: String, backend: String, now: u64) -> Self {
        ProjectManifest {
            schema: "becf.project/v1".into(),
            name,
            path,
            template,
            backend,
            engine_version: VERSION.to_string(),
            created_at: now,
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
        })
    }

    /// 新项目骨架：`project.json` 补主场景、写 `build.json` 构建模板清单、
    /// `scripts/` 与 `scenes/main.bscene`（Unity 新场景口径：主相机 + 平行光）。
    pub fn scaffold(dir: &Path, name: &str, template: &str, backend: &str) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建项目目录失败：{e}"))?;
        std::fs::create_dir_all(dir.join("scripts"))
            .map_err(|e| format!("创建 scripts 目录失败：{e}"))?;
        std::fs::create_dir_all(dir.join("scenes"))
            .map_err(|e| format!("创建 scenes 目录失败：{e}"))?;

        // 默认场景用引擎自带格式，任何宿主都能打开，无头工具也能直接建/改。
        let scene = dir.join("scenes").join("main.bscene");
        if !scene.exists() {
            new_default_scene(&scene)?;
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
            ]);
            std::fs::write(&build, root.dump_pretty())
                .map_err(|e| format!("写入 build.json 失败：{e}"))?;
        }
        Ok(())
    }
}

/// 新建项目的默认场景：主相机 + 平行光（与 Unity 新场景一致）。
fn new_default_scene(path: &Path) -> Result<(), String> {
    use crate::component::ComponentKind;
    use crate::entity_ui::{EditorModel, EntityCommand};

    let mut m = EditorModel::new("main");

    EntityCommand::CreateEntity {
        name: "Main Camera".to_string(),
        parent: None,
    }
    .apply(&mut m)?;
    let cam = m.last_created.ok_or("默认场景：主相机未创建")?;
    EntityCommand::AddComponent {
        entity: cam,
        kind: ComponentKind::Camera,
    }
    .apply(&mut m)?;
    EntityCommand::SetTransform {
        entity: cam,
        pos: [0.0, 1.0, -10.0],
        yaw: 0.0,
        scale: [1.0, 1.0, 1.0],
    }
    .apply(&mut m)?;
    EntityCommand::SetMainCameraAt { entity: cam, index: 0 }.apply(&mut m)?;

    EntityCommand::CreateEntity {
        name: "Directional Light".to_string(),
        parent: None,
    }
    .apply(&mut m)?;
    let light = m.last_created.ok_or("默认场景：平行光未创建")?;
    EntityCommand::AddComponent {
        entity: light,
        kind: ComponentKind::Light,
    }
    .apply(&mut m)?;
    EntityCommand::SetTransform {
        entity: light,
        pos: [0.0, 3.0, 0.0],
        yaw: 0.8,
        scale: [1.0, 1.0, 1.0],
    }
    .apply(&mut m)?;

    crate::scene_io::save_world_to_path(&m.world, path)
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
    /// 脚本绝对路径（repo/tools/<script>）。
    pub script: PathBuf,
    /// 传给脚本的参数。
    pub args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    None,
    Search,
    Name,
    Location,
    OpenPath,
    PackDir,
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

/// 打包对话框布局（开发包 / 正式游戏包）。
#[derive(Clone, Debug, Default)]
pub struct PackModalLayout {
    pub panel: Rect,
    pub mode_dev: Rect,
    pub mode_release: Rect,
    /// (游戏/模板 id, 单元格矩形)；不可发布的模板仍有矩形，用于悬停原因。
    pub game_cells: Vec<(String, Rect)>,
    /// 开发包后端选择（gl/vk）；正式版不渲染可点后端。
    pub backend_cells: Vec<(String, Rect)>,
    pub dir: Rect,
    pub start: Rect,
    pub cancel: Rect,
    pub error: Option<Rect>,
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
    pub pack: Option<PackModalLayout>,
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
    pack_error: Option<String>,
    /// 测试缝：true 时“开始打包”只记录 PackRequest，不真正 spawn cargo。
    pack_dry_run: bool,
    last_pack: Option<PackRequest>,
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
            pack_error: None,
            pack_dry_run: false,
            last_pack: None,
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

    /// 打开打包对话框。引擎仓库只有“当前项目”一种打包对象。
    pub fn open_pack(&mut self, _template_hint: Option<&str>) {
        self.pack_open = true;
        self.pack_error = None;
        self.field = Field::None;
        self.pack_game = "project".to_string();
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
            return Err("请填写打包目标目录".into());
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
        ];
        if self.pack_mode == PackMode::Dev {
            args.push("-FullBuild".to_string());
        }
        Ok(PackRequest {
            mode: self.pack_mode,
            game_id: "project".to_string(),
            target_dir: PathBuf::from(dir),
            backend: self.pack_backend.clone(),
            script,
            args,
        })
    }

    /// 点击“开始打包”：校验并（非测试缝时）异步启动 pwsh。
    pub fn start_pack(&mut self) -> Result<PackRequest, String> {
        let req = match self.build_pack_request() {
            Ok(r) => r,
            Err(e) => {
                // 校验失败必须落到对话框错误行 + toast，不能静默吞掉。
                self.pack_error = Some(e.clone());
                self.show_toast(&e, true);
                return Err(e);
            }
        };
        self.pack_error = None;
        self.last_pack = Some(req.clone());
        if !self.pack_dry_run {
            let spawned = std::process::Command::new("pwsh")
                .args(&req.args)
                .current_dir(req.script.parent().and_then(|p| p.parent()).unwrap_or_else(|| Path::new(".")))
                .spawn();
            match spawned {
                Ok(_) => self.show_toast("已启动打包脚本，进度见控制台", false),
                Err(e) => {
                    let msg = format!("启动打包脚本失败（需要 pwsh 7）：{e}");
                    self.pack_error = Some(msg.clone());
                    self.show_toast(&msg, true);
                    return Err(msg);
                }
            }
        }
        Ok(req)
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

        // Esc：优先关最上层弹层，再关下拉。
        if input.just_pressed(crate::input::Key::Escape) {
            if self.pack_open {
                self.close_pack();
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
        // Enter：确认当前模态。
        if input.just_pressed(crate::input::Key::Enter) {
            if self.pack_open {
                let _ = self.start_pack();
            } else if self.create_open {
                self.confirm_create();
            } else if self.open_path_open {
                self.confirm_open_path();
            }
        }
        // 滚轮滚动列表。
        if input.wheel != 0.0 {
            self.scroll -= input.wheel * 48.0;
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
            let backend = Rect::new(ix, py + 258.0, iw, 30.0);
            let create = Rect::new(px + pw - 24.0 - 120.0, py + ph - 56.0, 120.0, 34.0);
            let cancel = Rect::new(create.x - 96.0, py + ph - 56.0, 88.0, 34.0);
            let error = self.draft.error.as_ref().map(|_| Rect::new(ix, py + 300.0, iw, 30.0));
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

        // 打包对话框（开发包 / 正式游戏包）。
        let pack = if self.pack_open {
            let pw = 640.0;
            let ph = 692.0;
            let px = (w - pw) / 2.0;
            let py = (h - ph) / 2.0;
            let panel = Rect::new(px, py, pw, ph);
            let ix = px + 24.0;
            let iw = pw - 48.0;
            let mode_dev = Rect::new(ix, py + 58.0, iw / 2.0 - 6.0, 34.0);
            let mode_release = Rect::new(ix + iw / 2.0 + 6.0, py + 58.0, iw / 2.0 - 6.0, 34.0);
            // 游戏/模板纵向列表（不可发布项也保留矩形，用于悬停原因）。
            let mut game_cells = Vec::new();
            let mut gy = py + 286.0;
            for opt in pack_game_options() {
                game_cells.push((opt.id.to_string(), Rect::new(ix, gy, iw, 28.0)));
                gy += 34.0;
            }
            let dir = Rect::new(ix, py + 490.0, iw, 32.0);
            // 开发包后端 gl/vk 两个单元格；正式版此区域显示固定 gl 说明（不可点）。
            let backend_cells = if self.pack_mode == PackMode::Dev {
                vec![
                    ("gl".to_string(), Rect::new(ix + 72.0, py + 532.0, 120.0, 30.0)),
                    ("vk".to_string(), Rect::new(ix + 200.0, py + 532.0, 120.0, 30.0)),
                ]
            } else {
                Vec::new()
            };
            let start = Rect::new(px + pw - 24.0 - 120.0, py + ph - 52.0, 120.0, 34.0);
            let cancel = Rect::new(start.x - 96.0, py + ph - 52.0, 88.0, 34.0);
            let error = self
                .pack_error
                .as_ref()
                .map(|_| Rect::new(ix, py + 570.0, iw, 20.0));
            Some(PackModalLayout {
                panel,
                mode_dev,
                mode_release,
                game_cells,
                backend_cells,
                dir,
                start,
                cancel,
                error,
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
            Field::PackDir if self.pack_open => {
                for ch in s.chars() {
                    if ch == '\u{08}' {
                        self.pack_dir.pop();
                    } else if !ch.is_control() {
                        self.pack_dir.push(ch);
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
            Field::PackDir if self.pack_open => {
                self.pack_dir.pop();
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
            self.open_pack(None);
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
        if l.cancel.contains(p) {
            self.close_pack();
            return None;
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
        for (id, r) in &l.backend_cells {
            if r.contains(p) {
                self.set_pack_backend(id);
                return None;
            }
        }
        if l.dir.contains(p) {
            self.field = Field::PackDir;
            return None;
        }
        if l.start.contains(p) {
            let _ = self.start_pack();
            return None;
        }
        None
    }

    fn open_create(&mut self) {
        self.create_open = true;
        self.open_drop = false;
        self.row_menu = None;
        self.field = Field::Name;
        self.draft = CreateDraft {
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
        self.create_open || self.open_path_open || self.pack_open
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

        ui.text(ix, m.panel.y + 238.0, "渲染后端", FS_SM, TEXT_MUTED);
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
            m.panel.y + 286.0,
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

    fn render_pack_modal(&self, ui: &mut Ui, m: PackModalLayout) {
        ui.fb.rect_xywh(0.0, 0.0, self.layout.w, self.layout.h, 0x000000);
        ui.fb.rounded_rect(m.panel, RADIUS_LG, BG_PANEL);
        ui.fb.round_outline(m.panel, RADIUS_LG, 1.0, BORDER_STRONG);
        let ix = m.panel.x + 24.0;
        let py = m.panel.y;
        ui.text(ix, py + 20.0, "打包项目", 16.0, TEXT);

        // 形态切换。
        ui.button_named(
            m.mode_dev,
            "开发包（含编辑器/项目中心）",
            if self.pack_mode == PackMode::Dev {
                Btn::Primary
            } else {
                Btn::Ghost
            },
            "hub.pack.dev",
            true,
        );
        ui.button_named(
            m.mode_release,
            "正式版：仅运行时",
            if self.pack_mode == PackMode::Release {
                Btn::Primary
            } else {
                Btn::Ghost
            },
            "hub.pack.release",
            true,
        );

        // 差异对照。
        let diff = Rect::new(ix, py + 104.0, m.panel.w - 48.0, 152.0);
        ui.fb.rounded_rect(diff, RADIUS_SM, BG_INPUT);
        ui.fb.round_outline(diff, RADIUS_SM, 1.0, BORDER);
        let lines: [&str; 4] = match self.pack_mode {
            PackMode::Dev => [
                "• 含编辑器、项目中心（Hub）与开发配置；项目资源按 build.json 随包",
                "• 走 tools/pack-project.ps1，目标默认 dist_gl，渲染后端可选 gl / vk",
                "• 用于开发调试与内部演示，不是对外发布形态",
                "• 编辑器/Hub 仅存在于开发版；game-only 构建不编译这些模块",
            ],
            PackMode::Release => [
                "• 仅运行时：becf.exe + 运行时 dll + game.release + 说明.txt",
                "• 走 tools/pack-project.ps1：cargo build --release -p mainstream --features game_only",
                "• 按 build.json 白名单复制项目资源，不夹带开发目录与中间产物",
                "• game.release 指定运行入口；正式版默认 GL 后端",
            ],
        };
        for (i, line) in lines.iter().enumerate() {
            ui.text(
                diff.x + 12.0,
                diff.y + 16.0 + i as f32 * 30.0,
                line,
                FS_XS,
                if self.pack_mode == PackMode::Release {
                    TEXT_DIM
                } else {
                    TEXT_MUTED
                },
            );
        }

        // 游戏/模板选择。
        ui.text(
            ix,
            py + 272.0,
            "打包对象（当前项目）",
            FS_SM,
            TEXT_MUTED,
        );
        let options = pack_game_options();
        let mut hover_reason: Option<&str> = None;
        for (id, r) in &m.game_cells {
            let opt = options.iter().find(|o| o.id == id);
            let selected = self.pack_game == *id;
            let disabled_release =
                self.pack_mode == PackMode::Release && opt.map(|o| !o.release_ok).unwrap_or(false);
            let hover = r.contains(ui.input.mouse);
            let fill = if selected {
                BG_HOVER
            } else if hover {
                BG_HOVER
            } else {
                BG_INPUT
            };
            ui.fb.rounded_rect(*r, RADIUS_SM, fill);
            ui.fb.round_outline(
                *r,
                RADIUS_SM,
                1.0,
                if selected { ACCENT } else if disabled_release { BORDER } else { BORDER_STRONG },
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
            ui.text(r.x + 10.0, r.y + 8.0, &label, FS_SM, col);
            if disabled_release && hover {
                hover_reason = opt.and_then(|o| o.release_reason);
            }
        }

        // 目标目录。
        ui.text(ix, py + 468.0, "目标目录（禁止 C 盘）", FS_SM, TEXT_MUTED);
        self.render_text_field(
            ui,
            m.dir,
            &self.pack_dir,
            if self.pack_mode == PackMode::Release {
                r"<盘符>:\<工程目录>\dist"
            } else {
                "<盘符>:\\<工程目录>\\dist_gl"
            },
            Field::PackDir,
        );

        // 后端：开发包可选 gl/vk；正式版固定 gl 并说明。
        if self.pack_mode == PackMode::Dev {
            ui.text(ix, py + 542.0, "后端", FS_SM, TEXT_MUTED);
            for (id, r) in &m.backend_cells {
                let selected = self.pack_backend == *id;
                ui.button_named(
                    *r,
                    if id == "gl" { "gl 稳定" } else { "vk 实验" },
                    if selected { Btn::Primary } else { Btn::Ghost },
                    &format!("hub.pack.backend.{id}"),
                    true,
                );
            }
        } else {
            ui.text(
                ix,
                py + 542.0,
                "后端固定 gl（稳定）；正式包不携带编辑器、项目中心与开发目录。",
                FS_XS,
                TEXT_FAINT,
            );
        }

        // 错误行（含“不可发布模板”的点击原因）。
        if let Some(er) = m.error {
            ui.text(er.x, er.y + 4.0, self.pack_error.as_deref().unwrap_or(""), FS_XS, ERR);
        }

        ui.button_named(m.cancel, "取消", Btn::Ghost, "hub.pack.cancel", true);
        let start_label = if self.pack_mode == PackMode::Release {
            "开始打包（正式版）"
        } else {
            "开始打包（开发包）"
        };
        ui.button_named(m.start, start_label, Btn::Primary, "hub.pack.start", true);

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
}

// ---------- 自由函数 ----------

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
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

        // 目标目录：聚焦、清空、输入 E 盘临时目录。
        click_center(&mut hub, m.dir);
        for _ in 0..64 {
            hub.backspace();
        }
        let dir = root.join("click_out");
        hub.type_text(&dir.to_string_lossy());
        assert_eq!(hub.pack_dir(), dir.to_string_lossy());

        // 开始打包：记录请求（dry-run 不 spawn）。
        let start = m.start;
        click_center(&mut hub, start);
        let req = hub.last_pack_request().expect("应记录打包请求");
        assert_eq!(req.mode, PackMode::Dev);
        assert_eq!(req.backend, "vk");
        assert_eq!(req.target_dir, dir);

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
}
