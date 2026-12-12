//! 软件纹理：RGBA8 像素 + wrap/filter 采样。
//!
//! 运行时零解码依赖：资产烘焙阶段已把 PNG/WebP 解成 RGBA8（见
//! `becf-assets::import::png_tex`），这里只做采样。

/// 边缘环绕模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WrapMode {
    /// 超出 [0,1] 钳到边缘像素。
    #[default]
    Clamp,
    /// 重复平铺。
    Repeat,
}

/// 过滤模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilterMode {
    /// 最近邻（像素风）。
    #[default]
    Nearest,
    /// 双线性插值。
    Linear,
}

/// RGBA8 纹理（行优先，从上到下）。
///
/// `id` 是创建时分配的稳定标识：`Clone` 会保留同一个 id。GPU 后端按 id 缓存
/// 显存纹理，不能用指针（`HashMap` 扩容搬移会让指针失效，导致每帧重复上传）。
#[derive(Clone, Debug)]
pub struct Texture {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub wrap: WrapMode,
    pub filter: FilterMode,
}

static NEXT_TEXTURE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Texture {
    /// 构造纹理；`rgba` 长度必须为 width*height*4。
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, String> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|v| v.checked_mul(4))
            .ok_or_else(|| "纹理尺寸溢出".to_string())?;
        if rgba.len() != expected {
            return Err(format!(
                "纹理像素长度 {} 与 {width}x{height}x4={expected} 不符",
                rgba.len()
            ));
        }
        Ok(Texture {
            id: NEXT_TEXTURE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            width,
            height,
            rgba,
            wrap: WrapMode::Clamp,
            filter: FilterMode::Nearest,
        })
    }

    pub fn with_wrap(mut self, wrap: WrapMode) -> Self {
        self.wrap = wrap;
        self
    }

    pub fn with_filter(mut self, filter: FilterMode) -> Self {
        self.filter = filter;
        self
    }

    #[inline]
    fn wrap_coord(&self, x: i32, max: i32) -> i32 {
        match self.wrap {
            WrapMode::Clamp => x.clamp(0, max),
            WrapMode::Repeat => {
                let m = max + 1;
                ((x % m) + m) % m
            }
        }
    }

    /// 采样归一化坐标 (u,v)，返回 [r,g,b,a]（0..255）。
    /// u/v 允许超出 [0,1]，按 wrap 模式处理。
    pub fn sample(&self, u: f32, v: f32) -> [u8; 4] {
        match self.filter {
            FilterMode::Nearest => {
                let x = (u * self.width as f32).floor() as i32;
                let y = (v * self.height as f32).floor() as i32;
                self.texel(x, y)
            }
            FilterMode::Linear => {
                // 像素中心对齐：u*w - 0.5
                let fx = u * self.width as f32 - 0.5;
                let fy = v * self.height as f32 - 0.5;
                let x0 = fx.floor() as i32;
                let y0 = fy.floor() as i32;
                let tx = fx.fract();
                let ty = fy.fract();
                let x1 = x0 + 1;
                let y1 = y0 + 1;

                let c00 = self.texel(x0, y0);
                let c10 = self.texel(x1, y0);
                let c01 = self.texel(x0, y1);
                let c11 = self.texel(x1, y1);

                let mut out = [0u8; 4];
                for k in 0..4 {
                    let top = c00[k] as f32 * (1.0 - tx) + c10[k] as f32 * tx;
                    let bot = c01[k] as f32 * (1.0 - tx) + c11[k] as f32 * tx;
                    let val = top * (1.0 - ty) + bot * ty;
                    out[k] = val.round().clamp(0.0, 255.0) as u8;
                }
                out
            }
        }
    }

    #[inline]
    fn texel(&self, x: i32, y: i32) -> [u8; 4] {
        let w = self.width as i32;
        let h = self.height as i32;
        let x = self.wrap_coord(x, w - 1) as usize;
        let y = self.wrap_coord(y, h - 1) as usize;
        let i = (y * self.width as usize + x) * 4;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, c: [u8; 4]) -> Texture {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            px.extend_from_slice(&c);
        }
        Texture::new(w, h, px).unwrap()
    }

    #[test]
    fn nearest_clamp_and_repeat() {
        let t = solid(2, 2, [255, 0, 0, 255]);
        assert_eq!(t.sample(0.5, 0.5), [255, 0, 0, 255]);
        assert_eq!(t.sample(1.5, 0.5), [255, 0, 0, 255]); // clamp
        let tr = t.with_wrap(WrapMode::Repeat);
        assert_eq!(tr.sample(-0.5, 0.5), [255, 0, 0, 255]);
    }

    #[test]
    fn bilinear_mix() {
        // 2x1：左红右蓝，线性过滤在中点应得到紫。
        let mut px = Vec::new();
        px.extend_from_slice(&[255, 0, 0, 255]);
        px.extend_from_slice(&[0, 0, 255, 255]);
        let t = Texture::new(2, 1, px)
            .unwrap()
            .with_filter(FilterMode::Linear);
        let c = t.sample(0.5, 0.5);
        assert!(c[0] > 100 && c[0] < 150, "r={}", c[0]);
        assert!(c[2] > 100 && c[2] < 150, "b={}", c[2]);
    }

    #[test]
    fn rejects_bad_length() {
        assert!(Texture::new(2, 2, vec![0u8; 10]).is_err());
    }
}
