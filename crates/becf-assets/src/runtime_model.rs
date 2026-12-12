//! 运行时模型加载：`.bf` → MFP 网格 + 解码贴图 + 材质槽绑定。
//!
//! 与 `src/bin/bfpreview.rs` 使用同一套解码口径（`decode_models` / `decode_texture`
//! / mat JSON 的 `mesh_bindings`），但把结果缓存为可复用的内存结构，供游戏运行时
//! `draw_world` 每帧直接光栅化，避免重复读盘与解码。
//!
//! 绑定分类（`MeshTexKind`）：
//! - [`MeshTexKind::Textured`]：声明了 `base_color_texture` 且贴图段成功解码；
//! - [`MeshTexKind::SolidColor`]：无贴图但材质给出 `base_color`（如红丝带），
//!   运行时用 1×1 白纹理 × base_color 着色，不是“静默灰模”；
//! - [`MeshTexKind::MissingTexture`]：声明了贴图却找不到/解码失败，或网格完全
//!   没有材质绑定；运行时用品红占位并由宿主记错误日志。
//!
//! 注意：本模块只做**绑定姿态（T-pose）**的静态网格，不做骨骼蒙皮/动画。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use becf_core::texture::Texture as CoreTexture;

use crate::bf::{BfVolume, SegKind};
use crate::model::{decode_models, decode_texture};
use crate::rig::{decode_clips, decode_rig, AnimClip, Rig};
use crate::{AssetError, CpuMesh, SkinWeight};

/// 单个网格的贴图/颜色绑定状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeshTexKind {
    /// 贴图已解码，按 UV 采样。
    Textured,
    /// 无贴图，使用材质 base_color（已转 sRGB）。
    SolidColor,
    /// 缺图/无绑定：运行时必须品红占位并报错。
    MissingTexture,
}

/// 一个可绘制网格（顶点/法线/UV/索引 + 绑定）。
#[derive(Clone, Debug)]
pub struct RuntimeMesh {
    /// 所属模型段名，如 `model/char_akari`。
    pub segment: String,
    /// 网格名（mat `mesh_bindings.mesh` 对应键），如 `akari_body#p1`。
    pub name: String,
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    /// 每顶点 4 关节索引+权重（无皮肤时为空）。关节下标对应 [`RuntimeVolume::rig`]。
    pub skins: Vec<SkinWeight>,
    /// 已解码贴图（Textured 时为 Some）。
    pub texture: Option<Arc<CoreTexture>>,
    /// 贴图逻辑名（如 `Tops`），用于日志。
    pub texture_name: Option<String>,
    /// 无贴图时的 base_color（0xRRGGBB，sRGB）；有贴图时为白。
    pub base_color: u32,
    pub kind: MeshTexKind,
}

/// 一个 `.bf` 卷内全部模型段的运行时缓存。
pub struct RuntimeVolume {
    pub volume: String,
    pub path: PathBuf,
    pub meshes: Vec<RuntimeMesh>,
    /// 贴图逻辑名 → 解码纹理（跨网格共享）。
    pub textures: HashMap<String, Arc<CoreTexture>>,
    pub texture_count: usize,
    pub vertex_count: usize,
    pub triangle_count: usize,
    /// 缺图/解码失败/无绑定的人类可读原因（宿主必须逐条记日志）。
    pub missing: Vec<String>,
    /// 走纯色 base_color 的网格名（信息级日志）。
    pub solid: Vec<String>,
    /// 骨架（SKN1）；无皮肤段时为 None（绑定姿态静态渲染）。
    pub rig: Option<Rig>,
    /// 剪辑名 → 动画（ANM1）。
    pub clips: HashMap<String, AnimClip>,
    /// 首次加载耗时（毫秒）。
    pub load_ms: u128,
}

#[derive(Clone, Default)]
struct MatInfo {
    base: [f32; 4],
    tex: Option<String>,
}

#[derive(Clone, Default)]
struct Binding {
    material_index: Option<usize>,
    tex: Option<String>,
}

/// 线性 base_color → sRGB 字节（与直接采样的 sRGB 贴图口径一致）。
fn linear_to_srgb_byte(c: f32) -> u8 {
    let c = c.clamp(0.0, 1.0);
    let s = if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round() as u8
}

fn base_color_u32(base: [f32; 4]) -> u32 {
    let r = linear_to_srgb_byte(base[0]) as u32;
    let g = linear_to_srgb_byte(base[1]) as u32;
    let b = linear_to_srgb_byte(base[2]) as u32;
    (r << 16) | (g << 8) | b
}

fn non_empty_str(v: Option<&serde_json::Value>) -> Option<String> {
    v.and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 解析 mat JSON：materials 索引表 + mesh_bindings 网格绑定表。
fn parse_material_json(
    json: &serde_json::Value,
) -> (HashMap<usize, MatInfo>, HashMap<String, Binding>) {
    let mut materials = HashMap::new();
    if let Some(arr) = json.get("materials").and_then(|v| v.as_array()) {
        for m in arr {
            let idx = m.get("index").and_then(|v| v.as_u64()).map(|i| i as usize);
            let base = m
                .get("base_color")
                .and_then(|v| v.as_array())
                .map(|a| {
                    let mut out = [1.0f32; 4];
                    for (i, x) in a.iter().take(4).enumerate() {
                        if let Some(f) = x.as_f64() {
                            out[i] = f as f32;
                        }
                    }
                    out
                })
                .unwrap_or([1.0, 1.0, 1.0, 1.0]);
            let tex = non_empty_str(m.get("base_color_texture"));
            if let Some(i) = idx {
                materials.insert(i, MatInfo { base, tex });
            }
        }
    }

    let mut bindings = HashMap::new();
    if let Some(arr) = json.get("mesh_bindings").and_then(|v| v.as_array()) {
        for b in arr {
            let Some(mesh) = non_empty_str(b.get("mesh")) else { continue };
            let material_index = b
                .get("material_index")
                .and_then(|v| v.as_u64())
                .map(|i| i as usize);
            // 绑定里的贴图优先；为空时回退到材质表的 base_color_texture。
            let tex = non_empty_str(b.get("base_color_texture"));
            bindings.insert(
                mesh,
                Binding {
                    material_index,
                    tex,
                },
            );
        }
    }
    (materials, bindings)
}

/// 从 `.bf` 段表加载一个卷的全部模型与贴图。
pub fn load_runtime_volume(volume: &str, path: &Path) -> Result<RuntimeVolume, AssetError> {
    let t0 = Instant::now();
    let path_str = path
        .to_str()
        .ok_or_else(|| AssetError::fmt("卷路径不是合法 UTF-8"))?;
    let vol = BfVolume::open(path_str)
        .map_err(|e| AssetError::fmt(format!("打开失败: {e}")))?;

    // 1) 贴图段：`tex/<stem>/<idx>_<imageName>` → imageName。
    let mut textures: HashMap<String, Arc<CoreTexture>> = HashMap::new();
    let mut texture_errors: Vec<String> = Vec::new();
    for (i, seg) in vol.segments.iter().enumerate() {
        if seg.kind != SegKind::Texture {
            continue;
        }
        let leaf = seg
            .name
            .rsplit('/')
            .next()
            .unwrap_or(&seg.name)
            .to_string();
        let base = leaf
            .split_once('_')
            .map(|(_, b)| b.to_string())
            .unwrap_or(leaf.clone());
        let bytes = vol
            .segment_bytes(i)
            .map_err(|e| AssetError::fmt(format!("贴图段读取失败 {}: {e}", seg.name)))?;
        match decode_texture(&bytes) {
            Ok((w, h, _fmt, rgba)) => match CoreTexture::new(w, h, rgba) {
                Ok(tex) => {
                    textures
                        .entry(base)
                        .or_insert_with(|| Arc::new(tex));
                }
                Err(e) => {
                    texture_errors.push(format!("贴图构造失败 {}: {e}", seg.name));
                }
            },
            Err(e) => {
                texture_errors.push(format!("贴图解码失败 {}: {e}", seg.name));
            }
        }
    }

    // 2) 材质 JSON（取第一个 mat 段；一个卷通常只有一个）。
    let mut materials: HashMap<usize, MatInfo> = HashMap::new();
    let mut bindings: HashMap<String, Binding> = HashMap::new();
    for (i, seg) in vol.segments.iter().enumerate() {
        if seg.kind == SegKind::Text && seg.name.starts_with("mat/") {
            if let Ok(bytes) = vol.segment_bytes(i) {
                let text = String::from_utf8_lossy(bytes);
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                    let (m, b) = parse_material_json(&json);
                    materials = m;
                    bindings = b;
                }
            }
        }
    }

    // 2.5) 骨骼 SKN1 与动画 ANM1 段（BF Anim=3；按名称前缀区分）。
    let mut rig: Option<Rig> = None;
    let mut clips: HashMap<String, AnimClip> = HashMap::new();
    for (i, seg) in vol.segments.iter().enumerate() {
        if seg.kind != SegKind::Anim {
            continue;
        }
        let bytes = match vol.segment_bytes(i) {
            Ok(b) => b,
            Err(e) => {
                texture_errors.push(format!("动画/骨骼段读取失败 {}: {e}", seg.name));
                continue;
            }
        };
        if seg.name.starts_with("skin/") {
            match decode_rig(&bytes) {
                Ok(r) => {
                    if rig.is_some() {
                        texture_errors.push(format!(
                            "卷 `{volume}` 存在多个 skin 段，仅采用第一个（{}）",
                            seg.name
                        ));
                    } else {
                        rig = Some(r);
                    }
                }
                Err(e) => texture_errors.push(format!("SKN1 解码失败 {}: {e}", seg.name)),
            }
        } else if seg.name.starts_with("anim/") {
            match decode_clips(&bytes) {
                Ok(cs) => {
                    for c in cs {
                        clips.insert(c.name.clone(), c);
                    }
                }
                Err(e) => texture_errors.push(format!("ANM1 解码失败 {}: {e}", seg.name)),
            }
        }
    }

    // 3) 模型段 → 网格。
    let mut meshes: Vec<RuntimeMesh> = Vec::new();
    let mut missing: Vec<String> = texture_errors;
    let mut solid: Vec<String> = Vec::new();
    let mut vertex_count = 0usize;
    let mut triangle_count = 0usize;

    for (i, seg) in vol.segments.iter().enumerate() {
        if seg.kind != SegKind::Model {
            continue;
        }
        let bytes = vol
            .segment_bytes(i)
            .map_err(|e| AssetError::fmt(format!("模型段读取失败 {}: {e}", seg.name)))?;
        let decoded: Vec<CpuMesh> = decode_models(&bytes)
            .map_err(|e| AssetError::fmt(format!("MFP 解码失败 {}: {e}", seg.name)))?;
        let stem = seg
            .name
            .strip_prefix("model/")
            .unwrap_or(&seg.name)
            .to_string();

        for m in decoded {
            vertex_count += m.positions.len();
            triangle_count += m.indices.len() / 3;

            // 绑定查找：先按网格名，再按段名（与 bfpreview 一致的回退）。
            let binding = bindings
                .get(&m.name)
                .or_else(|| bindings.get(&stem))
                .cloned()
                .unwrap_or_default();

            let mat = binding
                .material_index
                .and_then(|idx| materials.get(&idx))
                .cloned();

            // 贴图名：绑定优先，其次材质表。
            let tex_name = binding
                .tex
                .clone()
                .or_else(|| mat.as_ref().and_then(|x| x.tex.clone()));

            let base = mat.as_ref().map(|x| x.base).unwrap_or([1.0, 1.0, 1.0, 1.0]);
            let base_color = base_color_u32(base);

            let (kind, texture, texture_name) = if let Some(tn) = tex_name {
                if let Some(tex) = textures.get(&tn) {
                    (
                        MeshTexKind::Textured,
                        Some(tex.clone()),
                        Some(tn),
                    )
                } else {
                    missing.push(format!(
                        "mesh `{}` 声明贴图 `{tn}` 但贴图段缺失/解码失败 → 品红占位",
                        m.name
                    ));
                    (MeshTexKind::MissingTexture, None, Some(tn))
                }
            } else if binding.material_index.is_some() || mat.is_some() {
                // 显式材质但无贴图：用 base_color（如 Ribbon 红）。
                solid.push(format!("{} (base_color=#{:06X})", m.name, base_color));
                (MeshTexKind::SolidColor, None, None)
            } else {
                missing.push(format!(
                    "mesh `{}` 无材质绑定且无 base_color → 品红占位",
                    m.name
                ));
                (MeshTexKind::MissingTexture, None, None)
            };

            meshes.push(RuntimeMesh {
                segment: seg.name.clone(),
                name: m.name,
                positions: m.positions,
                normals: m.normals,
                uvs: m.uvs,
                indices: m.indices,
                skins: m.skins,
                texture,
                texture_name,
                base_color,
                kind,
            });
        }
    }

    let texture_count = textures.len();
    let load_ms = t0.elapsed().as_millis();
    Ok(RuntimeVolume {
        volume: volume.to_string(),
        path: path.to_path_buf(),
        meshes,
        textures,
        texture_count,
        vertex_count,
        triangle_count,
        missing,
        solid,
        rig,
        clips,
        load_ms,
    })
}

/// 在给定搜索根下按 `<volume>.bf` 直接查找；找不到再在专用资产目录内递归。
///
/// 搜索顺序（每个根都先做直接拼接）：
/// 1. `<bf_dir>/<vol>.bf`（开发态 `assets/bf`）；
/// 2. `<exe_dir>/<bf_dir>/<vol>.bf`；
/// 3. `<cwd>/<bf_dir>/<vol>.bf`；
/// 4. `<exe_dir>/<vol>.bf`（pack 把顶层 `.bf` 拷到 dist 根）；
/// 5. `<cwd>/<vol>.bf`；
/// 6. 在专用资产目录（bf_dir / exe_dir/bf_dir / cwd/bf_dir）内递归查找。
///
/// # `BECF_BF_DIR` 语义（独占，不是"再兜一层"）
///
/// 设了 `BECF_BF_DIR` 就**只**在这个目录里找（可用 `;` 分隔多个根），找不到直接返回
/// `None` 让调用方报错。理由：验收脚本靠它指定"现场烘焙卷"，如果找不到还回退到
/// `assets/bf` 里的旧卷，就会拿旧资产冒充新烘焙结果——这正是 2026-12-11 那条
/// "BECF_BF_DIR 不生效"缺陷的实质。
pub fn resolve_volume_file(
    bf_dir: &Path,
    exe_dir: Option<&Path>,
    cwd: &Path,
    volume: &str,
) -> Option<PathBuf> {
    let file = format!("{volume}.bf");

    // 环境变量优先且独占。
    if let Some(raw) = std::env::var_os("BECF_BF_DIR") {
        let raw = raw.to_string_lossy().to_string();
        let mut any_root = false;
        for part in raw.split([';', '|']).map(str::trim).filter(|s| !s.is_empty()) {
            any_root = true;
            let root = PathBuf::from(part);
            let p = root.join(&file);
            if p.is_file() {
                return Some(p);
            }
            if let Some(p) = find_recursive(&root, &file, 6) {
                return Some(p);
            }
        }
        if any_root {
            return None;
        }
    }

    let mut asset_roots: Vec<PathBuf> = Vec::new();
    asset_roots.push(bf_dir.to_path_buf());
    if let Some(exe) = exe_dir {
        asset_roots.push(exe.join(bf_dir));
    }
    asset_roots.push(cwd.join(bf_dir));

    let mut direct_roots = asset_roots.clone();
    if let Some(exe) = exe_dir {
        direct_roots.push(exe.to_path_buf());
    }
    direct_roots.push(cwd.to_path_buf());

    // 去重（保持顺序）。
    let mut seen = HashSet::new();
    let mut uniq: Vec<PathBuf> = Vec::new();
    for r in direct_roots {
        let key = r.to_string_lossy().to_string();
        if seen.insert(key) {
            uniq.push(r);
        }
    }

    for root in &uniq {
        let p = root.join(&file);
        if p.is_file() {
            return Some(p);
        }
    }

    // 递归只在专用资产目录内做，避免扫描 target/refs 等大目录。
    let mut seen_asset = HashSet::new();
    for root in &asset_roots {
        let key = root.to_string_lossy().to_string();
        if !seen_asset.insert(key) {
            continue;
        }
        if let Some(p) = find_recursive(root, &file, 6) {
            return Some(p);
        }
    }
    None
}

fn find_recursive(dir: &Path, file: &str, depth: u32) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for ent in entries.flatten() {
        let p = ent.path();
        if p.is_file() {
            if p.file_name().and_then(|n| n.to_str()) == Some(file) {
                return Some(p);
            }
        } else if p.is_dir() {
            if let Some(found) = find_recursive(&p, file, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_color_converts_to_srgb_bytes() {
        // 0.0 → 0；1.0 → 255；中灰 0.5 线性约 0.735 sRGB ≈ 187。
        assert_eq!(linear_to_srgb_byte(0.0), 0);
        assert_eq!(linear_to_srgb_byte(1.0), 255);
        assert!(linear_to_srgb_byte(0.5) > 180 && linear_to_srgb_byte(0.5) < 195);
    }

    #[test]
    fn resolve_finds_direct_and_exe_root() {
        let tmp = std::env::temp_dir().join(format!("becf_rt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("assets/bf")).unwrap();
        std::fs::write(tmp.join("assets/bf/char_x.bf"), b"x").unwrap();
        std::fs::write(tmp.join("char_y.bf"), b"y").unwrap();

        let cwd = tmp.clone();
        let exe = tmp.join("dist");
        std::fs::create_dir_all(&exe).unwrap();
        std::fs::write(exe.join("char_z.bf"), b"z").unwrap();

        let bf_dir = Path::new("assets/bf");
        assert!(resolve_volume_file(bf_dir, Some(&exe), &cwd, "char_x")
            .unwrap()
            .ends_with("char_x.bf"));
        assert!(resolve_volume_file(bf_dir, Some(&exe), &cwd, "char_y")
            .unwrap()
            .ends_with("char_y.bf"));
        assert!(resolve_volume_file(bf_dir, Some(&exe), &cwd, "char_z")
            .unwrap()
            .ends_with("char_z.bf"));
        assert!(resolve_volume_file(bf_dir, Some(&exe), &cwd, "nope").is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
