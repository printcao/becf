//! GPU 场景管线探针：G0 几何/深度对拍 + G1 光照/阴影出图。
//!
//! 用法：
//! ```text
//! cargo run -p becf-gpu --bin scene_probe -- [out目录] [模式]
//!   模式： g0 | g1 | all     （默认 all）
//! ```
//!
//! 做的事：
//! 1. 用同一份参考场景（地面网格 + 6 个箱体 + 低模球）分别走
//!    ① **CPU 顶点着色基线**（GL 1.1 客户端数组 + CPU Lambert，等价引擎现状）
//!    ② **GPU 着色器**（`scene_gl`：世界空间 VBO + VS/FS 光照）
//!    输出两张 BMP + 深度图 + 逐像素差，**证明替换 CPU 顶点着色后画面不回归**。
//! 2. G1：GPU 多光源（平行+点+聚光）与阴影贴图开/关画面对比，输出性能数字。
//!
//! 所有像素都由 GPU 产生；CPU 只构造顶点数据、上传缓冲、提交命令。

// 探针是 Windows 桌面诊断工具：Android 上不链接 WGL/GL1.1 最终符号，
// 仅提供一个编译期存在的空 main（保证 `cargo build -p becf-gpu --target android` 通过）。
#[cfg(not(windows))]
fn main() {
    eprintln!("scene_probe 仅支持 Windows；Android 渲染走引擎 android_egl 路径。");
}

#[cfg(windows)]
mod win {
    use std::path::PathBuf;

use becf_core::math::{Mat4, Vec3};
use becf_gpu::scene_gl::{
    GpuLight, GpuMaterial, GpuMesh, SceneGl, ShadowQuality, TexImage, WaterConfig,
};
use becf_gpu::scene_ocean::{OceanParams, OceanScene, OceanToggles};

const W: i32 = 960;
const H: i32 = 600;

// ───────────────────────── 新自证模式（albedo/env/water）辅助 ─────────────────────────

#[derive(Clone)]
struct DrawItem {
    key: u64,
    mesh: GpuMesh,
    model: Mat4,
    mat: GpuMaterial,
    tex: Option<u64>,
}

/// 投影世界点到左上原点的屏幕像素坐标。
fn project_xy(vp: &Mat4, p: [f32; 3], w: i32, h: i32) -> Option<(f32, f32)> {
    let n = vp.transform_point(Vec3::new(p[0], p[1], p[2]));
    if n.z < -1.05 || n.z > 1.05 {
        return None;
    }
    Some((
        (n.x * 0.5 + 0.5) * w as f32,
        (1.0 - (n.y * 0.5 + 0.5)) * h as f32,
    ))
}

fn clamp_i(v: i32, lo: i32, hi: i32) -> i32 {
    v.clamp(lo, hi)
}

/// 以 (cx,cy) 为中心、半径 rad 的方块内：亮度均值/方差 + RGB 均值。
fn roi_stats(px: &[u32], cx: f32, cy: f32, rad: i32, w: i32, h: i32) -> (f32, f32, [f32; 3]) {
    let x0 = clamp_i((cx - rad as f32) as i32, 0, w - 1);
    let x1 = clamp_i((cx + rad as f32) as i32, 0, w - 1);
    let y0 = clamp_i((cy - rad as f32) as i32, 0, h - 1);
    let y1 = clamp_i((cy + rad as f32) as i32, 0, h - 1);
    let mut n = 0u64;
    let mut lum_sum = 0f64;
    let mut lum_sq = 0f64;
    let mut rgb = [0f64; 3];
    for y in y0..=y1 {
        for x in x0..=x1 {
            let c = px[(y * w + x) as usize];
            let r = ((c >> 16) & 0xFF) as f64;
            let g = ((c >> 8) & 0xFF) as f64;
            let b = (c & 0xFF) as f64;
            let lum = 0.299 * r + 0.587 * g + 0.114 * b;
            lum_sum += lum;
            lum_sq += lum * lum;
            rgb[0] += r;
            rgb[1] += g;
            rgb[2] += b;
            n += 1;
        }
    }
    let nf = n.max(1) as f64;
    let mean = (lum_sum / nf) as f32;
    let var = (lum_sq / nf - (lum_sum / nf) * (lum_sum / nf)).max(0.0) as f32;
    (
        mean,
        var,
        [
            (rgb[0] / nf) as f32,
            (rgb[1] / nf) as f32,
            (rgb[2] / nf) as f32,
        ],
    )
}

/// 归一化矩形（0..1，左上原点）内 RGB 均值。
fn rect_mean(px: &[u32], nx0: f32, ny0: f32, nx1: f32, ny1: f32, w: i32, h: i32) -> [f32; 3] {
    let x0 = (nx0 * w as f32) as i32;
    let x1 = (nx1 * w as f32) as i32;
    let y0 = (ny0 * h as f32) as i32;
    let y1 = (ny1 * h as f32) as i32;
    let mut n = 0u64;
    let mut rgb = [0f64; 3];
    for y in y0..y1 {
        for x in x0..x1 {
            let c = px[(y * w + x) as usize];
            rgb[0] += ((c >> 16) & 0xFF) as f64;
            rgb[1] += ((c >> 8) & 0xFF) as f64;
            rgb[2] += (c & 0xFF) as f64;
            n += 1;
        }
    }
    let nf = n.max(1) as f64;
    [
        (rgb[0] / nf) as f32,
        (rgb[1] / nf) as f32,
        (rgb[2] / nf) as f32,
    ]
}

/// 归一化矩形内两帧平均绝对像素差（0..255）。
fn rect_mean_abs_diff(
    a: &[u32],
    b: &[u32],
    nx0: f32,
    ny0: f32,
    nx1: f32,
    ny1: f32,
    w: i32,
    h: i32,
) -> f32 {
    let x0 = (nx0 * w as f32) as i32;
    let x1 = (nx1 * w as f32) as i32;
    let y0 = (ny0 * h as f32) as i32;
    let y1 = (ny1 * h as f32) as i32;
    let mut sum = 0f64;
    let mut n = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let ca = a[(y * w + x) as usize];
            let cb = b[(y * w + x) as usize];
            for sh in [16u32, 8, 0] {
                sum += (((ca >> sh) & 0xFF) as i32 - ((cb >> sh) & 0xFF) as i32).unsigned_abs()
                    as f64;
            }
            n += 3;
        }
    }
    (sum / n.max(1) as f64) as f32
}

fn count_diff_pixels(a: &[u32], b: &[u32]) -> u64 {
    a.iter().zip(b.iter()).filter(|(x, y)| x != y).count() as u64
}

/// 归一化矩形内平均亮度（0..255，Rec.601 权重）。
fn rect_lum(px: &[u32], nx0: f32, ny0: f32, nx1: f32, ny1: f32, w: i32, h: i32) -> f32 {
    let m = rect_mean(px, nx0, ny0, nx1, ny1, w, h);
    0.299 * m[0] + 0.587 * m[1] + 0.114 * m[2]
}

/// 归一化矩形内暗像素（亮度 < threshold）占比 0..1。
fn rect_dark_ratio(
    px: &[u32],
    nx0: f32,
    ny0: f32,
    nx1: f32,
    ny1: f32,
    w: i32,
    h: i32,
    threshold: f32,
) -> f32 {
    let x0 = (nx0 * w as f32) as i32;
    let x1 = (nx1 * w as f32) as i32;
    let y0 = (ny0 * h as f32) as i32;
    let y1 = (ny1 * h as f32) as i32;
    let mut dark = 0u64;
    let mut n = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let c = px[(y * w + x) as usize];
            let r = ((c >> 16) & 0xFF) as f32;
            let g = ((c >> 8) & 0xFF) as f32;
            let b = (c & 0xFF) as f32;
            let lum = 0.299 * r + 0.587 * g + 0.114 * b;
            if lum < threshold {
                dark += 1;
            }
            n += 1;
        }
    }
    dark as f32 / n.max(1) as f32
}

/// 裁剪并最近邻放大保存 BMP（焦散特写用）。
fn write_bmp_crop(
    path: &std::path::Path,
    px: &[u32],
    w: i32,
    _h: i32,
    x0: i32,
    y0: i32,
    cw: i32,
    ch: i32,
    scale: i32,
) -> std::io::Result<()> {
    let mut out = Vec::with_capacity((cw * ch * scale * scale) as usize);
    for y in 0..ch {
        for x in 0..cw {
            let c = px[((y0 + y) * w + (x0 + x)) as usize];
            for _ in 0..scale {
                for _ in 0..scale {
                    out.push(c);
                }
            }
        }
    }
    write_bmp(path, &out, cw * scale, ch * scale)
}

/// 通用一帧：begin → 阴影 → 不透明 → 水面 → end。
#[allow(clippy::too_many_arguments)]
fn run_frame(
    gl: &mut SceneGl,
    w: i32,
    h: i32,
    vp: &Mat4,
    eye: [f32; 3],
    clear: [f32; 3],
    lights: &[GpuLight],
    ambient: [f32; 3],
    shadow: ShadowQuality,
    casters: &[(u64, GpuMesh, Mat4)],
    items: &[DrawItem],
    water: Option<(WaterConfig, Vec<u64>)>,
) -> Result<Vec<u32>, String> {
    gl.set_linear_debug(false);
    gl.set_shadow_quality(shadow)?;
    gl.set_lights(lights, ambient);
    gl.begin_frame(vp, eye, clear);
    if shadow != ShadowQuality::Off && !casters.is_empty() {
        gl.render_shadow_maps(casters, [0.0, 0.0, 0.0], 12.0)?;
        gl.begin_frame(vp, eye, clear);
    }
    for it in items {
        gl.draw_mesh_textured(it.key, &it.mesh, &it.model, &it.mat, it.tex)?;
    }
    if let Some((cfg, receivers)) = water {
        gl.set_water(cfg);
        gl.set_caustic_receivers(&receivers);
        gl.draw_water()?;
    }
    let _ = (w, h);
    gl.end_frame()
}

/// 6 面不同配色的棋盘格贴图（每面一个 16×16 tile，4px 格）。
fn checker_texture() -> TexImage {
    const TILE: usize = 16;
    const N: usize = 6;
    let w = (TILE * N) as u32;
    let h = TILE as u32;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let cols: [[u8; 3]; 12] = [
        [225, 45, 45],
        [245, 245, 245],
        [45, 110, 225],
        [245, 245, 245],
        [45, 190, 90],
        [245, 245, 245],
        [235, 205, 45],
        [245, 245, 245],
        [210, 60, 220],
        [245, 245, 245],
        [45, 200, 215],
        [245, 245, 245],
    ];
    for face in 0..N {
        for y in 0..TILE {
            for x in 0..TILE {
                let cell = (x / 4 + y / 4) % 2;
                let c = cols[face * 2 + cell];
                let px = face * TILE + x;
                let i = (y * (TILE * N) + px) * 4;
                rgba[i] = c[0];
                rgba[i + 1] = c[1];
                rgba[i + 2] = c[2];
                rgba[i + 3] = 255;
            }
        }
    }
    TexImage {
        width: w,
        height: h,
        rgba,
    }
}

/// 六面 UV 映射到棋盘贴图各自 tile 的立方体。
fn textured_cube() -> GpuMesh {
    let (hx, hy, hz) = (1.0f32, 1.0, 1.0);
    let faces: [([f32; 3], [[f32; 3]; 4]); 6] = [
        ([0.0, 0.0, 1.0], [[-hx, -hy, hz], [hx, -hy, hz], [hx, hy, hz], [-hx, hy, hz]]),
        ([0.0, 0.0, -1.0], [[hx, -hy, -hz], [-hx, -hy, -hz], [-hx, hy, -hz], [hx, hy, -hz]]),
        ([1.0, 0.0, 0.0], [[hx, -hy, hz], [hx, -hy, -hz], [hx, hy, -hz], [hx, hy, hz]]),
        ([-1.0, 0.0, 0.0], [[-hx, -hy, -hz], [-hx, -hy, hz], [-hx, hy, hz], [-hx, hy, -hz]]),
        ([0.0, 1.0, 0.0], [[-hx, hy, hz], [hx, hy, hz], [hx, hy, -hz], [-hx, hy, -hz]]),
        ([0.0, -1.0, 0.0], [[-hx, -hy, -hz], [hx, -hy, -hz], [hx, -hy, hz], [-hx, -hy, hz]]),
    ];
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut uvs = Vec::new();
    let mut indices = Vec::new();
    for (f, (n, quad)) in faces.iter().enumerate() {
        let base = positions.len() as u32;
        let u0 = f as f32 / 6.0;
        let u1 = (f + 1) as f32 / 6.0;
        for (k, p) in quad.iter().enumerate() {
            positions.push(*p);
            normals.push(*n);
            let uu = if k % 2 == 0 { u0 } else { u1 };
            let vv = if k / 2 == 0 { 0.0 } else { 1.0 };
            uvs.push([uu, vv]);
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    GpuMesh {
        positions,
        normals,
        uvs,
        indices,
        skin_weights: Vec::new(),
        skin_joints: Vec::new(),
    }
}

/// 参考场景：地面 + 6 箱 + 1 球 + 1 灯柱。
struct Scene {
    items: Vec<Item>,
}

#[derive(Clone)]
struct Item {
    name: &'static str,
    mesh: GpuMesh,
    model: Mat4,
    material: GpuMaterial,
}

fn grid_ground(half: f32, cells: usize) -> GpuMesh {
    let step = (half * 2.0) / cells as f32;
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut uvs = Vec::new();
    let mut indices = Vec::new();
    for j in 0..=cells {
        for i in 0..=cells {
            let x = -half + i as f32 * step;
            let z = -half + j as f32 * step;
            positions.push([x, 0.0, z]);
            normals.push([0.0, 1.0, 0.0]);
            uvs.push([i as f32 / cells as f32, j as f32 / cells as f32]);
        }
    }
    let row = (cells + 1) as u32;
    for j in 0..cells as u32 {
        for i in 0..cells as u32 {
            let a = j * row + i;
            let b = a + 1;
            let c = a + row;
            let d = c + 1;
            indices.extend_from_slice(&[a, c, b, b, c, d]);
        }
    }
    GpuMesh {
        positions,
        normals,
        uvs,
        indices,
        skin_weights: Vec::new(),
        skin_joints: Vec::new(),
    }
}

fn box_mesh(sx: f32, sy: f32, sz: f32) -> GpuMesh {
    let (hx, hy, hz) = (sx * 0.5, sy * 0.5, sz * 0.5);
    let faces: [([f32; 3], [[f32; 3]; 4]); 6] = [
        ([0.0, 0.0, 1.0], [[-hx, -hy, hz], [hx, -hy, hz], [hx, hy, hz], [-hx, hy, hz]]),
        ([0.0, 0.0, -1.0], [[hx, -hy, -hz], [-hx, -hy, -hz], [-hx, hy, -hz], [hx, hy, -hz]]),
        ([1.0, 0.0, 0.0], [[hx, -hy, hz], [hx, -hy, -hz], [hx, hy, -hz], [hx, hy, hz]]),
        ([-1.0, 0.0, 0.0], [[-hx, -hy, -hz], [-hx, -hy, hz], [-hx, hy, hz], [-hx, hy, -hz]]),
        ([0.0, 1.0, 0.0], [[-hx, hy, hz], [hx, hy, hz], [hx, hy, -hz], [-hx, hy, -hz]]),
        ([0.0, -1.0, 0.0], [[-hx, -hy, -hz], [hx, -hy, -hz], [hx, -hy, hz], [-hx, -hy, hz]]),
    ];
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut uvs = Vec::new();
    let mut indices = Vec::new();
    for (n, quad) in faces {
        let base = positions.len() as u32;
        for (k, p) in quad.iter().enumerate() {
            positions.push(*p);
            normals.push(n);
            uvs.push([(k % 2) as f32, (k / 2) as f32]);
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    GpuMesh {
        positions,
        normals,
        uvs,
        indices,
        skin_weights: Vec::new(),
        skin_joints: Vec::new(),
    }
}

/// 低模 UV 球（镜面高光/曲面法线用）。
fn sphere_mesh(r: f32, seg: usize, rings: usize) -> GpuMesh {
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut uvs = Vec::new();
    let mut indices = Vec::new();
    for j in 0..=rings {
        let v = j as f32 / rings as f32;
        let phi = v * std::f32::consts::PI;
        for i in 0..=seg {
            let u = i as f32 / seg as f32;
            let theta = u * std::f32::consts::TAU;
            let n = [
                phi.sin() * theta.cos(),
                phi.cos(),
                phi.sin() * theta.sin(),
            ];
            positions.push([n[0] * r, n[1] * r, n[2] * r]);
            normals.push(n);
            uvs.push([u, v]);
        }
    }
    let row = (seg + 1) as u32;
    for j in 0..rings as u32 {
        for i in 0..seg as u32 {
            let a = j * row + i;
            let b = a + 1;
            let c = a + row;
            let d = c + 1;
            indices.extend_from_slice(&[a, c, b, b, c, d]);
        }
    }
    GpuMesh {
        positions,
        normals,
        uvs,
        indices,
        skin_weights: Vec::new(),
        skin_joints: Vec::new(),
    }
}

fn build_scene() -> Scene {
    let mut items = Vec::new();
    items.push(Item {
        name: "ground",
        mesh: grid_ground(14.0, 56),
        model: Mat4::identity(),
        material: GpuMaterial {
            albedo: [0.62, 0.62, 0.60],
            roughness: 0.85,
            metallic: 0.0,
            emissive: [0.0, 0.0, 0.0],
        },
    });
    let palette = [
        ([0.78, 0.24, 0.20], 0.55, 0.0),
        ([0.22, 0.48, 0.78], 0.35, 0.0),
        ([0.30, 0.66, 0.34], 0.65, 0.0),
        ([0.80, 0.72, 0.24], 0.25, 0.85),
        ([0.70, 0.70, 0.72], 0.15, 1.0),
        ([0.55, 0.32, 0.70], 0.45, 0.0),
    ];
    for (i, (c, rough, metal)) in palette.iter().enumerate() {
        let x = -6.0 + i as f32 * 2.4;
        items.push(Item {
            name: "cube",
            mesh: box_mesh(1.4, 1.4, 1.4),
            model: Mat4::translation(Vec3::new(x, 0.7, -1.5 + (i % 2) as f32 * 2.0)),
            material: GpuMaterial {
                albedo: *c,
                roughness: *rough,
                metallic: *metal,
                emissive: [0.0, 0.0, 0.0],
            },
        });
    }
    items.push(Item {
        name: "sphere",
        mesh: sphere_mesh(1.1, 40, 24),
        model: Mat4::translation(Vec3::new(0.0, 1.1, 3.2)),
        material: GpuMaterial {
            albedo: [0.85, 0.85, 0.88],
            roughness: 0.2,
            metallic: 1.0,
            emissive: [0.0, 0.0, 0.0],
        },
    });
    // 灯柱（会被点光照亮，也作为投射者）
    items.push(Item {
        name: "post",
        mesh: box_mesh(0.35, 3.2, 0.35),
        model: Mat4::translation(Vec3::new(4.2, 1.6, 2.0)),
        material: GpuMaterial {
            albedo: [0.45, 0.45, 0.48],
            roughness: 0.6,
            metallic: 0.2,
            emissive: [0.0, 0.0, 0.0],
        },
    });
    Scene { items }
}

fn camera_vp() -> (Mat4, [f32; 3]) {
    let eye = Vec3::new(-9.0, 7.0, 12.0);
    let target = Vec3::new(0.0, 1.0, 0.0);
    let view = Mat4::look_at(eye, target, Vec3::new(0.0, 1.0, 0.0));
    let proj = Mat4::perspective(48f32.to_radians(), W as f32 / H as f32, 0.1, 200.0);
    (proj.mul(&view), [eye.x, eye.y, eye.z])
}

// ── CPU 顶点着色基线（严格复刻引擎 `editor_render::lambert_color` 口径） ──
const AMBIENT: f32 = 0.35;
const LIGHT_DIR: [f32; 3] = [-0.408, 0.816, 0.408];

fn lambert_scale(n: [f32; 3]) -> f32 {
    let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
    let (nx, ny, nz) = if l > 1e-6 {
        (n[0] / l, n[1] / l, n[2] / l)
    } else {
        (0.0, 1.0, 0.0)
    };
    let dot = (nx * LIGHT_DIR[0] + ny * LIGHT_DIR[1] + nz * LIGHT_DIR[2]).max(0.0);
    (AMBIENT + (1.0 - AMBIENT) * dot).clamp(0.0, 1.0)
}

fn write_bmp(path: &std::path::Path, px: &[u32], w: i32, h: i32) -> std::io::Result<()> {
    use std::io::Write;
    let row_bytes = (w * 3 + 3) & !3;
    let data_size = row_bytes * h;
    let file_size = 54 + data_size;
    let mut f = std::fs::File::create(path)?;
    let mut header = Vec::with_capacity(54);
    header.extend_from_slice(b"BM");
    header.extend_from_slice(&(file_size as u32).to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&54u32.to_le_bytes());
    header.extend_from_slice(&40u32.to_le_bytes());
    header.extend_from_slice(&w.to_le_bytes());
    header.extend_from_slice(&h.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&24u16.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&(data_size as u32).to_le_bytes());
    header.extend_from_slice(&2835u32.to_le_bytes());
    header.extend_from_slice(&2835u32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    f.write_all(&header)?;
    let mut row = vec![0u8; row_bytes as usize];
    for y in (0..h).rev() {
        for x in 0..w {
            let c = px[(y * w + x) as usize];
            let i = (x * 3) as usize;
            row[i] = (c & 0xFF) as u8;
            row[i + 1] = ((c >> 8) & 0xFF) as u8;
            row[i + 2] = ((c >> 16) & 0xFF) as u8;
        }
        f.write_all(&row)?;
    }
    Ok(())
}

fn write_depth_pgm(path: &std::path::Path, depth: &[f32], w: i32, h: i32) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;
    write!(f, "P5\n{w} {h}\n255\n")?;
    let mut buf = Vec::with_capacity((w * h) as usize);
    for d in depth {
        // 近=亮、远=暗（0..1 → 255..0）
        let v = ((1.0 - d.clamp(0.0, 1.0)) * 255.0) as u8;
        buf.push(v);
    }
    f.write_all(&buf)?;
    Ok(())
}

/// CPU 顶点着色基线：GL 1.1 客户端数组 + CPU 计算的颜色（引擎现状口径）。
fn render_cpu_baseline(gl: &mut SceneGl, scene: &Scene) -> Result<Vec<u32>, String> {
    // 复用同一个 GPU 上下文与离屏 FBO：只替换"着色由谁算"，不替换"谁来光栅"。
    gl.set_fixed_pipeline();
    let (vp, eye) = camera_vp();
    gl.begin_frame(&vp, eye, [0.45, 0.55, 0.68]);
    unsafe {
        use std::ffi::c_void;
        extern "system" {
            fn glClearColor(r: f32, g: f32, b: f32, a: f32);
            fn glClearDepth(d: f64);
            fn glClear(mask: u32);
            fn glEnable(cap: u32);
            fn glDisable(cap: u32);
            fn glDepthFunc(f: u32);
            fn glViewport(x: i32, y: i32, w: i32, h: i32);
            fn glReadPixels(x: i32, y: i32, w: i32, h: i32, fmt: u32, ty: u32, d: *mut c_void);
            fn glFinish();
            fn glLoadMatrixf(m: *const f32);
            fn glMatrixMode(mode: u32);
            fn glEnableClientState(cap: u32);
            fn glDisableClientState(cap: u32);
            fn glVertexPointer(size: i32, ty: u32, stride: i32, p: *const c_void);
            fn glColorPointer(size: i32, ty: u32, stride: i32, p: *const c_void);
            fn glDrawElements(mode: u32, count: i32, ty: u32, idx: *const c_void);
            fn glShadeModel(m: u32);
        }
        const GL_DEPTH_TEST: u32 = 0x0B71;
        const GL_LEQUAL: u32 = 0x0203;
        const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
        const GL_DEPTH_BUFFER_BIT: u32 = 0x0100;
        const GL_MODELVIEW: u32 = 0x1700;
        const GL_PROJECTION: u32 = 0x1701;
        const GL_VERTEX_ARRAY: u32 = 0x8074;
        const GL_COLOR_ARRAY: u32 = 0x8076;
        const GL_FLOAT: u32 = 0x1406;
        const GL_UNSIGNED_BYTE: u32 = 0x1401;
        const GL_UNSIGNED_INT: u32 = 0x1405;
        const GL_TRIANGLES: u32 = 0x0004;
        const GL_SMOOTH: u32 = 0x1D01;
        const GL_RGBA: u32 = 0x1908;

        glEnableClientState(GL_VERTEX_ARRAY);
        glEnableClientState(GL_COLOR_ARRAY);
        glShadeModel(GL_SMOOTH);

        // 引擎口径：mvp 直接作为 MODELVIEW（等价 view_proj 预乘模型）。
        glMatrixMode(GL_MODELVIEW);
        for it in &scene.items {
            let mvp = vp.mul(&it.model);
            let mut flat = [0f32; 16];
            for c in 0..4 {
                for r in 0..4 {
                    flat[c * 4 + r] = mvp.m[c][r];
                }
            }
            glLoadMatrixf(flat.as_ptr());
            // 逐顶点颜色（CPU 光照）
            let mut colors: Vec<[u8; 4]> = Vec::with_capacity(it.mesh.positions.len());
            let nrm = if it.mesh.normals.len() == it.mesh.positions.len() {
                it.mesh.normals.clone()
            } else {
                vec![[0.0, 1.0, 0.0]; it.mesh.positions.len()]
            };
            for n in &nrm {
                // 模型含平移，法线按 3x3 线性部分旋转（等比缩放，直接取旋转）
                let nb = [
                    it.model.m[0][0] * n[0] + it.model.m[1][0] * n[1] + it.model.m[2][0] * n[2],
                    it.model.m[0][1] * n[0] + it.model.m[1][1] * n[1] + it.model.m[2][1] * n[2],
                    it.model.m[0][2] * n[0] + it.model.m[1][2] * n[1] + it.model.m[2][2] * n[2],
                ];
                let k = lambert_scale(nb);
                colors.push([
                    (it.material.albedo[0] * k * 255.0).clamp(0.0, 255.0) as u8,
                    (it.material.albedo[1] * k * 255.0).clamp(0.0, 255.0) as u8,
                    (it.material.albedo[2] * k * 255.0).clamp(0.0, 255.0) as u8,
                    255,
                ]);
            }
            glVertexPointer(3, GL_FLOAT, 0, it.mesh.positions.as_ptr() as *const c_void);
            glColorPointer(4, GL_UNSIGNED_BYTE, 0, colors.as_ptr() as *const c_void);
            glDrawElements(
                GL_TRIANGLES,
                it.mesh.indices.len() as i32,
                GL_UNSIGNED_INT,
                it.mesh.indices.as_ptr() as *const c_void,
            );
        }
        glDisableClientState(GL_COLOR_ARRAY);
        glDisableClientState(GL_VERTEX_ARRAY);
        glFinish();
    }
    // 像素由 GPU 光栅 + 回读，CPU 不写一个像素。
    gl.end_frame()
}

fn lights_g0() -> Vec<GpuLight> {
    vec![GpuLight {
        kind: 0,
        dir: LIGHT_DIR.map(|v| -v),
        color: [1.0, 1.0, 1.0],
        intensity: 1.0,
        cast_shadow: false,
        ..Default::default()
    }]
}

fn lights_g1() -> Vec<GpuLight> {
    vec![
        GpuLight {
            kind: 0,
            dir: [-0.35, -0.86, -0.37],
            color: [1.0, 0.96, 0.88],
            intensity: 1.15,
            cast_shadow: true,
            ..Default::default()
        },
        GpuLight {
            kind: 1,
            pos: [4.2, 3.2, 2.0],
            color: [1.0, 0.55, 0.25],
            intensity: 14.0,
            range: 11.0,
            cast_shadow: true,
            ..Default::default()
        },
        GpuLight {
            kind: 2,
            pos: [-6.0, 5.2, 4.5],
            dir: [0.35, -0.85, -0.38],
            color: [0.45, 0.75, 1.0],
            intensity: 26.0,
            range: 18.0,
            cone_deg: 34.0,
            cast_shadow: true,
            ..Default::default()
        },
    ]
}

fn diff_stats(a: &[u32], b: &[u32]) -> (f32, u32, u32) {
    let mut sum = 0f32;
    let mut max = 0u32;
    let mut over8 = 0u32;
    for (x, y) in a.iter().zip(b.iter()) {
        let d = |sh: u32| {
            let av = ((*x >> sh) & 0xFF) as i32;
            let bv = ((*y >> sh) & 0xFF) as i32;
            (av - bv).unsigned_abs()
        };
        for sh in [0u32, 8, 16] {
            let dd = d(sh);
            sum += dd as f32;
            max = max.max(dd);
            if dd > 8 {
                over8 += 1;
            }
        }
    }
    let n = (a.len() * 3).max(1) as f32;
    (sum / n, max, over8)
}

// ───────────────────────── 模式：albedo ─────────────────────────

fn run_albedo(gl: &mut SceneGl, out_dir: &std::path::Path) -> Result<(), String> {
    let (vp, eye) = camera_vp();
    let tex = checker_texture();
    gl.upload_albedo(100, &tex)?;

    let cube = textured_cube();
    let model = Mat4::translation(Vec3::new(0.0, 1.0, 0.0));
    let mat = GpuMaterial {
        albedo: [1.0, 1.0, 1.0],
        roughness: 0.7,
        metallic: 0.0,
        emissive: [0.0, 0.0, 0.0],
    };
    let light = GpuLight {
        kind: 0,
        dir: [-0.4, -0.8, -0.4],
        color: [1.0, 1.0, 1.0],
        intensity: 1.0,
        cast_shadow: false,
        ..Default::default()
    };
    let items = vec![DrawItem {
        key: 1,
        mesh: cube.clone(),
        model,
        mat,
        tex: Some(100),
    }];
    let px = run_frame(
        gl, W, H, &vp, eye, [0.45, 0.55, 0.68], &[light], [0.35, 0.35, 0.35],
        ShadowQuality::Off, &[], &items, None,
    )?;
    write_bmp(&out_dir.join("albedo_cube.bmp"), &px, W, H).unwrap();

    // 6 个面中心（立方体中心 y=1，半边长 1）。
    let centers: [[f32; 3]; 6] = [
        [1.0, 1.0, 0.0],
        [-1.0, 1.0, 0.0],
        [0.0, 2.0, 0.0],
        [0.0, 0.0, 0.0],
        [0.0, 1.0, 1.0],
        [0.0, 1.0, -1.0],
    ];
    let normals: [[f32; 3]; 6] = [
        [1.0, 0.0, 0.0],
        [-1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, -1.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.0, 0.0, -1.0],
    ];
    let mut face_means: Vec<(usize, [f32; 3])> = Vec::new();
    for i in 0..6 {
        let to_eye = [
            eye[0] - centers[i][0],
            eye[1] - centers[i][1],
            eye[2] - centers[i][2],
        ];
        let l = (to_eye[0] * to_eye[0] + to_eye[1] * to_eye[1] + to_eye[2] * to_eye[2]).sqrt();
        let dot = (normals[i][0] * to_eye[0]
            + normals[i][1] * to_eye[1]
            + normals[i][2] * to_eye[2])
            / l.max(1e-6);
        if dot > 0.05 {
            if let Some((sx, sy)) = project_xy(&vp, centers[i], W, H) {
                let (_, _, rgb) = roi_stats(&px, sx, sy, 16, W, H);
                face_means.push((i, rgb));
                println!(
                    "[albedo] face{i} 中心屏幕=({sx:.0},{sy:.0}) 平均RGB=({:.0},{:.0},{:.0})",
                    rgb[0], rgb[1], rgb[2]
                );
            }
        }
    }
    let mut max_pair = 0.0f32;
    for a in 0..face_means.len() {
        for b in (a + 1)..face_means.len() {
            let d = ((face_means[a].1[0] - face_means[b].1[0]).powi(2)
                + (face_means[a].1[1] - face_means[b].1[1]).powi(2)
                + (face_means[a].1[2] - face_means[b].1[2]).powi(2))
            .sqrt();
            max_pair = max_pair.max(d);
        }
    }
    println!("[albedo] 可见面={} 不同面平均色差最大欧氏距离={max_pair:.2}（阈值 8）", face_means.len());
    assert!(max_pair > 8.0, "不同面平均色差应 >8，实际 {max_pair:.2}");

    // 同 t 重跑逐像素一致。
    let px2 = run_frame(
        gl, W, H, &vp, eye, [0.45, 0.55, 0.68], &[light], [0.35, 0.35, 0.35],
        ShadowQuality::Off, &[], &items, None,
    )?;
    let diff = count_diff_pixels(&px, &px2);
    println!("[albedo] 同 t 重跑差异像素={diff}（要求 0）");
    assert_eq!(diff, 0, "同 t 重跑必须逐像素一致");
    Ok(())
}

// ───────────────────────── 模式：env ─────────────────────────

fn run_env(gl: &mut SceneGl, out_dir: &std::path::Path) -> Result<(), String> {
    let (vp, eye) = camera_vp();
    let sphere = sphere_mesh(1.0, 48, 32);
    let metal = GpuMaterial {
        albedo: [0.92, 0.92, 0.95],
        roughness: 0.2,
        metallic: 1.0,
        emissive: [0.0, 0.0, 0.0],
    };
    let rough = GpuMaterial {
        albedo: [0.92, 0.92, 0.95],
        roughness: 1.0,
        metallic: 1.0,
        emissive: [0.0, 0.0, 0.0],
    };
    let m1 = Mat4::translation(Vec3::new(-1.3, 1.0, 0.0));
    let m2 = Mat4::translation(Vec3::new(1.3, 1.0, 0.0));
    let light = GpuLight {
        kind: 0,
        dir: [-0.4, -0.8, -0.4],
        color: [1.0, 0.97, 0.92],
        intensity: 0.5,
        cast_shadow: false,
        ..Default::default()
    };
    let items = vec![
        DrawItem { key: 20, mesh: sphere.clone(), model: m1, mat: metal, tex: None },
        DrawItem { key: 21, mesh: sphere, model: m2, mat: rough, tex: None },
    ];

    gl.set_sky([0.30, 0.50, 0.85], [0.78, 0.82, 0.92], [0.14, 0.16, 0.22], 1.0);
    let px = run_frame(
        gl, W, H, &vp, eye, [0.45, 0.55, 0.68], &[light], [0.12, 0.12, 0.14],
        ShadowQuality::Off, &[], &items, None,
    )?;
    write_bmp(&out_dir.join("env_metal_rough.bmp"), &px, W, H).unwrap();

    let (mx, my) = project_xy(&vp, [-1.3, 1.0, 0.0], W, H).unwrap();
    let (rx, ry) = project_xy(&vp, [1.3, 1.0, 0.0], W, H).unwrap();
    let (m_mean, m_var, _) = roi_stats(&px, mx, my, 30, W, H);
    let (r_mean, r_var, _) = roi_stats(&px, rx, ry, 30, W, H);
    println!("[env] metal(rough0.2) mean={m_mean:.1} var={m_var:.1}");
    println!("[env] rough(1.0)     mean={r_mean:.1} var={r_var:.1}");
    assert!(
        m_var > 0.5 * r_var && m_var > 100.0,
        "金属球亮度方差应显著：metal={m_var:.1} rough={r_var:.1}"
    );

    // 换天空色后金属球均值变化 > 5。
    gl.set_sky([0.95, 0.32, 0.12], [0.98, 0.72, 0.42], [0.22, 0.10, 0.05], 1.0);
    let px2 = run_frame(
        gl, W, H, &vp, eye, [0.55, 0.40, 0.30], &[light], [0.12, 0.12, 0.14],
        ShadowQuality::Off, &[], &items, None,
    )?;
    write_bmp(&out_dir.join("env_sky_warm.bmp"), &px2, W, H).unwrap();
    let (m_mean2, _, _) = roi_stats(&px2, mx, my, 30, W, H);
    let delta = (m_mean - m_mean2).abs();
    println!("[env] 换色后 metal 均值 {m_mean:.1} -> {m_mean2:.1}，变化={delta:.1}（阈值 5）");
    assert!(delta > 5.0, "换天空色后球面均值变化应 >5，实际 {delta:.1}");
    Ok(())
}

// ───────────────────────── 模式：water ─────────────────────────

fn water_camera(aspect: f32) -> (Mat4, [f32; 3]) {
    let eye = Vec3::new(0.0, 3.4, 8.2);
    let target = Vec3::new(0.0, 0.05, 0.0);
    let view = Mat4::look_at(eye, target, Vec3::new(0.0, 1.0, 0.0));
    let proj = Mat4::perspective(50f32.to_radians(), aspect, 0.1, 200.0);
    (proj.mul(&view), [eye.x, eye.y, eye.z])
}

/// 焦散特写相机：近景俯视平台前方（z>2）的水下地板。
fn caustic_camera(aspect: f32) -> (Mat4, [f32; 3]) {
    let eye = Vec3::new(0.0, 1.5, 4.9);
    let target = Vec3::new(0.0, -0.7, 3.1);
    let view = Mat4::look_at(eye, target, Vec3::new(0.0, 1.0, 0.0));
    let proj = Mat4::perspective(55f32.to_radians(), aspect, 0.05, 200.0);
    (proj.mul(&view), [eye.x, eye.y, eye.z])
}

fn water_scene() -> (Vec<DrawItem>, Vec<(u64, GpuMesh, Mat4)>) {
    let floor_mesh = grid_ground(14.0, 48);
    let floor_model = Mat4::translation(Vec3::new(0.0, -0.7, 0.0));
    let floor_mat = GpuMaterial {
        albedo: [0.85, 0.85, 0.85],
        roughness: 0.9,
        metallic: 0.0,
        emissive: [0.0, 0.0, 0.0],
    };
    let platform_mesh = box_mesh(4.0, 0.4, 4.0);
    let platform_model = Mat4::translation(Vec3::new(0.0, -0.15, 0.0));
    let platform_mat = GpuMaterial {
        albedo: [0.42, 0.36, 0.30],
        roughness: 0.8,
        metallic: 0.0,
        emissive: [0.0, 0.0, 0.0],
    };
    let cube_mesh = box_mesh(0.9, 0.9, 0.9);
    let cube_model = Mat4::translation(Vec3::new(1.6, 0.75, -0.6));
    let cube_mat = GpuMaterial {
        albedo: [0.78, 0.24, 0.20],
        roughness: 0.5,
        metallic: 0.0,
        emissive: [0.0, 0.0, 0.0],
    };
    let items = vec![
        DrawItem { key: 10, mesh: floor_mesh.clone(), model: floor_model, mat: floor_mat, tex: Some(100) },
        DrawItem { key: 11, mesh: platform_mesh.clone(), model: platform_model, mat: platform_mat, tex: None },
        DrawItem { key: 12, mesh: cube_mesh.clone(), model: cube_model, mat: cube_mat, tex: None },
    ];
    let casters = vec![
        (11, platform_mesh, platform_model),
        (12, cube_mesh, cube_model),
    ];
    (items, casters)
}

fn water_cfg(time: f32, reflect: f32, caustic: f32) -> WaterConfig {
    WaterConfig {
        enabled: true,
        plane_y: 0.0,
        half_x: 10.0,
        half_z: 10.0,
        color: [0.05, 0.20, 0.24],
        absorption: 0.30,
        wave_strength: 1.0,
        wave_speed: 1.0,
        wave_scale: 1.0,
        reflect,
        caustic,
        time,
    }
}

fn run_water(gl: &mut SceneGl, out_dir: &std::path::Path) -> Result<(), String> {
    let (vp, eye) = water_camera(W as f32 / H as f32);
    let tex = checker_texture();
    gl.upload_albedo(100, &tex)?;
    let (items, casters) = water_scene();
    let light = GpuLight {
        kind: 0,
        dir: [-0.35, -0.86, -0.37],
        color: [1.0, 0.96, 0.88],
        intensity: 1.15,
        cast_shadow: true,
        ..Default::default()
    };
    let ambient = [0.16, 0.17, 0.20];
    let clear = [0.45, 0.55, 0.68];
    let receivers = vec![10u64];

    // 水面 ROI（归一化）：相机俯视下的中下部水面。
    let (rx0, ry0, rx1, ry1) = (0.30f32, 0.58f32, 0.70f32, 0.84f32);
    // 焦散 ROI：平台前方、无遮挡的水下地板（焦散只加到接收者漫反射）。
    let (kx0, ky0, kx1, ky1) = (0.34f32, 0.72f32, 0.66f32, 0.90f32);

    let mut render = |vp: &Mat4,
                      eye: [f32; 3],
                      time: f32,
                      reflect: f32,
                      caustic: f32|
     -> Result<Vec<u32>, String> {
        run_frame(
            gl, W, H, vp, eye, clear, &[light], ambient, ShadowQuality::Mid,
            &casters, &items,
            Some((water_cfg(time, reflect, caustic), receivers.clone())),
        )
    };

    let t0 = render(&vp, eye, 0.0, 1.0, 1.0)?;
    write_bmp(&out_dir.join("water_t0.bmp"), &t0, W, H).unwrap();
    let t05 = render(&vp, eye, 0.5, 1.0, 1.0)?;
    write_bmp(&out_dir.join("water_t05.bmp"), &t05, W, H).unwrap();
    let same_t = render(&vp, eye, 0.0, 1.0, 1.0)?;
    write_bmp(&out_dir.join("water_same_t.bmp"), &same_t, W, H).unwrap();
    let no_reflect = render(&vp, eye, 0.0, 0.0, 1.0)?;
    write_bmp(&out_dir.join("water_noreflect.bmp"), &no_reflect, W, H).unwrap();
    let caustic_on = render(&vp, eye, 0.3, 1.0, 1.0)?;
    write_bmp(&out_dir.join("water_caustic_on.bmp"), &caustic_on, W, H).unwrap();
    let caustic_off = render(&vp, eye, 0.3, 1.0, 0.0)?;
    write_bmp(&out_dir.join("water_caustic_off.bmp"), &caustic_off, W, H).unwrap();

    // 焦散特写：近景俯拍平台前方水下地板，开/关各一张。
    let (cvp, ceye) = caustic_camera(W as f32 / H as f32);
    let close_on = render(&cvp, ceye, 0.3, 1.0, 1.0)?;
    write_bmp(&out_dir.join("water_caustic_closeup.bmp"), &close_on, W, H).unwrap();
    let close_off = render(&cvp, ceye, 0.3, 1.0, 0.0)?;
    write_bmp(&out_dir.join("water_caustic_closeup_off.bmp"), &close_off, W, H).unwrap();
    let close_diff = rect_mean_abs_diff(&close_on, &close_off, 0.2, 0.35, 0.8, 0.95, W, H);

    let wave_diff = rect_mean_abs_diff(&t0, &t05, rx0, ry0, rx1, ry1, W, H);
    let determinism = count_diff_pixels(&t0, &same_t);
    let mean_on = rect_mean(&t0, rx0, ry0, rx1, ry1, W, H);
    let mean_off_ref = rect_mean(&no_reflect, rx0, ry0, rx1, ry1, W, H);
    let refl_brightness = mean_on[0] + mean_on[1] + mean_on[2]
        - (mean_off_ref[0] + mean_off_ref[1] + mean_off_ref[2]);
    let c_on = rect_mean(&caustic_on, kx0, ky0, kx1, ky1, W, H);
    let c_off = rect_mean(&caustic_off, kx0, ky0, kx1, ky1, W, H);
    let caustic_delta = (c_on[0] + c_on[1] + c_on[2]) - (c_off[0] + c_off[1] + c_off[2]);

    let st = gl.stats().clone();
    println!("[water] 水面 ROI 波动画素差 t0 vs t+0.5s：{wave_diff:.3}（阈值 0.5）");
    println!("[water] 同 t 重跑差异像素：{determinism}（要求 0）");
    println!(
        "[water] 反射开/关 ROI 亮度和：{:.1} vs {:.1}，差={refl_brightness:.2}（要求开更亮）",
        mean_on[0] + mean_on[1] + mean_on[2],
        mean_off_ref[0] + mean_off_ref[1] + mean_off_ref[2]
    );
    println!(
        "[water] 焦散开/关 ROI 亮度和：{:.1} vs {:.1}，差={caustic_delta:.2}（要求开更亮）",
        c_on[0] + c_on[1] + c_on[2],
        c_off[0] + c_off[1] + c_off[2]
    );
    println!(
        "[water] stats: water={} water_tris={} reflect_tris={} water_ms={:.2} reflect_ms={:.2} shadow_ms={:.2}",
        st.water, st.water_tris, st.reflect_tris, st.water_ms, st.reflect_ms, st.shadow_ms
    );

    println!("[water] 焦散特写近景开/关平均像素差：{close_diff:.3}（阈值 0.5）");

    assert!(wave_diff > 0.5, "t 与 t+0.5s 水面应有可见像素差，实际 {wave_diff:.3}");
    assert_eq!(determinism, 0, "同 t 重跑必须逐像素一致");
    assert!(refl_brightness > 1.0, "关反射后水面应变暗，亮度差 {refl_brightness:.2}");
    assert!(caustic_delta > 0.3, "焦散开应更亮，差 {caustic_delta:.2}");
    assert!(close_diff > 0.5, "焦散特写开/关应有可见差异，实际 {close_diff:.3}");

    // 1600×900 GPU 侧帧时间（不含回读；验证无每帧重建纹理/着色器/VAO）。
    if let Err(e) = gl.resize(1600, 900) {
        println!("[water] 1600x900 resize 失败（跳过性能段）：{e}");
    } else {
        let (vp9, eye9) = water_camera(1600.0 / 900.0);
        let frames = 30;
        let t = std::time::Instant::now();
        for _ in 0..frames {
            gl.begin_frame(&vp9, eye9, clear);
            gl.render_shadow_maps(&casters, [0.0, 0.0, 0.0], 12.0)?;
            gl.begin_frame(&vp9, eye9, clear);
            for it in &items {
                gl.draw_mesh_textured(it.key, &it.mesh, &it.model, &it.mat, it.tex)?;
            }
            gl.set_water(water_cfg(0.0, 1.0, 1.0));
            gl.set_caustic_receivers(&receivers);
            gl.draw_water()?;
            gl.finish();
        }
        let ms = t.elapsed().as_secs_f64() * 1000.0 / frames as f64;
        println!("[water] 1600x900 GPU 提交+阴影+水面 {ms:.2} ms/帧（{:.0} fps，不含回读）", 1000.0 / ms);
        gl.resize(W, H).ok();
    }
    Ok(())
}

// ───────────────────────── ocean 模式（previewr.html 1:1 复刻自证） ─────────────────────────

const OCEAN_W: i32 = 1280;
const OCEAN_H: i32 = 720;

fn ocean_toggles(
    shadow: bool,
    caustics: bool,
    foam: bool,
    sky_reflect: bool,
    water: bool,
) -> OceanToggles {
    OceanToggles { shadow, caustics, foam, sky_reflect, water }
}

/// 在指定归一化搜索区内滑动固定大小窗口，找 `mean(a)-mean(b)` 最大的窗口。
/// 返回 `(nx0, ny0, nx1, ny1, delta)`；`positive=false` 时取反（即 b 更亮）。
#[allow(clippy::too_many_arguments)]
fn best_signed_window(
    a: &[u32],
    b: &[u32],
    w: i32,
    h: i32,
    x0f: f32,
    y0f: f32,
    x1f: f32,
    y1f: f32,
    win_w: i32,
    win_h: i32,
    step: i32,
) -> (f32, f32, f32, f32, f32) {
    let x0 = (x0f * w as f32) as i32;
    let y0 = (y0f * h as f32) as i32;
    let x1 = (x1f * w as f32) as i32;
    let y1 = (y1f * h as f32) as i32;
    let mut best = f32::NEG_INFINITY;
    let mut rect = (0i32, 0i32, win_w, win_h);
    let mut y = y0;
    while y + win_h <= y1 {
        let mut x = x0;
        while x + win_w <= x1 {
            let mut sa = 0f64;
            let mut sb = 0f64;
            let mut n = 0u64;
            for yy in y..y + win_h {
                for xx in x..x + win_w {
                    let idx = (yy * w + xx) as usize;
                    let ca = a[idx];
                    let cb = b[idx];
                    let la = 0.299 * ((ca >> 16) & 0xFF) as f64
                        + 0.587 * ((ca >> 8) & 0xFF) as f64
                        + 0.114 * (ca & 0xFF) as f64;
                    let lb = 0.299 * ((cb >> 16) & 0xFF) as f64
                        + 0.587 * ((cb >> 8) & 0xFF) as f64
                        + 0.114 * (cb & 0xFF) as f64;
                    sa += la;
                    sb += lb;
                    n += 1;
                }
            }
            let delta = (sa - sb) / n.max(1) as f64;
            if delta > best as f64 {
                best = delta as f32;
                rect = (x, y, x + win_w, y + win_h);
            }
            x += step;
        }
        y += step;
    }
    (
        rect.0 as f32 / w as f32,
        rect.1 as f32 / h as f32,
        rect.2 as f32 / w as f32,
        rect.3 as f32 / h as f32,
        best,
    )
}

fn run_ocean(out_dir: &std::path::Path) -> Result<(), String> {
    let mut scene = OceanScene::new(OCEAN_W, OCEAN_H, 4)?;
    scene.make_current();
    println!(
        "[ocean] GL_VERSION={} 尺寸={}x{} MSAA={}",
        scene.gl_version(),
        OCEAN_W,
        OCEAN_H,
        scene.stats().msaa
    );

    // 预热一帧：首帧含驱动 JIT/着色器优化，耗时不代表稳态。
    {
        let mut p = OceanParams::default_orbit(0.0);
        p.toggles = OceanToggles::default();
        let _ = scene.draw(&p)?;
    }

    // (文件名, 开关)；base 全 true，其余各关一项。
    let frames: [(&str, OceanToggles); 6] = [
        ("ocean_base", ocean_toggles(true, true, true, true, true)),
        ("ocean_nocaustic", ocean_toggles(true, false, true, true, true)),
        ("ocean_nofoam", ocean_toggles(true, true, false, true, true)),
        ("ocean_noshadow", ocean_toggles(false, true, true, true, true)),
        ("ocean_noreflect", ocean_toggles(true, true, true, false, true)),
        ("ocean_nowater", ocean_toggles(true, true, true, true, false)),
    ];

    let mut images: Vec<(String, Vec<u32>)> = Vec::with_capacity(frames.len());
    let mut base_stats = None;
    for (name, tg) in frames {
        let mut p = OceanParams::default_orbit(0.0);
        p.toggles = tg;
        scene.make_current();
        let px = scene.draw(&p)?;
        if name == "ocean_base" {
            base_stats = Some(scene.stats());
        }
        let path = out_dir.join(format!("{name}.bmp"));
        write_bmp(&path, &px, OCEAN_W, OCEAN_H)
            .map_err(|e| format!("写 BMP 失败 {}: {e}", path.display()))?;

        // 固定 ROI（归一化）：天空在上、水面在中、沙地在下。
        let sky = rect_mean(&px, 0.25, 0.03, 0.75, 0.18, OCEAN_W, OCEAN_H);
        let water = rect_mean(&px, 0.15, 0.44, 0.85, 0.60, OCEAN_W, OCEAN_H);
        let sand = rect_mean(&px, 0.20, 0.66, 0.80, 0.95, OCEAN_W, OCEAN_H);
        // 沙地上明显偏暗的像素（阴影）占比：阈值 170（亮沙约 220+，阴影约 150~190）。
        let dark = rect_dark_ratio(&px, 0.20, 0.62, 0.80, 0.95, OCEAN_W, OCEAN_H, 170.0);
        println!(
            "[ocean] {name:16} sky=({:5.1},{:5.1},{:5.1}) water=({:5.1},{:5.1},{:5.1}) sand=({:5.1},{:5.1},{:5.1}) dark170={:.3}",
            sky[0], sky[1], sky[2], water[0], water[1], water[2],
            sand[0], sand[1], sand[2], dark
        );
        images.push((name.to_string(), px));
    }

    if let Some(st) = base_stats {
        println!(
            "[ocean] tris={} shadow_tris={} draw_calls={} msaa={} ms={:.2} water_ms={:.2} shadow_ms={:.2}",
            st.tris, st.shadow_tris, st.draw_calls, st.msaa, st.ms, st.water_ms, st.shadow_ms
        );
    }

    let base = &images[0].1;
    let nocaustic = &images[1].1;
    let noshadow = &images[3].1;

    // 焦散：水下浅滩带（y≈0.55~0.72）内找开焦散更亮的窗口。
    let (cx0, cy0, cx1, cy1, cd) = best_signed_window(
        base, nocaustic, OCEAN_W, OCEAN_H,
        0.10, 0.55, 0.90, 0.72, 160, 90, 16,
    );
    // 阴影：沙地（y≈0.58~0.95）内找关阴影更亮的窗口。
    let (sx0, sy0, sx1, sy1, sd) = best_signed_window(
        noshadow, base, OCEAN_W, OCEAN_H,
        0.05, 0.58, 0.95, 0.95, 150, 80, 16,
    );
    println!(
        "[ocean] caustic ROI=({:.3},{:.3})-({:.3},{:.3}) on-off lum delta={:+.3} (需>0)",
        cx0, cy0, cx1, cy1, cd
    );
    println!(
        "[ocean] shadow ROI=({:.3},{:.3})-({:.3},{:.3}) off-on lum delta={:+.3} (需>0)",
        sx0, sy0, sx1, sy1, sd
    );
    if cd <= 0.0 {
        return Err("焦散开关亮度差未为正".into());
    }
    if sd <= 0.0 {
        return Err("阴影开关亮度差未为正（关阴影应更亮）".into());
    }

    println!("[ocean] 六张对照图已写入 {}", out_dir.display());
    Ok(())
}

/// A1：SSAA2× 单帧出图（内部 2560×1440，2×2 box 下采样回 1280×720）。
fn run_ocean_ssaa(out_dir: &std::path::Path, ssaa: u32, tag: &str) -> Result<(), String> {
    let mut scene = OceanScene::new(OCEAN_W, OCEAN_H, 4)?.with_ssaa(ssaa)?;
    scene.make_current();
    println!(
        "[ocean-ssaa] GL_VERSION={} 请求={}x{} 内部={}x{} SSAA={} MSAA=4",
        scene.gl_version(),
        OCEAN_W,
        OCEAN_H,
        OCEAN_W * ssaa as i32,
        OCEAN_H * ssaa as i32,
        ssaa
    );

    // 预热。
    {
        let p = OceanParams::default_orbit(0.0);
        let _ = scene.draw(&p)?;
    }

    let p = OceanParams::default_orbit(0.0);
    scene.make_current();
    let px = scene.draw(&p)?;
    let st = scene.stats();
    println!(
        "[ocean-ssaa] {} tris={} draw_calls={} ms={:.2} water_ms={:.2} shadow_ms={:.2}",
        tag, st.tris, st.draw_calls, st.ms, st.water_ms, st.shadow_ms
    );

    let path = out_dir.join(format!("ocean_base_{tag}.bmp"));
    write_bmp(&path, &px, OCEAN_W, OCEAN_H)
        .map_err(|e| format!("写 BMP 失败 {}: {e}", path.display()))?;
    println!("[ocean-ssaa] 已写入 {}", path.display());
    Ok(())
}

pub fn main() {
    let mut args = std::env::args().skip(1);
    let out_dir = PathBuf::from(args.next().unwrap_or_else(|| "logs/scene_gpu".into()));
    let mode = args.next().unwrap_or_else(|| "all".into());
    std::fs::create_dir_all(&out_dir).expect("创建输出目录失败");

    println!("[probe] out={} mode={mode}", out_dir.display());

    // ocean 模式：独立 OceanScene（自带 WGL 上下文），不创建 SceneGl。
    if mode == "ocean" {
        if let Err(e) = run_ocean(&out_dir) {
            eprintln!("[probe] ocean 模式失败：{e}");
            std::process::exit(2);
        }
        return;
    }

    // A1：SSAA 出图。用法：scene_probe <out> ocean_ssaa [2|4]
    if mode == "ocean_ssaa" {
        let ssaa = args.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(2);
        let tag: String = if ssaa == 2 {
            "ssaa2".to_string()
        } else {
            format!("ssaa{ssaa}")
        };
        if let Err(e) = run_ocean_ssaa(&out_dir, ssaa, &tag) {
            eprintln!("[probe] ocean_ssaa 模式失败：{e}");
            std::process::exit(2);
        }
        return;
    }

    let scene = build_scene();
    let (vp, eye) = camera_vp();
    let tris: u64 = scene.items.iter().map(|i| i.mesh.tri_count() as u64).sum();

    // ── ① GPU 场景管线初始化（先建上下文，基线复用它） ──
    let mut gl = match SceneGl::new(W, H, 4) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("[probe] GPU 场景管线初始化失败：{e}");
            std::process::exit(2);
        }
    };
    println!(
        "[probe] GL_VERSION={} RENDERER={} MSAA={}x 尺寸={}x{}",
        gl.gl_version(),
        gl.name,
        gl.stats().msaa,
        W,
        H
    );

    // ── 新模式：albedo / env / water（独立自证，不跑 CPU 基线） ──
    if matches!(mode.as_str(), "albedo" | "env" | "water") {
        let result = match mode.as_str() {
            "albedo" => run_albedo(&mut gl, &out_dir),
            "env" => run_env(&mut gl, &out_dir),
            "water" => run_water(&mut gl, &out_dir),
            _ => unreachable!(),
        };
        if let Err(e) = result {
            eprintln!("[probe] {mode} 模式失败：{e}");
            std::process::exit(2);
        }
        println!("[probe] {mode} 完成：{}", out_dir.display());
        return;
    }

    // ── ② CPU 顶点着色基线（引擎现状口径，同一 FBO/同一光栅） ──
    let cpu = match render_cpu_baseline(&mut gl, &scene) {
        Ok(px) => {
            let p = out_dir.join("g0_cpu_vertex_lighting.bmp");
            write_bmp(&p, &px, W, H).unwrap();
            println!("[probe] CPU 基线 -> {}", p.display());
            px
        }
        Err(e) => {
            eprintln!("[probe] CPU 基线失败：{e}");
            std::process::exit(2);
        }
    };

    // ── ③ GPU 着色器：G0（单平行光、无阴影，对齐 CPU 基线） ──

    let run = |gl: &mut SceneGl, lights: &[GpuLight], shadow: ShadowQuality, ambient: f32| -> Result<Vec<u32>, String> {
        gl.set_linear_debug(false);
        gl.set_shadow_quality(shadow)?;
        gl.set_lights(lights, [ambient, ambient, ambient * 1.05]);
        gl.begin_frame(&vp, eye, [0.45, 0.55, 0.68]);
        if shadow != ShadowQuality::Off {
            let casters: Vec<_> = scene
                .items
                .iter()
                .enumerate()
                .map(|(i, it)| (i as u64 + 1, it.mesh.clone(), it.model))
                .collect();
            gl.render_shadow_maps(&casters, [0.0, 1.0, 0.0], 16.0)?;
            gl.begin_frame(&vp, eye, [0.45, 0.55, 0.68]);
        }
        for (i, it) in scene.items.iter().enumerate() {
            gl.draw_mesh(i as u64 + 1, &it.mesh, &it.model, &it.material)?;
        }
        gl.end_frame()
    };

    // G0：与 CPU 基线同参数（单平行光、ambient 0.35、无阴影、无高光）
    let g0_lights = lights_g0();
    let mut g0_items = scene.items.clone();
    for it in &mut g0_items {
        it.material.roughness = 1.0;
        it.material.metallic = 0.0;
    }
    let t0 = std::time::Instant::now();
    let gpu_g0 = match (|| -> Result<Vec<u32>, String> {
        gl.set_shadow_quality(ShadowQuality::Off)?;
        gl.set_linear_debug(true);
        gl.set_lights(&g0_lights, [0.35, 0.35, 0.35]);
        gl.begin_frame(&vp, eye, [0.45, 0.55, 0.68]);
        for (i, it) in g0_items.iter().enumerate() {
            gl.draw_mesh(i as u64 + 1, &it.mesh, &it.model, &it.material)?;
        }
        gl.end_frame()
    })() {
        Ok(px) => px,
        Err(e) => {
            eprintln!("[probe] G0 出图失败：{e}");
            std::process::exit(2);
        }
    };
    let g0_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let depth = gl.read_depth();
    write_bmp(&out_dir.join("g0_gpu_shader.bmp"), &gpu_g0, W, H).unwrap();
    write_depth_pgm(&out_dir.join("g0_depth.pgm"), &depth, W, H).unwrap();
    let (mean, max, over8) = diff_stats(&cpu, &gpu_g0);
    println!(
        "[probe] G0 对拍 CPU基线 vs GPU着色：mean_abs={mean:.2} max={max} px_over8={over8} ({:.2}%)",
        over8 as f32 / (W * H * 3) as f32 * 100.0
    );
    println!(
        "[probe] G0 单帧 {g0_ms:.2} ms（含 readback）tris={tris} draw_calls={} cpu_pixels={} msaa={}",
        gl.stats().draw_calls,
        gl.stats().cpu_pixels,
        gl.stats().msaa
    );

    if mode == "g1" || mode == "all" {
        // ── ③ G1：多光源 + 阴影开/关 ──
        let l1 = lights_g1();
        let t1 = std::time::Instant::now();
        let shadow_on = match run(&mut gl, &l1, ShadowQuality::Mid, 0.16) {
            Ok(px) => px,
            Err(e) => {
                eprintln!("[probe] G1 阴影出图失败：{e}");
                std::process::exit(2);
            }
        };
        let g1_ms = t1.elapsed().as_secs_f64() * 1000.0;
        write_bmp(&out_dir.join("g1_lights_shadow_on.bmp"), &shadow_on, W, H).unwrap();
        println!(
            "[probe] G1 阴影开：{g1_ms:.2} ms lights={} shadow_maps={} shadow_tris={} draw_calls={}",
            gl.stats().lights,
            gl.stats().shadow_maps,
            gl.stats().shadow_tris,
            gl.stats().draw_calls
        );

        if let Some((res, buf)) = gl.read_shadow_map() {
            let mut minv = 1.0f32;
            let mut maxv = 0.0f32;
            let mut occ = 0usize;
            for d in &buf {
                minv = minv.min(*d);
                maxv = maxv.max(*d);
                if *d < 0.999 {
                    occ += 1;
                }
            }
            println!(
                "[probe] 方向光阴影图 {res}x{res}：depth_min={minv:.4} max={maxv:.4} 有遮蔽texel={occ}/{}/占比{:.2}%",
                buf.len(),
                occ as f32 / buf.len() as f32 * 100.0
            );
            let path = out_dir.join("g1_shadow_dir.pgm");
            write_depth_pgm(&path, &buf, res, res).unwrap();
        }

        let t2 = std::time::Instant::now();
        let shadow_off = match run(&mut gl, &l1, ShadowQuality::Off, 0.16) {
            Ok(px) => px,
            Err(e) => {
                eprintln!("[probe] G1 无阴影出图失败：{e}");
                std::process::exit(2);
            }
        };
        let off_ms = t2.elapsed().as_secs_f64() * 1000.0;
        write_bmp(&out_dir.join("g1_lights_shadow_off.bmp"), &shadow_off, W, H).unwrap();
        let dark = |px: &[u32]| {
            let mut n = 0u64;
            for c in px {
                let r = (*c >> 16) & 0xFF;
                let g = (*c >> 8) & 0xFF;
                let b = *c & 0xFF;
                if r + g + b < 150 {
                    n += 1;
                }
            }
            n
        };
        println!(
            "[probe] G1 阴影关：{off_ms:.2} ms；阴影像素(暗于150) 开={} 关={}（差={}）",
            dark(&shadow_on),
            dark(&shadow_off),
            dark(&shadow_on) as i64 - dark(&shadow_off) as i64
        );
    }

    // ── ④ 帧循环基准（不含回读，模拟实际出帧路径） ──
    if mode == "bench" || mode == "all" {
        let l1 = lights_g1();
        gl.set_shadow_quality(ShadowQuality::Mid).ok();
        gl.set_lights(&l1, [0.16, 0.16, 0.17]);
        let frames = 120;
        let t = std::time::Instant::now();
        for _ in 0..frames {
            gl.begin_frame(&vp, eye, [0.45, 0.55, 0.68]);
            for (i, it) in scene.items.iter().enumerate() {
                gl.draw_mesh(i as u64 + 1, &it.mesh, &it.model, &it.material).ok();
            }
            gl.finish(); // 每帧等待 GPU，得到"真 GPU 帧时间"
        }
        let avg = t.elapsed().as_secs_f64() * 1000.0 / frames as f64;
        println!(
            "[probe] 帧循环基准 {W}x{H} MSAA={}x tris={} lights={}：{avg:.2} ms/帧（{:.0} fps，仅 GPU 提交+光栅，无回读）",
            gl.stats().msaa,
            tris,
            l1.len(),
            1000.0 / avg
        );
    }

    println!("[probe] 完成：{}", out_dir.display());
}

} // mod win

#[cfg(windows)]
fn main() {
    win::main();
}











