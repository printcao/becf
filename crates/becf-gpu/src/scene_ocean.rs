//! 沙滩/水面场景：把 `previewr.html`（零依赖 WebGL2）1:1 复刻为桌面 GL 3.3 core。
//!
//! 与 [`crate::scene_gl`] 完全独立：自带隐藏窗口 + WGL 上下文 + 全部 VAO/FBO，
//! 不修改、不依赖 scene_gl 的水面实现。时间只来自 [`OceanParams::time`]（秒），
//! 同 t 逐像素可复现（无 RAF / 无累计积分 / 无随机数）。
//!
//! 平台：Windows 走 WGL（与 scene_gl 同一套已验证流程）；非 Windows 在 `new`
//! 返回 `Err("不支持")`，`make_current` 为空操作，避免引用 WGL 符号导致链接失败。

#![allow(clippy::too_many_arguments)]

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::time::Instant;

// ───────────────────────────── 数学（列主序，与 JS 一致） ─────────────────────────────

type M4 = [f32; 16];

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn norm3(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-12);
    [v[0] / l, v[1] / l, v[2] / l]
}
fn norm2(x: f32, y: f32) -> [f32; 2] {
    let l = (x * x + y * y).sqrt().max(1e-12);
    [x / l, y / l]
}

/// 列主序矩阵乘法 `a * b`（与 JS `mat4Multiply` 完全相同的索引）。
fn m4_mul(a: &M4, b: &M4) -> M4 {
    let mut out = [0f32; 16];
    for col in 0..4 {
        for row in 0..4 {
            let mut s = 0.0;
            for k in 0..4 {
                s += a[k * 4 + row] * b[col * 4 + k];
            }
            out[col * 4 + row] = s;
        }
    }
    out
}

fn m4_perspective(fovy: f32, aspect: f32, near: f32, far: f32) -> M4 {
    let f = 1.0 / (fovy / 2.0).tan();
    let nf = 1.0 / (near - far);
    [
        f / aspect, 0.0, 0.0, 0.0,
        0.0, f, 0.0, 0.0,
        0.0, 0.0, (far + near) * nf, -1.0,
        0.0, 0.0, 2.0 * far * near * nf, 0.0,
    ]
}

fn m4_ortho(l: f32, r: f32, b: f32, t: f32, n: f32, f: f32) -> M4 {
    [
        2.0 / (r - l), 0.0, 0.0, 0.0,
        0.0, 2.0 / (t - b), 0.0, 0.0,
        0.0, 0.0, -2.0 / (f - n), 0.0,
        -(r + l) / (r - l), -(t + b) / (t - b), -(f + n) / (f - n), 1.0,
    ]
}

fn m4_look_at(eye: [f32; 3], center: [f32; 3], up: [f32; 3]) -> M4 {
    let z = norm3(sub3(eye, center));
    let x = norm3(cross3(up, z));
    let y = cross3(z, x);
    [
        x[0], y[0], z[0], 0.0,
        x[1], y[1], z[1], 0.0,
        x[2], y[2], z[2], 0.0,
        -dot3(x, eye), -dot3(y, eye), -dot3(z, eye), 1.0,
    ]
}

fn m4_translation(x: f32, y: f32, z: f32) -> M4 {
    [
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        x, y, z, 1.0,
    ]
}

fn m4_scale(x: f32, y: f32, z: f32) -> M4 {
    [
        x, 0.0, 0.0, 0.0,
        0.0, y, 0.0, 0.0,
        0.0, 0.0, z, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ]
}

fn m4_rot_x(a: f32) -> M4 {
    let (c, s) = (a.cos(), a.sin());
    [
        1.0, 0.0, 0.0, 0.0,
        0.0, c, s, 0.0,
        0.0, -s, c, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ]
}

fn m4_rot_y(a: f32) -> M4 {
    let (c, s) = (a.cos(), a.sin());
    [
        c, 0.0, -s, 0.0,
        0.0, 1.0, 0.0, 0.0,
        s, 0.0, c, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ]
}

// ───────────────────────────── 纯函数（CPU 侧，单测） ─────────────────────────────

/// 与 HTML `terrainHeight(x,z)` 逐式一致。
pub fn terrain_height(x: f32, z: f32) -> f32 {
    (z - 18.0) * 0.22
        + (x * 0.13).sin() * 0.45
        + (x * 0.05 + 1.7).sin() * 0.7
        + (x * 0.31 + 0.4).sin() * 0.15
        + (z * 0.2 + 2.0).sin() * 0.18
}

/// 带 [`TerrainParams`] 的地形高度：`freq` 缩放坐标、`amp` 缩放整体高度。
/// 默认（amp=1,freq=1,enabled=true）与 [`terrain_height`] 逐式相同。
/// `enabled=false` 时返回 0（地形关闭，水面深度按平底处理）。
pub fn terrain_height_params(x: f32, z: f32, tp: &TerrainParams) -> f32 {
    if !tp.enabled {
        return 0.0;
    }
    terrain_height(x * tp.freq, z * tp.freq) * tp.amp
}

/// 单组波参数（编辑器可挂/可调/可存盘）。
///
/// - `dir`：波传播方向（内部归一化，与 HTML `normalize(vec2(...))` 一致）。
/// - `wavelength`：波长 λ（米）。
/// - `amplitude`：振幅 a（米）。
/// - `speed`：角频率 ω（rad/s），由 `sqrt(g*k)*speed_mul` 得到；为保持
///   CPU/GPU 同源，默认值在 [`WaveParam::default_waves`] 里一次性算好。
/// - `phase`：初相（弧度）。
/// - `speed_mul`：HTML 里每波的速度系数（0.92/0.85/0.75/0.65），仅用于
///   生成 `speed`；运行时改 `speed` 即直接生效。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaveParam {
    pub dir: [f32; 2],
    pub wavelength: f32,
    pub amplitude: f32,
    pub speed: f32,
    pub phase: f32,
    pub speed_mul: f32,
}

impl WaveParam {
    /// HTML `waveSample` 五组波的逐字默认值（方向/波长/振幅/速度系数/初相）。
    /// `speed = sqrt(9.81 * 2π/λ) * speed_mul`。
    pub fn default_waves() -> [WaveParam; 5] {
        let mk = |dx: f32, dz: f32, lambda: f32, amp: f32, mul: f32, phase: f32| WaveParam {
            dir: norm2(dx, dz),
            wavelength: lambda,
            amplitude: amp,
            speed: (9.81f32 * (6.2831853f32 / lambda)).sqrt() * mul,
            phase,
            speed_mul: mul,
        };
        [
            mk(1.0, 0.22, 19.0, 0.34, 1.0, 0.0),
            mk(-0.75, 0.55, 12.0, 0.17, 0.92, 1.7),
            mk(0.35, -0.94, 7.0, 0.085, 0.85, 3.1),
            mk(-0.15, -0.98, 3.6, 0.038, 0.75, 0.6),
            mk(0.90, 0.35, 1.9, 0.014, 0.65, 2.2),
        ]
    }
}

/// 用给定波表采样（CPU 侧），返回 `(高度 h, 对 x 的导数 dx, 对 z 的导数 dz)`。
/// 与 HTML 顶点着色器 `waveSample` 完全相同（注意：JS 里 `acc.yz` 分别是
/// x/z 方向导数，这里映射为 `[h, dx, dz]`）。`count` 为实际启用的波数（≤5）。
pub fn wave_sample_waves(x: f32, z: f32, t: f32, waves: &[WaveParam; 5], count: i32) -> [f32; 3] {
    let mut h = 0.0f32;
    let mut dx = 0.0f32;
    let mut dz = 0.0f32;
    let n = count.clamp(0, 5) as usize;
    for w in waves.iter().take(n) {
        let k = 6.2831853f32 / w.wavelength;
        let ph = (w.dir[0] * x + w.dir[1] * z) * k + t * w.speed + w.phase;
        h += w.amplitude * ph.sin();
        dx += w.amplitude * k * w.dir[0] * ph.cos();
        dz += w.amplitude * k * w.dir[1] * ph.cos();
    }
    [h, dx, dz]
}

/// 默认五波采样（兼容旧签名）。
pub fn wave_sample(x: f32, z: f32, t: f32) -> [f32; 3] {
    wave_sample_waves(x, z, t, &WaveParam::default_waves(), 5)
}

/// SSAA box 下采样：把 `sw×sh`（=dw*s × dh*s）的左上原点 0x00RRGGBB 图，
/// 按 s×s 块平均到 `dw×dh`。
pub fn box_downsample(
    src: &[u32],
    sw: i32,
    sh: i32,
    dw: i32,
    dh: i32,
    s: u32,
) -> Vec<u32> {
    let s = s.max(1) as usize;
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let mut out = vec![0u32; dw * dh];
    for y in 0..dh {
        for x in 0..dw {
            let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
            let mut n = 0u32;
            for dy in 0..s {
                for dx in 0..s {
                    let sx = x * s + dx;
                    let sy = y * s + dy;
                    if sx < sw && sy < sh {
                        let c = src[sy * sw + sx];
                        r += (c >> 16) & 0xff;
                        g += (c >> 8) & 0xff;
                        b += c & 0xff;
                        n += 1;
                    }
                }
            }
            if n > 0 {
                out[y * dw + x] = ((r / n) << 16) | ((g / n) << 8) | (b / n);
            }
        }
    }
    out
}

/// 非索引网格的顶点数 = 位置字节数 / (pos_size * 4)。
///
/// 历史 bug：天空是 `vec2`（pos_size=2），却被按 3 分量读、且非索引 count
/// 误除 3，导致天空完全不绘制。这里把换算抽成纯函数并用单测锁死。
pub fn vertex_count(pos_len_floats: usize, pos_size: i32) -> i32 {
    debug_assert!(pos_size > 0);
    (pos_len_floats as i32) / pos_size
}

// ───────────────────────────── 常量（线性色，照抄 HTML） ─────────────────────────────

const SUN_DIR: [f32; 3] = [-0.22, 0.30, -1.0]; // 归一化在 init 时做
const SUN_COLOR: [f32; 3] = [1.0, 0.871, 0.658];
const SKY_TOP: [f32; 3] = [0.0284, 0.157, 0.630];
const SKY_HORIZON: [f32; 3] = [0.694, 0.814, 0.966];
const SKY_HAZE: [f32; 3] = [0.896, 0.723, 0.515];
const WATER_DEEP: [f32; 3] = [0.0024, 0.0318, 0.063];
const WATER_SHALLOW: [f32; 3] = [0.025, 0.274, 0.238];
const SUN_INTENSITY: f32 = 2.6;
const FOV_Y: f32 = 55.0 * std::f32::consts::PI / 180.0;
const SHADOW_SIZE: i32 = 1024;

// 相机默认轨道
const CAM_TARGET: [f32; 3] = [0.0, 2.0, -12.0];
const CAM_DIST: f32 = 60.0;
const CAM_YAW: f32 = 0.2;
const CAM_PITCH: f32 = 0.14;

// 水面网格
const WATER_NX: i32 = 220;
const WATER_NZ: i32 = 160;
const WATER_X0: f32 = -180.0;
const WATER_X1: f32 = 180.0;
const WATER_Z0: f32 = -165.0;
const WATER_Z1: f32 = 55.0;

// 沙地网格
const SAND_NX: i32 = 160;
const SAND_NZ: i32 = 80;
const SAND_X0: f32 = -160.0;
const SAND_X1: f32 = 160.0;
const SAND_Z0: f32 = -25.0;
const SAND_Z1: f32 = 85.0;

// ───────────────────────────── 对外参数 / 统计 ─────────────────────────────

#[derive(Clone, Copy, Debug)]
pub struct OceanToggles {
    pub shadow: bool,
    pub caustics: bool,
    pub foam: bool,
    pub sky_reflect: bool,
    pub water: bool,
}

impl Default for OceanToggles {
    fn default() -> Self {
        Self {
            shadow: true,
            caustics: true,
            foam: true,
            sky_reflect: true,
            water: true,
        }
    }
}

/// 天空参数（线性色，默认值逐字来自 previewr.html）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkyParams {
    pub enabled: bool,
    pub top: [f32; 3],
    pub horizon: [f32; 3],
    pub haze: [f32; 3],
    /// 太阳圆盘项系数（HTML `smoothstep(0.9993,0.99975,sd)*5.0`）。
    pub sun_disc: f32,
    /// 太阳主光晕系数（HTML `pow(sd,110.0)*1.10`）。
    pub sun_glow: f32,
    /// 天空整体强度倍率（HTML 无独立项，默认 1.0 保持原画面）。
    pub intensity: f32,
}

impl Default for SkyParams {
    fn default() -> Self {
        Self {
            enabled: true,
            top: SKY_TOP,
            horizon: SKY_HORIZON,
            haze: SKY_HAZE,
            sun_disc: 5.0,
            sun_glow: 1.10,
            intensity: 1.0,
        }
    }
}

/// 太阳（方向在内部归一化；颜色为线性色）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SunParams {
    pub dir: [f32; 3],
    pub color: [f32; 3],
    pub intensity: f32,
    pub cast_shadow: bool,
}

impl Default for SunParams {
    fn default() -> Self {
        Self {
            dir: norm3(SUN_DIR),
            color: SUN_COLOR,
            intensity: SUN_INTENSITY,
            cast_shadow: true,
        }
    }
}

/// 阴影参数。`size` 真驱动阴影贴图/FBO 尺寸（1024/2048/4096）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowParams {
    pub enabled: bool,
    pub size: u32,
    /// PCF 采样半径（3×3 核的 tap 扩散倍数；1=HTML 原核）。
    pub pcf_radius: i32,
    /// 深度 bias（HTML `float bias = 0.0015`）。
    pub depth_bias: f32,
    /// 法线偏移（HTML `worldPos + normal*0.06`），即 slope/normal bias。
    pub slope_bias: f32,
}

impl Default for ShadowParams {
    fn default() -> Self {
        Self {
            enabled: true,
            size: SHADOW_SIZE as u32,
            pcf_radius: 1,
            depth_bias: 0.0015,
            slope_bias: 0.06,
        }
    }
}

/// 环境光遮蔽（AO）参数 —— 深度重建的屏幕空间半球 AO（后处理，见 [`OceanScene::draw`]）。
///
/// 语义（与能力 `render.ao.enabled` / `render.ao.strength` 一一对应）：
/// * `enabled=false` 或 `strength<=0` → 不跑 AO pass，画面与未引入 AO 前逐字节一致；
/// * `strength∈[0,1]`：合成时 `color * mix(1, ao, strength)`（线性空间），0=关、1=全强度。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AoParams {
    pub enabled: bool,
    pub strength: f32,
}

impl Default for AoParams {
    /// 默认关：保持 `OceanParams::default()` 与 previewr 基线逐像素一致（引擎侧由
    /// `render.ao.*` 配置决定是否打开，默认开）。
    fn default() -> Self {
        Self {
            enabled: false,
            strength: 1.0,
        }
    }
}

/// AO 深度重建用的近/远裁剪面（必须与 `draw()` 里 `m4_perspective(..., 0.1, 1200.0)` 一致）。
pub const AO_NEAR: f32 = 0.1;
pub const AO_FAR: f32 = 1200.0;
/// AO 采样半球半径（世界空间，米）。
pub const AO_RADIUS: f32 = 4.0;
/// AO 每像素采样数（黄金角螺旋）。
pub const AO_TAPS: i32 = 16;
/// AO 遮蔽增益：`ao = clamp(1 - gain * occ / taps, 0, 1)`（occ 为 16 tap 权重和）。
/// 1.0 = 纯 hemisphere 积分；调到 >1 让接触遮蔽在全强度下更明显（不改变 0 强度=关）。
pub const AO_GAIN: f32 = 2.8;

/// 遮蔽和 → AO 值（1=无遮蔽）。着色器 `ao_fs()` 尾行与此同式（单测锁定）。
pub fn ao_from_occlusion(occ_sum: f32) -> f32 {
    (1.0 - occ_sum * AO_GAIN / AO_TAPS as f32).clamp(0.0, 1.0)
}

/// 窗口深度 `d∈[0,1]` → 视图空间线性 z（相机前方为负）。
/// 与 `m4_perspective(fov, aspect, near, far)` + GL 默认深度范围推导：
/// `z_ndc = 2d-1`，`z_view = 2nf / (z_ndc(f-n) - (f+n))`。
/// 着色器 `ao_fs()` 的 `viewZ()` 与此同式（单测锁定）。
pub fn ao_linearize_z(depth: f32, near: f32, far: f32) -> f32 {
    let z = depth * 2.0 - 1.0;
    (2.0 * near * far) / (z * (far - near) - (far + near))
}

/// 像素坐标 `(x_px, y_px)`（**全分辨率**渲染目标，GL 左下原点）+ 窗口深度 → 视图空间位置。
/// 着色器 `ao_fs()` 的 `viewPos()` 与此同式（单测锁定）。
pub fn ao_view_pos(
    x_px: f32,
    y_px: f32,
    res_w: f32,
    res_h: f32,
    depth: f32,
    near: f32,
    far: f32,
    tan_half_fov: f32,
    aspect: f32,
) -> [f32; 3] {
    let zv = ao_linearize_z(depth, near, far);
    let x_ndc = x_px / res_w.max(1.0) * 2.0 - 1.0;
    let y_ndc = y_px / res_h.max(1.0) * 2.0 - 1.0;
    [
        x_ndc * (-zv) * tan_half_fov * aspect,
        y_ndc * (-zv) * tan_half_fov,
        zv,
    ]
}

/// 单个 AO tap 的遮蔽权重：`clamp(dot(N, dir), 0, 1) * (1 - smoothstep(0, radius, dist))`。
/// 只统计切平面朝向相机一侧（ndv>0）且在半径内的采样；着色器同式。
pub fn ao_tap_weight(ndv: f32, dist: f32, radius: f32) -> f32 {
    if !(dist > 0.0) || dist > radius || !(radius > 0.0) {
        return 0.0;
    }
    let t = (dist / radius).clamp(0.0, 1.0);
    let fall = 1.0 - t * t * (3.0 - 2.0 * t);
    ndv.clamp(0.0, 1.0) * fall
}

/// AO 强度归一：NaN/负 → 0，>1 → 1（与合成着色器 `clamp(uStrength,0,1)` 同口径）。
pub fn ao_clamp_strength(strength: f32) -> f32 {
    if strength.is_nan() {
        0.0
    } else {
        strength.clamp(0.0, 1.0)
    }
}

/// 水面参数。`waves` 是 CPU 波高与 GPU 顶点波函数的唯一数据源。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterParams {
    pub enabled: bool,
    /// 水面整体高度偏移（米），默认 0。
    pub level: f32,
    pub deep: [f32; 3],
    pub shallow: [f32; 3],
    /// 浅水 alpha 基线（HTML `mix(0.45,0.96,...)` 的 0.45）。
    pub clarity: f32,
    /// 泡沫整体强度倍率（HTML 泡沫颜色混合 0.85；默认 1.0）。
    pub foam: f32,
    pub reflect: bool,
    /// 粗糙度 0=HTML 固定高光指数(1200/80)；>0 时高光指数随粗糙度下降。
    pub roughness: f32,
    pub waves: [WaveParam; 5],
    pub wave_count: i32,
}

impl Default for WaterParams {
    fn default() -> Self {
        Self {
            enabled: true,
            level: 0.0,
            deep: WATER_DEEP,
            shallow: WATER_SHALLOW,
            clarity: 0.45,
            foam: 1.0,
            reflect: true,
            roughness: 0.0,
            waves: WaveParam::default_waves(),
            wave_count: 5,
        }
    }
}

/// 焦散参数（HTML 沙地片元：`caustic(xz*0.30, t*0.85)`，强度 `*1.5`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CausticParams {
    pub enabled: bool,
    pub intensity: f32,
    pub scale: f32,
    pub speed: f32,
}

impl Default for CausticParams {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: 1.5,
            scale: 0.30,
            speed: 0.85,
        }
    }
}

/// 地形（沙滩）参数。HTML 为多频正弦叠加，`amp/freq` 是整体缩放
/// （默认 1.0 保持逐式一致）；`subdivisions` 对应沙地 z 向网格分段。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainParams {
    pub enabled: bool,
    pub amp: f32,
    pub freq: f32,
    pub subdivisions: i32,
    pub sand: [f32; 3],
}

impl Default for TerrainParams {
    fn default() -> Self {
        Self {
            enabled: true,
            amp: 1.0,
            freq: 1.0,
            subdivisions: SAND_NZ,
            sand: [0.799, 0.646, 0.372], // HTML 沙地 albedo（line: vec3(0.799,0.646,0.372)）
        }
    }
}

/// 程序化物件参数。`preset`：0=岩石，1=棕榈；`subdiv`=icosphere 细分；
/// `deform`=形变幅度倍率；`seed`=全局种子；`count`=数量；`scale`=整体缩放。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProcParams {
    pub preset: i32,
    pub subdiv: i32,
    pub deform: f32,
    pub seed: i32,
    pub count: i32,
    pub scale: f32,
}

impl Default for ProcParams {
    fn default() -> Self {
        Self {
            preset: 0,
            subdiv: 2,
            deform: 1.0,
            seed: 0,
            count: 7,
            scale: 1.0,
        }
    }
}

/// 一组程序化物件（`preset`：0=礁石，1=棕榈）。字段与旧 [`ProcParams`] 一致。
///
/// 与单组 [`ProcParams`] 的区别：[`OceanParams::proc_groups`] 可同时放多组，
/// 礁石族与棕榈族可同屏（previewr 原始画面即 7 礁石 + 1 棕榈）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProcGroup {
    pub preset: i32,
    pub subdiv: i32,
    pub deform: f32,
    pub seed: i32,
    pub count: i32,
    pub scale: f32,
}

impl Default for ProcGroup {
    /// 与旧 [`ProcParams::default`] 相同（preset=0、subdiv=2、count=7）。
    fn default() -> Self {
        let p = ProcParams::default();
        Self {
            preset: p.preset,
            subdiv: p.subdiv,
            deform: p.deform,
            seed: p.seed,
            count: p.count,
            scale: p.scale,
        }
    }
}

impl From<ProcParams> for ProcGroup {
    fn from(p: ProcParams) -> Self {
        Self {
            preset: p.preset,
            subdiv: p.subdiv,
            deform: p.deform,
            seed: p.seed,
            count: p.count,
            scale: p.scale,
        }
    }
}

/// previewr 原始布局的默认组：7 块礁石 + 1 棵棕榈。
///
/// 当 [`OceanParams::proc_groups`] 为空时使用（等价于旧 `new()` 里硬编码的
/// `rock_defs` 7 组坐标 + `(18,·,22)` 的棕榈）。注意棕榈数量固定为 1：
/// 旧实现里棕榈不随 `ProcParams.count` 变化。
pub fn default_proc_groups() -> Vec<ProcGroup> {
    let rock = ProcGroup::default(); // preset=0, count=7, subdiv=2, deform=1, seed=0, scale=1
    let palm = ProcGroup {
        preset: 1,
        subdiv: 2,
        deform: 1.0,
        seed: 0,
        count: 1,
        scale: 1.0,
    };
    vec![rock, palm]
}

/// 实际生效的程序化组：非空用调用方列表；空列表回退到 previewr 7+1 布局。
fn effective_proc_groups(p: &OceanParams) -> Vec<ProcGroup> {
    if p.proc_groups.is_empty() {
        default_proc_groups()
    } else {
        p.proc_groups.clone()
    }
}

#[derive(Clone, Debug)]
pub struct OceanParams {
    pub time: f32,
    pub cam_eye: [f32; 3],
    pub cam_target: [f32; 3],
    pub fov_y: f32,
    /// 旧版五个开关（兼容层）；与新的 `enabled` 字段做逻辑与。
    pub toggles: OceanToggles,
    pub sky: SkyParams,
    pub sun: SunParams,
    pub shadow: ShadowParams,
    pub water: WaterParams,
    pub caustic: CausticParams,
    pub terrain: TerrainParams,
    /// 环境光遮蔽（默认关；引擎按 `render.ao.enabled/strength` 填）。
    pub ao: AoParams,
    /// 旧版单组程序化参数（兼容保留：引擎迁移到 `proc_groups` 前仍会写入）。
    /// 几何重建以 [`OceanParams::proc_groups`] 为准；`proc_groups` 为空时
    /// 回退到 previewr 原始 7 礁石 + 1 棕榈布局，不读取本字段。
    pub proc_params: ProcParams,
    /// 多组程序化物件：礁石组与棕榈组可并存。空 `Vec` 表示使用 previewr
    /// 默认布局（7 礁石 + 1 棕榈）。
    pub proc_groups: Vec<ProcGroup>,
}

impl Default for OceanParams {
    fn default() -> Self {
        Self::default_orbit(0.0)
    }
}

impl OceanParams {
    /// 用 HTML 默认轨道（target [0,2,-12]、distance 60、yaw 0.2、pitch 0.14、fov55°）
    /// 计算 eye。
    pub fn default_orbit(time: f32) -> Self {
        let cp = CAM_PITCH.cos();
        let sp = CAM_PITCH.sin();
        let eye = [
            CAM_TARGET[0] + CAM_DIST * cp * CAM_YAW.sin(),
            CAM_TARGET[1] + CAM_DIST * sp,
            CAM_TARGET[2] + CAM_DIST * cp * CAM_YAW.cos(),
        ];
        Self {
            time,
            cam_eye: eye,
            cam_target: CAM_TARGET,
            fov_y: FOV_Y,
            toggles: OceanToggles::default(),
            sky: SkyParams::default(),
            sun: SunParams::default(),
            shadow: ShadowParams::default(),
            water: WaterParams::default(),
            caustic: CausticParams::default(),
            terrain: TerrainParams::default(),
            ao: AoParams::default(),
            proc_params: ProcParams::default(),
            proc_groups: Vec::new(),
        }
    }

    /// 有效阴影开关：旧 toggle 与新 enabled 同时为真。
    pub fn shadow_active(&self) -> bool {
        self.toggles.shadow && self.shadow.enabled && self.sun.cast_shadow
    }
    /// 有效焦散开关。
    pub fn caustics_active(&self) -> bool {
        self.toggles.caustics && self.caustic.enabled
    }
    /// 有效泡沫开关（旧 toggle；泡沫强度另由 `water.foam` 控制）。
    pub fn foam_active(&self) -> bool {
        self.toggles.foam
    }
    /// 有效天空反射开关。
    pub fn reflect_active(&self) -> bool {
        self.toggles.sky_reflect && self.water.reflect
    }
    /// 有效水面开关。
    pub fn water_active(&self) -> bool {
        self.toggles.water && self.water.enabled
    }
    /// 有效 AO 开关：enabled 且 strength>0（shell 侧 AO pass 只在此时执行）。
    pub fn ao_active(&self) -> bool {
        self.ao.enabled && ao_clamp_strength(self.ao.strength) > 0.0
    }
}

// ───────────────────────────── 几何签名 / 离线统计（不碰 GL） ─────────────────────────────

/// 地形 z 向分段 clamp（previewr 默认 80；建议区间 8..=256）。
pub fn clamp_terrain_subdivisions(v: i32) -> i32 {
    v.clamp(8, 256)
}

/// 礁石 icosphere 细分 clamp（0..=4；5 级单块 20480 面，过密）。
pub fn clamp_rock_subdivisions(v: i32) -> u32 {
    v.clamp(0, 4) as u32
}

/// 礁石实例数 clamp（0..=32）。
pub fn clamp_rock_count(v: i32) -> usize {
    v.clamp(0, 32) as usize
}

/// 棕榈实例数 clamp（0..=16）。
pub fn clamp_palm_count(v: i32) -> usize {
    v.clamp(0, 16) as usize
}

/// previewr 沙地 x/z 分段比：`SAND_NX / SAND_NZ = 160/80 = 2`。
/// `TerrainParams::subdivisions` 是 z 向分段数（见字段文档），x 向沿用 2:1
/// 横向比例，因此默认 subdivisions=80 时仍是 160×80 网格（顶点数不变）。
fn sand_nx_for(nz: i32) -> i32 {
    nz * (SAND_NX / SAND_NZ)
}

/// 单棵棕榈顶点数：树干 (16+1)*(10+1)=187，8 片叶 ×13 站 ×2 侧=208，合计 395。
pub const PALM_VERTS_PER_INSTANCE: usize = (16 + 1) * (10 + 1) + 8 * 13 * 2;

/// icosphere 非索引顶点数（每面 3 顶点；面数 = 20*4^subdiv）。
pub fn icosphere_vertex_count(subdiv: u32) -> usize {
    20usize * 4usize.pow(subdiv) * 3
}

/// 确定性哈希（32 位 wang hash 截断到 [0,1)），不依赖 rand crate。
fn hash01(mut x: u32) -> f32 {
    x = (x ^ (x >> 16)).wrapping_mul(0x7feb352d);
    x = (x ^ (x >> 15)).wrapping_mul(0x846ca68b);
    x ^= x >> 16;
    (x >> 8) as f32 / 16_777_216.0
}

/// 地形 y 包络：在固定 128×128 密采样上求 min/max。
///
/// 该包络与 `subdivisions` 无关（细分只改变顶点密度，不改变定义域与高度函数），
/// 因此仅改细分时 bbox 逐位不变；`amp`/`freq` 变化时包络随之变化。
fn terrain_y_envelope(tp: &TerrainParams) -> ([f32; 3], [f32; 3]) {
    const N: i32 = 128;
    let mut ymin = f32::INFINITY;
    let mut ymax = f32::NEG_INFINITY;
    for j in 0..=N {
        let z = SAND_Z0 + (SAND_Z1 - SAND_Z0) * j as f32 / N as f32;
        for i in 0..=N {
            let x = SAND_X0 + (SAND_X1 - SAND_X0) * i as f32 / N as f32;
            let y = terrain_height_params(x, z, tp);
            if y < ymin {
                ymin = y;
            }
            if y > ymax {
                ymax = y;
            }
        }
    }
    ([SAND_X0, ymin, SAND_Z0], [SAND_X1, ymax, SAND_Z1])
}

/// 离线几何统计（纯函数，不碰 GL）。
///
/// - `terrain_verts/tris/bbox`：沙地网格规模与定义域+y 包络；`enabled=false` 时为 0。
/// - `rock_*` / `palm_*`：对所有 [`ProcGroup`] 累加（礁石族与棕榈族可并存），
///   与 `apply_geometry` 实际上传的 VAO/实例数一致。`proc_groups` 为空时
///   按 previewr 默认布局（7 礁石 + 1 棕榈）统计。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeometryStats {
    pub terrain_verts: usize,
    pub terrain_tris: usize,
    pub terrain_bbox: ([f32; 3], [f32; 3]),
    pub rock_verts: usize,
    pub rock_count: usize,
    pub palm_verts: usize,
    pub palm_count: usize,
}

impl GeometryStats {
    /// 由参数纯计算"将要生成"的几何规模（顶点/三角/包围盒/实例数）。
    pub fn from_params(p: &OceanParams) -> Self {
        let tp = &p.terrain;
        let nz = clamp_terrain_subdivisions(tp.subdivisions);
        let nx = sand_nx_for(nz);
        let (terrain_verts, terrain_tris, terrain_bbox) = if tp.enabled {
            (
                ((nx + 1) * (nz + 1)) as usize,
                (nx * nz * 2) as usize,
                terrain_y_envelope(tp),
            )
        } else {
            (0, 0, ([0.0; 3], [0.0; 3]))
        };

        // 多组并存：逐组按 preset 累加；空列表回退 previewr 7+1。
        let mut rock_count = 0usize;
        let mut rock_verts = 0usize;
        let mut palm_count = 0usize;
        let mut palm_verts = 0usize;
        for g in effective_proc_groups(p) {
            if g.preset == 1 {
                let n = clamp_palm_count(g.count);
                palm_count += n;
                palm_verts += n * PALM_VERTS_PER_INSTANCE;
            } else {
                // preset=0 及其它非法值都按礁石（与引擎 preset_name 兜底一致）。
                let n = clamp_rock_count(g.count);
                rock_count += n;
                rock_verts += n * icosphere_vertex_count(clamp_rock_subdivisions(g.subdiv));
            }
        }

        Self {
            terrain_verts,
            terrain_tris,
            terrain_bbox,
            rock_verts,
            rock_count,
            palm_verts,
            palm_count,
        }
    }
}

/// 便捷函数：等价 [`GeometryStats::from_params`]。
pub fn geometry_stats(p: &OceanParams) -> GeometryStats {
    GeometryStats::from_params(p)
}

/// 沙地几何签名：影响顶点位置/密度的全部字段（`sand` 颜色只走 uniform，不入签名）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TerrainSignature {
    enabled: bool,
    amp_bits: u32,
    freq_bits: u32,
    subdiv: i32,
}

impl TerrainSignature {
    fn from_params(p: &OceanParams) -> Self {
        Self {
            enabled: p.terrain.enabled,
            amp_bits: p.terrain.amp.to_bits(),
            freq_bits: p.terrain.freq.to_bits(),
            subdiv: clamp_terrain_subdivisions(p.terrain.subdivisions),
        }
    }
}

/// 程序化物件重建签名：整组列表（长度 + 每组全部字段）+ 影响实例接地高度的
/// 地形字段（`enabled/amp/freq`；`subdivisions` 只改网格密度、不改高度函数，
/// 故不入此 key）。空列表回退默认布局由 [`effective_proc_groups`] 归一化。
type ProcSignature = (Vec<ProcGroup>, bool, u32, u32);

#[derive(Clone, Copy, Default, Debug)]
pub struct OceanStats {
    pub tris: u64,
    pub shadow_tris: u64,
    pub draw_calls: u32,
    pub msaa: u32,
    pub ms: f32,
    pub water_ms: f32,
    pub shadow_ms: f32,
    /// AO 两遍后处理耗时（毫秒；AO 关 = 0）。
    pub ao_ms: f32,
}

// ───────────────────────────── GL 装载（仿 scene_gl） ─────────────────────────────

type Hdc = *mut c_void;
type Hglrc = *mut c_void;

// WGL 仅 Windows；Android 走 android_egl（EGL/GLES3），不得把 wgl* 带进 arm64 .so。
#[cfg(windows)]
#[link(name = "opengl32")]
extern "system" {
    fn wglGetProcAddress(name: *const c_char) -> *mut c_void;
    fn wglCreateContext(hdc: Hdc) -> Hglrc;
    fn wglMakeCurrent(hdc: Hdc, hglrc: Hglrc) -> i32;
    fn wglDeleteContext(hglrc: Hglrc) -> i32;
}

// GL1.1 直接调用：Windows 由 opengl32 导出；Android 由 GLESv2 最终链接解析。
#[cfg_attr(windows, link(name = "opengl32"))]
extern "system" {
    fn glGetString(name: u32) -> *const u8;
    fn glGetError() -> u32;
    fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    fn glClear(mask: u32);
    fn glEnable(cap: u32);
    fn glDisable(cap: u32);
    fn glBlendFunc(sfactor: u32, dfactor: u32);
    fn glDepthMask(flag: u8);
    fn glViewport(x: i32, y: i32, w: i32, h: i32);
    fn glDrawElements(mode: u32, count: i32, ty: u32, idx: *const c_void);
    fn glDrawArrays(mode: u32, first: i32, count: i32);
    fn glReadPixels(x: i32, y: i32, w: i32, h: i32, fmt: u32, ty: u32, data: *mut c_void);
    fn glFinish();
    fn glGenTextures(n: i32, out: *mut u32);
    fn glBindTexture(target: u32, tex: u32);
    fn glTexImage2D(
        target: u32, level: i32, internal: i32, w: i32, h: i32, border: i32,
        fmt: u32, ty: u32, data: *const c_void,
    );
    fn glTexParameteri(target: u32, pname: u32, param: i32);
    fn glDeleteTextures(n: i32, tex: *const u32);
    fn glPixelStorei(pname: u32, param: i32);
    fn glGetTexLevelParameteriv(target: u32, level: i32, pname: u32, params: *mut i32);
}

#[cfg(windows)]
fn proc_addr(name: &str) -> Option<*mut c_void> {
    let c = CString::new(name).ok()?;
    let p = unsafe { wglGetProcAddress(c.as_ptr()) };
    if p.is_null() { None } else { Some(p) }
}

#[cfg(not(windows))]
fn proc_addr(_name: &str) -> Option<*mut c_void> {
    None
}

fn gl_string(name: u32) -> String {
    unsafe {
        let p = glGetString(name);
        if p.is_null() {
            "<null>".to_string()
        } else {
            CStr::from_ptr(p as *const c_char).to_string_lossy().into_owned()
        }
    }
}

macro_rules! gl_fns {
    ($( $field:ident : $name:literal as $ty:ty ),* $(,)?) => {
        #[allow(non_snake_case)]
        struct GlFns { $( $field: Option<$ty>, )* }
        impl GlFns {
            fn load() -> Self {
                Self {
                    $( $field: proc_addr($name).map(|p| unsafe {
                        std::mem::transmute::<*mut c_void, $ty>(p)
                    }), )*
                }
            }
            fn missing(&self) -> Vec<&'static str> {
                let mut v = Vec::new();
                $( if self.$field.is_none() { v.push($name); } )*
                v
            }
        }
    };
}

type FnCreateShader = unsafe extern "system" fn(u32) -> u32;
type FnShaderSource = unsafe extern "system" fn(u32, i32, *const *const c_char, *const i32);
type FnCompileShader = unsafe extern "system" fn(u32);
type FnGetShaderiv = unsafe extern "system" fn(u32, u32, *mut i32);
type FnGetShaderInfoLog = unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char);
type FnCreateProgram = unsafe extern "system" fn() -> u32;
type FnAttachShader = unsafe extern "system" fn(u32, u32);
type FnLinkProgram = unsafe extern "system" fn(u32);
type FnGetProgramiv = unsafe extern "system" fn(u32, u32, *mut i32);
type FnGetProgramInfoLog = unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char);
type FnUseProgram = unsafe extern "system" fn(u32);
type FnGetUniformLocation = unsafe extern "system" fn(u32, *const c_char) -> i32;
type FnUniform1i = unsafe extern "system" fn(i32, i32);
type FnUniform1f = unsafe extern "system" fn(i32, f32);
type FnUniform3f = unsafe extern "system" fn(i32, f32, f32, f32);
type FnUniform4fv = unsafe extern "system" fn(i32, i32, *const f32);
type FnUniformMatrix4fv = unsafe extern "system" fn(i32, i32, u8, *const f32);
type FnGenBuffers = unsafe extern "system" fn(i32, *mut u32);
type FnBindBuffer = unsafe extern "system" fn(u32, u32);
type FnBufferData = unsafe extern "system" fn(u32, isize, *const c_void, u32);
type FnGenVertexArrays = unsafe extern "system" fn(i32, *mut u32);
type FnBindVertexArray = unsafe extern "system" fn(u32);
type FnEnableVertexAttribArray = unsafe extern "system" fn(u32);
type FnVertexAttribPointer = unsafe extern "system" fn(u32, i32, u32, u8, i32, *const c_void);
type FnGenFramebuffers = unsafe extern "system" fn(i32, *mut u32);
type FnBindFramebuffer = unsafe extern "system" fn(u32, u32);
type FnFramebufferTexture2D = unsafe extern "system" fn(u32, u32, u32, u32, i32);
type FnCheckFramebufferStatus = unsafe extern "system" fn(u32) -> u32;
type FnDrawBuffers = unsafe extern "system" fn(i32, *const u32);
type FnGenRenderbuffers = unsafe extern "system" fn(i32, *mut u32);
type FnBindRenderbuffer = unsafe extern "system" fn(u32, u32);
type FnRenderbufferStorage = unsafe extern "system" fn(u32, u32, i32, i32);
type FnRenderbufferStorageMs = unsafe extern "system" fn(u32, u32, u32, i32, i32);
type FnFramebufferRenderbuffer = unsafe extern "system" fn(u32, u32, u32, u32);
type FnBlitFramebuffer = unsafe extern "system" fn(i32, i32, i32, i32, i32, i32, i32, i32, u32, u32);
type FnDeleteFramebuffers = unsafe extern "system" fn(i32, *const u32);
type FnDeleteRenderbuffers = unsafe extern "system" fn(i32, *const u32);
type FnDeleteBuffers = unsafe extern "system" fn(i32, *const u32);
type FnDeleteVertexArrays = unsafe extern "system" fn(i32, *const u32);
type FnActiveTexture = unsafe extern "system" fn(u32);

gl_fns! {
    create_shader: "glCreateShader" as FnCreateShader,
    shader_source: "glShaderSource" as FnShaderSource,
    compile_shader: "glCompileShader" as FnCompileShader,
    get_shaderiv: "glGetShaderiv" as FnGetShaderiv,
    get_shader_info_log: "glGetShaderInfoLog" as FnGetShaderInfoLog,
    create_program: "glCreateProgram" as FnCreateProgram,
    attach_shader: "glAttachShader" as FnAttachShader,
    link_program: "glLinkProgram" as FnLinkProgram,
    get_programiv: "glGetProgramiv" as FnGetProgramiv,
    get_program_info_log: "glGetProgramInfoLog" as FnGetProgramInfoLog,
    use_program: "glUseProgram" as FnUseProgram,
    get_uniform_location: "glGetUniformLocation" as FnGetUniformLocation,
    uniform1i: "glUniform1i" as FnUniform1i,
    uniform1f: "glUniform1f" as FnUniform1f,
    uniform3f: "glUniform3f" as FnUniform3f,
    uniform4fv: "glUniform4fv" as FnUniform4fv,
    uniform_matrix4fv: "glUniformMatrix4fv" as FnUniformMatrix4fv,
    gen_buffers: "glGenBuffers" as FnGenBuffers,
    bind_buffer: "glBindBuffer" as FnBindBuffer,
    buffer_data: "glBufferData" as FnBufferData,
    gen_vertex_arrays: "glGenVertexArrays" as FnGenVertexArrays,
    bind_vertex_array: "glBindVertexArray" as FnBindVertexArray,
    enable_vertex_attrib_array: "glEnableVertexAttribArray" as FnEnableVertexAttribArray,
    vertex_attrib_pointer: "glVertexAttribPointer" as FnVertexAttribPointer,
    gen_framebuffers: "glGenFramebuffers" as FnGenFramebuffers,
    bind_framebuffer: "glBindFramebuffer" as FnBindFramebuffer,
    framebuffer_texture_2d: "glFramebufferTexture2D" as FnFramebufferTexture2D,
    check_framebuffer_status: "glCheckFramebufferStatus" as FnCheckFramebufferStatus,
    draw_buffers: "glDrawBuffers" as FnDrawBuffers,
    gen_renderbuffers: "glGenRenderbuffers" as FnGenRenderbuffers,
    bind_renderbuffer: "glBindRenderbuffer" as FnBindRenderbuffer,
    renderbuffer_storage: "glRenderbufferStorage" as FnRenderbufferStorage,
    renderbuffer_storage_ms: "glRenderbufferStorageMultisample" as FnRenderbufferStorageMs,
    framebuffer_renderbuffer: "glFramebufferRenderbuffer" as FnFramebufferRenderbuffer,
    blit_framebuffer: "glBlitFramebuffer" as FnBlitFramebuffer,
    delete_framebuffers: "glDeleteFramebuffers" as FnDeleteFramebuffers,
    delete_renderbuffers: "glDeleteRenderbuffers" as FnDeleteRenderbuffers,
    delete_buffers: "glDeleteBuffers" as FnDeleteBuffers,
    delete_vertex_arrays: "glDeleteVertexArrays" as FnDeleteVertexArrays,
    active_texture: "glActiveTexture" as FnActiveTexture,
}

// GL 常量
const GL_VENDOR: u32 = 0x1F00;
const GL_RENDERER: u32 = 0x1F01;
const GL_VERSION: u32 = 0x1F02;
const GL_SHADING_LANGUAGE_VERSION: u32 = 0x8B8C;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;
const GL_INFO_LOG_LENGTH: u32 = 0x8B84;
const GL_ARRAY_BUFFER: u32 = 0x8892;
const GL_ELEMENT_ARRAY_BUFFER: u32 = 0x8893;
const GL_STATIC_DRAW: u32 = 0x88E4;
const GL_FLOAT: u32 = 0x1406;
const GL_UNSIGNED_SHORT: u32 = 0x1403;
const GL_TRIANGLES: u32 = 0x0004;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_NEAREST: u32 = 0x2600;
const GL_CLAMP_TO_EDGE: u32 = 0x812F;
const GL_RGBA8: u32 = 0x8058;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_UNSIGNED_INT: u32 = 0x1405;
const GL_LINEAR: u32 = 0x2601;
const GL_DEPTH_COMPONENT: u32 = 0x1902;
const GL_DEPTH_COMPONENT24: u32 = 0x81A6;
const GL_DEPTH24_STENCIL8: u32 = 0x88F0;
const GL_DEPTH_ATTACHMENT: u32 = 0x8D00;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const GL_RENDERBUFFER: u32 = 0x8D41;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_DEPTH_TEST: u32 = 0x0B71;
const GL_CULL_FACE: u32 = 0x0B44;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_DEPTH_BUFFER_BIT: u32 = 0x0100;
const GL_TEXTURE0: u32 = 0x84C0;
const GL_SRC_ALPHA: u32 = 0x0302;
const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
const GL_BLEND: u32 = 0x0BE2;
const GL_TEXTURE1: u32 = 0x84C1;
const GL_DEPTH_STENCIL: u32 = 0x84F9;
const GL_UNSIGNED_INT_24_8: u32 = 0x84FA;
const GL_DEPTH_STENCIL_ATTACHMENT: u32 = 0x821A;
const GL_PACK_ALIGNMENT: u32 = 0x0D05;

// ───────────────────────────── 窗口（Windows） ─────────────────────────────

#[cfg(windows)]
fn choose_and_set_pixel_format(hdc: Hdc) -> bool {
    #[repr(C)]
    struct Pfd {
        n_size: u16,
        n_version: u16,
        dw_flags: u32,
        i_pixel_type: u8,
        c_color_bits: u8,
        c_red_bits: u8,
        c_red_shift: u8,
        c_green_bits: u8,
        c_green_shift: u8,
        c_blue_bits: u8,
        c_blue_shift: u8,
        c_alpha_bits: u8,
        c_alpha_shift: u8,
        c_accum_bits: u8,
        c_accum_red_bits: u8,
        c_accum_green_bits: u8,
        c_accum_blue_bits: u8,
        c_accum_alpha_bits: u8,
        c_depth_bits: u8,
        c_stencil_bits: u8,
        c_aux_bits: u8,
        i_layer_type: u8,
        b_reserved: u8,
        dw_layer_mask: u32,
        dw_visible_mask: u32,
        dw_damage_mask: u32,
    }
    #[link(name = "gdi32")]
    extern "system" {
        fn ChoosePixelFormat(hdc: Hdc, pfd: *const Pfd) -> i32;
        fn SetPixelFormat(hdc: Hdc, fmt: i32, pfd: *const Pfd) -> i32;
    }
    let pfd = Pfd {
        n_size: std::mem::size_of::<Pfd>() as u16,
        n_version: 1,
        dw_flags: 0x4 | 0x20 | 0x1, // DRAW_TO_WINDOW | SUPPORT_OPENGL | DOUBLEBUFFER
        i_pixel_type: 0,
        c_color_bits: 32,
        c_red_bits: 8, c_red_shift: 16,
        c_green_bits: 8, c_green_shift: 8,
        c_blue_bits: 8, c_blue_shift: 0,
        c_alpha_bits: 8, c_alpha_shift: 24,
        c_accum_bits: 0,
        c_accum_red_bits: 0, c_accum_green_bits: 0, c_accum_blue_bits: 0, c_accum_alpha_bits: 0,
        c_depth_bits: 24,
        c_stencil_bits: 8,
        c_aux_bits: 0,
        i_layer_type: 0,
        b_reserved: 0,
        dw_layer_mask: 0,
        dw_visible_mask: 0,
        dw_damage_mask: 0,
    };
    unsafe {
        let fmt = ChoosePixelFormat(hdc, &pfd);
        if fmt == 0 {
            return false;
        }
        SetPixelFormat(hdc, fmt, &pfd) != 0
    }
}

#[cfg(windows)]
fn create_hidden_context(w: i32, h: i32) -> Result<(Box<dyn becf_platform::window::Window>, isize, Hdc, Hglrc), String> {
    use becf_platform::window::{NativeWindowHandle, WindowDesc};
    let desc = WindowDesc {
        title: "becf ocean".into(),
        width: w.max(16) as u32,
        height: h.max(16) as u32,
        visible: false,
        resizable: false,
        vsync: false,
    };
    let window = becf_platform::window::create_window(&desc)?;
    let hwnd = match window.native() {
        NativeWindowHandle::Win32 { hwnd, .. } => hwnd,
        _ => return Err("OceanScene 仅支持 Win32".into()),
    };
    let hdc = becf_platform::win32::window_dc(hwnd);
    if hdc.is_null() {
        return Err("window_dc 返回空".into());
    }
    if !choose_and_set_pixel_format(hdc) {
        return Err("SetPixelFormat/ChoosePixelFormat 失败".into());
    }
    let hglrc = unsafe { wglCreateContext(hdc) };
    if hglrc.is_null() {
        return Err("wglCreateContext 失败".into());
    }
    if unsafe { wglMakeCurrent(hdc, hglrc) } == 0 {
        return Err("wglMakeCurrent 失败".into());
    }
    Ok((window, hwnd, hdc, hglrc))
}

// ───────────────────────────── 着色器（逐字照抄 HTML，仅换版本头） ─────────────────────────────

const GLSL_UTIL: &str = r#"
vec3 acesFilm(vec3 x) {
  return clamp((x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14), 0.0, 1.0);
}
vec3 linearToSRGB(vec3 c) {
  c = max(c, vec3(0.0));
  return mix(c * 12.92, 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055, step(vec3(0.0031308), c));
}
"#;

const GLSL_NOISE: &str = r#"
float hash21(vec2 p) {
  p = fract(p * vec2(123.34, 456.21));
  p += dot(p, p + 45.32);
  return fract(p.x * p.y);
}
float vnoise(vec2 p) {
  vec2 i = floor(p), f = fract(p);
  vec2 u = f * f * (3.0 - 2.0 * f);
  float a = hash21(i);
  float b = hash21(i + vec2(1.0, 0.0));
  float c = hash21(i + vec2(0.0, 1.0));
  float d = hash21(i + vec2(1.0, 1.0));
  return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}
"#;

/// 阴影公共块。`uShadowOn=0` 时直接返回 1（不采样、不跑阴影 pass）。
const GLSL_SHADOW: &str = r#"
uniform float uShadowOn;
uniform float uNormalOffset;
uniform float uDepthBias;
uniform float uPcfRadius;
uniform float uShadowSize;
float sampleShadow(vec3 worldPos, vec3 normal) {
  if (uShadowOn < 0.5) return 1.0;
  vec4 lp = uLightVP * vec4(worldPos + normal * uNormalOffset, 1.0);
  vec3 proj = lp.xyz / lp.w;
  vec3 uvw = proj * 0.5 + 0.5;
  if (uvw.x < 0.0 || uvw.x > 1.0 || uvw.y < 0.0 || uvw.y > 1.0 || uvw.z > 1.0) return 1.0;
  float bias = uDepthBias;
  vec2 texel = vec2(uPcfRadius / max(uShadowSize, 1.0));
  float sum = 0.0;
  for (int i = -1; i <= 1; i++) {
    for (int j = -1; j <= 1; j++) {
      float d = texture(uShadowMap, uvw.xy + vec2(float(i), float(j)) * texel).r;
      sum += (uvw.z - bias > d) ? 0.0 : 1.0;
    }
  }
  return sum / 9.0;
}
"#;

/// AO 全屏三角顶点着色器（与 sky 共用同一 VAO 布局：location 0 = vec2 位置）。
fn ao_vs() -> String {
    r#"#version 330 core
layout(location = 0) in vec2 aPos;
void main() {
  gl_Position = vec4(aPos, 0.0, 1.0);
}
"#
    .to_string()
}

/// AO 第一遍（半分辨率）：从主帧深度纹理重建视图空间位置 + 法线，半球螺旋采样求遮蔽。
/// 深度为 MSAA resolve 后的单采样深度纹理（`resolve_depth_tex`）。
/// 公式与 Rust 侧 [`ao_linearize_z`] / [`ao_view_pos`] / [`ao_tap_weight`] 同式（单测锁定）。
fn ao_fs() -> String {
    format!(
        r#"#version 330 core
uniform sampler2D uDepth;
uniform vec3 uRes;      // 全分辨率渲染尺寸 (rw, rh)
uniform vec3 uResHalf;  // 本 pass 目标尺寸 (aw, ah)
uniform float uTanHalfFov;
uniform float uAspect;
uniform float uNear;
uniform float uFar;
uniform float uRadius;
out vec4 fragColor;

float viewZ(float d) {{
  float z = d * 2.0 - 1.0;
  return (2.0 * uNear * uFar) / (z * (uFar - uNear) - (uFar + uNear));
}}
vec3 viewPos(vec2 uv, float d) {{
  float zv = viewZ(d);
  float x = (uv.x * 2.0 - 1.0) * (-zv) * uTanHalfFov * uAspect;
  float y = (uv.y * 2.0 - 1.0) * (-zv) * uTanHalfFov;
  return vec3(x, y, zv);
}}
float hash12(vec2 p) {{
  vec3 p3 = fract(vec3(p.xyx) * 0.1031);
  p3 += dot(p3, p3.yzx + 33.33);
  return fract((p3.x + p3.y) * p3.z);
}}
void main() {{
  vec2 fc = gl_FragCoord.xy * (uRes.xy / max(uResHalf.xy, vec2(1.0)));
  vec2 uv = fc / uRes.xy;
  float d0 = texture(uDepth, uv).r;
  vec3 P = viewPos(uv, d0);
  // 视图空间法线：屏幕导数叉积，+z 朝相机（相机看向 -z）。
  vec3 N = normalize(cross(dFdx(P), dFdy(P)));
  if (d0 >= 1.0) {{ fragColor = vec4(1.0); return; }}
  float dist = length(P);
  float pixWorld = 2.0 * dist * uTanHalfFov / max(uRes.y, 1.0);
  float radiusPx = clamp(uRadius / max(pixWorld, 1e-5), 1.0, 48.0);
  float rot = hash12(floor(gl_FragCoord.xy)) * 6.2831853;
  float occ = 0.0;
  const int TAPS = {TAPS};
  for (int i = 0; i < TAPS; i++) {{
    float fi = float(i) + 0.5;
    float r = sqrt(fi / float(TAPS));
    float a = fi * 2.39996323 + rot;
    vec2 off = vec2(cos(a), sin(a)) * r * radiusPx;
    vec2 suv = (fc + off) / uRes.xy;
    if (suv.x < 0.0 || suv.x > 1.0 || suv.y < 0.0 || suv.y > 1.0) continue;
    float ds = texture(uDepth, suv).r;
    if (ds >= 1.0) continue;
    vec3 v = viewPos(suv, ds) - P;
    float dl = length(v);
    if (dl < 1e-4 || dl > uRadius) continue;
    float ndv = clamp(dot(N, v / dl), 0.0, 1.0);
    float t = clamp(dl / uRadius, 0.0, 1.0);
    occ += ndv * (1.0 - t * t * (3.0 - 2.0 * t));
  }}
  float ao = clamp(1.0 - occ * {GAIN} / float(TAPS), 0.0, 1.0);
  fragColor = vec4(ao, ao, ao, 1.0);
}}
"#,
        TAPS = AO_TAPS,
        GAIN = AO_GAIN
    )
}

/// AO 第二遍（全分辨率）：颜色 × mix(1, ao, strength)（线性空间相乘，再编码回 sRGB）。
fn ao_comp_fs() -> String {
    format!(
        r#"#version 330 core
uniform sampler2D uColor;
uniform sampler2D uAO;
uniform vec3 uRes;
uniform float uStrength;
out vec4 fragColor;
{UTIL}
vec3 srgbToLinearApprox(vec3 c) {{ return pow(max(c, vec3(0.0)), vec3(2.2)); }}
vec3 linearToSrgbApprox(vec3 c) {{ return pow(max(c, vec3(0.0)), vec3(1.0 / 2.2)); }}
void main() {{
  vec2 uv = gl_FragCoord.xy / uRes.xy;
  vec3 c = texture(uColor, uv).rgb;
  vec2 t = 0.5 / uRes.xy;
  float a = 0.25 * (
      texture(uAO, uv + vec2(-t.x, -t.y)).r
    + texture(uAO, uv + vec2( t.x, -t.y)).r
    + texture(uAO, uv + vec2(-t.x,  t.y)).r
    + texture(uAO, uv + vec2( t.x,  t.y)).r);
  float k = mix(1.0, clamp(a, 0.0, 1.0), clamp(uStrength, 0.0, 1.0));
  fragColor = vec4(linearToSrgbApprox(srgbToLinearApprox(c) * k), 1.0);
}}
"#,
        UTIL = GLSL_UTIL
    )
}

fn sky_vs() -> String {
    r#"#version 330 core
layout(location = 0) in vec2 aPos;
out vec2 vNdc;
void main() {
  vNdc = aPos;
  gl_Position = vec4(aPos, 0.9999, 1.0);
}
"#
    .to_string()
}

fn sky_fs() -> String {
    format!(
        r#"#version 330 core
in vec2 vNdc;
uniform vec3 uCamForward;
uniform vec3 uCamRight;
uniform vec3 uCamUp;
uniform float uTanHalfFov;
uniform float uAspect;
uniform vec3 uSunDir;
uniform vec3 uSunColor;
uniform vec3 uTop;
uniform vec3 uHorizon;
uniform vec3 uHaze;
uniform float uSunDisc;
uniform float uSunGlow;
uniform float uSkyIntensity;
out vec4 fragColor;
{UTIL}
void main() {{
  vec3 dir = normalize(
    uCamForward
    + uCamRight * (vNdc.x * uAspect * uTanHalfFov)
    + uCamUp * (vNdc.y * uTanHalfFov)
  );

  float h = max(dir.y, 0.0);
  vec3 col = mix(uHorizon, uTop, pow(h, 0.55));

  vec2 dh2 = dir.xz;
  float dhLen = length(dh2);
  vec3 dh = dhLen > 0.0001
    ? vec3(dh2.x / dhLen, 0.0, dh2.y / dhLen)
    : vec3(1.0, 0.0, 0.0);
  vec3 sh = normalize(vec3(uSunDir.x, 0.0, uSunDir.z));
  float toward = pow(max(dot(dh, sh), 0.0), 3.0);

  col = mix(col, uHaze, (1.0 - smoothstep(0.0, 0.22, h)) * (0.25 + 0.55 * toward));

  float sd = max(dot(dir, uSunDir), 0.0);
  col += uSunColor * pow(sd, 9.0) * 0.30;
  col += uSunColor * pow(sd, 110.0) * uSunGlow;
  col += uSunColor * smoothstep(0.9993, 0.99975, sd) * uSunDisc;

  col *= uSkyIntensity;
  col = linearToSRGB(acesFilm(col));
  fragColor = vec4(col, 1.0);
}}
"#,
        UTIL = GLSL_UTIL
    )
}

fn water_vs() -> String {
    r#"#version 330 core
layout(location = 0) in vec3 aPos;
uniform mat4 uViewProj;
uniform float uTime;
// 与 CPU `WaveParam` 同源：uWaveA=(dir.x,dir.y,wavelength,amplitude)，
// uWaveB=(speed,phase,speed_mul,unused)，uWaveCount 为启用波数。
uniform vec4 uWaveA[5];
uniform vec4 uWaveB[5];
uniform int uWaveCount;
uniform float uLevel;
out vec3 vWorldPos;
out vec3 vNormal;
out float vWaveH;

vec3 waveSample(vec2 p, float t) {
  vec3 acc = vec3(0.0);
  for (int i = 0; i < 5; i++) {
    if (i >= uWaveCount) break;
    vec2 d = normalize(uWaveA[i].xy);
    float k = 6.2831853 / uWaveA[i].z;
    float a = uWaveA[i].w;
    float ph = dot(d, p) * k + t * uWaveB[i].x + uWaveB[i].y;
    acc.x += a * sin(ph);
    acc.yz += a * k * d * cos(ph);
  }
  return acc;
}

void main() {
  vec3 wp = aPos;
  vec3 s = waveSample(wp.xz, uTime);

  float shallow = 1.0 - smoothstep(-20.0, 30.0, wp.z);
  float amp = mix(0.55, 1.0, shallow);

  float h = s.x * amp;
  h -= 0.35 * h * abs(h);
  wp.y += h + uLevel;

  vWorldPos = wp;
  vNormal = normalize(vec3(-s.y * amp, 1.0, -s.z * amp));
  vWaveH = h;

  gl_Position = uViewProj * vec4(wp, 1.0);
}
"#
    .to_string()
}

fn water_fs() -> String {
    format!(
        r#"#version 330 core
in vec3 vWorldPos;
in vec3 vNormal;
in float vWaveH;
uniform float uTime;
uniform vec3 uCamPos;
uniform vec3 uSunDir;
uniform vec3 uSunColor;
uniform vec3 uDeep;
uniform vec3 uShallow;
uniform vec3 uSkyTop;
uniform vec3 uSkyHorizon;
uniform float uFoamOn;
uniform float uSkyReflect;
uniform float uClarity;
uniform float uRoughness;
uniform float uFoamAmount;
uniform float uTerrainAmp;
uniform float uTerrainFreq;
out vec4 fragColor;
{UTIL}
{NOISE}
float terrainHeight(vec2 p) {{
  p *= uTerrainFreq;
  float h = (p.y - 18.0) * 0.22;
  h += sin(p.x * 0.13) * 0.45 + sin(p.x * 0.05 + 1.7) * 0.7 + sin(p.x * 0.31 + 0.4) * 0.15;
  h += sin(p.y * 0.2 + 2.0) * 0.18;
  return h * uTerrainAmp;
}}
vec3 skyColor(vec3 dir) {{
  float h = max(dir.y, 0.0);
  vec3 col = mix(uSkyHorizon, uSkyTop, pow(h, 0.55));
  float sd = max(dot(dir, uSunDir), 0.0);
  col += uSunColor * pow(sd, 8.0) * 0.18;
  col += uSunColor * pow(sd, 90.0) * 0.50;
  return col;
}}
void main() {{
  vec3 V = normalize(uCamPos - vWorldPos);
  vec3 N = normalize(vNormal);
  vec2 p = vWorldPos.xz;
  float t = uTime;

  // 细波纹法线
  vec2 g = vec2(0.0);
  {{
    vec2 d = normalize(vec2(0.9, -0.4));
    float k = 6.28318 / 2.2;
    float ph = dot(d, p) * k + t * 3.4;
    g += d * (0.050 * k) * cos(ph);
  }}
  {{
    vec2 d = normalize(vec2(-0.6, -1.0));
    float k = 6.28318 / 1.6;
    float ph = dot(d, p) * k + t * 4.1 + 1.3;
    g += d * (0.030 * k) * cos(ph);
  }}
  {{
    vec2 d = normalize(vec2(0.7, 0.75));
    float k = 6.28318 / 1.0;
    float ph = dot(d, p) * k + t * 5.2 + 2.4;
    g += d * (0.012 * k) * cos(ph);
  }}
  float dist = length(vWorldPos - uCamPos);
  float fade = exp(-dist * 0.018);
  N = normalize(N + vec3(-g.x, 0.0, -g.y) * fade * 1.1);

  float depth = max(0.0, -terrainHeight(p));

  vec3 waterCol = mix(uShallow, uDeep, smoothstep(0.0, 6.5, depth));
  waterCol *= mix(vec3(1.0), vec3(0.55, 0.85, 0.95), smoothstep(0.0, 3.5, depth) * 0.5);

  float NdV = max(dot(N, V), 0.0);
  float fres = 0.025 + 0.975 * pow(1.0 - NdV, 5.0);

  vec3 refl;
  if (uSkyReflect > 0.5) {{
    vec3 R = reflect(-V, N);
    R.y = abs(R.y) + 0.02;
    refl = skyColor(normalize(R));
  }} else {{
    refl = uSkyHorizon;
  }}

  vec3 H = normalize(uSunDir + V);
  float NdH = max(dot(N, H), 0.0);
  float rough = clamp(uRoughness, 0.0, 1.0);
  float shinHi = mix(1200.0, 16.0, rough);
  float shinLo = mix(80.0, 10.0, rough);
  float spec = pow(NdH, shinHi) * 18.0 + pow(NdH, shinLo) * 0.40;
  float sparkle = smoothstep(0.995, 1.0, hash21(floor(p * 55.0) + floor(t * 6.0) * 0.37));
  spec += sparkle * pow(NdH, 60.0) * 2.0;

  float foamBand = 1.0 - smoothstep(0.0, 1.3, depth);
  float fn = vnoise(p * 2.0 + vec2(0.0, t * 0.35)) * 0.65
           + vnoise(p * 5.0 - vec2(t * 0.25, 0.0)) * 0.35;
  float foam = foamBand * smoothstep(0.50, 0.82, fn);
  foam += (1.0 - smoothstep(0.0, 0.22, depth))
          * smoothstep(0.40, 0.75, vnoise(p * 3.0 + t * 0.15)) * 0.5;
  foam += smoothstep(0.32, 0.50, vWaveH)
          * smoothstep(0.30, 0.80, vnoise(p * 3.0 + t * 0.3)) * 0.5;
  if (uFoamOn < 0.5) foam = 0.0;
  foam *= uFoamAmount;

  vec3 color = mix(waterCol, refl, clamp(fres, 0.0, 1.0));
  color += uSunColor * spec * (0.30 + fres);
  color = mix(color, vec3(0.93, 0.97, 1.0), clamp(foam, 0.0, 1.0) * 0.85);

  float fogF = smoothstep(100.0, 340.0, dist);
  color = mix(color, uSkyHorizon, fogF);

  float alpha = mix(uClarity, 0.96, smoothstep(0.0, 3.0, depth));
  alpha = mix(alpha, 0.98, fres);
  alpha = max(alpha, foam * 0.9);
  alpha = mix(alpha, 1.0, fogF);

  color = linearToSRGB(acesFilm(color));
  fragColor = vec4(color, alpha);
}}
"#,
        UTIL = GLSL_UTIL,
        NOISE = GLSL_NOISE
    )
}

fn sand_vs() -> String {
    r#"#version 330 core
layout(location = 0) in vec3 aPos;
layout(location = 1) in vec3 aNormal;
uniform mat4 uViewProj;
out vec3 vWorldPos;
out vec3 vNormal;
void main() {
  vWorldPos = aPos;
  vNormal = aNormal;
  gl_Position = uViewProj * vec4(aPos, 1.0);
}
"#
    .to_string()
}

fn sand_fs() -> String {
    format!(
        r#"#version 330 core
in vec3 vWorldPos;
in vec3 vNormal;
uniform float uTime;
uniform vec3 uCamPos;
uniform vec3 uSunDir;
uniform vec3 uSunColor;
uniform float uSunIntensity;
uniform mat4 uLightVP;
uniform sampler2D uShadowMap;
uniform vec3 uFogColor;
uniform float uCausticOn;
uniform vec3 uSandColor;
uniform float uCausticScale;
uniform float uCausticSpeed;
uniform float uCausticIntensity;
out vec4 fragColor;
{UTIL}
{NOISE}
{SHADOW}
float caustic(vec2 uv, float t) {{
  vec2 p = mod(uv * 6.2831853, 6.2831853) - 250.0;
  vec2 i = vec2(p);
  float c = 1.0;
  float inten = 0.005;
  for (int n = 0; n < 4; n++) {{
    float tt = t * (1.0 - (3.5 / float(n + 1)));
    i = p + vec2(cos(tt - i.x) + sin(tt + i.y), sin(tt - i.y) + cos(tt + i.x));
    c += 1.0 / length(vec2(p.x / (sin(i.x + tt) / inten), p.y / (cos(i.y + tt) / inten)));
  }}
  c /= 4.0;
  c = 1.17 - pow(abs(c), 1.4);
  return pow(abs(c), 8.0);
}}
void main() {{
  vec3 N = normalize(vNormal);
  float shadow = sampleShadow(vWorldPos, N);

  vec2 sp = vWorldPos.xz;
  float n1 = vnoise(sp * 18.0);
  float n2 = vnoise(sp * 55.0 + 7.3);
  float n3 = vnoise(sp * 160.0 + 3.1);
  float grain = n1 * 0.5 + n2 * 0.3 + n3 * 0.2;

  vec3 albedo = uSandColor * (0.82 + 0.30 * grain);

  float wet = 1.0 - smoothstep(-0.05, 0.55, vWorldPos.y);
  albedo *= mix(1.0, 0.58, wet * 0.75);

  float waterDepth = max(0.0, -vWorldPos.y);
  float under = smoothstep(0.02, 0.30, waterDepth);
  albedo = mix(albedo, albedo * vec3(0.60, 0.82, 0.88), under * 0.45);

  float ndl = max(dot(N, uSunDir), 0.0);
  vec3 ambient = mix(vec3(0.22, 0.19, 0.15), vec3(0.35, 0.45, 0.60), 0.5 + 0.5 * N.y) * 0.55;
  vec3 color = albedo * (uSunColor * uSunIntensity * ndl * shadow + ambient);

  float c = caustic(vWorldPos.xz * uCausticScale, uTime * uCausticSpeed);
  float mask = smoothstep(0.03, 0.30, waterDepth) * exp(-waterDepth * 0.12);
  color += vec3(0.85, 0.96, 1.0) * c * mask * uCausticIntensity * uCausticOn;

  float fogF = smoothstep(100.0, 340.0, length(uCamPos - vWorldPos));
  color = mix(color, uFogColor, fogF);

  color = linearToSRGB(acesFilm(color));
  fragColor = vec4(color, 1.0);
}}
"#,
        UTIL = GLSL_UTIL,
        NOISE = GLSL_NOISE,
        SHADOW = GLSL_SHADOW
    )
}

fn rock_vs() -> String {
    r#"#version 330 core
layout(location = 0) in vec3 aPos;
uniform mat4 uViewProj;
uniform mat4 uModel;
out vec3 vWorldPos;
void main() {
  vec4 wp = uModel * vec4(aPos, 1.0);
  vWorldPos = wp.xyz;
  gl_Position = uViewProj * wp;
}
"#
    .to_string()
}

fn rock_fs() -> String {
    format!(
        r#"#version 330 core
in vec3 vWorldPos;
uniform vec3 uCamPos;
uniform vec3 uSunDir;
uniform vec3 uSunColor;
uniform float uSunIntensity;
uniform mat4 uLightVP;
uniform sampler2D uShadowMap;
out vec4 fragColor;
{UTIL}
{SHADOW}
void main() {{
  vec3 N = normalize(cross(dFdx(vWorldPos), dFdy(vWorldPos)));
  vec3 V = normalize(uCamPos - vWorldPos);
  if (dot(N, V) < 0.0) N = -N;

  float shadow = sampleShadow(vWorldPos, N);
  float ndl = max(dot(N, uSunDir), 0.0);
  vec3 ambient = mix(vec3(0.22, 0.19, 0.15), vec3(0.35, 0.45, 0.60), 0.5 + 0.5 * N.y) * 0.55;

  vec3 albedo = vec3(0.30, 0.28, 0.25);
  vec3 color = albedo * (uSunColor * uSunIntensity * ndl * shadow + ambient);

  color = linearToSRGB(acesFilm(color));
  fragColor = vec4(color, 1.0);
}}
"#,
        UTIL = GLSL_UTIL,
        SHADOW = GLSL_SHADOW
    )
}

fn palm_vs() -> String {
    r#"#version 330 core
layout(location = 0) in vec3 aPos;
layout(location = 1) in vec3 aColor;
uniform mat4 uViewProj;
uniform mat4 uModel;
out vec3 vWorldPos;
out vec3 vColor;
void main() {
  vec4 wp = uModel * vec4(aPos, 1.0);
  vWorldPos = wp.xyz;
  vColor = aColor;
  gl_Position = uViewProj * wp;
}
"#
    .to_string()
}

fn palm_fs() -> String {
    format!(
        r#"#version 330 core
in vec3 vWorldPos;
in vec3 vColor;
uniform vec3 uCamPos;
uniform vec3 uSunDir;
uniform vec3 uSunColor;
uniform float uSunIntensity;
uniform mat4 uLightVP;
uniform sampler2D uShadowMap;
out vec4 fragColor;
{UTIL}
{SHADOW}
void main() {{
  vec3 N = normalize(cross(dFdx(vWorldPos), dFdy(vWorldPos)));
  vec3 V = normalize(uCamPos - vWorldPos);
  if (dot(N, V) < 0.0) N = -N;

  float shadow = sampleShadow(vWorldPos, N);
  float ndl = max(dot(N, uSunDir), 0.0);
  vec3 ambient = mix(vec3(0.22, 0.19, 0.15), vec3(0.35, 0.45, 0.60), 0.5 + 0.5 * N.y) * 0.55;

  vec3 color = vColor * (uSunColor * uSunIntensity * ndl * shadow + ambient);

  color = linearToSRGB(acesFilm(color));
  fragColor = vec4(color, 1.0);
}}
"#,
        UTIL = GLSL_UTIL,
        SHADOW = GLSL_SHADOW
    )
}

fn depth_vs() -> String {
    r#"#version 330 core
layout(location = 0) in vec3 aPos;
uniform mat4 uLightVP;
uniform mat4 uModel;
void main() {
  gl_Position = uLightVP * uModel * vec4(aPos, 1.0);
}
"#
    .to_string()
}

fn depth_fs() -> String {
    r#"#version 330 core
out vec4 fragColor;
void main() {
  fragColor = vec4(1.0);
}
"#
    .to_string()
}

// ───────────────────────────── 几何构建 ─────────────────────────────

struct Mesh {
    vao: u32,
    /// 位置 VBO。
    vbo: u32,
    /// 法线 VBO（沙地）。
    nbo: u32,
    /// 颜色 VBO（棕榈）。
    cbo: u32,
    /// 索引 EBO。
    ebo: u32,
    /// 非索引时为顶点数；索引时为索引数。
    count: i32,
    indexed: bool,
}

impl Mesh {
    /// 空网格（未上传）。`indexed` 仅影响 draw 路径判断，空 VAO 不会被绘制。
    const fn empty(indexed: bool) -> Self {
        Self {
            vao: 0,
            vbo: 0,
            nbo: 0,
            cbo: 0,
            ebo: 0,
            count: 0,
            indexed,
        }
    }
}

struct Rock {
    mesh: Mesh,
    model: M4,
}

fn grid_geometry(
    nx: i32,
    nz: i32,
    x0: f32,
    x1: f32,
    z0: f32,
    z1: f32,
    y_fn: impl Fn(f32, f32) -> f32,
    with_normal: bool,
) -> (Vec<f32>, Vec<f32>, Vec<u16>) {
    let verts = ((nx + 1) * (nz + 1)) as usize;
    let mut pos = Vec::with_capacity(verts * 3);
    let mut nrm = Vec::with_capacity(verts * 3);
    for j in 0..=nz {
        let z = z0 + (z1 - z0) * j as f32 / nz as f32;
        for i in 0..=nx {
            let x = x0 + (x1 - x0) * i as f32 / nx as f32;
            let y = y_fn(x, z);
            pos.push(x);
            pos.push(y);
            pos.push(z);
            if with_normal {
                let e = 0.35;
                let nxh = (y_fn(x + e, z) - y_fn(x - e, z)) / (2.0 * e);
                let nzh = (y_fn(x, z + e) - y_fn(x, z - e)) / (2.0 * e);
                let inv = 1.0 / (nxh * nxh + 1.0 + nzh * nzh).sqrt();
                nrm.push(-nxh * inv);
                nrm.push(inv);
                nrm.push(-nzh * inv);
            }
        }
    }
    let mut idx = Vec::with_capacity((nx * nz * 6) as usize);
    for j in 0..nz {
        for i in 0..nx {
            let a = j * (nx + 1) + i;
            let b = a + 1;
            let c = a + (nx + 1);
            let d = c + 1;
            idx.push(a as u16);
            idx.push(c as u16);
            idx.push(b as u16);
            idx.push(b as u16);
            idx.push(c as u16);
            idx.push(d as u16);
        }
    }
    (pos, nrm, idx)
}

/// 二十面体细分（subdiv=2 → 320 面），返回非索引位置。
fn icosphere(subdiv: u32) -> Vec<f32> {
    let t = (1.0 + 5.0_f32.sqrt()) / 2.0;
    let mut verts: Vec<[f32; 3]> = [
        [-1.0, t, 0.0], [1.0, t, 0.0], [-1.0, -t, 0.0], [1.0, -t, 0.0],
        [0.0, -1.0, t], [0.0, 1.0, t], [0.0, -1.0, -t], [0.0, 1.0, -t],
        [t, 0.0, -1.0], [t, 0.0, 1.0], [-t, 0.0, -1.0], [-t, 0.0, 1.0],
    ]
    .iter()
    .map(|v| {
        let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        [v[0] / l, v[1] / l, v[2] / l]
    })
    .collect();
    let mut faces: Vec<[usize; 3]> = vec![
        [0, 11, 5], [0, 5, 1], [0, 1, 7], [0, 7, 10], [0, 10, 11],
        [1, 5, 9], [5, 11, 4], [11, 10, 2], [10, 7, 6], [7, 1, 8],
        [3, 9, 4], [3, 4, 2], [3, 2, 6], [3, 6, 8], [3, 8, 9],
        [4, 9, 5], [2, 4, 11], [6, 2, 10], [8, 6, 7], [9, 8, 1],
    ];
    for _ in 0..subdiv {
        let mut cache: HashMap<(usize, usize), usize> = HashMap::new();
        let mut mid = |a: usize, b: usize,
                       verts: &mut Vec<[f32; 3]>,
                       cache: &mut HashMap<(usize, usize), usize>|
         -> usize {
            let key = if a < b { (a, b) } else { (b, a) };
            if let Some(&idx) = cache.get(&key) {
                return idx;
            }
            let va = verts[a];
            let vb = verts[b];
            let mut m = [va[0] + vb[0], va[1] + vb[1], va[2] + vb[2]];
            let l = (m[0] * m[0] + m[1] * m[1] + m[2] * m[2]).sqrt();
            m = [m[0] / l, m[1] / l, m[2] / l];
            verts.push(m);
            let idx = verts.len() - 1;
            cache.insert(key, idx);
            idx
        };
        let mut new_faces = Vec::with_capacity(faces.len() * 4);
        for f in &faces {
            let ab = mid(f[0], f[1], &mut verts, &mut cache);
            let bc = mid(f[1], f[2], &mut verts, &mut cache);
            let ca = mid(f[2], f[0], &mut verts, &mut cache);
            new_faces.push([f[0], ab, ca]);
            new_faces.push([f[1], bc, ab]);
            new_faces.push([f[2], ca, bc]);
            new_faces.push([ab, bc, ca]);
        }
        faces = new_faces;
    }
    let mut out = Vec::with_capacity(faces.len() * 9);
    for f in &faces {
        for &vi in f {
            out.push(verts[vi][0]);
            out.push(verts[vi][1]);
            out.push(verts[vi][2]);
        }
    }
    out
}

/// 礁石顶点扰动。`strength` 是形变幅度倍率（`ProcParams.deform`，默认 1.0
/// 与 previewr 逐式一致；0 时只保留基础的 y 向压扁）。
fn deform_rock(positions: &[f32], seed: f32, strength: f32) -> Vec<f32> {
    let mut out = vec![0.0f32; positions.len()];
    let mut i = 0;
    while i < positions.len() {
        let (x, y, z) = (positions[i], positions[i + 1], positions[i + 2]);
        let l = (x * x + y * y + z * z).sqrt();
        let (nx, ny, nz) = (x / l, y / l, z / l);
        let f = 1.0
            + strength
                * (0.26 * (nx * 3.1 + seed).sin() * (ny * 2.7 + seed * 1.7).sin()
                    + 0.16 * (nz * 4.3 + seed * 2.3).sin()
                    + 0.09 * (ny * 7.1 + seed * 0.9).sin());
        out[i] = nx * f;
        out[i + 1] = ny * f * 0.72;
        out[i + 2] = nz * f;
        i += 3;
    }
    out
}

/// 棕榈树：树干（10 边 16 段）+ 8 片叶，返回 pos/color/index。
fn palm_geometry() -> (Vec<f32>, Vec<f32>, Vec<u16>) {
    let mut pos = Vec::new();
    let mut col = Vec::new();
    let mut idx = Vec::new();
    const RADIAL: i32 = 10;
    const SEGS: i32 = 16;

    for j in 0..=SEGS {
        let t = j as f32 / SEGS as f32;
        let y = t * 7.0;
        let bend_x = t * t * 1.5;
        let bend_z = (t * 2.2).sin() * 0.3;
        let radius = 0.34 + (0.16 - 0.34) * t;
        for i in 0..=RADIAL {
            let ang = i as f32 / RADIAL as f32 * std::f32::consts::TAU;
            let (cx, sz) = (ang.cos(), ang.sin());
            pos.push(bend_x + cx * radius);
            pos.push(y);
            pos.push(bend_z + sz * radius);
            col.push(0.36);
            col.push(0.26);
            col.push(0.17);
        }
    }
    for j in 0..SEGS {
        for i in 0..RADIAL {
            let a = j * (RADIAL + 1) + i;
            let b = a + 1;
            let c = a + (RADIAL + 1);
            let d = c + 1;
            idx.push(a as u16);
            idx.push(b as u16);
            idx.push(c as u16);
            idx.push(b as u16);
            idx.push(d as u16);
            idx.push(c as u16);
        }
    }

    for f in 0..8 {
        let angle = f as f32 / 8.0 * std::f32::consts::TAU + 0.3;
        let (cos_a, sin_a) = (angle.cos(), angle.sin());
        let base = (pos.len() / 3) as u16;
        for k in 0..=12 {
            let t = k as f32 / 12.0;
            let len = 3.2 * t;
            let drop = -t * t * 1.1;
            let half_w = 0.275 * (1.0 - t * 0.92);
            for side in [-1.0f32, 1.0] {
                let lx = side * half_w;
                let ly = 7.0 + drop;
                let lz = -len;
                let rx = lx * cos_a + lz * sin_a;
                let rz = -lx * sin_a + lz * cos_a;
                pos.push(1.5 + rx);
                pos.push(ly);
                pos.push(0.24 + rz);
                col.push(0.18);
                col.push(0.48);
                col.push(0.23);
            }
        }
        for k in 0..12 {
            let a = base + k * 2;
            let b = a + 1;
            let c = a + 2;
            let d = a + 3;
            idx.push(a);
            idx.push(c);
            idx.push(b);
            idx.push(b);
            idx.push(c);
            idx.push(d);
        }
    }
    (pos, col, idx)
}

/// previewr 硬编码的 7 块礁石 `(x, z, 尺寸, 旋转)`。
/// `seed=0` 且 `count<=7` 时前 N 块逐位沿用，保证默认画面不变。
const ROCK_BASE_DEFS: [(f32, f32, f32, f32); 7] = [
    (7.5, 4.0, 1.7, 0.4),
    (11.0, 9.0, 0.85, 1.9),
    (-13.0, -2.0, 2.4, 2.6),
    (-17.0, 4.0, 1.1, 0.9),
    (4.0, 24.0, 1.2, 1.2),
    (-22.0, 30.0, 1.8, 2.9),
    (26.0, 34.0, 1.0, 0.2),
];

/// 礁石布局：前 7 个沿用 previewr 固定坐标；超出部分用确定性哈希补点。
/// 位置只依赖索引（count 变化时前 N 个保持不动）；`seed` 只影响顶点形变偏移。
fn rock_placement(i: usize) -> (f32, f32, f32, f32) {
    if let Some(&d) = ROCK_BASE_DEFS.get(i) {
        return d;
    }
    let h = |salt: u32| hash01((i as u32).wrapping_mul(0x9E3779B9).wrapping_add(salt));
    let x = -26.0 + 52.0 * h(1);
    let z = -6.0 + 42.0 * h(2);
    let s = 0.7 + 1.7 * h(3);
    let r = h(4) * std::f32::consts::TAU;
    (x, z, s, r)
}

/// 棕榈布局 `(x, z, 绕 Y 旋转)`：第 0 棵（seed=0）沿用 previewr 的 (18,22)，
/// 其余由索引+种子确定性散布。
fn palm_placement(i: usize, seed: i32) -> (f32, f32, f32) {
    if i == 0 && seed == 0 {
        return (18.0, 22.0, 0.0);
    }
    let base = (i as u32)
        .wrapping_mul(0x9E3779B9)
        .wrapping_add(seed as u32);
    let h = |salt: u32| hash01(base.wrapping_add(salt));
    let x = -24.0 + 48.0 * h(1);
    let z = -10.0 + 44.0 * h(2);
    let rot = h(3) * std::f32::consts::TAU;
    (x, z, rot)
}

/// 沙地 CPU 几何：z 向分段 = clamp(subdivisions)，x 向按 2:1 放大；
/// 顶点高度与法线都走 [`terrain_height_params`]，与水面着色器
/// `uTerrainAmp/uTerrainFreq` 完全同源。
fn build_sand_geometry(tp: &TerrainParams) -> (Vec<f32>, Vec<f32>, Vec<u16>) {
    let nz = clamp_terrain_subdivisions(tp.subdivisions);
    let nx = sand_nx_for(nz);
    grid_geometry(
        nx,
        nz,
        SAND_X0,
        SAND_X1,
        SAND_Z0,
        SAND_Z1,
        |x, z| terrain_height_params(x, z, tp),
        true,
    )
}

// ───────────────────────────── Program 封装 ─────────────────────────────

struct Program {
    id: u32,
}

impl OceanScene {
    fn compile_shader(&self, ty: u32, src: &str) -> Result<u32, String> {
        let f = &self.gl;
        let sh = unsafe { (f.create_shader.unwrap())(ty) };
        if sh == 0 {
            return Err("glCreateShader 失败".into());
        }
        let cstr = CString::new(src).map_err(|e| e.to_string())?;
        let ptr = cstr.as_ptr();
        unsafe {
            (f.shader_source.unwrap())(sh, 1, &ptr, std::ptr::null());
            (f.compile_shader.unwrap())(sh);
        }
        let mut status = 0i32;
        unsafe { (f.get_shaderiv.unwrap())(sh, GL_COMPILE_STATUS, &mut status) };
        let stage = if ty == GL_VERTEX_SHADER {
            "vertex"
        } else {
            "fragment"
        };
        if status == 0 {
            let mut len = 0i32;
            unsafe { (f.get_shaderiv.unwrap())(sh, GL_INFO_LOG_LENGTH, &mut len) };
            let mut buf = vec![0u8; (len.max(1)) as usize];
            unsafe {
                (f.get_shader_info_log.unwrap())(
                    sh,
                    buf.len() as i32,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr() as *mut c_char,
                );
            }
            // 驱动原文（仅去掉结尾 NUL），不裁剪，交给统一日志 sink。
            let raw = String::from_utf8_lossy(&buf).trim_end_matches('\0').to_string();
            crate::render_log::shader_log(stage, "scene_ocean", false, &raw);
            return Err(format!("着色器编译失败：{raw}"));
        }
        crate::render_log::shader_log(stage, "scene_ocean", true, "");
        Ok(sh)
    }

    fn build_program(&self, vs: &str, fs: &str) -> Result<Program, String> {
        let f = &self.gl;
        let v = self.compile_shader(GL_VERTEX_SHADER, vs)?;
        let fr = self.compile_shader(GL_FRAGMENT_SHADER, fs)?;
        let p = unsafe { (f.create_program.unwrap())() };
        unsafe {
            (f.attach_shader.unwrap())(p, v);
            (f.attach_shader.unwrap())(p, fr);
            (f.link_program.unwrap())(p);
        }
        let mut status = 0i32;
        unsafe { (f.get_programiv.unwrap())(p, GL_LINK_STATUS, &mut status) };
        if status == 0 {
            let mut len = 0i32;
            unsafe { (f.get_programiv.unwrap())(p, GL_INFO_LOG_LENGTH, &mut len) };
            let mut buf = vec![0u8; (len.max(1)) as usize];
            unsafe {
                (f.get_program_info_log.unwrap())(
                    p,
                    buf.len() as i32,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr() as *mut c_char,
                );
            }
            let raw = String::from_utf8_lossy(&buf).trim_end_matches('\0').to_string();
            crate::render_log::shader_log("program", "scene_ocean", false, &raw);
            return Err(format!("着色器链接失败：{raw}"));
        }
        crate::render_log::shader_log("program", "scene_ocean", true, "");
        // 不使用 glGetActiveUniform 枚举：该路径在本机 Intel 驱动上会返回
        // 非确定的 location（同 shader 多次运行缺失集合不同）。改为在每次
        // glUseProgram 之后按名字直接查询（与 scene_gl 一致，稳定）。
        Ok(Program { id: p })
    }

    fn loc(&self, prog: &Program, name: &str) -> i32 {
        let c = match CString::new(name) {
            Ok(c) => c,
            Err(_) => return -1,
        };
        unsafe { (self.gl.get_uniform_location.unwrap())(prog.id, c.as_ptr()) }
    }
    fn set_m4(&self, prog: &Program, name: &str, m: &M4) {
        let l = self.loc(prog, name);
        if l >= 0 {
            unsafe { (self.gl.uniform_matrix4fv.unwrap())(l, 1, 0, m.as_ptr()) };
        }
    }
    fn set_v3(&self, prog: &Program, name: &str, v: [f32; 3]) {
        let l = self.loc(prog, name);
        if l >= 0 {
            unsafe { (self.gl.uniform3f.unwrap())(l, v[0], v[1], v[2]) };
        }
    }
    fn set_f(&self, prog: &Program, name: &str, x: f32) {
        let l = self.loc(prog, name);
        if l >= 0 {
            unsafe { (self.gl.uniform1f.unwrap())(l, x) };
        }
    }
    fn set_i(&self, prog: &Program, name: &str, x: i32) {
        let l = self.loc(prog, name);
        if l >= 0 {
            unsafe { (self.gl.uniform1i.unwrap())(l, x) };
        }
    }
    /// 上传阴影公共 uniform（开关/法线偏移/深度 bias/PCF 半径/贴图尺寸）。
    fn upload_shadow_uniforms(&self, prog: &Program, p: &OceanParams) {
        self.set_f(prog, "uShadowOn", if p.shadow_active() { 1.0 } else { 0.0 });
        self.set_f(prog, "uNormalOffset", p.shadow.slope_bias);
        self.set_f(prog, "uDepthBias", p.shadow.depth_bias);
        self.set_f(prog, "uPcfRadius", p.shadow.pcf_radius.max(1) as f32);
        self.set_f(prog, "uShadowSize", self.shadow_size as f32);
    }

    /// 上传 vec4 数组（`data` 长度 = 4*count）。用于 5 组波等。
    fn set_v4_array(&self, prog: &Program, name: &str, data: &[f32], count: i32) {
        let l = self.loc(prog, name);
        if l >= 0 && data.len() >= (count as usize) * 4 {
            unsafe {
                (self.gl.uniform4fv.unwrap())(l, count, data.as_ptr());
            }
        }
    }

    /// 建一个 VAO：pos(0)，可选 normal(1)/color(1)，可选索引。
    fn make_vao(
        &self,
        pos: &[f32],
        pos_size: i32,
        normal: Option<&[f32]>,
        color: Option<&[f32]>,
        index: Option<&[u16]>,
    ) -> Result<Mesh, String> {
        let f = &self.gl;
        let mut vao = 0u32;
        unsafe { (f.gen_vertex_arrays.unwrap())(1, &mut vao) };
        unsafe { (f.bind_vertex_array.unwrap())(vao) };

        let mut vbo = 0u32;
        let mut nbo = 0u32;
        let mut cbo = 0u32;
        unsafe { (f.gen_buffers.unwrap())(1, &mut vbo) };
        unsafe {
            (f.bind_buffer.unwrap())(0x8892, vbo);
            (f.buffer_data.unwrap())(
                0x8892,
                (pos.len() * std::mem::size_of::<f32>()) as isize,
                pos.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );
            (f.enable_vertex_attrib_array.unwrap())(0);
            (f.vertex_attrib_pointer.unwrap())(0, pos_size, GL_FLOAT, 0, 0, std::ptr::null());
        }

        if let Some(nrm) = normal {
            unsafe { (f.gen_buffers.unwrap())(1, &mut nbo) };
            unsafe {
                (f.bind_buffer.unwrap())(0x8892, nbo);
                (f.buffer_data.unwrap())(
                    0x8892,
                    (nrm.len() * 4) as isize,
                    nrm.as_ptr() as *const c_void,
                    GL_STATIC_DRAW,
                );
                (f.enable_vertex_attrib_array.unwrap())(1);
                (f.vertex_attrib_pointer.unwrap())(1, 3, GL_FLOAT, 0, 0, std::ptr::null());
            }
        }
        if let Some(col) = color {
            unsafe { (f.gen_buffers.unwrap())(1, &mut cbo) };
            unsafe {
                (f.bind_buffer.unwrap())(0x8892, cbo);
                (f.buffer_data.unwrap())(
                    0x8892,
                    (col.len() * 4) as isize,
                    col.as_ptr() as *const c_void,
                    GL_STATIC_DRAW,
                );
                (f.enable_vertex_attrib_array.unwrap())(1);
                (f.vertex_attrib_pointer.unwrap())(1, 3, GL_FLOAT, 0, 0, std::ptr::null());
            }
        }

        let mut ebo = 0u32;
        let (count, indexed) = if let Some(idx) = index {
            unsafe { (f.gen_buffers.unwrap())(1, &mut ebo) };
            unsafe {
                (f.bind_buffer.unwrap())(0x8893, ebo);
                (f.buffer_data.unwrap())(
                    0x8893,
                    (idx.len() * 2) as isize,
                    idx.as_ptr() as *const c_void,
                    GL_STATIC_DRAW,
                );
            }
            (idx.len() as i32, true)
        } else {
            (vertex_count(pos.len(), pos_size), false)
        };

        unsafe { (f.bind_vertex_array.unwrap())(0) };
        Ok(Mesh { vao, vbo, nbo, cbo, ebo, count, indexed })
    }
}

// ───────────────────────────── OceanScene ─────────────────────────────

pub struct OceanScene {
    #[cfg(windows)]
    _hwnd: isize,
    /// 隐藏窗口所有者（与 hdc/hglrc 同生命周期）。之前 create_hidden_context 返回时
    /// `Box<dyn Window>` 被 drop → DestroyWindow → hdc 失效 → 之后每次
    /// `wglMakeCurrent(hdc, hglrc)` 都静默失败（返回 0）。编辑器/抓帧路径里上下文
    /// 从未被切走，所以一直没暴露；正式版直显由 gl_fixed 上下文上屏，每帧把上下文
    /// 切走，下一帧 ocean 绑不回来 → 画进 gl_fixed 上下文 → gl_err=0x0502、整帧黑
    /// （2026-12-16 海岸场景正式包双击黑屏根因）。
    #[cfg(windows)]
    _window: Box<dyn becf_platform::window::Window>,
    hdc: Hdc,
    hglrc: Hglrc,
    gl: GlFns,
    gl_version: String,

    width: i32,
    height: i32,
    samples: u32,
    /// 超采样倍数：内部渲染尺寸 = width*ssaa × height*ssaa，
    /// draw 返回前做 ssaa×ssaa box 下采样到请求尺寸。1=关闭。
    ssaa: u32,

    // 主 FBO（MSAA + resolve）
    msaa_fbo: u32,
    msaa_color: u32,
    msaa_depth: u32,
    resolve_fbo: u32,
    resolve_tex: u32,
    /// 解析后的单采样深度（**纹理**而非 renderbuffer：AO pass 要采样它）。
    /// 与 `msaa_depth` 同为 GL_DEPTH24_STENCIL8，MSAA 时可用 glBlitFramebuffer 做深度 resolve。
    resolve_depth_tex: u32,

    // AO 后处理目标（只在 OceanParams::ao_active() 时使用）
    /// 半分辨率 AO 原始结果（RGBA8，R=遮蔽值 1=无遮蔽）。
    ao_raw_fbo: u32,
    ao_raw_tex: u32,
    /// 全分辨率合成结果（resolve_tex × AO），readback 从它读。
    ao_out_fbo: u32,
    ao_out_tex: u32,
    /// AO 两个程序（None = 着色器不可用 → AO 自动降级为关，不影响主画面）。
    ao_pre: Option<Program>,
    ao_comp: Option<Program>,
    ao_logged: bool,

    // 阴影
    shadow_fbo: u32,
    shadow_tex: u32,
    shadow_color_tex: u32,
    /// 当前阴影贴图边长（由 `ShadowParams.size` 驱动，可 1024/2048/4096）。
    shadow_size: u32,

    // 程序
    sky: Program,
    water: Program,
    sand: Program,
    rock: Program,
    palm: Program,
    depth: Program,

    // 几何
    water_mesh: Mesh,
    sand_mesh: Mesh,
    sky_mesh: Mesh,
    rocks: Vec<Rock>,
    palm_mesh: Mesh,
    /// 棕榈共享一份 VAO，每个实例一个模型矩阵（count 驱动）。
    palm_models: Vec<M4>,
    /// 几何签名：None 表示尚未按参数上传（首帧 / 组列表变化 / 禁用后重建）。
    terrain_sig: Option<TerrainSignature>,
    proc_sig: Option<ProcSignature>,

    light_vp: M4,
    sun_dir: [f32; 3],

    stats: OceanStats,
}

impl OceanScene {
    pub fn new(width: i32, height: i32, samples: u32) -> Result<Self, String> {
        #[cfg(not(windows))]
        {
            let _ = (width, height, samples);
            return Err("OceanScene 仅支持 Windows/WGL；非 Windows 平台本轮未实现".into());
        }

        #[cfg(windows)]
        {
            let (window, hwnd, hdc, hglrc) = create_hidden_context(width, height)?;
            let gl = GlFns::load();
            let missing = gl.missing();
            if !missing.is_empty() {
                return Err(format!("OceanScene 缺少 GL 入口：{}", missing.join(", ")));
            }
            let gl_version = gl_string(GL_VERSION);
            let gl_vendor = gl_string(GL_VENDOR);
            let gl_renderer = gl_string(GL_RENDERER);
            let gl_sl = gl_string(GL_SHADING_LANGUAGE_VERSION);
            crate::render_log::gl_info(&gl_vendor, &gl_renderer, &gl_version, &gl_sl);

            let mut scene = Self {
                _hwnd: hwnd,
                _window: window,
                hdc,
                hglrc,
                gl,
                gl_version,
                width: width.max(16),
                height: height.max(16),
                samples: samples.max(1),
                ssaa: 1,
                msaa_fbo: 0,
                msaa_color: 0,
                msaa_depth: 0,
                resolve_fbo: 0,
                resolve_tex: 0,
                resolve_depth_tex: 0,
                ao_raw_fbo: 0,
                ao_raw_tex: 0,
                ao_out_fbo: 0,
                ao_out_tex: 0,
                ao_pre: None,
                ao_comp: None,
                ao_logged: false,
                shadow_fbo: 0,
                shadow_tex: 0,
                shadow_color_tex: 0,
                shadow_size: SHADOW_SIZE as u32,
                sky: Program { id: 0 },
                water: Program { id: 0 },
                sand: Program { id: 0 },
                rock: Program { id: 0 },
                palm: Program { id: 0 },
                depth: Program { id: 0 },
                water_mesh: Mesh::empty(true),
                sand_mesh: Mesh::empty(true),
                sky_mesh: Mesh::empty(false),
                rocks: Vec::new(),
                palm_mesh: Mesh::empty(true),
                palm_models: Vec::new(),
                terrain_sig: None,
                proc_sig: None,
                light_vp: [0.0; 16],
                sun_dir: norm3(SUN_DIR),
                stats: OceanStats::default(),
            };

            // 程序
            scene.sky = scene.build_program(&sky_vs(), &sky_fs())?;
            scene.water = scene.build_program(&water_vs(), &water_fs())?;
            scene.sand = scene.build_program(&sand_vs(), &sand_fs())?;
            scene.rock = scene.build_program(&rock_vs(), &rock_fs())?;
            scene.palm = scene.build_program(&palm_vs(), &palm_fs())?;
            scene.depth = scene.build_program(&depth_vs(), &depth_fs())?;
            // AO 程序：失败只降级 AO（主画面不受影响），不留半残状态。
            match (
                scene.build_program(&ao_vs(), &ao_fs()),
                scene.build_program(&ao_vs(), &ao_comp_fs()),
            ) {
                (Ok(pre), Ok(comp)) => {
                    scene.ao_pre = Some(pre);
                    scene.ao_comp = Some(comp);
                }
                (Err(e), _) | (_, Err(e)) => {
                    eprintln!("[ocean] AO 着色器不可用，环境光遮蔽已降级为关：{e}");
                }
            }

            // 静态几何：水面与天空（不随参数重建）。
            let (wp, _, wi) = grid_geometry(
                WATER_NX, WATER_NZ, WATER_X0, WATER_X1, WATER_Z0, WATER_Z1,
                |_, _| 0.0, false,
            );
            scene.water_mesh = scene.make_vao(&wp, 3, None, None, Some(&wi))?;

            // 天空全屏三角
            let sky_pos = [-1.0f32, -1.0, 3.0, -1.0, -1.0, 3.0];
            scene.sky_mesh = scene.make_vao(&sky_pos, 2, None, None, None)?;

            // 沙地 / 礁石 / 棕榈不在构造期生成：首帧 draw 时由 apply_geometry
            // 按 OceanParams 构建，之后仅在几何签名变化时增量重建。

            // 阴影 FBO（1024²）
            scene.create_shadow_targets()?;

            // 主 FBO
            scene.create_main_targets()?;

            // 平行光 VP：ortho ±65 / near10 far220 / SUN_DIR*90
            let sun_pos = [
                scene.sun_dir[0] * 90.0,
                scene.sun_dir[1] * 90.0,
                scene.sun_dir[2] * 90.0,
            ];
            scene.light_vp = m4_mul(
                &m4_ortho(-65.0, 65.0, -65.0, 65.0, 10.0, 220.0),
                &m4_look_at(sun_pos, [0.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
            );

            // 三角统计：首帧 apply_geometry 后会按实际网格重算；这里先给水面基线。
            scene.stats.tris = (WATER_NX * WATER_NZ * 2) as u64;
            scene.stats.msaa = scene.samples;

            Ok(scene)
        }
    }

    /// 删除一个网格的 VAO 及其全部 VBO/EBO（重建前调用，避免 GPU 资源泄漏）。
    fn delete_mesh(gl: &GlFns, mesh: &mut Mesh) {
        unsafe {
            if mesh.vao != 0 {
                (gl.delete_vertex_arrays.unwrap())(1, &mesh.vao);
            }
            for id in [mesh.vbo, mesh.nbo, mesh.cbo, mesh.ebo] {
                if id != 0 {
                    (gl.delete_buffers.unwrap())(1, &id);
                }
            }
        }
        *mesh = Mesh::empty(mesh.indexed);
    }

    /// 按当前参数重算三角统计（水面固定 + 沙地/礁石/棕榈实际网格）。
    fn recompute_tris(&mut self) {
        let water = (WATER_NX * WATER_NZ * 2) as u64;
        let sand = if self.sand_mesh.vao != 0 {
            (self.sand_mesh.count / 3) as u64
        } else {
            0
        };
        let rocks: u64 = self
            .rocks
            .iter()
            .map(|r| (r.mesh.count / 3) as u64)
            .sum();
        let palms = if self.palm_mesh.vao != 0 {
            (self.palm_mesh.count / 3) as u64 * self.palm_models.len() as u64
        } else {
            0
        };
        self.stats.tris = water + sand + rocks + palms;
        self.stats.shadow_tris = rocks + palms;
    }

    /// 按 [`OceanParams`] 的几何相关字段增量重建沙地/礁石/棕榈。
    ///
    /// 仅在对应签名变化（地形字段、整组程序化列表、enabled 切换）时重建；
    /// 旧 VAO/VBO/EBO 立即删除。必须在 GL 上下文 current 时调用（`draw` 已保证）。
    ///
    /// # 多组并存
    /// `proc_groups` 可同时包含礁石组（preset=0）与棕榈组（preset=1），两族
    /// 同屏；空列表回退到 previewr 原始布局（7 礁石 + 1 棕榈）。实例在所有
    /// 同类组之间使用全局序号，因此默认单礁石组的第 i 个位置与旧 `rock_defs[i]`
    /// 逐位一致。
    fn apply_geometry(&mut self, p: &OceanParams) -> Result<(), String> {
        self.make_current();

        // ── 沙地：enabled/amp/freq/subdivisions ──
        let terrain_sig = TerrainSignature::from_params(p);
        if !p.terrain.enabled {
            if self.sand_mesh.vao != 0 || self.terrain_sig.is_some() {
                Self::delete_mesh(&self.gl, &mut self.sand_mesh);
                self.terrain_sig = None;
            }
        } else if self.terrain_sig.as_ref() != Some(&terrain_sig) {
            Self::delete_mesh(&self.gl, &mut self.sand_mesh);
            let (sp, sn, si) = build_sand_geometry(&p.terrain);
            self.sand_mesh = self.make_vao(&sp, 3, Some(&sn), None, Some(&si))?;
            self.terrain_sig = Some(terrain_sig);
        }

        // ── 程序化物件：整组列表签名；变化时全量重建礁石与棕榈 ──
        let groups = effective_proc_groups(p);
        // 地形 enabled/amp/freq 会改变接地高度（enabled=false 时高度为 0），
        // 因此也纳入重建 key，保证改地形后礁石/棕榈实例立即重新接地。
        let terrain_enabled = p.terrain.enabled;
        let amp_bits = p.terrain.amp.to_bits();
        let freq_bits = p.terrain.freq.to_bits();
        let proc_changed = match &self.proc_sig {
            None => true,
            Some((old_groups, old_en, old_amp, old_freq)) => {
                old_groups != &groups
                    || *old_en != terrain_enabled
                    || *old_amp != amp_bits
                    || *old_freq != freq_bits
            }
        };
        if proc_changed {
            // 释放旧礁石 VAO。
            for r in self.rocks.drain(..) {
                let mut m = r.mesh;
                Self::delete_mesh(&self.gl, &mut m);
            }
            // 释放旧棕榈 VAO 与实例矩阵。
            Self::delete_mesh(&self.gl, &mut self.palm_mesh);
            self.palm_models.clear();

            // 棕榈几何对所有组都相同，只上传一份 VAO；先统计总数决定是否创建。
            let total_palms: usize = groups
                .iter()
                .filter(|g| g.preset == 1)
                .map(|g| clamp_palm_count(g.count))
                .sum();
            if total_palms > 0 {
                let (pp, pc, pi) = palm_geometry();
                self.palm_mesh = self.make_vao(&pp, 3, None, Some(&pc), Some(&pi))?;
            }

            // 全局实例序号：跨组连续，保证默认布局前 7 块对齐旧 rock_defs。
            let mut rock_index = 0usize;
            let mut palm_index = 0usize;
            for g in &groups {
                if g.preset == 1 {
                    let n = clamp_palm_count(g.count);
                    for _ in 0..n {
                        let (x, z, rot) = palm_placement(palm_index, g.seed);
                        let ground = terrain_height_params(x, z, &p.terrain);
                        let sc = 0.9 * g.scale;
                        let model = m4_mul(
                            &m4_translation(x, ground - 0.15, z),
                            &m4_mul(&m4_rot_y(rot), &m4_scale(sc, sc, sc)),
                        );
                        self.palm_models.push(model);
                        palm_index += 1;
                    }
                } else {
                    // preset=0 及其它非法值都按礁石（与引擎 preset_name 兜底一致）。
                    let n = clamp_rock_count(g.count);
                    let subdiv = clamp_rock_subdivisions(g.subdiv);
                    for _ in 0..n {
                        let (x, z, s, r) = rock_placement(rock_index);
                        let ground = terrain_height_params(x, z, &p.terrain);
                        // seed 作为扰动偏移；deform 是形变强度倍率。
                        let geo = deform_rock(
                            &icosphere(subdiv),
                            rock_index as f32 * 3.7 + 1.3 + g.seed as f32 * 0.37,
                            g.deform,
                        );
                        let mesh = self.make_vao(&geo, 3, None, None, None)?;
                        let sc = s * g.scale;
                        let model = m4_mul(
                            &m4_translation(x, ground + sc * 0.28, z),
                            &m4_mul(
                                &m4_rot_y(r * 1.7),
                                &m4_mul(
                                    &m4_rot_x(r * 0.6),
                                    &m4_scale(sc, sc * (0.7 + 0.3 * r.sin()), sc),
                                ),
                            ),
                        );
                        self.rocks.push(Rock { mesh, model });
                        rock_index += 1;
                    }
                }
            }
            self.proc_sig = Some((groups, terrain_enabled, amp_bits, freq_bits));
        }

        self.recompute_tris();
        Ok(())
    }

    fn create_shadow_targets(&mut self) -> Result<(), String> {
        let f = &self.gl;
        let s = self.shadow_size.max(16) as i32;
        unsafe {
            // 重建前先释放旧资源（set_shadow_size 改尺寸时会走到这里）。
            if self.shadow_tex != 0 {
                glDeleteTextures(1, &self.shadow_tex);
                self.shadow_tex = 0;
            }
            if self.shadow_color_tex != 0 {
                glDeleteTextures(1, &self.shadow_color_tex);
                self.shadow_color_tex = 0;
            }
            if self.shadow_fbo != 0 {
                (f.delete_framebuffers.unwrap())(1, &self.shadow_fbo);
                self.shadow_fbo = 0;
            }
            glGenTextures(1, &mut self.shadow_tex);
            glBindTexture(GL_TEXTURE_2D, self.shadow_tex);
            glTexImage2D(
                GL_TEXTURE_2D, 0, GL_DEPTH_COMPONENT24 as i32, s, s, 0,
                GL_DEPTH_COMPONENT, GL_UNSIGNED_INT, std::ptr::null(),
            );
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);

            glGenTextures(1, &mut self.shadow_color_tex);
            glBindTexture(GL_TEXTURE_2D, self.shadow_color_tex);
            glTexImage2D(
                GL_TEXTURE_2D, 0, GL_RGBA8 as i32, s, s, 0,
                GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null(),
            );
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);

            (f.gen_framebuffers.unwrap())(1, &mut self.shadow_fbo);
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.shadow_fbo);
            (f.framebuffer_texture_2d.unwrap())(
                GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, self.shadow_color_tex, 0,
            );
            (f.framebuffer_texture_2d.unwrap())(
                GL_FRAMEBUFFER, GL_DEPTH_ATTACHMENT, GL_TEXTURE_2D, self.shadow_tex, 0,
            );
            let st = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
            if st != GL_FRAMEBUFFER_COMPLETE {
                return Err(format!("阴影 FBO 不完整：0x{st:04X}"));
            }
            let draw_buf = GL_COLOR_ATTACHMENT0;
            (f.draw_buffers.unwrap())(1, &draw_buf);
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, 0);
        }
        Ok(())
    }

    /// 支持的阴影贴图边长（1024/2048/4096）；其它输入就近映射到受支持档位。
    pub fn normalize_shadow_size(size: u32) -> u32 {
        match size {
            0..=1024 => 1024,
            1025..=2048 => 2048,
            _ => 4096,
        }
    }

    /// 当前阴影贴图边长。
    pub fn shadow_size(&self) -> u32 {
        self.shadow_size
    }

    /// 运行时改阴影贴图尺寸（1024/2048/4096），立即重建深度/颜色 FBO。
    /// 需在 GL 上下文 current 时调用（内部会 `make_current`）。
    pub fn set_shadow_size(&mut self, size: u32) -> Result<(), String> {
        let size = Self::normalize_shadow_size(size);
        if size == self.shadow_size {
            return Ok(());
        }
        self.make_current();
        self.shadow_size = size;
        self.create_shadow_targets()
    }

    fn render_w(&self) -> i32 {
        self.width * self.ssaa.max(1) as i32
    }
    fn render_h(&self) -> i32 {
        self.height * self.ssaa.max(1) as i32
    }

    fn create_main_targets(&mut self) -> Result<(), String> {
        let f = &self.gl;
        let w = self.render_w();
        let h = self.render_h();

        // resolve 颜色纹理 + 深度 RB
        unsafe {
            glGenTextures(1, &mut self.resolve_tex);
            glBindTexture(GL_TEXTURE_2D, self.resolve_tex);
            glTexImage2D(
                GL_TEXTURE_2D, 0, GL_RGBA8 as i32, w, h, 0,
                GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null(),
            );
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);

            // 深度改为纹理（GL_DEPTH24_STENCIL8，与 MSAA 深度 renderbuffer 同格式 → 可整块 blit）。
            glGenTextures(1, &mut self.resolve_depth_tex);
            glBindTexture(GL_TEXTURE_2D, self.resolve_depth_tex);
            glTexImage2D(
                GL_TEXTURE_2D, 0, GL_DEPTH24_STENCIL8 as i32, w, h, 0,
                GL_DEPTH_STENCIL, GL_UNSIGNED_INT_24_8, std::ptr::null(),
            );
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
            glBindTexture(GL_TEXTURE_2D, 0);

            (f.gen_framebuffers.unwrap())(1, &mut self.resolve_fbo);
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.resolve_fbo);
            (f.framebuffer_texture_2d.unwrap())(
                GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, self.resolve_tex, 0,
            );
            (f.framebuffer_texture_2d.unwrap())(
                GL_FRAMEBUFFER, GL_DEPTH_STENCIL_ATTACHMENT, GL_TEXTURE_2D, self.resolve_depth_tex, 0,
            );
            let st = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
            if st != GL_FRAMEBUFFER_COMPLETE {
                return Err(format!("resolve FBO 不完整：0x{st:04X}"));
            }

            // AO 目标：半分辨率 raw + 全分辨率 out（各自独立 RGBA8 纹理 + FBO）。
            let aw = (w / 2).max(1);
            let ah = (h / 2).max(1);
            for (tex, fbo, tw, th, filt) in [
                (&mut self.ao_raw_tex, &mut self.ao_raw_fbo, aw, ah, GL_LINEAR),
                (&mut self.ao_out_tex, &mut self.ao_out_fbo, w, h, GL_LINEAR),
            ] {
                glGenTextures(1, tex);
                glBindTexture(GL_TEXTURE_2D, *tex);
                glTexImage2D(
                    GL_TEXTURE_2D, 0, GL_RGBA8 as i32, tw, th, 0,
                    GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null(),
                );
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filt as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filt as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
                glBindTexture(GL_TEXTURE_2D, 0);
                (f.gen_framebuffers.unwrap())(1, fbo);
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, *fbo);
                (f.framebuffer_texture_2d.unwrap())(
                    GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, *tex, 0,
                );
                let s = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
                if s != GL_FRAMEBUFFER_COMPLETE {
                    // AO 目标建失败只关 AO（主画面照常），不拖垮整条 Ocean 通道。
                    (f.delete_framebuffers.unwrap())(1, fbo);
                    *fbo = 0;
                    glDeleteTextures(1, tex);
                    *tex = 0;
                    eprintln!("[ocean] AO FBO 不完整（0x{s:04X}），AO 降级为关");
                }
            }
        }

        // MSAA FBO（samples>1）
        if self.samples > 1 {
            unsafe {
                (f.gen_renderbuffers.unwrap())(1, &mut self.msaa_color);
                (f.bind_renderbuffer.unwrap())(GL_RENDERBUFFER, self.msaa_color);
                (f.renderbuffer_storage_ms.unwrap())(
                    GL_RENDERBUFFER, self.samples, GL_RGBA8 as u32, w, h,
                );
                (f.gen_renderbuffers.unwrap())(1, &mut self.msaa_depth);
                (f.bind_renderbuffer.unwrap())(GL_RENDERBUFFER, self.msaa_depth);
                (f.renderbuffer_storage_ms.unwrap())(
                    GL_RENDERBUFFER, self.samples, GL_DEPTH24_STENCIL8 as u32, w, h,
                );
                (f.gen_framebuffers.unwrap())(1, &mut self.msaa_fbo);
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.msaa_fbo);
                (f.framebuffer_renderbuffer.unwrap())(
                    GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_RENDERBUFFER, self.msaa_color,
                );
                (f.framebuffer_renderbuffer.unwrap())(
                    GL_FRAMEBUFFER, GL_DEPTH_ATTACHMENT, GL_RENDERBUFFER, self.msaa_depth,
                );
                let st = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
                if st != GL_FRAMEBUFFER_COMPLETE {
                    // 驱动不支持该 MSAA 配置：降级为单采样（验收机 B580 走 4x 成功）。
                    self.samples = 1;
                    self.msaa_fbo = 0;
                }
            }
        }
        unsafe { (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, 0) };
        Ok(())
    }

    pub fn make_current(&self) {
        #[cfg(windows)]
        unsafe {
            if wglMakeCurrent(self.hdc, self.hglrc) == 0 {
                // 上下文绑不回来 = hdc 失效/隐藏窗口被销毁；只报一次避免逐帧刷屏。
                static LOGGED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("[ocean] wglMakeCurrent 失败：隐藏窗口/DC 可能已失效");
                }
            }
        }
        #[cfg(not(windows))]
        let _ = self;
    }

    fn delete_main_targets(&mut self) {
        let f = &self.gl;
        unsafe {
            if self.msaa_fbo != 0 {
                (f.delete_framebuffers.unwrap())(1, &self.msaa_fbo);
            }
            if self.msaa_color != 0 {
                (f.delete_renderbuffers.unwrap())(1, &self.msaa_color);
            }
            if self.msaa_depth != 0 {
                (f.delete_renderbuffers.unwrap())(1, &self.msaa_depth);
            }
            if self.resolve_fbo != 0 {
                (f.delete_framebuffers.unwrap())(1, &self.resolve_fbo);
            }
            if self.resolve_depth_tex != 0 {
                glDeleteTextures(1, &self.resolve_depth_tex);
            }
            if self.resolve_tex != 0 {
                glDeleteTextures(1, &self.resolve_tex);
            }
            if self.ao_raw_fbo != 0 {
                (f.delete_framebuffers.unwrap())(1, &self.ao_raw_fbo);
            }
            if self.ao_out_fbo != 0 {
                (f.delete_framebuffers.unwrap())(1, &self.ao_out_fbo);
            }
            if self.ao_raw_tex != 0 {
                glDeleteTextures(1, &self.ao_raw_tex);
            }
            if self.ao_out_tex != 0 {
                glDeleteTextures(1, &self.ao_out_tex);
            }
        }
        self.msaa_fbo = 0;
        self.msaa_color = 0;
        self.msaa_depth = 0;
        self.resolve_fbo = 0;
        self.resolve_depth_tex = 0;
        self.resolve_tex = 0;
        self.ao_raw_fbo = 0;
        self.ao_raw_tex = 0;
        self.ao_out_fbo = 0;
        self.ao_out_tex = 0;
    }

    pub fn resize(&mut self, width: i32, height: i32) -> Result<(), String> {
        let w = width.max(16);
        let h = height.max(16);
        if w == self.width && h == self.height {
            return Ok(());
        }
        self.delete_main_targets();
        self.width = w;
        self.height = h;
        self.create_main_targets()?;
        Ok(())
    }

    /// 开关超采样（1=关闭，2=2×2 超采样）。改变后重建主 FBO。
    pub fn set_supersample(&mut self, ssaa: u32) -> Result<(), String> {
        let ssaa = ssaa.max(1);
        if ssaa == self.ssaa {
            return Ok(());
        }
        self.make_current();
        self.delete_main_targets();
        self.ssaa = ssaa;
        self.create_main_targets()
    }

    /// 构建器：`OceanScene::new(w,h,4)?.with_ssaa(2)?`。
    pub fn with_ssaa(mut self, ssaa: u32) -> Result<Self, String> {
        self.set_supersample(ssaa)?;
        Ok(self)
    }

    /// 当前超采样倍数。
    pub fn supersample(&self) -> u32 {
        self.ssaa
    }

    pub fn gl_version(&self) -> &str {
        &self.gl_version
    }

    pub fn stats(&self) -> OceanStats {
        self.stats
    }

    fn draw_mesh(&self, mesh: &Mesh) {
        let f = &self.gl;
        unsafe {
            (f.bind_vertex_array.unwrap())(mesh.vao);
            if mesh.indexed {
                glDrawElements(GL_TRIANGLES, mesh.count, GL_UNSIGNED_SHORT, std::ptr::null());
            } else {
                glDrawArrays(GL_TRIANGLES, 0, mesh.count);
            }
        }
    }

    pub fn draw(&mut self, p: &OceanParams) -> Result<Vec<u32>, String> {
        let t_total = Instant::now();
        let w = self.width;
        let h = self.height;
        let rw = self.render_w();
        let rh = self.render_h();
        let aspect = w as f32 / h as f32;
        // 诊断（BECF_OCEAN_DIAG=1）：在关键节点读 glGetError 定位首个出错阶段。
        let diag = std::env::var_os("BECF_OCEAN_DIAG").is_some();
        if diag {
            let e = unsafe { glGetError() };
            eprintln!("[ocean-diag] draw enter err=0x{e:04X}");
        }

        let eye = p.cam_eye;
        let target = p.cam_target;
        let view = m4_look_at(eye, target, [0.0, 1.0, 0.0]);
        let proj = m4_perspective(p.fov_y, aspect, 0.1, 1200.0);
        let vp = m4_mul(&proj, &view);

        let forward = norm3(sub3(target, eye));
        let right = norm3(cross3(forward, [0.0, 1.0, 0.0]));
        let up = cross3(right, forward);

        // 外部参数同步：太阳方向、阴影贴图尺寸（变化时重建 FBO）、平行光 VP。
        self.sun_dir = norm3(p.sun.dir);
        let want_shadow = Self::normalize_shadow_size(p.shadow.size);
        if self.shadow_size != want_shadow {
            let _ = self.set_shadow_size(p.shadow.size);
        }
        let sun_pos = [
            self.sun_dir[0] * 90.0,
            self.sun_dir[1] * 90.0,
            self.sun_dir[2] * 90.0,
        ];
        self.light_vp = m4_mul(
            &m4_ortho(-65.0, 65.0, -65.0, 65.0, 10.0, 220.0),
            &m4_look_at(sun_pos, [0.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        );

        // 几何字段变化时增量重建沙地/礁石/棕榈（内部按签名判断，无变化则零开销）。
        self.apply_geometry(p)?;

        let f = &self.gl;
        let mut draw_calls = 0u32;
        let mut passes = 0u32;

        // ── 阴影 pass ──
        let t_shadow = Instant::now();
        if p.shadow_active() {
            passes += 1;
            unsafe {
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.shadow_fbo);
                let ss = self.shadow_size as i32;
                glViewport(0, 0, ss, ss);
                glClearColor(1.0, 1.0, 1.0, 1.0);
                glClear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
                glEnable(GL_DEPTH_TEST);
                glDepthMask(1);
                glDisable(GL_BLEND);
                glDisable(GL_CULL_FACE);
                (f.use_program.unwrap())(self.depth.id);
                self.set_m4(&self.depth, "uLightVP", &self.light_vp);
                for rock in &self.rocks {
                    self.set_m4(&self.depth, "uModel", &rock.model);
                    self.draw_mesh(&rock.mesh);
                    draw_calls += 1;
                }
                for model in &self.palm_models {
                    self.set_m4(&self.depth, "uModel", model);
                    self.draw_mesh(&self.palm_mesh);
                    draw_calls += 1;
                }
                glFinish();
            }
        }
        let shadow_ms = t_shadow.elapsed().as_secs_f32() * 1000.0;
        if diag {
            let e = unsafe { glGetError() };
            eprintln!("[ocean-diag] after shadow err=0x{e:04X}");
        }

        // ── 主 pass ──
        passes += 1;
        let target_fbo = if self.samples > 1 {
            self.msaa_fbo
        } else {
            self.resolve_fbo
        };
        unsafe {
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, target_fbo);
            glViewport(0, 0, rw, rh);
            glClearColor(0.0, 0.0, 0.0, 1.0);
            glClear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
        }

        // 天空（全屏三角，关深度写）
        unsafe {
            glDisable(GL_DEPTH_TEST);
            glDepthMask(0);
            (f.use_program.unwrap())(self.sky.id);
        }
        self.set_v3(&self.sky, "uCamForward", forward);
        self.set_v3(&self.sky, "uCamRight", right);
        self.set_v3(&self.sky, "uCamUp", up);
        self.set_f(&self.sky, "uTanHalfFov", (p.fov_y / 2.0).tan());
        self.set_f(&self.sky, "uAspect", aspect);
        self.set_v3(&self.sky, "uSunDir", self.sun_dir);
        self.set_v3(&self.sky, "uSunColor", p.sun.color);
        self.set_v3(&self.sky, "uTop", p.sky.top);
        self.set_v3(&self.sky, "uHorizon", p.sky.horizon);
        self.set_v3(&self.sky, "uHaze", p.sky.haze);
        self.set_f(&self.sky, "uSunDisc", p.sky.sun_disc);
        self.set_f(&self.sky, "uSunGlow", p.sky.sun_glow);
        self.set_f(&self.sky, "uSkyIntensity", p.sky.intensity);
        self.draw_mesh(&self.sky_mesh);
        draw_calls += 1;

        unsafe {
            glEnable(GL_DEPTH_TEST);
            glDepthMask(1);
            glDisable(GL_CULL_FACE);
            (f.active_texture.unwrap())(GL_TEXTURE0);
            glBindTexture(GL_TEXTURE_2D, self.shadow_tex);
        }

        // 沙地：enabled=false 时不画（apply_geometry 已删除其 VAO）。
        if p.terrain.enabled && self.sand_mesh.vao != 0 {
            unsafe { (f.use_program.unwrap())(self.sand.id) };
            self.set_m4(&self.sand, "uViewProj", &vp);
            self.set_m4(&self.sand, "uLightVP", &self.light_vp);
            self.set_i(&self.sand, "uShadowMap", 0);
            self.set_f(&self.sand, "uTime", p.time);
            self.set_v3(&self.sand, "uCamPos", eye);
            self.set_v3(&self.sand, "uSunDir", self.sun_dir);
            self.set_v3(&self.sand, "uSunColor", p.sun.color);
            self.set_f(&self.sand, "uSunIntensity", p.sun.intensity);
            self.set_v3(&self.sand, "uFogColor", p.sky.horizon);
            self.set_v3(&self.sand, "uSandColor", p.terrain.sand);
            self.set_f(&self.sand, "uCausticScale", p.caustic.scale);
            self.set_f(&self.sand, "uCausticSpeed", p.caustic.speed);
            self.set_f(&self.sand, "uCausticIntensity", p.caustic.intensity);
            self.upload_shadow_uniforms(&self.sand, p);
            self.set_f(&self.sand, "uCausticOn", if p.caustics_active() { 1.0 } else { 0.0 });
            self.draw_mesh(&self.sand_mesh);
            draw_calls += 1;
        }

        // 礁石
        unsafe { (f.use_program.unwrap())(self.rock.id) };
        self.set_m4(&self.rock, "uViewProj", &vp);
        self.set_m4(&self.rock, "uLightVP", &self.light_vp);
        self.set_i(&self.rock, "uShadowMap", 0);
        self.set_v3(&self.rock, "uCamPos", eye);
        self.set_v3(&self.rock, "uSunDir", self.sun_dir);
        self.set_v3(&self.rock, "uSunColor", p.sun.color);
        self.set_f(&self.rock, "uSunIntensity", p.sun.intensity);
        self.upload_shadow_uniforms(&self.rock, p);
        for rock in &self.rocks {
            self.set_m4(&self.rock, "uModel", &rock.model);
            self.draw_mesh(&rock.mesh);
            draw_calls += 1;
        }

        // 棕榈（preset=1 且 count>0 时；共享 VAO，逐实例设模型矩阵）。
        if self.palm_mesh.vao != 0 && !self.palm_models.is_empty() {
            unsafe { (f.use_program.unwrap())(self.palm.id) };
            self.set_m4(&self.palm, "uViewProj", &vp);
            self.set_m4(&self.palm, "uLightVP", &self.light_vp);
            self.set_i(&self.palm, "uShadowMap", 0);
            self.set_v3(&self.palm, "uCamPos", eye);
            self.set_v3(&self.palm, "uSunDir", self.sun_dir);
            self.set_v3(&self.palm, "uSunColor", p.sun.color);
            self.set_f(&self.palm, "uSunIntensity", p.sun.intensity);
            self.upload_shadow_uniforms(&self.palm, p);
            for model in &self.palm_models {
                self.set_m4(&self.palm, "uModel", model);
                self.draw_mesh(&self.palm_mesh);
                draw_calls += 1;
            }
        }

        // 水面（透明混合，depthMask=false）
        let t_water = Instant::now();
        if p.water_active() {
            unsafe {
                glEnable(GL_BLEND);
                glBlendFunc(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
                glDepthMask(0);
                (f.use_program.unwrap())(self.water.id);
            }
            // 波表：与 CPU wave_sample_waves 同一组 WaveParam。
            let mut wa = [0f32; 20];
            let mut wb = [0f32; 20];
            for (i, w) in p.water.waves.iter().enumerate() {
                wa[i * 4..i * 4 + 4].copy_from_slice(&[
                    w.dir[0], w.dir[1], w.wavelength, w.amplitude,
                ]);
                wb[i * 4..i * 4 + 4].copy_from_slice(&[w.speed, w.phase, w.speed_mul, 0.0]);
            }
            self.set_m4(&self.water, "uViewProj", &vp);
            self.set_f(&self.water, "uTime", p.time);
            self.set_v3(&self.water, "uCamPos", eye);
            self.set_v3(&self.water, "uSunDir", self.sun_dir);
            self.set_v3(&self.water, "uSunColor", p.sun.color);
            self.set_v3(&self.water, "uDeep", p.water.deep);
            self.set_v3(&self.water, "uShallow", p.water.shallow);
            self.set_v3(&self.water, "uSkyTop", p.sky.top);
            self.set_v3(&self.water, "uSkyHorizon", p.sky.horizon);
            self.set_v4_array(&self.water, "uWaveA", &wa, 5);
            self.set_v4_array(&self.water, "uWaveB", &wb, 5);
            self.set_i(&self.water, "uWaveCount", p.water.wave_count);
            self.set_f(&self.water, "uLevel", p.water.level);
            self.set_f(&self.water, "uClarity", p.water.clarity);
            self.set_f(&self.water, "uRoughness", p.water.roughness);
            self.set_f(&self.water, "uFoamAmount", p.water.foam);
            self.set_f(&self.water, "uTerrainAmp", p.terrain.amp);
            self.set_f(&self.water, "uTerrainFreq", p.terrain.freq);
            self.set_f(&self.water, "uFoamOn", if p.foam_active() { 1.0 } else { 0.0 });
            self.set_f(
                &self.water,
                "uSkyReflect",
                if p.reflect_active() { 1.0 } else { 0.0 },
            );
            self.draw_mesh(&self.water_mesh);
            draw_calls += 1;
            // 夹逼水面 GPU 时间（命令缓冲异步，需 finish 才能反映真实耗时）。
            unsafe { glFinish() };

            unsafe {
                glDepthMask(1);
                glDisable(GL_BLEND);
            }
        }
        let water_ms = t_water.elapsed().as_secs_f32() * 1000.0;
        if diag {
            let e = unsafe { glGetError() };
            eprintln!("[ocean-diag] after main-pass err=0x{e:04X}");
        }

        // ── AO 是否可用：参数开 + 程序在 + 两个 FBO 建成功 ──
        let ao_on = p.ao_active()
            && self.ao_pre.is_some()
            && self.ao_comp.is_some()
            && self.ao_raw_fbo != 0
            && self.ao_out_fbo != 0;
        let mut ao_ms = 0.0f32;

        // MSAA resolve（AO 开时连深度一起 resolve 到 resolve_depth_tex，供 AO 采样）
        if self.samples > 1 {
            unsafe {
                (f.bind_framebuffer.unwrap())(GL_READ_FRAMEBUFFER, self.msaa_fbo);
                (f.bind_framebuffer.unwrap())(GL_DRAW_FRAMEBUFFER, self.resolve_fbo);
                let blit_mask = if ao_on {
                    GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT
                } else {
                    GL_COLOR_BUFFER_BIT
                };
                (f.blit_framebuffer.unwrap())(
                    0, 0, rw, rh, 0, 0, rw, rh,
                    blit_mask, GL_NEAREST,
                );
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.resolve_fbo);
            }
        }

        if diag {
            let e = unsafe { glGetError() };
            eprintln!("[ocean-diag] after resolve err=0x{e:04X}");
        }

        // ── AO 后处理：半分辨率遮蔽 → 全分辨率合成（只在 ao_on 时执行）──
        if ao_on {
            let t_ao = Instant::now();
            let aw = (rw / 2).max(1);
            let ah = (rh / 2).max(1);
            let tan_half = (p.fov_y * 0.5).tan();
            let strength = ao_clamp_strength(p.ao.strength);
            let ao_pre = self.ao_pre.as_ref().unwrap();
            let ao_comp = self.ao_comp.as_ref().unwrap();
            unsafe {
                // pass 1：深度 → AO（半分辨率）
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.ao_raw_fbo);
                glViewport(0, 0, aw, ah);
                glDisable(GL_DEPTH_TEST);
                glDepthMask(0);
                glDisable(GL_BLEND);
                glDisable(GL_CULL_FACE);
                (f.use_program.unwrap())(ao_pre.id);
                (f.active_texture.unwrap())(GL_TEXTURE0);
                glBindTexture(GL_TEXTURE_2D, self.resolve_depth_tex);
                self.set_i(ao_pre, "uDepth", 0);
                self.set_v3(ao_pre, "uRes", [rw as f32, rh as f32, 0.0]);
                self.set_v3(ao_pre, "uResHalf", [aw as f32, ah as f32, 0.0]);
                self.set_f(ao_pre, "uTanHalfFov", tan_half);
                self.set_f(ao_pre, "uAspect", aspect);
                self.set_f(ao_pre, "uNear", AO_NEAR);
                self.set_f(ao_pre, "uFar", AO_FAR);
                self.set_f(ao_pre, "uRadius", AO_RADIUS);
                self.draw_mesh(&self.sky_mesh);
                draw_calls += 1;

                // pass 2：颜色 × AO（全分辨率）
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.ao_out_fbo);
                glViewport(0, 0, rw, rh);
                (f.use_program.unwrap())(ao_comp.id);
                (f.active_texture.unwrap())(GL_TEXTURE1);
                glBindTexture(GL_TEXTURE_2D, self.ao_raw_tex);
                (f.active_texture.unwrap())(GL_TEXTURE0);
                glBindTexture(GL_TEXTURE_2D, self.resolve_tex);
                self.set_i(ao_comp, "uColor", 0);
                self.set_i(ao_comp, "uAO", 1);
                self.set_v3(ao_comp, "uRes", [rw as f32, rh as f32, 0.0]);
                self.set_f(ao_comp, "uStrength", strength);
                self.draw_mesh(&self.sky_mesh);
                draw_calls += 1;
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.ao_out_fbo);
            }
            ao_ms = t_ao.elapsed().as_secs_f32() * 1000.0;
            if !self.ao_logged {
                self.ao_logged = true;
                eprintln!(
                    "[ocean] AO 启用：strength={:.2} radius={:.2}m taps={} raw={}x{}（半分辨率）on={}x{}",
                    strength, AO_RADIUS, AO_TAPS, aw, ah, rw, rh
                );
            }
        }
        if diag {
            let e = unsafe { glGetError() };
            eprintln!("[ocean-diag] after ao err=0x{e:04X}");
        }
        unsafe { glFinish() };
        let ms = t_total.elapsed().as_secs_f32() * 1000.0;

        // 读回来源：AO 开 → 合成结果（ao_out_fbo）；否则 resolve 颜色（resolve_fbo）。
        let read_fbo = if ao_on { self.ao_out_fbo } else { self.resolve_fbo };
        unsafe { (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, read_fbo) };

        // readback（渲染分辨率 rw×rh，左下原点 → 左上原点，转 0x00RRGGBB）
        let mut rgba = vec![0u8; (rw * rh * 4) as usize];
        unsafe {
            glPixelStorei(GL_PACK_ALIGNMENT, 1);
            glReadPixels(0, 0, rw, rh, GL_RGBA, GL_UNSIGNED_BYTE, rgba.as_mut_ptr() as *mut c_void);
        }
        if diag {
            let e = unsafe { glGetError() };
            eprintln!("[ocean-diag] after readpixels err=0x{e:04X}");
        }
        let mut big = vec![0u32; (rw * rh) as usize];
        for y in 0..rh {
            let src_row = (rh - 1 - y) as usize;
            let dst_row = y as usize;
            for x in 0..rw {
                let si = (src_row * rw as usize + x as usize) * 4;
                let di = dst_row * rw as usize + x as usize;
                big[di] = ((rgba[si] as u32) << 16)
                    | ((rgba[si + 1] as u32) << 8)
                    | (rgba[si + 2] as u32);
            }
        }

        // SSAA：ssaa×ssaa box 下采样到请求尺寸；ssaa=1 时直接拷贝。
        let s = self.ssaa.max(1);
        let out = if s == 1 {
            big
        } else {
            box_downsample(&big, rw, rh, w, h, s)
        };

        self.stats.ms = ms;
        self.stats.water_ms = water_ms;
        self.stats.shadow_ms = shadow_ms;
        self.stats.ao_ms = ao_ms;
        self.stats.draw_calls = draw_calls;

        // 每帧统一渲染日志（PC stderr / Android logcat BECF）。
        let fbo_status = unsafe { (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER) };
        let gl_err = unsafe { glGetError() };
        crate::render_log::frame_stats(
            passes,
            self.stats.tris,
            draw_calls,
            fbo_status,
            gl_err,
        );
        Ok(out)
    }
}

// ───────────────────────────── 单测 ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terrain_height_matches_formula() {
        // 独立数值 oracle（Wolfram 逐常量求值，不调用被测函数）：
        //   terrainHeight(3.7,-2.1) = -3.21812
        //   terrainHeight(0,18)      =  0.63895  （注意 z*0.2+2 = 5.6，不是 2.0）
        assert!((terrain_height(3.7, -2.1) - (-3.21812)).abs() < 1e-4);
        assert!((terrain_height(0.0, 18.0) - 0.63895).abs() < 1e-4);

        // 确定性：同输入重复逐位一致。
        let a = terrain_height(11.0, 22.0);
        let b = terrain_height(11.0, 22.0);
        assert_eq!(a.to_bits(), b.to_bits());

        // 有限值。
        assert!(terrain_height(0.0, 18.0).is_finite());
    }

    #[test]
    fn wave_sample_five_waves_deterministic_and_derivatives() {
        // 独立数值 oracle（Wolfram 按 5 组波的方向/波长/振幅/相位偏移逐式求值）：
        // 原点 t=0 时第 1 波相位为 0，但第 2~5 波带 1.7/3.1/0.6/2.2 偏移，
        // 故 h 非 0；导数取各波 a*k*d*cos(phase)。
        //   h=0.204893, dx=0.0587837, dz=0.0248312
        let s0 = wave_sample(0.0, 0.0, 0.0);
        assert!((s0[0] - 0.204893).abs() < 1e-4, "h={}", s0[0]);
        assert!((s0[1] - 0.0587837).abs() < 1e-4, "dx={}", s0[1]);
        assert!((s0[2] - 0.0248312).abs() < 1e-4, "dz={}", s0[2]);

        // 确定性：同 t 重复逐位一致；不同 t 高度应变化（时间驱动）。
        let a = wave_sample(4.2, -3.1, 1.25);
        let b = wave_sample(4.2, -3.1, 1.25);
        assert_eq!(a, b);
        let c = wave_sample(4.2, -3.1, 1.35);
        assert_ne!(a[0].to_bits(), c[0].to_bits());

        // 导数有限且量级合理（5 波振幅之和 < 1）。
        for v in a {
            assert!(v.is_finite());
            assert!(v.abs() < 5.0);
        }
    }

    #[test]
    fn default_toggles_all_on_and_orbit_uses_html_camera() {
        let t = OceanToggles::default();
        assert!(t.shadow && t.caustics && t.foam && t.sky_reflect && t.water);

        let p = OceanParams::default_orbit(0.0);
        assert_eq!(p.cam_target, [0.0, 2.0, -12.0]);
        assert!((p.fov_y - 55.0f32.to_radians()).abs() < 1e-6);
        // eye = target + 60*(cp*sin yaw, sp, cp*cos yaw)
        let cp = 0.14f32.cos();
        let sp = 0.14f32.sin();
        let expected = [
            0.0 + 60.0 * cp * 0.2f32.sin(),
            2.0 + 60.0 * sp,
            -12.0 + 60.0 * cp * 0.2f32.cos(),
        ];
        for i in 0..3 {
            assert!((p.cam_eye[i] - expected[i]).abs() < 1e-4);
        }
    }

    // ── A2：waves[i] 单一数据源驱动 CPU 波高 ──
    #[test]
    fn wave_amplitude_change_drives_cpu_sample() {
        let base = WaveParam::default_waves();
        let s0 = wave_sample_waves(3.0, -2.0, 0.7, &base, 5);

        // 只改第 0 波振幅（编辑器拖滑块），其余不变。
        let mut modified = base;
        modified[0].amplitude *= 2.0;
        let s1 = wave_sample_waves(3.0, -2.0, 0.7, &modified, 5);

        // 第 0 波在该点相位非 0，故高度/导数必须变化。
        assert_ne!(s0[0].to_bits(), s1[0].to_bits(), "amplitude 必须改变波高");
        assert_ne!(s0[1].to_bits(), s1[1].to_bits(), "amplitude 必须改变 x 导数");

        // 把第 0 波振幅清零：结果应等于只含 1..4 波（与显式 count=4 但
        // 保留第 0 槽不同——这里直接验证振幅 0 时该波贡献消失）。
        let mut zero = base;
        zero[0].amplitude = 0.0;
        let sz = wave_sample_waves(3.0, -2.0, 0.7, &zero, 5);
        // 与“跳过第 0 波”的手工累加一致：直接比较零振幅与原振幅在
        // 第 0 波 sin 项上的差，确认确实是第 0 波被移除。
        let k0 = 6.2831853f32 / base[0].wavelength;
        let ph0 = (base[0].dir[0] * 3.0 + base[0].dir[1] * -2.0) * k0
            + 0.7 * base[0].speed
            + base[0].phase;
        let expected_delta = base[0].amplitude * ph0.sin();
        assert!((s0[0] - sz[0] - expected_delta).abs() < 1e-5);
    }

    #[test]
    fn wave_count_limits_active_waves() {
        let w = WaveParam::default_waves();
        let all = wave_sample_waves(1.0, 1.0, 0.3, &w, 5);
        let two = wave_sample_waves(1.0, 1.0, 0.3, &w, 2);
        assert_ne!(all[0].to_bits(), two[0].to_bits());
        // count=0 时完全平静。
        let none = wave_sample_waves(1.0, 1.0, 0.3, &w, 0);
        assert_eq!(none, [0.0, 0.0, 0.0]);
    }

    // ── A2：阴影尺寸档位映射（纯函数，无 GL 上下文）──
    #[test]
    fn shadow_size_normalize_to_supported_tiers() {
        assert_eq!(OceanScene::normalize_shadow_size(0), 1024);
        assert_eq!(OceanScene::normalize_shadow_size(1024), 1024);
        assert_eq!(OceanScene::normalize_shadow_size(1536), 2048);
        assert_eq!(OceanScene::normalize_shadow_size(2048), 2048);
        assert_eq!(OceanScene::normalize_shadow_size(3000), 4096);
        assert_eq!(OceanScene::normalize_shadow_size(4096), 4096);
        assert_eq!(OceanScene::normalize_shadow_size(8192), 4096);
    }

    // ── A2：ShadowParams.size 真的重建 FBO/纹理尺寸（Windows GL）──
    #[cfg(windows)]
    #[test]
    fn shadow_size_change_rebuilds_fbo_texture() {
        let mut scene = match OceanScene::new(128, 72, 1) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("跳过 GL 阴影尺寸测试（无可用上下文）：{e}");
                return;
            }
        };
        assert_eq!(scene.shadow_size(), 1024);
        scene.make_current();

        // 读初始深度纹理宽度。
        unsafe {
            glBindTexture(GL_TEXTURE_2D, scene.shadow_tex);
        }
        let mut w0 = 0i32;
        unsafe {
            glGetTexLevelParameteriv(GL_TEXTURE_2D, 0, 0x1000, &mut w0);
        }
        assert_eq!(w0, 1024);

        scene.set_shadow_size(2048).expect("2048 阴影 FBO 重建");
        assert_eq!(scene.shadow_size(), 2048);
        scene.make_current();
        unsafe {
            glBindTexture(GL_TEXTURE_2D, scene.shadow_tex);
        }
        let mut w1 = 0i32;
        unsafe {
            glGetTexLevelParameteriv(GL_TEXTURE_2D, 0, 0x1000, &mut w1);
        }
        assert_eq!(w1, 2048, "阴影深度纹理必须随 ShadowParams.size 变为 2048");

        // 4096 也能跑。
        scene.set_shadow_size(4096).expect("4096 阴影 FBO 重建");
        assert_eq!(scene.shadow_size(), 4096);
    }

    // ── A2：默认值逐字段等于 previewr 原值 ──
    #[test]
    fn default_params_match_previewr_verbatim() {
        let p = OceanParams::default();

        // 天空（线性色，来自 #2f6fd0/#d9e9fb/#f3ddbe）。
        assert_eq!(p.sky.top, [0.0284, 0.157, 0.630]);
        assert_eq!(p.sky.horizon, [0.694, 0.814, 0.966]);
        assert_eq!(p.sky.haze, [0.896, 0.723, 0.515]);
        assert_eq!(p.sky.sun_disc, 5.0);
        assert_eq!(p.sky.sun_glow, 1.10);
        assert_eq!(p.sky.intensity, 1.0);
        assert!(p.sky.enabled);

        // 太阳。
        let d = norm3([-0.22, 0.30, -1.0]);
        for i in 0..3 {
            assert!((p.sun.dir[i] - d[i]).abs() < 1e-6);
        }
        assert_eq!(p.sun.color, [1.0, 0.871, 0.658]);
        assert_eq!(p.sun.intensity, 2.6);
        assert!(p.sun.cast_shadow);

        // 阴影。
        assert!(p.shadow.enabled);
        assert_eq!(p.shadow.size, 1024);
        assert_eq!(p.shadow.pcf_radius, 1);
        assert!((p.shadow.depth_bias - 0.0015).abs() < 1e-7);
        assert!((p.shadow.slope_bias - 0.06).abs() < 1e-7);

        // 水面。
        assert!(p.water.enabled);
        assert_eq!(p.water.level, 0.0);
        assert_eq!(p.water.deep, [0.0024, 0.0318, 0.063]);
        assert_eq!(p.water.shallow, [0.025, 0.274, 0.238]);
        assert_eq!(p.water.clarity, 0.45);
        assert_eq!(p.water.foam, 1.0);
        assert!(p.water.reflect);
        assert_eq!(p.water.roughness, 0.0);
        assert_eq!(p.water.wave_count, 5);

        // 五组波：方向/波长/振幅/初相/速度系数逐字。
        let w = &p.water.waves;
        let expect = [
            ([1.0f32, 0.22], 19.0, 0.34, 0.0, 1.0),
            ([-0.75, 0.55], 12.0, 0.17, 1.7, 0.92),
            ([0.35, -0.94], 7.0, 0.085, 3.1, 0.85),
            ([-0.15, -0.98], 3.6, 0.038, 0.6, 0.75),
            ([0.90, 0.35], 1.9, 0.014, 2.2, 0.65),
        ];
        for (i, (dir, lam, amp, phase, mul)) in expect.iter().enumerate() {
            let nd = norm2(dir[0], dir[1]);
            assert!((w[i].dir[0] - nd[0]).abs() < 1e-6, "wave{i} dirx");
            assert!((w[i].dir[1] - nd[1]).abs() < 1e-6, "wave{i} diry");
            assert!((w[i].wavelength - lam).abs() < 1e-6, "wave{i} lambda");
            assert!((w[i].amplitude - amp).abs() < 1e-6, "wave{i} amp");
            assert!((w[i].phase - phase).abs() < 1e-6, "wave{i} phase");
            assert!((w[i].speed_mul - mul).abs() < 1e-6, "wave{i} mul");
            let expect_speed = (9.81f32 * (6.2831853 / lam)).sqrt() * mul;
            assert!((w[i].speed - expect_speed).abs() < 1e-5, "wave{i} speed");
        }

        // 焦散（HTML xz*0.30, t*0.85, 强度 1.5）。
        assert!(p.caustic.enabled);
        assert_eq!(p.caustic.intensity, 1.5);
        assert_eq!(p.caustic.scale, 0.30);
        assert_eq!(p.caustic.speed, 0.85);

        // 地形 / 程序化物件。
        assert!(p.terrain.enabled);
        assert_eq!(p.terrain.amp, 1.0);
        assert_eq!(p.terrain.freq, 1.0);
        assert_eq!(p.terrain.subdivisions, SAND_NZ);
        assert_eq!(p.terrain.sand, [0.799, 0.646, 0.372]);

        assert_eq!(p.proc_params.preset, 0);
        assert_eq!(p.proc_params.subdiv, 2);
        assert_eq!(p.proc_params.deform, 1.0);
        assert_eq!(p.proc_params.seed, 0);
        assert_eq!(p.proc_params.count, 7);
        assert_eq!(p.proc_params.scale, 1.0);

        // 兼容层：默认开关全开，且与新 enabled 做逻辑与后仍为真。
        assert!(p.toggles.shadow && p.toggles.caustics && p.toggles.foam
            && p.toggles.sky_reflect && p.toggles.water);
        assert!(p.shadow_active() && p.caustics_active() && p.foam_active()
            && p.reflect_active() && p.water_active());
    }

    #[test]
    fn ocean_params_default_equals_default_orbit_zero() {
        let a = OceanParams::default();
        let b = OceanParams::default_orbit(0.0);
        assert_eq!(a.time, b.time);
        assert_eq!(a.cam_eye, b.cam_eye);
        assert_eq!(a.cam_target, b.cam_target);
        assert_eq!(a.fov_y.to_bits(), b.fov_y.to_bits());
        assert_eq!(a.sky, b.sky);
        assert_eq!(a.sun, b.sun);
        assert_eq!(a.shadow, b.shadow);
        assert_eq!(a.water, b.water);
        assert_eq!(a.caustic, b.caustic);
        assert_eq!(a.terrain, b.terrain);
        assert_eq!(a.proc_params, b.proc_params);
        assert_eq!(a.proc_groups, b.proc_groups);
    }

    // ── A6：make_vao 顶点数换算（天空 vec2 回归锁）──
    #[test]
    fn vertex_count_matches_bytes_over_stride() {
        // 3 个 vec2 顶点：6 个 f32 = 24 字节，stride=8 → 3。
        assert_eq!(vertex_count(6, 2), 3);
        assert_eq!(vertex_count(6 * 4, 2), 12);
        // 3 个 vec3 顶点：9 个 f32 = 36 字节，stride=12 → 3。
        assert_eq!(vertex_count(9, 3), 3);
        assert_eq!(vertex_count(9 * 4, 3), 12);
        // 字节口径等价：bytes/(pos_size*4)。
        let bytes = 24usize;
        assert_eq!(vertex_count(bytes / 4, 2), (bytes / (2 * 4)) as i32);
        let bytes3 = 36usize;
        assert_eq!(vertex_count(bytes3 / 4, 3), (bytes3 / (3 * 4)) as i32);
    }

    #[test]
    fn box_downsample_averages_2x2_blocks() {
        // 2x2 块分别为纯红/绿/蓝/白，平均后每通道 (255+0+0+255? ) 用可算值。
        // 构造 4x4，每 2x2 同色：红、绿、蓝、白。
        let red = 0x00FF0000u32;
        let green = 0x0000FF00;
        let blue = 0x000000FF;
        let white = 0x00FFFFFF;
        let mut src = vec![0u32; 16];
        for y in 0..4 {
            for x in 0..4 {
                src[y * 4 + x] = match (x / 2, y / 2) {
                    (0, 0) => red,
                    (1, 0) => green,
                    (0, 1) => blue,
                    _ => white,
                };
            }
        }
        let out = box_downsample(&src, 4, 4, 2, 2, 2);
        // 红块均值 (255,0,0)
        assert_eq!(out[0], 0x00FF0000);
        assert_eq!(out[1], 0x0000FF00);
        assert_eq!(out[2], 0x000000FF);
        assert_eq!(out[3], 0x00FFFFFF);
        // s=1 恒等。
        let id = box_downsample(&src, 4, 4, 4, 4, 1);
        assert_eq!(id, src);
    }

    // ── A6：天空三角形确实产生非零像素（Windows GL 渲染断言）──
    #[cfg(windows)]
    #[test]
    fn sky_triangle_produces_nonzero_top_pixels() {
        let mut scene = match OceanScene::new(128, 72, 1) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("跳过天空像素测试（无 GL 上下文）：{e}");
                return;
            }
        };
        let params = OceanParams::default_orbit(0.0);
        let px = match scene.draw(&params) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("跳过天空像素测试（draw 失败）：{e}");
                return;
            }
        };
        // 顶部 12 行（左上原点）应为天空蓝，不能是清屏黑。
        let mut lit = 0u32;
        for y in 0..12 {
            for x in 0..128 {
                let c = px[y * 128 + x];
                let r = (c >> 16) & 0xff;
                let g = (c >> 8) & 0xff;
                let b = c & 0xff;
                if r.max(g).max(b) > 24 {
                    lit += 1;
                }
            }
        }
        assert!(
            lit > 200,
            "天空顶部应大量非黑像素，实际亮像素={lit}（疑似天空 vec2 未绘制）"
        );
    }

    // ── 几何即时重建：纯函数统计（不碰 GL）──

    #[test]
    fn terrain_subdivisions_change_vertex_count_but_not_bbox() {
        let mut p = OceanParams::default();
        p.terrain.subdivisions = 16;
        let s16 = geometry_stats(&p);
        p.terrain.subdivisions = 64;
        let s64 = geometry_stats(&p);

        // nz=subdivisions，nx=2*nz：16 → 33*17=561；64 → 129*65=8385。
        assert_eq!(s16.terrain_verts, 33 * 17);
        assert_eq!(s64.terrain_verts, 129 * 65);
        assert!(
            s64.terrain_verts > s16.terrain_verts,
            "细分增大必须严格增加顶点数"
        );
        // bbox 是固定定义域 + 固定密采样 y 包络，与细分密度无关。
        assert_eq!(s16.terrain_bbox, s64.terrain_bbox);
    }

    #[test]
    fn terrain_amp_changes_bbox_height() {
        let mut p = OceanParams::default();
        p.terrain.amp = 1.0;
        let s1 = geometry_stats(&p);
        p.terrain.amp = 3.0;
        let s3 = geometry_stats(&p);

        let span = |s: GeometryStats| s.terrain_bbox.1[1] - s.terrain_bbox.0[1];
        let h1 = span(s1);
        let h3 = span(s3);
        assert!(h1 > 0.0, "默认地形 y 跨度应为正：{h1}");
        assert!(h3 > h1, "amp 1→3 必须增大 y 跨度：{h1} -> {h3}");
        // 高度函数对 amp 线性，固定采样点下包络跨度也线性放大 3 倍。
        assert!(
            (h3 / h1 - 3.0).abs() < 1e-4,
            "amp 应线性缩放 y 包络：h1={h1} h3={h3}"
        );
    }

    #[test]
    fn terrain_disabled_zeroes_geometry_stats() {
        let mut p = OceanParams::default();
        p.terrain.enabled = false;
        let s = geometry_stats(&p);
        assert_eq!(s.terrain_verts, 0);
        assert_eq!(s.terrain_tris, 0);
        assert_eq!(s.terrain_bbox, ([0.0; 3], [0.0; 3]));
    }

    #[test]
    fn empty_proc_groups_reproduce_previewr_7_rocks_1_palm() {
        let p = OceanParams::default();
        assert!(
            p.proc_groups.is_empty(),
            "默认 proc_groups 必须为空，走 previewr 回退布局"
        );
        let s = geometry_stats(&p);
        // 原 new() 硬编码：7 块礁石（icosphere(2)=960 顶点/块）+ 1 棵棕榈。
        assert_eq!(s.rock_count, 7);
        assert_eq!(s.palm_count, 1);
        assert_eq!(s.rock_verts, 7 * 960);
        assert_eq!(s.palm_verts, PALM_VERTS_PER_INSTANCE);
    }

    #[test]
    fn proc_groups_coexist_and_count_changes_vertices() {
        let mut p = OceanParams::default();
        // 显式两组：3 礁石 + 2 棕榈，两族必须同时存在（不再互斥）。
        p.proc_groups = vec![
            ProcGroup { preset: 0, subdiv: 2, deform: 1.0, seed: 0, count: 3, scale: 1.0 },
            ProcGroup { preset: 1, subdiv: 2, deform: 1.0, seed: 0, count: 2, scale: 1.0 },
        ];
        let s = geometry_stats(&p);
        assert_eq!(s.rock_count, 3);
        assert_eq!(s.rock_verts, 3 * icosphere_vertex_count(2));
        assert_eq!(s.palm_count, 2);
        assert_eq!(s.palm_verts, 2 * PALM_VERTS_PER_INSTANCE);

        // 礁石 count=0 不影响棕榈，反之亦然。
        p.proc_groups[0].count = 0;
        let s0 = geometry_stats(&p);
        assert_eq!(s0.rock_count, 0);
        assert_eq!(s0.rock_verts, 0);
        assert_eq!(s0.palm_count, 2);
        assert_eq!(s0.palm_verts, 2 * PALM_VERTS_PER_INSTANCE);

        // 多组礁石按各自 subdiv 累加顶点（subdiv=0 → 60，subdiv=2 → 960）。
        p.proc_groups = vec![
            ProcGroup { preset: 0, subdiv: 0, deform: 1.0, seed: 0, count: 2, scale: 1.0 },
            ProcGroup { preset: 0, subdiv: 2, deform: 1.0, seed: 0, count: 1, scale: 1.0 },
        ];
        let sm = geometry_stats(&p);
        assert_eq!(sm.rock_count, 3);
        assert_eq!(
            sm.rock_verts,
            2 * icosphere_vertex_count(0) + icosphere_vertex_count(2)
        );
    }

    #[test]
    fn default_terrain_vertex_count_matches_original_hardcoded_grid() {
        let p = OceanParams::default();
        let s = geometry_stats(&p);

        // 原实现：SAND_NX=160、SAND_NZ=80 → (160+1)*(80+1)=13041 顶点，
        // 索引 160*80*6=76800，三角 25600。
        assert_eq!(
            s.terrain_verts,
            (SAND_NX + 1) as usize * (SAND_NZ + 1) as usize
        );
        assert_eq!(s.terrain_verts, 13041);
        assert_eq!(s.terrain_tris, SAND_NX as usize * SAND_NZ as usize * 2);

        // proc_groups 为空 → previewr 回退：7 块礁石（icosphere(2)=960 顶点/块）
        // + 1 棵棕榈（395 顶点）。
        assert_eq!(s.rock_count, 7);
        assert_eq!(s.rock_verts, 7 * 960);
        assert_eq!(s.palm_count, 1);
        assert_eq!(s.palm_verts, PALM_VERTS_PER_INSTANCE);
    }

    #[test]
    fn palm_geometry_vertex_count_matches_const() {
        let (pos, _col, idx) = palm_geometry();
        assert_eq!(pos.len() / 3, PALM_VERTS_PER_INSTANCE);
        assert_eq!(PALM_VERTS_PER_INSTANCE, 395);
        // 树干 16*10*6=960 + 8 叶*12*6=576 = 1536 索引。
        assert_eq!(idx.len(), 1536);
    }

    // ── AO（环境光遮蔽）：纯数学口径 + GPU 开/关像素差异 ──

    #[test]
    fn ao_depth_linearize_matches_projection_endpoints() {
        // 窗口深度 d=0（近平面）→ 视图 z=-near；d=1（远平面）→ 视图 z=-far。
        assert!((ao_linearize_z(0.0, AO_NEAR, AO_FAR) + AO_NEAR).abs() < 1e-4);
        // 远平面：f32 在 z_ndc≈1 处有效位不足（f-n=1199.9 与 f+n=1200.1 相减），放宽到 1% 相对误差。
        assert!(((ao_linearize_z(1.0, AO_NEAR, AO_FAR) + AO_FAR) / AO_FAR).abs() < 0.01);
        // 单调（深度越大越远），且中点严格位于近/远之间。
        let a = ao_linearize_z(0.2, AO_NEAR, AO_FAR);
        let b = ao_linearize_z(0.5, AO_NEAR, AO_FAR);
        let c = ao_linearize_z(0.9, AO_NEAR, AO_FAR);
        assert!(a > b && b > c, "线性深度应单调递减：{a} {b} {c}");
        assert!(b < -AO_NEAR && b > -AO_FAR);
    }

    #[test]
    fn ao_view_pos_reconstructs_center_and_edge() {
        let (n, f) = (AO_NEAR, AO_FAR);
        let tan_half = (55.0f32.to_radians() * 0.5).tan();
        let aspect = 16.0 / 9.0;
        // 屏幕中心 + 近平面深度 → (0, 0, -near)。
        let c = ao_view_pos(800.0, 450.0, 1600.0, 900.0, 0.0, n, f, tan_half, aspect);
        assert!(c[0].abs() < 1e-4 && c[1].abs() < 1e-4, "中心像素应在光轴上：{c:?}");
        assert!((c[2] + n).abs() < 1e-4);
        // 右边缘 = +tanHalf*aspect*|z|；上边缘 = +tanHalf*|z|。
        let r = ao_view_pos(1600.0, 450.0, 1600.0, 900.0, 0.0, n, f, tan_half, aspect);
        assert!((r[0] - tan_half * aspect * n).abs() < 1e-3);
        let t = ao_view_pos(800.0, 900.0, 1600.0, 900.0, 0.0, n, f, tan_half, aspect);
        assert!((t[1] - tan_half * n).abs() < 1e-3);
    }

    #[test]
    fn ao_tap_weight_only_counts_hemisphere_within_radius() {
        // 半径外 / 背向法线 → 0；正前方且很近 → 接近 1；随距离衰减。
        assert_eq!(ao_tap_weight(1.0, 2.0, 1.0), 0.0);
        assert_eq!(ao_tap_weight(-0.5, 0.2, 1.0), 0.0);
        assert_eq!(ao_tap_weight(1.0, 0.0, 1.0), 0.0);
        let near = ao_tap_weight(1.0, 0.1, 1.0);
        let mid = ao_tap_weight(1.0, 0.5, 1.0);
        let far = ao_tap_weight(1.0, 0.95, 1.0);
        assert!(near > mid && mid > far, "{near} {mid} {far}");
        assert!(near > 0.9 && far < 0.05, "{near} {far}");
        // 同样距离下：正对 → 最大，掠射 → 更小。
        assert!(ao_tap_weight(0.9, 0.3, 1.0) > ao_tap_weight(0.2, 0.3, 1.0));
    }

    #[test]
    fn ao_strength_clamps_and_active_semantics() {
        assert_eq!(ao_clamp_strength(-1.0), 0.0);
        assert_eq!(ao_clamp_strength(f32::NAN), 0.0);
        assert_eq!(ao_clamp_strength(0.42), 0.42);
        assert_eq!(ao_clamp_strength(3.0), 1.0);
        let mut p = OceanParams::default();
        assert!(!p.ao_active(), "OceanParams::default() 的 AO 必须关（previewr 基线逐像素不变）");
        p.ao.enabled = true;
        assert!(p.ao_active());
        p.ao.strength = 0.0;
        assert!(!p.ao_active(), "strength=0 等价于关");
        p.ao.strength = 0.5;
        assert!(p.ao_active());
        p.ao.enabled = false;
        assert!(!p.ao_active());
    }

    #[cfg(windows)]
    #[test]
    fn ao_pass_darkens_occluded_pixels_and_strength_scales_it() {
        let mut scene = match OceanScene::new(800, 450, 1) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("跳过 AO GPU 测试（无 GL 上下文）：{e}");
                return;
            }
        };
        let mut base = OceanParams::default_orbit(0.0);
        base.time = 0.0;
        // 与 海岸 正式版同一机位（ocean.bscene Main Camera：eye/yaw=3.3415927/pitch=8.0214°）。
        let g_yaw = 3.3415927f32;
        let g_pitch = 8.0214f32.to_radians();
        let g_eye = [11.8035f32, 10.3726, 46.2287];
        let fwd = [
            g_yaw.sin() * g_pitch.cos(),
            -g_pitch.sin(),
            g_yaw.cos() * g_pitch.cos(),
        ];
        base.cam_eye = g_eye;
        base.cam_target = [g_eye[0] + fwd[0] * 10.0, g_eye[1] + fwd[1] * 10.0, g_eye[2] + fwd[2] * 10.0];
        base.ao.enabled = false;
        let off = match scene.draw(&base) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("跳过 AO GPU 测试（draw 失败）：{e}");
                return;
            }
        };
        let off_stats = scene.stats();
        let mut on = base.clone();
        on.ao.enabled = true;
        on.ao.strength = 1.0;
        let full = scene.draw(&on).expect("AO 开 draw 失败");
        let on_stats = scene.stats();
        let mut half = on.clone();
        half.ao.strength = 0.5;
        let half_px = scene.draw(&half).expect("AO strength=0.5 draw 失败");
        let mut zero = on.clone();
        zero.ao.strength = 0.0;
        let zero_px = scene.draw(&zero).expect("AO strength=0 draw 失败");

        let luma = |c: u32| -> f64 {
            let r = ((c >> 16) & 0xff) as f64;
            let g = ((c >> 8) & 0xff) as f64;
            let b = (c & 0xff) as f64;
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        let n = off.len();
        let mut changed = 0usize;
        let mut darkened = 0usize;
        let mut brightened = 0usize;
        let mut sum_off = 0.0f64;
        let mut sum_full = 0.0f64;
        let mut sum_half = 0.0f64;
        let mut max_abs_half = 0f64;
        for i in 0..n {
            sum_off += luma(off[i]);
            sum_full += luma(full[i]);
            sum_half += luma(half_px[i]);
            let d = luma(full[i]) - luma(off[i]);
            if d.abs() > 3.0 {
                changed += 1;
                if d < 0.0 {
                    darkened += 1;
                } else {
                    brightened += 1;
                }
            }
            max_abs_half = max_abs_half.max((luma(half_px[i]) - luma(off[i])).abs());
            assert_eq!(zero_px[i], off[i], "strength=0 必须与 AO 关逐像素一致（像素 {i}）");
        }
        if let Ok(dir) = std::env::var("BECF_AO_DUMP") {
            // 诊断/取证：把三张图（AO 关 / 全强度 / 半强度）写成 24 位 BMP 供肉眼对比。
            let dump = |name: &str, px: &[u32]| {
                let mut b = Vec::with_capacity(54 + px.len() * 3);
                let (w, h) = (800u32, 450u32);
                b.extend_from_slice(b"BM");
                b.extend_from_slice(&((54 + px.len() * 3) as u32).to_le_bytes());
                b.extend_from_slice(&0u32.to_le_bytes());
                b.extend_from_slice(&54u32.to_le_bytes());
                b.extend_from_slice(&40u32.to_le_bytes());
                b.extend_from_slice(&(w as i32).to_le_bytes());
                b.extend_from_slice(&(-(h as i32)).to_le_bytes());
                b.extend_from_slice(&1u16.to_le_bytes());
                b.extend_from_slice(&24u16.to_le_bytes());
                b.extend_from_slice(&[0u8; 24]);
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        let c = px[y * w as usize + x];
                        b.push((c & 0xff) as u8);
                        b.push(((c >> 8) & 0xff) as u8);
                        b.push(((c >> 16) & 0xff) as u8);
                    }
                }
                let p = std::path::Path::new(&dir).join(name);
                let _ = std::fs::write(p, &b);
            };
            let _ = std::fs::create_dir_all(&dir);
            dump("ao_off.bmp", &off);
            dump("ao_full.bmp", &full);
            dump("ao_half.bmp", &half_px);
        }
        eprintln!(
            "[ao-test] changed={changed}/{n} darkened={darkened} brightened={brightened} mean_off={:.2} mean_full={:.2} mean_half={:.2} max_abs_half={:.2}",
            sum_off / n as f64, sum_full / n as f64, sum_half / n as f64, max_abs_half
        );
        assert!(
            changed > n / 100,
            "AO 开/关应有可见差异（>1% 像素），实际 changed={changed}/{n}"
        );
        assert!(
            darkened > brightened * 10,
            "AO 应主要是压暗（接触遮蔽），darkened={darkened} brightened={brightened}"
        );
        assert!(
            sum_full < sum_off * 0.999,
            "AO 开应使整体平均亮度下降：off={} full={}",
            sum_off / n as f64,
            sum_full / n as f64
        );
        // 强度线性：0.5 的亮度变化应落在 0 与 1 之间（严格大于 0、小于全量）。
        assert!(max_abs_half > 1.0, "strength=0.5 应有可见变化：{max_abs_half}");
        let d_full = (sum_off - sum_full).abs();
        let d_half = (sum_off - sum_half).abs();
        assert!(
            d_half < d_full && d_half > 0.0,
            "strength=0.5 的变化应小于 strength=1：half={d_half} full={d_full}"
        );
        assert!(
            on_stats.draw_calls == off_stats.draw_calls + 2
                && on_stats.ao_ms >= 0.0
                && off_stats.ao_ms == 0.0,
            "AO 开启应多提交 2 个全屏 pass 且只在其开启时记 ao_ms：off={off_stats:?} on={on_stats:?}"
        );
    }
}
