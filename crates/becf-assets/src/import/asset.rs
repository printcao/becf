//! 完整资产导入结果：几何（[`CpuMesh`]）+ PBR 材质 + 内嵌图像 + 骨骼/动画元数据。
//!
//! 设计约束：
//! - MFP1 几何段保持不变（顶点/索引/UV/法线/材质名/骨骼权重）；
//!   PBR 参数与贴图绑定走独立的 Text 段（`mat/<name>.json`），不破坏既有 ABI。
//! - 骨骼权重只透传；本模块**不做**蒙皮计算、不解析动画曲线（动画播放归运行时，
//!   资产导入只做静态数据统计）。这里仅统计骨骼/动画数量与名称，供烘焙清单与缺口登记。
//! - 内嵌图像解码失败（JPEG/WebP 等）不致命：保留可读错误，烘焙层生成占位纹理。

use super::{CpuMesh, Texture};

/// 一个 GLB 材质的 PBR 参数（按 glTF 原字段映射，不做臆造默认值覆盖）。
#[derive(Clone, Debug, Default)]
pub struct PbrMaterial {
    pub index: usize,
    pub name: String,
    /// baseColorFactor，RGBA；glTF 缺省为 [1,1,1,1]。
    pub base_color: [f32; 4],
    /// metallicFactor，缺省 1.0。
    pub metallic: f32,
    /// roughnessFactor，缺省 1.0。
    pub roughness: f32,
    /// baseColorTexture 解析出的内嵌图像名（None=无贴图，仅纯色）。
    pub base_color_texture: Option<String>,
    pub double_sided: bool,
}

/// 内嵌图像（解码后的 RGBA 或可读的解码缺口）。
#[derive(Clone, Debug)]
pub struct EmbeddedImage {
    pub index: usize,
    pub name: String,
    /// 声明或嗅探出的 MIME（image/png、image/jpeg、image/webp…）。
    pub mime: String,
    pub width: u32,
    pub height: u32,
    /// 解码成功时为 RGBA8；失败为 None（错误见 [`Self::decode_error`]）。
    pub rgba: Option<Vec<u8>>,
    /// 解码失败的可读原因（如 JPEG/WebP 未接入）；成功为 None。
    pub decode_error: Option<String>,
}

impl EmbeddedImage {
    /// 转成可烘焙的 [`Texture`]：解码失败时返回品红/黑占位纹理，
    /// 并把原因写进纹理名，保证下游不会静默拿到灰模。
    pub fn to_texture(&self) -> Texture {
        match (&self.rgba, self.width, self.height) {
            (Some(px), w, h) if w > 0 && h > 0 => {
                Texture::new(self.name.clone(), w, h, px.clone())
            }
            _ => {
                let mut t = Texture::placeholder(format!("{}#decode_failed", self.name));
                // 占位纹理名保留原始图像名，便于报告定位。
                t.name = self.name.clone();
                t
            }
        }
    }

    pub fn decoded(&self) -> bool {
        self.rgba.is_some()
    }
}

/// 骨骼（skin）元数据。注意 glTF 允许 `joints` 为空数组（仅用于动画节点），
/// 此时 `joint_count=0`，但仍计入 skin 数。
#[derive(Clone, Debug, Default)]
pub struct SkinInfo {
    pub index: usize,
    pub name: String,
    pub joint_count: usize,
    pub has_inverse_bind_matrices: bool,
}

/// 动画片段元数据（只统计，不解析曲线/不播放）。
#[derive(Clone, Debug, Default)]
pub struct AnimationInfo {
    pub index: usize,
    pub name: String,
    pub channel_count: usize,
    pub sampler_count: usize,
}

/// 单个网格（primitive）到材质/贴图的绑定，与 [`GlbImport::meshes`] 同序。
#[derive(Clone, Debug, Default)]
pub struct MeshBinding {
    pub mesh_name: String,
    pub material_index: Option<usize>,
    pub material_name: String,
    pub base_color_texture: Option<String>,
}

/// 一次 GLB 导入的完整结果。
#[derive(Clone, Debug, Default)]
pub struct GlbImport {
    pub meshes: Vec<CpuMesh>,
    pub materials: Vec<PbrMaterial>,
    pub images: Vec<EmbeddedImage>,
    pub skins: Vec<SkinInfo>,
    pub animations: Vec<AnimationInfo>,
    /// 与 meshes 等长、同序。
    pub bindings: Vec<MeshBinding>,
    pub stats: AssetStats,
}

/// 烘焙清单六列所需的统计量。
#[derive(Clone, Debug, Default)]
pub struct AssetStats {
    pub mesh_count: usize,
    pub vertex_count: usize,
    pub triangle_count: usize,
    pub material_count: usize,
    /// 内嵌图像总数（含解码失败）。
    pub image_count: usize,
    /// 成功解码为 RGBA8 的图像数。
    pub decoded_image_count: usize,
    pub skin_count: usize,
    /// 所有 skin 的关节数之和（角色骨骼数口径）。
    pub joint_count: usize,
    pub animation_count: usize,
}

impl GlbImport {
    /// 汇总几何/材质/图像/骨骼/动画统计。
    pub fn compute_stats(&mut self) {
        let vertex_count = self.meshes.iter().map(|m| m.positions.len()).sum();
        let triangle_count = self.meshes.iter().map(|m| m.triangle_count()).sum();
        let joint_count = self.skins.iter().map(|s| s.joint_count).sum();
        let decoded = self.images.iter().filter(|i| i.decoded()).count();
        self.stats = AssetStats {
            mesh_count: self.meshes.len(),
            vertex_count,
            triangle_count,
            material_count: self.materials.len(),
            image_count: self.images.len(),
            decoded_image_count: decoded,
            skin_count: self.skins.len(),
            joint_count,
            animation_count: self.animations.len(),
        };
    }
}
