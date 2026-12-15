//! # 项目资产数据库（Project / Asset DB）
//!
//! 给 UI 组（Project 面板 / 资产浏览器）、无头工具和打包宿主提供**同一份**资产清单视图，
//! 避免每个调用方自己 `read_dir` + 自己拼路径导致 id 口径不一致。
//!
//! 口径（与编辑器底座其它部分一致）：
//! * 资产 id 一律**项目相对**，形如 `assets/models/knight`、`scenes/main`；
//!   绝对路径、盘符、`..` 一律拒绝（[`check_relative`]）。
//! * guid 由「相对路径」的 sha256 前 16 位派生（[`asset_guid`]），不依赖文件内容，
//!   因此同一路径改名后 guid 变化、内容变化后 guid 不变 —— 与 Unity 的 meta guid 语义不同，
//!   这里只是**稳定引用键**，读写都在本模块，不假装兼容 Unity。
//! * 扫描是纯文件系统操作，不加载模型、不碰 GPU，可以在无头进程里随便调。
//! * 缺失目录不算错误（返回空表），只有「传了绝对路径 id」才报错。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 资产库 schema 标识（写进 `assetdb.json` / 无头输出）。
pub const SCHEMA: &str = "becf.assetdb/v1";

/// 扫描的顶层目录（项目相对）。
pub const SCAN_DIRS: &[&str] = &["assets", "scenes", "scripts", "prefabs"];

/// 资产种类。未知扩展名归 [`AssetKind::Other`]，不丢条目。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AssetKind {
    Model,
    Texture,
    Audio,
    Scene,
    Script,
    Prefab,
    Config,
    Other,
}

impl AssetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AssetKind::Model => "model",
            AssetKind::Texture => "texture",
            AssetKind::Audio => "audio",
            AssetKind::Scene => "scene",
            AssetKind::Script => "script",
            AssetKind::Prefab => "prefab",
            AssetKind::Config => "config",
            AssetKind::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "model" | "mesh" | "模型" => Some(AssetKind::Model),
            "texture" | "image" | "贴图" | "纹理" => Some(AssetKind::Texture),
            "audio" | "sound" | "音频" => Some(AssetKind::Audio),
            "scene" | "场景" => Some(AssetKind::Scene),
            "script" | "脚本" => Some(AssetKind::Script),
            "prefab" | "预制体" => Some(AssetKind::Prefab),
            "config" | "json" | "配置" => Some(AssetKind::Config),
            "other" | "其它" | "其他" => Some(AssetKind::Other),
            _ => None,
        }
    }

    /// 按扩展名判定；大小写不敏感。
    pub fn of_path(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "obj" | "gltf" | "glb" | "fbx" | "dae" | "ply" | "stl" => AssetKind::Model,
            "png" | "jpg" | "jpeg" | "bmp" | "tga" | "ktx" | "dds" | "hdr" => AssetKind::Texture,
            "wav" | "ogg" | "mp3" | "flac" => AssetKind::Audio,
            // `prefabs/<name>.bscene` 是预制体模板（与场景同一文本格式，靠目录区分）；
            // 其余 `.bscene` 才是场景。少了这一条，预制体在 Project 面板里显示成
            // Scene，J 的「实例化到场景」右键项就没有触发条件。
            "bscene" => {
                let in_prefabs = path.components().any(|c| {
                    c.as_os_str()
                        .to_string_lossy()
                        .eq_ignore_ascii_case("prefabs")
                });
                if in_prefabs {
                    AssetKind::Prefab
                } else {
                    AssetKind::Scene
                }
            }
            "becf" | "lua" | "py" | "cs" | "js" => AssetKind::Script,
            "bprefab" => AssetKind::Prefab,
            "json" | "toml" | "ini" => AssetKind::Config,
            _ => AssetKind::Other,
        }
    }
}

/// 一条资产记录。
#[derive(Clone, Debug, PartialEq)]
pub struct AssetEntry {
    /// 项目相对 id，不含扩展名（`assets/models/knight`）。
    pub id: String,
    /// 相对项目根的路径，含扩展名，`/` 分隔（`assets/models/knight.obj`）。
    pub rel: String,
    pub kind: AssetKind,
    /// 文件字节数。
    pub size: u64,
    /// 稳定引用键（[`asset_guid`]）。
    pub guid: String,
}

impl AssetEntry {
    /// 一行摘要（控制台/无头输出用）：`model  assets/models/knight  12.0 KB  g:ab12…`。
    pub fn line(&self) -> String {
        format!(
            "{:<8} {:<44} {:>9}  g:{}",
            self.kind.as_str(),
            self.rel,
            crate::editor_assets::format_bytes(self.size),
            &self.guid[..self.guid.len().min(8)]
        )
    }
}

/// 由相对路径派生稳定引用键（sha256 前 16 位十六进制）。
pub fn asset_guid(rel: &str) -> String {
    let norm = rel.replace('\\', "/");
    crate::asset_import::sha256_hex(norm.as_bytes())
        .chars()
        .take(16)
        .collect()
}

/// 校验并规范化一个「项目相对」路径/id。
///
/// 拒绝：绝对路径、盘符（`C:`）、UNC（`\\`）、任何 `..` 段、空串。
/// 接受：`assets/x.obj`、`assets\x.obj`、`/assets/x.obj`（前导分隔符会被去掉）。
pub fn check_relative(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("资产路径为空".into());
    }
    let unified = s.replace('\\', "/");
    if unified.starts_with("//") {
        return Err(format!("资产路径不得是 UNC 路径：{raw}"));
    }
    let bytes = unified.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(format!("资产路径不得带盘符（必须是项目相对路径）：{raw}"));
    }
    if unified.starts_with('/') {
        return Err(format!("资产路径不得是绝对路径（必须是项目相对路径）：{raw}"));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in unified.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("资产路径不得包含 `..`：{raw}"));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Err(format!("资产路径无效：{raw}"));
    }
    Ok(parts.join("/"))
}

/// 把路径/id 归一成不带扩展名的 id（`assets/x.obj` → `assets/x`）。
pub fn normalize_id(raw: &str) -> Result<String, String> {
    let rel = check_relative(raw)?;
    let p = Path::new(&rel);
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
    if AssetKind::of_path(p) != AssetKind::Other || matches!(ext, "json" | "toml" | "ini") {
        let stem: PathBuf = match p.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => {
                dir.join(p.file_stem().unwrap_or_default())
            }
            _ => PathBuf::from(p.file_stem().unwrap_or_default()),
        };
        return Ok(stem.to_string_lossy().replace('\\', "/"));
    }
    Ok(rel)
}

/// 资产库快照。
#[derive(Clone, Debug, Default)]
pub struct AssetDb {
    /// 项目根（绝对）。
    pub project_root: PathBuf,
    pub schema: String,
    /// 按 rel 升序（BTreeMap 保证稳定，UI 列表不会每帧抖）。
    entries: BTreeMap<String, AssetEntry>,
}

impl AssetDb {
    /// 打开项目并扫描（目录不存在 → 空表，不是错误）。
    pub fn load(project_root: impl AsRef<Path>) -> Self {
        let mut db = AssetDb {
            project_root: project_root.as_ref().to_path_buf(),
            schema: SCHEMA.to_string(),
            entries: BTreeMap::new(),
        };
        db.refresh();
        db
    }

    /// 重新扫描（编辑器「刷新」按钮 / 导入后调用）。
    pub fn refresh(&mut self) {
        self.entries.clear();
        for dir in SCAN_DIRS {
            let root = self.project_root.join(dir);
            if !root.is_dir() {
                continue;
            }
            walk(&self.project_root, &root, &mut self.entries, 0);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 全量条目（rel 升序）。
    pub fn entries(&self) -> impl Iterator<Item = &AssetEntry> {
        self.entries.values()
    }

    /// 按种类过滤。
    pub fn list(&self, kind: AssetKind) -> Vec<&AssetEntry> {
        self.entries.values().filter(|e| e.kind == kind).collect()
    }

    /// 按 id 查（接受带扩展名的 rel，也接受不带扩展名的 id）。
    pub fn get(&self, id: &str) -> Option<&AssetEntry> {
        let rel = check_relative(id).ok()?;
        if let Some(e) = self.entries.get(&rel) {
            return Some(e);
        }
        let norm = normalize_id(&rel).ok()?;
        self.entries.values().find(|e| {
            e.id == norm
                || e.rel == rel
                || e.rel.to_ascii_lowercase() == rel.to_ascii_lowercase()
        })
    }

    /// id/rel → 绝对路径。只做 id 解析，**不**检查文件是否存在（调用方自己判定）。
    pub fn resolve_path(&self, id: &str) -> Option<PathBuf> {
        let e = self.get(id)?;
        Some(self.project_root.join(&e.rel))
    }

    /// 按种类统计（Project 面板分组标题用）。
    pub fn totals(&self) -> (usize, u64) {
        (
            self.entries.len(),
            self.entries.values().map(|e| e.size).sum(),
        )
    }

    /// 无头/日志输出：`becf.assetdb/v1 entries=N total=..` + 每条一行。
    pub fn to_report(&self) -> String {
        let (n, bytes) = self.totals();
        let mut out = format!(
            "{} entries={} total={} root={}\n",
            self.schema,
            n,
            crate::editor_assets::format_bytes(bytes),
            self.project_root.display()
        );
        for e in self.entries.values() {
            out.push_str(&e.line());
            out.push('\n');
        }
        out
    }
}

/// 递归扫描；跳过隐藏目录、`becf_cache`、二进制缓存目录，深度上限 8 层。
fn walk(
    project_root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, AssetEntry>,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "becf_cache" || name == "target" {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            walk(project_root, &path, out, depth + 1);
            continue;
        }
        let Ok(rel) = path.strip_prefix(project_root) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let Ok(id) = normalize_id(&rel) else { continue };
        let kind = AssetKind::of_path(&path);
        out.insert(
            rel.clone(),
            AssetEntry {
                id,
                guid: asset_guid(&rel),
                rel,
                kind,
                size: meta.len(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_project(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "becf_assetdb_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("assets/models")).unwrap();
        std::fs::create_dir_all(p.join("scenes")).unwrap();
        std::fs::create_dir_all(p.join("scripts")).unwrap();
        std::fs::write(p.join("assets/models/knight.obj"), b"o knight\n").unwrap();
        std::fs::write(p.join("assets/tex.png"), b"png").unwrap();
        std::fs::write(p.join("scenes/main.bscene"), b"# becf scene v1\n").unwrap();
        std::fs::write(p.join("scripts/a.becf"), b"fn start() { log(\"x\") }").unwrap();
        p
    }

    #[test]
    fn rejects_absolute_and_dotdot() {
        assert!(check_relative(r"C:\becf\a.obj").is_err());
        assert!(check_relative("/abs/a.obj").is_err());
        assert!(check_relative(r"\\share\a.obj").is_err());
        assert!(check_relative("assets/../a.obj").is_err());
        assert_eq!(check_relative(r"assets\models\knight.obj").unwrap(), "assets/models/knight.obj");
    }

    #[test]
    fn scans_kinds_and_resolves() {
        let p = tmp_project("scan");
        let db = AssetDb::load(&p);
        assert_eq!(db.len(), 4, "{}", db.to_report());
        assert_eq!(db.list(AssetKind::Model).len(), 1);
        assert_eq!(db.list(AssetKind::Scene).len(), 1);
        let e = db.get("assets/models/knight").expect("按 id 命中");
        assert_eq!(e.rel, "assets/models/knight.obj");
        assert_eq!(db.resolve_path("assets/models/knight.obj").unwrap(), p.join("assets/models/knight.obj"));
        assert_eq!(AssetKind::of_path(Path::new("a.CS")), AssetKind::Script);
        let _ = std::fs::remove_dir_all(&p);
    }

    #[test]
    fn guid_is_stable_across_rescans() {
        let p = tmp_project("guid");
        let a = AssetDb::load(&p);
        let b = AssetDb::load(&p);
        assert_eq!(
            a.get("assets/tex.png").unwrap().guid,
            b.get("assets/tex.png").unwrap().guid
        );
        assert_eq!(asset_guid("assets/tex.png").len(), 16);
        let _ = std::fs::remove_dir_all(&p);
    }
}
