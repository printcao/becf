//! 烘焙场景清单（JSON）。
//!
//! 格式（v1，字段均可选，除 models/textures 外）：
//!
//! ```json
//! {
//!   "name": "engine_home_room",
//!   "scene": "home_room",
//!   "depends": ["engine_common"],
//!   "models": [
//!     { "name": "broom", "path": "E:/.../prop_broom.glb" }
//!   ],
//!   "textures": [
//!     { "name": "wall", "path": "E:/.../wall.png" }
//!   ]
//! }
//! ```
//!
//! - `path` 相对路径按清单文件所在目录解析；绝对路径原样使用。
//! - `name` 缺省时取文件名（去扩展名）。
//! - `depends` 写入 Meta 段的 `dep=<volume>` 行，加载器按名解析。
//! - 清单本身是 JSON 文本；`.bf` 只放资产段，config 三层配置不走 `.bf`。

use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub scene: String,
    #[serde(default)]
    pub depends: Vec<String>,
    #[serde(default)]
    pub models: Vec<ModelEntry>,
    #[serde(default)]
    pub textures: Vec<TextureEntry>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ModelEntry {
    #[serde(default)]
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TextureEntry {
    #[serde(default)]
    pub name: String,
    pub path: String,
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("读清单 {} 失败: {e}", path.display()))?;
        let mut m: Manifest = serde_json::from_str(&text)
            .map_err(|e| format!("清单 JSON 解析失败: {e}"))?;
        let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
        for e in &mut m.models {
            e.path = resolve_path(&base, &e.path);
            if e.name.is_empty() {
                e.name = file_stem(&e.path);
            }
        }
        for e in &mut m.textures {
            e.path = resolve_path(&base, &e.path);
            if e.name.is_empty() {
                e.name = file_stem(&e.path);
            }
        }
        if m.name.is_empty() {
            m.name = file_stem(&path.to_string_lossy());
        }
        Ok(m)
    }
}

fn resolve_path(base: &Path, p: &str) -> String {
    let pb = PathBuf::from(p);
    if pb.is_absolute() {
        p.to_string()
    } else {
        base.join(pb).to_string_lossy().into_owned()
    }
}

fn file_stem(p: &str) -> String {
    Path::new(p)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("asset")
        .to_string()
}
