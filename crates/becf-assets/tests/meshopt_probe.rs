//! EXT_meshopt_compression / KHR_meshopt_compression 解码测试（2026-12-16）。
//!
//! 覆盖：
//! 1. 合成标准向量：用 vendor 的 meshopt-pure 编码器生成 ATTRIBUTES(NONE)、
//!    INDICES(u16)、TRIANGLES(u16/u32) 压缩流，构造**无回退** GLB 端到端解码；
//! 2. 损坏位流 → 明确的“解码失败”错误（不把压缩字节当顶点读）；
//! 3. 未知 mode / INDICES 带 filter → 明确 Unsupported；
//! 4. 真实 Khronos `MeshoptCubeTest` 样本（KHR_meshopt_compression，35 个三角
//!    图元，覆盖 ATTRIBUTES/INDICES/TRIANGLES 与 EXPONENTIAL/OCTAHEDRAL/
//!    COLOR/QUATERNION filter）：运行时去掉 fallback buffer 与父 buffer 引用，
//!    与保留 fallback 的 GLB 对比顶点/索引。
//!
//! 真实样本来源（GitHub API 下载，2026-12-16）：
//! https://github.com/KhronosGroup/glTF-Sample-Assets/tree/main/Models/MeshoptCubeTest
//! 文件：MeshoptCubeTest.gltf / MeshoptCubeTest.bin / MeshoptCubeTestFallback.bin。
//! 该样本原始 JSON 用 `KHR_meshopt_compression`（EXT 的晋升名，结构一致）。

use serde_json::{json, Value};

fn glb_bytes(json: &str, bin: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let json_bytes = json.as_bytes();
    let json_pad = (4 - json_bytes.len() % 4) % 4;
    let bin_pad = (4 - bin.len() % 4) % 4;
    let total = 12 + 8 + json_bytes.len() + json_pad + 8 + bin.len() + bin_pad;

    out.extend_from_slice(&0x4654_6C67u32.to_le_bytes());
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());

    out.extend_from_slice(&((json_bytes.len() + json_pad) as u32).to_le_bytes());
    out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
    out.extend_from_slice(json_bytes);
    out.extend(std::iter::repeat(b' ').take(json_pad));

    if !bin.is_empty() {
        out.extend_from_slice(&((bin.len() + bin_pad) as u32).to_le_bytes());
        out.extend_from_slice(&0x004E_4942u32.to_le_bytes());
        out.extend_from_slice(bin);
        out.extend(std::iter::repeat(0u8).take(bin_pad));
    }
    out
}

/// 简单 BIN 拼装器：追加字节并记录 (offset, length)。
struct BinBuilder {
    data: Vec<u8>,
}

impl BinBuilder {
    fn new() -> Self {
        Self { data: Vec::new() }
    }
    fn push(&mut self, bytes: &[u8]) -> (usize, usize) {
        let off = self.data.len();
        self.data.extend_from_slice(bytes);
        (off, bytes.len())
    }
    fn into_vec(self) -> Vec<u8> {
        self.data
    }
}

fn f32_bytes(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// 把索引缓冲按三角形规范化：每个三角形循环旋转到最小顶点打头（保持绕序），
/// 再整体排序。meshopt TRIANGLES codec 会按匹配边循环旋转三角形顶点
/// （上游 `rotations[]` 设计，几何/绕序不变），因此不能逐字节比较顺序；
/// INDICES(sequence) codec 保序，规范化比较同样适用。
fn normalize_triangles(indices: &[u32]) -> Vec<[u32; 3]> {
    let mut tris: Vec<[u32; 3]> = indices
        .chunks_exact(3)
        .map(|t| {
            let mut tri = [t[0], t[1], t[2]];
            let min_pos = (0..3).min_by_key(|&i| tri[i]).unwrap();
            tri.rotate_left(min_pos);
            tri
        })
        .collect();
    tris.sort();
    tris
}

/// 用 meshopt-pure 编码顶点流（ATTRIBUTES）。
fn encode_vertices(raw: &[u8], count: usize, stride: usize) -> Vec<u8> {
    let bound = meshoptimizer::encode_vertex_buffer_bound(count, stride).unwrap();
    let mut enc = vec![0u8; bound];
    let n = meshoptimizer::encode_vertex_buffer(
        &mut enc,
        bound,
        raw,
        count,
        stride,
    )
    .unwrap();
    assert!(n > 0, "顶点编码返回 0（缓冲不足？）");
    enc.truncate(n);
    enc
}

/// 用 meshopt-pure 编码索引流。
/// `triangles=true`（glTF TRIANGLES 模式）走 triangle-list codec
/// （`encode_index_buffer`，头 0xe0）；`false`（INDICES 模式）走任意拓扑
/// sequence codec（`encode_index_sequence`，头 0xd0）。
fn encode_indices_u16(indices: &[u16], triangles: bool) -> Vec<u8> {
    let count = indices.len();
    let bound = if triangles {
        meshoptimizer::encode_index_buffer_bound(count, count).unwrap()
    } else {
        meshoptimizer::encode_index_sequence_bound(count, count)
    };
    let mut enc = vec![0u8; bound];
    let n = if triangles {
        meshoptimizer::encode_index_buffer(&mut enc, bound, indices, count).unwrap()
    } else {
        meshoptimizer::encode_index_sequence(&mut enc, bound, indices, count).unwrap()
    };
    assert!(n > 0, "索引编码返回 0（缓冲不足？）");
    enc.truncate(n);
    enc
}

fn encode_indices_u32(indices: &[u32], triangles: bool) -> Vec<u8> {
    let count = indices.len();
    let bound = if triangles {
        meshoptimizer::encode_index_buffer_bound(count, count).unwrap()
    } else {
        meshoptimizer::encode_index_sequence_bound(count, count)
    };
    let mut enc = vec![0u8; bound];
    let n = if triangles {
        meshoptimizer::encode_index_buffer(&mut enc, bound, indices, count).unwrap()
    } else {
        meshoptimizer::encode_index_sequence(&mut enc, bound, indices, count).unwrap()
    };
    assert!(n > 0, "索引编码返回 0（缓冲不足？）");
    enc.truncate(n);
    enc
}

/// 构造一个最小 GLB：POSITION 走 meshopt ATTRIBUTES（无回退），
/// 可选索引走 meshopt INDICES/TRIANGLES（无回退）。
///
/// `pos_raw` 为未压缩顶点字节；`idx` 为 (索引值, 元素宽度 2/4, 是否 triangle codec)。
fn meshopt_triangle_glb(
    pos_raw: &[u8],
    idx: Option<(Vec<u32>, usize, bool)>,
) -> Vec<u8> {
    const VSTRIDE: usize = 12;
    let vcount = pos_raw.len() / VSTRIDE;
    let pos_enc = encode_vertices(pos_raw, vcount, VSTRIDE);

    let mut bin = BinBuilder::new();
    let (p_off, p_enc_len) = bin.push(&pos_enc);

    let mut buffer_views = vec![json!({
        // 无 buffer 字段 = 无未压缩回退；byteLength 为解压后长度。
        "byteLength": pos_raw.len(),
        "byteStride": VSTRIDE,
        "extensions": {
            "EXT_meshopt_compression": {
                "buffer": 0,
                "byteOffset": p_off,
                "byteLength": p_enc_len,
                "byteStride": VSTRIDE,
                "count": vcount,
                "mode": "ATTRIBUTES",
                "filter": "NONE"
            }
        }
    })];
    let mut accessors = vec![json!({
        "bufferView": 0,
        "componentType": 5126,
        "count": vcount,
        "type": "VEC3"
    })];

    let mut prim = json!({
        "attributes": {"POSITION": 0},
        "mode": 4
    });

    if let Some((indices, width, triangles)) = idx {
        let (idx_enc, idx_ct, idx_stride) = if width == 2 {
            let u16s: Vec<u16> = indices.iter().map(|&v| v as u16).collect();
            (encode_indices_u16(&u16s, triangles), 5123u32, 2usize)
        } else {
            (encode_indices_u32(&indices, triangles), 5125u32, 4usize)
        };
        let (i_off, i_enc_len) = bin.push(&idx_enc);
        let bv_idx = buffer_views.len();
        buffer_views.push(json!({
            "byteLength": indices.len() * width,
            "extensions": {
                "EXT_meshopt_compression": {
                    "buffer": 0,
                    "byteOffset": i_off,
                    "byteLength": i_enc_len,
                    "byteStride": idx_stride,
                    "count": indices.len(),
                    "mode": if triangles { "TRIANGLES" } else { "INDICES" },
                    "filter": "NONE"
                }
            }
        }));
        let acc_idx = accessors.len();
        accessors.push(json!({
            "bufferView": bv_idx,
            "componentType": idx_ct,
            "count": indices.len(),
            "type": "SCALAR"
        }));
        prim["indices"] = json!(acc_idx);
    }

    let json = json!({
        "asset": {"version": "2.0"},
        "extensionsUsed": ["EXT_meshopt_compression"],
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [prim]}],
        "accessors": accessors,
        "bufferViews": buffer_views,
        "buffers": [{"byteLength": bin.data.len()}]
    });

    glb_bytes(&serde_json::to_string(&json).unwrap(), &bin.into_vec())
}

#[test]
fn synthetic_attributes_decodes_vertices_without_fallback() {
    let positions = [
        0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0,
    ];
    let glb = meshopt_triangle_glb(&f32_bytes(&positions), None);

    let import = becf_assets::load_glb_full(&glb).expect("ATTRIBUTES 压缩流应解码成功");
    assert_eq!(import.meshes.len(), 1);
    let m = &import.meshes[0];
    assert_eq!(m.positions.len(), 3);
    for (got, want) in m.positions.iter().zip(positions.chunks_exact(3)) {
        for c in 0..3 {
            assert!((got[c] - want[c]).abs() < 1e-6, "顶点坐标不符: {got:?}");
        }
    }
    // 无 indices 时按顶点顺序生成。
    assert_eq!(m.indices, vec![0, 1, 2]);
}

#[test]
fn synthetic_indices_and_triangles_decode_u16_and_u32() {
    // 两个三角形（共享顶点），覆盖 INDICES 与 TRIANGLES 两种 codec、u16/u32。
    let positions = [
        0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0,
    ];
    let idx = vec![0u32, 1, 2, 1, 3, 2];

    for (triangles, width) in [(false, 2usize), (true, 2), (false, 4), (true, 4)] {
        let glb = meshopt_triangle_glb(
            &f32_bytes(&positions),
            Some((idx.clone(), width, triangles)),
        );
        let import = becf_assets::load_glb_full(&glb)
            .unwrap_or_else(|e| panic!("mode={} width={width} 解码失败: {e}",
                if triangles { "TRIANGLES" } else { "INDICES" }));
        let m = &import.meshes[0];
        assert_eq!(m.positions.len(), 4);
        assert_eq!(m.triangle_count(), 2);
        if triangles {
            // TRIANGLES codec 允许三角形内循环旋转（绕序/几何不变）。
            assert_eq!(
                normalize_triangles(&m.indices),
                normalize_triangles(&idx),
                "TRIANGLES width={width} 三角形集合不符"
            );
        } else {
            // INDICES(sequence) codec 保序。
            assert_eq!(m.indices, idx, "INDICES width={width} 索引顺序不符");
        }
    }
}

#[test]
fn corrupt_meshopt_bitstream_fails_with_decode_error() {
    // 36B 全零不是合法 vertex 位流（首字节头校验失败），必须明确报错而非读成乱码。
    let json = json!({
        "asset": {"version": "2.0"},
        "extensionsUsed": ["EXT_meshopt_compression"],
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [{
            "attributes": {"POSITION": 0}, "mode": 4
        }]}],
        "accessors": [{
            "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"
        }],
        "bufferViews": [{
            "byteLength": 36,
            "byteStride": 12,
            "extensions": {"EXT_meshopt_compression": {
                "buffer": 0, "byteOffset": 0, "byteLength": 36,
                "byteStride": 12, "count": 3, "mode": "ATTRIBUTES", "filter": "NONE"
            }}
        }],
        "buffers": [{"byteLength": 36}]
    });
    let glb = glb_bytes(&json.to_string(), &[0u8; 36]);
    let err = becf_assets::load_glb_full(&glb).expect_err("损坏位流必须报错");
    let msg = err.to_string();
    assert!(
        msg.contains("EXT_meshopt_compression") && msg.contains("解码失败"),
        "错误应点名扩展与解码失败，实际：{msg}"
    );
}

#[test]
fn unsupported_mode_and_filter_are_rejected() {
    let base = |mode: &str, filter: &str| {
        json!({
            "asset": {"version": "2.0"},
            "extensionsUsed": ["EXT_meshopt_compression"],
            "scene": 0,
            "scenes": [{"nodes": [0]}],
            "nodes": [{"mesh": 0}],
            "meshes": [{"primitives": [{
                "attributes": {"POSITION": 0}, "mode": 4
            }]}],
            "accessors": [{
                "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"
            }],
            "bufferViews": [{
                "byteLength": 36,
                "byteStride": 12,
                "extensions": {"EXT_meshopt_compression": {
                    "buffer": 0, "byteOffset": 0, "byteLength": 36,
                    "byteStride": 12, "count": 3, "mode": mode, "filter": filter
                }}
            }],
            "buffers": [{"byteLength": 36}]
        })
    };

    // 未知 mode。
    let glb = glb_bytes(&base("LINES", "NONE").to_string(), &[0u8; 36]);
    let err = becf_assets::load_glb_full(&glb).expect_err("未知 mode 必须报错");
    assert!(
        err.to_string().contains("不支持的 mode"),
        "实际：{err}"
    );

    // INDICES 不允许 filter。
    let glb = glb_bytes(&base("INDICES", "OCTAHEDRAL").to_string(), &[0u8; 36]);
    let err = becf_assets::load_glb_full(&glb).expect_err("INDICES+filter 必须报错");
    assert!(
        err.to_string().contains("不支持 filter"),
        "实际：{err}"
    );
}

// ---------------------------------------------------------------------------
// 真实 Khronos MeshoptCubeTest 样本（KHR_meshopt_compression）。
// ---------------------------------------------------------------------------

const CUBE_GLTF: &str = include_str!("data/meshopt_cube.gltf");
const CUBE_BIN: &[u8] = include_bytes!("data/meshopt_cube.bin");
const CUBE_FALLBACK_BIN: &[u8] = include_bytes!("data/meshopt_cube_fallback.bin");

/// 把样本 JSON 转成自包含 GLB：
/// - `use_fallback=true`：buffer0 用主 BIN，buffer1 用 data URI 内嵌回退 bin，
///   压缩 bv 保留 `buffer=1`（走回退路径）；
/// - `use_fallback=false`：删除 buffer1，并去掉所有 meshopt bv 的 `buffer`
///   字段（无回退，强制走解压路径）。
fn cube_glb(use_fallback: bool) -> Vec<u8> {
    let mut doc: Value = serde_json::from_str(CUBE_GLTF).expect("样本 JSON 合法");

    // buffer0 去掉外部 uri，改用 GLB BIN chunk。
    if let Some(b0) = doc["buffers"][0].as_object_mut() {
        b0.remove("uri");
    }

    if use_fallback {
        let b64 = base64_encode(CUBE_FALLBACK_BIN);
        doc["buffers"][1]["uri"] =
            json!(format!("data:application/octet-stream;base64,{b64}"));
    } else {
        // 删除回退 buffer；所有 meshopt bv 去掉 buffer 引用。
        if let Some(buffers) = doc["buffers"].as_array_mut() {
            buffers.remove(1);
        }
        if let Some(views) = doc["bufferViews"].as_array_mut() {
            for bv in views.iter_mut() {
                let is_meshopt = bv
                    .get("extensions")
                    .and_then(|e| {
                        e.get("KHR_meshopt_compression")
                            .or_else(|| e.get("EXT_meshopt_compression"))
                    })
                    .is_some();
                if is_meshopt {
                    if let Some(obj) = bv.as_object_mut() {
                        obj.remove("buffer");
                    }
                }
            }
        }
    }

    glb_bytes(&doc.to_string(), CUBE_BIN)
}

fn base64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[test]
fn real_meshopt_cube_decodes_matches_fallback() {
    let fallback = becf_assets::load_glb_full(&cube_glb(true))
        .expect("带回退的真实样本应解析成功");
    let decoded = becf_assets::load_glb_full(&cube_glb(false))
        .expect("无回退的真实样本必须经 meshopt 解码成功");

    assert_eq!(
        decoded.meshes.len(),
        fallback.meshes.len(),
        "网格数量应与回退路径一致"
    );
    assert!(decoded.meshes.len() >= 30, "样本应有 35 个图元/网格");

    let mut max_pos_diff = 0.0f32;
    for (i, (a, b)) in decoded.meshes.iter().zip(fallback.meshes.iter()).enumerate() {
        assert_eq!(a.positions.len(), b.positions.len(), "mesh {i} 顶点数不一致");
        assert_eq!(a.indices.len(), b.indices.len(), "mesh {i} 索引数不一致");
        assert!(
            a.indices.iter().all(|&idx| (idx as usize) < a.positions.len()),
            "mesh {i} 存在越界索引"
        );
        // TRIANGLES codec 会在三角形内循环旋转顶点（绕序/几何不变），
        // 因此按规范化三角形集合比较；INDICES 流同样适用。
        assert_eq!(
            normalize_triangles(&a.indices),
            normalize_triangles(&b.indices),
            "mesh {i} 三角形集合与回退不一致"
        );
        for (p, q) in a.positions.iter().zip(b.positions.iter()) {
            for c in 0..3 {
                max_pos_diff = max_pos_diff.max((p[c] - q[c]).abs());
            }
        }
    }
    eprintln!("[meshopt-real] meshes={} max_pos_diff={max_pos_diff:.3e}", decoded.meshes.len());
    // EXPONENTIAL 规范要求精确解码；其余量化/filter 允许极小误差。
    assert!(
        max_pos_diff < 1e-3,
        "解压顶点与回退差异过大：{max_pos_diff}"
    );

    // 统计数字应反映解码后的几何。
    assert!(decoded.stats.vertex_count > 0);
    assert!(decoded.stats.triangle_count > 0);
}
