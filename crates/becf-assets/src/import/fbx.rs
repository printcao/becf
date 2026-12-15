//! FBX 解析（v1 子集）：Kaydara FBX Binary 7400/7500（zlib 节点）+ 基础 ASCII。
//!
//! 只提取网格：`Vertices` / `PolygonVertexIndex` / `Normals` / `UV`（含
//! Mapping/Reference 类型与索引数组），以及材质名（经 Connections 关联）。
//!
//! 明确不支持（返回 [`AssetError::Unsupported`]，不 panic）：
//! - 骨骼蒙皮（Deformer/Skin/Cluster）、动画曲线、变形目标、NURBS/曲线；
//! - 多材质面级分配（LayerElementMaterial 的逐面索引），v1 取模型首个材质；
//! - 外部纹理引用与材质 PBR 参数；
//! - 非 Mesh 几何类型（NURBS、Patch 等）。

use super::{CpuMesh, SkinWeight};
use crate::anim::AnimationCurve;
use crate::rig::{AnimChannel, AnimClip, AnimPath, Interpolation, Joint, Rig};
use crate::skin::{compose_trs, globals_from_local, inverse4};
use crate::{AssetError, Result};
use flate2::read::ZlibDecoder;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

const FBX_MAGIC: &[u8; 21] = b"Kaydara FBX Binary  \x00";

pub fn load_fbx(bytes: &[u8]) -> Result<Vec<CpuMesh>> {
    if bytes.starts_with(FBX_MAGIC) {
        if bytes.len() < 27 {
            return Err(AssetError::Format("FBX 头过短（<27B）".into()));
        }
        let version = u32::from_le_bytes([bytes[23], bytes[24], bytes[25], bytes[26]]);
        let world = parse_binary(bytes, version)?;
        let meshes = build_meshes_with_world(world);
        if meshes.is_empty() {
            return Err(AssetError::Unsupported(
                "FBX 中没有可提取的 Mesh 几何（可能是纯动画/骨骼文件）".into(),
            ));
        }
        Ok(meshes)
    } else {
        let text = std::str::from_utf8(bytes).map_err(|e| {
            AssetError::Format(format!("FBX 既不是二进制也不是 UTF-8 ASCII: {e}"))
        })?;
        if text.contains("Geometry:") || text.contains("Vertices:") {
            let world = parse_ascii(text)?;
            let meshes = build_meshes_with_world(world);
            if meshes.is_empty() {
                return Err(AssetError::Unsupported(
                    "ASCII FBX 中没有可提取的 Mesh 几何".into(),
                ));
            }
            Ok(meshes)
        } else {
            Err(AssetError::Unsupported(
                "无法识别的 FBX 格式（既非 Kaydara 二进制头，也无 ASCII Geometry）".into(),
            ))
        }
    }
}

/// 单个骨骼（LimbNode）的层级信息（不含矩阵；矩阵解码见后续 IBM/TRS 接线）。
#[derive(Clone, Debug, Default)]
pub struct FbxBoneInfo {
    pub id: i64,
    pub name: String,
    pub parent: Option<i64>,
}

/// 单个蒙皮几何的权重统计。
#[derive(Clone, Debug, Default)]
pub struct FbxGeomSkinInfo {
    pub geometry_id: i64,
    pub name: String,
    /// 原始控制顶点数（Vertices/3）。
    pub control_vertices: usize,
    /// 该几何关联的 Cluster 数。
    pub clusters: usize,
    /// 至少有一个非零权重的控制顶点数。
    pub weighted_controls: usize,
}

/// FBX 骨骼/蒙皮/动画的实测摘要（用于导入报告与 `.level` 接线核对）。
#[derive(Clone, Debug, Default)]
pub struct FbxSkinSummary {
    pub bone_count: usize,
    pub bones: Vec<FbxBoneInfo>,
    pub skinned_geometry_count: usize,
    pub cluster_count: usize,
    pub animation_stack_count: usize,
    pub geometries: Vec<FbxGeomSkinInfo>,
}

/// FBX 局部 TRS、BindPose IBM 与 AnimationCurve 转换后的可运行 Rig/Clip。
#[derive(Clone, Debug, Default)]
pub struct FbxRigAnim {
    pub rig: Rig,
    pub clips: Vec<AnimClip>,
    pub bone_count: usize,
    pub clip_count: usize,
    pub curve_count: usize,
    pub key_count: usize,
    pub pose_matrix_count: usize,
    pub pose_global_matches: usize,
    pub pose_local_matches: usize,
    pub pose_fallback_globals: usize,
    pub animation_stack_count: usize,
    /// 骨骼名 → 关节下标（与 [`Rig::joints`] 同序）。
    pub bone_index: HashMap<String, u32>,
    /// 材质名与解析到的 albedo 贴图文件名（若 FBX 连接/同名文件可识别）。
    pub materials: Vec<FbxMaterialInfo>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FbxMaterialInfo {
    pub name: String,
    pub diffuse_texture: Option<String>,
}

/// 解析二进制 FBX 的 Rig/IBM/动画曲线。ASCII FBX 暂不支持曲线与 BindPose。
pub fn load_fbx_rig_anim(bytes: &[u8]) -> Result<FbxRigAnim> {
    if !bytes.starts_with(FBX_MAGIC) {
        return Err(AssetError::Unsupported(
            "Rig/动画曲线目前仅支持二进制 FBX（ASCII FBX 请先转换）".into(),
        ));
    }
    if bytes.len() < 27 {
        return Err(AssetError::Format("FBX 头过短（<27B）".into()));
    }
    let version = u32::from_le_bytes([bytes[23], bytes[24], bytes[25], bytes[26]]);
    let world = parse_binary(bytes, version)?;
    Ok(build_rig_anim(world))
}

/// 解析二进制 FBX 的骨骼/蒙皮/动画摘要。ASCII FBX 暂不支持蒙皮统计。
pub fn load_fbx_skin_summary(bytes: &[u8]) -> Result<FbxSkinSummary> {
    if !bytes.starts_with(FBX_MAGIC) {
        return Err(AssetError::Unsupported(
            "骨骼/蒙皮摘要目前仅支持二进制 FBX（ASCII FBX 请先转换）".into(),
        ));
    }
    if bytes.len() < 27 {
        return Err(AssetError::Format("FBX 头过短（<27B）".into()));
    }
    let version = u32::from_le_bytes([bytes[23], bytes[24], bytes[25], bytes[26]]);
    let world = parse_binary(bytes, version)?;

    let mut geometries = Vec::new();
    let mut cluster_total = 0usize;
    for g in &world.geos {
        let Some(weights) = world.geom_weights.get(&g.id) else {
            continue;
        };
        let clusters = world.geom_cluster_count.get(&g.id).copied().unwrap_or(0);
        cluster_total += clusters;
        geometries.push(FbxGeomSkinInfo {
            geometry_id: g.id,
            name: g.name.clone(),
            control_vertices: g.verts.len() / 3,
            clusters,
            weighted_controls: weights.len(),
        });
    }
    let bones = world
        .bones
        .iter()
        .map(|b| FbxBoneInfo {
            id: b.id,
            name: b.name.clone(),
            parent: b.parent,
        })
        .collect();

    Ok(FbxSkinSummary {
        bone_count: world.bones.len(),
        bones,
        skinned_geometry_count: geometries.len(),
        cluster_count: cluster_total,
        animation_stack_count: world.animation_stack_count,
        geometries,
    })
}

// ================= 中间几何 / 世界 =================

#[derive(Default, Clone)]
struct GeoData {
    id: i64,
    name: String,
    verts: Vec<f64>,
    pvi: Vec<i32>,
    normals: Vec<f64>,
    normal_map: String,
    normal_ref: String,
    normal_index: Vec<i32>,
    uvs: Vec<f64>,
    uv_map: String,
    uv_ref: String,
    uv_index: Vec<i32>,
}

#[derive(Default)]
struct FbxWorld {
    geos: Vec<GeoData>,
    materials: HashMap<i64, String>,
    /// (type, src, dst)，type 通常为 "OO"/"OP"。
    connections: Vec<(String, i64, i64)>,
    /// 骨骼（LimbNode）id → 全局关节下标（按 Objects 出现顺序，u16）。
    bone_index: HashMap<i64, u16>,
    /// 骨骼 id → (名称, 父骨骼 id)。
    bones: Vec<BoneRec>,
    /// 几何 id → 每个控制点的 top4 权重（joint 为全局 bone_index）。
    geom_weights: HashMap<i64, HashMap<usize, SkinWeight>>,
    /// 几何 id → 该网格的 cluster 数（用于摘要/证据）。
    geom_cluster_count: HashMap<i64, usize>,
    /// 动画栈数量。
    animation_stack_count: usize,
    /// OP 连接的第 4 个属性名（如 `Lcl Translation`、`d|X`）。
    connection_props: Vec<(String, i64, i64, String)>,
    /// Model id → 局部 TRS（T/R 角度/S）。
    model_local: HashMap<i64, [f64; 10]>,
    /// PoseNode 中读取的绑定矩阵（FBX 通常为全局绑定矩阵）。
    pose_matrices: HashMap<i64, [f64; 16]>,
    /// AnimationStack id → (名称, LocalStop KTime)。
    anim_stacks: HashMap<i64, (String, i64)>,
    /// AnimationLayer id → (名称, Weight)。
    anim_layers: HashMap<i64, (String, f64)>,
    /// AnimationCurveNode id → 名称。
    curve_nodes: HashMap<i64, String>,
    /// AnimationCurve id → (KeyTime ticks, KeyValueFloat)。
    curves: HashMap<i64, (Vec<i64>, Vec<f32>)>,
    /// Texture/Video id → 外部文件名。
    texture_files: HashMap<i64, String>,
}

#[derive(Clone, Debug)]
struct BoneRec {
    id: i64,
    name: String,
    parent: Option<i64>,
}

/// 一个 Cluster 的原始权重（尚未关联骨骼/几何）。
#[derive(Clone, Debug, Default)]
struct ClusterRaw {
    id: i64,
    indexes: Vec<i32>,
    weights: Vec<f64>,
}

fn build_meshes_with_world(world: FbxWorld) -> Vec<CpuMesh> {
    let mut out = Vec::new();
    for g in &world.geos {
        if g.verts.is_empty() || g.pvi.is_empty() {
            continue;
        }
        // 几何 → 模型 → 材质（OO 连接）。
        let model_id = world
            .connections
            .iter()
            .find(|(t, src, _)| t == "OO" && *src == g.id)
            .map(|(_, _, dst)| *dst);
        let material = model_id
            .and_then(|mid| {
                world
                    .connections
                    .iter()
                    .find(|(t, src, dst)| {
                        t == "OO" && *dst == mid && world.materials.contains_key(src)
                    })
            })
            .and_then(|(_, src, _)| world.materials.get(src))
            .cloned()
            .unwrap_or_default();

        let mut mesh = CpuMesh {
            name: g.name.clone(),
            material,
            ..Default::default()
        };
        // 该几何的控制点权重（Cluster 解码后）；角点展开时按控制顶点查。
        let weights = world.geom_weights.get(&g.id);

        // 多边形遍历：负索引表示该多边形最后一个角点（实际索引 = !v）。
        let mut corner_cursor = 0usize;
        let mut poly: Vec<usize> = Vec::new();

        for &pvi in &g.pvi {
            if pvi < 0 {
                poly.push((!pvi) as usize);
                corner_cursor += 1;
                emit_polygon(g, &poly, corner_cursor, weights, &mut mesh);
                poly.clear();
            } else {
                poly.push(pvi as usize);
                corner_cursor += 1;
            }
        }

        if !mesh.indices.is_empty() {
            out.push(mesh);
        }
    }
    out
}

/// 扇形三角化一个多边形，每个角点输出为独立顶点（保证 UV/法线按角点插值）。
fn emit_polygon(
    g: &GeoData,
    corners: &[usize],
    cursor: usize,
    weights: Option<&HashMap<usize, SkinWeight>>,
    mesh: &mut CpuMesh,
) {
    if corners.len() < 3 {
        return;
    }
    let base = cursor - corners.len();
    for i in 1..corners.len() - 1 {
        let tri = [corners[0], corners[i], corners[i + 1]];
        let local = [0usize, i, i + 1];

        let mut pos = [[0.0f32; 3]; 3];
        let mut nrm = [[0.0f32; 3]; 3];
        let mut uv = [[0.0f32; 2]; 3];
        for k in 0..3 {
            let vi = tri[k];
            let o = vi * 3;
            if o + 2 < g.verts.len() {
                pos[k] = [
                    g.verts[o] as f32,
                    g.verts[o + 1] as f32,
                    g.verts[o + 2] as f32,
                ];
            }
            let corner_global = base + local[k];
            nrm[k] = resolve_normal(g, vi, corner_global);
            uv[k] = resolve_uv(g, vi, corner_global);
        }

        if g.normals.len() < 3 {
            // 法线缺失：面法线（平面着色）。
            let e1 = [
                pos[1][0] - pos[0][0],
                pos[1][1] - pos[0][1],
                pos[1][2] - pos[0][2],
            ];
            let e2 = [
                pos[2][0] - pos[0][0],
                pos[2][1] - pos[0][1],
                pos[2][2] - pos[0][2],
            ];
            let n = [
                e1[1] * e2[2] - e1[2] * e2[1],
                e1[2] * e2[0] - e1[0] * e2[2],
                e1[0] * e2[1] - e1[1] * e2[0],
            ];
            let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            let n = if l > 1e-8 {
                [n[0] / l, n[1] / l, n[2] / l]
            } else {
                [0.0, 1.0, 0.0]
            };
            nrm = [n, n, n];
        }

        for k in 0..3 {
            let idx = mesh.positions.len() as u32;
            mesh.positions.push(pos[k]);
            mesh.normals.push(nrm[k]);
            mesh.uvs.push(uv[k]);
            mesh.indices.push(idx);
            // 权重按“控制顶点”查（FBX Indexes/Weights 作用于原始控制点，
            // 而输出顶点是按角点展开的，同一控制顶点的多个角点共享权重）。
            let skin = weights
                .and_then(|m| m.get(&tri[k]))
                .copied()
                .unwrap_or_default();
            mesh.skins.push(skin);
        }
    }
}

fn resolve_normal(g: &GeoData, vertex: usize, corner: usize) -> [f32; 3] {
    if g.normals.len() < 3 {
        return [0.0, 1.0, 0.0];
    }
    let idx = if g.normal_map == "ByPolygonVertex" {
        if g.normal_ref == "IndexToDirect" {
            g.normal_index.get(corner).copied().unwrap_or(0) as usize
        } else {
            corner
        }
    } else if g.normal_map == "ByVertice" {
        if g.normal_ref == "IndexToDirect" {
            g.normal_index.get(vertex).copied().unwrap_or(0) as usize
        } else {
            vertex
        }
    } else {
        corner
    };
    let o = idx * 3;
    if o + 2 < g.normals.len() {
        [
            g.normals[o] as f32,
            g.normals[o + 1] as f32,
            g.normals[o + 2] as f32,
        ]
    } else {
        [0.0, 1.0, 0.0]
    }
}

fn resolve_uv(g: &GeoData, vertex: usize, corner: usize) -> [f32; 2] {
    if g.uvs.len() < 2 {
        return [0.0, 0.0];
    }
    let idx = if g.uv_map == "ByPolygonVertex" {
        if g.uv_ref == "IndexToDirect" {
            g.uv_index.get(corner).copied().unwrap_or(0) as usize
        } else {
            corner
        }
    } else if g.uv_map == "ByVertice" {
        if g.uv_ref == "IndexToDirect" {
            g.uv_index.get(vertex).copied().unwrap_or(0) as usize
        } else {
            vertex
        }
    } else {
        corner
    };
    let o = idx * 2;
    if o + 1 < g.uvs.len() {
        [g.uvs[o] as f32, g.uvs[o + 1] as f32]
    } else {
        [0.0, 0.0]
    }
}

// ================= 二进制 FBX =================

#[derive(Debug)]
#[allow(dead_code)]
enum Prop {
    I16(i16),
    Bool(bool),
    I32(i32),
    F32(f32),
    F64(f64),
    I64(i64),
    Str(String),
    Raw(Vec<u8>),
    Array {
        kind: u8,
        len: u32,
        encoding: u32,
        data: Vec<u8>,
    },
}

#[derive(Debug, Default)]
struct Node {
    name: String,
    props: Vec<Prop>,
    children: Vec<Node>,
}

struct BinParser<'a> {
    d: &'a [u8],
    p: usize,
    ver: u32,
}

fn parse_binary(bytes: &[u8], version: u32) -> Result<FbxWorld> {
    let mut parser = BinParser {
        d: bytes,
        p: 27,
        ver: version,
    };
    // FBX 顶层是多个平级节点（FBXHeaderExtension / GlobalSettings / Objects /
    // Connections / ...），不是单根。循环解析到文件尾。
    let mut root = Node::default();
    while parser.p < bytes.len() {
        match parser.parse_node()? {
            Some(n) => root.children.push(n),
            None => break,
        }
    }

    let mut world = FbxWorld::default();

    // 骨骼 / Skin / Cluster 原始收集（Connections 解析后再关联）。
    let mut limb_models: Vec<(i64, String)> = Vec::new();
    let mut model_set: std::collections::HashSet<i64> = Default::default();
    let mut geom_set: std::collections::HashSet<i64> = Default::default();
    let mut skin_ids: Vec<i64> = Vec::new();
    let mut clusters: Vec<ClusterRaw> = Vec::new();

    if let Some(objects) = root.children.iter().find(|n| n.name == "Objects") {
        for obj in &objects.children {
            match obj.name.as_str() {
                "Geometry" => {
                    let gid = prop_i64(&obj.props, 0).unwrap_or(0);
                    geom_set.insert(gid);
                    if let Some(g) = extract_geometry(obj) {
                        world.geos.push(g);
                    }
                }
                "Material" => {
                    let id = prop_i64(&obj.props, 0).unwrap_or(0);
                    let name = prop_str(&obj.props, 1).unwrap_or_default();
                    world.materials.insert(id, name);
                }
                "Model" => {
                    let id = prop_i64(&obj.props, 0).unwrap_or(0);
                    let name = clean_fbx_name(&prop_str(&obj.props, 1).unwrap_or_default());
                    let class = prop_str(&obj.props, 2).unwrap_or_default();
                    model_set.insert(id);
                    world.model_local.insert(id, extract_local_trs(obj));
                    if class == "LimbNode" {
                        limb_models.push((id, name));
                    }
                }
                "Pose" => {
                    extract_pose_matrices(obj, &mut world.pose_matrices);
                }
                "AnimationStack" => {
                    let id = prop_i64(&obj.props, 0).unwrap_or(0);
                    let name = clean_fbx_name(&prop_str(&obj.props, 1).unwrap_or_default());
                    let stop = fbx_property_i64(obj, "LocalStop").unwrap_or(0);
                    world.anim_stacks.insert(id, (name, stop));
                    world.animation_stack_count += 1;
                }
                "AnimationLayer" => {
                    let id = prop_i64(&obj.props, 0).unwrap_or(0);
                    let name = clean_fbx_name(&prop_str(&obj.props, 1).unwrap_or_default());
                    let weight = fbx_property_f64(obj, "Weight").unwrap_or(1.0);
                    world.anim_layers.insert(id, (name, weight));
                }
                "AnimationCurveNode" => {
                    let id = prop_i64(&obj.props, 0).unwrap_or(0);
                    let name = clean_fbx_name(&prop_str(&obj.props, 1).unwrap_or_default());
                    world.curve_nodes.insert(id, name);
                }
                "AnimationCurve" => {
                    let id = prop_i64(&obj.props, 0).unwrap_or(0);
                    let mut times = Vec::new();
                    let mut values = Vec::new();
                    for child in &obj.children {
                        match child.name.as_str() {
                            "KeyTime" => {
                                if let Some((k, len, enc, data)) = array_parts(&child.props, 0) {
                                    if k == b'l' {
                                        times = decode_i64(data, enc, len);
                                    }
                                }
                            }
                            "KeyValueFloat" => {
                                if let Some((k, len, enc, data)) = array_parts(&child.props, 0) {
                                    if k == b'f' {
                                        values = decode_f32(data, enc, len);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    world.curves.insert(id, (times, values));
                }
                "Texture" | "Video" => {
                    let id = prop_i64(&obj.props, 0).unwrap_or(0);
                    let file = fbx_child_string(obj, "FileName")
                        .or_else(|| fbx_child_string(obj, "RelativeFilename"));
                    if let Some(file) = file {
                        world.texture_files.insert(id, file);
                    }
                }
                "Deformer" => {
                    let id = prop_i64(&obj.props, 0).unwrap_or(0);
                    let typ = prop_str(&obj.props, 2).unwrap_or_default();
                    if typ == "Skin" {
                        skin_ids.push(id);
                    } else if typ == "Cluster" {
                        let mut idx = Vec::new();
                        let mut wts = Vec::new();
                        for child in &obj.children {
                            match child.name.as_str() {
                                "Indexes" => {
                                    if let Some((k, len, enc, data)) = array_parts(&child.props, 0)
                                    {
                                        if k == b'i' {
                                            idx = decode_i32(data, enc, len);
                                        }
                                    }
                                }
                                "Weights" => {
                                    if let Some((k, len, enc, data)) = array_parts(&child.props, 0)
                                    {
                                        if k == b'd' {
                                            wts = decode_f64(data, enc, len);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        clusters.push(ClusterRaw {
                            id,
                            indexes: idx,
                            weights: wts,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(conns) = root.children.iter().find(|n| n.name == "Connections") {
        for c in &conns.children {
            if c.name == "C" {
                let typ = prop_str(&c.props, 0).unwrap_or_default();
                let src = prop_i64(&c.props, 1).unwrap_or(0);
                let dst = prop_i64(&c.props, 2).unwrap_or(0);
                let prop = prop_str(&c.props, 3).unwrap_or_default();
                world.connections.push((typ.clone(), src, dst));
                world.connection_props.push((typ, src, dst, prop));
            }
        }
    }

    // 骨骼全局下标（按 Objects 出现顺序，确定性）。
    for (i, (id, name)) in limb_models.iter().enumerate() {
        world.bone_index.insert(*id, i as u16);
        world.bones.push(BoneRec {
            id: *id,
            name: name.clone(),
            parent: None,
        });
    }
    let bone_by_id: HashMap<i64, usize> = world
        .bones
        .iter()
        .enumerate()
        .map(|(i, b)| (b.id, i))
        .collect();
    // 父子层级：OO 两端都是 Model 时，src=子，dst=父。
    for (t, s, d) in &world.connections {
        if t == "OO" && model_set.contains(s) && model_set.contains(d) {
            if let Some(i) = bone_by_id.get(s) {
                world.bones[*i].parent = Some(*d);
            }
        }
    }

    // Skin → Geometry（OO，任一方向命中几何）。
    let mut skin_to_geom: HashMap<i64, i64> = HashMap::new();
    for sid in &skin_ids {
        for (t, s, d) in &world.connections {
            if t != "OO" {
                continue;
            }
            let other = if s == sid {
                *d
            } else if d == sid {
                *s
            } else {
                continue;
            };
            if geom_set.contains(&other) {
                skin_to_geom.insert(*sid, other);
            }
        }
    }

    // Cluster → Skin / Bone（OO，任一方向）。
    let mut cluster_skin: HashMap<i64, i64> = HashMap::new();
    let mut cluster_bone: HashMap<i64, i64> = HashMap::new();
    for c in &clusters {
        for (t, s, d) in &world.connections {
            if t != "OO" {
                continue;
            }
            let other = if *s == c.id {
                *d
            } else if *d == c.id {
                *s
            } else {
                continue;
            };
            if skin_ids.contains(&other) {
                cluster_skin.insert(c.id, other);
            } else if model_set.contains(&other) {
                cluster_bone.insert(c.id, other);
            }
        }
    }

    // 汇总每个几何的控制点权重（原始 (joint, w)），随后 top4 归一化。
    let mut raw_by_geom: HashMap<i64, HashMap<usize, Vec<(u16, f32)>>> = HashMap::new();
    let mut cluster_count_by_geom: HashMap<i64, usize> = HashMap::new();
    for c in &clusters {
        let Some(skin) = cluster_skin.get(&c.id) else { continue };
        let Some(geom) = skin_to_geom.get(skin) else { continue };
        let Some(bone) = cluster_bone.get(&c.id) else { continue };
        let Some(joint) = world.bone_index.get(bone).copied() else { continue };
        *cluster_count_by_geom.entry(*geom).or_default() += 1;
        let n = c.indexes.len().min(c.weights.len());
        let map = raw_by_geom.entry(*geom).or_default();
        for i in 0..n {
            let control = c.indexes[i] as usize;
            let w = c.weights[i] as f32;
            if w == 0.0 {
                continue;
            }
            map.entry(control).or_default().push((joint, w));
        }
    }
    for (geom, mut ctrl) in raw_by_geom {
        let mut out: HashMap<usize, SkinWeight> = HashMap::new();
        for (control, mut entries) in ctrl.drain() {
            entries.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            entries.truncate(4);
            let sum: f32 = entries.iter().map(|e| e.1).sum();
            let mut joints = [0u16; 4];
            let mut weights = [0f32; 4];
            for (k, (j, w)) in entries.iter().enumerate() {
                joints[k] = *j;
                weights[k] = if sum > 1e-8 { *w / sum } else { 0.0 };
            }
            out.insert(control, SkinWeight { joints, weights });
        }
        world.geom_weights.insert(geom, out);
    }
    world.geom_cluster_count = cluster_count_by_geom;

    Ok(world)
}

const FBX_KTIME_ONE_SECOND: f64 = 46_186_158_000.0;

fn clean_fbx_name(name: &str) -> String {
    let raw = name.split('\0').next().unwrap_or(name).trim();
    // Blender 导出的动画栈名常为 `Model|Clip`；文件/段名只保留 Clip 部分。
    raw.rsplit('|').next().unwrap_or(raw).trim().to_string()
}

fn sanitize_file_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join("_");
    let trimmed = collapsed.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "clip".to_string()
    } else {
        trimmed
    }
}

fn fbx_property_values(node: &Node, property: &str) -> Vec<f64> {
    for child in &node.children {
        if child.name != "Properties70" {
            continue;
        }
        for p in &child.children {
            if prop_str(&p.props, 1).as_deref() != Some(property) {
                continue;
            }
            return p.props[4..]
                .iter()
                .filter_map(|v| match v {
                    Prop::F64(x) => Some(*x),
                    Prop::F32(x) => Some(*x as f64),
                    Prop::I64(x) => Some(*x as f64),
                    Prop::I32(x) => Some(*x as f64),
                    Prop::I16(x) => Some(*x as f64),
                    _ => None,
                })
                .collect();
        }
    }
    Vec::new()
}

fn fbx_property_f64(node: &Node, property: &str) -> Option<f64> {
    fbx_property_values(node, property).into_iter().next()
}

fn fbx_property_i64(node: &Node, property: &str) -> Option<i64> {
    fbx_property_values(node, property)
        .into_iter()
        .next()
        .map(|v| v as i64)
}

fn fbx_child_string(node: &Node, child_name: &str) -> Option<String> {
    node.children
        .iter()
        .find(|c| c.name == child_name)
        .and_then(|c| prop_str(&c.props, 0))
}

fn extract_local_trs(model: &Node) -> [f64; 10] {
    let mut local = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0];
    for (property, base) in [
        ("Lcl Translation", 0usize),
        ("Lcl Rotation", 3usize),
        ("Lcl Scale", 7usize),
    ] {
        let values = fbx_property_values(model, property);
        for i in 0..3 {
            if let Some(v) = values.get(i) {
                local[base + i] = *v;
            }
        }
    }
    local
}

fn extract_pose_matrices(pose: &Node, out: &mut HashMap<i64, [f64; 16]>) {
    for pose_node in pose.children.iter().filter(|n| n.name == "PoseNode") {
        let Some(node_id) = pose_node
            .children
            .iter()
            .find(|n| n.name == "Node")
            .and_then(|n| prop_i64(&n.props, 0))
        else {
            continue;
        };
        let Some(matrix_node) = pose_node.children.iter().find(|n| n.name == "Matrix") else {
            continue;
        };
        let Some((kind, len, enc, data)) = array_parts(&matrix_node.props, 0) else {
            continue;
        };
        if kind != b'd' || len < 16 {
            continue;
        }
        let values = decode_f64(data, enc, len);
        if values.len() >= 16 {
            let mut matrix = [0.0; 16];
            matrix.copy_from_slice(&values[..16]);
            out.insert(node_id, matrix);
        }
    }
}

fn decode_i64(data: &[u8], encoding: u32, count: u32) -> Vec<i64> {
    let raw = if encoding == 1 {
        zlib_decompress(data).unwrap_or_default()
    } else {
        data.to_vec()
    };
    let n = (count as usize).min(raw.len() / 8);
    (0..n)
        .map(|i| {
            let o = i * 8;
            i64::from_le_bytes([
                raw[o], raw[o + 1], raw[o + 2], raw[o + 3], raw[o + 4], raw[o + 5],
                raw[o + 6], raw[o + 7],
            ])
        })
        .collect()
}

fn decode_f32(data: &[u8], encoding: u32, count: u32) -> Vec<f32> {
    let raw = if encoding == 1 {
        zlib_decompress(data).unwrap_or_default()
    } else {
        data.to_vec()
    };
    let n = (count as usize).min(raw.len() / 4);
    (0..n)
        .map(|i| {
            let o = i * 4;
            f32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]])
        })
        .collect()
}

fn f64_to_f32_matrix(m: &[f64; 16]) -> [f32; 16] {
    let mut out = [0.0f32; 16];
    for i in 0..16 {
        out[i] = m[i] as f32;
    }
    out
}

fn matrix_close(a: &[f32; 16], b: &[f32; 16], tolerance: f32) -> bool {
    a.iter()
        .zip(b.iter())
        .all(|(x, y)| (x - y).abs() <= tolerance)
}

fn euler_xyz_deg_to_quat(x: f32, y: f32, z: f32) -> [f32; 4] {
    let (sx, cx) = (x.to_radians() * 0.5).sin_cos();
    let (sy, cy) = (y.to_radians() * 0.5).sin_cos();
    let (sz, cz) = (z.to_radians() * 0.5).sin_cos();
    [
        sx * cy * cz - cx * sy * sz,
        cx * sy * cz + sx * cy * sz,
        cx * cy * sz - sx * sy * cz,
        cx * cy * cz + sx * sy * sz,
    ]
}

fn sample_axis_at(times: &[f32], values: &[f32], t: f32) -> f32 {
    if times.is_empty() || values.is_empty() {
        return 0.0;
    }
    if t <= times[0] {
        return values[0];
    }
    let last = times.len() - 1;
    if t >= times[last] {
        return values[last];
    }
    let mut lo = 0;
    let mut hi = last;
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if times[mid] <= t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let span = times[hi] - times[lo];
    let alpha = if span > 1e-8 {
        ((t - times[lo]) / span).clamp(0.0, 1.0)
    } else {
        0.0
    };
    values[lo] + (values[hi] - values[lo]) * alpha
}

fn build_rig_anim(world: FbxWorld) -> FbxRigAnim {
    let mut joints = Vec::with_capacity(world.bones.len());
    let mut locals = Vec::with_capacity(world.bones.len());
    let mut bone_index = HashMap::new();
    for (i, bone) in world.bones.iter().enumerate() {
        bone_index.insert(bone.name.clone(), i as u32);
        let raw = world.model_local.get(&bone.id).copied().unwrap_or([
            0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0,
        ]);
        let local = [
            raw[0] as f32,
            raw[1] as f32,
            raw[2] as f32,
            raw[3] as f32,
            raw[4] as f32,
            raw[5] as f32,
            1.0,
            raw[7] as f32,
            raw[8] as f32,
            raw[9] as f32,
        ];
        // 第 6 个槽位在 FBX 原始数组中是占位/默认四元数 w；上面先放 1，
        // 随后用欧拉角覆盖 qx/qy/qz/qw。
        let q = euler_xyz_deg_to_quat(raw[3] as f32, raw[4] as f32, raw[5] as f32);
        let mut local = local;
        local[3..7].copy_from_slice(&q);
        locals.push(local);
        let parent = bone
            .parent
            .and_then(|pid| world.bone_index.get(&pid).copied())
            .map(|p| p as i32)
            .unwrap_or(-1);
        joints.push(Joint {
            name: bone.name.clone(),
            parent,
            translation: [local[0], local[1], local[2]],
            rotation: q,
            scale: [local[7], local[8], local[9]],
            ibm: crate::skin::identity4(),
        });
    }

    let rig_for_globals = Rig {
        joints: joints.clone(),
    };
    let globals = globals_from_local(&rig_for_globals, &locals);
    let mut pose_global_matches = 0usize;
    let mut pose_local_matches = 0usize;
    let mut pose_fallback_globals = 0usize;
    let mut pose_matrix_count = 0usize;

    for (i, bone) in world.bones.iter().enumerate() {
        let Some(pose) = world.pose_matrices.get(&bone.id) else {
            joints[i].ibm = inverse4(&globals[i]);
            pose_fallback_globals += 1;
            continue;
        };
        pose_matrix_count += 1;
        let pose_f32 = f64_to_f32_matrix(pose);
        let local_matrix = compose_trs(locals[i]);
        if matrix_close(&pose_f32, &globals[i], 1e-3) {
            joints[i].ibm = inverse4(&pose_f32);
            pose_global_matches += 1;
        } else if matrix_close(&pose_f32, &local_matrix, 1e-3) {
            // 某些导出器把 BindPose 写成节点局部矩阵；IBM 仍需全局逆矩阵。
            joints[i].ibm = inverse4(&globals[i]);
            pose_local_matches += 1;
        } else {
            joints[i].ibm = inverse4(&globals[i]);
            pose_fallback_globals += 1;
        }
    }

    let mut clips = Vec::new();
    let mut curve_count = 0usize;
    let mut key_count = 0usize;
    let mut used_clip_names = HashSet::new();

    for (&stack_id, (stack_name, stop_ticks)) in &world.anim_stacks {
        let layer_ids: Vec<i64> = world
            .connections
            .iter()
            .filter(|(t, src, dst)| t == "OO" && *dst == stack_id && world.anim_layers.contains_key(src))
            .map(|(_, src, _)| *src)
            .collect();
        let mut channels: Vec<AnimChannel> = Vec::new();
        let mut duration = (*stop_ticks as f64 / FBX_KTIME_ONE_SECOND) as f32;

        for layer_id in layer_ids {
            let curve_node_ids: Vec<i64> = world
                .connections
                .iter()
                .filter(|(t, src, dst)| t == "OO" && *dst == layer_id && world.curve_nodes.contains_key(src))
                .map(|(_, src, _)| *src)
                .collect();

            for cn_id in curve_node_ids {
                curve_count += 1;
                let target = world
                    .connection_props
                    .iter()
                    .find(|(t, src, _, prop)| {
                        t == "OP" && *src == cn_id && prop.starts_with("Lcl ")
                    })
                    .and_then(|(_, _, dst, prop)| {
                        Some((
                            *dst,
                            match prop.as_str() {
                                "Lcl Translation" => AnimPath::Translation,
                                "Lcl Rotation" => AnimPath::Rotation,
                                "Lcl Scale" => AnimPath::Scale,
                                _ => return None,
                            },
                        ))
                    });
                let Some((model_id, path)) = target else { continue };
                let Some(joint) = world.bone_index.get(&model_id).copied() else {
                    continue;
                };

                let mut axis_curves: [(Vec<f32>, Vec<f32>); 3] =
                    [Default::default(), Default::default(), Default::default()];
                for (t, src, dst, prop) in &world.connection_props {
                    if t != "OP" || *dst != cn_id || !prop.starts_with("d|") {
                        continue;
                    }
                    let axis = match prop.as_str() {
                        "d|X" => 0,
                        "d|Y" => 1,
                        "d|Z" => 2,
                        _ => continue,
                    };
                    let Some((ticks, values)) = world.curves.get(src) else { continue };
                    let times: Vec<f32> = ticks
                        .iter()
                        .map(|v| (*v as f64 / FBX_KTIME_ONE_SECOND) as f32)
                        .collect();
                    key_count += values.len();
                    axis_curves[axis] = (times, values.clone());
                }

                let (times, values) = match path {
                    AnimPath::Translation | AnimPath::Scale => {
                        let mut all_times = Vec::new();
                        for (ts, _) in &axis_curves {
                            all_times.extend_from_slice(ts);
                        }
                        all_times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                        all_times.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
                        let mut out_values = Vec::with_capacity(all_times.len() * 3);
                        for t in &all_times {
                            for axis in 0..3 {
                                out_values.push(sample_axis_at(
                                    &axis_curves[axis].0,
                                    &axis_curves[axis].1,
                                    *t,
                                ));
                            }
                        }
                        (all_times, out_values)
                    }
                    AnimPath::Rotation => {
                        let mut all_times = Vec::new();
                        for (ts, _) in &axis_curves {
                            all_times.extend_from_slice(ts);
                        }
                        all_times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                        all_times.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
                        let mut out_values = Vec::with_capacity(all_times.len() * 4);
                        for t in &all_times {
                            let euler = [
                                sample_axis_at(&axis_curves[0].0, &axis_curves[0].1, *t),
                                sample_axis_at(&axis_curves[1].0, &axis_curves[1].1, *t),
                                sample_axis_at(&axis_curves[2].0, &axis_curves[2].1, *t),
                            ];
                            out_values.extend_from_slice(&euler_xyz_deg_to_quat(
                                euler[0], euler[1], euler[2],
                            ));
                        }
                        (all_times, out_values)
                    }
                };

                if times.is_empty() || values.is_empty() {
                    continue;
                }
                duration = duration.max(*times.last().unwrap_or(&0.0));
                let curve = AnimationCurve::new(times, values);
                channels.push(curve.into_channel(
                    joint as u32,
                    path,
                    Interpolation::Linear,
                ));
            }
        }

        if channels.is_empty() {
            continue;
        }
        let raw_name = if stack_name.is_empty() {
            format!("clip_{stack_id}")
        } else {
            stack_name.clone()
        };
        let mut name = sanitize_file_name(&raw_name);
        let mut unique = 2;
        while used_clip_names.contains(&name) {
            name = format!("{stack_name}_{unique}");
            unique += 1;
        }
        used_clip_names.insert(name.clone());
        clips.push(AnimClip {
            name,
            duration,
            channels,
        });
    }

    let mut materials = Vec::new();
    for (material_id, material_name) in &world.materials {
        let mut diffuse_texture = world
            .connection_props
            .iter()
            .find(|(kind, src, dst, prop)| {
                kind == "OP"
                    && dst == material_id
                    && prop.to_ascii_lowercase().contains("diffuse")
                    && world.texture_files.contains_key(src)
            })
            .and_then(|(_, src, _, _)| world.texture_files.get(src).cloned());
        if diffuse_texture.is_none() {
            let wanted = material_name.to_ascii_lowercase();
            diffuse_texture = world
                .texture_files
                .values()
                .find(|file| {
                    Path::new(file)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(|stem| stem.to_ascii_lowercase() == wanted)
                        .unwrap_or(false)
                })
                .cloned();
        }
        materials.push(FbxMaterialInfo {
            name: material_name.clone(),
            diffuse_texture,
        });
    }

    let clip_count = clips.len();
    FbxRigAnim {
        rig: Rig { joints },
        clips,
        bone_count: world.bones.len(),
        clip_count,
        curve_count,
        key_count,
        pose_matrix_count,
        pose_global_matches,
        pose_local_matches,
        pose_fallback_globals,
        animation_stack_count: world.animation_stack_count,
        bone_index,
        materials,
    }
}

fn extract_geometry(node: &Node) -> Option<GeoData> {
    let mut g = GeoData {
        id: prop_i64(&node.props, 0).unwrap_or(0),
        name: prop_str(&node.props, 1).unwrap_or_default(),
        ..Default::default()
    };

    for child in &node.children {
        match child.name.as_str() {
            "Vertices" => {
                if let Some((kind, len, enc, data)) = array_parts(&child.props, 0) {
                    if kind == b'd' {
                        g.verts = decode_f64(data, enc, len);
                    }
                }
            }
            "PolygonVertexIndex" => {
                if let Some((kind, len, enc, data)) = array_parts(&child.props, 0) {
                    if kind == b'i' {
                        g.pvi = decode_i32(data, enc, len);
                    }
                }
            }
            "Normals" => {
                if let Some((kind, len, enc, data)) = array_parts(&child.props, 0) {
                    if kind == b'd' {
                        g.normals = decode_f64(data, enc, len);
                    }
                }
                for sub in &child.children {
                    match sub.name.as_str() {
                        "MappingInformationType" => {
                            g.normal_map = prop_str(&sub.props, 0).unwrap_or_default();
                        }
                        "ReferenceInformationType" => {
                            g.normal_ref = prop_str(&sub.props, 0).unwrap_or_default();
                        }
                        "NormalIndex" => {
                            if let Some((kind, len, enc, data)) = array_parts(&sub.props, 0) {
                                if kind == b'i' {
                                    g.normal_index = decode_i32(data, enc, len);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "UV" => {
                if let Some((kind, len, enc, data)) = array_parts(&child.props, 0) {
                    if kind == b'd' {
                        g.uvs = decode_f64(data, enc, len);
                    }
                }
                for sub in &child.children {
                    match sub.name.as_str() {
                        "MappingInformationType" => {
                            g.uv_map = prop_str(&sub.props, 0).unwrap_or_default();
                        }
                        "ReferenceInformationType" => {
                            g.uv_ref = prop_str(&sub.props, 0).unwrap_or_default();
                        }
                        "UVIndex" => {
                            if let Some((kind, len, enc, data)) = array_parts(&sub.props, 0) {
                                if kind == b'i' {
                                    g.uv_index = decode_i32(data, enc, len);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if g.verts.is_empty() || g.pvi.is_empty() {
        return None;
    }
    Some(g)
}

impl<'a> BinParser<'a> {
    fn parse_node(&mut self) -> Result<Option<Node>> {
        if self.p + (if self.ver >= 7500 { 25 } else { 17 }) > self.d.len() {
            return Ok(None);
        }
        let (end, nprops, plen, name_len) = if self.ver >= 7500 {
            let end = self.u64()?;
            let nprops = self.u64()?;
            let plen = self.u64()?;
            let name_len = self.d[self.p] as usize;
            self.p += 1;
            (end, nprops, plen, name_len)
        } else {
            let end = self.u32()? as u64;
            let nprops = self.u32()? as u64;
            let plen = self.u32()? as u64;
            let name_len = self.d[self.p] as usize;
            self.p += 1;
            (end, nprops, plen, name_len)
        };

        if end == 0 && nprops == 0 && plen == 0 && name_len == 0 {
            return Ok(None);
        }

        if self.p + name_len > self.d.len() {
            return Err(AssetError::Format("FBX 节点名越界".into()));
        }
        let name = String::from_utf8_lossy(&self.d[self.p..self.p + name_len]).into_owned();
        self.p += name_len;

        let mut props = Vec::with_capacity(nprops as usize);
        for _ in 0..nprops {
            props.push(self.parse_prop()?);
        }

        let mut children = Vec::new();
        while self.p < end as usize {
            match self.parse_node()? {
                Some(child) => children.push(child),
                None => break,
            }
        }
        // 容错：若子节点解析后未恰好到 end，直接跳到 end。
        if (end as usize) <= self.d.len() {
            self.p = end as usize;
        }
        Ok(Some(Node {
            name,
            props,
            children,
        }))
    }

    fn parse_prop(&mut self) -> Result<Prop> {
        let tc = self.d[self.p];
        self.p += 1;
        Ok(match tc {
            b'Y' => Prop::I16(self.i16()?),
            b'C' => {
                let v = self.d[self.p] != 0;
                self.p += 1;
                Prop::Bool(v)
            }
            b'I' => Prop::I32(self.i32()?),
            b'F' => Prop::F32(self.f32()?),
            b'D' => Prop::F64(self.f64()?),
            b'L' => Prop::I64(self.i64()?),
            b'S' => {
                let len = self.u32()? as usize;
                let s = String::from_utf8_lossy(self.take(len)?).into_owned();
                Prop::Str(s)
            }
            b'R' => {
                let len = self.u32()? as usize;
                Prop::Raw(self.take(len)?.to_vec())
            }
            b'f' | b'd' | b'i' | b'l' | b'b' => {
                let len = self.u32()?;
                let encoding = self.u32()?;
                let comp_len = self.u32()? as usize;
                let data = self.take(comp_len)?.to_vec();
                Prop::Array {
                    kind: tc,
                    len,
                    encoding,
                    data,
                }
            }
            _ => {
                return Err(AssetError::Unsupported(format!(
                    "FBX 未知属性类型 0x{tc:02X}（偏移 {}）",
                    self.p - 1
                )));
            }
        })
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.p + n;
        if end > self.d.len() {
            return Err(AssetError::Format("FBX 数据截断".into()));
        }
        let s = &self.d[self.p..end];
        self.p = end;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn i16(&mut self) -> Result<i16> {
        Ok(self.u16()? as i16)
    }
    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(self.u32()? as i32)
    }
    fn u64(&mut self) -> Result<u64> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(self.u64()? as i64)
    }
    fn f32(&mut self) -> Result<f32> {
        let b = self.take(4)?;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn f64(&mut self) -> Result<f64> {
        let b = self.take(8)?;
        Ok(f64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
}

fn prop_i64(props: &[Prop], idx: usize) -> Option<i64> {
    match props.get(idx) {
        Some(Prop::I64(v)) => Some(*v),
        Some(Prop::I32(v)) => Some(*v as i64),
        _ => None,
    }
}

fn prop_str(props: &[Prop], idx: usize) -> Option<String> {
    match props.get(idx) {
        Some(Prop::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn array_parts(props: &[Prop], idx: usize) -> Option<(u8, u32, u32, &[u8])> {
    match props.get(idx) {
        Some(Prop::Array {
            kind,
            len,
            encoding,
            data,
        }) => Some((*kind, *len, *encoding, data)),
        _ => None,
    }
}

fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>> {
    let mut dec = ZlibDecoder::new(data);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)
        .map_err(|e| AssetError::Format(format!("FBX zlib 解压失败: {e}")))?;
    Ok(out)
}

fn decode_f64(data: &[u8], encoding: u32, count: u32) -> Vec<f64> {
    let raw = if encoding == 1 {
        zlib_decompress(data).unwrap_or_default()
    } else {
        data.to_vec()
    };
    let n = (count as usize).min(raw.len() / 8);
    (0..n)
        .map(|i| {
            let o = i * 8;
            f64::from_le_bytes([
                raw[o], raw[o + 1], raw[o + 2], raw[o + 3], raw[o + 4], raw[o + 5],
                raw[o + 6], raw[o + 7],
            ])
        })
        .collect()
}

fn decode_i32(data: &[u8], encoding: u32, count: u32) -> Vec<i32> {
    let raw = if encoding == 1 {
        zlib_decompress(data).unwrap_or_default()
    } else {
        data.to_vec()
    };
    let n = (count as usize).min(raw.len() / 4);
    (0..n)
        .map(|i| {
            let o = i * 4;
            i32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]])
        })
        .collect()
}

// ================= ASCII FBX（基础） =================

fn parse_ascii(text: &str) -> Result<FbxWorld> {
    let mut world = FbxWorld::default();
    let mut cur: Option<GeoData> = None;
    let mut block: Option<&'static str> = None;
    let mut block_is_normal = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        // Geometry 头
        if line.starts_with("Geometry:") {
            if let Some(g) = cur.take() {
                if !g.verts.is_empty() && !g.pvi.is_empty() {
                    world.geos.push(g);
                }
            }
            let mut g = GeoData::default();
            let mut parts = line.split(',');
            if let Some(id) = parts.next() {
                let id = id.trim_start_matches("Geometry:").trim();
                g.id = id.parse().unwrap_or(0);
            }
            if let Some(name) = parts.next() {
                g.name = unquote(name);
            }
            cur = Some(g);
            block = None;
            continue;
        }

        // Material 头
        if line.starts_with("Material:") {
            let mut parts = line.split(',');
            if let Some(id) = parts.next() {
                let id = id.trim_start_matches("Material:").trim();
                if let Ok(id) = id.parse::<i64>() {
                    let name = parts.next().map(unquote).unwrap_or_default();
                    world.materials.insert(id, name);
                }
            }
            continue;
        }

        // Connections
        if line.starts_with("C:") {
            let body = line.trim_start_matches("C:").trim();
            let parts: Vec<&str> = body.split(',').collect();
            if parts.len() >= 3 {
                let typ = unquote(parts[0]);
                let src = parts[1].trim().parse::<i64>().unwrap_or(0);
                let dst = parts[2].trim().parse::<i64>().unwrap_or(0);
                world.connections.push((typ, src, dst));
            }
            continue;
        }

        // 数组块开始
        let key = line.split(':').next().unwrap_or("").trim();
        if matches!(
            key,
            "Vertices" | "PolygonVertexIndex" | "Normals" | "UV" | "UVIndex" | "NormalIndex"
        ) {
            block = Some(match key {
                "Vertices" => "verts",
                "PolygonVertexIndex" => "pvi",
                "Normals" => "normals",
                "UV" => "uvs",
                "UVIndex" => "uv_index",
                "NormalIndex" => "normal_index",
                _ => unreachable!(),
            });
            block_is_normal = key == "Normals";
            // 同一行可能带 a: 数据
            if let Some(after) = line.split_once("a:") {
                if let Some(g) = cur.as_mut() {
                    append_ascii_numbers(after.1, block.unwrap(), g);
                }
            }
            continue;
        }

        // 块内映射类型
        if block_is_normal && line.starts_with("MappingInformationType") {
            if let Some(g) = cur.as_mut() {
                g.normal_map = unquote(line.split(':').nth(1).unwrap_or(""));
            }
            continue;
        }
        if block_is_normal && line.starts_with("ReferenceInformationType") {
            if let Some(g) = cur.as_mut() {
                g.normal_ref = unquote(line.split(':').nth(1).unwrap_or(""));
            }
            continue;
        }
        if block == Some("uvs") && line.starts_with("MappingInformationType") {
            if let Some(g) = cur.as_mut() {
                g.uv_map = unquote(line.split(':').nth(1).unwrap_or(""));
            }
            continue;
        }
        if block == Some("uvs") && line.starts_with("ReferenceInformationType") {
            if let Some(g) = cur.as_mut() {
                g.uv_ref = unquote(line.split(':').nth(1).unwrap_or(""));
            }
            continue;
        }

        // 数据行
        if let Some(b) = block {
            if line.contains('}') {
                // 结束行可能还带数据
                if let Some(after) = line.split_once("a:") {
                    if let Some(g) = cur.as_mut() {
                        append_ascii_numbers(after.1, b, g);
                    }
                }
                block = None;
                block_is_normal = false;
                continue;
            }
            if let Some(after) = line.split_once("a:") {
                if let Some(g) = cur.as_mut() {
                    append_ascii_numbers(after.1, b, g);
                }
            }
        }
    }

    if let Some(g) = cur.take() {
        if !g.verts.is_empty() && !g.pvi.is_empty() {
            world.geos.push(g);
        }
    }
    Ok(world)
}

fn append_ascii_numbers(tail: &str, which: &str, g: &mut GeoData) {
    let cleaned = tail.replace(['{', '}', ';'], " ");
    for tok in cleaned.split([',', ' ', '\t', '\n']) {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        match which {
            "verts" | "normals" | "uvs" => {
                if let Ok(v) = tok.parse::<f64>() {
                    match which {
                        "verts" => g.verts.push(v),
                        "normals" => g.normals.push(v),
                        _ => g.uvs.push(v),
                    }
                }
            }
            _ => {
                if let Ok(v) = tok.parse::<i32>() {
                    match which {
                        "pvi" => g.pvi.push(v),
                        "uv_index" => g.uv_index.push(v),
                        "normal_index" => g.normal_index.push(v),
                        _ => {}
                    }
                }
            }
        }
    }
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    s.trim_matches('"').trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_fbx_basic() {
        let fbx = r#"
Geometry: 100, "Cube", "Mesh" {
	Vertices: *24 {
		a: 0,0,0, 1,0,0, 1,1,0, 0,1,0
	}
	PolygonVertexIndex: *6 {
		a: 0,1,-3, 0,2,-4
	}
	Normals: *12 {
		a: 0,0,1, 0,0,1, 0,0,1, 0,0,1
		MappingInformationType: "ByPolygonVertex"
		ReferenceInformationType: "Direct"
	}
}
Material: 200, "Wood", "" {
}
Connections: {
	C: "OO", 100, 300
	C: "OO", 200, 300
}
"#;
        let world = parse_ascii(fbx).unwrap();
        assert_eq!(world.geos.len(), 1);
        assert_eq!(world.geos[0].name, "Cube");
        assert_eq!(world.geos[0].verts.len(), 12);
        assert_eq!(world.geos[0].pvi.len(), 6);
        let meshes = build_meshes_with_world(world);
        assert_eq!(meshes.len(), 1);
        assert_eq!(meshes[0].material, "Wood");
        assert_eq!(meshes[0].triangle_count(), 2);
    }

    #[test]
    fn aria_real_fbx_skin_weights_and_no_clips() {
        let path = std::path::Path::new(
            r"E:\becf\docs\port\资产验收-20261211\aria_src\Avatar_Female_Size01_AriaIdolCuteness_UI\Avatar_Female_Size01_AriaIdolCuteness_UI.fbx",
        );
        if !path.is_file() {
            eprintln!("[skip] aria fbx missing");
            return;
        }
        let bytes = std::fs::read(path).unwrap();
        let summary = load_fbx_skin_summary(&bytes).unwrap();
        eprintln!(
            "ARIA_SUMMARY bones={} skinned_geom={} clusters={} clips={}",
            summary.bone_count,
            summary.skinned_geometry_count,
            summary.cluster_count,
            summary.animation_stack_count
        );
        assert_eq!(summary.bone_count, 445);
        assert_eq!(summary.cluster_count, 322);
        assert_eq!(summary.animation_stack_count, 0);
        assert!(summary.skinned_geometry_count >= 1);

        // 权重进入按角点展开的 CpuMesh：skins 与顶点等长、非零权重归一化、关节下标合法。
        let meshes = load_fbx(&bytes).unwrap();
        let mut weighted_corners = 0usize;
        for m in &meshes {
            assert_eq!(m.skins.len(), m.positions.len(), "{} skins/verts", m.name);
            for s in &m.skins {
                let sum: f32 = s.weights.iter().sum();
                if sum > 1e-6 {
                    weighted_corners += 1;
                    assert!((sum - 1.0).abs() < 1e-3, "weight sum {sum}");
                    for j in s.joints {
                        assert!((j as usize) < summary.bone_count);
                    }
                }
            }
        }
        eprintln!("ARIA_MESHES meshes={} weighted_corners={}", meshes.len(), weighted_corners);
        assert!(weighted_corners > 0);
    }

    #[test]
    fn cecilia_real_animation_curves_to_clips() {
        let path = std::path::Path::new(
            r"E:\AnimeModels\Cecilia\Cecilia_Idle_anim.fbx",
        );
        if !path.is_file() {
            eprintln!("[skip] cecilia fbx missing");
            return;
        }
        let bytes = std::fs::read(path).unwrap();
        let rig_anim = load_fbx_rig_anim(&bytes).unwrap();
        eprintln!(
            "CECILIA_RIG bones={} clips={} curves={} keys={} poses={} global={} local={} fallback={}",
            rig_anim.bone_count,
            rig_anim.clip_count,
            rig_anim.curve_count,
            rig_anim.key_count,
            rig_anim.pose_matrix_count,
            rig_anim.pose_global_matches,
            rig_anim.pose_local_matches,
            rig_anim.pose_fallback_globals,
        );
        for clip in &rig_anim.clips {
            eprintln!(
                "CECILIA_CLIP name={} duration={:.3} channels={}",
                clip.name,
                clip.duration,
                clip.channels.len()
            );
            assert!(!clip.channels.is_empty());
            assert!(clip.duration > 0.0);
        }
        assert!(rig_anim.bone_count > 100);
        assert!(rig_anim.clip_count >= 1);
        assert!(rig_anim.curve_count > 100);
    }

    #[test]
    fn aria_bind_pose_deformation_does_not_fly() {
        let path = std::path::Path::new(
            r"E:\becf\docs\port\资产验收-20261211\aria_src\Avatar_Female_Size01_AriaIdolCuteness_UI\Avatar_Female_Size01_AriaIdolCuteness_UI.fbx",
        );
        if !path.is_file() {
            eprintln!("[skip] aria fbx missing");
            return;
        }
        let bytes = std::fs::read(path).unwrap();
        let rig_anim = load_fbx_rig_anim(&bytes).unwrap();
        let meshes = load_fbx(&bytes).unwrap();
        let skin_mats = crate::skin::pose_skin_matrices(&rig_anim.rig, None, 0.0);
        let mut max_disp = 0.0f32;
        let mut checked_vertices = 0usize;
        let mut weighted_meshes = 0usize;
        for mesh in &meshes {
            if !mesh.skins.iter().any(|s| s.weights.iter().sum::<f32>() > 1e-6) {
                continue;
            }
            weighted_meshes += 1;
            let deformed =
                crate::skin::deform_positions(&mesh.positions, &mesh.skins, &skin_mats);
            for (a, b) in mesh.positions.iter().zip(deformed.iter()) {
                max_disp = max_disp.max(
                    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2))
                        .sqrt(),
                );
                checked_vertices += 1;
            }
        }
        eprintln!(
            "ARIA_BIND meshes={} weighted_meshes={} vertices={} max_disp={:.6}",
            meshes.len(),
            weighted_meshes,
            checked_vertices,
            max_disp
        );
        assert!(weighted_meshes > 0);
        assert!(checked_vertices > 100_000);
        assert!(max_disp < 0.05, "bind pose flew: max displacement {max_disp}");
    }
}
