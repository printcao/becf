//! BMP → RGBA8（纯 Rust，无外部依赖）。
//!
//! 2D 精灵素材在美术侧大量是 BMP（老工具导出、Aseprite 批量另存），只认 PNG
//! 会让「拖进编辑器就说格式不支持」。这里只做**BMP 里真实存在的那几种**：
//!
//! * `BI_RGB`（compression=0）：1 / 4 / 8 位带调色板、24 位 BGR、32 位 BGRA；
//! * `BI_BITFIELDS`（compression=3）：16 / 32 位自定义通道掩码；
//! * 行序：`height>0` 自下而上、`height<0` 自上而下；每行按 4 字节对齐。
//!
//! 明确不支持并如实报错的：RLE 压缩（1/2）、OS/2 v1 头（12 字节）、
//! 嵌入 JPEG/PNG 的 `BI_JPEG`/`BI_PNG`——这些在 2D 贴图里极少见，报错比猜好。

use super::Texture;
use crate::{AssetError, Result};

/// BMP 文件魔数（`BM`）。
///
/// 要求至少 14 字节：只有两个字母不算 BMP，否则 `.tga`/纯文本误判成 BMP
/// 会在解码阶段报「DIB 头截断」，对用户是误导性的错误信息。
pub fn is_bmp(bytes: &[u8]) -> bool {
    bytes.len() >= 14 && bytes[0] == b'B' && bytes[1] == b'M'
}

fn u16le(b: &[u8], off: usize) -> Result<u16> {
    b.get(off..off + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or_else(|| AssetError::Format("BMP 头部截断（u16）".into()))
}

fn u32le(b: &[u8], off: usize) -> Result<u32> {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| AssetError::Format("BMP 头部截断（u32）".into()))
}

fn i32le(b: &[u8], off: usize) -> Result<i32> {
    u32le(b, off).map(|v| v as i32)
}

/// 解码 BMP 为 RGBA8。
pub fn decode_bmp(bytes: &[u8], name: impl Into<String>) -> Result<Texture> {
    let name = name.into();
    if !is_bmp(bytes) {
        return Err(AssetError::Format(format!("不是 BMP（缺少 BM 魔数）：{name}")));
    }
    let data_off = u32le(bytes, 10)? as usize;
    let dib = u32le(bytes, 14)? as usize;
    if dib < 12 {
        return Err(AssetError::Format(format!(
            "BMP DIB 头长度非法 {dib}（{name}）"
        )));
    }
    if dib == 12 {
        return Err(AssetError::Unsupported(format!(
            "OS/2 v1 BMP（12 字节 DIB 头）不支持，请另存为 24 位 BMP（{name}）"
        )));
    }
    let w_raw = i32le(bytes, 18)?;
    let h_raw = i32le(bytes, 22)?;
    let bpp = u16le(bytes, 28)?;
    let compression = u32le(bytes, 30)?;
    let clr_used = u32le(bytes, 46)? as usize;

    let width = w_raw.unsigned_abs() as usize;
    let height = h_raw.unsigned_abs() as usize;
    let top_down = h_raw < 0;
    if width == 0 || height == 0 {
        return Err(AssetError::Format(format!(
            "BMP 宽高为 0（{width}x{height}，{name}）"
        )));
    }
    if compression == 1 || compression == 2 {
        return Err(AssetError::Unsupported(format!(
            "BMP RLE 压缩不支持（compression={compression}），请另存为未压缩 BMP（{name}）"
        )));
    }
    if compression == 4 || compression == 5 {
        return Err(AssetError::Unsupported(format!(
            "BMP 内嵌 JPEG/PNG 不支持（compression={compression}，{name}）"
        )));
    }

    // 通道掩码：BI_BITFIELDS 时在 DIB 头之后（40 字节头）或头内（V4/V5 头）。
    let (r_mask, g_mask, b_mask, a_mask) = match compression {
        0 => match bpp {
            32 => (0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000),
            24 | 8 | 4 | 1 => (0, 0, 0, 0),
            other => {
                return Err(AssetError::Unsupported(format!(
                    "BMP BI_RGB {other} 位不支持（支持 1/4/8/24/32，{name}）"
                )))
            }
        },
        3 => {
            // 40 字节 BITMAPINFOHEADER：掩码紧跟在头后面。
            let mo = if dib >= 52 { 54 } else { 14 + 40 };
            let r = u32le(bytes, mo)?;
            let g = u32le(bytes, mo + 4)?;
            let b = u32le(bytes, mo + 8)?;
            let a = if dib >= 56 || mo + 12 + 4 <= bytes.len() {
                u32le(bytes, mo + 12).unwrap_or(0)
            } else {
                0
            };
            (r, g, b, a)
        }
        other => {
            return Err(AssetError::Unsupported(format!(
                "BMP compression={other} 不支持（{name}）"
            )))
        }
    };

    // 调色板（1/4/8 位）。
    let mut palette: Vec<[u8; 4]> = Vec::new();
    if bpp <= 8 {
        let count = if clr_used == 0 { 1usize << bpp } else { clr_used };
        let pal_off = 14 + dib;
        // 调色板项 4 字节 BGRA（OS/2 是 3 字节，但 12 字节头已在上面拒掉）。
        for i in 0..count {
            let o = pal_off + i * 4;
            if o + 4 > bytes.len() {
                return Err(AssetError::Format(format!(
                    "BMP 调色板截断（{name}，需要 {count} 项）"
                )));
            }
            palette.push([bytes[o + 2], bytes[o + 1], bytes[o], 255]);
        }
    }

    let stride = ((width * bpp as usize + 31) / 32) * 4;
    let need = stride
        .checked_mul(height)
        .ok_or_else(|| AssetError::Format(format!("BMP 尺寸溢出（{name}）")))?;
    if data_off + need > bytes.len() {
        return Err(AssetError::Format(format!(
            "BMP 像素数据截断（{name}）：需要 {} 字节，实际 {}",
            need,
            bytes.len().saturating_sub(data_off)
        )));
    }

    let mut rgba = vec![0u8; width * height * 4];
    for row in 0..height {
        let src_row = if top_down { row } else { height - 1 - row };
        let row_off = data_off + src_row * stride;
        for col in 0..width {
            let px = &bytes[row_off..row_off + stride];
            let out = (row * width + col) * 4;
            let c = match bpp {
                1 => {
                    let byte = px[col / 8];
                    let bit = (byte >> (7 - (col % 8))) & 1;
                    palette_color(&palette, bit as usize, &name)?
                }
                4 => {
                    let byte = px[col / 2];
                    let nib = if col % 2 == 0 { byte >> 4 } else { byte & 0x0F };
                    palette_color(&palette, nib as usize, &name)?
                }
                8 => palette_color(&palette, px[col] as usize, &name)?,
                24 => {
                    let o = col * 3;
                    [px[o + 2], px[o + 1], px[o], 255]
                }
                16 | 32 => {
                    let bytes_per = (bpp / 8) as usize;
                    let o = col * bytes_per;
                    let raw = if bytes_per == 2 {
                        u16::from_le_bytes([px[o], px[o + 1]]) as u32
                    } else {
                        u32::from_le_bytes([px[o], px[o + 1], px[o + 2], px[o + 3]])
                    };
                    [
                        extract_channel(raw, r_mask),
                        extract_channel(raw, g_mask),
                        extract_channel(raw, b_mask),
                        // alpha 掩码为 0（BI_BITFIELDS 常见）时按不透明处理，
                        // 否则 2D 精灵会整片透明消失。
                        if a_mask == 0 {
                            255
                        } else {
                            extract_channel(raw, a_mask)
                        },
                    ]
                }
                other => {
                    return Err(AssetError::Unsupported(format!(
                        "BMP {other} 位不支持（{name}）"
                    )))
                }
            };
            rgba[out..out + 4].copy_from_slice(&c);
        }
    }

    // 32 位 BI_RGB：很多导出器把 alpha 字节写成 0（= 全透明），2D 里表现为
    // 「贴图拖进来什么都没有」。整幅 alpha 全 0 时按不透明修正。
    if bpp == 32 && compression == 0 && rgba.chunks_exact(4).all(|p| p[3] == 0) {
        for p in rgba.chunks_exact_mut(4) {
            p[3] = 255;
        }
    }

    Ok(Texture::new(name, width as u32, height as u32, rgba))
}

fn palette_color(pal: &[[u8; 4]], idx: usize, name: &str) -> Result<[u8; 4]> {
    pal.get(idx).copied().ok_or_else(|| {
        AssetError::Format(format!(
            "BMP 调色板索引越界 {idx}（长度 {}，{name}）",
            pal.len()
        ))
    })
}

/// 按掩码取一个通道，规整到 0..=255。
fn extract_channel(raw: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 255;
    }
    let shift = mask.trailing_zeros();
    let bits = mask.count_ones();
    let max = if bits >= 32 { u32::MAX } else { (1u32 << bits) - 1 };
    let v = (raw & mask) >> shift;
    if max == 0 {
        0
    } else {
        ((v as u64 * 255) / max as u64) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一张 24 位 BMP（自下而上）。`rows` 是自上而下的像素（RGB）。
    fn make_bmp24(w: usize, h: usize, rows: &[[[u8; 3]; 2]], top_down: bool) -> Vec<u8> {
        let stride = ((w * 24 + 31) / 32) * 4;
        let data_len = stride * h;
        let mut out = Vec::new();
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&((54 + data_len) as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(w as i32).to_le_bytes());
        let hh: i32 = if top_down { -(h as i32) } else { h as i32 };
        out.extend_from_slice(&hh.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(data_len as u32).to_le_bytes());
        out.extend_from_slice(&2835u32.to_le_bytes());
        out.extend_from_slice(&2835u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        for row in 0..h {
            let logical = if top_down { row } else { h - 1 - row };
            let px = &rows[logical];
            for p in px {
                out.extend_from_slice(&[p[2], p[1], p[0]]);
            }
            for _ in (w * 3)..stride {
                out.push(0);
            }
        }
        out
    }

    const ROWS: [[[u8; 3]; 2]; 2] = [
        [[255, 0, 0], [0, 255, 0]], // 顶行：红 绿
        [[0, 0, 255], [255, 255, 255]], // 底行：蓝 白
    ];

    #[test]
    fn decodes_bottom_up_24bit_with_row_alignment() {
        // 宽 2 → 每行 6 字节，padding 2 字节，能验证 stride 对齐没读错。
        let bytes = make_bmp24(2, 2, &ROWS, false);
        let t = decode_bmp(&bytes, "up.bmp").expect("应解码成功");
        assert_eq!((t.width, t.height), (2, 2));
        assert_eq!(&t.rgba[0..4], &[255, 0, 0, 255], "左上应为红");
        assert_eq!(&t.rgba[4..8], &[0, 255, 0, 255], "右上应为绿");
        assert_eq!(&t.rgba[8..12], &[0, 0, 255, 255], "左下应为蓝");
        assert_eq!(&t.rgba[12..16], &[255, 255, 255, 255], "右下应为白");
    }

    #[test]
    fn decodes_top_down_24bit() {
        let bytes = make_bmp24(2, 2, &ROWS, true);
        let t = decode_bmp(&bytes, "down.bmp").expect("应解码成功");
        assert_eq!(&t.rgba[0..4], &[255, 0, 0, 255], "top-down 时左上仍应为红");
        assert_eq!(&t.rgba[8..12], &[0, 0, 255, 255], "左下应为蓝");
    }

    #[test]
    fn rejects_rle_and_truncated_with_specific_message() {
        let mut bytes = make_bmp24(2, 2, &ROWS, false);
        // 把 compression 改成 1（RLE8）。
        bytes[30..34].copy_from_slice(&1u32.to_le_bytes());
        let err = decode_bmp(&bytes, "rle.bmp").unwrap_err().to_string();
        assert!(err.contains("RLE"), "错误应点名 RLE：{err}");

        let bytes = make_bmp24(2, 2, &ROWS, false);
        let cut = &bytes[..60];
        let err = decode_bmp(cut, "cut.bmp").unwrap_err().to_string();
        assert!(err.contains("截断"), "错误应点名截断：{err}");
    }

    #[test]
    fn magic_and_empty_are_not_bmp() {
        assert!(!is_bmp(b""));
        assert!(!is_bmp(b"BM"), "只有两字节不能当 BMP");
        assert!(!is_bmp(b"BMshort"));
        assert!(is_bmp(b"BMxxxxxxxxxxxx"), "满 14 字节才算 BMP");
        assert!(decode_bmp(b"PNG!", "x.bmp").is_err());
    }

    #[test]
    fn extract_channel_scales_by_mask_bits() {
        assert_eq!(extract_channel(0x00FF_0000, 0x00FF_0000), 255);
        assert_eq!(extract_channel(0, 0x00FF_0000), 0);
        assert_eq!(extract_channel(0x0000_F800, 0x0000_F800), 255);
        assert_eq!(extract_channel(0, 0x0000_F800), 0);
        // 5 位通道：16/31*255 = 131.6 → 131。
        assert_eq!(extract_channel(0x10 << 11, 0x0000_F800), 131);
        assert_eq!(extract_channel(1, 0), 255, "掩码 0 视为不透明");
    }
}