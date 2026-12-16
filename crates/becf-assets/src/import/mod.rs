//! 模型 / 纹理导入：GLB、OBJ(+MTL)、FBX(二进制/ASCII)、PNG/JPEG/BMP/TGA。
//!
//! 统一输出 [`CpuMesh`]（pos3 + normal3 + uv2 + u32 索引 + 可选骨骼权重）。
//! 不支持的特性返回 [`AssetError::Unsupported`]，不 panic。

pub mod archive;
pub mod asset;
pub mod bmp_tex;
pub mod fbx;
pub mod glb;
pub mod jpeg_tex;
pub mod meshopt_codec;
pub mod obj;
pub mod png_tex;
pub mod tga_tex;
pub mod unity_mat;

pub use asset::{
    AnimationInfo, AssetStats, EmbeddedImage, GlbImport, MeshBinding, PbrMaterial, SkinInfo,
};
pub use fbx::{
    load_fbx, load_fbx_rig_anim, FbxMaterialInfo, FbxRigAnim, FbxSkinSummary,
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
    /// 第 0 组骨骼权重（glTF `JOINTS_0`/`WEIGHTS_0`）：每顶点 4 骨骼索引 +
    /// 4 权重（v1 只透传，不做蒙皮）。MFP1 几何段与运行时目前只消费这一组。
    pub skins: Vec<SkinWeight>,
    /// 第 1 组及以后的骨骼权重（`JOINTS_1`/`WEIGHTS_1`、`JOINTS_2`/…），
    /// 按 `set_index` 升序。glTF 规范允许每组最多 4 个影响，超过 4 骨骼时
    /// 用额外的 `JOINTS_n`/`WEIGHTS_n` 对承载；导入期原样保留，MFP1 暂不持久化。
    pub extra_skin_sets: Vec<SkinWeightSet>,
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

/// 第 n 组每顶点骨骼权重（glTF `JOINTS_n`/`WEIGHTS_n`，n≥1）。
///
/// 第 0 组为兼容既有 MFP/运行时 ABI 仍放在 [`CpuMesh::skins`]；
/// 其余组按 `set_index` 升序存于 [`CpuMesh::extra_skin_sets`]。
/// 同一 n 的 `JOINTS_n` 与 `WEIGHTS_n` 必须成对出现（glTF 规范）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SkinWeightSet {
    /// glTF 属性后缀 n（`JOINTS_n`/`WEIGHTS_n`）。
    pub set_index: u32,
    /// 每顶点 4 关节索引 + 4 权重；长度通常等于顶点数。
    pub weights: Vec<SkinWeight>,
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
    // 先做真实容器/格式校验：扩展名谎报（如 .zip 实为 7z、.obj 实为 FBX）
    // 必须在这里明确报错，不能静默按错误格式解析。
    archive::verify_extension(path, bytes)?;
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

/// 按扩展名解码纹理（PNG / JPEG / BMP / TGA 直接解；WebP 等返回 Unsupported，
/// 由烘焙层回退占位色）。
///
/// 判定顺序：**先看魔数、再看扩展名**。理由是美术工具经常把 JPEG 存成 `.bmp`、
/// 把带 alpha 的 PNG 存成 `.tga`；只看扩展名会解出「格式不支持」或错色。
/// TGA 没有可靠魔数（文件尾 `TRUEVISION-XFILE` 是可选的），所以 TGA 只能靠扩展名。
pub fn load_texture_file(path: &str, bytes: &[u8]) -> Result<Texture> {
    let lower = path.to_ascii_lowercase();
    // 1) 魔数优先（只看字节，不看扩展名）：PNG / JPEG / BMP 都能自证身份。
    if png_tex::is_png(bytes) {
        return png_tex::decode_png(bytes, path);
    }
    if jpeg_tex::is_jpeg(bytes) {
        return jpeg_tex::decode_jpeg(bytes, path);
    }
    if bmp_tex::is_bmp(bytes) {
        return bmp_tex::decode_bmp(bytes, path);
    }
    // 2) 无魔数或魔数不识别：按扩展名兜底（TGA 只能走这条路）。
    if lower.ends_with(".png") {
        return png_tex::decode_png(bytes, path);
    }
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        return jpeg_tex::decode_jpeg(bytes, path);
    }
    if lower.ends_with(".bmp") {
        return bmp_tex::decode_bmp(bytes, path);
    }
    if lower.ends_with(".tga") {
        return tga_tex::decode_tga(bytes, path);
    }
    if lower.ends_with(".webp") {
        return Err(AssetError::Unsupported(
            "WebP 解码 v1 未接入（烘焙阶段将回退占位纹理）".into(),
        ));
    }
    Err(AssetError::Unsupported(format!(
        "不支持的纹理格式: {path}（支持 PNG / JPG / JPEG / BMP / TGA）"
    )))
}

#[cfg(test)]
mod tex_dispatch_tests {
    use super::*;

    /// 36 字节的 1×1 24 位 BMP（左下角一个白点）。
    fn tiny_bmp() -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"BM");
        v.extend_from_slice(&58u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&54u32.to_le_bytes());
        v.extend_from_slice(&40u32.to_le_bytes());
        v.extend_from_slice(&1i32.to_le_bytes());
        v.extend_from_slice(&1i32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&24u16.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&4u32.to_le_bytes());
        v.extend_from_slice(&2835u32.to_le_bytes());
        v.extend_from_slice(&2835u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&[255, 255, 255, 0]);
        v
    }

    /// 18 字节头的 1×1 32 位 TGA（顶向下，红色）。
    fn tiny_tga() -> Vec<u8> {
        let mut v = vec![0u8; 18];
        v[2] = 2;
        v[12..14].copy_from_slice(&1u16.to_le_bytes());
        v[14..16].copy_from_slice(&1u16.to_le_bytes());
        v[16] = 32;
        v[17] = 0x20;
        v.extend_from_slice(&[0, 0, 255, 255]);
        v
    }

    #[test]
    fn bmp_decodes_by_magic_even_with_wrong_extension() {
        // 美术把 BMP 存成 .png 是常见失误：魔数优先应当仍解出像素。
        let t = load_texture_file("assets/hero.png", &tiny_bmp()).expect("应按 BMP 解出");
        assert_eq!((t.width, t.height), (1, 1));
        assert_eq!(&t.rgba[0..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn tga_decodes_by_extension() {
        let t = load_texture_file("assets/hero.TGA", &tiny_tga()).expect("应按 TGA 解出");
        assert_eq!((t.width, t.height), (1, 1));
        assert_eq!(&t.rgba[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn webp_and_unknown_are_explicitly_unsupported() {
        let e = load_texture_file("a.webp", b"RIFFxxxxWEBP").unwrap_err().to_string();
        assert!(e.contains("WebP"), "{e}");
        let e = load_texture_file("a.gif", b"GIF89a").unwrap_err().to_string();
        assert!(e.contains("支持 PNG / JPG / JPEG / BMP / TGA"), "{e}");
    }
}
