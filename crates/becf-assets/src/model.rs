//! MFP1 模型段负载与 Texture 媒体段负载的编解码。
//!
//! 二进制布局见 `docs/port/00-资产与产物架构.md` 2.1 / 2.2。
//!
//! ```text
//! MFP1（version=2，当前写出口径；version=1 仍可读，供旧卷兼容）：
//!   magic "MFP1" u32
//!   version u32
//!   mesh_count u32
//!   per mesh:
//!     name_len u32 + name UTF-8
//!     mat_len  u32 + material UTF-8
//!     vertex_count u32, index_count u32
//!     bounds[6] f32   (min xyz, max xyz —— 位置量化的参考盒)
//!     uv_bounds[4] f32 (min u, min v, scale u, scale v —— UV 量化的参考框)
//!     has_skin u32
//!     flags u32        bit0=索引用 u16
//!     vertices: vertex_count × { pos[3] u16, normal[3] i8, uv[2] u16 } = 13B
//!     indices : index_count × (u16 | u32)
//!     skin    : has_skin=1 时 vertex_count × { joints[4] u16, weights[4] u8 } = 12B
//!
//! version=1（旧）：vertices = 32B/顶点（pos3+nrm3+uv2 全 f32）、indices u32、
//!                 skin weights f32（24B/顶点）。
//! ```
//!
//! 为什么上量化：`.bf` 相对源 GLB 膨胀 3 倍，主因是「RGBA8 明文 + 32B/顶点 f32 +
//! u32 索引」。v2 把顶点固定成 13B（位置按逐网格 AABB 映射到 u16、法线 i8、UV 按
//! 逐网格 UV 框映射到 u16），索引能 u16 就 u16，蒙皮权重 u8 —— 精度损失远小于
//! 视觉阈值（2m 高的角色位置步进 0.03mm），但字节数直接砍掉 2/3。
//!
//! 所有整数小端；f32 为 IEEE754 小端。解码严格校验长度，截断/越界返回
//! [`AssetError::Format`]，绝不 panic。

use crate::import::{CpuMesh, SkinWeight, SkinWeightSet};
use crate::{AssetError, Result};

pub const MFP_MAGIC: &[u8; 4] = b"MFP1";
/// 当前写出版本。
pub const MFP_VERSION: u32 = 2;
/// 旧读入版本（32B 顶点 / u32 索引 / f32 权重）。
pub const MFP_VERSION_V1: u32 = 1;

/// flags bit0：索引存为 u16（顶点数 ≤ 65535 时启用）。
pub const MFP_FLAG_INDEX_U16: u32 = 0x1;

/// 逐网格量化用的参考框。
#[derive(Clone, Copy, Debug)]
struct QuantRef {
    pos_min: [f32; 3],
    pos_scale: [f32; 3],
    uv_min: [f32; 2],
    uv_scale: [f32; 2],
}

fn quant_ref(m: &CpuMesh) -> QuantRef {
    let (mn, mx) = compute_bounds(m);
    let mut q = QuantRef {
        pos_min: mn,
        pos_scale: [0.0; 3],
        uv_min: [0.0; 2],
        uv_scale: [0.0; 2],
    };
    for k in 0..3 {
        let span = mx[k] - mn[k];
        // 退化轴（平面/单点）用 0 尺度，解码时整轴回到 min，不产生除零。
        q.pos_scale[k] = if span.is_finite() && span > 0.0 { span } else { 0.0 };
    }
    let (uv_min, uv_max) = compute_uv_bounds(m);
    q.uv_min = uv_min;
    for k in 0..2 {
        let span = uv_max[k] - uv_min[k];
        q.uv_scale[k] = if span.is_finite() && span > 0.0 { span } else { 0.0 };
    }
    q
}

fn compute_uv_bounds(m: &CpuMesh) -> ([f32; 2], [f32; 2]) {
    if m.uvs.is_empty() {
        return ([0.0; 2], [0.0; 2]);
    }
    let mut mn = [f32::INFINITY; 2];
    let mut mx = [f32::NEG_INFINITY; 2];
    for uv in &m.uvs {
        for k in 0..2 {
            if uv[k].is_finite() {
                mn[k] = mn[k].min(uv[k]);
                mx[k] = mx[k].max(uv[k]);
            }
        }
    }
    if !mn[0].is_finite() || !mx[0].is_finite() {
        return ([0.0; 2], [0.0; 2]);
    }
    (mn, mx)
}

fn quant_u16(v: f32, min: f32, scale: f32) -> u16 {
    if scale <= 0.0 || !v.is_finite() {
        return 0;
    }
    let t = ((v - min) / scale).clamp(0.0, 1.0);
    (t * 65535.0 + 0.5) as u16
}

fn dequant_u16(q: u16, min: f32, scale: f32) -> f32 {
    if scale <= 0.0 {
        return min;
    }
    min + (q as f32 / 65535.0) * scale
}

fn quant_i8(v: f32) -> i8 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(-1.0, 1.0) * 127.0).round() as i8
}

/// 编码一组网格为 MFP1 段负载（version=2，量化布局）。
pub fn encode_models(meshes: &[CpuMesh]) -> Vec<u8> {
    let mut w = Writer::new();
    w.bytes(MFP_MAGIC);
    w.u32(MFP_VERSION);
    w.u32(meshes.len() as u32);

    for m in meshes {
        w.string(&m.name);
        w.string(&m.material);

        let vcount = m.positions.len() as u32;
        let icount = m.indices.len() as u32;
        w.u32(vcount);
        w.u32(icount);

        let q = quant_ref(m);
        let (mn, mx) = compute_bounds(m);
        for k in 0..3 {
            w.f32(mn[k]);
        }
        for k in 0..3 {
            w.f32(mx[k]);
        }
        w.f32(q.uv_min[0]);
        w.f32(q.uv_min[1]);
        w.f32(q.uv_scale[0]);
        w.f32(q.uv_scale[1]);

        let has_skin = if m.skins.len() == m.positions.len() && !m.skins.is_empty() {
            1u32
        } else {
            0
        };
        w.u32(has_skin);

        let use_u16 = vcount <= u16::MAX as u32 && !m.indices.is_empty();
        let mut flags = 0u32;
        if use_u16 {
            flags |= MFP_FLAG_INDEX_U16;
        }
        w.u32(flags);

        for i in 0..m.positions.len() {
            let p = m.positions[i];
            for k in 0..3 {
                w.u16(quant_u16(p[k], q.pos_min[k], q.pos_scale[k]));
            }
            let n = m.normals.get(i).copied().unwrap_or([0.0, 1.0, 0.0]);
            for k in 0..3 {
                w.i8(quant_i8(n[k]));
            }
            let uv = m.uvs.get(i).copied().unwrap_or([0.0, 0.0]);
            for k in 0..2 {
                w.u16(quant_u16(uv[k], q.uv_min[k], q.uv_scale[k]));
            }
        }

        if use_u16 {
            for &idx in &m.indices {
                w.u16(idx as u16);
            }
        } else {
            for &idx in &m.indices {
                w.u32(idx);
            }
        }

        if has_skin == 1 {
            for s in &m.skins {
                for j in s.joints {
                    w.u16(j);
                }
                for wt in s.weights {
                    let q8 = (wt.clamp(0.0, 1.0) * 255.0).round().clamp(0.0, 255.0) as u8;
                    w.u8(q8);
                }
            }
        }
    }

    w.into_bytes()
}

/// 解码 MFP1 段负载为网格列表（接受 version 1 与 2）。
pub fn decode_models(payload: &[u8]) -> Result<Vec<CpuMesh>> {
    let mut r = Reader::new(payload);
    let magic = r.take(4)?;
    if magic != MFP_MAGIC {
        return Err(AssetError::Format(format!(
            "MFP1 魔数错误：{magic:?}（期望 MFP1）"
        )));
    }
    let version = r.u32()?;
    if version != MFP_VERSION && version != MFP_VERSION_V1 {
        return Err(AssetError::Format(format!(
            "MFP1 版本 {version} 不支持（支持 1/2，期望写入 {MFP_VERSION}）"
        )));
    }
    let mesh_count = r.u32()? as usize;

    let mut out = Vec::with_capacity(mesh_count);
    for mi in 0..mesh_count {
        let name = r.string()?;
        let material = r.string()?;
        let vcount = r.u32()? as usize;
        let icount = r.u32()? as usize;
        let bounds = [
            r.f32()?,
            r.f32()?,
            r.f32()?,
            r.f32()?,
            r.f32()?,
            r.f32()?,
        ];

        if version >= 2 {
            let uv_bounds = [r.f32()?, r.f32()?, r.f32()?, r.f32()?];
            let has_skin = r.u32()?;
            let flags = r.u32()?;
            let index_u16 = flags & MFP_FLAG_INDEX_U16 != 0;

            let pos_min = [bounds[0], bounds[1], bounds[2]];
            let pos_scale = [
                bounds[3] - bounds[0],
                bounds[4] - bounds[1],
                bounds[5] - bounds[2],
            ];

            let mut positions = Vec::with_capacity(vcount);
            let mut normals = Vec::with_capacity(vcount);
            let mut uvs = Vec::with_capacity(vcount);
            for _ in 0..vcount {
                positions.push([
                    dequant_u16(r.u16()?, pos_min[0], pos_scale[0]),
                    dequant_u16(r.u16()?, pos_min[1], pos_scale[1]),
                    dequant_u16(r.u16()?, pos_min[2], pos_scale[2]),
                ]);
                normals.push([
                    r.i8()? as f32 / 127.0,
                    r.i8()? as f32 / 127.0,
                    r.i8()? as f32 / 127.0,
                ]);
                uvs.push([
                    dequant_u16(r.u16()?, uv_bounds[0], uv_bounds[2]),
                    dequant_u16(r.u16()?, uv_bounds[1], uv_bounds[3]),
                ]);
            }

            let mut indices = Vec::with_capacity(icount);
            if index_u16 {
                for _ in 0..icount {
                    indices.push(r.u16()? as u32);
                }
            } else {
                for _ in 0..icount {
                    indices.push(r.u32()?);
                }
            }

            let mut skins = Vec::new();
            if has_skin != 0 {
                skins.reserve(vcount);
                for _ in 0..vcount {
                    let mut joints = [0u16; 4];
                    for j in &mut joints {
                        *j = r.u16()?;
                    }
                    let mut wq = [0u8; 4];
                    for wv in &mut wq {
                        *wv = r.u8()?;
                    }
                    let mut weights = [0.0f32; 4];
                    let mut sum = 0.0f32;
                    for k in 0..4 {
                        weights[k] = wq[k] as f32 / 255.0;
                        sum += weights[k];
                    }
                    // u8 量化后和可能偏离 1；归一化回去，避免骨骼缩放。
                    if sum > 0.001 && (sum - 1.0).abs() > 0.002 {
                        for wk in &mut weights {
                            *wk /= sum;
                        }
                    }
                    skins.push(SkinWeight { joints, weights });
                }
            }

            if let Some(max_idx) = indices.iter().copied().max() {
                if max_idx as usize >= vcount && vcount > 0 {
                    return Err(AssetError::Format(format!(
                        "mesh {mi}（{name}）索引 {max_idx} 越界（顶点数 {vcount}）"
                    )));
                }
            }
            let _ = bounds;
            out.push(CpuMesh {
                name,
                material,
                positions,
                normals,
                uvs,
                indices,
                skins,
                // MFP1 几何段只持久化第 0 组权重；多组权重不进二进制。
                extra_skin_sets: Vec::new(),
            });
            continue;
        }

        // ---- version 1 旧布局 ----
        let has_skin = r.u32()?;
        let mut positions = Vec::with_capacity(vcount);
        let mut normals = Vec::with_capacity(vcount);
        let mut uvs = Vec::with_capacity(vcount);
        for _ in 0..vcount {
            positions.push([r.f32()?, r.f32()?, r.f32()?]);
            normals.push([r.f32()?, r.f32()?, r.f32()?]);
            uvs.push([r.f32()?, r.f32()?]);
        }

        let mut indices = Vec::with_capacity(icount);
        for _ in 0..icount {
            indices.push(r.u32()?);
        }

        let mut skins = Vec::new();
        if has_skin != 0 {
            skins.reserve(vcount);
            for _ in 0..vcount {
                let mut joints = [0u16; 4];
                for j in &mut joints {
                    *j = r.u16()?;
                }
                let mut weights = [0.0f32; 4];
                for w in &mut weights {
                    *w = r.f32()?;
                }
                skins.push(SkinWeight { joints, weights });
            }
        }

        // 越界索引不在这里报错（运行时绘制时再防护），但做一次廉价校验。
        if let Some(max_idx) = indices.iter().copied().max() {
            if max_idx as usize >= vcount && vcount > 0 {
                return Err(AssetError::Format(format!(
                    "mesh {mi}（{name}）索引 {max_idx} 越界（顶点数 {vcount}）"
                )));
            }
        }

        let _ = bounds; // 解码保留在内存中可由调用方使用；CpuMesh 暂不存 bounds。
        out.push(CpuMesh {
            name,
            material,
            positions,
            normals,
            uvs,
            indices,
            skins,
            // MFP1 旧布局同样只有第 0 组。
            extra_skin_sets: Vec::new(),
        });
    }

    if r.remaining() > 0 {
        // 尾部多余字节不致命（前向兼容），但记录在错误里便于排查。
        // 这里不报错：允许未来追加可选字段。
    }
    Ok(out)
}

/// 计算顶点 AABB；无顶点时返回零盒。
pub fn compute_bounds(m: &CpuMesh) -> ([f32; 3], [f32; 3]) {
    if m.positions.is_empty() {
        return ([0.0; 3], [0.0; 3]);
    }
    let mut mn = [f32::INFINITY; 3];
    let mut mx = [f32::NEG_INFINITY; 3];
    for p in &m.positions {
        for k in 0..3 {
            mn[k] = mn[k].min(p[k]);
            mx[k] = mx[k].max(p[k]);
        }
    }
    (mn, mx)
}

/// 单个网格在 MFP1 负载中的布局信息（不复制顶点数据）。
#[derive(Clone, Debug)]
pub struct MeshLayout {
    /// 名称 UTF-8 字节在 MFP1 负载中的起始偏移（长度前缀之后）。
    pub name_off: u32,
    pub name_len: u32,
    pub vertex_count: u32,
    pub index_count: u32,
    pub bounds: [f32; 6],
    pub has_skin: bool,
}

/// 只扫描 MFP1 头部与各段长度，得到每个网格的名称偏移/顶点索引数/bounds。
/// 供 loader（modelflowpoint）填充 POD 信息，避免重复解码。
pub fn scan_model_layout(payload: &[u8]) -> Result<Vec<MeshLayout>> {
    let mut r = Reader::new(payload);
    let magic = r.take(4)?;
    if magic != MFP_MAGIC {
        return Err(AssetError::Format("MFP1 魔数错误".into()));
    }
    let version = r.u32()?;
    if version != MFP_VERSION && version != MFP_VERSION_V1 {
        return Err(AssetError::Format(format!(
            "MFP1 版本 {version} 不支持（支持 1/2）"
        )));
    }
    let count = r.u32()? as usize;
    let mut out = Vec::with_capacity(count);

    for _ in 0..count {
        let name_len = r.u32()?;
        let name_off = r.pos as u32;
        r.take(name_len as usize)?;
        let mat_len = r.u32()?;
        r.take(mat_len as usize)?;

        let vertex_count = r.u32()?;
        let index_count = r.u32()?;
        let bounds = [
            r.f32()?,
            r.f32()?,
            r.f32()?,
            r.f32()?,
            r.f32()?,
            r.f32()?,
        ];
        let v = vertex_count as usize;
        let i = index_count as usize;

        if version >= 2 {
            // uv_bounds(4×f32) + has_skin + flags
            r.take(16)?;
            let has_skin = r.u32()? != 0;
            let flags = r.u32()?;
            let idx_u16 = flags & MFP_FLAG_INDEX_U16 != 0;
            r.take(v * 13)?;
            r.take(if idx_u16 { i * 2 } else { i * 4 })?;
            if has_skin {
                r.take(v * 12)?;
            }
            out.push(MeshLayout {
                name_off,
                name_len,
                vertex_count,
                index_count,
                bounds,
                has_skin,
            });
            continue;
        }

        let has_skin = r.u32()? != 0;

        // v1：顶点 8 f32、索引 u32、骨骼 4×u16 + 4×f32 = 24B。
        r.take(v * 8 * 4)?;
        r.take(i * 4)?;
        if has_skin {
            r.take(v * (4 * 2 + 4 * 4))?;
        }

        out.push(MeshLayout {
            name_off,
            name_len,
            vertex_count,
            index_count,
            bounds,
            has_skin,
        });
    }
    Ok(out)
}

/// Texture 媒体段：`u32 w, u32 h, u8 format + 像素`。
///
/// format：`0`=RGBA8（4 B/像素），`2`=RGB8（3 B/像素，全不透明时自动启用）。
///
/// 为什么要 RGB8：这批资产的贴图几乎全是不透明漫反射，RGBA8 里那 25% 的
/// alpha 通道永远是 255，等于凭空多存 1/4 的字节。之前 `.bf` 比源大 3 倍，
/// 主要就是这一项 + 顶点 f32。解码侧统一展开回 RGBA8，调用方无感。
pub fn encode_texture(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let opaque = rgba.chunks_exact(4).all(|p| p[3] == 255);
    let mut w = Writer::new();
    w.u32(width);
    w.u32(height);
    if opaque {
        w.u8(2); // RGB8
        let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
        for p in rgba.chunks_exact(4) {
            rgb.extend_from_slice(&p[..3]);
        }
        w.bytes(&rgb);
    } else {
        w.u8(0); // RGBA8
        w.bytes(rgba);
    }
    w.into_bytes()
}

/// 解码 Texture 媒体段，返回 (w,h,format,rgba)。
///
/// `format` 返回的是**磁盘上的**格式（0=RGBA8 / 2=RGB8），`rgba` 永远是 RGBA8 展开结果。
pub fn decode_texture(payload: &[u8]) -> Result<(u32, u32, u8, Vec<u8>)> {
    let mut r = Reader::new(payload);
    let w = r.u32()?;
    let h = r.u32()?;
    let format = r.u8()?;
    let px = (w as usize)
        .checked_mul(h as usize)
        .ok_or_else(|| AssetError::Format("纹理尺寸溢出".into()))?;
    let rgba = match format {
        0 => {
            let expected = px
                .checked_mul(4)
                .ok_or_else(|| AssetError::Format("纹理尺寸溢出".into()))?;
            r.take(expected)?.to_vec()
        }
        2 => {
            let expected = px
                .checked_mul(3)
                .ok_or_else(|| AssetError::Format("纹理尺寸溢出".into()))?;
            let rgb = r.take(expected)?;
            let mut out = Vec::with_capacity(px * 4);
            for p in rgb.chunks_exact(3) {
                out.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
            out
        }
        other => {
            return Err(AssetError::Unsupported(format!(
                "Texture 段格式 {other} 不支持（支持 RGBA8=0 / RGB8=2）"
            )))
        }
    };
    Ok((w, h, format, rgba))
}

// ---------------- 小端读写器 ----------------

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Writer { buf: Vec::new() }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn i8(&mut self, v: i8) {
        self.buf.push(v as u8);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }
    fn string(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.bytes(s.as_bytes());
    }
    fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| AssetError::Format("读取长度溢出".into()))?;
        if end > self.buf.len() {
            return Err(AssetError::Format(format!(
                "MFP1/媒体负载截断：需要 {n}B，剩余 {}B（pos={}）",
                self.remaining(),
                self.pos
            )));
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn i8(&mut self) -> Result<i8> {
        Ok(self.take(1)?[0] as i8)
    }
    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn f32(&mut self) -> Result<f32> {
        let b = self.take(4)?;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn string(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        let b = self.take(len)?;
        String::from_utf8(b.to_vec())
            .map_err(|e| AssetError::Format(format!("字符串不是合法 UTF-8: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_mesh(with_skin: bool) -> CpuMesh {
        let mut m = CpuMesh {
            name: "room/desk".into(),
            material: "wood".into(),
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
            indices: vec![0, 1, 2],
            skins: Vec::new(),
            extra_skin_sets: Vec::new(),
        };
        if with_skin {
            m.skins = vec![
                SkinWeight {
                    joints: [1, 2, 0, 0],
                    weights: [0.5, 0.5, 0.0, 0.0],
                };
                3
            ];
        }
        m
    }

    #[test]
    fn mfp1_roundtrip_plain_and_skin() {
        for skin in [false, true] {
            let meshes = vec![sample_mesh(skin), CpuMesh::default()];
            let payload = encode_models(&meshes);
            let decoded = decode_models(&payload).unwrap();
            assert_eq!(decoded.len(), 2);
            let a = &decoded[0];
            assert_eq!(a.name, "room/desk");
            assert_eq!(a.material, "wood");
            assert_eq!(a.positions.len(), 3);
            assert_eq!(a.indices, vec![0, 1, 2]);
            assert_eq!(a.uvs[1], [1.0, 0.0]);
            if skin {
                assert_eq!(a.skins.len(), 3);
                assert_eq!(a.skins[0].joints, [1, 2, 0, 0]);
                assert!((a.skins[0].weights[0] - 0.5).abs() < 1e-6);
            } else {
                assert!(a.skins.is_empty());
            }
            assert_eq!(decoded[1].name, "");
        }
    }

    #[test]
    fn extra_skin_sets_do_not_break_mfp_and_are_not_persisted() {
        // 多组权重（JOINTS_1/…）是导入期内存数据；MFP1 几何段只写第 0 组，
        // 因此编码不得 panic，解码后 extra 为空、第 0 组原样往返。
        let mut m = sample_mesh(true);
        m.extra_skin_sets.push(SkinWeightSet {
            set_index: 1,
            weights: vec![
                SkinWeight {
                    joints: [9, 8, 0, 0],
                    weights: [0.25, 0.75, 0.0, 0.0],
                };
                3
            ],
        });

        let payload = encode_models(&[m.clone()]);
        let decoded = decode_models(&payload).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].skins.len(), 3);
        assert_eq!(decoded[0].skins[0].joints, [1, 2, 0, 0]);
        assert!(
            decoded[0].extra_skin_sets.is_empty(),
            "MFP1 不持久化额外权重组（当前格式限制）"
        );
        // 编码前的内存对象仍保留完整多组数据。
        assert_eq!(m.extra_skin_sets.len(), 1);
        assert_eq!(m.extra_skin_sets[0].set_index, 1);
        assert_eq!(m.extra_skin_sets[0].weights[0].joints, [9, 8, 0, 0]);
    }

    #[test]
    fn mfp1_truncated_is_format_error() {
        let payload = encode_models(&[sample_mesh(false)]);
        assert!(decode_models(&payload[..payload.len() - 10]).is_err());
        assert!(decode_models(b"XXXX").is_err());
    }

    #[test]
    fn texture_roundtrip() {
        // 全不透明 → RGB8（format=2），解码展开回 RGBA8
        let rgba = vec![1u8, 2, 3, 255, 4, 5, 6, 255];
        let p = encode_texture(2, 1, &rgba);
        let (w, h, fmt, px) = decode_texture(&p).unwrap();
        assert_eq!((w, h, fmt), (2, 1, 2));
        assert_eq!(px, rgba);
        // payload 实测 3 B/像素 + 9 B 头
        assert_eq!(p.len(), 9 + 2 * 3);

        // 含 alpha → RGBA8（format=0），原样往返
        let rgba2 = vec![9u8, 8, 7, 128, 4, 5, 6, 255];
        let p2 = encode_texture(2, 1, &rgba2);
        let (w2, h2, fmt2, px2) = decode_texture(&p2).unwrap();
        assert_eq!((w2, h2, fmt2), (2, 1, 0));
        assert_eq!(px2, rgba2);
    }
}
