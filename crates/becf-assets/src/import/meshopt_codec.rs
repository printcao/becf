//! `EXT_meshopt_compression` / `KHR_meshopt_compression` 解码（纯 Rust）。
//!
//! 本模块只负责两件事：
//! 1. 解析 bufferView 上的扩展 JSON（`buffer`/`byteOffset`/`byteLength`/
//!    `byteStride`/`count`/`mode`/`filter`）并做规范约束校验；
//! 2. 把压缩位流解成未压缩字节（`ATTRIBUTES`/`INDICES`/`TRIANGLES` 三种 mode，
//!    以及 `NONE`/`OCTAHEDRAL`/`QUATERNION`/`EXPONENTIAL`/`COLOR` 五种 filter）。
//!
//! 有未压缩回退（bufferView 自身带 `buffer`）时，调用方必须直接按回退数据读取，
//! **不进入**本模块（符合扩展的 fallback 语义）。
//!
//! 解码器来自本地 vendor 的 `meshopt-pure` 1.3.0（meshoptimizer v1.3 的纯 Rust
//! 移植，MIT、零依赖、无 build.rs）：
//! `crates/becf-assets/vendor/meshopt-pure`。
//!
//! 规范：
//! <https://github.com/KhronosGroup/glTF/blob/main/extensions/2.0/Khronos/KHR_meshopt_compression/README.md>
//! （`EXT_meshopt_compression` 是早期名，`KHR_meshopt_compression` 是晋升名，
//! 字段与解码语义一致；本模块两个名字都接受。）

use crate::{AssetError, Result};
use serde_json::Value;

/// 扩展早期名（EXT）。
pub const EXT_NAME: &str = "EXT_meshopt_compression";
/// 扩展晋升名（KHR）。
pub const KHR_NAME: &str = "KHR_meshopt_compression";

/// 压缩模式（规范 mode）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeshoptMode {
    /// 顶点属性流：vertex codec，解压后按 `byteStride` 步进。
    Attributes,
    /// 索引流（不假设拓扑）：index codec。
    Indices,
    /// 三角索引流：triangle/sequence codec（`count` 必须是 3 的倍数）。
    Triangles,
}

/// 顶点属性后处理 filter（规范 filter）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeshoptFilter {
    None,
    /// 八面体法线/切线（输入 4×i8 或 4×i16，stride=4/8）。
    Octahedral,
    /// 四元数（输入 4×i16，stride=8）。
    Quaternion,
    /// 指数浮点（stride 为 4 的倍数，按 u32 位模式解码成 f32）。
    Exponential,
    /// YCoCg 颜色（输入 4×u8 或 4×u16，stride=4/8）。
    Color,
}

/// 解析后的扩展参数（已通过规范约束校验）。
#[derive(Clone, Copy, Debug)]
pub struct MeshoptParams {
    /// 压缩数据所在 buffer（扩展自带，与回退 buffer 不同）。
    pub buffer: usize,
    pub byte_offset: usize,
    pub byte_length: usize,
    /// 解压后每个元素的字节数（ATTRIBUTES=顶点步长；INDICES/TRIANGLES=2/4）。
    pub byte_stride: usize,
    /// 元素数（顶点数或索引数）。
    pub count: usize,
    pub mode: MeshoptMode,
    pub filter: MeshoptFilter,
}

/// 取 bufferView 上的 meshopt 扩展对象；没有则返回 `None`。
///
/// 返回 `(实际使用的扩展名, 扩展 JSON)`，错误信息据此点名 EXT/KHR。
pub fn extension_value(bv: &Value) -> Option<(&'static str, &Value)> {
    let ext = bv.get("extensions")?;
    if let Some(v) = ext.get(EXT_NAME) {
        return Some((EXT_NAME, v));
    }
    ext.get(KHR_NAME).map(|v| (KHR_NAME, v))
}

fn required_u64(
    ext_name: &str,
    ext: &Value,
    field: &str,
    bv_idx: usize,
) -> Result<u64> {
    let Some(value) = ext.get(field) else {
        return Err(AssetError::Format(format!(
            "bufferView {bv_idx} {ext_name}: 缺少必填字段 {field}"
        )));
    };
    value.as_u64().ok_or_else(|| {
        AssetError::Format(format!(
            "bufferView {bv_idx} {ext_name}: 字段 {field} 必须是非负整数"
        ))
    })
}

fn optional_u64(
    ext_name: &str,
    ext: &Value,
    field: &str,
    bv_idx: usize,
) -> Result<u64> {
    match ext.get(field) {
        None => Ok(0),
        Some(v) => v.as_u64().ok_or_else(|| {
            AssetError::Format(format!(
                "bufferView {bv_idx} {ext_name}: 字段 {field} 必须是非负整数"
            ))
        }),
    }
}

/// 解析并校验扩展 JSON。调用方需保证该 bufferView **没有**未压缩回退
/// （`bufferView.buffer` 缺省）；有回退时不应调用。
pub fn parse_params(
    ext_name: &str,
    ext: &Value,
    bv_idx: usize,
) -> Result<MeshoptParams> {
    let buffer = required_u64(ext_name, ext, "buffer", bv_idx)? as usize;
    let byte_offset = optional_u64(ext_name, ext, "byteOffset", bv_idx)? as usize;
    let byte_length = required_u64(ext_name, ext, "byteLength", bv_idx)? as usize;
    let byte_stride = required_u64(ext_name, ext, "byteStride", bv_idx)? as usize;
    let count = required_u64(ext_name, ext, "count", bv_idx)? as usize;

    let mode_str = ext
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AssetError::Format(format!(
                "bufferView {bv_idx} {ext_name}: 缺少必填字段 mode"
            ))
        })?;
    let mode = match mode_str {
        "ATTRIBUTES" => MeshoptMode::Attributes,
        "INDICES" => MeshoptMode::Indices,
        "TRIANGLES" => MeshoptMode::Triangles,
        other => {
            return Err(AssetError::Unsupported(format!(
                "bufferView {bv_idx} {ext_name}: 不支持的 mode={other}（仅 ATTRIBUTES/INDICES/TRIANGLES）"
            )));
        }
    };

    let filter_str = ext
        .get("filter")
        .and_then(Value::as_str)
        .unwrap_or("NONE");
    let filter = match filter_str {
        "NONE" => MeshoptFilter::None,
        "OCTAHEDRAL" => MeshoptFilter::Octahedral,
        "QUATERNION" => MeshoptFilter::Quaternion,
        "EXPONENTIAL" => MeshoptFilter::Exponential,
        "COLOR" => MeshoptFilter::Color,
        other => {
            return Err(AssetError::Unsupported(format!(
                "bufferView {bv_idx} {ext_name}: 不支持的 filter={other}（仅 NONE/OCTAHEDRAL/QUATERNION/EXPONENTIAL/COLOR）"
            )));
        }
    };

    // 规范约束（KHR_meshopt_compression §Properties / §Compression modes）。
    match mode {
        MeshoptMode::Attributes => {
            if !(4..=256).contains(&byte_stride) || byte_stride % 4 != 0 {
                return Err(AssetError::Format(format!(
                    "bufferView {bv_idx} {ext_name}: ATTRIBUTES 的 byteStride={byte_stride} 必须是 4..=256 且为 4 的倍数"
                )));
            }
            match filter {
                MeshoptFilter::None => {}
                MeshoptFilter::Octahedral | MeshoptFilter::Color => {
                    if byte_stride != 4 && byte_stride != 8 {
                        return Err(AssetError::Format(format!(
                            "bufferView {bv_idx} {ext_name}: filter={filter_str} 要求 byteStride=4 或 8，实际 {byte_stride}"
                        )));
                    }
                }
                MeshoptFilter::Quaternion => {
                    if byte_stride != 8 {
                        return Err(AssetError::Format(format!(
                            "bufferView {bv_idx} {ext_name}: filter=QUATERNION 要求 byteStride=8，实际 {byte_stride}"
                        )));
                    }
                }
                MeshoptFilter::Exponential => {
                    // 已由“4 的倍数”覆盖。
                }
            }
        }
        MeshoptMode::Indices | MeshoptMode::Triangles => {
            // 索引模式不允许 filter（先于 stride 校验，给出更直接的语义错误）。
            if filter != MeshoptFilter::None {
                return Err(AssetError::Unsupported(format!(
                    "bufferView {bv_idx} {ext_name}: {mode_str} 模式不支持 filter={filter_str}（仅 NONE）"
                )));
            }
            if byte_stride != 2 && byte_stride != 4 {
                return Err(AssetError::Format(format!(
                    "bufferView {bv_idx} {ext_name}: {mode_str} 的 byteStride 必须是 2 或 4（索引元素宽度），实际 {byte_stride}"
                )));
            }
            if mode == MeshoptMode::Triangles && count % 3 != 0 {
                return Err(AssetError::Format(format!(
                    "bufferView {bv_idx} {ext_name}: TRIANGLES 的 count={count} 必须是 3 的倍数"
                )));
            }
        }
    }

    Ok(MeshoptParams {
        buffer,
        byte_offset,
        byte_length,
        byte_stride,
        count,
        mode,
        filter,
    })
}

/// 把压缩位流 `src` 解码成未压缩字节（长度 `count * byte_stride`）。
///
/// `src` 应为扩展 `buffer` 中 `[byteOffset, byteOffset+byteLength)` 的切片；
/// 本函数只读取前 `byte_length` 字节。解码失败（位流损坏/截断/参数非法）
/// 返回带 bufferView 下标与解码器原文的 [`AssetError::Unsupported`]。
pub fn decode(
    params: &MeshoptParams,
    src: &[u8],
    bv_idx: usize,
    ext_name: &str,
) -> Result<Vec<u8>> {
    let out_len = params
        .count
        .checked_mul(params.byte_stride)
        .ok_or_else(|| {
            AssetError::Format(format!(
                "bufferView {bv_idx} {ext_name}: count*byteStride 溢出"
            ))
        })?;
    if src.len() < params.byte_length {
        return Err(AssetError::Format(format!(
            "bufferView {bv_idx} {ext_name}: 压缩数据长度不足（声明 {}B，可用 {}B）",
            params.byte_length,
            src.len()
        )));
    }
    let compressed = &src[..params.byte_length];
    let mut out = vec![0u8; out_len];

    let map_err = |e: meshoptimizer::Error| {
        AssetError::Unsupported(format!(
            "bufferView {bv_idx} {ext_name} 解码失败（mode={:?}, filter={:?}, count={}, byteStride={}）: {e}",
            params.mode, params.filter, params.count, params.byte_stride
        ))
    };

    match params.mode {
        MeshoptMode::Attributes => {
            meshoptimizer::decode_vertex_buffer(
                &mut out,
                params.count,
                params.byte_stride,
                compressed,
                compressed.len(),
            )
            .map_err(map_err)?;

            // filter 在属性解码之后、按整个解压 bufferView 原地应用。
            // 规范：使用 filter 时 byteStride 即单个属性的步长（禁止交错）。
            match params.filter {
                MeshoptFilter::None => {}
                MeshoptFilter::Octahedral => {
                    meshoptimizer::decode_filter_oct(
                        &mut out,
                        params.count,
                        params.byte_stride,
                    )
                    .map_err(map_err)?;
                }
                MeshoptFilter::Quaternion => {
                    meshoptimizer::decode_filter_quat(
                        &mut out,
                        params.count,
                        params.byte_stride,
                    )
                    .map_err(map_err)?;
                }
                MeshoptFilter::Exponential => {
                    meshoptimizer::decode_filter_exp(
                        &mut out,
                        params.count,
                        params.byte_stride,
                    )
                    .map_err(map_err)?;
                }
                MeshoptFilter::Color => {
                    meshoptimizer::decode_filter_color(
                        &mut out,
                        params.count,
                        params.byte_stride,
                    )
                    .map_err(map_err)?;
                }
            }
        }
        MeshoptMode::Indices | MeshoptMode::Triangles => {
            // 索引解码器输出 u16/u32 原生整数，再按小端写回字节缓冲，
            // 后续 accessor 读取逻辑无需感知解码过程。
            if params.byte_stride == 2 {
                let mut indices = vec![0u16; params.count];
                // 规范：TRIANGLES（mode 1，三角列表拓扑）走 triangle/index-buffer
                // 解码器（头 0xe0）；INDICES（mode 2，任意拓扑/序列）走 index-sequence
                // 解码器（头 0xd0）。
                let result = match params.mode {
                    MeshoptMode::Triangles => meshoptimizer::decode_index_buffer(
                        &mut indices,
                        params.count,
                        compressed,
                        compressed.len(),
                    ),
                    MeshoptMode::Indices => meshoptimizer::decode_index_sequence(
                        &mut indices,
                        params.count,
                        compressed,
                        compressed.len(),
                    ),
                    MeshoptMode::Attributes => unreachable!(),
                };
                result.map_err(map_err)?;
                for (dst, v) in out.chunks_exact_mut(2).zip(indices.iter()) {
                    dst.copy_from_slice(&v.to_le_bytes());
                }
            } else {
                let mut indices = vec![0u32; params.count];
                let result = match params.mode {
                    MeshoptMode::Triangles => meshoptimizer::decode_index_buffer(
                        &mut indices,
                        params.count,
                        compressed,
                        compressed.len(),
                    ),
                    MeshoptMode::Indices => meshoptimizer::decode_index_sequence(
                        &mut indices,
                        params.count,
                        compressed,
                        compressed.len(),
                    ),
                    MeshoptMode::Attributes => unreachable!(),
                };
                result.map_err(map_err)?;
                for (dst, v) in out.chunks_exact_mut(4).zip(indices.iter()) {
                    dst.copy_from_slice(&v.to_le_bytes());
                }
            }
        }
    }

    Ok(out)
}
