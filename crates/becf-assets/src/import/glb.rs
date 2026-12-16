//! glTF 2.0 二进制 GLB 解析（v1 子集）。
//!
//! 支持：
//! - 12B GLB 头 + JSON/BIN chunk；buffer 可为 BIN 或 `data:` URI（base64）；
//! - bufferView / accessor（componentType 5120/5121/5122/5123/5125/5126，
//!   SCALAR/VEC2/VEC3/VEC4，byteOffset/byteStride/normalized）；
//! - mesh/primitive：POSITION/NORMAL/TEXCOORD_0/JOINTS_n/WEIGHTS_n（n≥0，多组
//!   骨骼权重按 set 保留）/indices/material；
//! - 节点 TRS/matrix 与场景层级，只取世界变换矩阵（父矩阵 × 局部矩阵）；
//! - 材质名。
//!
//! 文本 `.gltf` 经 [`load_gltf_text`] 支持：外部 `.bin`/图片由调用方提供的
//! resolver（通常按 `.gltf` 所在目录读文件）解析；data: URI 与 GLB 同路。
//!
//! Draco 压缩（`KHR_draco_mesh_compression`）由纯 Rust 的 `draco-core` 解码：
//! 图元的 POSITION/NORMAL/TEXCOORD_0/JOINTS_n/WEIGHTS_n（n≥0）与索引按扩展
//! `attributes` 的 Draco unique id 取回；仅当扩展结构缺失（无 bufferView/
//! attributes 映射）或位流解码失败时才返回明确错误，不静默产出空网格。
//!
//! `EXT_meshopt_compression` / `KHR_meshopt_compression`（meshopt 压缩）由
//! 纯 Rust 的 `meshopt-pure` 解码：无未压缩回退的 bufferView 在 accessor
//! 读取时按扩展参数解压（ATTRIBUTES/INDICES/TRIANGLES + 常见 filter）；
//! 带 `buffer` 回退的视图按回退原样解析（符合扩展 fallback 语义）。
//!
//! 不支持（返回明确 [`AssetError::Unsupported`]，不 panic）：
//! - 非三角图元模式（mode != 4）、未知 meshopt mode/filter、
//!   骨骼蒙皮计算（JOINTS/WEIGHTS 仅透传，不做 skinning）、morph target。
//!   动画剪辑元数据由 [`parse_glb_clips_mapped`] 单独解析（不随网格导入自动播放）。

use super::asset::{
    AnimationInfo, EmbeddedImage, GlbImport, MeshBinding, PbrMaterial, SkinInfo,
};
use super::meshopt_codec;
use super::{CpuMesh, SkinWeight, SkinWeightSet};
use crate::{AssetError, Result};
use becf_core::math::Mat4;
use serde_json::Value;
use std::collections::BTreeMap;

const GLB_MAGIC: u32 = 0x4654_6C67;
const CHUNK_JSON: u32 = 0x4E4F_534A;
const CHUNK_BIN: u32 = 0x004E_4942;

const CT_BYTE: u32 = 5120;
const CT_UBYTE: u32 = 5121;
const CT_SHORT: u32 = 5122;
const CT_USHORT: u32 = 5123;
const CT_UINT: u32 = 5125;
const CT_FLOAT: u32 = 5126;

/// 仅取几何（向后兼容入口）。
pub fn load_glb(bytes: &[u8]) -> Result<Vec<CpuMesh>> {
    Ok(parse_glb(bytes)?.meshes)
}

/// 完整导入：几何 + PBR 材质 + 内嵌图像 + 骨骼/动画元数据。
pub fn load_glb_full(bytes: &[u8]) -> Result<GlbImport> {
    parse_glb(bytes)
}

/// 解析文本 glTF 2.0（`.gltf`）。
///
/// 与 [`load_glb_full`] 共用同一套几何/材质/图像逻辑（[`parse_gltf_document`]），
/// 区别只在容器：文本 JSON 没有 BIN chunk，外部 `buffers[].uri`（如 `scene.bin`）
/// 与外部 `images[].uri` 由 `resolve` 按源文件目录读取。
///
/// - `data:` URI 照旧 base64 解码；
/// - 外部 buffer 读不到 → 返回**点名文件**的可读错误（不静默、不跨 buffer 复用）；
/// - 外部图片读不到/解码失败 → 不致命：对应 [`EmbeddedImage::decode_error`]
///   记录原因，烘焙层回退占位纹理/纯色（调用方应把原因写进 dependencies）。
///
/// `resolve` 入参是 JSON 里的原始 URI（可能是相对路径、percent-encoded 或带
/// query/fragment），返回文件字节；读不到返回 `None`。调用方通常用 `.gltf`
/// 所在目录拼接相对路径。
pub fn load_gltf_text(
    json: &str,
    resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> Result<GlbImport> {
    let gltf: Value = serde_json::from_str(json.trim())
        .map_err(|e| AssetError::Format(format!("gltf JSON 解析失败: {e}")))?;
    if let Some(version) = gltf
        .get("asset")
        .and_then(|a| a.get("version"))
        .and_then(Value::as_str)
    {
        if !version.starts_with("2") {
            return Err(AssetError::Unsupported(format!(
                "仅支持 glTF 2.0，检测到 asset.version={version}"
            )));
        }
    }
    // Draco 图元在 parse_gltf_document 内按 primitive 解码（扩展结构缺失/
    // 位流损坏才报错）；文本 glTF 的外部 .bin 由 resolve 提供。
    let buffers = parse_buffers_with(&gltf, &[], resolve)?;
    parse_gltf_document(&gltf, buffers, Some(resolve))
}

fn parse_glb(bytes: &[u8]) -> Result<GlbImport> {
    if bytes.len() < 12 {
        return Err(AssetError::Format("GLB 不足 12 字节头".into()));
    }
    let magic = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    if magic != GLB_MAGIC {
        return Err(AssetError::Format("不是 GLB（magic 错误）".into()));
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if version != 2 {
        return Err(AssetError::Unsupported(format!(
            "GLB 版本 {version}，仅支持 glTF 2.0"
        )));
    }
    let total = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if total > bytes.len() {
        return Err(AssetError::Format(format!(
            "GLB 声明长度 {total} 超过实际 {}B",
            bytes.len()
        )));
    }

    let mut json_bytes: Option<&[u8]> = None;
    let mut bin_bytes: Option<&[u8]> = None;
    let mut pos = 12;
    while pos + 8 <= total {
        let clen = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let ctype = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap());
        let start = pos + 8;
        let end = start + clen;
        if end > total {
            return Err(AssetError::Format("GLB chunk 越界".into()));
        }
        match ctype {
            CHUNK_JSON => json_bytes = Some(&bytes[start..end]),
            CHUNK_BIN => bin_bytes = Some(&bytes[start..end]),
            _ => { /* 未知 chunk 忽略（如 BIN 之外的扩展 chunk） */ }
        }
        pos = end;
    }

    let json_raw = json_bytes.ok_or_else(|| AssetError::Format("GLB 缺少 JSON chunk".into()))?;
    // JSON chunk 用空格/0 填充，trim 后解析。
    let json_str = std::str::from_utf8(json_raw)
        .map_err(|e| AssetError::Format(format!("GLB JSON 非 UTF-8: {e}")))?;
    let gltf: Value = serde_json::from_str(json_str.trim())
        .map_err(|e| AssetError::Format(format!("GLB JSON 解析失败: {e}")))?;
    // Draco 图元在 parse_gltf_document 内按 primitive 解码。

    let bin = bin_bytes.unwrap_or(&[]);
    let buffers = parse_buffers(&gltf, bin)?;
    parse_gltf_document(&gltf, buffers, None)
}

/// 拿到 `gltf` JSON 与已解析 buffers 之后的统一文档解析：
/// 图像 / PBR 材质 / 骨骼动画统计 / 节点世界矩阵 / 网格图元 → [`GlbImport`]。
///
/// GLB 容器路径与文本 glTF 路径（[`load_gltf_text`]）共用本函数，
/// 避免两份几何/材质逻辑漂移。`image_resolver` 仅文本 glTF 传 `Some`
/// （读取相对 URI 的外部图片）；GLB 传 `None`，外部图片维持“占位 + 错误原因”。
/// 预检 meshopt 压缩 bufferView（`EXT_meshopt_compression` /
/// `KHR_meshopt_compression`）。
///
/// 无未压缩回退（`bufferView.buffer` 缺省）的视图在此做结构与 mode/filter
/// 校验，未知值/非法组合立即报错；真正的位流解码延迟到 accessor/图像字节
/// 读取时（见 [`GltfCtx::accessor_bytes`] 与 [`GltfCtx::read_buffer_view_bytes`]）。
/// 有回退（`bufferView.buffer` 存在）的视图按回退原样解析，不校验扩展。
fn validate_meshopt_compressed_views(gltf: &Value) -> Result<()> {
    let Some(views) = gltf.get("bufferViews").and_then(Value::as_array) else {
        return Ok(());
    };
    for (bi, bv) in views.iter().enumerate() {
        let Some((ext_name, ext)) = meshopt_codec::extension_value(bv) else {
            continue;
        };
        if bv.get("buffer").is_some() {
            // 有未压缩回退：扩展被忽略，按回退数据解析（fallback 语义）。
            continue;
        }
        meshopt_codec::parse_params(ext_name, ext, bi)?;
    }
    Ok(())
}

fn parse_gltf_document(
    gltf: &Value,
    buffers: Vec<Vec<u8>>,
    image_resolver: Option<&dyn Fn(&str) -> Option<Vec<u8>>>,
) -> Result<GlbImport> {
    // meshopt（EXT/KHR_meshopt_compression）：先预检无回退视图的结构与
    // mode/filter；实际解压在 accessor_bytes/read_buffer_view_bytes 中惰性完成。
    // 有未压缩回退的视图不受影响，按回退字节解析。
    validate_meshopt_compressed_views(gltf)?;
    let ctx = GltfCtx { gltf, buffers };

    // 内嵌图像（先于材质：baseColorTexture 经 textures.source 指向 images）。
    let images = parse_images(&ctx, image_resolver)?;
    // PBR 材质（baseColor/roughness/metallic/贴图绑定）。
    let pbr_materials = parse_materials(gltf, &images);
    // 骨骼与动画元数据（只统计；不做蒙皮/动画播放）。
    let skins = parse_skins(&gltf);
    let animations = parse_animations(&gltf);

    // 场景层级：计算每个节点的世界矩阵。
    let nodes = gltf.get("nodes").and_then(Value::as_array);
    let mut world = vec![Mat4::identity(); nodes.map(|n| n.len()).unwrap_or(0)];
    if let Some(nodes) = nodes {
        let scene_idx = gltf
            .get("scene")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let roots = gltf
            .get("scenes")
            .and_then(|s| s.get(scene_idx))
            .and_then(|s| s.get("nodes"))
            .and_then(Value::as_array);
        if let Some(roots) = roots {
            for r in roots {
                if let Some(i) = r.as_u64() {
                    walk_node(i as usize, &ctx, &Mat4::identity(), &mut world, nodes)?;
                }
            }
        } else {
            // 无 scenes 时把所有根节点（无 parent）当根。
            let mut has_parent = vec![false; nodes.len()];
            for n in nodes {
                if let Some(children) = n.get("children").and_then(Value::as_array) {
                    for c in children {
                        if let Some(ci) = c.as_u64() {
                            if (ci as usize) < has_parent.len() {
                                has_parent[ci as usize] = true;
                            }
                        }
                    }
                }
            }
            for (i, _) in nodes.iter().enumerate() {
                if !has_parent[i] {
                    walk_node(i, &ctx, &Mat4::identity(), &mut world, nodes)?;
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut bindings: Vec<MeshBinding> = Vec::new();
    let meshes = gltf.get("meshes").and_then(Value::as_array);
    let materials = gltf.get("materials").and_then(Value::as_array);

    if let Some(meshes) = meshes {
        for (mi, mesh) in meshes.iter().enumerate() {
            let mesh_name = mesh
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let prims = mesh.get("primitives").and_then(Value::as_array);
            let Some(prims) = prims else { continue };

            for (pi, prim) in prims.iter().enumerate() {
                let mode = prim.get("mode").and_then(Value::as_u64).unwrap_or(4);
                if mode != 4 {
                    return Err(AssetError::Unsupported(format!(
                        "mesh {mi} primitive {pi} mode={mode}：v1 仅支持三角列表(4)"
                    )));
                }

                let attrs = prim.get("attributes").ok_or_else(|| {
                    AssetError::Format(format!("mesh {mi} primitive {pi} 缺少 attributes"))
                })?;
                let pos_acc = attrs
                    .get("POSITION")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| {
                        AssetError::Format(format!(
                            "mesh {mi} primitive {pi} 缺少 POSITION accessor"
                        ))
                    })? as usize;

                // Draco 压缩图元：属性/索引都在 Draco 位流里，对应 accessor
                // 不挂 bufferView，必须先解码；未压缩图元维持原 accessor 读取。
                let draco_ext = prim
                    .get("extensions")
                    .and_then(|e| e.get("KHR_draco_mesh_compression"));
                let has_indices_accessor =
                    prim.get("indices").and_then(Value::as_u64).is_some();
                let draco = match draco_ext {
                    Some(ext) => Some(decode_draco_primitive(
                        &ctx,
                        ext,
                        mi,
                        pi,
                        has_indices_accessor,
                    )?),
                    None => None,
                };

                let positions = if let Some(d) = &draco {
                    d.positions.clone()
                } else {
                    ctx.read_vec3_f32(pos_acc)?
                };
                let indices = if let Some(d) = &draco {
                    match &d.indices {
                        Some(idx) => idx.clone(),
                        // 非索引图元：按顶点顺序生成。
                        None => (0..positions.len() as u32).collect(),
                    }
                } else {
                    match prim.get("indices").and_then(Value::as_u64) {
                        Some(a) => ctx.read_indices(a as usize)?,
                        None => (0..positions.len() as u32).collect(),
                    }
                };
                let normals = if let Some(n) = draco.as_ref().and_then(|d| d.normals.clone()) {
                    n
                } else if let Some(a) = attrs.get("NORMAL").and_then(Value::as_u64) {
                    ctx.read_vec3_f32(a as usize)?
                } else {
                    compute_normals(&positions, &indices)
                };
                let uvs = if let Some(u) = draco.as_ref().and_then(|d| d.uvs.clone()) {
                    u
                } else if let Some(a) = attrs.get("TEXCOORD_0").and_then(Value::as_u64) {
                    ctx.read_vec2_f32(a as usize)?
                } else {
                    vec![[0.0, 0.0]; positions.len()]
                };
                // 多组骨骼权重（JOINTS_n/WEIGHTS_n）：第 0 组进 `skins`
                // （兼容 MFP/运行时），n>=1 进 `extra_skin_sets`。Draco 解码
                // 与普通 accessor 两条路径共用同一套成对/长度校验。
                let (skins, extra_skin_sets) = if let Some(d) = draco.as_ref() {
                    split_skin_sets(d.skin_sets.clone())
                } else {
                    read_accessor_skin_sets(&ctx, attrs, mi, pi)?
                };

                // 节点世界变换：找到引用该 mesh 的节点（取第一个）。
                let world_mat = find_mesh_world(&world, nodes, mi);
                let (positions, normals) = transform_geometry(&positions, &normals, &world_mat);

                let mat_idx = prim
                    .get("material")
                    .and_then(Value::as_u64)
                    .map(|i| i as usize);
                let mat_value =
                    mat_idx.and_then(|i| materials.and_then(|ms| ms.get(i)));
                let material = mat_value
                    .and_then(|m| m.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                // PBR 贴图绑定来自已解析的材质表（baseColorTexture → image 名）。
                let base_color_texture = mat_idx
                    .and_then(|i| pbr_materials.get(i))
                    .and_then(|p| p.base_color_texture.clone());

                let name = if prims.len() > 1 {
                    format!("{mesh_name}#p{pi}")
                } else {
                    mesh_name.clone()
                };

                out.push(CpuMesh {
                    name: name.clone(),
                    material,
                    positions,
                    normals,
                    uvs,
                    indices,
                    skins,
                    extra_skin_sets,
                });
                bindings.push(MeshBinding {
                    mesh_name: name,
                    material_index: mat_idx,
                    material_name: mat_value
                        .and_then(|m| m.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    base_color_texture,
                });
            }
        }
    }

    if out.is_empty() {
        return Err(AssetError::Unsupported(
            "GLB 中没有可烘焙的三角网格（可能是纯动画/空场景）".into(),
        ));
    }

    let mut import = GlbImport {
        meshes: out,
        materials: pbr_materials,
        images,
        skins,
        animations,
        bindings,
        stats: Default::default(),
    };
    import.compute_stats();
    Ok(import)
}

/// 读取一个 bufferView 的原始字节（内嵌图像/Draco 位流用；不做 accessor 步进）。
///
/// 无未压缩回退的 meshopt 压缩视图会先解压（图像/Draco 位流实际不会使用
/// meshopt，但保持与 accessor 路径一致的明确行为，避免把压缩位流当原始字节）。
fn read_buffer_view_bytes(ctx: &GltfCtx, bv_idx: usize) -> Result<Vec<u8>> {
    let bv = ctx.buffer_view(bv_idx)?;
    if let Some((ext_name, ext)) = meshopt_codec::extension_value(bv) {
        if bv.get("buffer").is_none() {
            let params = meshopt_codec::parse_params(ext_name, ext, bv_idx)?;
            let buf = ctx.buffers.get(params.buffer).ok_or_else(|| {
                AssetError::Format(format!(
                    "bufferView {bv_idx} {ext_name}: 压缩数据所在 buffer {} 不存在",
                    params.buffer
                ))
            })?;
            let start = params.byte_offset;
            let end = start.checked_add(params.byte_length).ok_or_else(|| {
                AssetError::Format(format!("bufferView {bv_idx} 压缩数据偏移溢出"))
            })?;
            if end > buf.len() {
                return Err(AssetError::Format(format!(
                    "bufferView {bv_idx} {ext_name}: 压缩数据越界（off={start}, len={}, buffer={}",
                    params.byte_length,
                    buf.len()
                )));
            }
            return meshopt_codec::decode(&params, &buf[start..end], bv_idx, ext_name);
        }
    }
    let buf_idx = bv.get("buffer").and_then(Value::as_u64).unwrap_or(0) as usize;
    let buf = ctx
        .buffers
        .get(buf_idx)
        .ok_or_else(|| AssetError::Format(format!("image buffer {buf_idx} 不存在")))?;
    let off = bv.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let len = bv
        .get("byteLength")
        .and_then(Value::as_u64)
        .ok_or_else(|| AssetError::Format("image bufferView 缺 byteLength".into()))?
        as usize;
    let end = off
        .checked_add(len)
        .ok_or_else(|| AssetError::Format("image bufferView 长度溢出".into()))?;
    if end > buf.len() {
        return Err(AssetError::Format(format!(
            "image bufferView {bv_idx} 越界（off={off}, len={len}, buf={}",
            buf.len()
        )));
    }
    Ok(buf[off..end].to_vec())
}

/// 一个 Draco 压缩图元解码后的几何通道（均按顶点/point 顺序）。
struct DracoGeometry {
    positions: Vec<[f32; 3]>,
    /// 仅当 glTF primitive 带 indices accessor 时为 `Some`（解码出的三角形索引）。
    indices: Option<Vec<u32>>,
    normals: Option<Vec<[f32; 3]>>,
    uvs: Option<Vec<[f32; 2]>>,
    /// 全部 JOINTS_n/WEIGHTS_n 组（n≥0），按 set_index 升序。
    skin_sets: Vec<DracoSkinSet>,
}

/// Draco 解码出的一组骨骼权重（glTF `JOINTS_n`/`WEIGHTS_n`）。
#[derive(Clone)]
struct DracoSkinSet {
    set_index: u32,
    weights: Vec<SkinWeight>,
}

/// 解码一个 `KHR_draco_mesh_compression` 图元。
///
/// glTF 扩展的 `attributes` 把语义名（POSITION/NORMAL/...）映射到 Draco
/// 内部 attribute unique id；`bufferView` 指向原始 Draco 位流。压缩后的
/// accessor 不挂 bufferView，因此几何必须从这里取回，不能走普通 accessor 读取。
///
/// 仅在扩展结构缺失（无 bufferView/attributes 映射、unique id 不存在）或
/// 位流解码失败时返回错误；错误信息带 mesh/primitive 下标与解码器原文。
fn decode_draco_primitive(
    ctx: &GltfCtx,
    ext: &Value,
    mesh_idx: usize,
    prim_idx: usize,
    has_indices_accessor: bool,
) -> Result<DracoGeometry> {
    let bv_idx = ext
        .get("bufferView")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            AssetError::Format(format!(
                "mesh {mesh_idx} primitive {prim_idx}: KHR_draco_mesh_compression 缺 bufferView"
            ))
        })? as usize;
    let payload = read_buffer_view_bytes(ctx, bv_idx)?;

    let mut decoder_buf = draco_core::DecoderBuffer::new(&payload);
    let mut draco_mesh = draco_core::Mesh::new();
    draco_core::MeshDecoder::new()
        .decode(&mut decoder_buf, &mut draco_mesh)
        .map_err(|e| {
            AssetError::Unsupported(format!(
                "mesh {mesh_idx} primitive {prim_idx}: KHR_draco_mesh_compression 解码失败\
                 （Draco 位流损坏/版本不支持/数据截断）: {e:?}"
            ))
        })?;

    let npoints = draco_mesh.num_points();
    let attr_map = ext
        .get("attributes")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            AssetError::Format(format!(
                "mesh {mesh_idx} primitive {prim_idx}: KHR_draco_mesh_compression 缺 attributes 映射"
            ))
        })?;

    // 按语义取解码后的 f32 通道。Draco unique id 查不到时明确报错，不静默丢属性。
    let read_channel = |semantic: &str, comps: usize| -> Result<Vec<f32>> {
        let uid = attr_map
            .get(semantic)
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                AssetError::Format(format!(
                    "mesh {mesh_idx} primitive {prim_idx}: Draco attributes 缺 {semantic} 映射"
                ))
            })? as u32;
        let att_idx = draco_mesh.attribute_id_by_unique_id(uid);
        if att_idx < 0 {
            return Err(AssetError::Format(format!(
                "mesh {mesh_idx} primitive {prim_idx}: Draco 流中找不到 {semantic} 的 attribute unique id {uid}"
            )));
        }
        let att = draco_mesh.attribute(att_idx);
        let mut values = att.read_f32s(npoints, comps);
        // read_f32s 对整数属性只做宽化、不做归一化；归一化整数（如 WEIGHTS_0
        // 的 normalized u8/u16）需自行除以类型最大值。
        if att.normalized() {
            let scale = match att.data_type() {
                draco_core::DataType::Uint8 => 255.0,
                draco_core::DataType::Int8 => 127.0,
                draco_core::DataType::Uint16 => 65535.0,
                draco_core::DataType::Int16 => 32767.0,
                _ => 1.0,
            };
            if scale != 1.0 {
                for v in &mut values {
                    *v /= scale;
                }
            }
        }
        Ok(values)
    };

    let positions_flat = read_channel("POSITION", 3)?;
    let positions: Vec<[f32; 3]> = positions_flat
        .chunks_exact(3)
        .map(|c| [c[0], c[1], c[2]])
        .collect();

    let normals = if attr_map.contains_key("NORMAL") {
        let f = read_channel("NORMAL", 3)?;
        Some(
            f.chunks_exact(3)
                .map(|c| [c[0], c[1], c[2]])
                .collect(),
        )
    } else {
        None
    };
    let uvs = if attr_map.contains_key("TEXCOORD_0") {
        let f = read_channel("TEXCOORD_0", 2)?;
        Some(f.chunks_exact(2).map(|c| [c[0], c[1]]).collect())
    } else {
        None
    };
    // 多组骨骼权重：JOINTS_n/WEIGHTS_n 必须成对（collect_skin_semantics 校验），
    // 按 n 升序解码；整数 JOINTS 取整为 u16，归一化 WEIGHTS 已在 read_channel 缩放。
    let skin_pairs = collect_skin_semantics(
        attr_map,
        &format!("mesh {mesh_idx} primitive {prim_idx} Draco 扩展 attributes"),
    )?;
    let mut skin_sets = Vec::with_capacity(skin_pairs.len());
    for set_index in skin_pairs.keys().copied() {
        let joint_name = format!("JOINTS_{set_index}");
        let weight_name = format!("WEIGHTS_{set_index}");
        let jf = read_channel(&joint_name, 4)?;
        let wf = read_channel(&weight_name, 4)?;
        let joints = joints_from_f32(&jf);
        let weights = weights_from_f32(&wf);
        let per_vertex = zip_skin_channels(
            set_index,
            joints,
            weights,
            &format!("mesh {mesh_idx} primitive {prim_idx}"),
        )?;
        skin_sets.push(DracoSkinSet {
            set_index,
            weights: per_vertex,
        });
    }

    // 索引：仅当 glTF 声明了 indices accessor 时取 Draco 面；非索引图元
    // （无 indices）由调用方按顶点顺序生成。
    let indices = if has_indices_accessor {
        let mut out = Vec::with_capacity(draco_mesh.num_faces() * 3);
        for face in draco_mesh.faces() {
            out.push(face[0].0);
            out.push(face[1].0);
            out.push(face[2].0);
        }
        Some(out)
    } else {
        None
    };

    Ok(DracoGeometry {
        positions,
        indices,
        normals,
        uvs,
        skin_sets,
    })
}

/// 解析 `JOINTS_n`/`WEIGHTS_n` 语义名的后缀 n；不匹配（含裸 `JOINTS`）返回 None。
fn skin_attr_suffix(name: &str, prefix: &str) -> Option<u32> {
    let rest = name.strip_prefix(prefix)?;
    if rest.is_empty() {
        return None;
    }
    rest.parse::<u32>().ok()
}

/// 从 primitive `attributes`（普通 accessor 下标）或 Draco 扩展 `attributes`
/// （Draco unique id）映射中收集成对的 `JOINTS_n`/`WEIGHTS_n` 引用。
///
/// glTF 规范：对任意 n，`JOINTS_n` 与 `WEIGHTS_n` 必须同时存在或同时缺失。
/// 只出现一侧属于损坏资产，显式报错而不是静默丢权重；返回按 n 升序的
/// `(joints_ref, weights_ref)`。
fn collect_skin_semantics(
    attrs: &serde_json::Map<String, Value>,
    context: &str,
) -> Result<BTreeMap<u32, (u64, u64)>> {
    let mut pairs: BTreeMap<u32, (Option<u64>, Option<u64>)> = BTreeMap::new();
    for (name, value) in attrs {
        let Some(id) = value.as_u64() else {
            return Err(AssetError::Format(format!(
                "{context}: {name} 必须是整数 accessor/unique-id，实际为 {value}"
            )));
        };
        if let Some(n) = skin_attr_suffix(name, "JOINTS_") {
            pairs.entry(n).or_default().0 = Some(id);
        } else if let Some(n) = skin_attr_suffix(name, "WEIGHTS_") {
            pairs.entry(n).or_default().1 = Some(id);
        }
    }

    let mut out = BTreeMap::new();
    for (n, (joints, weights)) in pairs {
        match (joints, weights) {
            (Some(j), Some(w)) => {
                out.insert(n, (j, w));
            }
            (None, Some(_)) => {
                return Err(AssetError::Format(format!(
                    "{context}: 声明了 WEIGHTS_{n} 但缺少成对的 JOINTS_{n}"
                )));
            }
            (Some(_), None) => {
                return Err(AssetError::Format(format!(
                    "{context}: 声明了 JOINTS_{n} 但缺少成对的 WEIGHTS_{n}"
                )));
            }
            (None, None) => unreachable!("BTreeMap 条目至少有一侧为 Some"),
        }
    }
    Ok(out)
}

/// f32 通道（每顶点 4 分量）转 u16 关节索引：四舍五入并夹到 u16 范围。
fn joints_from_f32(values: &[f32]) -> Vec<[u16; 4]> {
    values
        .chunks_exact(4)
        .map(|c| {
            [
                c[0].round().clamp(0.0, 65535.0) as u16,
                c[1].round().clamp(0.0, 65535.0) as u16,
                c[2].round().clamp(0.0, 65535.0) as u16,
                c[3].round().clamp(0.0, 65535.0) as u16,
            ]
        })
        .collect()
}

/// f32 通道（每顶点 4 分量）转权重数组。
fn weights_from_f32(values: &[f32]) -> Vec<[f32; 4]> {
    values
        .chunks_exact(4)
        .map(|c| [c[0], c[1], c[2], c[3]])
        .collect()
}

/// 把同一组的关节/权重通道按顶点 zip；两侧顶点数不一致属于损坏数据，
/// 显式报错（旧实现静默 zip 截断，多组场景下更容易丢数据）。
fn zip_skin_channels(
    set_index: u32,
    joints: Vec<[u16; 4]>,
    weights: Vec<[f32; 4]>,
    context: &str,
) -> Result<Vec<SkinWeight>> {
    if joints.len() != weights.len() {
        return Err(AssetError::Format(format!(
            "{context}: JOINTS_{set_index} 有 {} 个顶点而 WEIGHTS_{set_index} 有 {} 个，必须一致",
            joints.len(),
            weights.len()
        )));
    }
    Ok(joints
        .into_iter()
        .zip(weights)
        .map(|(joints, weights)| SkinWeight { joints, weights })
        .collect())
}

/// 把解码出的权重组拆成第 0 组（`CpuMesh.skins`）与 n≥1 的额外组；
/// 额外组按 `set_index` 升序（调用前已排序，这里再保险一次）。
fn split_skin_sets(
    mut sets: Vec<DracoSkinSet>,
) -> (Vec<SkinWeight>, Vec<SkinWeightSet>) {
    sets.sort_by_key(|s| s.set_index);
    let mut first = Vec::new();
    let mut extra = Vec::new();
    for set in sets {
        if set.set_index == 0 {
            first = set.weights;
        } else {
            extra.push(SkinWeightSet {
                set_index: set.set_index,
                weights: set.weights,
            });
        }
    }
    (first, extra)
}

/// 普通（未压缩）图元：从 primitive `attributes` 的 accessor 下标读取全部
/// `JOINTS_n`/`WEIGHTS_n`。第 0 组返回给 `CpuMesh.skins`，其余进
/// `CpuMesh.extra_skin_sets`。
fn read_accessor_skin_sets(
    ctx: &GltfCtx,
    attrs: &Value,
    mesh_idx: usize,
    prim_idx: usize,
) -> Result<(Vec<SkinWeight>, Vec<SkinWeightSet>)> {
    let context = format!("mesh {mesh_idx} primitive {prim_idx}");
    let Some(obj) = attrs.as_object() else {
        return Err(AssetError::Format(format!(
            "{context}: attributes 不是 JSON 对象"
        )));
    };
    let pairs = collect_skin_semantics(obj, &context)?;
    let mut first = Vec::new();
    let mut extra = Vec::new();
    for (set_index, (joint_acc, weight_acc)) in pairs {
        let joints = ctx.read_joints(
            joint_acc as usize,
            &format!("JOINTS_{set_index}"),
        )?;
        let weights = ctx.read_vec4_f32(weight_acc as usize)?;
        let per_vertex = zip_skin_channels(set_index, joints, weights, &context)?;
        if set_index == 0 {
            first = per_vertex;
        } else {
            extra.push(SkinWeightSet {
                set_index,
                weights: per_vertex,
            });
        }
    }
    Ok((first, extra))
}

/// 解析 images[]：bufferView / data URI / 外部相对 URI（需 `resolve`）；
/// PNG/JPEG 立即解码，WebP/未知格式/外部文件缺失登记为 `decode_error`
/// （占位纹理，不致命、不 panic）。
fn parse_images(
    ctx: &GltfCtx,
    resolve: Option<&dyn Fn(&str) -> Option<Vec<u8>>>,
) -> Result<Vec<EmbeddedImage>> {
    let Some(arr) = ctx.gltf.get("images").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for (i, img) in arr.iter().enumerate() {
        let name = img
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("image_{i}"));
        let declared_mime = img
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        // 取原始字节：bufferView 优先，其次 data URI，最后外部相对 URI（resolver）。
        let mut fetch_error: Option<String> = None;
        let bytes: Option<Vec<u8>> = if let Some(bv) = img.get("bufferView").and_then(Value::as_u64)
        {
            Some(read_buffer_view_bytes(ctx, bv as usize)?)
        } else if let Some(uri) = img.get("uri").and_then(Value::as_str) {
            if let Some(data) = uri.strip_prefix("data:") {
                let comma = data.find(',').ok_or_else(|| {
                    AssetError::Format(format!("image {i} data URI 缺逗号"))
                })?;
                let meta = &data[..comma];
                let b64 = &data[comma + 1..];
                if !meta.contains("base64") {
                    return Err(AssetError::Unsupported(format!(
                        "image {i} data URI 非 base64"
                    )));
                }
                Some(base64_decode(b64.trim())?)
            } else if let Some(resolve) = resolve {
                // 文本 glTF：相对路径由调用方按源文件目录读取；读不到不致命，
                // 记录原因并回退占位纹理（见下方 decode_error）。
                match resolve(uri) {
                    Some(raw) => Some(raw),
                    None => {
                        fetch_error = Some(format!(
                            "外部图像 `{uri}` 无法读取（文件缺失/目录不可用）；已回退占位纹理/纯色"
                        ));
                        None
                    }
                }
            } else {
                // GLB 纯字节路径：没有目录解析器，外部 URI 无法读取。
                fetch_error = Some(
                    "外部 URI 图像在 GLB 纯字节路径下无法解析（请改用文本 .gltf 入口或内嵌 data URI）"
                        .into(),
                );
                None
            }
        } else {
            fetch_error = Some("图像既无 bufferView 也无 uri".into());
            None
        };

        let Some(bytes) = bytes else {
            out.push(EmbeddedImage {
                index: i,
                name,
                mime: declared_mime,
                width: 0,
                height: 0,
                rgba: None,
                decode_error: Some(fetch_error.unwrap_or_else(|| {
                    "图像无可用字节（bufferView/uri 均缺失）".into()
                })),
            });
            continue;
        };

        // 魔数优先（防止导出器把 JPEG 误标成 PNG 或反之），声明 MIME 仅兜底。
        let is_png = crate::import::png_tex::is_png(&bytes);
        let is_jpg = crate::import::jpeg_tex::is_jpeg(&bytes);
        let is_webp = bytes.len() > 12
            && &bytes[0..4] == b"RIFF"
            && &bytes[8..12] == b"WEBP";
        let kind: &str = if is_png {
            "image/png"
        } else if is_jpg {
            "image/jpeg"
        } else if is_webp {
            "image/webp"
        } else if !declared_mime.is_empty() {
            declared_mime.as_str()
        } else {
            "application/octet-stream"
        };
        let mime = kind.to_string();

        // 先在 match 借用结束后再 move mime/name，避免 E0505。
        let decoded: (u32, u32, Option<Vec<u8>>, Option<String>) = match kind {
            "image/png" => match crate::import::png_tex::decode_png(&bytes, &name) {
                Ok(t) => (t.width, t.height, Some(t.rgba), None),
                Err(e) => (0, 0, None, Some(format!("PNG 解码失败：{e}"))),
            },
            "image/jpeg" => match crate::import::jpeg_tex::decode_jpeg(&bytes, &name) {
                Ok(t) => (t.width, t.height, Some(t.rgba), None),
                Err(e) => (0, 0, None, Some(e.to_string())),
            },
            "image/webp" => (
                0,
                0,
                None,
                Some("WebP 内嵌图解码未接入（v1 仅 PNG/JPEG；烘焙回退占位纹理）".into()),
            ),
            other => (
                0,
                0,
                None,
                Some(format!("不支持的图像格式 {other}（v1 仅 PNG/JPEG）")),
            ),
        };
        let (width, height, rgba, decode_error) = decoded;
        out.push(EmbeddedImage {
            index: i,
            name,
            mime,
            width,
            height,
            rgba,
            decode_error,
        });
    }
    Ok(out)
}

/// 解析 materials[]：PBR 三参数 + baseColorTexture→image 名。
fn parse_materials(gltf: &Value, images: &[EmbeddedImage]) -> Vec<PbrMaterial> {
    let Some(arr) = gltf.get("materials").and_then(Value::as_array) else {
        return Vec::new();
    };
    // textures[].source 是 image 索引。
    let textures = gltf.get("textures").and_then(Value::as_array);
    let image_name = |tex_idx: u64| -> Option<String> {
        let src = textures?
            .get(tex_idx as usize)?
            .get("source")
            .and_then(Value::as_u64)? as usize;
        images.get(src).map(|im| im.name.clone())
    };

    let mut out = Vec::with_capacity(arr.len());
    for (i, m) in arr.iter().enumerate() {
        let name = m
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let pbr = m.get("pbrMetallicRoughness");
        let base_color = pbr
            .and_then(|p| p.get("baseColorFactor"))
            .and_then(|f| f.as_array())
            .map(|a| {
                let mut c = [1.0f32; 4];
                for k in 0..4 {
                    c[k] = a.get(k).and_then(Value::as_f64).unwrap_or(1.0) as f32;
                }
                c
            })
            .unwrap_or([1.0, 1.0, 1.0, 1.0]);
        let metallic = pbr
            .and_then(|p| p.get("metallicFactor"))
            .and_then(Value::as_f64)
            .unwrap_or(1.0) as f32;
        let roughness = pbr
            .and_then(|p| p.get("roughnessFactor"))
            .and_then(Value::as_f64)
            .unwrap_or(1.0) as f32;
        let base_color_texture = pbr
            .and_then(|p| p.get("baseColorTexture"))
            .and_then(|t| t.get("index"))
            .and_then(Value::as_u64)
            .and_then(image_name);
        let double_sided = m
            .get("doubleSided")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        out.push(PbrMaterial {
            index: i,
            name,
            base_color,
            metallic,
            roughness,
            base_color_texture,
            double_sided,
        });
    }
    out
}

fn parse_skins(gltf: &Value) -> Vec<SkinInfo> {
    let Some(arr) = gltf.get("skins").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .map(|(i, s)| SkinInfo {
            index: i,
            name: s.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            joint_count: s
                .get("joints")
                .and_then(Value::as_array)
                .map(|j| j.len())
                .unwrap_or(0),
            has_inverse_bind_matrices: s.get("inverseBindMatrices").is_some(),
        })
        .collect()
}

fn parse_animations(gltf: &Value) -> Vec<AnimationInfo> {
    let Some(arr) = gltf.get("animations").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .map(|(i, a)| AnimationInfo {
            index: i,
            name: a.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            channel_count: a.get("channels").and_then(Value::as_array).map(|c| c.len()).unwrap_or(0),
            sampler_count: a.get("samplers").and_then(Value::as_array).map(|s| s.len()).unwrap_or(0),
        })
        .collect()
}

// ---------------- 真骨骼/动画解析（SKN1/ANM1 烘焙） ----------------

use std::collections::HashMap;

use crate::rig::{AnimChannel, AnimClip, AnimPath, Interpolation, Joint, Rig};

/// 拆出 GLB 的 JSON 与 BIN chunk（不做几何解析）。
fn split_glb_chunks(bytes: &[u8]) -> Result<(Value, Vec<u8>)> {
    if bytes.len() < 12 || u32::from_le_bytes(bytes[0..4].try_into().unwrap()) != GLB_MAGIC {
        return Err(AssetError::Format("不是合法 GLB（magic/长度）".into()));
    }
    let total = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if total > bytes.len() {
        return Err(AssetError::Format("GLB 声明长度超过实际字节".into()));
    }
    let mut json_bytes: Option<&[u8]> = None;
    let mut bin_bytes: Option<&[u8]> = None;
    let mut pos = 12;
    while pos + 8 <= total {
        let clen = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let ctype = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap());
        let start = pos + 8;
        let end = start + clen;
        if end > total {
            return Err(AssetError::Format("GLB chunk 越界".into()));
        }
        match ctype {
            CHUNK_JSON => json_bytes = Some(&bytes[start..end]),
            CHUNK_BIN => bin_bytes = Some(&bytes[start..end]),
            _ => {}
        }
        pos = end;
    }
    let json_raw = json_bytes.ok_or_else(|| AssetError::Format("GLB 缺 JSON chunk".into()))?;
    let gltf: Value = serde_json::from_str(
        std::str::from_utf8(json_raw)
            .map_err(|e| AssetError::Format(format!("GLB JSON 非 UTF-8: {e}")))?
            .trim(),
    )
    .map_err(|e| AssetError::Format(format!("GLB JSON 解析失败: {e}")))?;
    Ok((gltf, bin_bytes.unwrap_or(&[]).to_vec()))
}

fn node_name(nodes: &[Value], i: usize) -> String {
    nodes
        .get(i)
        .and_then(|n| n.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("node{i}"))
}

/// 解析第一个 skin 的关节层级、局部 TRS 与 IBM，得到可烘焙的 [`Rig`]。
/// 无 skin 时返回空 Rig（调用方据此判定“无骨骼”）。
pub fn parse_glb_rig(bytes: &[u8]) -> Result<Rig> {
    let (gltf, bin) = split_glb_chunks(bytes)?;
    // 骨骼/动画路径不读网格属性：Draco 压缩只影响几何，关节层级与动画
    // accessor 未压缩，无需因 Draco 扩展整体拒绝。
    let ctx = GltfCtx {
        gltf: &gltf,
        buffers: parse_buffers(&gltf, &bin)?,
    };
    let Some(skins) = gltf.get("skins").and_then(Value::as_array) else {
        return Ok(Rig::default());
    };
    let Some(skin) = skins.first() else {
        return Ok(Rig::default());
    };
    let nodes = gltf.get("nodes").and_then(Value::as_array).ok_or_else(|| {
        AssetError::Format("skin 存在但 GLB 无 nodes".into())
    })?;
    let joint_nodes: Vec<usize> = skin
        .get("joints")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_u64)
                .map(|i| i as usize)
                .collect()
        })
        .unwrap_or_default();

    // 父节点映射。
    let mut parent_of = vec![-1i32; nodes.len()];
    for (i, n) in nodes.iter().enumerate() {
        if let Some(children) = n.get("children").and_then(Value::as_array) {
            for c in children.iter().filter_map(Value::as_u64) {
                if (c as usize) < parent_of.len() {
                    parent_of[c as usize] = i as i32;
                }
            }
        }
    }

    // 节点下标 → 关节数组下标（skin.joints 的位置）。父节点若不是关节
    // （如场景根/网格节点），在蒙皮空间里按单位根处理（这些节点在 akari 为单位变换）。
    let mut node_to_joint: HashMap<usize, usize> = HashMap::new();
    for (ji, &ni) in joint_nodes.iter().enumerate() {
        node_to_joint.insert(ni, ji);
    }

    // IBM（缺失则单位阵）。
    let ibms: Vec<[f32; 16]> = match skin.get("inverseBindMatrices").and_then(Value::as_u64) {
        Some(acc) => {
            let m = ctx.read_mat4_f32(acc as usize)?;
            if m.len() != joint_nodes.len() {
                return Err(AssetError::Format(format!(
                    "IBM 数量 {} 与 joints {} 不符",
                    m.len(),
                    joint_nodes.len()
                )));
            }
            m
        }
        None => vec![crate::rig::Joint::default().ibm; joint_nodes.len()],
    };

    let mut joints = Vec::with_capacity(joint_nodes.len());
    for (ji, &ni) in joint_nodes.iter().enumerate() {
        let node = nodes.get(ni).ok_or_else(|| {
            AssetError::Format(format!("skin joint {ji} 指向不存在的 node {ni}"))
        })?;
        // 关节节点的局部变换：优先 matrix（Khronos 样本如 RiggedSimple 的关节用 matrix 给出），
        // 分解为 T*R*S 后照常烘焙；否则读 translation/rotation/scale。
        let (translation, rotation, scale) = if let Some(arr) = node.get("matrix").and_then(Value::as_array) {
            if arr.len() != 16 {
                return Err(AssetError::Format(format!(
                    "关节 `{}` 的 matrix 必须 16 个元素",
                    node_name(nodes, ni)
                )));
            }
            let mut m = [0.0f32; 16];
            for (k, x) in arr.iter().enumerate() {
                m[k] = x.as_f64().ok_or_else(|| {
                    AssetError::Format(format!("关节 `{}` 的 matrix 含非数值", node_name(nodes, ni)))
                })? as f32;
            }
            decompose_matrix_trs(&m)?
        } else {
            let translation = node
                .get("translation")
                .and_then(Value::as_array)
                .map(|a| {
                    let mut v = [0.0f32; 3];
                    for (k, x) in a.iter().take(3).enumerate() {
                        v[k] = x.as_f64().unwrap_or(0.0) as f32;
                    }
                    v
                })
                .unwrap_or([0.0; 3]);
            let rotation = node
                .get("rotation")
                .and_then(Value::as_array)
                .map(|a| {
                    let mut v = [0.0f32, 0.0, 0.0, 1.0];
                    for (k, x) in a.iter().take(4).enumerate() {
                        v[k] = x.as_f64().unwrap_or(if k == 3 { 1.0 } else { 0.0 }) as f32;
                    }
                    v
                })
                .unwrap_or([0.0, 0.0, 0.0, 1.0]);
            let scale = node
                .get("scale")
                .and_then(Value::as_array)
                .map(|a| {
                    let mut v = [1.0f32; 3];
                    for (k, x) in a.iter().take(3).enumerate() {
                        v[k] = x.as_f64().unwrap_or(1.0) as f32;
                    }
                    v
                })
                .unwrap_or([1.0; 3]);
            (translation, rotation, scale)
        };
        let parent_node = parent_of[ni];
        // 仅当父节点本身也是 skin 关节时才建立关节父子关系；否则 -1（蒙皮根）。
        let parent_joint = if parent_node >= 0 {
            node_to_joint
                .get(&(parent_node as usize))
                .copied()
                .map(|p| p as i32)
                .unwrap_or(-1)
        } else {
            -1
        };
        joints.push(Joint {
            name: node_name(nodes, ni),
            parent: parent_joint,
            translation,
            rotation,
            scale,
            ibm: ibms[ji],
        });
    }
    Ok(Rig { joints })
}

/// 解析动画剪辑，并把通道目标节点按**骨名**重映射到目标骨架的关节下标。
///
/// `name_to_joint` 来自角色骨架（如 char_akari）。动画库（anim_ual/anim_miko）
/// 自身无 skin，其通道目标是它自己的节点；同名即同一 VRoid 骨。
/// 任一通道目标骨在目标骨架中缺失时返回错误（不静默丢弃）。
pub fn parse_glb_clips_mapped(
    bytes: &[u8],
    name_to_joint: &HashMap<String, u32>,
    only: Option<&[String]>,
) -> Result<Vec<AnimClip>> {
    let (gltf, bin) = split_glb_chunks(bytes)?;
    let ctx = GltfCtx {
        gltf: &gltf,
        buffers: parse_buffers(&gltf, &bin)?,
    };
    let nodes = gltf.get("nodes").and_then(Value::as_array);
    let Some(anims) = gltf.get("animations").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();

    for anim in anims {
        let name = anim
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(want) = only {
            if !want.iter().any(|w| w == &name) {
                continue;
            }
        }
        let samplers = anim
            .get("samplers")
            .and_then(Value::as_array)
            .ok_or_else(|| AssetError::Format(format!("clip `{name}` 缺 samplers")))?;
        let channels = anim
            .get("channels")
            .and_then(Value::as_array)
            .ok_or_else(|| AssetError::Format(format!("clip `{name}` 缺 channels")))?;

        let mut duration = 0.0f32;
        let mut parsed_channels = Vec::new();
        for ch in channels {
            let target = ch.get("target").ok_or_else(|| {
                AssetError::Format(format!("clip `{name}` channel 缺 target"))
            })?;
            let node_idx = target
                .get("node")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    AssetError::Format(format!("clip `{name}` channel target 缺 node"))
                })? as usize;
            let path_str = target
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let path = match path_str {
                "translation" => AnimPath::Translation,
                "rotation" => AnimPath::Rotation,
                "scale" => AnimPath::Scale,
                other => {
                    return Err(AssetError::Unsupported(format!(
                        "clip `{name}` 不支持的动画 path `{other}`"
                    )))
                }
            };
            let node_name = nodes
                .and_then(|ns| ns.get(node_idx))
                .and_then(|n| n.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let Some(&joint) = name_to_joint.get(&node_name) else {
                return Err(AssetError::Format(format!(
                    "clip `{name}` 目标骨 `{node_name}`(node {node_idx}) 不在目标骨架中；拒绝静默丢弃"
                )));
            };

            let sampler_idx = ch
                .get("sampler")
                .and_then(Value::as_u64)
                .ok_or_else(|| AssetError::Format(format!("clip `{name}` channel 缺 sampler")))?
                as usize;
            let sampler = samplers
                .get(sampler_idx)
                .ok_or_else(|| AssetError::Format("sampler 下标越界".to_string()))?;
            let interp_str = sampler
                .get("interpolation")
                .and_then(Value::as_str)
                .unwrap_or("LINEAR");
            let interpolation = match interp_str {
                "LINEAR" => Interpolation::Linear,
                "STEP" => Interpolation::Step,
                "CUBICSPLINE" => {
                    return Err(AssetError::Unsupported(format!(
                        "clip `{name}` 使用 CUBICSPLINE，当前烘焙器不支持（实测动画库均为 LINEAR）"
                    )))
                }
                other => {
                    return Err(AssetError::Unsupported(format!(
                        "clip `{name}` 未知 interpolation `{other}`"
                    )))
                }
            };
            let input_acc = sampler
                .get("input")
                .and_then(Value::as_u64)
                .ok_or_else(|| AssetError::Format("sampler 缺 input".to_string()))? as usize;
            let output_acc = sampler
                .get("output")
                .and_then(Value::as_u64)
                .ok_or_else(|| AssetError::Format("sampler 缺 output".to_string()))? as usize;

            let times = ctx.read_scalar_f32(input_acc)?;
            if let Some(last) = times.last() {
                duration = duration.max(*last);
            }
            let values: Vec<f32> = match path {
                AnimPath::Translation | AnimPath::Scale => ctx
                    .read_vec3_f32(output_acc)?
                    .into_iter()
                    .flatten()
                    .collect(),
                AnimPath::Rotation => ctx
                    .read_vec4_f32(output_acc)?
                    .into_iter()
                    .flatten()
                    .collect(),
            };
            parsed_channels.push(AnimChannel {
                joint,
                path,
                interpolation,
                times,
                values,
            });
        }

        out.push(AnimClip {
            name,
            duration,
            channels: parsed_channels,
        });
    }
    Ok(out)
}

struct GltfCtx<'a> {
    gltf: &'a Value,
    buffers: Vec<Vec<u8>>,
}

impl<'a> GltfCtx<'a> {
    fn accessor(&self, idx: usize) -> Result<&Value> {
        self.gltf
            .get("accessors")
            .and_then(|a| a.get(idx))
            .ok_or_else(|| AssetError::Format(format!("accessor {idx} 不存在")))
    }

    fn buffer_view(&self, idx: usize) -> Result<&Value> {
        self.gltf
            .get("bufferViews")
            .and_then(|a| a.get(idx))
            .ok_or_else(|| AssetError::Format(format!("bufferView {idx} 不存在")))
    }

    /// 取 accessor 原始字节切片（已处理 bufferView 偏移/步长）。
    fn accessor_bytes(&self, acc_idx: usize) -> Result<(Vec<u8>, usize, usize, u32, bool)> {
        let acc = self.accessor(acc_idx)?;
        let bv_idx = acc
            .get("bufferView")
            .and_then(Value::as_u64)
            .ok_or_else(|| AssetError::Unsupported("accessor 无 bufferView（sparse 不支持）".into()))?
            as usize;
        let bv = self.buffer_view(bv_idx)?;

        // meshopt 无回退压缩视图：压缩数据在扩展自带 buffer 中，先解压成完整
        // bufferView 字节（bv 自身的 byteOffset/byteLength 描述的是回退布局，
        // 无回退时对解压结果无意义，解压后偏移从 0 开始）。有回退（bv.buffer
        // 存在）时走下面的普通路径，扩展被忽略。
        let mut ext_params: Option<meshopt_codec::MeshoptParams> = None;
        let mut decoded: Option<Vec<u8>> = None;
        if let Some((ext_name, ext)) = meshopt_codec::extension_value(bv) {
            if bv.get("buffer").is_none() {
                let params = meshopt_codec::parse_params(ext_name, ext, bv_idx)?;
                let cbuf = self.buffers.get(params.buffer).ok_or_else(|| {
                    AssetError::Format(format!(
                        "bufferView {bv_idx} {ext_name}: 压缩数据所在 buffer {} 不存在",
                        params.buffer
                    ))
                })?;
                let cstart = params.byte_offset;
                let cend = cstart.checked_add(params.byte_length).ok_or_else(|| {
                    AssetError::Format(format!("bufferView {bv_idx} 压缩数据偏移溢出"))
                })?;
                if cend > cbuf.len() {
                    return Err(AssetError::Format(format!(
                        "bufferView {bv_idx} {ext_name}: 压缩数据越界（off={cstart}, len={}, buffer={}",
                        params.byte_length,
                        cbuf.len()
                    )));
                }
                let raw = &cbuf[cstart..cend];
                decoded = Some(meshopt_codec::decode(
                    &params, raw, bv_idx, ext_name,
                )?);
                ext_params = Some(params);
            }
        }

        // 数据源：解压字节（无回退）或原始 buffer 切片（普通/有回退）。
        let bv_off = bv.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let bv_len = bv.get("byteLength").and_then(Value::as_u64).unwrap_or(0) as usize;
        let (source, effective_off, effective_len) = if let Some(d) = &decoded {
            (d.as_slice(), 0usize, d.len())
        } else {
            let buf_idx = bv.get("buffer").and_then(Value::as_u64).unwrap_or(0) as usize;
            let buf = self
                .buffers
                .get(buf_idx)
                .ok_or_else(|| AssetError::Format(format!("buffer {buf_idx} 不存在")))?;
            (buf.as_slice(), bv_off, bv_len)
        };

        let acc_off = acc.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let count = acc
            .get("count")
            .and_then(Value::as_u64)
            .ok_or_else(|| AssetError::Format("accessor 缺 count".into()))? as usize;
        let comp_type = acc
            .get("componentType")
            .and_then(Value::as_u64)
            .ok_or_else(|| AssetError::Format("accessor 缺 componentType".into()))? as u32;
        let type_str = acc
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| AssetError::Format("accessor 缺 type".into()))?;
        let comps = type_components(type_str)?;
        let comp_size = component_size(comp_type)?;

        // 解压视图的步长以扩展 byteStride 为准（父 bufferView 若也声明了
        // byteStride，规范要求二者一致）；普通视图沿用父 byteStride/元素大小。
        let stride = if let Some(p) = &ext_params {
            if let Some(parent_stride) = bv.get("byteStride").and_then(Value::as_u64) {
                if parent_stride as usize != p.byte_stride {
                    return Err(AssetError::Format(format!(
                        "accessor {acc_idx}: bufferView byteStride={parent_stride} 与 meshopt 扩展 byteStride={} 不一致",
                        p.byte_stride
                    )));
                }
            }
            p.byte_stride
        } else {
            bv.get("byteStride")
                .and_then(Value::as_u64)
                .map(|s| s as usize)
                .unwrap_or(comp_size * comps)
        };
        let normalized = acc
            .get("normalized")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // 解压视图的 accessor count / 索引元素宽度必须与扩展一致。
        if let Some(p) = &ext_params {
            if count != p.count {
                return Err(AssetError::Format(format!(
                    "accessor {acc_idx} count={count} 与 meshopt 扩展 count={} 不一致",
                    p.count
                )));
            }
            if matches!(
                p.mode,
                meshopt_codec::MeshoptMode::Indices | meshopt_codec::MeshoptMode::Triangles
            ) && comp_size != p.byte_stride
            {
                return Err(AssetError::Format(format!(
                    "accessor {acc_idx} 索引组件大小 {comp_size} 与 meshopt byteStride={} 不一致",
                    p.byte_stride
                )));
            }
        }

        let elem = comp_size
            .checked_mul(comps)
            .ok_or_else(|| AssetError::Format("accessor 组件尺寸溢出".into()))?;
        if stride < elem {
            return Err(AssetError::Format(format!(
                "accessor {acc_idx} byteStride={stride} 小于元素大小 {elem}"
            )));
        }
        // 末元素不需要尾部 stride 填充：实际占用跨度 = (count-1)*stride + elem。
        let span = if count == 0 {
            0
        } else {
            (count - 1)
                .checked_mul(stride)
                .and_then(|v| v.checked_add(elem))
                .ok_or_else(|| AssetError::Format("accessor 跨度溢出".into()))?
        };
        let base = effective_off + acc_off;
        if base + span > source.len() || acc_off + span > effective_len {
            return Err(AssetError::Format(format!(
                "accessor {acc_idx} 数据越界（base={base}, span={span}, source={}, bv_len={effective_len}, acc_off={acc_off}）",
                source.len()
            )));
        }
        // 拷贝成紧凑的逐元素字节，避免 stride 干扰。
        let mut compact = Vec::with_capacity(count * comp_size * comps);
        for i in 0..count {
            let s = base + i * stride;
            compact.extend_from_slice(&source[s..s + comp_size * comps]);
        }
        Ok((compact, count, comps, comp_type, normalized))
    }

    fn read_vec3_f32(&self, acc_idx: usize) -> Result<Vec<[f32; 3]>> {
        let (bytes, count, comps, ct, norm) = self.accessor_bytes(acc_idx)?;
        if comps != 3 {
            return Err(AssetError::Unsupported(format!(
                "VEC3 accessor {acc_idx} 实际组件数 {comps}"
            )));
        }
        let esize = component_size(ct)?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let base = i * 3 * esize;
            out.push([
                read_f32(&bytes, base, ct, norm)?,
                read_f32(&bytes, base + esize, ct, norm)?,
                read_f32(&bytes, base + 2 * esize, ct, norm)?,
            ]);
        }
        Ok(out)
    }

    fn read_vec2_f32(&self, acc_idx: usize) -> Result<Vec<[f32; 2]>> {
        let (bytes, count, comps, ct, norm) = self.accessor_bytes(acc_idx)?;
        if comps != 2 {
            return Err(AssetError::Unsupported(format!(
                "VEC2 accessor {acc_idx} 实际组件数 {comps}"
            )));
        }
        let esize = component_size(ct)?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let base = i * 2 * esize;
            out.push([
                read_f32(&bytes, base, ct, norm)?,
                read_f32(&bytes, base + esize, ct, norm)?,
            ]);
        }
        Ok(out)
    }

    fn read_vec4_f32(&self, acc_idx: usize) -> Result<Vec<[f32; 4]>> {
        let (bytes, count, comps, ct, norm) = self.accessor_bytes(acc_idx)?;
        if comps != 4 {
            return Err(AssetError::Unsupported(format!(
                "VEC4 accessor {acc_idx} 实际组件数 {comps}"
            )));
        }
        let esize = component_size(ct)?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let base = i * 4 * esize;
            out.push([
                read_f32(&bytes, base, ct, norm)?,
                read_f32(&bytes, base + esize, ct, norm)?,
                read_f32(&bytes, base + 2 * esize, ct, norm)?,
                read_f32(&bytes, base + 3 * esize, ct, norm)?,
            ]);
        }
        Ok(out)
    }

    fn read_scalar_f32(&self, acc_idx: usize) -> Result<Vec<f32>> {
        let (bytes, count, comps, ct, norm) = self.accessor_bytes(acc_idx)?;
        if comps != 1 {
            return Err(AssetError::Unsupported(format!(
                "SCALAR accessor {acc_idx} 实际组件数 {comps}"
            )));
        }
        let esize = component_size(ct)?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            out.push(read_f32(&bytes, i * esize, ct, norm)?);
        }
        Ok(out)
    }

    /// 读取 MAT4（16 f32，列主序）。
    fn read_mat4_f32(&self, acc_idx: usize) -> Result<Vec<[f32; 16]>> {
        let (bytes, count, comps, ct, norm) = self.accessor_bytes(acc_idx)?;
        if comps != 16 {
            return Err(AssetError::Unsupported(format!(
                "MAT4 accessor {acc_idx} 实际组件数 {comps}"
            )));
        }
        let esize = component_size(ct)?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let mut m = [0.0f32; 16];
            for k in 0..16 {
                m[k] = read_f32(&bytes, i * 16 * esize + k * esize, ct, norm)?;
            }
            out.push(m);
        }
        Ok(out)
    }

    fn read_indices(&self, acc_idx: usize) -> Result<Vec<u32>> {
        let (bytes, count, comps, ct, _norm) = self.accessor_bytes(acc_idx)?;
        if comps != 1 {
            return Err(AssetError::Unsupported("indices 必须是 SCALAR".into()));
        }
        let esize = match ct {
            CT_UBYTE => 1usize,
            CT_USHORT => 2,
            CT_UINT => 4,
            _ => {
                return Err(AssetError::Unsupported(format!(
                    "indices componentType {ct} 不支持"
                )))
            }
        };
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let o = i * esize;
            let v = match ct {
                CT_UBYTE => bytes[o] as u32,
                CT_USHORT => u16::from_le_bytes([bytes[o], bytes[o + 1]]) as u32,
                CT_UINT => u32::from_le_bytes([
                    bytes[o],
                    bytes[o + 1],
                    bytes[o + 2],
                    bytes[o + 3],
                ]),
                _ => unreachable!(),
            };
            out.push(v);
        }
        Ok(out)
    }

    fn read_joints(
        &self,
        acc_idx: usize,
        semantic: &str,
    ) -> Result<Vec<[u16; 4]>> {
        let (bytes, count, comps, ct, _norm) = self.accessor_bytes(acc_idx)?;
        if comps != 4 {
            return Err(AssetError::Unsupported(format!(
                "{semantic} 必须是 VEC4（实际组件数 {comps}）"
            )));
        }
        let esize = component_size(ct)?;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let mut j = [0u16; 4];
            for k in 0..4 {
                let o = i * 4 * esize + k * esize;
                j[k] = match ct {
                    CT_UBYTE => bytes[o] as u16,
                    CT_USHORT => u16::from_le_bytes([bytes[o], bytes[o + 1]]),
                    _ => {
                        return Err(AssetError::Unsupported(format!(
                            "{semantic} componentType {ct} 不支持（仅 u8/u16）"
                        )))
                    }
                };
            }
            out.push(j);
        }
        Ok(out)
    }
}

fn component_size(ct: u32) -> Result<usize> {
    match ct {
        CT_BYTE | CT_UBYTE => Ok(1),
        CT_SHORT | CT_USHORT => Ok(2),
        CT_UINT | CT_FLOAT => Ok(4),
        _ => Err(AssetError::Unsupported(format!(
            "未知 componentType {ct}"
        ))),
    }
}

fn type_components(t: &str) -> Result<usize> {
    Ok(match t {
        "SCALAR" => 1,
        "VEC2" => 2,
        "VEC3" => 3,
        "VEC4" => 4,
        "MAT2" => 4,
        "MAT3" => 9,
        "MAT4" => 16,
        _ => {
            return Err(AssetError::Unsupported(format!("未知 accessor type {t}")));
        }
    })
}

fn read_f32(bytes: &[u8], o: usize, ct: u32, normalized: bool) -> Result<f32> {
    let v = match ct {
        CT_FLOAT => f32::from_le_bytes([
            bytes[o],
            bytes[o + 1],
            bytes[o + 2],
            bytes[o + 3],
        ]),
        CT_UBYTE => {
            let x = bytes[o] as f32;
            if normalized {
                x / 255.0
            } else {
                x
            }
        }
        CT_BYTE => {
            let x = bytes[o] as i8 as f32;
            if normalized {
                x / 127.0
            } else {
                x
            }
        }
        CT_USHORT => {
            let x = u16::from_le_bytes([bytes[o], bytes[o + 1]]) as f32;
            if normalized {
                x / 65535.0
            } else {
                x
            }
        }
        CT_SHORT => {
            let x = i16::from_le_bytes([bytes[o], bytes[o + 1]]) as f32;
            if normalized {
                x / 32767.0
            } else {
                x
            }
        }
        _ => {
            return Err(AssetError::Unsupported(format!(
                "浮点属性 componentType {ct} 不支持"
            )))
        }
    };
    Ok(v)
}

/// GLB 路径的 buffer 解析：data URI 或 BIN chunk；外部 URI 直接报错
/// （GLB 容器没有源文件目录，resolver 恒为 `None`）。
fn parse_buffers(gltf: &Value, bin: &[u8]) -> Result<Vec<Vec<u8>>> {
    parse_buffers_with(gltf, bin, &|_| None)
}

/// 解析 `buffers[]`（GLB 与文本 glTF 共用）。
///
/// - `data:` URI：base64 解码；
/// - 无 `uri`：取 GLB BIN chunk（`bin`；文本 glTF 传空切片，缺字节会明确报错）；
/// - 其它 URI（相对/绝对路径）：调用 `resolve(uri)` 读字节；读不到返回**点名
///   文件**的可读错误。每个 buffer 独立解析，绝不把同一个 bin 复用给多个 buffer。
fn parse_buffers_with(
    gltf: &Value,
    bin: &[u8],
    resolve: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> Result<Vec<Vec<u8>>>
{
    let Some(buffers) = gltf.get("buffers").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(buffers.len());
    for (i, b) in buffers.iter().enumerate() {
        let len = b
            .get("byteLength")
            .and_then(Value::as_u64)
            .ok_or_else(|| AssetError::Format(format!("buffer {i} 缺 byteLength")))?
            as usize;
        if let Some(uri) = b.get("uri").and_then(Value::as_str) {
            if let Some(data) = uri.strip_prefix("data:") {
                let comma = data.find(',').ok_or_else(|| {
                    AssetError::Format(format!("buffer {i} data URI 缺少逗号"))
                })?;
                let meta = &data[..comma];
                let b64 = &data[comma + 1..];
                if !meta.contains("base64") {
                    return Err(AssetError::Unsupported(format!(
                        "buffer {i} data URI 非 base64"
                    )));
                }
                let decoded = base64_decode(b64.trim())?;
                if decoded.len() < len {
                    return Err(AssetError::Format(format!(
                        "buffer {i} data URI 解码长度不足（需要 {len}B，实际 {}B）",
                        decoded.len()
                    )));
                }
                out.push(decoded);
            } else {
                // 外部 URI：文本 glTF 由调用方按源目录解析；GLB 路径 resolver 恒 None。
                match resolve(uri) {
                    Some(bytes) => {
                        if bytes.len() < len {
                            return Err(AssetError::Format(format!(
                                "buffer {i} 外部文件 `{uri}` 长度不足：需要 {len}B，实际 {}B",
                                bytes.len()
                            )));
                        }
                        out.push(bytes[..len].to_vec());
                    }
                    None => {
                        return Err(AssetError::Format(format!(
                            "buffer {i} 引用的外部文件 `{uri}` 无法读取（文件缺失/目录不可用/URI 非法）；\
                             文本 .gltf 请用 load_gltf_text 并提供源文件目录解析，GLB 请把 .bin 内嵌为 data URI"
                        )));
                    }
                }
            }
        } else {
            // 无 uri：默认指向 GLB BIN chunk。
            if bin.len() < len {
                return Err(AssetError::Format(format!(
                    "buffer {i} 数据不足：需要 {len}B，可用 BIN 仅 {}B（文本 glTF 必须用 uri 引用外部 .bin 或 data: URI）",
                    bin.len()
                )));
            }
            out.push(bin[..len].to_vec());
        }
    }
    Ok(out)
}

/// 极简标准 base64 解码（data URI 用）。
fn base64_decode(s: &str) -> Result<Vec<u8>> {
    let table = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let clean: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    let mut chunk = [0u8; 4];
    let mut n = 0;
    for &c in &clean {
        if c == b'=' {
            break;
        }
        let v = table(c).ok_or_else(|| AssetError::Format("base64 含非法字符".into()))?;
        chunk[n] = v;
        n += 1;
        if n == 4 {
            out.push((chunk[0] << 2) | (chunk[1] >> 4));
            out.push((chunk[1] << 4) | (chunk[2] >> 2));
            out.push((chunk[2] << 6) | chunk[3]);
            n = 0;
        }
    }
    if n >= 2 {
        out.push((chunk[0] << 2) | (chunk[1] >> 4));
    }
    if n == 3 {
        out.push((chunk[1] << 4) | (chunk[2] >> 2));
    }
    Ok(out)
}

/// 递归计算节点世界矩阵。
fn walk_node(
    idx: usize,
    ctx: &GltfCtx,
    parent: &Mat4,
    world: &mut [Mat4],
    nodes: &[Value],
) -> Result<()> {
    let node = &nodes[idx];
    let local = node_matrix(node)?;
    let w = parent.mul(&local);
    world[idx] = w;
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for c in children {
            if let Some(ci) = c.as_u64() {
                let ci = ci as usize;
                if ci < nodes.len() {
                    walk_node(ci, ctx, &w, world, nodes)?;
                }
            }
        }
    }
    Ok(())
}

/// 把 glTF 列主序 4x4 仿射矩阵（`arr[col*4+row]`）分解为 `T * R * S`。
/// 用于 skin joint 节点以 `matrix` 给出局部变换的模型（如 Khronos `RiggedSimple`）。
/// 镜像（det<0）折叠为 X 轴负缩放；非仿射底行或零缩放列返回错误。
fn decompose_matrix_trs(m: &[f32; 16]) -> Result<([f32; 3], [f32; 4], [f32; 3])> {
    if m.iter().any(|v| !v.is_finite()) {
        return Err(AssetError::Format("节点 matrix 含非有限值".into()));
    }
    if m[3].abs() > 1e-5 || m[7].abs() > 1e-5 || m[11].abs() > 1e-5 || (m[15] - 1.0).abs() > 1e-4 {
        return Err(AssetError::Unsupported(
            "节点 matrix 不是仿射变换（底行须为 0,0,0,1），无法分解为 TRS".into(),
        ));
    }
    let t = [m[12], m[13], m[14]];
    let c0 = [m[0], m[1], m[2]];
    let c1 = [m[4], m[5], m[6]];
    let c2 = [m[8], m[9], m[10]];
    let len = |v: [f32; 3]| (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    let (mut sx, sy, sz) = (len(c0), len(c1), len(c2));
    if sx < 1e-12 || sy < 1e-12 || sz < 1e-12 {
        return Err(AssetError::Unsupported(
            "节点 matrix 含零长度缩放列，无法分解为 TRS".into(),
        ));
    }
    // det = c0 · (c1 × c2)；负行列式（镜像）把符号吸收到 X 缩放下。
    let cross = [
        c1[1] * c2[2] - c1[2] * c2[1],
        c1[2] * c2[0] - c1[0] * c2[2],
        c1[0] * c2[1] - c1[1] * c2[0],
    ];
    let det = c0[0] * cross[0] + c0[1] * cross[1] + c0[2] * cross[2];
    if det < 0.0 {
        sx = -sx;
    }
    // 去缩放后的旋转列（列主序），r_ij = 行 i 列 j。
    let r0 = [c0[0] / sx, c0[1] / sx, c0[2] / sx];
    let r1 = [c1[0] / sy, c1[1] / sy, c1[2] / sy];
    let r2 = [c2[0] / sz, c2[1] / sz, c2[2] / sz];
    let (r00, r01, r02) = (r0[0], r1[0], r2[0]);
    let (r10, r11, r12) = (r0[1], r1[1], r2[1]);
    let (r20, r21, r22) = (r0[2], r1[2], r2[2]);
    let trace = r00 + r11 + r22;
    let q = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        [(r21 - r12) / s, (r02 - r20) / s, (r10 - r01) / s, 0.25 * s]
    } else if r00 > r11 && r00 > r22 {
        let s = (1.0 + r00 - r11 - r22).max(0.0).sqrt() * 2.0;
        [0.25 * s, (r01 + r10) / s, (r02 + r20) / s, (r21 - r12) / s]
    } else if r11 > r22 {
        let s = (1.0 + r11 - r00 - r22).max(0.0).sqrt() * 2.0;
        [(r01 + r10) / s, 0.25 * s, (r12 + r21) / s, (r02 - r20) / s]
    } else {
        let s = (1.0 + r22 - r00 - r11).max(0.0).sqrt() * 2.0;
        [(r02 + r20) / s, (r12 + r21) / s, 0.25 * s, (r10 - r01) / s]
    };
    let ql = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if ql < 1e-12 {
        return Err(AssetError::Format("节点 matrix 旋转分量退化".into()));
    }
    let q = [q[0] / ql, q[1] / ql, q[2] / ql, q[3] / ql];
    Ok((t, q, [sx, sy, sz]))
}

fn node_matrix(node: &Value) -> Result<Mat4> {
    if let Some(m) = node.get("matrix").and_then(Value::as_array) {
        if m.len() != 16 {
            return Err(AssetError::Format("node matrix 必须 16 个元素".into()));
        }
        let mut arr = [0.0f32; 16];
        for (i, v) in m.iter().enumerate() {
            arr[i] = v.as_f64().ok_or_else(|| {
                AssetError::Format("node matrix 含非数值".into())
            })? as f32;
        }
        // glTF 列主序 → becf m[col][row]
        let mut mat = Mat4::identity();
        for col in 0..4 {
            for row in 0..4 {
                mat.m[col][row] = arr[col * 4 + row];
            }
        }
        return Ok(mat);
    }

    let t = node
        .get("translation")
        .and_then(|v| vec3(v))
        .unwrap_or([0.0, 0.0, 0.0]);
    let r = node
        .get("rotation")
        .and_then(|v| vec4(v))
        .unwrap_or([0.0, 0.0, 0.0, 1.0]);
    let s = node
        .get("scale")
        .and_then(|v| vec3(v))
        .unwrap_or([1.0, 1.0, 1.0]);

    // T * R * S
    let rot = quat_to_mat4(r);
    let mut m = Mat4::translation(becf_core::math::Vec3::new(t[0], t[1], t[2]));
    m = m.mul(&rot);
    m = m.mul(&Mat4::scale(becf_core::math::Vec3::new(s[0], s[1], s[2])));
    Ok(m)
}

fn vec3(v: &Value) -> Option<[f32; 3]> {
    let a = v.as_array()?;
    if a.len() < 3 {
        return None;
    }
    Some([
        a[0].as_f64()? as f32,
        a[1].as_f64()? as f32,
        a[2].as_f64()? as f32,
    ])
}

fn vec4(v: &Value) -> Option<[f32; 4]> {
    let a = v.as_array()?;
    if a.len() < 4 {
        return None;
    }
    Some([
        a[0].as_f64()? as f32,
        a[1].as_f64()? as f32,
        a[2].as_f64()? as f32,
        a[3].as_f64()? as f32,
    ])
}

fn quat_to_mat4(q: [f32; 4]) -> Mat4 {
    let [x, y, z, w] = q;
    let x2 = x + x;
    let y2 = y + y;
    let z2 = z + z;
    let xx = x * x2;
    let xy = x * y2;
    let xz = x * z2;
    let yy = y * y2;
    let yz = y * z2;
    let zz = z * z2;
    let wx = w * x2;
    let wy = w * y2;
    let wz = w * z2;
    let mut m = Mat4::identity();
    m.m[0][0] = 1.0 - (yy + zz);
    m.m[0][1] = xy + wz;
    m.m[0][2] = xz - wy;
    m.m[1][0] = xy - wz;
    m.m[1][1] = 1.0 - (xx + zz);
    m.m[1][2] = yz + wx;
    m.m[2][0] = xz + wy;
    m.m[2][1] = yz - wx;
    m.m[2][2] = 1.0 - (xx + yy);
    m
}

/// 找到引用指定 mesh 的第一个节点的世界矩阵；找不到则单位矩阵。
fn find_mesh_world(world: &[Mat4], nodes: Option<&Vec<Value>>, mesh_idx: usize) -> Mat4 {
    let Some(nodes) = nodes else { return Mat4::identity() };
    for (i, n) in nodes.iter().enumerate() {
        if n.get("mesh").and_then(Value::as_u64) == Some(mesh_idx as u64) {
            if let Some(w) = world.get(i) {
                return *w;
            }
        }
    }
    Mat4::identity()
}

/// 把位置变换到世界空间，法线用逆转置 3x3 变换。
fn transform_geometry(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    world: &Mat4,
) -> (Vec<[f32; 3]>, Vec<[f32; 3]>) {
    use becf_core::math::Vec3;
    let mut out_p = Vec::with_capacity(positions.len());
    for p in positions {
        let v = world.transform_point(Vec3::new(p[0], p[1], p[2]));
        out_p.push([v.x, v.y, v.z]);
    }

    // 逆转置（3x3）
    let nmat = inverse_transpose_3x3(world);
    let mut out_n = Vec::with_capacity(normals.len());
    for n in normals {
        let x = nmat[0][0] * n[0] + nmat[0][1] * n[1] + nmat[0][2] * n[2];
        let y = nmat[1][0] * n[0] + nmat[1][1] * n[1] + nmat[1][2] * n[2];
        let z = nmat[2][0] * n[0] + nmat[2][1] * n[1] + nmat[2][2] * n[2];
        let len = (x * x + y * y + z * z).sqrt();
        if len > 1e-8 {
            out_n.push([x / len, y / len, z / len]);
        } else {
            out_n.push([0.0, 1.0, 0.0]);
        }
    }
    (out_p, out_n)
}

/// 3x3 逆转置（列主序 Mat4 取左上 3x3）。
fn inverse_transpose_3x3(m: &Mat4) -> [[f32; 3]; 3] {
    let a = [
        [m.m[0][0], m.m[1][0], m.m[2][0]],
        [m.m[0][1], m.m[1][1], m.m[2][1]],
        [m.m[0][2], m.m[1][2], m.m[2][2]],
    ];
    let det = a[0][0] * (a[1][1] * a[2][2] - a[1][2] * a[2][1])
        - a[0][1] * (a[1][0] * a[2][2] - a[1][2] * a[2][0])
        + a[0][2] * (a[1][0] * a[2][1] - a[1][1] * a[2][0]);
    if det.abs() < 1e-12 {
        return [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    }
    let inv = 1.0 / det;
    // 逆矩阵（行主序公式），再转置得到法线矩阵。
    let i00 = (a[1][1] * a[2][2] - a[1][2] * a[2][1]) * inv;
    let i01 = (a[0][2] * a[2][1] - a[0][1] * a[2][2]) * inv;
    let i02 = (a[0][1] * a[1][2] - a[0][2] * a[1][1]) * inv;
    let i10 = (a[1][2] * a[2][0] - a[1][0] * a[2][2]) * inv;
    let i11 = (a[0][0] * a[2][2] - a[0][2] * a[2][0]) * inv;
    let i12 = (a[0][2] * a[1][0] - a[0][0] * a[1][2]) * inv;
    let i20 = (a[1][0] * a[2][1] - a[1][1] * a[2][0]) * inv;
    let i21 = (a[0][1] * a[2][0] - a[0][0] * a[2][1]) * inv;
    let i22 = (a[0][0] * a[1][1] - a[0][1] * a[1][0]) * inv;
    // 转置
    [
        [i00, i10, i20],
        [i01, i11, i21],
        [i02, i12, i22],
    ]
}

/// 缺少 NORMAL 时按三角形累加平滑法线。
fn compute_normals(positions: &[[f32; 3]], indices: &[u32]) -> Vec<[f32; 3]> {
    let mut normals = vec![[0.0f32; 3]; positions.len()];
    let tri_count = if indices.is_empty() {
        positions.len() / 3
    } else {
        indices.len() / 3
    };
    for t in 0..tri_count {
        let (ia, ib, ic) = if indices.is_empty() {
            (t as u32 * 3, t as u32 * 3 + 1, t as u32 * 3 + 2)
        } else {
            (indices[t * 3], indices[t * 3 + 1], indices[t * 3 + 2])
        };
        let (Some(a), Some(b), Some(c)) = (
            positions.get(ia as usize),
            positions.get(ib as usize),
            positions.get(ic as usize),
        ) else {
            continue;
        };
        let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
        let n = [
            e1[1] * e2[2] - e1[2] * e2[1],
            e1[2] * e2[0] - e1[0] * e2[2],
            e1[0] * e2[1] - e1[1] * e2[0],
        ];
        for &i in &[ia, ib, ic] {
            if let Some(slot) = normals.get_mut(i as usize) {
                slot[0] += n[0];
                slot[1] += n[1];
                slot[2] += n[2];
            }
        }
    }
    for n in &mut normals {
        let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        if l > 1e-8 {
            n[0] /= l;
            n[1] /= l;
            n[2] /= l;
        } else {
            *n = [0.0, 1.0, 0.0];
        }
    }
    normals
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个最小合法 GLB：一个三角形，POSITION + indices，带材质名。
    fn minimal_glb() -> Vec<u8> {
        // BIN: positions 3*3 f32 = 36B; indices 3*u16 = 6B；对齐到 4 → 44B
        let mut bin = Vec::new();
        for p in [[0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for v in p {
                bin.extend_from_slice(&v.to_le_bytes());
            }
        }
        for i in [0u16, 1, 2] {
            bin.extend_from_slice(&i.to_le_bytes());
        }
        while bin.len() % 4 != 0 {
            bin.push(0);
        }

        let json = serde_json::json!({
            "asset": {"version": "2.0"},
            "buffers": [{"byteLength": bin.len()}],
            "bufferViews": [
                {"buffer": 0, "byteOffset": 0, "byteLength": 36, "target": 34962},
                {"buffer": 0, "byteOffset": 36, "byteLength": 6, "target": 34963}
            ],
            "accessors": [
                {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                 "min": [0.0,0.0,0.0], "max": [1.0,1.0,0.0]},
                {"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"}
            ],
            "materials": [{"name": "test_mat"}],
            "meshes": [{"name": "tri", "primitives": [{
                "attributes": {"POSITION": 0}, "indices": 1, "material": 0, "mode": 4
            }]}],
            "nodes": [{"mesh": 0}],
            "scenes": [{"nodes": [0]}]
        });
        let mut json_bytes = serde_json::to_vec(&json).unwrap();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }

        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        let mut out = Vec::new();
        out.extend_from_slice(&GLB_MAGIC.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&CHUNK_JSON.to_le_bytes());
        out.extend_from_slice(&json_bytes);
        out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        out.extend_from_slice(&CHUNK_BIN.to_le_bytes());
        out.extend_from_slice(&bin);
        out
    }

    #[test]
    fn parse_minimal_glb() {
        let meshes = load_glb(&minimal_glb()).unwrap();
        assert_eq!(meshes.len(), 1);
        let m = &meshes[0];
        assert_eq!(m.name, "tri");
        assert_eq!(m.material, "test_mat");
        assert_eq!(m.positions.len(), 3);
        assert_eq!(m.indices, vec![0, 1, 2]);
        assert_eq!(m.normals.len(), 3); // 缺失法线自动计算
        assert_eq!(m.uvs.len(), 3);
        assert_eq!(m.triangle_count(), 1);
    }

    #[test]
    fn rejects_bad_magic() {
        assert!(load_glb(b"not a glb file at all").is_err());
    }

    /// 最小三角形 BIN：3 个 f32 顶点 + 3 个 u16 索引（42B）。
    fn tri_bin() -> Vec<u8> {
        let mut bin = Vec::new();
        for p in [[0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for v in p {
                bin.extend_from_slice(&v.to_le_bytes());
            }
        }
        for i in [0u16, 1, 2] {
            bin.extend_from_slice(&i.to_le_bytes());
        }
        bin
    }

    fn b64_encode(input: &[u8]) -> String {
        const T: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(T[((n >> 18) & 63) as usize] as char);
            out.push(T[((n >> 12) & 63) as usize] as char);
            if chunk.len() >= 2 {
                out.push(T[((n >> 6) & 63) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() >= 3 {
                out.push(T[(n & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    /// 构造最小文本 glTF。`buffer_uri=None` 时 buffer 不带 uri（用于报错路径）；
    /// `material_color=Some([r,g,b,a])` 时写 baseColorFactor。
    fn tri_gltf_json(buffer_uri: Option<&str>, material_color: Option<[f32; 4]>) -> String {
        let len = tri_bin().len();
        let uri_field = match buffer_uri {
            Some(u) => format!(r#","uri":"{u}""#),
            None => String::new(),
        };
        let color_field = match material_color {
            Some(c) => format!(
                r#","pbrMetallicRoughness":{{"baseColorFactor":[{},{},{},{}]}}"#,
                c[0], c[1], c[2], c[3]
            ),
            None => String::new(),
        };
        format!(
            r#"{{
              "asset": {{"version":"2.0"}},
              "buffers": [{{"byteLength":{len}{uri_field}}}],
              "bufferViews": [
                {{"buffer":0,"byteOffset":0,"byteLength":36,"target":34962}},
                {{"buffer":0,"byteOffset":36,"byteLength":6,"target":34963}}
              ],
              "accessors": [
                {{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}},
                {{"bufferView":1,"componentType":5123,"count":3,"type":"SCALAR"}}
              ],
              "materials": [{{"name":"red"{color_field}}}],
              "meshes": [{{"name":"tri","primitives":[{{
                "attributes":{{"POSITION":0}},"indices":1,"material":0,"mode":4
              }}]}}],
              "nodes": [{{"mesh":0}}],
              "scenes": [{{"nodes":[0]}}]
            }}"#,
            len = len,
            uri_field = uri_field,
            color_field = color_field
        )
    }

    #[test]
    fn load_gltf_text_data_uri_triangle() {
        let b64 = b64_encode(&tri_bin());
        let json = tri_gltf_json(
            Some(&format!("data:application/octet-stream;base64,{b64}")),
            Some([1.0, 0.0, 0.0, 1.0]),
        );
        let import = load_gltf_text(&json, &|_| None).expect("data URI gltf 应解析成功");
        assert_eq!(import.meshes.len(), 1);
        let m = &import.meshes[0];
        assert_eq!(m.name, "tri");
        assert_eq!(m.positions.len(), 3);
        assert_eq!(m.indices.len(), 3);
        assert_eq!(m.triangle_count(), 1);
        assert_eq!(m.material, "red");
        assert_eq!(import.bindings.len(), 1);
        assert_eq!(import.bindings[0].material_name, "red");
        assert!((import.materials[0].base_color[0] - 1.0).abs() < 1e-6);
        assert!((import.materials[0].base_color[1]).abs() < 1e-6);
    }

    #[test]
    fn load_gltf_text_external_bin_and_missing_file_error() {
        let dir = std::env::temp_dir().join(format!(
            "becf-gltf-extbin-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("scene.bin"), tri_bin()).unwrap();

        let json = tri_gltf_json(Some("scene.bin"), None);
        let dir_for_closure = dir.clone();
        let resolve = |uri: &str| std::fs::read(dir_for_closure.join(uri)).ok();

        let import = load_gltf_text(&json, &resolve).expect("外部 .bin 应解析成功");
        assert_eq!(import.meshes.len(), 1);
        assert_eq!(import.meshes[0].positions.len(), 3);
        assert_eq!(import.meshes[0].triangle_count(), 1);

        // 缺文件：错误必须点名 scene.bin，绝不静默或复用其它 buffer。
        let err = load_gltf_text(&json, &|_| None).expect_err("缺外部 .bin 必须报错");
        let msg = err.to_string();
        assert!(
            msg.contains("scene.bin"),
            "错误信息应点名缺失文件，实际：{msg}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decompose_matrix_trs_round_trips_trs_and_mirror() {
        // 非平凡四元数（单位化）+ 非均匀缩放 + 平移。
        let v = [0.2f32, 0.3, 0.4];
        let w = 0.8f32;
        let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2] + w * w).sqrt();
        let q = [v[0] / n, v[1] / n, v[2] / n, w / n];
        let rot = quat_to_mat4(q);
        let t = [1.0f32, -2.0, 3.5];
        let compose = |s: [f32; 3]| -> [f32; 16] {
            let mut arr = [0.0f32; 16];
            for c in 0..3 {
                for r in 0..3 {
                    arr[c * 4 + r] = rot.m[c][r] * s[c];
                }
            }
            arr[12] = t[0];
            arr[13] = t[1];
            arr[14] = t[2];
            arr[15] = 1.0;
            arr
        };
        let rebuild = |t: [f32; 3], q: [f32; 4], s: [f32; 3]| -> [f32; 16] {
            let rot = quat_to_mat4(q);
            let mut arr = [0.0f32; 16];
            for c in 0..3 {
                for r in 0..3 {
                    arr[c * 4 + r] = rot.m[c][r] * s[c];
                }
            }
            arr[12] = t[0];
            arr[13] = t[1];
            arr[14] = t[2];
            arr[15] = 1.0;
            arr
        };
        let max_diff = |a: &[f32; 16], b: &[f32; 16]| -> f32 {
            a.iter().zip(b.iter()).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max)
        };

        // 正缩放：分解出的 TRS 重量级应还原原矩阵。
        let orig = compose([2.0, 0.5, 1.5]);
        let (t2, q2, s2) = decompose_matrix_trs(&orig).expect("仿射矩阵应可分解");
        assert_eq!(t2, t);
        assert!((s2[0] - 2.0).abs() < 1e-5 && (s2[1] - 0.5).abs() < 1e-5 && (s2[2] - 1.5).abs() < 1e-5, "s2={s2:?}");
        let rebuilt = rebuild(t2, q2, s2);
        assert!(max_diff(&orig, &rebuilt) < 1e-4, "正缩放重建矩阵偏差过大\norig={orig:?}\nrebuilt={rebuilt:?}");

        // 镜像（det<0）：分解折叠为 X 负缩放，重建矩阵仍必须等于原矩阵。
        let mir = compose([2.0, 0.5, -1.5]);
        let (t3, q3, s3) = decompose_matrix_trs(&mir).expect("镜像仿射矩阵应可分解");
        assert!(s3[0] < 0.0, "镜像应折叠到 X 负缩放，s3={s3:?}");
        let rebuilt3 = rebuild(t3, q3, s3);
        assert!(max_diff(&mir, &rebuilt3) < 1e-4, "镜像重建矩阵偏差过大\nmir={mir:?}\nrebuilt={rebuilt3:?}");

        // 非仿射（投影底行）应显式报错，不静默。
        let mut bad = orig;
        bad[3] = 0.5;
        assert!(decompose_matrix_trs(&bad).is_err(), "非仿射矩阵必须报错");
        // 零缩放列应报错。
        let mut flat = compose([1.0, 1.0, 1.0]);
        for r in 0..3 {
            flat[4 + r] = 0.0;
        }
        assert!(decompose_matrix_trs(&flat).is_err(), "零缩放列必须报错");
    }

    // ---- 多组骨骼权重（JOINTS_n/WEIGHTS_n）解析 ----

    #[test]
    fn skin_attr_suffix_parses_index_and_rejects_other_names() {
        assert_eq!(skin_attr_suffix("JOINTS_0", "JOINTS_"), Some(0));
        assert_eq!(skin_attr_suffix("WEIGHTS_12", "WEIGHTS_"), Some(12));
        // 裸 JOINTS（无下划线后缀）不是合法语义名。
        assert_eq!(skin_attr_suffix("JOINTS", "JOINTS_"), None);
        // 非数字后缀 / 其它语义不匹配。
        assert_eq!(skin_attr_suffix("JOINTS_X", "JOINTS_"), None);
        assert_eq!(skin_attr_suffix("POSITION", "JOINTS_"), None);
        assert_eq!(skin_attr_suffix("TEXCOORD_1", "JOINTS_"), None);
    }

    #[test]
    fn collect_skin_semantics_pairs_and_sorts_by_set_index() {
        // 故意打乱 JSON 插入顺序，结果必须按 n 升序且 JOINTS/WEIGHTS 配对。
        let attrs = serde_json::json!({
            "POSITION": 0,
            "WEIGHTS_1": 5,
            "JOINTS_1": 4,
            "JOINTS_0": 2,
            "WEIGHTS_0": 3,
        })
        .as_object()
        .unwrap()
        .clone();

        let pairs = collect_skin_semantics(&attrs, "mesh 0 prim 0").unwrap();
        assert_eq!(pairs.keys().copied().collect::<Vec<_>>(), vec![0, 1]);
        assert_eq!(pairs[&0], (2, 3));
        assert_eq!(pairs[&1], (4, 5));
    }

    #[test]
    fn collect_skin_semantics_rejects_unpaired_joints_or_weights() {
        // 只有 JOINTS_2，缺 WEIGHTS_2：glTF 规范要求成对，必须显式报错。
        let joints_only = serde_json::json!({"JOINTS_2": 1})
            .as_object()
            .unwrap()
            .clone();
        let err = collect_skin_semantics(&joints_only, "ctx")
            .expect_err("缺 WEIGHTS_2 必须报错");
        let msg = err.to_string();
        assert!(
            msg.contains("WEIGHTS_2") && msg.contains("JOINTS_2"),
            "错误应点名缺失的成对属性，实际：{msg}"
        );

        // 只有 WEIGHTS_3，缺 JOINTS_3。
        let weights_only = serde_json::json!({"WEIGHTS_3": 1})
            .as_object()
            .unwrap()
            .clone();
        let err = collect_skin_semantics(&weights_only, "ctx")
            .expect_err("缺 JOINTS_3 必须报错");
        let msg = err.to_string();
        assert!(
            msg.contains("JOINTS_3") && msg.contains("WEIGHTS_3"),
            "错误应点名缺失的成对属性，实际：{msg}"
        );
    }

    #[test]
    fn zip_skin_channels_pairs_and_rejects_count_mismatch() {
        let joints = vec![[1u16, 2, 0, 0], [3, 4, 0, 0]];
        let weights = vec![[0.5f32, 0.5, 0.0, 0.0], [1.0, 0.0, 0.0, 0.0]];
        let out = zip_skin_channels(0, joints.clone(), weights.clone(), "ctx")
            .expect("等长通道应 zip 成功");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].joints, [1, 2, 0, 0]);
        assert!((out[0].weights[1] - 0.5).abs() < 1e-6);
        assert_eq!(out[1].joints, [3, 4, 0, 0]);

        // 顶点数不一致（旧实现静默截断）必须显式报错。
        let bad_joints = vec![[0u16; 4]; 2];
        let bad_weights = vec![[0f32; 4]; 3];
        let err = zip_skin_channels(1, bad_joints, bad_weights, "mesh 0 prim 0")
            .expect_err("JOINTS/WEIGHTS 顶点数不一致必须报错");
        let msg = err.to_string();
        assert!(
            msg.contains("JOINTS_1") && msg.contains("WEIGHTS_1"),
            "错误应点名组号，实际：{msg}"
        );
    }

    #[test]
    fn split_skin_sets_separates_zero_and_sorts_extra() {
        let mk = |n: u32| DracoSkinSet {
            set_index: n,
            weights: vec![SkinWeight::default()],
        };
        // 乱序输入（模拟 Draco 流属性顺序）。
        let (first, extra) = split_skin_sets(vec![mk(2), mk(0), mk(1)]);
        assert_eq!(first.len(), 1, "第 0 组应进入 skins");
        assert_eq!(
            extra.iter().map(|s| s.set_index).collect::<Vec<_>>(),
            vec![1, 2],
            "额外组必须按 n 升序"
        );
        assert_eq!(extra[0].weights.len(), 1);
    }
}
