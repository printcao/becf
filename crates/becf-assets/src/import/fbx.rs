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

use super::CpuMesh;
use crate::{AssetError, Result};
use flate2::read::ZlibDecoder;
use std::collections::HashMap;
use std::io::Read;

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

struct FbxWorld {
    geos: Vec<GeoData>,
    materials: HashMap<i64, String>,
    /// (type, src, dst)，type 通常为 "OO"/"OP"。
    connections: Vec<(String, i64, i64)>,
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

        // 多边形遍历：负索引表示该多边形最后一个角点（实际索引 = !v）。
        let mut corner_cursor = 0usize;
        let mut poly: Vec<usize> = Vec::new();

        for &pvi in &g.pvi {
            if pvi < 0 {
                poly.push((!pvi) as usize);
                corner_cursor += 1;
                emit_polygon(g, &poly, corner_cursor, &mut mesh);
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
fn emit_polygon(g: &GeoData, corners: &[usize], cursor: usize, mesh: &mut CpuMesh) {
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

    let mut world = FbxWorld {
        geos: Vec::new(),
        materials: HashMap::new(),
        connections: Vec::new(),
    };

    if let Some(objects) = root.children.iter().find(|n| n.name == "Objects") {
        for obj in &objects.children {
            match obj.name.as_str() {
                "Geometry" => {
                    if let Some(g) = extract_geometry(obj) {
                        world.geos.push(g);
                    }
                }
                "Material" => {
                    let id = prop_i64(&obj.props, 0).unwrap_or(0);
                    let name = prop_str(&obj.props, 1).unwrap_or_default();
                    world.materials.insert(id, name);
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
                world.connections.push((typ, src, dst));
            }
        }
    }

    Ok(world)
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
    let mut world = FbxWorld {
        geos: Vec::new(),
        materials: HashMap::new(),
        connections: Vec::new(),
    };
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
}
