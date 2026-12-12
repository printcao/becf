//! 颜色：内部统一 0x00RRGGBB（和 softbuffer 的 XRGB8888 一致）。

pub type Color = u32;

pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
    ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

pub const fn hex(v: u32) -> Color {
    v & 0x00FF_FFFF
}

pub const BLACK: Color = 0x000000;
pub const WHITE: Color = 0xFFFFFF;

#[inline]
pub fn channels(c: Color) -> (u8, u8, u8) {
    (((c >> 16) & 0xFF) as u8, ((c >> 8) & 0xFF) as u8, (c & 0xFF) as u8)
}

#[inline]
pub fn with_alpha(c: Color, a: u8) -> (u8, u8, u8, u8) {
    let (r, g, b) = channels(c);
    (r, g, b, a)
}

#[inline]
pub fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    let (ar, ag, ab) = channels(a);
    let (br, bg, bb) = channels(b);
    let t = t.clamp(0.0, 1.0);
    rgb(
        (ar as f32 + (br as f32 - ar as f32) * t) as u8,
        (ag as f32 + (bg as f32 - ag as f32) * t) as u8,
        (ab as f32 + (bb as f32 - ab as f32) * t) as u8,
    )
}

/// 明暗调整（保留色相），用于给方块打光。
pub fn shade(c: Color, f: f32) -> Color {
    let (r, g, b) = channels(c);
    let s = |v: u8| {
        let x = v as f32 * f;
        if x > 255.0 {
            255
        } else if x < 0.0 {
            0
        } else {
            x as u8
        }
    };
    rgb(s(r), s(g), s(b))
}

pub fn saturate(c: Color, amount: f32) -> Color {
    let (r, g, b) = channels(c);
    let l = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
    let f = |v: u8| {
        let x = l + (v as f32 - l) * (1.0 + amount);
        x.clamp(0.0, 255.0) as u8
    };
    rgb(f(r), f(g), f(b))
}

/// sRGB -> 线性（光照计算用），返回 0..1 三元组。
pub fn to_linear(c: Color) -> [f32; 3] {
    let (r, g, b) = channels(c);
    fn f(v: u8) -> f32 {
        let x = v as f32 / 255.0;
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    }
    [f(r), f(g), f(b)]
}

pub fn from_linear(c: [f32; 3]) -> Color {
    fn f(v: f32) -> u8 {
        let x = v.clamp(0.0, 1.0);
        let s = if x <= 0.0031308 {
            x * 12.92
        } else {
            1.055 * x.powf(1.0 / 2.4) - 0.055
        };
        (s * 255.0 + 0.5) as u8
    }
    rgb(f(c[0]), f(c[1]), f(c[2]))
}
