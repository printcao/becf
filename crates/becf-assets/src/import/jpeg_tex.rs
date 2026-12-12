//! JPEG → RGBA8（jpeg-decoder，纯 Rust，无系统依赖）。
//!
//! GLB 角色的 Face/Body/Hair 等贴图大量是内嵌 JPEG；只支持 PNG 会让角色
//! 退化成品红占位/灰模。这里把 L8/RGB24/CMYK32 统一展开成 RGBA8。

use super::Texture;
use crate::{AssetError, Result};
use jpeg_decoder::PixelFormat;

pub fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF
}

pub fn decode_jpeg(bytes: &[u8], name: impl Into<String>) -> Result<Texture> {
    let name = name.into();
    let mut decoder = jpeg_decoder::Decoder::new(std::io::Cursor::new(bytes));
    decoder
        .read_info()
        .map_err(|e| AssetError::Format(format!("JPEG 头解析失败（{name}）: {e}")))?;
    let info = decoder
        .info()
        .ok_or_else(|| AssetError::Format(format!("JPEG 缺少图像信息（{name}）")))?;
    let raw = decoder
        .decode()
        .map_err(|e| AssetError::Format(format!("JPEG 解码失败（{name}）: {e}")))?;
    let w = info.width as u32;
    let h = info.height as u32;

    let rgba = match info.pixel_format {
        PixelFormat::RGB24 => expand_rgb(&raw, w, h, 3),
        PixelFormat::L8 => expand_gray(&raw, w, h),
        PixelFormat::CMYK32 => expand_cmyk(&raw, w, h),
        other => {
            return Err(AssetError::Unsupported(format!(
                "JPEG 像素格式 {other:?} 暂不支持（{name}）"
            )))
        }
    };

    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|v| v.checked_mul(4))
        .unwrap_or(0);
    if rgba.len() != expected {
        return Err(AssetError::Format(format!(
            "JPEG RGBA 长度不符（{name}）：{} != {expected}",
            rgba.len()
        )));
    }
    Ok(Texture::new(name, w, h, rgba))
}

fn expand_rgb(raw: &[u8], w: u32, h: u32, channels: usize) -> Vec<u8> {
    let n = (w as usize) * (h as usize);
    let mut out = Vec::with_capacity(n * 4);
    for i in 0..n {
        let b = i * channels;
        out.extend_from_slice(&[raw[b], raw[b + 1], raw[b + 2], 255]);
    }
    out
}

fn expand_gray(raw: &[u8], w: u32, h: u32) -> Vec<u8> {
    let n = (w as usize) * (h as usize);
    let mut out = Vec::with_capacity(n * 4);
    for &g in raw.iter().take(n) {
        out.extend_from_slice(&[g, g, g, 255]);
    }
    out
}

/// 简单 CMYK→RGB（JPEG 反相后按 K 混合），足够贴图显示，不做色彩管理。
fn expand_cmyk(raw: &[u8], w: u32, h: u32) -> Vec<u8> {
    let n = (w as usize) * (h as usize);
    let mut out = Vec::with_capacity(n * 4);
    for i in 0..n {
        let b = i * 4;
        let c = 255 - raw[b];
        let m = 255 - raw[b + 1];
        let y = 255 - raw[b + 2];
        let k = 255 - raw[b + 3];
        let r = (255 - c as u32) * (255 - k as u32) / 255;
        let g = (255 - m as u32) * (255 - k as u32) / 255;
        let bl = (255 - y as u32) * (255 - k as u32) / 255;
        out.extend_from_slice(&[r as u8, g as u8, bl as u8, 255]);
    }
    out
}
