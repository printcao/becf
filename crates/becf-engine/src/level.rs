//! 运行期 `.level` 挂载与按 segment 取网格（规范 §6）。
//!
//! 进程级单例：`mount` 幂等（同一路径只读一次、只打印一次 mounted），
//! `active()` 供 editor_render / scene_bounds / runlog 等位置查询。
//!
//! 宿主加载场景请用 [`load_world`]：它完成 mount + 读 `scene/<stem>` 文本 +
//! `scene_io::load_world_from_text`，不依赖 `SceneRuntime`（该模块由并行改动负责）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use becf_assets::level::{LevelFile, LevelManifest};
use becf_assets::model::decode_models;
use becf_assets::rig::{AnimClip, Rig};
use becf_assets::SkinWeight;

use crate::entity::EntityWorld;

/// 一个可直接喂给渲染器的网格分片（颜色口径同 `editor_render::Part`）。
#[derive(Clone, Debug)]
pub struct LevelPart {
    pub name: String,
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    /// 每顶点 UV（与 `positions` 等长时 3D 走 GL 纹理采样；空表示无 UV）。
    pub uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    /// 每顶点 4 骨权重；空表示静态网格。
    pub skins: Vec<SkinWeight>,
    /// `0xRRGGBB`。
    pub color: u32,
    /// 反照贴图在 `textures/<id>/` 下的相对路径（MTL `map_Kd`）；`None` = 纯材质色。
    pub map_kd: Option<String>,
}

/// 挂载摘要（`[level] mounted` 证据行字段）。
#[derive(Clone, Debug)]
pub struct LevelStats {
    pub path: PathBuf,
    pub name: String,
    pub models: usize,
    pub bytes: u64,
    pub triangles: usize,
}

/// 已挂载关卡（清单 + 容器 + 解码缓存）。
pub struct Level {
    file: LevelFile,
    manifest: LevelManifest,
    path: PathBuf,
    mesh_cache: Mutex<HashMap<String, Vec<LevelPart>>>,
}

impl Level {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn name(&self) -> &str {
        &self.manifest.name
    }

    pub fn manifest(&self) -> &LevelManifest {
        &self.manifest
    }

    pub fn model_ids(&self) -> Vec<String> {
        self.manifest
            .models
            .iter()
            .map(|m| m.id.clone())
            .collect()
    }

    pub fn scene_segment(&self) -> &str {
        &self.manifest.scene_segment
    }

    /// 骨骼（`skin/<id>`，SKN1）；无则 `None`。
    pub fn skin(&self, id: &str) -> Option<Rig> {
        self.file.skin(id).ok().flatten()
    }

    /// 动画剪辑（`anim/<id>/<clip>`，每段一条 ANM1）。
    pub fn clips(&self, id: &str) -> Vec<AnimClip> {
        self.file.clips(id).unwrap_or_default()
    }

    /// 按 `map_Kd`（`textures/<id>/<file>` 相对路径）取内嵌贴图字节。
    ///
    /// 优先读 `.level` 内嵌 `tex/<id>/<file>` 段；段缺失时回退 `.level` 同级的
    /// `textures/` 落盘副本，两者都没有返回 `None`（调用方用材质色）。
    pub fn texture_bytes(&self, map_kd: &str) -> Option<Vec<u8>> {
        if let Some(meta) = self
            .manifest
            .textures
            .iter()
            .find(|t| t.file == map_kd || t.file.ends_with(map_kd))
        {
            if let Ok(bytes) = self.file.segment_bytes(&meta.segment) {
                return Some(bytes.to_vec());
            }
        }
        let dir = self
            .path
            .parent()
            .map(|p| p.join(map_kd))
            .unwrap_or_else(|| std::path::PathBuf::from(map_kd));
        std::fs::read(&dir).ok()
    }

    /// 清单里登记的所有贴图相对路径（诊断用）。
    pub fn texture_files(&self) -> Vec<String> {
        self.manifest.textures.iter().map(|t| t.file.clone()).collect()
    }

    /// 取某 segment 的编译网格（含材质颜色）；未命中返回 `None`。
    pub fn mesh_parts(&self, segment: &str) -> Option<Vec<LevelPart>> {
        let id = normalize_segment(segment)?;
        if !self.manifest.models.iter().any(|m| m.id == id) {
            // 清单里没有该模型：不解码，直接回退旧路径。
            eprintln!(
                "[level-mesh] segment={segment} normalized={id} 不在 manifest models={:?}",
                self.model_ids()
            );
            return None;
        }

        // 缓存解码结果（同一 segment 每帧可能被查询）。
        {
            let cache = self.mesh_cache.lock().ok()?;
            if let Some(hit) = cache.get(&id) {
                return Some(hit.clone());
            }
        }

        let payload = match self.file.model_payload(&id) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("[level-mesh] model/{id} 读取失败: {e}");
                return None;
            }
        };
        let meshes = match decode_models(payload) {
            Ok(meshes) => meshes,
            Err(e) => {
                eprintln!("[level-mesh] model/{id} 解码失败: {e}");
                return None;
            }
        };
        let mat = self.file.mat(&id).ok().flatten();
        let mut kd_by_group: HashMap<String, [f32; 3]> = HashMap::new();
        let mut map_by_group: HashMap<String, String> = HashMap::new();
        if let Some(mat) = &mat {
            for entry in &mat.meshes {
                kd_by_group.insert(entry.mesh.clone(), entry.kd);
                if let Some(m) = &entry.map_kd {
                    map_by_group.insert(entry.mesh.clone(), m.clone());
                }
            }
        }

        let mut parts = Vec::with_capacity(meshes.len());
        for m in meshes {
            if m.indices.is_empty() {
                continue;
            }
            let group = if m.name.is_empty() {
                m.material.clone()
            } else {
                m.name.clone()
            };
            let kd = kd_by_group
                .get(&group)
                .or_else(|| kd_by_group.get(&m.material))
                .copied();
            let color = match kd {
                Some([r, g, b]) => rgb_to_u32(r, g, b),
                None => 0xB0B0B0,
            };
            let map_kd = map_by_group
                .get(&group)
                .or_else(|| map_by_group.get(&m.material))
                .cloned();
            parts.push(LevelPart {
                name: group,
                positions: m.positions,
                normals: m.normals,
                uvs: m.uvs,
                indices: m.indices,
                skins: m.skins,
                color,
                map_kd,
            });
        }
        if parts.is_empty() {
            return None;
        }

        if let Ok(mut cache) = self.mesh_cache.lock() {
            cache.insert(id, parts.clone());
        }
        Some(parts)
    }
}

static ACTIVE: OnceLock<Mutex<Option<Arc<Level>>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Arc<Level>>> {
    ACTIVE.get_or_init(|| Mutex::new(None))
}

/// 挂载关卡（幂等：同一路径只读一次、只打印一次）。
pub fn mount(path: &Path) -> Result<LevelStats, String> {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

    // 已挂载同一路径：直接返回摘要，不重复读盘/打印。
    if let Ok(guard) = slot().lock() {
        if let Some(level) = guard.as_ref() {
            if level.path == key {
                return Ok(stats_of(level));
            }
        }
    }

    let file = LevelFile::open(path).map_err(|e| format!("LEVEL_INVALID: {e}"))?;
    // 清单/段一致性（§2.2）：joints/clips 与 skin/anim 段必须对得上。
    file.validate_manifest()
        .map_err(|e| format!("LEVEL_INVALID: {e}"))?;
    let manifest = file.manifest().map_err(|e| format!("LEVEL_INVALID: {e}"))?;
    let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let triangles = manifest.totals.triangles as usize;
    let models = manifest.models.len();
    let name = manifest.name.clone();

    let level = Arc::new(Level {
        file,
        manifest,
        path: key.clone(),
        mesh_cache: Mutex::new(HashMap::new()),
    });

    if let Ok(mut guard) = slot().lock() {
        *guard = Some(level.clone());
    }

    eprintln!(
        "[level] mounted path={} name={name} models={models} bytes={bytes} tris={triangles}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("level")
    );

    Ok(LevelStats {
        path: key,
        name,
        models,
        bytes,
        triangles,
    })
}

fn stats_of(level: &Level) -> LevelStats {
    LevelStats {
        path: level.path.clone(),
        name: level.manifest.name.clone(),
        models: level.manifest.models.len(),
        bytes: std::fs::metadata(&level.path).map(|m| m.len()).unwrap_or(0),
        triangles: level.manifest.totals.triangles as usize,
    }
}

/// 当前挂载的关卡（未挂载返回 `None`）。
pub fn active() -> Option<Arc<Level>> {
    slot().lock().ok().and_then(|g| g.clone())
}

/// 扩展名是否为 `.level`。
pub fn is_level_file(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("level"))
        .unwrap_or(false)
}

/// 已挂载关卡的场景文本（`scene/<stem>`）。
pub fn scene_text() -> Option<String> {
    let level = active()?;
    level
        .file
        .scene_text(level.scene_segment())
        .ok()
}

/// 按 segment 取编译网格；未挂载或未命中返回 `None`（调用方回退 OBJ）。
pub fn mesh_parts(segment: &str) -> Option<Vec<LevelPart>> {
    let Some(level) = active() else {
        eprintln!("[level-mesh] segment={segment} 时没有活动关卡");
        return None;
    };
    level.mesh_parts(segment)
}

/// 把场景里的 `volume#segment` / `model/<id>` 归一化为清单模型 id。
pub fn model_id_for_segment(segment: &str) -> Option<String> {
    let level = active()?;
    let id = normalize_segment(segment)?;
    level
        .manifest()
        .models
        .iter()
        .any(|m| m.id == id)
        .then_some(id)
}

/// 按 `map_Kd` 相对路径取当前活动关卡的贴图字节。
pub fn texture_bytes(map_kd: &str) -> Option<Vec<u8>> {
    active()?.texture_bytes(map_kd)
}

/// 挂载并把关卡场景文本解析成世界（宿主入口，替代 SceneRuntime::load_level）。
pub fn load_world(path: &Path) -> Result<EntityWorld, String> {
    mount(path)?;
    let text = scene_text().ok_or_else(|| "关卡缺少 scene 段".to_string())?;
    crate::scene_io::load_world_from_text(&text, &path.display().to_string())
}

/// 宿主启动探测（§6.3）：
/// 1. 环境变量 `BECF_LEVEL`（显式指定，存在才用）；
/// 2. `<project>/scenes/<main_scene 主干>.level`；
/// 3. `<project>/scenes/*.level` 中排序后的第一个。
pub fn detect_for_project(project: &Path, main_scene: Option<&str>) -> Option<PathBuf> {
    if let Ok(env) = std::env::var("BECF_LEVEL") {
        let p = PathBuf::from(env);
        if p.is_file() {
            return Some(p);
        }
    }

    let scenes_dir = project.join("scenes");
    if let Some(rel) = main_scene {
        let stem = Path::new(rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !stem.is_empty() {
            let cand = scenes_dir.join(format!("{stem}.level"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    if let Ok(rd) = std::fs::read_dir(&scenes_dir) {
        let mut levels: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| is_level_file(p) && p.is_file())
            .collect();
        levels.sort();
        if let Some(first) = levels.into_iter().next() {
            return Some(first);
        }
    }
    None
}

/// 归一化场景里的 segment：去 `model/` 前缀、`.obj` 后缀与目录部分。
fn normalize_segment(segment: &str) -> Option<String> {
    let mut s = segment.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(slash) = s.rfind('/') {
        s = &s[slash + 1..];
    }
    if let Some(slash) = s.rfind('\\') {
        s = &s[slash + 1..];
    }
    let lower = s.to_ascii_lowercase();
    if let Some(stripped) = lower.strip_suffix(".obj") {
        s = &s[..stripped.len()];
    }
    if let Some(rest) = s.strip_prefix("model/") {
        s = rest;
    }
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// MTL 线性 Kd → 0xRRGGBB（与 editor_render::linear_to_srgb_byte 同口径）。
fn rgb_to_u32(r: f32, g: f32, b: f32) -> u32 {
    fn byte(c: f32) -> u32 {
        let c = c.clamp(0.0, 1.0);
        let s = if c <= 0.0031308 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        };
        (s * 255.0).round() as u32
    }
    (byte(r) << 16) | (byte(g) << 8) | byte(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_segment_variants() {
        assert_eq!(normalize_segment("ocean").as_deref(), Some("ocean"));
        assert_eq!(normalize_segment("ocean.obj").as_deref(), Some("ocean"));
        assert_eq!(
            normalize_segment("model/ocean").as_deref(),
            Some("ocean")
        );
        assert_eq!(
            normalize_segment("assets/models/ocean/ocean.obj").as_deref(),
            Some("ocean")
        );
        assert_eq!(normalize_segment("  ").is_none(), true);
    }

    #[test]
    fn color_conversion_matches_editor() {
        assert_eq!(rgb_to_u32(0.0, 0.0, 0.0), 0x000000);
        assert_eq!(rgb_to_u32(1.0, 1.0, 1.0), 0xFFFFFF);
        // 0.5 线性 → sRGB 约 188/255。
        let c = rgb_to_u32(0.5, 0.5, 0.5);
        let byte = (c & 0xFF) as u32;
        assert!((180..=195).contains(&byte), "mid gray byte={byte}");
    }
}
