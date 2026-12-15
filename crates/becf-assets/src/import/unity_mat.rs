//! Unity 序列化材质 JSON（`Materials/MAT_*.json`）→ 贴图槽绑定。
//!
//! 实测结构（Aria 包，2026-12-13）：
//! ```json
//! {
//!   "m_Name": "MAT_AriaIdol_Body_2_UI",
//!   "m_SavedProperties": {
//!     "m_TexEnvs": {
//!       "_MainTex": { "m_Texture": { "Name": "AriaIdol_Body_2_D", "IsNull": false } },
//!       "_LightTex": { "m_Texture": { "Name": "AriaIdol_Body_2_N", "IsNull": false } }
//!     }
//!   }
//! }
//! ```
//! 贴图 `Name` **不带扩展名**，实际文件在材质目录的上一级（`*.png`）。
//! 本模块只做“槽位 → 贴图名 → 磁盘文件”的确定性映射，不臆造 PBR 参数；
//! 找不到文件时保留 `resolved=None` 并在报告里登记缺口，绝不静默当成已绑定。

use crate::{AssetError, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 一个贴图槽位绑定。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextureSlot {
    /// Unity 槽位名，如 `_MainTex` / `_LightTex` / `_OtherDataTex`。
    pub slot: String,
    /// `m_Texture.Name`（无扩展名的贴图名）。
    pub texture_name: String,
    /// 解析到的磁盘文件（若已建立索引且命中）。
    pub resolved_file: Option<PathBuf>,
}

impl TextureSlot {
    /// 是否为基础色/漫反射贴图槽（Unity 常见命名）。
    pub fn is_base_color(&self) -> bool {
        matches!(
            self.slot.as_str(),
            "_MainTex" | "_BaseMap" | "_BaseColorMap" | "_UnlitColorMap"
        )
    }
}

/// 一个 Unity 材质的解析结果。
#[derive(Clone, Debug, Default)]
pub struct UnityMaterial {
    /// `m_Name`（缺省回退 `Name`）。
    pub name: String,
    /// 非空贴图槽（按 JSON 出现顺序）。
    pub slots: Vec<TextureSlot>,
}

impl UnityMaterial {
    /// 基础色贴图槽（`_MainTex` 等），没有则 None。
    pub fn base_color_slot(&self) -> Option<&TextureSlot> {
        self.slots.iter().find(|s| s.is_base_color())
    }

    /// 按槽位名取贴图名。
    pub fn texture_name(&self, slot: &str) -> Option<&str> {
        self.slots
            .iter()
            .find(|s| s.slot == slot)
            .map(|s| s.texture_name.as_str())
    }
}

/// 解析单个 Unity 材质 JSON。
pub fn parse_unity_material(json: &str) -> Result<UnityMaterial> {
    let v: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| AssetError::Format(format!("Unity 材质 JSON 解析失败：{e}")))?;

    let name = v
        .get("m_Name")
        .and_then(|x| x.as_str())
        .or_else(|| v.get("Name").and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_string();

    let mut slots = Vec::new();
    if let Some(tex_envs) = v
        .get("m_SavedProperties")
        .and_then(|p| p.get("m_TexEnvs"))
        .and_then(|t| t.as_object())
    {
        for (slot, entry) in tex_envs {
            let tex = entry.get("m_Texture").unwrap_or(&serde_json::Value::Null);
            let is_null = tex
                .get("IsNull")
                .and_then(|b| b.as_bool())
                .unwrap_or(false);
            let tex_name = tex
                .get("Name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .trim();
            // IsNull=true 或 Name 为空：该槽未绑定，跳过（不是错误）。
            if is_null || tex_name.is_empty() {
                continue;
            }
            slots.push(TextureSlot {
                slot: slot.clone(),
                texture_name: tex_name.to_string(),
                resolved_file: None,
            });
        }
    }

    Ok(UnityMaterial { name, slots })
}

/// 贴图文件索引：把“无扩展名的贴图名（小写 stem）”映射到磁盘路径。
#[derive(Clone, Debug, Default)]
pub struct TextureIndex {
    /// key = file_stem 小写；value = 第一个命中的文件。
    by_stem: HashMap<String, PathBuf>,
}

impl TextureIndex {
    /// 递归扫描 `root` 下的图片（png/jpg/jpeg/tga），建立 stem 索引。
    pub fn build(root: &Path) -> std::io::Result<Self> {
        let mut by_stem = HashMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "tga") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        by_stem.entry(stem.to_ascii_lowercase()).or_insert(path);
                    }
                }
            }
        }
        Ok(TextureIndex { by_stem })
    }

    /// 按无扩展名贴图名解析文件；找不到返回 None。
    pub fn resolve(&self, texture_name: &str) -> Option<&Path> {
        self.by_stem
            .get(&texture_name.to_ascii_lowercase())
            .map(|p| p.as_path())
    }

    /// 就地把材质里所有槽位的 `resolved_file` 填上。
    pub fn apply(&self, mat: &mut UnityMaterial) {
        for slot in &mut mat.slots {
            slot.resolved_file = self.resolve(&slot.texture_name).map(|p| p.to_path_buf());
        }
    }
}

/// 扫描目录下全部 `*.json` 材质（不递归）。返回 (材质, 解析错误)；
/// 单个坏文件不影响其它材质导入。
pub fn scan_material_dir(dir: &Path) -> (Vec<UnityMaterial>, Vec<String>) {
    let mut mats = Vec::new();
    let mut errors = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        errors.push(format!("材质目录不可读：{}", dir.display()));
        return (mats, errors);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("json"))
            != Some(true)
        {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("{} 读取失败：{e}", path.display()));
                continue;
            }
        };
        match parse_unity_material(&text) {
            Ok(mut m) => {
                if m.name.is_empty() {
                    m.name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("material")
                        .to_string();
                }
                mats.push(m);
            }
            Err(e) => errors.push(format!("{}：{e}", path.display())),
        }
    }
    mats.sort_by(|a, b| a.name.cmp(&b.name));
    (mats, errors)
}

/// 归一化材质名以便跨格式匹配：小写、去空白/下划线/连字符、去掉结尾 `material`。
///
/// 实测 Aria：FBX 材质对象名是 `MAT_AriaIdol_Body_2_UIMaterial`，
/// Unity 序列化 JSON 文件名/`m_Name` 是 `MAT_AriaIdol_Body_2_UI`，
/// 直接字符串相等会失配。归一化后两者都得到 `matariaidolbody2ui`。
pub fn normalize_mat_name(name: &str) -> String {
    let mut s: String = name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if s.ends_with("material") {
        s.truncate(s.len() - "material".len());
    }
    s
}

/// 把 FBX/OBJ 材质名匹配到一个 Unity 材质（归一化相等；多个候选时取名称最长者）。
pub fn match_unity_material<'a>(
    fbx_material_name: &str,
    unity_mats: &'a [UnityMaterial],
) -> Option<&'a UnityMaterial> {
    let key = normalize_mat_name(fbx_material_name);
    if key.is_empty() {
        return None;
    }
    let mut best: Option<&UnityMaterial> = None;
    for m in unity_mats {
        let mk = normalize_mat_name(&m.name);
        if mk == key {
            return Some(m);
        }
        // 前缀包含（例如 FBX 名多了 `_UIMaterial` 已被后缀处理；这里兜底包含关系）。
        if mk.len() >= 4 && (key.contains(&mk) || mk.contains(&key)) {
            if best.map(|b| b.name.len() < m.name.len()).unwrap_or(true) {
                best = Some(m);
            }
        }
    }
    best
}

/// 便捷入口：扫描材质目录并用 `texture_root` 建立贴图索引，返回材质与缺失贴图清单。
pub fn import_unity_materials(
    material_dir: &Path,
    texture_root: &Path,
) -> Result<(Vec<UnityMaterial>, Vec<String>)> {
    let (mut mats, mut errors) = scan_material_dir(material_dir);
    let index = TextureIndex::build(texture_root)
        .map_err(|e| AssetError::Format(format!("贴图目录扫描失败 {}：{e}", texture_root.display())))?;
    let mut missing = Vec::new();
    for m in &mut mats {
        index.apply(m);
        for slot in &m.slots {
            if slot.resolved_file.is_none() {
                missing.push(format!(
                    "材质 {} 槽 {} 引用的贴图「{}」未在 {} 下找到",
                    m.name,
                    slot.slot,
                    slot.texture_name,
                    texture_root.display()
                ));
            }
        }
    }
    errors.extend(missing);
    Ok((mats, errors))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tex_envs_and_skips_null() {
        let json = r#"{
          "m_Name": "MAT_Body",
          "m_SavedProperties": { "m_TexEnvs": {
            "_MainTex": { "m_Texture": { "Name": "Body_D", "IsNull": false } },
            "_LightTex": { "m_Texture": { "Name": "Body_N", "IsNull": false } },
            "_Empty": { "m_Texture": { "Name": "", "IsNull": true } }
          }}
        }"#;
        let m = parse_unity_material(json).unwrap();
        assert_eq!(m.name, "MAT_Body");
        assert_eq!(m.slots.len(), 2);
        assert_eq!(m.base_color_slot().unwrap().texture_name, "Body_D");
        assert_eq!(m.texture_name("_LightTex"), Some("Body_N"));
    }

    #[test]
    fn resolves_stem_case_insensitive() {
        let dir = std::env::temp_dir().join(format!("becf_unity_mat_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Body_D.PNG"), b"x").unwrap();
        let idx = TextureIndex::build(&dir).unwrap();
        assert!(idx.resolve("body_d").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_aria_materials_if_present() {
        let root = Path::new(
            r"E:\becf\docs\port\资产验收-20261211\aria_src\Avatar_Female_Size01_AriaIdolCuteness_UI",
        );
        let mat_dir = root.join("Materials");
        if !mat_dir.is_dir() {
            eprintln!("[skip] aria materials missing");
            return;
        }
        let (mats, errors) = import_unity_materials(&mat_dir, root).unwrap();
        eprintln!("aria materials={} errors={}", mats.len(), errors.len());
        for m in &mats {
            let main = m.base_color_slot().map(|s| s.texture_name.as_str()).unwrap_or("-");
            let resolved = m
                .base_color_slot()
                .and_then(|s| s.resolved_file.as_ref())
                .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
                .unwrap_or_else(|| "MISSING".into());
            eprintln!("  {} slots={} main={main} file={resolved}", m.name, m.slots.len());
        }
        assert_eq!(mats.len(), 9, "Aria 包应有 9 个材质 JSON");
        // 至少 Body_2 的主贴图应解析到真实 PNG。
        let body2 = mats
            .iter()
            .find(|m| m.name.contains("Body_2"))
            .expect("Body_2 material");
        let main = body2.base_color_slot().expect("_MainTex");
        assert!(main.resolved_file.is_some(), "Body_2 _MainTex 应解析到 PNG");
        // 缺失贴图只登记错误，不致命。
        eprintln!("missing/unresolved notes: {}", errors.len());
    }

    #[test]
    fn fbx_material_names_match_unity_json() {
        let root = Path::new(
            r"E:\becf\docs\port\资产验收-20261211\aria_src\Avatar_Female_Size01_AriaIdolCuteness_UI",
        );
        let mat_dir = root.join("Materials");
        if !mat_dir.is_dir() {
            eprintln!("[skip] aria materials missing");
            return;
        }
        let (mats, _) = import_unity_materials(&mat_dir, root).unwrap();
        let fbx_names = [
            "MAT_AriaIdol_Cuteness_Body_1_UIMaterial",
            "MAT_AriaIdol_Cuteness_Body_2_UIMaterial",
            "MAT_AriaIdol_Face_UIMaterial",
            "MAT_AriaIdol_Weapon_UIMaterial",
            "MAT_AriaIdol_Hair_T_UIMaterial",
            "MAT_HairShadow_UIMaterial",
        ];
        for n in fbx_names {
            let m = match_unity_material(n, &mats)
                .unwrap_or_else(|| panic!("FBX 材质未匹配到 Unity JSON：{n}"));
            eprintln!("{n} -> {} (slots={})", m.name, m.slots.len());
        }
        // Body_1 的主贴图应解析到真实 PNG。
        let body1 = match_unity_material("MAT_AriaIdol_Cuteness_Body_1_UIMaterial", &mats).unwrap();
        assert!(body1.base_color_slot().and_then(|s| s.resolved_file.as_ref()).is_some());
    }
}
