//! rfcompare —— 同一场景分别用 Rust 基准光栅与 C++ renderflow 后端渲染，
//! 比较逐像素差异与耗时，并输出两份 BMP + 一份 Markdown 数据表。
//!
//! 用法：`cargo run --release -p renderflow --bin rfcompare -- docs/验收/render`
//!
//! 场景为固定种子的 LCG 程序化三角形（不依赖外部资产），保证两端输入一致。
//! 阈值：差异像素占比 ≤ 0.5% 且最大通道差 ≤ 2 视为一致（允许半像素级差异）。

use std::ffi::c_void;
use std::path::PathBuf;

use becf_core::color::Color;
use becf_core::framebuffer::Framebuffer;
use becf_core::texture::{FilterMode, Texture};
use renderflow::{rf_begin_frame, rf_end_frame, rf_tri_flat3, rf_tri_uv, RfFrame};

const W: usize = 960;
const H: usize = 540;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn f(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (self.next() as f32 / 2147483648.0) * (hi - lo)
    }
}

#[derive(Clone, Copy)]
struct Tri {
    a: [f32; 4],
    b: [f32; 4],
    c: [f32; 4],
    ca: u32,
    cb: u32,
    cc: u32,
    uv: Option<([f32; 6], [u32; 3])>, // (uv 六元, tex indices 0/1 + tint)
}

fn scene() -> Vec<Tri> {
    let mut r = Lcg(0x9E37_79B9_7F4A_7C15);
    let mut v = Vec::new();
    // 800 个随机平面/渐变三角形（深度分层，覆盖重叠区域）
    for _ in 0..800 {
        let z = r.f(0.2, 1.0);
        let w = r.f(0.6, 1.6);
        let cx = r.f(-1.15, 1.15);
        let cy = r.f(-1.15, 1.15);
        let s = r.f(0.05, 0.35);
        let a = [cx - s, cy - s, z, w];
        let b = [cx + s * r.f(0.5, 1.5), cy - s, z, w];
        let c = [cx, cy + s * r.f(0.5, 1.5), z, w];
        v.push(Tri {
            a,
            b,
            c,
            ca: ((r.next() as u32 & 0xFF) << 16) | ((r.next() as u32 & 0xFF) << 8) | (r.next() as u32 & 0xFF),
            cb: 0x00_40_80,
            cc: 0x00_C0_60,
            uv: None,
        });
    }
    // 200 个贴图四边形（2 三角/个，近平面、纹理采样 + alpha）
    for _ in 0..200 {
        let z = r.f(0.9, 1.0);
        let cx = r.f(-1.0, 1.0);
        let cy = r.f(-1.0, 1.0);
        let s = r.f(0.08, 0.3);
        let a = [cx - s, cy - s, z, 1.0];
        let b = [cx + s, cy - s, z, 1.0];
        let c = [cx + s, cy + s, z, 1.0];
        let d = [cx - s, cy + s, z, 1.0];
        let uv0 = ([0.0, 0.0, 1.0, 0.0, 1.0, 1.0], [0, 0, 0]);
        let uv1 = ([0.0, 0.0, 1.0, 1.0, 0.0, 1.0], [0, 0, 0]);
        v.push(Tri { a, b, c, ca: 0, cb: 0, cc: 0, uv: Some(uv0) });
        v.push(Tri { a, b, c: d, ca: 0, cb: 0, cc: 0, uv: Some(uv1) });
    }
    v
}

fn texture(seed: u64, n: usize, alpha: u8) -> Texture {
    let mut r = Lcg(seed);
    let mut rgba = Vec::with_capacity(n * n * 4);
    for i in 0..n * n {
        let band = ((i / n) % 8) as u8;
        rgba.push(r.next() as u8);
        rgba.push(band.wrapping_mul(30).wrapping_add(20));
        rgba.push(((i % n) as u8).wrapping_mul(255 / n as u8));
        rgba.push(if band % 3 == 0 { alpha } else { 255 });
    }
    Texture::new(n as u32, n as u32, rgba).unwrap()
}

fn render_rust(tris: &[Tri], tex: &Texture, iters: usize) -> (Vec<u32>, f64) {
    let mut fb = Framebuffer::new(W, H);
    let mut best = f64::MAX;
    let mut out = Vec::new();
    for _ in 0..iters.max(1) {
        fb.clear(0);
        let t0 = std::time::Instant::now();
        for t in tris {
            match t.uv {
                None => fb.tri_clip_colors_raw(t.a, t.ca, t.b, t.cb, t.c, t.cc),
                Some((uv, tint)) => {
                    fb.tri_clip_uv_raw(t.a, t.b, t.c, uv[0], uv[1], uv[2], uv[3], uv[4], uv[5], tex, tint[0]);
                }
            }
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if ms < best {
            best = ms;
            out = fb.pixels.clone();
        }
    }
    (out, best)
}

fn render_cpp(tris: &[Tri], tex: &Texture, iters: usize) -> (Vec<u32>, f64) {
    let mut px = vec![0u32; W * H];
    let mut depth = vec![0f32; W * H];
    let f = RfFrame {
        width: W as i32,
        height: H as i32,
        pixels: px.as_mut_ptr(),
        depth: depth.as_mut_ptr(),
        clip_x0: 0.0,
        clip_y0: 0.0,
        clip_x1: W as f32,
        clip_y1: H as f32,
    };
    let mut best = f64::MAX;
    let mut out = Vec::new();
    for it in 0..iters.max(1) {
        px.fill(0);
        depth.fill(0.0);
        let t0 = std::time::Instant::now();
        unsafe {
            assert_eq!(rf_begin_frame(&f as *const RfFrame as *const c_void), 0);
            for t in tris {
                match t.uv {
                    None => {
                        rf_tri_flat3(
                            t.a.as_ptr() as *const c_void,
                            t.b.as_ptr() as *const c_void,
                            t.c.as_ptr() as *const c_void,
                            t.ca,
                            t.cb,
                            t.cc,
                        );
                    }
                    Some((uv, _)) => {
                        rf_tri_uv(
                            t.a.as_ptr() as *const c_void,
                            t.b.as_ptr() as *const c_void,
                            t.c.as_ptr() as *const c_void,
                            uv[0], uv[1], uv[2], uv[3], uv[4], uv[5],
                            tex.rgba.as_ptr() as *const c_void,
                            tex.width as i32,
                            tex.height as i32,
                            0,
                            0,
                            0,
                        );
                    }
                }
            }
            assert_eq!(rf_end_frame(), 0);
        }
        let mut st = renderflow::RfStats::default();
        unsafe {
            renderflow::rf_frame_stats(&mut st as *mut renderflow::RfStats as *mut c_void);
        }
        eprintln!(
            "[rfcompare] tris={} pixels={} us={} threads={}",
            st.tris, st.pixels, st.us, st.threads
        );
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if ms < best {
            best = ms;
            out = px.clone();
        }
        let _ = it;
    }
    (out, best)
}

fn write_bmp(path: &PathBuf, px: &[u32], w: usize, h: usize) -> std::io::Result<()> {
    let row = w * 3;
    let pad = (4 - row % 4) % 4;
    let size = 54 + (row + pad) * h;
    let mut buf = Vec::with_capacity(size);
    buf.extend_from_slice(b"BM");
    buf.extend_from_slice(&(size as u32).to_le_bytes());
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&54u32.to_le_bytes());
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&(w as i32).to_le_bytes());
    buf.extend_from_slice(&(h as i32).to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&24u16.to_le_bytes());
    buf.extend_from_slice(&[0; 24]);
    for y in (0..h).rev() {
        for x in 0..w {
            let c = px[y * w + x];
            buf.push((c & 0xFF) as u8);
            buf.push(((c >> 8) & 0xFF) as u8);
            buf.push(((c >> 16) & 0xFF) as u8);
        }
        buf.extend(std::iter::repeat(0).take(pad));
    }
    std::fs::write(path, buf)
}

fn main() {
    let out_dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("docs/验收/render"));
    std::fs::create_dir_all(&out_dir).expect("mkdir");

    let tris = scene();
    let tex = texture(0xDEAD_BEEF, 64, 200);
    let iters = std::env::var("RFCOMPARE_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    let (rust_px, rust_ms) = render_rust(&tris, &tex, iters);
    let (cpp_px, cpp_ms) = render_cpp(&tris, &tex, iters);

    let mut diff = 0usize;
    let mut max_ch = 0i32;
    for (a, b) in rust_px.iter().zip(cpp_px.iter()) {
        if a != b {
            diff += 1;
            for sh in [0, 8, 16] {
                let d = (((a >> sh) & 0xFF) as i32 - ((b >> sh) & 0xFF) as i32).abs();
                if d > max_ch {
                    max_ch = d;
                }
            }
        }
    }
    let ratio = diff as f64 / (W * H) as f64;
    let same = ratio <= 0.005 && max_ch <= 2;

    let nz_r = rust_px.iter().filter(|p| **p != 0).count();
    let nz_c = cpp_px.iter().filter(|p| **p != 0).count();
    eprintln!(
        "[rfcompare] 非零像素 rust={nz_r} cpp={nz_c}；样本 rust[0..4]={:?} cpp[0..4]={:?} 中心 rust={:#08X} cpp={:#08X}",
        &rust_px[0..4],
        &cpp_px[0..4],
        rust_px[(H / 2) * W + W / 2],
        cpp_px[(H / 2) * W + W / 2]
    );

    let _ = write_bmp(&out_dir.join("rfcompare_rust.bmp"), &rust_px, W, H);
    let _ = write_bmp(&out_dir.join("rfcompare_cpp.bmp"), &cpp_px, W, H);

    let report = format!(
        "# renderflow 与 Rust 基准对比\n\n\
         > 生成：rfcompare（程序化场景，{}x{}，{} 个三角形）\n\n\
         | 后端 | 耗时(ms) | 差异像素 | 差异占比 | 最大通道差 |\n|---|---|---|---|---|\n\
         | Rust 软件光栅 | {:.2} | 基准 | 0 | 0 |\n\
         | C++ renderflow | {:.2} | {} | {:.3}% | {} |\n\n\
         判定：{}（阈值：差异占比 ≤0.5% 且最大通道差 ≤2）\n",
        W,
        H,
        tris.len(),
        rust_ms,
        cpp_ms,
        diff,
        ratio * 100.0,
        max_ch,
        if same { "一致" } else { "超出阈值（未通过）" }
    );
    std::fs::write(out_dir.join("rfcompare.md"), &report).expect("write md");
    println!("{report}");
    println!("输出目录：{}", out_dir.display());
    if !same {
        std::process::exit(1);
    }
}
