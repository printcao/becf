//! TGA → RGBA8（纯 Rust，无外部依赖）。
//!
//! TGA 没有可靠魔数（尾部 `TRUEVISION-XFILE` 是可选的），所以**只按扩展名分发**，
//! 由 [`super::load_texture_file`] 统一裁决。覆盖 2D 贴图里真实出现的子集：
//!
//! * `image_type` 2（未压缩真彩 24/32 位）、10（RLE 真彩 24/32 位）；
//! * `image_type` 3（未压缩灰度 8 位）、11（RLE 灰度 8 位）；
//! * 可选调色板 1（未压缩 8 位索引）、9（RLE 8 位索引）；
//! * 上下翻转由 `descriptor` bit5 决定（bit5=1 表示自上而下）。
//!
//! 明确不支持：16 位真彩、15 位、交错（interleave≠0）——这些在 2D 素材里罕见，
//! 报错比静默出错图好。

use super::Texture;
use crate::{AssetError, Result};

/// TGA `image_type` 的人类可读名（错误信息用）。
fn type_name(t: u8) -> &'static str {
    match t {
        0 => "无图像数据",
        1 => "调色板(未压缩)",
        2 => "真彩(未压缩)",
        3 => "灰度(未压缩)",
        9 => "调色板(RLE)",
        10 => "真彩(RLE)",
        11 => "灰度(RLE)",
        32 | 33 => "压缩/混合(旧格式)",
        _ => "未知",
    }
}

/// 解码 TGA 为 RGBA8。
pub fn decode_tga(bytes: &[u8], name: impl Into<String>) -> Result<Texture> {
    let name = name.into();
    if bytes.len() < 18 {
        return Err(AssetError::Format(format!(
            "TGA 头部截断（{} 字节 < 18，{name}）",
            bytes.len()
        )));
    }
    let id_len = bytes[0] as usize;
    let cmap_type = bytes[1];
    let image_type = bytes[2];
    let cmap_first = u16::from_le_bytes([bytes[3], bytes[4]]) as usize;
    let cmap_len = u16::from_le_bytes([bytes[5], bytes[6]]) as usize;
    let cmap_depth = bytes[7];
    let width = u16::from_le_bytes([bytes[12], bytes[13]]) as usize;
    let height = u16::from_le_bytes([bytes[14], bytes[15]]) as usize;
    let bpp = bytes[16];
    let descriptor = bytes[17];
    let top_down = descriptor & 0x20 != 0;
    let interleave = (descriptor >> 6) & 0x03;

    if width == 0 || height == 0 {
        return Err(AssetError::Format(format!(
            "TGA 宽高为 0（{width}x{height}，{name}）"
        )));
    }
    if interleave != 0 {
        return Err(AssetError::Unsupported(format!(
            "TGA 交错存储（interleave={interleave}）不支持（{name}）"
        )));
    }

    let rle = matches!(image_type, 9 | 10 | 11);
    let kind = match image_type {
        1 | 9 => Kind::Palette,
        2 | 10 => Kind::TrueColor,
        3 | 11 => Kind::Gray,
        other => {
            return Err(AssetError::Unsupported(format!(
                "TGA image_type={other}（{}）不支持（{name}）",
                type_name(other)
            )))
        }
    };
    if cmap_type != 0 && !matches!(kind, Kind::Palette) {
        return Err(AssetError::Unsupported(format!(
            "TGA 带调色板但 image_type={image_type}（调色板对真彩/灰度无意义，{name}）"
        )));
    }

    // 跳过图像 ID → 调色板 → 图像数据。
    let mut off = 18 + id_len;
    let mut palette: Vec<[u8; 4]> = Vec::new();
    if matches!(kind, Kind::Palette) {
        if cmap_depth != 24 && cmap_depth != 32 {
            return Err(AssetError::Unsupported(format!(
                "TGA 调色板位深 {cmap_depth} 不支持（支持 24/32，{name}）"
            )));
        }
        let entry = (cmap_depth / 8) as usize;
        let need = cmap_len
            .checked_mul(entry)
            .ok_or_else(|| AssetError::Format(format!("TGA 调色板长度溢出（{name}）")))?;
        if off + need > bytes.len() {
            return Err(AssetError::Format(format!(
                "TGA 调色板截断（{name}）"
            )));
        }
        let mut pal = vec![[0u8; 4]; cmap_first + cmap_len];
        for i in 0..cmap_len {
            let o = off + i * entry;
            let idx = cmap_first + i;
            pal[idx] = if entry == 3 {
                [bytes[o + 2], bytes[o + 1], bytes[o], 255]
            } else {
                [bytes[o + 2], bytes[o + 1], bytes[o], bytes[o + 3]]
            };
        }
        palette = pal;
        off += need;
    }

    // 每像素原始字节数（真彩/灰度）；调色板图像看索引位深。
    let px_bytes = match kind {
        Kind::Palette => {
            if bpp != 8 {
                return Err(AssetError::Unsupported(format!(
                    "TGA 调色板图像索引位深 {bpp} 不支持（支持 8，{name}）"
                )));
            }
            1
        }
        Kind::TrueColor => match bpp {
            24 => 3,
            32 => 4,
            16 | 15 => {
                return Err(AssetError::Unsupported(format!(
                    "TGA {bpp} 位真彩不支持（支持 24/32，{name}）"
                )))
            }
            other => {
                return Err(AssetError::Unsupported(format!(
                    "TGA 真彩位深 {other} 不合法（{name}）"
                )))
            }
        },
        Kind::Gray => {
            if bpp != 8 {
                return Err(AssetError::Unsupported(format!(
                    "TGA 灰度位深 {bpp} 不支持（支持 8，{name}）"
                )));
            }
            1
        }
    };

    let px_count = width
        .checked_mul(height)
        .ok_or_else(|| AssetError::Format(format!("TGA 尺寸溢出（{name}）")))?;

    // 先按文件顺序解出像素（顺序 = 自下而上或自上而下，后面再翻）。
    let mut raw_px: Vec<[u8; 4]> = Vec::with_capacity(px_count);
    if rle {
        let mut i = 0usize;
        while raw_px.len() < px_count {
            let hdr = *bytes.get(off + i).ok_or_else(|| {
                AssetError::Format(format!("TGA RLE 数据截断（{name}）"))
            })?;
            i += 1;
            let count = (hdr & 0x7F) as usize + 1;
            if hdr & 0x80 != 0 {
                // 重复包：一个像素重复 count 次。
                let px = read_px(bytes, off + i, px_bytes, &palette, kind, &name)?;
                i += px_bytes;
                for _ in 0..count {
                    if raw_px.len() >= px_count {
                        break;
                    }
                    raw_px.push(px);
                }
            } else {
                // 原始包：count 个不同像素。
                for _ in 0..count {
                    if raw_px.len() >= px_count {
                        break;
                    }
                    let px = read_px(bytes, off + i, px_bytes, &palette, kind, &name)?;
                    i += px_bytes;
                    raw_px.push(px);
                }
            }
        }
    } else {
        let need = px_count
            .checked_mul(px_bytes)
            .ok_or_else(|| AssetError::Format(format!("TGA 数据长度溢出（{name}）")))?;
        if off + need > bytes.len() {
            return Err(AssetError::Format(format!(
                "TGA 像素数据截断（{name}）：需要 {need} 字节，实际 {}",
                bytes.len().saturating_sub(off)
            )));
        }
        for p in 0..px_count {
            raw_px.push(read_px(bytes, off + p * px_bytes, px_bytes, &palette, kind, &name)?);
        }
    }

    // 行序归一：TGA 默认自下而上（bit5=0）。
    let mut rgba = vec![0u8; px_count * 4];
    for row in 0..height {
        let src = if top_down { row } else { height - 1 - row };
        for col in 0..width {
            let s = raw_px[src * width + col];
            let d = (row * width + col) * 4;
            rgba[d..d + 4].copy_from_slice(&s);
        }
    }

    // 24 位真彩没有 alpha 通道：descriptor 低 4 位若为 0，alpha 一律不透明。
    Ok(Texture::new(name, width as u32, height as u32, rgba))
}

#[derive(Clone, Copy)]
enum Kind {
    Palette,
    TrueColor,
    Gray,
}

fn read_px(
    bytes: &[u8],
    off: usize,
    px_bytes: usize,
    palette: &[[u8; 4]],
    kind: Kind,
    name: &str,
) -> Result<[u8; 4]> {
    let s = bytes.get(off..off + px_bytes).ok_or_else(|| {
        AssetError::Format(format!("TGA 像素数据截断（偏移 {off}，{name}）"))
    })?;
    Ok(match kind {
        Kind::Palette => {
            let idx = s[0] as usize;
            palette.get(idx).copied().unwrap_or([255, 0, 255, 255])
        }
        Kind::Gray => [s[0], s[0], s[0], 255],
        Kind::TrueColor => {
            if px_bytes == 3 {
                [s[2], s[1], s[0], 255]
            } else {
                [s[2], s[1], s[0], s[3]]
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(w: u16, h: u16, bpp: u8, image_type: u8, top_down: bool) -> Vec<u8> {
        let mut v = vec![0u8; 18];
        v[2] = image_type;
        v[12..14].copy_from_slice(&w.to_le_bytes());
        v[14..16].copy_from_slice(&h.to_le_bytes());
        v[16] = bpp;
        v[17] = if top_down { 0x20 } else { 0x00 };
        v
    }

    #[test]
    fn decodes_uncompressed_32bit_bottom_up() {
        // 32 位 TGA 是 BGRA。文件顺序（自下而上）= 左下蓝、右下白、左上红、右上绿。
        let mut b = header(2, 2, 32, 2, false);
        for px in [[255u8, 0, 0, 255], [255, 255, 255, 255], [0, 0, 255, 255], [0, 255, 0, 255]] {
            b.extend_from_slice(&px);
        }
        let t = decode_tga(&b, "t.tga").expect("应解码成功");
        assert_eq!((t.width, t.height), (2, 2));
        assert_eq!(&t.rgba[0..4], &[255, 0, 0, 255], "左上应为红（已翻正）");
        assert_eq!(&t.rgba[8..12], &[0, 0, 255, 255], "左下应为蓝");
    }

    #[test]
    fn decodes_uncompressed_24bit_top_down() {
        let mut b = header(2, 1, 24, 2, true);
        // 24 位是 BGR。
        b.extend_from_slice(&[0, 0, 255, 0, 255, 0]);
        let t = decode_tga(b.as_slice(), "t24.tga").expect("应解码成功");
        assert_eq!(&t.rgba[0..4], &[255, 0, 0, 255], "第一个像素应为红");
        assert_eq!(&t.rgba[4..8], &[0, 255, 0, 255], "第二个像素应为绿");
    }

    #[test]
    fn decodes_rle_run_and_raw_packets() {
        // 4x1 顶向下：RLE 先 3 个重复红（0x82 + px），再 1 个原始绿（0x00 + px）。
        let mut b = header(4, 1, 24, 10, true);
        b.push(0x82);
        b.extend_from_slice(&[0, 0, 255]); // 红
        b.push(0x00);
        b.extend_from_slice(&[0, 255, 0]); // 绿
        let t = decode_tga(b.as_slice(), "rle.tga").expect("应解码成功");
        assert_eq!(t.width, 4);
        for i in 0..3 {
            assert_eq!(&t.rgba[i * 4..i * 4 + 4], &[255, 0, 0, 255], "第 {i} 个应为红");
        }
        assert_eq!(&t.rgba[12..16], &[0, 255, 0, 255], "第 4 个应为绿");
    }

    #[test]
    fn decodes_grayscale() {
        let mut b = header(2, 1, 8, 3, true);
        b.extend_from_slice(&[10, 200]);
        let t = decode_tga(b.as_slice(), "g.tga").expect("应解码成功");
        assert_eq!(&t.rgba[0..4], &[10, 10, 10, 255]);
        assert_eq!(&t.rgba[4..8], &[200, 200, 200, 255]);
    }

    #[test]
    fn rejects_16bit_and_truncation_with_readable_message() {
        let mut b = header(2, 1, 16, 2, true);
        b.extend_from_slice(&[0, 0, 0, 0]);
        let err = decode_tga(b.as_slice(), "x.tga").unwrap_err().to_string();
        assert!(err.contains("16 位"), "错误应点名 16 位：{err}");

        let b = header(4, 4, 32, 2, true);
        let err = decode_tga(b.as_slice(), "short.tga").unwrap_err().to_string();
        assert!(err.contains("截断"), "错误应点名截断：{err}");

        let err = decode_tga(&[0u8; 4], "tiny.tga").unwrap_err().to_string();
        assert!(err.contains("头部截断"), "错误应点名头部截断：{err}");
    }
}