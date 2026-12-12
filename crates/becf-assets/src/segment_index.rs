//! 烘焙产物的段索引（`segment_index.json`）。
//!
//! 用途：
//! - 离线审计：`.scene` 里的 `vol#seg` 是否真的存在于某个 `.bf`；
//! - 运行时（becf-engine `model_audit`）：在不打开 DLL、不读物理路径的前提下，
//!   把"段缺失"写成可读 `Issue`，禁止静默回退盒体。
//!
//! 索引只记录逻辑卷名、物理文件名与段名，不含顶点数据。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VolumeIndex {
    /// 物理 .bf 文件名（相对 bf 目录）。
    pub file: String,
    /// 该卷全部段名（与 BfVolume.segments[].name 一致）。
    pub segments: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SegmentIndex {
    /// 逻辑卷名（如 engine_home、char_akari）→ 卷信息。
    pub volumes: BTreeMap<String, VolumeIndex>,
    /// 场景/配置里的卷别名 → 规范卷名（如 engine_home → engine_home_room）。
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
}

impl SegmentIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_volume(
        &mut self,
        logical: impl Into<String>,
        file: impl Into<String>,
        segments: Vec<String>,
    ) {
        self.volumes.insert(
            logical.into(),
            VolumeIndex {
                file: file.into(),
                segments,
            },
        );
    }

    pub fn add_alias(&mut self, alias: impl Into<String>, canonical: impl Into<String>) {
        self.aliases.insert(alias.into(), canonical.into());
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| format!("序列化 segment_index 失败: {e}"))?;
        std::fs::write(path, text)
            .map_err(|e| format!("写 {} 失败: {e}", path.display()))?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("读 {} 失败: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("解析 segment_index 失败: {e}"))
    }

    /// 把场景引用的卷名解析到 (规范卷名, 卷信息)。
    /// 依次尝试：精确逻辑名 → 别名 → 物理文件 stem。
    pub fn resolve<'a>(&'a self, vol: &'a str) -> Option<(&'a str, &'a VolumeIndex)> {
        if let Some(v) = self.volumes.get(vol) {
            return Some((vol, v));
        }
        if let Some(canon) = self.aliases.get(vol) {
            if let Some(v) = self.volumes.get(canon) {
                return Some((canon.as_str(), v));
            }
        }
        // 物理文件名（去扩展名）匹配，容忍 engine_home vs engine_home_room 这类前缀差异
        // 仅在唯一命中时采用，避免误配。
        let mut hits = self
            .volumes
            .iter()
            .filter(|(key, v)| {
                let stem = Path::new(&v.file)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                key.as_str() == vol || stem == vol || stem.starts_with(&format!("{vol}_"))
            })
            .collect::<Vec<_>>();
        if hits.len() == 1 {
            let (k, v) = hits.pop().unwrap();
            return Some((k.as_str(), v));
        }
        None
    }

    /// 判断段名是否命中。场景写 `vol#seg`，bfpack 段名通常是 `model/<seg>`，
    /// 因此同时接受精确匹配与 `model/<seg>` 后缀匹配。
    pub fn segment_exists(volume: &VolumeIndex, seg: &str) -> bool {
        if seg.is_empty() {
            return true; // 只写卷名、未指定段：不判缺失
        }
        volume.segments.iter().any(|name| {
            name == seg
                || name.strip_prefix("model/") == Some(seg)
                || name.strip_prefix("tex/") == Some(seg)
                || name.strip_prefix("mat/") == Some(seg)
        })
    }
}
