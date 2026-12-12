//! PNG → RGBA8（png crate）。WebP 等格式在调用层返回 Unsupported。

use super::Texture;
use crate::{AssetError, Result};

pub fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
}

/// 解码 PNG 为 RGBA8。若源是灰度/索引/调色板等，png crate 会统一转换。
pub fn decode_png(bytes: &[u8], name: impl Into<String>) -> Result<Texture> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder
        .read_info()
        .map_err(|e| AssetError::Format(format!("PNG 解码失败: {e}")))?;

    let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| AssetError::Format(format!("PNG 帧读取失败: {e}")))?;

    let width = info.width;
    let height = info.height;
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];

    match info.color_type {
        png::ColorType::Rgba => {
            let src = &buf[..(width as usize) * (height as usize) * 4];
            rgba.copy_from_slice(src);
        }
        png::ColorType::Rgb => {
            let src = &buf[..(width as usize) * (height as usize) * 3];
            for (i, px) in src.chunks_exact(3).enumerate() {
                rgba[i * 4..i * 4 + 3].copy_from_slice(px);
                rgba[i * 4 + 3] = 255;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            let src = &buf[..(width as usize) * (height as usize) * 2];
            for (i, px) in src.chunks_exact(2).enumerate() {
                rgba[i * 4] = px[0];
                rgba[i * 4 + 1] = px[0];
                rgba[i * 4 + 2] = px[0];
                rgba[i * 4 + 3] = px[1];
            }
        }
        png::ColorType::Grayscale => {
            let src = &buf[..(width as usize) * (height as usize)];
            for (i, &g) in src.iter().enumerate() {
                rgba[i * 4] = g;
                rgba[i * 4 + 1] = g;
                rgba[i * 4 + 2] = g;
                rgba[i * 4 + 3] = 255;
            }
        }
        // 索引色 / 调色板等：png crate 在 output_buffer 里按输出颜色类型展开，
        // 这里强制要求 RGBA8 输出。
        _ => {
            return Err(AssetError::Unsupported(format!(
                "PNG 颜色类型 {:?} 未在转换分支处理",
                info.color_type
            )));
        }
    }

    Ok(Texture::new(name, width, height, rgba))
}
