//! GAP-GRASS-2：草叶 GPU 实例化 + 顶点着色器风摆/阵风/推挤/脚步回弹。
//!
//! 算法参考：草地实例化与风摆的通用实现（原型源码不随本仓库分发）。
//! 本模块只负责：
//! 1. 与 GL 固定管线同上下文共存的实例化绘制（VBO/IBO/VAO/`glVertexAttribDivisor`）；
//! 2. `grass.js:236-249` 的 uniform 集；
//! 3. `grass.js:261-310` `gBend()` 的 Rust 纯函数对拍与 GLSL 移植；
//! 4. `grass.js:337-477` 中按顶点高度 `t=position.y` 施加弯曲、`gSheen` 提亮的简化宿主版。
//!
//! 未移植项（必须在验收文档 GAP 中写明）：
//! - 原作 `gCells/gField/gData/gF0..F2` 地形场、作物/花/种子/灌木簇、wake 尾流；
//! - 原作 `gN` 是 `terrain/textures.js:144-183` 生成的 256² 周期噪声纹理；这里按同一
//!   hash/quintic/pfbm 公式在着色器内重算 G/B 通道，未上传纹理，双线性采样差异见 GAP；
//! - 原作 `aBlade/aBlade2/aBlade3` 的完整随机属性与 clump 方向；宿主保留第 26 轮
//!   `Blade` 的根点/朝向/宽度/高度/前倾/tint，并追加 `phase`（对应 `aBlade2.z`）。

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};

use becf_core::math::Mat4;

/// 单株草的实例属性。布局必须与 GLSL `iCellUv/iDirY/iHashes/iAux` 一致。
///
/// 字段对应原作 `world/flora/grass.js:56` 的三组逐实例属性：
/// `aBlade=(u,v,yaw,width)`、`aBlade2=(height,lean,hash,kind)`、
/// `aBlade3=(dir,clump,loose)`。世界根点**不**在这里——它由顶点着色器按
/// `grass.js:347-352` 的“每格 8 向旋转/镜像”用 `cell + uv0*S` 现算，
/// 否则相邻格的丛点阵完全重合，整片草会显成规则的“垄”。
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GrassInstance {
    /// 所在格原点（世界 xz，= `floor(root/S)*S`）。
    pub cell: [f32; 2],
    /// 格内 uv（0..1，`aBlade.xy`）。
    pub uv: [f32; 2],
    /// 丛心外推方向（`aBlade3.xy`；松散叶为 (0,0)，长度=距丛心比例 `cR`）。
    pub dir: [f32; 2],
    /// 根点地面高度（m）。
    pub y: f32,
    /// 逐株色调乘子（宿主地形干/湿/丘色差）。**必须紧跟 y**：它与 `y` 一起
    /// 凑成 `iDirY=(dir.x, dir.y, y, tint)` 这个 vec4，位置错了会读到别的字段。
    pub tint: f32,
    /// yaw 哈希（`aBlade.z`，着色器乘 2π 并加格哈希 `hC`）。
    pub yaw: f32,
    /// 宽度哈希（`aBlade.w`）。
    pub width: f32,
    /// 叶高哈希（`aBlade2.x`；实际高度按 `grass.js:388-389` 现算）。
    pub height: f32,
    /// 前倾哈希（`aBlade2.y`；lean 按 `grass.js:414` 现算）。
    pub lean: f32,
    /// 种类哈希（`aBlade2.w`；原作用于湿地/作物分型，本移植地形无作物）。
    pub kind: f32,
    /// 相位种子（`aBlade2.z`，`grass.js:353`）。
    pub phase: f32,
    /// 丛哈希（`aBlade3.z`，`grass.js:383` 每丛高度）。
    pub clump: f32,
    /// 松散标志（`aBlade3.w`，1=丛外散叶）。
    pub loose: f32,
}

/// 一个扇区×径向带草桶；对应旧 `DynNode` 的一批 `Shape::Tris`。
#[derive(Clone, Debug)]
pub struct GrassBatch {
    /// 稳定批次 id（同时作为 `DynNode.grass_id` 与 GL 缓冲缓存键）。
    pub id: u64,
    /// 叶片段数：1/2/3，决定基础剖面与索引。
    pub segs: u8,
    /// 格边长 S（米）。
    pub cell: f32,
    /// 原作 `gRing2.x` 宽度系数（high 档：1.0/1.0/1.9/2.6）。
    pub width_k: f32,
    /// 材质线性 RGB（由 `MatDef.color` sRGB 转换）。
    pub color_linear: [f32; 3],
    /// 不透明度（当前草材质均为 1.0；保留给后续透明草）。
    pub alpha: f32,
    /// 实例数据。
    pub instances: Vec<GrassInstance>,
    /// 世界 AABB（用于视锥剔除；与旧 tris 节点一致）。
    pub bounds: ([f32; 3], [f32; 3]),
}

/// 每帧草 uniform。字段语义对应 `grass.js:236-249` 与宿主光照/雾。
#[derive(Clone, Copy, Debug)]
pub struct GrassFrame {
    /// `gTime`：秒。
    pub time: f32,
    /// `gWind`：xyz，xz 为风向/风速；原作默认 (2,0,0)。
    pub wind: [f32; 3],
    /// `gPush`：(x,z,radius,strength)。
    pub push: [f32; 4],
    /// `gPushT[4]`：最近脚步 (x,z,strength,unused)。
    pub trails: [[f32; 4]; 4],
    /// `gBlast[6]`：冲击环/圆盘 (x,z,age_time,strength)。
    pub blasts: [[f32; 4]; 6],
    /// 视图投影矩阵（`Mat4.m[col][row]` 列主序内存；GL 上传 transpose=false）。
    pub vp: Mat4,
    /// 当前帧缓冲逻辑像素尺寸（CPU 投影到屏幕坐标后，再交给固定管线 glOrtho）。
    pub viewport: [f32; 2],
    /// 节点深度偏置（1/w 空间，与 `Framebuffer::set_depth_bias` 同口径）。
    pub depth_bias: f32,
    /// 相机眼位（距离雾）。
    pub cam_pos: [f32; 3],
    /// 主光方向（指向光源；与 `dynworld::Lighting.dir` 一致）。
    pub sun_dir: [f32; 3],
    /// 主光颜色（linear）。
    pub sun_color: [f32; 3],
    /// 半球环境光顶/底（linear）。
    pub amb_top: [f32; 3],
    pub amb_bottom: [f32; 3],
    pub amb_scale: f32,
    pub dir_intensity: f32,
    /// ACES 曝光。
    pub exposure: f32,
    /// 雾色/密度。
    pub fog_color: [f32; 3],
    pub fog_density: f32,
    /// AO：`ao=uAoScale*aAo*tint`，再按 `1-aoStrength*(1-ao)` 混合。
    pub ao_strength: f32,
    pub ao_scale: f32,
    /// toon 阶数（4=原作四阶；其它走平滑 Lambert）。
    pub toon_bands: i32,
}

impl Default for GrassFrame {
    fn default() -> Self {
        Self {
            time: 0.0,
            wind: [2.0, 0.0, 0.0],
            push: [0.0, 0.0, 1.45, 0.0],
            trails: [[0.0; 4]; 4],
            blasts: [[0.0; 4]; 6],
            vp: Mat4::identity(),
            viewport: [1.0, 1.0],
            depth_bias: 0.0,
            cam_pos: [0.0; 3],
            sun_dir: [0.35, 0.85, 0.45],
            sun_color: [1.0; 3],
            amb_top: [0.5; 3],
            amb_bottom: [0.2; 3],
            amb_scale: 0.6,
            dir_intensity: 0.66,
            exposure: 1.0,
            fog_color: [0.6; 3],
            fog_density: 0.0008,
            ao_strength: 0.85,
            ao_scale: 0.82,
            toon_bands: 4,
        }
    }
}

/// `grass.js:264-306` 的 Rust 纯函数版本。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GrassBend {
    /// 世界 XZ 弯曲向量。
    pub bend: [f32; 2],
    /// 阵风强度（同时用于颜色）。
    pub gust_k: f32,
    /// 角色/脚步压平系数。
    pub flat_k: f32,
    /// 宽波风亮（`gSheen`）。
    pub sheen: f32,
}

fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}

/// 原作 GLSL `smoothstep(edge0,edge1,x)`（edge0<edge1）。
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = clamp01((x - edge0) / (edge1 - edge0).max(1e-6));
    t * t * (3.0 - 2.0 * t)
}

/// `terrain/textures.js:145-149` 的整数 hash（JS `|0`/`Math.imul` 语义）。
fn hash_i(x: i32, y: i32, seed: i32) -> f32 {
    let mut h = (x as u32)
        .wrapping_mul(374_761_393)
        .wrapping_add((y as u32).wrapping_mul(668_265_263))
        .wrapping_add((seed as u32).wrapping_mul(2_147_483_647));
    h ^= h >> 13;
    h = h.wrapping_mul(1_274_126_177);
    h ^= h >> 16;
    (h >> 8) as f32 / 16_777_216.0
}

/// `terrain/textures.js:150-157`：周期 value noise，P 为周期格数。
fn pnoise(x: f32, y: f32, p: i32, seed: i32) -> f32 {
    let ix = x.floor() as i32;
    let iy = y.floor() as i32;
    let fx = x - ix as f32;
    let fy = y - iy as f32;
    let ux = fx * fx * fx * (fx * (fx * 6.0 - 15.0) + 10.0);
    let uy = fy * fy * fy * (fy * (fy * 6.0 - 15.0) + 10.0);
    let x0 = ((ix % p) + p) % p;
    let y0 = ((iy % p) + p) % p;
    let x1 = (x0 + 1) % p;
    let y1 = (y0 + 1) % p;
    let a = hash_i(x0, y0, seed);
    let b = hash_i(x1, y0, seed);
    let c = hash_i(x0, y1, seed);
    let d = hash_i(x1, y1, seed);
    let ab = a + (b - a) * ux;
    let cd = c + (d - c) * ux;
    ab * (1.0 - uy) + cd * uy
}

/// `terrain/textures.js:158-162`：周期 fbm。
fn pfbm(u: f32, v: f32, p0: i32, seed: i32, octaves: usize) -> f32 {
    let mut p = p0 as f32;
    let mut amp = 0.5f32;
    let mut total = 0.0f32;
    let mut sum = 0.0f32;
    for o in 0..octaves {
        sum += amp * pnoise(u * p, v * p, p0 * (1 << o), seed + (o as i32) * 17);
        total += amp;
        amp *= 0.5;
        p *= 2.0;
    }
    sum / total
}

/// `terrain/textures.js:168`：纹理对比度拉伸。
fn noise_contrast(x: f32) -> f32 {
    clamp01((x - 0.5) * 1.9 + 0.5)
}

/// `grass.js:270` 使用的 `gN(gp).g`：噪声纹理 G 通道（P=6, seed=23, 5 octaves）。
pub fn noise_g(uv: [f32; 2]) -> f32 {
    noise_contrast(pfbm(uv[0], uv[1], 6, 23, 5))
}

/// `grass.js:270` 使用的 `gN(gp*2.3+0.37).b`：B 通道（P=8, seed=37, 4 octaves）。
pub fn noise_b(uv: [f32; 2]) -> f32 {
    noise_contrast(pfbm(uv[0], uv[1], 8, 37, 4))
}

/// `grass.js:264-306`：按根点与顶点高度相位计算风弯。
///
/// `h_a` 是叶片顶点高度相位（原作 `fract(aBlade2.z + hC*7.31)`）；调用方应保证
/// 同一株所有顶点使用相同 `h_a`，但弯曲位移乘 `t*t`，因此根不动、梢最大。
pub fn g_bend(root: [f32; 2], h_a: f32, frame: &GrassFrame) -> GrassBend {
    let wd = [frame.wind[0], frame.wind[2]];
    let ws = (wd[0] * wd[0] + wd[1] * wd[1]).sqrt();
    let wdir = if ws > 1e-3 {
        [wd[0] / ws, wd[1] / ws]
    } else {
        [1.0, 0.0]
    };
    let ws_k = ws / 6.0;
    let ws_k = ws_k.clamp(0.15, 1.6);

    // grass.js:269-272：滚动阵风带 + 宽波 sheen。
    let gp = [
        root[0] * 0.014 - wdir[0] * frame.time * (0.05 + 0.03 * ws_k),
        root[1] * 0.014 - wdir[1] * frame.time * (0.05 + 0.03 * ws_k),
    ];
    let g = noise_g(gp) * 0.7 + noise_b([gp[0] * 2.3 + 0.37, gp[1] * 2.3 + 0.37]) * 0.3;
    let gust_k = smoothstep(0.5, 0.72, g) * ws_k;
    let sheen = smoothstep(0.38, 0.74, g) * ws_k.min(1.0) * 1.4;

    // grass.js:273-274：相位与主弯。
    let ph = frame.time * (1.4 + 0.8 * ws_k)
        + root[0] * wdir[0] * 0.35
        + root[1] * wdir[1] * 0.35
        + h_a * 6.2831853;
    let mut bend = [
        wdir[0] * (0.12 + 0.1 * ph.sin()) * ws_k
            + wdir[0] * gust_k * 0.75
            + (ph * 1.3).sin() * 0.05,
        wdir[1] * (0.12 + 0.1 * ph.sin()) * ws_k
            + wdir[1] * gust_k * 0.75
            + (ph * 0.9).cos() * 0.05,
    ];

    // grass.js:276-280：角色推挤。
    let dp = [root[0] - frame.push[0], root[1] - frame.push[1]];
    let dl = (dp[0] * dp[0] + dp[1] * dp[1]).sqrt();
    let push = frame.push[3]
        * (1.0 - smoothstep(frame.push[2] * 0.25, frame.push[2], dl));
    let inv_dl = 1.0 / dl.max(0.01);
    bend[0] += dp[0] * inv_dl * push * 1.3;
    bend[1] += dp[1] * inv_dl * push * 1.3;
    let mut flat_k = push * push * 0.45;

    // grass.js:282-289：脚步回弹。
    for tp in &frame.trails {
        if tp[2] <= 0.0 {
            continue;
        }
        let tq = [root[0] - tp[0], root[1] - tp[1]];
        let td = (tq[0] * tq[0] + tq[1] * tq[1]).sqrt();
        let tk = (1.0 - smoothstep(0.3, 1.5, td)) * tp[2];
        let inv_td = 1.0 / td.max(0.01);
        bend[0] += tq[0] * inv_td * tk * 1.1;
        bend[1] += tq[1] * inv_td * tk * 1.1;
        flat_k = flat_k.max(tk * 0.5);
    }

    // grass.js:294-305：冲击环与残留圆盘。
    for b in &frame.blasts {
        if b[3] <= 0.0 {
            continue;
        }
        let age = frame.time - b[2];
        if age < 0.0 || age > 3.0 {
            continue;
        }
        let bp = [root[0] - b[0], root[1] - b[1]];
        let bd = (bp[0] * bp[0] + bp[1] * bp[1]).sqrt();
        let front = age * 16.0;
        let ring = (-(bd - front).powi(2) / 2.5_f32.powi(2)).exp()
            * b[3]
            * (1.0 - age / 3.0);
        let disc = (1.0 - smoothstep(b[3] * 3.0, b[3] * 6.0, bd))
            * (-age * 1.2).exp()
            * 0.8;
        let inv_bd = 1.0 / bd.max(0.01);
        bend[0] += bp[0] * inv_bd * (ring * 1.6 + disc);
        bend[1] += bp[1] * inv_bd * (ring * 1.6 + disc);
        flat_k = flat_k.max(disc * 0.6);
    }

    GrassBend {
        bend,
        gust_k,
        flat_k,
        sheen,
    }
}

/// 与 `grass.js:38-76` 同口径的宿主剖面（第 26 轮已使用的 7 顶点版本）。
/// 返回交错 `[x,y,z,ao]` 与 u16 索引。
pub fn base_geometry(segs: u8) -> (Vec<f32>, Vec<u16>) {
    const PROF: [(f32, f32); 7] = [
        (-1.0, 0.0),
        (1.0, 0.0),
        (-0.72, 0.42),
        (0.72, 0.42),
        (-0.4, 0.76),
        (0.4, 0.76),
        (0.0, 1.0),
    ];
    let mut verts = Vec::with_capacity(28);
    for (x, y) in PROF {
        // dynworld.rs:1324：根 0.68 → 尖 1.10；tint 作为实例属性另乘。
        let ao = 0.68 + 0.42 * y;
        verts.extend_from_slice(&[x, y, 0.0, ao]);
    }
    let indices: Vec<u16> = match segs {
        1 => vec![0, 1, 6],
        2 => vec![0, 1, 3, 0, 3, 2, 2, 3, 6],
        _ => vec![0, 1, 3, 0, 3, 2, 2, 3, 5, 2, 5, 4, 4, 5, 6],
    };
    (verts, indices)
}

const GRASS_VERT_GLSL: &str = r#"#version 130
// 本机 WGL 兼容上下文实测可编译 GLSL 130（uint/位运算）；若驱动只支持 120，
// 编译日志会明确返回，不做 CPU 摆动静默退化。
precision highp float;

in vec3 aPos;
in float aAo;
in vec4 iCellUv; // cell.x, cell.z, uv.x, uv.y
in vec4 iDirY;   // dir.x, dir.y, root y, tint
in vec4 iHashes; // yaw, width, height, lean  （原作 aBlade.zw / aBlade2.xy）
in vec4 iAux;    // kind, phase, clump, loose （原作 aBlade2.wz / aBlade3.zw）

uniform mat4 uViewProj;
uniform vec2 uViewport;
uniform float uDepthBias;
uniform float uTime;
uniform float uCellS;
uniform vec3 uWind;
uniform vec4 uPush;
uniform vec4 uPushT[4];
uniform vec4 uBlast[6];
uniform float uWidthK;
uniform vec3 uColor;
uniform float uAlpha;
uniform vec3 uCamPos;
uniform vec3 uSunDir;
uniform vec3 uSunColor;
uniform vec3 uAmbTop;
uniform vec3 uAmbBottom;
uniform float uAmbScale;
uniform float uDirIntensity;
uniform float uExposure;
uniform vec3 uFogColor;
uniform float uFogDensity;
uniform float uAoStrength;
uniform float uAoScale;
uniform int uToonBands;

out vec4 vColor;

float gHash(vec2 p) {
    return fract(sin(dot(p, vec2(127.1, 311.7))) * 43758.5453);
}

// terrain/textures.js:145-149：JS int32 位运算 + `>>>0`；GLSL 130 uint 同口径。
uint gHashI(int x, int y, int seed) {
    uint h = uint(x) * 374761393u + uint(y) * 668265263u + uint(seed) * 2147483647u;
    h ^= h >> 13u;
    h *= 1274126177u;
    h ^= h >> 16u;
    return h;
}

float gHash01(int x, int y, int seed) {
    return float(gHashI(x, y, seed)) / 4294967296.0;
}

float pnoise(float x, float y, float P, float seed) {
    float ix = floor(x);
    float iy = floor(y);
    float fx = x - ix;
    float fy = y - iy;
    float ux = fx * fx * fx * (fx * (fx * 6.0 - 15.0) + 10.0);
    float uy = fy * fy * fy * (fy * (fy * 6.0 - 15.0) + 10.0);
    float x0 = mod(ix, P);
    float y0 = mod(iy, P);
    float x1 = mod(x0 + 1.0, P);
    float y1 = mod(y0 + 1.0, P);
    float a = gHash01(int(x0), int(y0), int(seed));
    float b = gHash01(int(x1), int(y0), int(seed));
    float c = gHash01(int(x0), int(y1), int(seed));
    float d = gHash01(int(x1), int(y1), int(seed));
    return mix(mix(a, b, ux), mix(c, d, ux), uy);
}

float pfbm(float u, float v, float P, float seed, int octaves) {
    float p = P;
    float amp = 0.5;
    float total = 0.0;
    float sum = 0.0;
    for (int o = 0; o < 5; o++) {
        if (o >= octaves) break;
        sum += amp * pnoise(u * p, v * p, p, seed + float(o * 17));
        total += amp;
        amp *= 0.5;
        p *= 2.0;
    }
    return sum / total;
}

float noiseContrast(float x) {
    return clamp((x - 0.5) * 1.9 + 0.5, 0.0, 1.0);
}

// terrain/textures.js:169：gN(...).r（P=4/seed=11/5 oct）——丛尺度高度噪声。
float gNoiseR(vec2 uv) {
    return noiseContrast(pfbm(uv.x, uv.y, 4.0, 11.0, 5));
}

// grass.js:270：gN(gp).g（terrain/textures.js:169，P=6/seed=23/5 oct）。
float gNoiseG(vec2 uv) {
    return noiseContrast(pfbm(uv.x, uv.y, 6.0, 23.0, 5));
}

// grass.js:270：gN(gp*2.3+0.37).b（terrain/textures.js:171，P=8/seed=37/4 oct）。
float gNoiseB(vec2 uv) {
    return noiseContrast(pfbm(uv.x, uv.y, 8.0, 37.0, 4));
}

float gSheen;

// grass.js:264-306。wake/作物/地形场未移植，见模块 GAP。
vec2 gBend(vec2 root, float hA, out float gustK, out float flatK) {
    vec2 wd = uWind.xz;
    float ws = length(wd);
    vec2 wdir = ws > 1e-3 ? wd / ws : vec2(1.0, 0.0);
    float wsK = clamp(ws / 6.0, 0.15, 1.6);

    vec2 gp = root * 0.014 - wdir * uTime * (0.05 + 0.03 * wsK);
    float g = gNoiseG(gp) * 0.7 + gNoiseB(gp * 2.3 + 0.37) * 0.3;
    gustK = smoothstep(0.5, 0.72, g) * wsK;
    gSheen = smoothstep(0.38, 0.74, g) * min(1.0, wsK * 1.4);

    float ph = uTime * (1.4 + 0.8 * wsK)
        + dot(root, wdir) * 0.35
        + hA * 6.2831853;
    vec2 bend = wdir * (0.12 + 0.1 * sin(ph)) * wsK
        + wdir * gustK * 0.75
        + vec2(sin(ph * 1.3), cos(ph * 0.9)) * 0.05;

    vec2 dp = root - uPush.xy;
    float dl = length(dp);
    float push = uPush.w * (1.0 - smoothstep(uPush.z * 0.25, uPush.z, dl));
    bend += dp / max(dl, 0.01) * push * 1.3;
    flatK = push * push * 0.45;

    for (int i = 0; i < 4; i++) {
        vec4 tp = uPushT[i];
        if (tp.z <= 0.0) continue;
        vec2 tq = root - tp.xy;
        float td = length(tq);
        float tk = (1.0 - smoothstep(0.3, 1.5, td)) * tp.z;
        bend += tq / max(td, 0.01) * tk * 1.1;
        flatK = max(flatK, tk * 0.5);
    }

    for (int i = 0; i < 6; i++) {
        vec4 b = uBlast[i];
        if (b.w <= 0.0) continue;
        float age = uTime - b.z;
        if (age < 0.0 || age > 3.0) continue;
        vec2 bp = root - b.xy;
        float bd = length(bp);
        float front = age * 16.0;
        float ring = exp(-pow((bd - front) / 2.5, 2.0)) * b.w * (1.0 - age / 3.0);
        float disc = (1.0 - smoothstep(b.w * 3.0, b.w * 6.0, bd))
            * exp(-age * 1.2) * 0.8;
        bend += bp / max(bd, 0.01) * (ring * 1.6 + disc);
        flatK = max(flatK, disc * 0.6);
    }
    return bend;
}

vec3 srgbToLinear(vec3 c) {
    return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)),
        step(vec3(0.04045), c));
}

vec3 linearToSrgb(vec3 c) {
    c = max(c, vec3(0.0));
    return mix(c * 12.92, 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055,
        step(vec3(0.0031308), c));
}

vec3 acesFit(vec3 v) {
    vec3 a = v * (v + 0.0245786) - 0.000090537;
    vec3 b = v * (0.983729 * v + 0.4329510) + 0.238081;
    return a / b;
}

vec3 acesFilmic(vec3 c) {
    c *= uExposure / 0.6;
    c = mat3(0.59719, 0.35458, 0.04823,
             0.07600, 0.90834, 0.01566,
             0.02840, 0.13383, 0.83777) * c;
    c = acesFit(c);
    c = mat3(1.60475, -0.53108, -0.07367,
             -0.10208, 1.10813, -0.00605,
             -0.00327, -0.07276, 1.07602) * c;
    return clamp(c, 0.0, 1.0);
}

void main() {
    float t = aPos.y;
    float S = max(uCellS, 0.05);
    vec2 cell = iCellUv.xy;
    vec2 hc = vec2(gHash(cell * 0.731 + 3.1), gHash(cell * 1.37 - 8.2));
    float hC = gHash(cell * 0.53 + 41.7);

    // grass.js:347-352：每格取 8 向旋转/镜像之一（丛整体旋转/翻转，叶不跨格）。
    // 没有这一步，相邻格的丛点阵完全重合，整片草会显成规则的“垄”。
    vec2 uv0 = iCellUv.zw;
    vec2 dir0 = iDirY.xy;
    if (hc.y > 0.5) { uv0.x = 1.0 - uv0.x; dir0.x = -dir0.x; }
    if (hc.x > 0.5) { uv0 = vec2(1.0 - uv0.x, 1.0 - uv0.y); dir0 = -dir0; }
    if (fract(hc.x * 2.0) > 0.5) {
        uv0 = vec2(uv0.y, 1.0 - uv0.x);
        dir0 = vec2(dir0.y, -dir0.x);
    }
    vec2 root = cell + uv0 * S;

    // grass.js:353-384：相位、每丛高度哈希、距丛心比例与丛尺度噪声。
    float hA = fract(iAux.y + hC * 7.31);
    float cH = fract(iAux.z + hC * 3.7);
    float cR = length(dir0);
    float clumpN = gNoiseR(root / 1.9 + 0.13);

    float gustK;
    float flatK;
    vec2 bend = gBend(root, hA, gustK, flatK);

    // grass.js:405-411 的朝向口径；宿主旧 CPU 几何使用 (cos,-sin)/(sin,cos)。
    float yaw = iHashes.x * 6.2831853 + hC * 6.2831853;
    vec2 sideV = vec2(cos(yaw), -sin(yaw));
    vec2 fwdV = vec2(sin(yaw), cos(yaw));
    // grass.js:410：丛内叶像喷泉一样从丛心向外倒（松散叶 dir0=0 时退化为原朝向）。
    fwdV = normalize(dir0 * 1.6 + fwdV * (0.45 + 0.55 * iAux.w) + vec2(1e-4, 0.0));

    // grass.js:416：宽度 = (0.016+0.015*aBlade.w)*gRing2.x。
    float w = (0.016 + 0.015 * iHashes.y) * uWidthK;
    // grass.js:388-389：高度整体系数（基高×每丛高度×距丛心×丛尺度）。
    // 原作的 `g.hgt × gHeightK` 是地形高度场（草地约 0.40m 量级），由宿主常数承载。
    float bh = (0.6 + 0.42 * iHashes.z * iHashes.z)
        * (0.78 + 0.44 * cH) * (1.12 - 0.3 * cR) * (0.82 + 0.36 * clumpN);
    float len = 0.30 * bh;
    // grass.js:414：前倾 = 基础哈希 + 距丛心外倒。
    float lean = 0.12 + 0.38 * iHashes.w + 0.42 * cR;

    // grass.js:395-399：近处叶片收短（避免糊脸），眼高以上保持世界高度。
    float distXZ = distance(root, uCamPos.xz);
    float eyeLevel = smoothstep(-0.05, 0.76, uCamPos.y - iDirY.z - len);
    len *= mix(mix(0.10, 1.0, smoothstep(0.55, 2.8, distXZ)), 1.0, eyeLevel);

    // grass.js:419：叶片从地面下 6cm 出根，根部不悬空。
    vec3 world = vec3(root.x, iDirY.z - 0.06, root.y);
    world.xz += sideV * aPos.x * w;
    vec2 dsp = (fwdV * lean + bend) * len * t * t;
    float dl = length(dsp) / max(len, 0.01);
    world.xz += dsp;
    // grass.js:431：梢部随弯曲下沉；flatK 表示被角色压平。
    world.y += t * len * (1.0 - min(0.6, dl * dl * 0.45)) * (1.0 - flatK);

    // 旧 CPU 草叶法线口径：(sin*0.3,0.95,-cos*0.3)，再叠加弯曲倾斜。
    vec3 n = normalize(vec3(sin(yaw) * 0.3, 0.95, -cos(yaw) * 0.3)
        + vec3(bend.x, 0.0, bend.y) * 0.12 * t);

    float ndl = max(dot(n, uSunDir), 0.0);
    float ramp;
    if (uToonBands >= 4) {
        float RAMP[4];
        RAMP[0] = 70.0 / 255.0;
        RAMP[1] = 135.0 / 255.0;
        RAMP[2] = 205.0 / 255.0;
        RAMP[3] = 255.0 / 255.0;
        int idx = int(clamp(floor(ndl * 4.0), 0.0, 3.0));
        ramp = RAMP[idx];
    } else {
        ramp = ndl;
    }
    float hemi = clamp(n.y * 0.5 + 0.5, 0.0, 1.0);
    vec3 amb = mix(uAmbBottom, uAmbTop, hemi) * uAmbScale;
    vec3 light = amb + ramp * uDirIntensity * uSunColor;

    float ao = uAoScale * aAo * iDirY.w;
    float aoLit = 1.0 - uAoStrength * (1.0 - ao);

    vec3 albedo = uColor * aAo * iDirY.w;
    // grass.js:463-464：风的宽波亮梢。nearGrass/地形色混合未移植，故只保留 t 权重。
    albedo = mix(albedo, albedo * 1.2 + vec3(0.022, 0.026, 0.016),
        gSheen * t * 0.7);

    vec3 color = albedo * light * aoLit;

    float dist = length(world - uCamPos);
    float fog = 1.0 - exp(-pow(uFogDensity * dist, 2.0));
    color = mix(color, uFogColor, fog);
    color = acesFilmic(color);
    color = linearToSrgb(color);

    vColor = vec4(color, uAlpha);

    vec4 clip = uViewProj * vec4(world, 1.0);
    if (clip.w <= 1e-4) {
        // 相机身后顶点：移出裁剪体，避免 1/w 产生 NaN/巨大屏幕坐标。
        gl_Position = vec4(2.0, 2.0, 2.0, 1.0);
        return;
    }
    float inv = 1.0 / clip.w;
    // 可编程顶点着色器不会再经过固定管线 glOrtho，因此这里直接输出 VP 的 NDC。
    // 深度仍沿用固定管线正交投影 glOrtho(0,w,h,0,8,-8) 的 inv/8 映射，
    // 与 CPU 深度缓冲和固定管线地形共用同一 GREATER 深度测试。
    vec2 ndc = clip.xy * inv;
    gl_Position = vec4(ndc, (inv + uDepthBias) / 8.0, 1.0);
}
"#;

const GRASS_FRAG_GLSL: &str = r#"#version 130
// 本机 WGL 兼容上下文实测可编译 GLSL 130（uint/位运算）；若驱动只支持 120，
// 编译日志会明确返回，不做 CPU 摆动静默退化。
precision highp float;
in vec4 vColor;
out vec4 fragColor;
void main() {
    // 草叶在源实现里是不透明卡片（three.js 侧 alphaTest 用于叶片轮廓贴图，
    // 本移植用几何叶片轮廓，不需要贴图 alpha），故直接输出顶点着色器算好的线性→sRGB 色。
    fragColor = vec4(vColor.rgb, vColor.a);
}
"#;

const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;
const GL_INFO_LOG_LENGTH: u32 = 0x8B84;
const GL_ARRAY_BUFFER: u32 = 0x8892;
const GL_ELEMENT_ARRAY_BUFFER: u32 = 0x8893;
const GL_STATIC_DRAW: u32 = 0x88E4;
const GL_TRIANGLES: u32 = 0x0004;
const GL_FLOAT: u32 = 0x1406;
const GL_UNSIGNED_SHORT: u32 = 0x1403;
const GL_TRUE: i32 = 1;
const GL_FALSE: i32 = 0;

type FnCreateShader = unsafe extern "system" fn(u32) -> u32;
type FnShaderSource = unsafe extern "system" fn(u32, i32, *const *const c_char, *const i32);
type FnCompileShader = unsafe extern "system" fn(u32);
type FnGetShaderiv = unsafe extern "system" fn(u32, u32, *mut i32);
type FnGetShaderInfoLog = unsafe extern "system" fn(u32, i32, *mut i32, *mut u8);
type FnCreateProgram = unsafe extern "system" fn() -> u32;
type FnAttachShader = unsafe extern "system" fn(u32, u32);
type FnLinkProgram = unsafe extern "system" fn(u32);
type FnGetProgramiv = unsafe extern "system" fn(u32, u32, *mut i32);
type FnGetProgramInfoLog = unsafe extern "system" fn(u32, i32, *mut i32, *mut u8);
type FnUseProgram = unsafe extern "system" fn(u32);
type FnGetUniformLocation = unsafe extern "system" fn(u32, *const c_char) -> i32;
type FnBindAttribLocation = unsafe extern "system" fn(u32, u32, *const c_char);
type FnUniform1f = unsafe extern "system" fn(i32, f32);
type FnUniform1i = unsafe extern "system" fn(i32, i32);
type FnUniform2f = unsafe extern "system" fn(i32, f32, f32);
type FnUniform3f = unsafe extern "system" fn(i32, f32, f32, f32);
type FnUniform4f = unsafe extern "system" fn(i32, f32, f32, f32, f32);
type FnUniform4fv = unsafe extern "system" fn(i32, i32, *const f32);
type FnUniformMatrix4fv = unsafe extern "system" fn(i32, i32, i32, *const f32);
type FnGenBuffers = unsafe extern "system" fn(i32, *mut u32);
type FnBindBuffer = unsafe extern "system" fn(u32, u32);
type FnBufferData = unsafe extern "system" fn(u32, isize, *const c_void, u32);
type FnGenVertexArrays = unsafe extern "system" fn(i32, *mut u32);
type FnBindVertexArray = unsafe extern "system" fn(u32);
type FnEnableVertexAttribArray = unsafe extern "system" fn(u32);
type FnDisableVertexAttribArray = unsafe extern "system" fn(u32);
type FnVertexAttribPointer =
    unsafe extern "system" fn(u32, i32, u32, i32, i32, *const c_void);
type FnVertexAttribDivisor = unsafe extern "system" fn(u32, u32);
type FnDrawElementsInstanced =
    unsafe extern "system" fn(u32, i32, u32, *const c_void, i32);
type FnDeleteBuffers = unsafe extern "system" fn(i32, *const u32);
type FnDeleteVertexArrays = unsafe extern "system" fn(i32, *const u32);
type FnDeleteShader = unsafe extern "system" fn(u32);
type FnDeleteProgram = unsafe extern "system" fn(u32);

// WGL 仅 Windows；Android 走 eglGetProcAddress（见下方 proc_addr），
// 不得把 wglGetProcAddress 带进 arm64 产物。
#[cfg(windows)]
#[link(name = "opengl32")]
extern "system" {
    fn wglGetProcAddress(name: *const c_char) -> *mut c_void;
}

// GL1.1 直接调用：Windows 由 opengl32 导出；Android 由 GLESv2 最终链接解析。
#[cfg_attr(windows, link(name = "opengl32"))]
extern "system" {
    fn glGetString(name: u32) -> *const c_char;
    fn glGetError() -> u32;
}

#[cfg(windows)]
fn proc_addr(name: &str) -> Option<*mut c_void> {
    let c = CString::new(name).ok()?;
    let p = unsafe { wglGetProcAddress(c.as_ptr()) };
    if p.is_null() { None } else { Some(p) }
}

#[cfg(target_os = "android")]
fn proc_addr(name: &str) -> Option<*mut c_void> {
    crate::android_egl::AndroidGpuEgl::proc_address(name).map(|p| p as *mut c_void)
}

#[cfg(all(not(windows), not(target_os = "android")))]
fn proc_addr(_name: &str) -> Option<*mut c_void> {
    None
}

macro_rules! load_fn {
    ($field:ident, $name:literal, $ty:ty, $missing:expr) => {{
        let p = proc_addr($name);
        match p {
            Some(p) => unsafe { std::mem::transmute::<*mut c_void, $ty>(p) },
            None => {
                $missing.push($name);
                // 函数指针不会被调用；用一个空函数占位。
                unsafe { std::mem::zeroed::<$ty>() }
            }
        }
    }};
}

struct GrassGl {
    version: String,
    create_shader: FnCreateShader,
    shader_source: FnShaderSource,
    compile_shader: FnCompileShader,
    get_shaderiv: FnGetShaderiv,
    get_shader_info_log: FnGetShaderInfoLog,
    create_program: FnCreateProgram,
    attach_shader: FnAttachShader,
    link_program: FnLinkProgram,
    get_programiv: FnGetProgramiv,
    get_program_info_log: FnGetProgramInfoLog,
    use_program: FnUseProgram,
    get_uniform_location: FnGetUniformLocation,
    bind_attrib_location: FnBindAttribLocation,
    uniform1f: FnUniform1f,
    uniform1i: FnUniform1i,
    uniform2f: FnUniform2f,
    uniform3f: FnUniform3f,
    uniform4f: FnUniform4f,
    uniform4fv: FnUniform4fv,
    uniform_matrix4fv: FnUniformMatrix4fv,
    gen_buffers: FnGenBuffers,
    bind_buffer: FnBindBuffer,
    buffer_data: FnBufferData,
    gen_vertex_arrays: FnGenVertexArrays,
    bind_vertex_array: FnBindVertexArray,
    enable_vertex_attrib_array: FnEnableVertexAttribArray,
    disable_vertex_attrib_array: FnDisableVertexAttribArray,
    vertex_attrib_pointer: FnVertexAttribPointer,
    vertex_attrib_divisor: FnVertexAttribDivisor,
    draw_elements_instanced: FnDrawElementsInstanced,
    delete_buffers: FnDeleteBuffers,
    delete_vertex_arrays: FnDeleteVertexArrays,
    delete_shader: FnDeleteShader,
    delete_program: FnDeleteProgram,
}

impl GrassGl {
    fn load() -> Result<Self, String> {
        let version = unsafe {
            let p = glGetString(0x1F02);
            if p.is_null() {
                "<null>".to_string()
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        let mut missing = Vec::new();
        let gl = Self {
            version: version.clone(),
            create_shader: load_fn!(create_shader, "glCreateShader", FnCreateShader, missing),
            shader_source: load_fn!(shader_source, "glShaderSource", FnShaderSource, missing),
            compile_shader: load_fn!(compile_shader, "glCompileShader", FnCompileShader, missing),
            get_shaderiv: load_fn!(get_shaderiv, "glGetShaderiv", FnGetShaderiv, missing),
            get_shader_info_log: load_fn!(
                get_shader_info_log,
                "glGetShaderInfoLog",
                FnGetShaderInfoLog,
                missing
            ),
            create_program: load_fn!(create_program, "glCreateProgram", FnCreateProgram, missing),
            attach_shader: load_fn!(attach_shader, "glAttachShader", FnAttachShader, missing),
            link_program: load_fn!(link_program, "glLinkProgram", FnLinkProgram, missing),
            get_programiv: load_fn!(get_programiv, "glGetProgramiv", FnGetProgramiv, missing),
            get_program_info_log: load_fn!(
                get_program_info_log,
                "glGetProgramInfoLog",
                FnGetProgramInfoLog,
                missing
            ),
            use_program: load_fn!(use_program, "glUseProgram", FnUseProgram, missing),
            get_uniform_location: load_fn!(
                get_uniform_location,
                "glGetUniformLocation",
                FnGetUniformLocation,
                missing
            ),
            bind_attrib_location: load_fn!(
                bind_attrib_location,
                "glBindAttribLocation",
                FnBindAttribLocation,
                missing
            ),
            uniform1f: load_fn!(uniform1f, "glUniform1f", FnUniform1f, missing),
            uniform1i: load_fn!(uniform1i, "glUniform1i", FnUniform1i, missing),
            uniform2f: load_fn!(uniform2f, "glUniform2f", FnUniform2f, missing),
            uniform3f: load_fn!(uniform3f, "glUniform3f", FnUniform3f, missing),
            uniform4f: load_fn!(uniform4f, "glUniform4f", FnUniform4f, missing),
            uniform4fv: load_fn!(uniform4fv, "glUniform4fv", FnUniform4fv, missing),
            uniform_matrix4fv: load_fn!(
                uniform_matrix4fv,
                "glUniformMatrix4fv",
                FnUniformMatrix4fv,
                missing
            ),
            gen_buffers: load_fn!(gen_buffers, "glGenBuffers", FnGenBuffers, missing),
            bind_buffer: load_fn!(bind_buffer, "glBindBuffer", FnBindBuffer, missing),
            buffer_data: load_fn!(buffer_data, "glBufferData", FnBufferData, missing),
            gen_vertex_arrays: load_fn!(
                gen_vertex_arrays,
                "glGenVertexArrays",
                FnGenVertexArrays,
                missing
            ),
            bind_vertex_array: load_fn!(
                bind_vertex_array,
                "glBindVertexArray",
                FnBindVertexArray,
                missing
            ),
            enable_vertex_attrib_array: load_fn!(
                enable_vertex_attrib_array,
                "glEnableVertexAttribArray",
                FnEnableVertexAttribArray,
                missing
            ),
            disable_vertex_attrib_array: load_fn!(
                disable_vertex_attrib_array,
                "glDisableVertexAttribArray",
                FnDisableVertexAttribArray,
                missing
            ),
            vertex_attrib_pointer: load_fn!(
                vertex_attrib_pointer,
                "glVertexAttribPointer",
                FnVertexAttribPointer,
                missing
            ),
            vertex_attrib_divisor: load_fn!(
                vertex_attrib_divisor,
                "glVertexAttribDivisor",
                FnVertexAttribDivisor,
                missing
            ),
            draw_elements_instanced: load_fn!(
                draw_elements_instanced,
                "glDrawElementsInstanced",
                FnDrawElementsInstanced,
                missing
            ),
            delete_buffers: load_fn!(delete_buffers, "glDeleteBuffers", FnDeleteBuffers, missing),
            delete_vertex_arrays: load_fn!(
                delete_vertex_arrays,
                "glDeleteVertexArrays",
                FnDeleteVertexArrays,
                missing
            ),
            delete_shader: load_fn!(delete_shader, "glDeleteShader", FnDeleteShader, missing),
            delete_program: load_fn!(delete_program, "glDeleteProgram", FnDeleteProgram, missing),
        };
        if !missing.is_empty() {
            return Err(format!(
                "GLSL 实例化草不可用：GL_VERSION={version}；wglGetProcAddress 缺少函数：{}。需要上层提供 GL2.0+/GL3.0 兼容上下文（glCreateShader/glUseProgram/glGenVertexArrays/glVertexAttribDivisor/glDrawElementsInstanced），不能静默退回 CPU 预烘焙摆动。",
                missing.join(", ")
            ));
        }
        Ok(gl)
    }

    unsafe fn compile_shader(&self, ty: u32, src: &str) -> Result<u32, String> {
        let shader = (self.create_shader)(ty);
        if shader == 0 {
            return Err("glCreateShader 返回 0".into());
        }
        let c = CString::new(src).map_err(|e| e.to_string())?;
        let ptr = c.as_ptr();
        (self.shader_source)(shader, 1, &ptr, std::ptr::null());
        (self.compile_shader)(shader);
        let mut status = 0i32;
        (self.get_shaderiv)(shader, GL_COMPILE_STATUS, &mut status);
        if status != GL_TRUE {
            let mut len = 0i32;
            (self.get_shaderiv)(shader, GL_INFO_LOG_LENGTH, &mut len);
            let mut buf = vec![0u8; len.max(1) as usize];
            (self.get_shader_info_log)(
                shader,
                buf.len() as i32,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut u8,
            );
            let log = String::from_utf8_lossy(&buf).trim().to_string();
            (self.delete_shader)(shader);
            return Err(format!("草顶点/片元着色器编译失败：{log}"));
        }
        Ok(shader)
    }

    unsafe fn link_program(&self, vs: &str, fs: &str) -> Result<u32, String> {
        let v = self.compile_shader(GL_VERTEX_SHADER, vs)?;
        let f = self.compile_shader(GL_FRAGMENT_SHADER, fs)?;
        let program = (self.create_program)();
        (self.attach_shader)(program, v);
        (self.attach_shader)(program, f);
        // GLSL 1.30 不保证 layout(location=) 顶点属性；用 GL2.0 的显式绑定固定 0..5。
        for (name, loc) in [
            ("aPos", 0u32),
            ("aAo", 1),
            ("iRoot", 2),
            ("iParams", 3),
            ("iTint", 4),
            ("iPhaseCell", 5),
        ] {
            let c = CString::new(name).unwrap();
            (self.bind_attrib_location)(program, loc, c.as_ptr());
        }
        (self.link_program)(program);
        let mut status = 0i32;
        (self.get_programiv)(program, GL_LINK_STATUS, &mut status);
        if status != GL_TRUE {
            let mut len = 0i32;
            (self.get_programiv)(program, GL_INFO_LOG_LENGTH, &mut len);
            let mut buf = vec![0u8; len.max(1) as usize];
            (self.get_program_info_log)(
                program,
                buf.len() as i32,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut u8,
            );
            let log = String::from_utf8_lossy(&buf).trim().to_string();
            (self.delete_program)(program);
            return Err(format!("草着色器链接失败：{log}"));
        }
        (self.delete_shader)(v);
        (self.delete_shader)(f);
        Ok(program)
    }

    unsafe fn uniform(&self, program: u32, name: &str) -> i32 {
        let c = CString::new(name).unwrap();
        (self.get_uniform_location)(program, c.as_ptr())
    }
}

#[derive(Clone, Copy)]
struct GpuBatch {
    vao: u32,
    vbo: u32,
    ibo: u32,
    instance_vbo: u32,
    index_count: i32,
    instance_count: i32,
}

/// GL 实例化草渲染器。一个 `GlFixedRaster` 持有一个；初始化失败保留明确错误。
pub struct GrassRenderer {
    gl: GrassGl,
    program: u32,
    u: Uniforms,
    batches: HashMap<u64, GpuBatch>,
}

struct Uniforms {
    view_proj: i32,
    viewport: i32,
    depth_bias: i32,
    time: i32,
    cell_s: i32,
    wind: i32,
    push: i32,
    push_t: i32,
    blast: i32,
    width_k: i32,
    color: i32,
    alpha: i32,
    cam_pos: i32,
    sun_dir: i32,
    sun_color: i32,
    amb_top: i32,
    amb_bottom: i32,
    amb_scale: i32,
    dir_intensity: i32,
    exposure: i32,
    fog_color: i32,
    fog_density: i32,
    ao_strength: i32,
    ao_scale: i32,
    toon_bands: i32,
}

impl GrassRenderer {
    pub fn load() -> Result<Self, String> {
        let gl = GrassGl::load()?;
        eprintln!("[grass-gpu] GL_VERSION={}", gl.version);
        if std::env::var_os("BECF_GRASS_DEBUG").is_some() {
            // 0x8B8C = GL_SHADING_LANGUAGE_VERSION；0x9126 = GL_CONTEXT_PROFILE_MASK。
            let slv = unsafe {
                let p = glGetString(0x8B8C);
                if p.is_null() {
                    "(null)".to_string()
                } else {
                    std::ffi::CStr::from_ptr(p).to_string_lossy().to_string()
                }
            };
            let prof = unsafe {
                let p = glGetString(0x9126);
                if p.is_null() {
                    "(null)".to_string()
                } else {
                    std::ffi::CStr::from_ptr(p).to_string_lossy().to_string()
                }
            };
            eprintln!("[grass-gpu] GL_SHADING_LANGUAGE_VERSION={slv} GL_CONTEXT_PROFILE_MASK(ptr)={prof}");
        }
        let program = unsafe { gl.link_program(GRASS_VERT_GLSL, GRASS_FRAG_GLSL)? };
        let u = unsafe {
            Uniforms {
                view_proj: gl.uniform(program, "uViewProj"),
                viewport: gl.uniform(program, "uViewport"),
                depth_bias: gl.uniform(program, "uDepthBias"),
                time: gl.uniform(program, "uTime"),
                cell_s: gl.uniform(program, "uCellS"),
                wind: gl.uniform(program, "uWind"),
                push: gl.uniform(program, "uPush"),
                push_t: gl.uniform(program, "uPushT[0]"),
                blast: gl.uniform(program, "uBlast[0]"),
                width_k: gl.uniform(program, "uWidthK"),
                color: gl.uniform(program, "uColor"),
                alpha: gl.uniform(program, "uAlpha"),
                cam_pos: gl.uniform(program, "uCamPos"),
                sun_dir: gl.uniform(program, "uSunDir"),
                sun_color: gl.uniform(program, "uSunColor"),
                amb_top: gl.uniform(program, "uAmbTop"),
                amb_bottom: gl.uniform(program, "uAmbBottom"),
                amb_scale: gl.uniform(program, "uAmbScale"),
                dir_intensity: gl.uniform(program, "uDirIntensity"),
                exposure: gl.uniform(program, "uExposure"),
                fog_color: gl.uniform(program, "uFogColor"),
                fog_density: gl.uniform(program, "uFogDensity"),
                ao_strength: gl.uniform(program, "uAoStrength"),
                ao_scale: gl.uniform(program, "uAoScale"),
                toon_bands: gl.uniform(program, "uToonBands"),
            }
        };
        Ok(Self {
            gl,
            program,
            u,
            batches: HashMap::new(),
        })
    }

    fn upload_batch(&mut self, batch: &GrassBatch) -> Result<GpuBatch, String> {
        let (verts, indices) = base_geometry(batch.segs);
        let mut vao = 0u32;
        let mut vbo = 0u32;
        let mut ibo = 0u32;
        let mut instance_vbo = 0u32;
        unsafe {
            (self.gl.gen_vertex_arrays)(1, &mut vao);
            (self.gl.bind_vertex_array)(vao);

            (self.gl.gen_buffers)(1, &mut vbo);
            (self.gl.bind_buffer)(GL_ARRAY_BUFFER, vbo);
            (self.gl.buffer_data)(
                GL_ARRAY_BUFFER,
                (verts.len() * std::mem::size_of::<f32>()) as isize,
                verts.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );

            (self.gl.gen_buffers)(1, &mut ibo);
            (self.gl.bind_buffer)(GL_ELEMENT_ARRAY_BUFFER, ibo);
            (self.gl.buffer_data)(
                GL_ELEMENT_ARRAY_BUFFER,
                (indices.len() * std::mem::size_of::<u16>()) as isize,
                indices.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );

            // 关键：glVertexAttribPointer 记录的是“当时绑定的 GL_ARRAY_BUFFER”。
            // 因此 aPos/aAo 必须在 vbo 仍绑定时声明，之后再切到实例 buffer，
            // 否则基础几何属性会指向实例数据，顶点变成垃圾坐标（整屏被三角形糊满）。
            let base_stride = (4 * std::mem::size_of::<f32>()) as i32;
            // aPos=0, aAo=1；实例属性从 2 开始。
            (self.gl.enable_vertex_attrib_array)(0);
            (self.gl.vertex_attrib_pointer)(0, 3, GL_FLOAT, GL_FALSE, base_stride, std::ptr::null());
            (self.gl.enable_vertex_attrib_array)(1);
            (self.gl.vertex_attrib_pointer)(
                1,
                1,
                GL_FLOAT,
                GL_FALSE,
                base_stride,
                (3 * std::mem::size_of::<f32>()) as *const c_void,
            );

            (self.gl.gen_buffers)(1, &mut instance_vbo);
            (self.gl.bind_buffer)(GL_ARRAY_BUFFER, instance_vbo);
            (self.gl.buffer_data)(
                GL_ARRAY_BUFFER,
                (batch.instances.len() * std::mem::size_of::<GrassInstance>()) as isize,
                batch.instances.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );

            let stride = std::mem::size_of::<GrassInstance>() as i32;
            // 实例属性打包（每项 vec4 对齐，见 GrassInstance 字段顺序）：
            //   iCellUv = (cell.x, cell.z, uv.x, uv.y)
            //   iDirY   = (dir.x, dir.y, y, tint)
            //   iHashes = (yaw, width, height, lean)
            //   iAux    = (kind, phase, clump, loose)
            assert_eq!(
                stride,
                64,
                "GrassInstance 必须是 64 字节（4 个 vec4 实例属性），否则字段偏移全错"
            );
            let instance_attrs: [(u32, i32, i32); 4] = [
                (2, 4, 0),  // iCellUv
                (3, 4, 16), // iDirY
                (4, 4, 32), // iHashes
                (5, 4, 48), // iAux
            ];
            for (loc, size, offset) in instance_attrs {
                (self.gl.enable_vertex_attrib_array)(loc);
                (self.gl.vertex_attrib_pointer)(
                    loc,
                    size,
                    GL_FLOAT,
                    GL_FALSE,
                    stride,
                    offset as *const c_void,
                );
                (self.gl.vertex_attrib_divisor)(loc, 1);
            }

            (self.gl.bind_vertex_array)(0);
        }
        Ok(GpuBatch {
            vao,
            vbo,
            ibo,
            instance_vbo,
            index_count: indices.len() as i32,
            instance_count: batch.instances.len() as i32,
        })
    }

    fn delete_batch(&mut self, old: GpuBatch) {
        unsafe {
            (self.gl.delete_vertex_arrays)(1, &old.vao);
            (self.gl.delete_buffers)(1, &old.vbo);
            (self.gl.delete_buffers)(1, &old.ibo);
            (self.gl.delete_buffers)(1, &old.instance_vbo);
        }
    }

    /// 绘制一个草桶。返回提交的三角形数。
    pub fn draw_batch(
        &mut self,
        batch: &GrassBatch,
        frame: &GrassFrame,
    ) -> Result<u32, String> {
        if batch.instances.is_empty() {
            return Ok(0);
        }
        // 草实例只在场景构建时生成；帧内只更新 uniform。旧实现每帧删除/重建
        // VBO/IBO/VAO，既伤性能，也会让 ARRAY_BUFFER 绑定残留到固定管线。
        let gpu = if let Some(gpu) = self.batches.get(&batch.id).copied() {
            gpu
        } else {
            let gpu = self.upload_batch(batch)?;
            self.batches.insert(batch.id, gpu);
            gpu
        };

        unsafe {
            (self.gl.use_program)(self.program);
            let u = &self.u;
            (self.gl.uniform_matrix4fv)(
                u.view_proj,
                1,
                GL_FALSE,
                frame.vp.m.as_ptr() as *const f32,
            );
            (self.gl.uniform2f)(u.viewport, frame.viewport[0], frame.viewport[1]);
            (self.gl.uniform1f)(u.depth_bias, frame.depth_bias);
            (self.gl.uniform1f)(u.time, frame.time);
            (self.gl.uniform1f)(u.cell_s, batch.cell);
            (self.gl.uniform3f)(u.wind, frame.wind[0], frame.wind[1], frame.wind[2]);
            (self.gl.uniform4f)(u.push, frame.push[0], frame.push[1], frame.push[2], frame.push[3]);
            (self.gl.uniform4fv)(
                u.push_t,
                4,
                frame.trails.as_ptr() as *const f32,
            );
            (self.gl.uniform4fv)(
                u.blast,
                6,
                frame.blasts.as_ptr() as *const f32,
            );
            (self.gl.uniform1f)(u.width_k, batch.width_k);
            (self.gl.uniform3f)(
                u.color,
                batch.color_linear[0],
                batch.color_linear[1],
                batch.color_linear[2],
            );
            (self.gl.uniform1f)(u.alpha, batch.alpha);
            (self.gl.uniform3f)(
                u.cam_pos,
                frame.cam_pos[0],
                frame.cam_pos[1],
                frame.cam_pos[2],
            );
            (self.gl.uniform3f)(
                u.sun_dir,
                frame.sun_dir[0],
                frame.sun_dir[1],
                frame.sun_dir[2],
            );
            (self.gl.uniform3f)(
                u.sun_color,
                frame.sun_color[0],
                frame.sun_color[1],
                frame.sun_color[2],
            );
            (self.gl.uniform3f)(
                u.amb_top,
                frame.amb_top[0],
                frame.amb_top[1],
                frame.amb_top[2],
            );
            (self.gl.uniform3f)(
                u.amb_bottom,
                frame.amb_bottom[0],
                frame.amb_bottom[1],
                frame.amb_bottom[2],
            );
            (self.gl.uniform1f)(u.amb_scale, frame.amb_scale);
            (self.gl.uniform1f)(u.dir_intensity, frame.dir_intensity);
            (self.gl.uniform1f)(u.exposure, frame.exposure);
            (self.gl.uniform3f)(
                u.fog_color,
                frame.fog_color[0],
                frame.fog_color[1],
                frame.fog_color[2],
            );
            (self.gl.uniform1f)(u.fog_density, frame.fog_density);
            (self.gl.uniform1f)(u.ao_strength, frame.ao_strength);
            (self.gl.uniform1f)(u.ao_scale, frame.ao_scale);
            (self.gl.uniform1i)(u.toon_bands, frame.toon_bands);

            (self.gl.bind_vertex_array)(gpu.vao);
            // 定位 GL 错误时先清空历史错误：固定管线/上一批可能已留下脏错误码。
            while unsafe { glGetError() } != 0 {}
            (self.gl.draw_elements_instanced)(
                GL_TRIANGLES,
                gpu.index_count,
                GL_UNSIGNED_SHORT,
                std::ptr::null(),
                gpu.instance_count,
            );
            if std::env::var_os("BECF_GRASS_DEBUG").is_some() {
                let e = unsafe { glGetError() };
                if e != 0 {
                    eprintln!(
                        "[grass-gpu] 绘制错误 id={} inst={} idx={} err=0x{:04X}",
                        batch.id, gpu.instance_count, gpu.index_count, e
                    );
                }
            }
            (self.gl.bind_vertex_array)(0);
            // 关键：固定管线使用客户端数组（glVertexPointer 的指针是内存地址）。
            // 若 ARRAY_BUFFER/ELEMENT_ARRAY_BUFFER 仍绑定草 VBO，旧指针会被当成
            // VBO 字节偏移，导致后续地形/模型顶点全部失效。
            (self.gl.bind_buffer)(GL_ARRAY_BUFFER, 0);
            (self.gl.bind_buffer)(GL_ELEMENT_ARRAY_BUFFER, 0);
            (self.gl.use_program)(0);
            // 固定管线后续批次会自行启用 client state/纹理/深度；这里只关闭本程序属性，
            // 避免 VAO 残留影响旧 glVertexPointer 路径。
            for loc in 0..6u32 {
                (self.gl.disable_vertex_attrib_array)(loc);
            }
        }
        Ok((gpu.index_count as u32 / 3) * gpu.instance_count as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_with_push() -> GrassFrame {
        let mut f = GrassFrame::default();
        f.time = 1.0;
        f.wind = [2.0, 0.0, 0.0];
        f.push = [0.0, 0.0, 1.45, 1.0];
        f
    }

    #[test]
    fn push_bends_outward_and_flattens() {
        let f = frame_with_push();
        let b = g_bend([1.0, 0.0], 0.5, &f);
        assert!(b.bend[0] > 0.0, "push x={}", b.bend[0]);
        assert!(b.flat_k > 0.0, "flat={}", b.flat_k);
        assert!(b.flat_k <= 0.45 + 1e-6);
    }

    #[test]
    fn phase_changes_wind_bend() {
        let f = frame_with_push();
        let a = g_bend([3.0, 4.0], 0.1, &f);
        let b = g_bend([3.0, 4.0], 0.9, &f);
        assert_ne!(a.bend, b.bend);
        assert!((0.15..=1.6).contains(&(f.wind[0].abs() / 6.0)));
    }

    #[test]
    fn footsteps_decay_and_add_flat() {
        let mut f = frame_with_push();
        f.push[3] = 0.0;
        f.trails[0] = [0.0, 0.0, 1.0, 0.0];
        let active = g_bend([0.8, 0.0], 0.2, &f);
        assert!(active.flat_k > 0.0);
        f.trails[0][2] = 0.0;
        let gone = g_bend([0.8, 0.0], 0.2, &f);
        assert_eq!(gone.flat_k, 0.0);
        assert!(active.bend[0] > gone.bend[0]);
    }

    #[test]
    fn noise_matches_periodic_lattice_hash() {
        // 整数格点处单层 value noise 必须等于该格 hash（无插值）。
        // fbm 会叠加多个倍频，因此这里直接对 pnoise 做格点对拍。
        assert_eq!(pnoise(0.0, 0.0, 6, 23), hash_i(0, 0, 23));
        assert_eq!(pnoise(1.0, 2.0, 8, 37), hash_i(1, 2, 37));
        assert!(noise_g([0.0, 0.0]).is_finite());
        assert!(noise_b([1.0, 2.0]).is_finite());
    }

    #[test]
    fn glsl_contains_original_constants() {
        // 源码级对拍：关键常量/公式必须留在着色器字符串中。
        for needle in [
            "0.014",
            "0.05 + 0.03 * wsK",
            "smoothstep(0.5, 0.72, g)",
            "smoothstep(0.38, 0.74, g)",
            "1.4 + 0.8 * wsK",
            "dot(root, wdir) * 0.35",
            "hA * 6.2831853",
            "0.12 + 0.1 * sin(ph)",
            "gustK * 0.75",
            "push * 1.3",
            "push * push * 0.45",
            "smoothstep(0.3, 1.5, td)",
            "tk * 1.1",
            "tk * 0.5",
            "age * 16.0",
            "exp(-pow((bd - front) / 2.5, 2.0))",
            "smoothstep(b.w * 3.0, b.w * 6.0, bd)",
            "gSheen * t * 0.7",
            // grass.js:347-352 每格 8 向旋转/镜像（不加就会出“垄”）
            "if (hc.y > 0.5) { uv0.x = 1.0 - uv0.x; dir0.x = -dir0.x; }",
            "if (fract(hc.x * 2.0) > 0.5) {",
            "vec2 root = cell + uv0 * S;",
            "float hA = fract(iAux.y + hC * 7.31);",
            // grass.js:383-389 每丛高度 / 距丛心 / 丛尺度噪声
            "float cH = fract(iAux.z + hC * 3.7);",
            "float clumpN = gNoiseR(root / 1.9 + 0.13);",
            "(0.78 + 0.44 * cH) * (1.12 - 0.3 * cR) * (0.82 + 0.36 * clumpN)",
            // grass.js:410 丛内喷泉朝向
            "normalize(dir0 * 1.6 + fwdV * (0.45 + 0.55 * iAux.w)",
            // grass.js:414 lean
            "0.12 + 0.38 * iHashes.w + 0.42 * cR",
            // grass.js:395-399 近处收短 + 眼高豁免
            "mix(0.10, 1.0, smoothstep(0.55, 2.8, distXZ))",
            // grass.js:419 根部下沉 6cm
            "vec3(root.x, iDirY.z - 0.06, root.y)",
        ] {
            assert!(GRASS_VERT_GLSL.contains(needle), "缺少公式：{needle}");
        }
    }
}
