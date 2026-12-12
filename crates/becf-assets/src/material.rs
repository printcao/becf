//! 材质/贴图绑定的 JSON 文本段（`.bf` kind=Text，名 `mat/<stem>.json`）。
//!
//! MFP1 几何段只携带材质名（00 §2.1）；PBR 三参数、baseColorTexture 绑定、
//! 内嵌图像解码缺口统一放这里，供渲染层/编辑器读取。运行时不依赖 serde 反序列化
//! （当前只做烘焙写出），但结构稳定、可被外部工具直接解析。

use crate::import::GlbImport;
use serde::Serialize;

#[derive(Serialize)]
struct MatDto {
    index: usize,
    name: String,
    base_color: [f32; 4],
    metallic: f32,
    roughness: f32,
    base_color_texture: Option<String>,
    double_sided: bool,
}

#[derive(Serialize)]
struct BindDto {
    mesh: String,
    material_index: Option<usize>,
    material_name: String,
    base_color_texture: Option<String>,
}

#[derive(Serialize)]
struct ImageDto {
    index: usize,
    name: String,
    mime: String,
    width: u32,
    height: u32,
    decoded: bool,
    decode_error: Option<String>,
}

#[derive(Serialize)]
struct SkinDto {
    index: usize,
    name: String,
    joint_count: usize,
    has_inverse_bind_matrices: bool,
}

#[derive(Serialize)]
struct AnimDto {
    index: usize,
    name: String,
    channel_count: usize,
    sampler_count: usize,
}

#[derive(Serialize)]
struct StatsDto {
    mesh_count: usize,
    vertex_count: usize,
    triangle_count: usize,
    material_count: usize,
    image_count: usize,
    decoded_image_count: usize,
    skin_count: usize,
    joint_count: usize,
    animation_count: usize,
}

#[derive(Serialize)]
struct MaterialDoc {
    generator: &'static str,
    gltf_version_note: &'static str,
    materials: Vec<MatDto>,
    mesh_bindings: Vec<BindDto>,
    images: Vec<ImageDto>,
    skins: Vec<SkinDto>,
    animations: Vec<AnimDto>,
    stats: StatsDto,
}

/// 把一次 GLB 导入的材质/贴图/骨骼/动画元数据序列化为 pretty JSON。
pub fn materials_json(import: &GlbImport) -> String {
    let doc = MaterialDoc {
        generator: "becf-assets bake-dir",
        gltf_version_note: "PBR 参数按 glTF 原字段映射；缺省值仅在源文件未写时使用",
        materials: import
            .materials
            .iter()
            .map(|m| MatDto {
                index: m.index,
                name: m.name.clone(),
                base_color: m.base_color,
                metallic: m.metallic,
                roughness: m.roughness,
                base_color_texture: m.base_color_texture.clone(),
                double_sided: m.double_sided,
            })
            .collect(),
        mesh_bindings: import
            .bindings
            .iter()
            .map(|b| BindDto {
                mesh: b.mesh_name.clone(),
                material_index: b.material_index,
                material_name: b.material_name.clone(),
                base_color_texture: b.base_color_texture.clone(),
            })
            .collect(),
        images: import
            .images
            .iter()
            .map(|i| ImageDto {
                index: i.index,
                name: i.name.clone(),
                mime: i.mime.clone(),
                width: i.width,
                height: i.height,
                decoded: i.decoded(),
                decode_error: i.decode_error.clone(),
            })
            .collect(),
        skins: import
            .skins
            .iter()
            .map(|s| SkinDto {
                index: s.index,
                name: s.name.clone(),
                joint_count: s.joint_count,
                has_inverse_bind_matrices: s.has_inverse_bind_matrices,
            })
            .collect(),
        animations: import
            .animations
            .iter()
            .map(|a| AnimDto {
                index: a.index,
                name: a.name.clone(),
                channel_count: a.channel_count,
                sampler_count: a.sampler_count,
            })
            .collect(),
        stats: StatsDto {
            mesh_count: import.stats.mesh_count,
            vertex_count: import.stats.vertex_count,
            triangle_count: import.stats.triangle_count,
            material_count: import.stats.material_count,
            image_count: import.stats.image_count,
            decoded_image_count: import.stats.decoded_image_count,
            skin_count: import.stats.skin_count,
            joint_count: import.stats.joint_count,
            animation_count: import.stats.animation_count,
        },
    };
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string())
}
