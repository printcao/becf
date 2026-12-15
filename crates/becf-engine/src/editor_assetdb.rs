//! Project 面板数据层（编辑器「项目 / Assets」页）：**只读**项目目录 + `asset.json`。
//!
//! 口径（2026-12-13，P0-I；与 `docs/port/Project面板与资产导入-契约-20261213.md` 对应）：
//!
//! * 逻辑 `Assets` 根固定为 `assets`，五个分类：Models / Scripts / Scenes / UI / Prefabs；
//!   **不做物理目录迁移**（项目根仍是 `project.json/build.json/assets/scenes/scripts`）。
//! * 所有输出路径都是**项目相对**（正斜杠）；绝不返回绝对路径，遇绝对路径进 `warnings`。
//! * 资产元数据全部来自 `assets/models/<asset_id>/asset.json`（v2 优先，v1 兼容）：
//!   `guid / display_name / mesh.tris / mesh.parts / test_only / importer.settings`。
//! * 本模块不画 UI、不读编辑器状态；`editor.rs` 取 `ProjectTree` 直接渲染即可。
//!
//! 编辑器接法（见契约 §1）：面板「项目」页在 `asset_tree()` 可用时用本模块的树，
//! 不可用时回退现有 `Editor::asset_entries()`（P0-H 场景引用聚合）。

use std::path::{Path, PathBuf};

use becf_assets::import::obj::load_obj_with_mtl;

// ───────────────────────── 数据结构 ─────────────────────────

/// 面板里的一条资产/文件。
#[derive(Clone, Debug, PartialEq)]
pub struct AssetItem {
    /// 显示名：目录资产 = `display_name` 或 `asset_id`；文件 = 文件名。
    pub name: String,
    /// 项目相对路径（正斜杠）。
    pub rel: String,
    /// 分类：`model` / `script` / `scene` / `ui` / `prefab`。
    pub kind: &'static str,
    /// 目录资产的 `asset_id`（场景 `Mesh.segment` 用的就是它）。
    pub asset_id: Option<String>,
    /// 资产 guid（v1 兼容：缺失时为空串）。
    pub guid: String,
    /// 体积（目录资产 = 目录内文件总和）。
    pub bytes: u64,
    /// `asset.json.test_only`：测试/压测资产，正式包按闭包口径排除。
    pub test_only: bool,
    /// 缩略图（项目相对）；None = 面板画字母块。
    pub preview: Option<String>,
    /// 面板副标题：`350778 tris · 4152 parts` / `BECF` / `33 实体` / `—`。
    pub detail: String,
}

/// 一个分类（Models / Scripts / Scenes / UI / Prefabs）。
#[derive(Clone, Debug, PartialEq)]
pub struct AssetGroup {
    pub name: &'static str,
    /// 分类对应的项目相对目录（可能不存在，此时 `items` 为空）。
    pub rel: String,
    pub items: Vec<AssetItem>,
}

/// `scripts/` 下可挂载脚本的真实文件信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptAssetInfo {
    /// 项目相对路径（正斜杠）。
    pub rel_path: String,
    /// `lua` / `becf` / `py` / `cs`。
    pub lang: &'static str,
    pub bytes: u64,
}

/// 已导入 OBJ 的真实解析结果；双击资产/选择模型时用它确认文件可解析。
#[derive(Clone, Debug, PartialEq)]
pub struct ModelParseReport {
    pub asset_id: String,
    pub obj_rel: String,
    pub source_rel: String,
    pub mtl_rel: String,
    pub tris: usize,
    pub verts: usize,
    pub parts: usize,
    pub materials: Vec<String>,
    pub bounds_min: [f32; 3],
    pub bounds_max: [f32; 3],
}

/// 整个项目树（面板一次扫描拿全）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProjectTree {
    /// 项目根（绝对路径，仅用于日志；面板不要显示）。
    pub project: String,
    pub groups: Vec<AssetGroup>,
    /// 扫描期发现的问题（绝对路径、坏的 asset.json、缺源文件等），原样给控制台。
    pub warnings: Vec<String>,
}

impl AssetGroup {
    pub fn item(&self, name: &str) -> Option<&AssetItem> {
        self.items.iter().find(|i| i.name == name || i.asset_id.as_deref() == Some(name))
    }
}

impl ProjectTree {
    /// 按 guid 查（跨工具唯一标识）。
    pub fn by_guid(&self, guid: &str) -> Option<&AssetItem> {
        if guid.is_empty() {
            return None;
        }
        self.groups.iter().flat_map(|g| g.items.iter()).find(|i| i.guid == guid)
    }

    /// 按 asset_id 查（等价于场景 `Mesh.segment`）。
    pub fn by_asset_id(&self, asset_id: &str) -> Option<&AssetItem> {
        self.groups
            .iter()
            .flat_map(|g| g.items.iter())
            .find(|i| i.asset_id.as_deref() == Some(asset_id))
    }

    pub fn group(&self, name: &str) -> Option<&AssetGroup> {
        self.groups.iter().find(|g| g.name == name)
    }

    /// 汇总：`(分类, 条目数)`，面板用来画分类标题。
    pub fn counts(&self) -> Vec<(&'static str, usize)> {
        self.groups.iter().map(|g| (g.name, g.items.len())).collect()
    }
}

/// 模型元数据（检查器/实例化用）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelMeta {
    pub asset_id: String,
    pub guid: String,
    pub rel: String,
    pub display_name: String,
    pub test_only: bool,
    pub obj_rel: String,
    pub mtl_rel: String,
    pub tris: usize,
    pub verts: usize,
    pub parts: Vec<PartMeta>,
    pub materials: Vec<MaterialMeta>,
    pub bounds: Option<Bounds>,
    pub settings: ImportSettingsView,
    pub source_rel: String,
    pub source_sha256: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PartMeta {
    pub name: String,
    pub material: String,
    pub tris: usize,
    pub verts: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaterialMeta {
    pub name: String,
    pub diffuse: [f32; 3],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl Bounds {
    pub fn size(&self) -> [f32; 3] {
        [
            self.max[0] - self.min[0],
            self.max[1] - self.min[1],
            self.max[2] - self.min[2],
        ]
    }
}

/// 导入设置的只读视图（面板显示 + 实例化时决定是否挂 Collider）。
#[derive(Clone, Debug, PartialEq)]
pub struct ImportSettingsView {
    pub scale_factor: f32,
    pub global_scale: f32,
    pub up_axis: String,
    pub forward_axis: String,
    pub generate_colliders: String,
    pub import_materials: bool,
    pub import_textures: bool,
}

impl Default for ImportSettingsView {
    fn default() -> Self {
        Self {
            scale_factor: 1.0,
            global_scale: 1.0,
            up_axis: "Y".into(),
            forward_axis: "-Z".into(),
            generate_colliders: "none".into(),
            import_materials: true,
            import_textures: false,
        }
    }
}

// ───────────────────────── 扫描 ─────────────────────────

const GROUP_DEFS: [(&str, &str); 5] = [
    ("Models", "assets/models"),
    ("Scripts", "scripts"),
    ("Scenes", "scenes"),
    ("UI", "assets/ui"),
    ("Prefabs", "assets/prefabs"),
];

/// 扫整个项目 → 面板树。
pub fn scan_project(project: &Path) -> ProjectTree {
    let mut tree = ProjectTree {
        project: project.display().to_string(),
        ..Default::default()
    };
    for (name, rel) in GROUP_DEFS {
        let mut group = AssetGroup {
            name,
            rel: rel.to_string(),
            items: Vec::new(),
        };
        let abs = project.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if !abs.is_dir() {
            tree.groups.push(group);
            continue;
        }
        match name {
            "Models" => scan_models(&abs, rel, &mut group, &mut tree.warnings),
            "Scripts" => scan_files(&abs, rel, "script", &["becf", "lua", "py", "cs"], &mut group),
            "Scenes" => scan_files(&abs, rel, "scene", &["bscene"], &mut group),
            _ => scan_files(&abs, rel, if name == "UI" { "ui" } else { "prefab" }, &[], &mut group),
        }
        group.items.sort_by(|a, b| {
            a.test_only
                .cmp(&b.test_only)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        tree.groups.push(group);
    }
    tree
}

/// Models：目录资产（`assets/models/<id>/asset.json`）优先，历史平铺 `*.obj` 次之。
fn scan_models(abs: &Path, rel: &str, group: &mut AssetGroup, warnings: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(abs) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else { continue };
        if p.is_dir() {
            let manifest = p.join("asset.json");
            if !manifest.is_file() {
                continue;
            }
            let rel_dir = format!("{rel}/{name}");
            match read_asset_json(&manifest) {
                Ok(v) => {
                    let asset_id = js_str(&v, "asset_id").filter(|s| !s.is_empty()).unwrap_or_else(|| name.to_string());
                    if asset_id != name {
                        warnings.push(format!(
                            "[asset] {rel_dir}/asset.json 的 asset_id=「{asset_id}」与目录名不一致（改名/移动会让引用失效）"
                        ));
                    }
                    for key in ["obj", "mtl", "file"] {
                        if let Some(rel_path) = js_nested_str(&v, key) {
                            if is_abs(&rel_path) {
                                warnings.push(format!("[asset] {rel_dir}/asset.json 出现绝对路径：{rel_path}"));
                            }
                        }
                    }
                    let tris = js_nested_u64(&v, "tris").unwrap_or(0);
                    let parts = js_parts_count(&v);
                    let guid = js_str(&v, "guid").unwrap_or_default();
                    let display = js_str(&v, "display_name").unwrap_or_else(|| asset_id.clone());
                    let test_only = js_bool(&v, "test_only").unwrap_or(false);
                    let preview = js_nested_str(&v, "preview")
                        .filter(|p| p.starts_with("assets/"))
                        .or_else(|| {
                            let cand = format!("{rel_dir}/preview.png");
                            if p.join("preview.png").is_file() { Some(cand) } else { None }
                        });
                    group.items.push(AssetItem {
                        name: display,
                        rel: rel_dir,
                        kind: "model",
                        asset_id: Some(asset_id),
                        guid,
                        bytes: dir_bytes(&p),
                        test_only,
                        preview,
                        detail: if tris > 0 {
                            format!("{tris} tris · {parts} parts")
                        } else {
                            "—".to_string()
                        },
                    });
                }
                Err(e) => warnings.push(format!("[asset] {rel_dir}/asset.json 解析失败：{e}")),
            }
        } else if p.extension().and_then(|s| s.to_str()).map(|s| s.eq_ignore_ascii_case("obj")) == Some(true) {
            let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else { continue };
            let mtl = p.with_extension("mtl");
            let bytes = entry.metadata().map(|m| m.len()).unwrap_or(0)
                + std::fs::metadata(&mtl).map(|m| m.len()).unwrap_or(0);
            group.items.push(AssetItem {
                name: stem.to_string(),
                rel: format!("{rel}/{stem}.obj"),
                kind: "model",
                asset_id: Some(stem.to_string()),
                guid: String::new(),
                bytes,
                test_only: false,
                preview: None,
                detail: "平铺 OBJ（无 asset.json）".to_string(),
            });
        }
    }
}

fn scan_files(abs: &Path, rel: &str, kind: &'static str, exts: &[&str], group: &mut AssetGroup) {
    let Ok(rd) = std::fs::read_dir(abs) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else { continue };
        let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        if !exts.is_empty() && !exts.contains(&ext.as_str()) {
            continue;
        }
        let detail = match kind {
            "script" => script_language(fname).to_string(),
            "scene" => format!("{} B", std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0)),
            _ => "—".to_string(),
        };
        group.items.push(AssetItem {
            name: fname.to_string(),
            rel: format!("{rel}/{fname}"),
            kind,
            asset_id: None,
            guid: String::new(),
            bytes: std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
            test_only: false,
            preview: None,
            detail,
        });
    }
}

/// 脚本语言代码（落场景/日志/导入记录使用）：`lua` / `becf` / `py` / `cs`。
pub fn script_lang_code(name: &str) -> Option<&'static str> {
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "becf" => Some("becf"),
        "lua" => Some("lua"),
        "py" => Some("py"),
        "cs" => Some("cs"),
        _ => None,
    }
}

/// 脚本语言显示名（双击脚本时面板显示）。
pub fn script_language(name: &str) -> &'static str {
    match script_lang_code(name) {
        Some("becf") => "BECF",
        Some("lua") => "Lua",
        Some("py") => "Python",
        Some("cs") => "C#",
        _ => "未知",
    }
}

/// 校验项目相对路径：拒绝绝对路径、盘符、空段和 `..` 越界。
pub fn validate_project_rel(rel: &str) -> Result<String, String> {
    if rel.trim().is_empty() {
        return Err("路径不能为空".to_string());
    }
    if is_abs(rel) {
        return Err(format!("路径必须是项目相对路径：{rel}"));
    }
    let normalized = rel.replace('\\', "/");
    for seg in normalized.split('/') {
        if seg.is_empty() {
            return Err(format!("路径包含空段（连续斜杠）：{rel}"));
        }
        if seg == ".." {
            return Err(format!("路径不允许越出项目：{rel}"));
        }
    }
    Ok(normalized)
}

/// 脚本资产解析：返回 `(项目相对路径, 语言代码)`；不存在 / 越界 / 绝对路径都明确报错。
pub fn resolve_script(project: &Path, rel: &str) -> Result<(String, &'static str), String> {
    let normalized = validate_project_rel(rel)?;
    let abs = project.join(normalized.replace('/', std::path::MAIN_SEPARATOR_STR));
    if !abs.is_file() {
        return Err(format!("脚本不存在：{normalized}"));
    }
    let lang = script_lang_code(&normalized)
        .ok_or_else(|| format!("不支持的脚本类型：{normalized}（仅支持 .lua/.becf/.py/.cs）"))?;
    Ok((normalized, lang))
}

/// 递归列出 `scripts/` 下所有受支持脚本。目录不存在时返回空列表（不报错）。
pub fn scan_scripts(project: &Path) -> Vec<ScriptAssetInfo> {
    let mut out = Vec::new();
    scan_scripts_dir(project, &project.join("scripts"), &mut out);
    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    out
}

fn scan_scripts_dir(project: &Path, dir: &Path, out: &mut Vec<ScriptAssetInfo>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_scripts_dir(project, &path, out);
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(lang) = script_lang_code(file_name) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let Ok(rel) = path.strip_prefix(project) else {
            continue;
        };
        let rel_path = rel.to_string_lossy().replace('\\', "/");
        if rel_path.is_empty() {
            continue;
        }
        out.push(ScriptAssetInfo {
            rel_path,
            lang,
            bytes: meta.len(),
        });
    }
}

/// 模型元数据（检查器 / 实例化 / 打包共用）。
pub fn model_meta(project: &Path, asset_id: &str) -> Option<ModelMeta> {
    let id = asset_id.trim();
    if id.is_empty() || is_abs(id) || id.contains('/') || id.contains('\\') {
        return None;
    }
    let rel_dir = format!("assets/models/{id}");
    let abs_dir = project.join("assets").join("models").join(id);
    let manifest = abs_dir.join("asset.json");
    let v = read_asset_json(&manifest).ok()?;
    let settings = js_settings(&v);
    let parts = js_parts(&v);
    let materials = js_materials(&v);
    let bounds = js_bounds(&v);
    Some(ModelMeta {
        asset_id: js_str(&v, "asset_id").unwrap_or_else(|| id.to_string()),
        guid: js_str(&v, "guid").unwrap_or_default(),
        rel: rel_dir,
        display_name: js_str(&v, "display_name").unwrap_or_else(|| id.to_string()),
        test_only: js_bool(&v, "test_only").unwrap_or(false),
        obj_rel: js_nested_str(&v, "obj").unwrap_or_default(),
        mtl_rel: js_nested_str(&v, "mtl").unwrap_or_default(),
        tris: js_nested_u64(&v, "tris").unwrap_or(0) as usize,
        verts: js_nested_u64(&v, "verts").unwrap_or(0) as usize,
        parts,
        materials,
        bounds,
        settings,
        source_rel: js_nested_str(&v, "file").unwrap_or_default(),
        source_sha256: js_nested_str(&v, "sha256").unwrap_or_default(),
    })
}

/// 双击/选择已导入模型时，直接解析项目内真实 OBJ；空文件、无面、坏文本均显式失败。
pub fn parse_imported_model(project: &Path, asset_id: &str) -> Result<ModelParseReport, String> {
    let meta = model_meta(project, asset_id)
        .ok_or_else(|| format!("资产未导入或 asset.json 无法解析：{asset_id}"))?;
    if meta.obj_rel.is_empty() {
        return Err(format!("资产 {asset_id} 的 asset.json 缺少 mesh.obj 路径"));
    }

    let obj_path = project.join(&meta.obj_rel);
    if !obj_path.is_file() {
        return Err(format!("OBJ 文件不存在：{}", obj_path.display()));
    }
    let text = std::fs::read_to_string(&obj_path)
        .map_err(|e| format!("读取 OBJ 失败 {}：{e}", obj_path.display()))?;
    if text.trim().is_empty() {
        return Err(format!("OBJ 内容为空（0 字节或仅空白）：{}", obj_path.display()));
    }

    let mtl_text = if meta.mtl_rel.is_empty() {
        None
    } else {
        std::fs::read_to_string(project.join(&meta.mtl_rel)).ok()
    };
    let meshes = load_obj_with_mtl(&text, mtl_text.as_deref())
        .map_err(|e| format!("OBJ 解析失败 {}：{e}", obj_path.display()))?;

    let tris: usize = meshes.iter().map(|m| m.indices.len() / 3).sum();
    if tris == 0 {
        return Err(format!(
            "OBJ 没有可绘制三角面（未发现有效 f 面）：{}",
            obj_path.display()
        ));
    }

    let verts = meshes.iter().map(|m| m.positions.len()).sum();
    let mut materials = Vec::new();
    for mesh in &meshes {
        if !mesh.material.is_empty() && !materials.contains(&mesh.material) {
            materials.push(mesh.material.clone());
        }
    }

    let mut bounds_min = [f32::INFINITY; 3];
    let mut bounds_max = [f32::NEG_INFINITY; 3];
    for mesh in &meshes {
        for p in &mesh.positions {
            for axis in 0..3 {
                bounds_min[axis] = bounds_min[axis].min(p[axis]);
                bounds_max[axis] = bounds_max[axis].max(p[axis]);
            }
        }
    }
    if !bounds_min[0].is_finite() {
        bounds_min = [0.0; 3];
        bounds_max = [0.0; 3];
    }

    Ok(ModelParseReport {
        asset_id: meta.asset_id,
        obj_rel: meta.obj_rel,
        source_rel: meta.source_rel,
        mtl_rel: meta.mtl_rel,
        tris,
        verts,
        parts: meshes.len(),
        materials,
        bounds_min,
        bounds_max,
    })
}

/// 资产是否被标成测试资产（`asset.json.test_only`）。
pub fn asset_is_test_only(project: &Path, asset_id: &str) -> bool {
    model_meta(project, asset_id).map(|m| m.test_only).unwrap_or(false)
}

// ───────────────────────── 小工具 ─────────────────────────

pub fn is_abs(p: &str) -> bool {
    let b = p.as_bytes();
    (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()) || p.starts_with('/') || p.starts_with('\\')
}

fn dir_bytes(dir: &Path) -> u64 {
    let mut sum = 0u64;
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            sum += dir_bytes(&p);
        } else if let Ok(m) = e.metadata() {
            sum += m.len();
        }
    }
    sum
}

fn read_asset_json(path: &Path) -> Result<J, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    parse_json(&text).ok_or_else(|| "不是合法 JSON".to_string())
}

// ───────────────────────── 极简 JSON ─────────────────────────
// 只为本模块读 `asset.json`；不引 serde（引擎 crate 依赖要保持最小）。

#[derive(Clone, Debug, PartialEq)]
pub enum J {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    pub fn get(&self, key: &str) -> Option<&J> {
        match self {
            J::Obj(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            J::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            J::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            J::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn as_arr(&self) -> Option<&[J]> {
        match self {
            J::Arr(a) => Some(a),
            _ => None,
        }
    }
}

pub fn parse_json(text: &str) -> Option<J> {
    let mut p = P {
        s: text.as_bytes(),
        i: 0,
    };
    p.ws();
    let v = p.value()?;
    Some(v)
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> P<'a> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }
    fn value(&mut self) -> Option<J> {
        self.ws();
        match self.peek()? {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => self.string().map(J::Str),
            b't' => {
                self.lit("true")?;
                Some(J::Bool(true))
            }
            b'f' => {
                self.lit("false")?;
                Some(J::Bool(false))
            }
            b'n' => {
                self.lit("null")?;
                Some(J::Null)
            }
            _ => self.number(),
        }
    }
    fn lit(&mut self, word: &str) -> Option<()> {
        if self.s.len() >= self.i + word.len() && &self.s[self.i..self.i + word.len()] == word.as_bytes() {
            self.i += word.len();
            Some(())
        } else {
            None
        }
    }
    fn object(&mut self) -> Option<J> {
        self.i += 1; // {
        let mut kv = Vec::new();
        self.ws();
        if self.peek()? == b'}' {
            self.i += 1;
            return Some(J::Obj(kv));
        }
        loop {
            self.ws();
            let k = self.string()?;
            self.ws();
            if self.peek()? != b':' {
                return None;
            }
            self.i += 1;
            let v = self.value()?;
            kv.push((k, v));
            self.ws();
            match self.peek()? {
                b',' => {
                    self.i += 1;
                }
                b'}' => {
                    self.i += 1;
                    return Some(J::Obj(kv));
                }
                _ => return None,
            }
        }
    }
    fn array(&mut self) -> Option<J> {
        self.i += 1; // [
        let mut out = Vec::new();
        self.ws();
        if self.peek()? == b']' {
            self.i += 1;
            return Some(J::Arr(out));
        }
        loop {
            out.push(self.value()?);
            self.ws();
            match self.peek()? {
                b',' => {
                    self.i += 1;
                }
                b']' => {
                    self.i += 1;
                    return Some(J::Arr(out));
                }
                _ => return None,
            }
        }
    }
    fn string(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.i += 1;
        let mut out = String::new();
        while let Some(c) = self.peek() {
            self.i += 1;
            match c {
                b'"' => return Some(out),
                b'\\' => {
                    let e = self.peek()?;
                    self.i += 1;
                    match e {
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'u' => {
                            if self.i + 4 > self.s.len() {
                                return None;
                            }
                            let hex = std::str::from_utf8(&self.s[self.i..self.i + 4]).ok()?;
                            self.i += 4;
                            let cp = u32::from_str_radix(hex, 16).ok()?;
                            out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                        }
                        _ => return None,
                    }
                }
                _ => {
                    // UTF-8 多字节：按字节逐个还回去用 from_utf8_lossy 处理更稳；
                    // 这里直接收集字节再解码。
                    let start = self.i - 1;
                    let mut end = self.i;
                    while end < self.s.len() && (self.s[end] & 0xC0) == 0x80 {
                        end += 1;
                    }
                    out.push_str(&String::from_utf8_lossy(&self.s[start..end]));
                    self.i = end;
                }
            }
        }
        None
    }
    fn number(&mut self) -> Option<J> {
        let start = self.i;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.i += 1;
            } else {
                break;
            }
        }
        if start == self.i {
            return None;
        }
        std::str::from_utf8(&self.s[start..self.i])
            .ok()?
            .parse::<f64>()
            .ok()
            .map(J::Num)
    }
}

// ───────────────────────── 字段取值 ─────────────────────────

fn js_str(v: &J, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(|s| s.to_string())
}

fn js_bool(v: &J, key: &str) -> Option<bool> {
    v.get(key).and_then(|x| x.as_bool())
}

/// `mesh.<key>` / `source.<key>` / `files.<key>` 任一命中。
fn js_nested_str(v: &J, key: &str) -> Option<String> {
    for block in ["mesh", "source", "files", "importer"] {
        if let Some(s) = v.get(block).and_then(|b| b.get(key)).and_then(|x| x.as_str()) {
            return Some(s.to_string());
        }
    }
    None
}

fn js_nested_u64(v: &J, key: &str) -> Option<u64> {
    for block in ["mesh", "source", "files"] {
        if let Some(n) = v.get(block).and_then(|b| b.get(key)).and_then(|x| x.as_f64()) {
            return Some(n as u64);
        }
    }
    v.get(key).and_then(|x| x.as_f64()).map(|n| n as u64)
}

/// `mesh.parts`：v2 是数组，v1 是数字。
fn js_parts_count(v: &J) -> usize {
    match v.get("mesh").and_then(|m| m.get("parts")) {
        Some(J::Arr(a)) => a.len(),
        Some(J::Num(n)) => *n as usize,
        _ => 0,
    }
}

fn js_parts(v: &J) -> Vec<PartMeta> {
    let Some(arr) = v.get("mesh").and_then(|m| m.get("parts")).and_then(|p| p.as_arr()) else {
        return Vec::new();
    };
    arr.iter()
        .map(|p| PartMeta {
            name: p.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            material: p.get("material").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            tris: p.get("tris").and_then(|x| x.as_f64()).unwrap_or(0.0) as usize,
            verts: p.get("verts").and_then(|x| x.as_f64()).unwrap_or(0.0) as usize,
        })
        .collect()
}

fn js_materials(v: &J) -> Vec<MaterialMeta> {
    let Some(arr) = v.get("materials").and_then(|m| m.as_arr()) else {
        return Vec::new();
    };
    arr.iter()
        .map(|m| {
            let mut d = [0.69f32, 0.69, 0.69];
            if let Some(rgb) = m.get("diffuse").and_then(|x| x.as_arr()) {
                for (i, slot) in d.iter_mut().enumerate() {
                    if let Some(n) = rgb.get(i).and_then(|x| x.as_f64()) {
                        *slot = n as f32;
                    }
                }
            }
            MaterialMeta {
                name: m.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                diffuse: d,
            }
        })
        .collect()
}

fn js_bounds(v: &J) -> Option<Bounds> {
    let b = v.get("mesh")?.get("bounds")?;
    let tri = |key: &str, b: &J| -> Option<[f32; 3]> {
        let a = b.get(key)?.as_arr()?;
        Some([
            a.first()?.as_f64()? as f32,
            a.get(1)?.as_f64()? as f32,
            a.get(2)?.as_f64()? as f32,
        ])
    };
    Some(Bounds {
        min: tri("min", b)?,
        max: tri("max", b)?,
    })
}

fn js_settings(v: &J) -> ImportSettingsView {
    let mut s = ImportSettingsView::default();
    let Some(set) = v.get("importer").and_then(|i| i.get("settings")) else {
        return s;
    };
    if let Some(n) = set.get("scale_factor").and_then(|x| x.as_f64()) {
        s.scale_factor = n as f32;
    }
    if let Some(n) = set.get("global_scale").and_then(|x| x.as_f64()) {
        s.global_scale = n as f32;
    }
    if let Some(x) = set.get("up_axis").and_then(|x| x.as_str()) {
        s.up_axis = x.to_string();
    }
    if let Some(x) = set.get("forward_axis").and_then(|x| x.as_str()) {
        s.forward_axis = x.to_string();
    }
    if let Some(x) = set.get("generate_colliders").and_then(|x| x.as_str()) {
        s.generate_colliders = x.to_string();
    }
    if let Some(b) = set.get("import_materials").and_then(|x| x.as_bool()) {
        s.import_materials = b;
    }
    if let Some(b) = set.get("import_textures").and_then(|x| x.as_bool()) {
        s.import_textures = b;
    }
    s
}

/// 资产目录的绝对路径（实例化/打包用；不由面板显示）。
pub fn asset_dir(project: &Path, asset_id: &str) -> Option<PathBuf> {
    if asset_id.is_empty() || is_abs(asset_id) || asset_id.contains('/') || asset_id.contains('\\') {
        return None;
    }
    let p = project.join("assets").join("models").join(asset_id);
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_roundtrip_basics() {
        let j = parse_json(r#"{"a": 1, "b": [1,2,{"c": "x"}], "d": true, "e": null}"#).unwrap();
        assert_eq!(j.get("a").and_then(|x| x.as_f64()), Some(1.0));
        assert_eq!(j.get("b").and_then(|x| x.as_arr()).map(|a| a.len()), Some(3));
        assert_eq!(
            j.get("b").and_then(|b| b.as_arr()).and_then(|a| a.get(2)).and_then(|o| o.get("c")).and_then(|c| c.as_str()),
            Some("x")
        );
        assert_eq!(j.get("d").and_then(|x| x.as_bool()), Some(true));
    }

    #[test]
    fn json_handles_cjk_and_escapes() {
        let j = parse_json("{\"n\": \"未命名.fbx\", \"q\": \"a\\\"b\"}").unwrap();
        assert_eq!(j.get("n").and_then(|x| x.as_str()), Some("未命名.fbx"));
        assert_eq!(j.get("q").and_then(|x| x.as_str()), Some("a\"b"));
    }

    #[test]
    fn abs_path_detection() {
        assert!(is_abs("C:\\x"));
        assert!(is_abs("/x"));
        assert!(!is_abs("assets/models/apple"));
    }

    #[test]
    fn script_lang() {
        assert_eq!(script_language("hud_ui.becf"), "BECF");
        assert_eq!(script_language("hud.lua"), "Lua");
        assert_eq!(script_language("probe.py"), "Python");
        assert_eq!(script_language("probe.cs"), "C#");
        assert_eq!(script_lang_code("hud_ui.becf"), Some("becf"));
        assert_eq!(script_lang_code("probe.cs"), Some("cs"));
    }

    fn test_tmp(tag: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("assetdb-tests")
            .join(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建 E 盘测试临时目录");
        dir
    }

    #[test]
    fn parse_imported_obj_and_reject_empty() {
        let project = test_tmp("parse-obj");
        let model_dir = project.join("assets/models/demo");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(
            model_dir.join("demo.obj"),
            "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n",
        )
        .unwrap();
        std::fs::write(
            model_dir.join("asset.json"),
            r#"{"schema":"becf.asset/v2","asset_id":"demo","mesh":{"obj":"assets/models/demo/demo.obj","mtl":""},"source":{"file":"assets/models/demo/demo.obj"}}"#,
        )
        .unwrap();

        let report = parse_imported_model(&project, "demo").expect("真实 OBJ 应可解析");
        assert_eq!(report.tris, 1);
        assert_eq!(report.verts, 3);
        assert_eq!(report.obj_rel, "assets/models/demo/demo.obj");

        std::fs::write(model_dir.join("empty.obj"), "").unwrap();
        std::fs::write(
            model_dir.join("asset.json"),
            r#"{"schema":"becf.asset/v2","asset_id":"demo","mesh":{"obj":"assets/models/demo/empty.obj","mtl":""}}"#,
        )
        .unwrap();
        let err = parse_imported_model(&project, "demo").expect_err("空 OBJ 必须失败");
        assert!(err.contains("空"), "错误应可读：{err}");
    }

    #[test]
    fn resolve_and_scan_scripts_reject_invalid_inputs() {
        let project = test_tmp("scripts");
        let scripts = project.join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(scripts.join("plane.cs"), "class Plane {}\n").unwrap();
        std::fs::write(scripts.join("bad.txt"), "x").unwrap();

        let (rel, lang) = resolve_script(&project, "scripts/plane.cs").expect("合法脚本");
        assert_eq!(rel, "scripts/plane.cs");
        assert_eq!(lang, "cs");
        assert!(resolve_script(&project, "scripts/missing.cs").is_err());
        assert!(resolve_script(&project, "scripts/bad.txt").is_err());
        assert!(resolve_script(&project, "../outside.cs").is_err());
        assert!(resolve_script(&project, "E:/outside.cs").is_err());

        let scanned = scan_scripts(&project);
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].rel_path, "scripts/plane.cs");
        assert_eq!(scanned[0].lang, "cs");
    }

    /// 由验收脚本在真实 CLI 导入后设置 `BECF_ACCEPTANCE_PROJECT` 运行；
    /// 未设置时跳过，避免普通单测依赖本机 E 盘验收目录。
    #[test]
    fn acceptance_real_imported_project_assetdb_and_scripts() {
        let Ok(project) = std::env::var("BECF_ACCEPTANCE_PROJECT") else {
            eprintln!("skip: BECF_ACCEPTANCE_PROJECT 未设置");
            return;
        };
        let asset = std::env::var("BECF_ACCEPTANCE_ASSET")
            .unwrap_or_else(|_| "player_accept".to_string());
        let script = std::env::var("BECF_ACCEPTANCE_SCRIPT")
            .unwrap_or_else(|_| "scripts/plane.cs".to_string());

        let tree = scan_project(Path::new(&project));
        let item = tree
            .groups
            .iter()
            .flat_map(|g| g.items.iter())
            .find(|i| i.asset_id.as_deref() == Some(asset.as_str()))
            .unwrap_or_else(|| panic!("AssetDb 未列出已导入资产 {asset}"));
        assert_eq!(item.kind, "model");

        let report = parse_imported_model(Path::new(&project), &asset)
            .unwrap_or_else(|e| panic!("真实 OBJ 解析失败：{e}"));
        assert!(report.tris > 0, "真实 OBJ 三角面必须大于 0");
        assert!(
            report.obj_rel.starts_with(&item.rel),
            "OBJ 路径应位于资产目录 {} 下，实际 {}",
            item.rel,
            report.obj_rel
        );

        let scripts = scan_scripts(Path::new(&project));
        assert!(
            scripts.iter().any(|s| s.rel_path == script && s.lang == "cs"),
            "AssetDb 未列出真实脚本 {script}: {scripts:?}"
        );
        let (resolved, lang) = resolve_script(Path::new(&project), &script)
            .unwrap_or_else(|e| panic!("真实脚本解析失败：{e}"));
        assert_eq!(resolved, script);
        assert_eq!(lang, "cs");

        println!(
            "ACCEPTANCE_ASSETDB asset={} listed_rel={} obj={} tris={} verts={} parts={} script={} lang={}",
            asset, item.rel, report.obj_rel, report.tris, report.verts, report.parts, resolved, lang
        );
    }
}
