//! becf-assets：资产容器与导入层。
//!
//! 约定（见 `docs/port/00-资产与产物架构.md`）：
//! - `.bf` 是**唯一资产载体**，魔数 `BECFBF01`，自有段表，禁止 zip/pk 结构；
//! - 模型几何（顶点 / 索引 / UV / 材质名 / 骨骼权重）与媒体（纹理 / 音频 / 动画）都进 `.bf` 段表；
//! - 任何 DLL 都不内嵌资产数据（禁止 `include_bytes!` 资产、禁止 `static` 顶点表）。

pub mod anim;
pub mod audio;
pub mod audio_bundle;
pub mod bf;
pub mod import;
pub mod level;
pub mod manifest;
pub mod material;
pub mod model;
pub mod rig;
pub mod runtime_model;
pub mod segment_index;
/// 骨骼蒙皮/动画姿态求值：引擎与 modelflowpoint.dll 共用的唯一纯函数实现。
pub mod skin;

pub use bf::{BfVolume, SegKind, SegmentMeta, BfWriter, FLAG_ENCRYPTED, FLAG_OBFUSCATED};
pub use import::{
    load_glb_full, load_model_file, load_texture_file, parse_glb_clips_mapped, parse_glb_rig,
    AnimationInfo, AssetStats, CpuMesh, EmbeddedImage, GlbImport, MeshBinding, PbrMaterial, SkinInfo,
    SkinWeight, SkinWeightSet, Texture,
};
pub use material::materials_json;
pub use segment_index::{SegmentIndex, VolumeIndex};
pub use model::{
    decode_models, encode_models, decode_texture, encode_texture, MFP_MAGIC,
};
pub use rig::{
    decode_clips, decode_rig, encode_clips, encode_rig, AnimChannel, AnimClip, AnimPath,
    Interpolation, Joint, Rig, ANM_MAGIC, SKN_MAGIC,
};
pub use skin::{
    anim_sample, bind_globals, compose_trs, deform_normals, deform_positions, effective_ibm,
    globals_from_local, identity4, inverse4, mul4, pose_globals, pose_globals_two,
    pose_skin_matrices, sample_local, skin_matrices, skin_pose, transform_point,
};
pub use anim::{fbx_ticks_to_seconds, AnimationCurve, FBX_KTIME_ONE_SECOND};

/// 资产层错误。构造时传 `String`（`format!`）或 `&str`（见 [`AssetError::fmt`]）。
#[derive(Debug)]
pub enum AssetError {
    Io(String),
    Format(String),
    Unsupported(String),
}

impl AssetError {
    pub fn io(s: impl Into<String>) -> Self {
        AssetError::Io(s.into())
    }
    pub fn fmt(s: impl Into<String>) -> Self {
        AssetError::Format(s.into())
    }
    pub fn unsupported(s: impl Into<String>) -> Self {
        AssetError::Unsupported(s.into())
    }
}

impl std::fmt::Display for AssetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AssetError::Io(s) => write!(f, "io: {s}"),
            AssetError::Format(s) => write!(f, "format: {s}"),
            AssetError::Unsupported(s) => write!(f, "unsupported: {s}"),
        }
    }
}

impl std::error::Error for AssetError {}

pub type Result<T> = std::result::Result<T, AssetError>;
