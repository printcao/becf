//! 模型 / 纹理导入：GLB、OBJ(+MTL)、FBX(二进制/ASCII)、PNG。
//!
//! 统一输出 [`CpuMesh`]（pos3 + normal3 + uv2 + u32 索引 + 可选骨骼权重）。
//! 不支持的特性返回 [`AssetError::Unsupported`]，不 panic。

pub mod asset;
pub mod fbx;
pub mod glb;
pub mod jpeg_tex;
pub mod obj;
pub mod png_tex;

pub use asset::{
    AnimationInfo, AssetStats, EmbeddedImage, GlbImport, MeshBinding, PbrMaterial, SkinInfo,
};
pub use glb::{
    load_glb, load_glb_full, parse_glb_clips_mapped, parse_glb_rig,
};

use crate::{AssetError, Result};

/// 单网格（烘焙前的中间表示）。
#[derive(Clone, Debug, Default)]
pub struct CpuMesh {
    pub name: String,
    pub material: String,
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    /// 每顶点 4 骨骼索引 + 4 权重（v1 只透传，不做蒙皮）。
    pub skins: Vec<SkinWeight>,
}

impl CpuMesh {
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// 顶点 AABB（min,max）。
    pub fn bounds(&self) -> ([f32; 3], [f32; 3]) {
        crate::model::compute_bounds(self)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SkinWeight {
    pub joints: [u16; 4],
    pub weights: [f32; 4],
}

/// 解码后的纹理（RGBA8）。
#[derive(Clone, Debug, Default)]
pub struct Texture {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Texture {
    pub fn new(name: impl Into<String>, width: u32, height: u32, rgba: Vec<u8>) -> Self {
        Texture {
            name: name.into(),
            width,
            height,
            rgba,
        }
    }

    /// 生成占位纹理（烘焙阶段 WebP/解码失败时回退）：16×16 品红/黑棋盘。
    pub fn placeholder(name: impl Into<String>) -> Self {
        const N: u32 = 16;
        let mut rgba = Vec::with_capacity((N * N * 4) as usize);
        for y in 0..N {
            for x in 0..N {
                let (r, g, b) = if (x / 4 + y / 4) % 2 == 0 {
                    (255, 0, 255)
                } else {
                    (20, 20, 24)
                };
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        Texture::new(name, N, N, rgba)
    }
}

/// 按扩展名分发模型解析。`path` 仅用于判断扩展名与错误信息。
pub fn load_model_file(path: &str, bytes: &[u8]) -> Result<Vec<CpuMesh>> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".glb") {
        glb::load_glb(bytes)
    } else if lower.ends_with(".gltf") {
        Err(AssetError::Unsupported(
            "文本 glTF(.gltf) v1 不支持，请先转成 .glb（内嵌 buffer）".into(),
        ))
    } else if lower.ends_with(".obj") {
        let text = std::str::from_utf8(bytes)
            .map_err(|e| AssetError::Format(format!("OBJ 不是 UTF-8: {e}")))?;
        obj::load_obj(text)
    } else if lower.ends_with(".fbx") {
        fbx::load_fbx(bytes)
    } else {
        Err(AssetError::Unsupported(format!(
            "不支持的模型扩展名: {path}"
        )))
    }
}

/// 按扩展名解码纹理（PNG 直接解；WebP 等返回 Unsupported，由烘焙层回退占位色）。
pub fn load_texture_file(path: &str, bytes: &[u8]) -> Result<Texture> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png") || png_tex::is_png(bytes) {
        png_tex::decode_png(bytes, path)
    } else if lower.ends_with(".webp") {
        Err(AssetError::Unsupported(
            "WebP 解码 v1 未接入（烘焙阶段将回退占位纹理）".into(),
        ))
    } else {
        Err(AssetError::Unsupported(format!(
            "不支持的纹理格式: {path}（v1 仅 PNG）"
        )))
    }
}
