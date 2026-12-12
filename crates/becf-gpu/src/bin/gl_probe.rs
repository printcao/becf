//! GPU 光栅后端自测：功能（颜色/深度/贴图/底图/朝向）+ 性能（2 万三角整帧回读）。
//!
//! 顶点契约与 `framebuffer::project` 后传给 GPU 的一致：裁剪空间 `[x,y,z,w]`，
//! 深度取 `1/w`（z 分量后端不使用）。本探针用 [`clip`] 把“屏幕像素 + inv”
//! 反算成裁剪坐标，避免再用已废弃的 `[x,y,inv,0]` 屏幕空间口径。
//!
//! cargo run -p becf-gpu --bin gl_probe -- [bmp路径] [宽] [高] [vk|gl|auto] [帧数]
//!
//! 退出码：全部断言通过且无 device lost 为 0；否则 1。

use becf_core::framebuffer::Framebuffer;
use becf_core::raster_ext::GpuRaster;
use becf_core::texture::Texture;
use std::time::Instant;

fn pixel(px: &[u32], w: usize, x: usize, y: usize) -> u32 {
    px[y * w + x]
}

/// 屏幕像素 (x,y)（y 向下）+ 深度 inv=1/w → 裁剪空间 `[x,y,z,w]`。
/// 与 gl_fixed/vk_stream 内部的 `to_screen` 互为逆变换。
fn clip(w: f32, h: f32, x: f32, y: f32, inv: f32) -> [f32; 4] {
    let cw = 1.0 / inv;
    let xc = (x / w * 2.0 - 1.0) * cw;
    let yc = (1.0 - y / h * 2.0) * cw;
    [xc, yc, 0.0, cw]
}

fn rgb(c: u32) -> (u32, u32, u32) {
    ((c >> 16) & 0xFF, (c >> 8) & 0xFF, c & 0xFF)
}

/// 在 (cx,cy) 周围 patch 内找最接近期望 RGB 的像素，返回最小通道差。
fn patch_min_dist(px: &[u32], w: usize, h: usize, cx: usize, cy: usize, exp: (u32, u32, u32)) -> i32 {
    let mut best = i32::MAX;
    for dy in 0..5 {
        for dx in 0..5 {
            let x = (cx + dx).saturating_sub(2).min(w - 1);
            let y = (cy + dy).saturating_sub(2).min(h - 1);
            let (r, g, b) = rgb(pixel(px, w, x, y));
            let d = (r as i32 - exp.0 as i32).abs()
                + (g as i32 - exp.1 as i32).abs()
                + (b as i32 - exp.2 as i32).abs();
            best = best.min(d);
        }
    }
    best
}

struct Report {
    failures: u32,
}

impl Report {
    fn check(&mut self, name: &str, cond: bool, detail: String) {
        if cond {
            println!("[gpu-probe]   PASS {name} {detail}");
        } else {
            self.failures += 1;
            println!("[gpu-probe]   FAIL {name} {detail}");
        }
    }
}

/// 真实 GL additive 像素探针：同一个大三角画两次（重叠），走 `tri_uv3_add`
/// （`gl_fixed.rs` 内 `glBlendFunc(GL_SRC_ALPHA, GL_ONE)` + 关深度写），
/// 把回读 RGB 与 CPU `add_span`→`add_bl` 的同像素整数结果逐通道对比。
///
/// 纹理为均匀半透明白（RGB=255, A=64），顶点 alpha 固定 255（GL_MODULATE 后
/// 源 alpha=64），故每个三角在覆盖像素上的加法量为 255*64/255=64，两次=128。
/// 允许 ±1 的 8bit 量化/插值差；超过即失败。输出固定单行：
/// `ADDITIVE_PROBE ok px=(r,g,b) cpu=(r,g,b) delta=n`
fn additive_pixel_probe(r: &mut dyn GpuRaster, w: usize, h: usize, rep: &mut Report) {
    let w32 = w as f32;
    let h32 = h as f32;
    // 取大三角内部、远离斜边与屏幕边缘的点（w/4,h/4），避免覆盖度/边缘 AA 干扰。
    let cx = (w / 4) as i32;
    let cy = (h / 4) as i32;

    let tex = Texture::new(
        2,
        2,
        vec![
            255u8, 255, 255, 64, 255, 255, 255, 64, 255, 255, 255, 64, 255, 255, 255, 64,
        ],
    )
    .expect("additive 半透明纹理");

    let mut px = vec![0u32; w * h];
    r.new_frame();
    r.begin(w as i32, h as i32, &px, (0.0, 0.0, w32, h32));
    let a = clip(w32, h32, 0.0, 0.0, 0.9);
    let b = clip(w32, h32, w32, 0.0, 0.9);
    let c = clip(w32, h32, 0.0, h32, 0.9);
    // 两次完全重叠的加法三角；depth_write=false（原作 depthWrite:false）。
    for _ in 0..2 {
        r.tri_uv3_add(
            a, b, c, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, &tex, 0x00FF_FFFF, 0x00FF_FFFF,
            0x00FF_FFFF, false,
        );
    }
    r.end_frame(&mut px);
    let gpu = pixel(&px, w, cx as usize, cy as usize);
    let (gr, gg, gb) = rgb(gpu);

    // CPU 参考：同一像素连续两次 add_span（内部即 add_bl：dst + src*coverage/255）。
    let mut fb = Framebuffer::new(w, h);
    fb.add_span(cx, cx + 1, cy, 0x00FF_FFFF, 64);
    fb.add_span(cx, cx + 1, cy, 0x00FF_FFFF, 64);
    let cpu = fb.get(cx, cy);
    let (cr, cg, cb) = rgb(cpu);

    let delta = (gr as i32 - cr as i32)
        .abs()
        .max((gg as i32 - cg as i32).abs())
        .max((gb as i32 - cb as i32).abs());
    let ok = delta <= 1;
    if ok {
        println!("ADDITIVE_PROBE ok px=({gr},{gg},{gb}) cpu=({cr},{cg},{cb}) delta={delta}");
    } else {
        println!("ADDITIVE_PROBE FAIL px=({gr},{gg},{gb}) cpu=({cr},{cg},{cb}) delta={delta}");
    }
    rep.check(
        "additive SRC_ALPHA,ONE 双三角累加(±1)",
        ok,
        format!("gpu=({gr},{gg},{gb}) cpu=({cr},{cg},{cb}) delta={delta}"),
    );
}

/// 跑一整套断言。返回 false 表示本帧有失败或后端致命错误。
fn run_frame(
    r: &mut dyn GpuRaster,
    w: usize,
    h: usize,
    frame: u32,
    rep: &mut Report,
    bmp_path: Option<&str>,
) -> bool {
    let tag = format!("[f{frame}]");
    println!("[gpu-probe] === 第 {frame} 帧 ===");

    // 1) 纯色三角（顶点色插值；质心处约为三色平均 127,127,127）。
    let mut px = vec![0u32; w * h];
    r.new_frame();
    r.begin(w as i32, h as i32, &px, (0.0, 0.0, w as f32, h as f32));
    let (w32, h32) = (w as f32, h as f32);
    r.tri_flat3(
        clip(w32, h32, 10.0, 10.0, 0.9),
        clip(w32, h32, w32 - 10.0, 10.0, 0.9),
        clip(w32, h32, w32 * 0.5, h32 - 10.0, 0.9),
        0x00FF_4040,
        0x0040_FF40,
        0x0040_40FF,
    );
    r.end_frame(&mut px);
    let centroid_y = ((h32 + 10.0) / 3.0) as usize;
    let dist = patch_min_dist(&px, w, h, w / 2, centroid_y, (127, 127, 127));
    let outside = pixel(&px, w, 2, 2);
    rep.check(
        "纯色三角质心插值",
        dist <= 24,
        format!("质心附近最小通道差={dist}（期望≤24），角上={outside:06X}"),
    );
    rep.check("纯色三角外部为背景", outside == 0, format!("角上={outside:06X}"));
    if frame == 0 {
        if let Some(path) = bmp_path {
            match save_bmp(path, &px, w, h) {
                Ok(()) => println!("[gpu-probe] 已写出 {path}"),
                Err(e) => eprintln!("[gpu-probe] 写图失败: {e}"),
            }
        }
    }

    // 2) 深度：远处黑三角先画，近处绿三角后画，近者覆盖。
    let mut px2 = vec![0u32; w * h];
    r.new_frame();
    r.begin(w as i32, h as i32, &px2, (0.0, 0.0, w as f32, h as f32));
    r.tri_flat3(
        clip(w32, h32, 0.0, 0.0, 0.2),
        clip(w32, h32, w32, 0.0, 0.2),
        clip(w32, h32, 0.0, h32, 0.2),
        0x0000_0000,
        0x0000_0000,
        0x0000_0000,
    );
    r.tri_flat3(
        clip(w32, h32, 60.0, 60.0, 0.8),
        clip(w32, h32, w32 - 60.0, 60.0, 0.8),
        clip(w32, h32, w32 * 0.5, h32 - 60.0, 0.8),
        0x0000_FF00,
        0x0000_FF00,
        0x0000_FF00,
    );
    r.end_frame(&mut px2);
    let d = pixel(&px2, w, w / 2, h / 2);
    rep.check("深度近者胜（远黑先画）", d == 0x0000_FF00, format!("中心={d:06X}"));

    // 2b) 反序：近绿先画、远黑后画，绿应保留（深度测试挡住远的）。
    let mut px2b = vec![0u32; w * h];
    r.new_frame();
    r.begin(w as i32, h as i32, &px2b, (0.0, 0.0, w as f32, h as f32));
    r.tri_flat3(
        clip(w32, h32, 60.0, 60.0, 0.8),
        clip(w32, h32, w32 - 60.0, 60.0, 0.8),
        clip(w32, h32, w32 * 0.5, h32 - 60.0, 0.8),
        0x0000_FF00,
        0x0000_FF00,
        0x0000_FF00,
    );
    r.tri_flat3(
        clip(w32, h32, 0.0, 0.0, 0.2),
        clip(w32, h32, w32, 0.0, 0.2),
        clip(w32, h32, 0.0, h32, 0.2),
        0x0000_0000,
        0x0000_0000,
        0x0000_0000,
    );
    r.end_frame(&mut px2b);
    let d2 = pixel(&px2b, w, w / 2, h / 2);
    rep.check("深度反序仍近者胜", d2 == 0x0000_FF00, format!("中心={d2:06X}"));

    // 3) 贴图：2×2 棋盘，左上应为白（验证采样与 v 方向）。
    let tex = Texture::new(2, 2, checker(2, 2)).expect("纹理");
    let mut px3 = vec![0u32; w * h];
    r.new_frame();
    r.begin(w as i32, h as i32, &px3, (0.0, 0.0, w as f32, h as f32));
    r.tri_uv(
        clip(w32, h32, 0.0, 0.0, 0.9),
        clip(w32, h32, w32, 0.0, 0.9),
        clip(w32, h32, 0.0, h32, 0.9),
        0.0, 0.0,
        1.0, 0.0,
        0.0, 1.0,
        &tex,
        0x00FF_FFFF,
    );
    r.end_frame(&mut px3);
    let tl = pixel(&px3, w, 4, 4);
    let (tr, tg, tb) = rgb(tl);
    rep.check(
        "贴图左上为白",
        tr > 240 && tg > 240 && tb > 240,
        format!("左上={tl:06X}"),
    );

    // 3b) CPU 底图保留：GPU 三角外的背景不被清掉。
    let mut px3b = vec![0x0010_1826u32; w * h];
    r.new_frame();
    r.begin(w as i32, h as i32, &px3b, (0.0, 0.0, w as f32, h as f32));
    r.tri_flat3(
        clip(w32, h32, w32 * 0.4, h32 * 0.4, 0.9),
        clip(w32, h32, w32 * 0.6, h32 * 0.4, 0.9),
        clip(w32, h32, w32 * 0.5, h32 * 0.6, 0.9),
        0x00FF_0000,
        0x00FF_0000,
        0x00FF_0000,
    );
    r.end_frame(&mut px3b);
    let corner = pixel(&px3b, w, 3, 3);
    let center = pixel(&px3b, w, w / 2, h / 2);
    rep.check("底图角上保留", corner == 0x0010_1826, format!("角上={corner:06X}"));
    rep.check("三角中心为红", center == 0x00FF_0000, format!("中心={center:06X}"));

    // 3c) 朝向：左上三角，验证 y 方向没有翻转。
    let mut px3c = vec![0u32; w * h];
    r.new_frame();
    r.begin(w as i32, h as i32, &px3c, (0.0, 0.0, w as f32, h as f32));
    r.tri_flat3(
        clip(w32, h32, 0.0, 0.0, 0.9),
        clip(w32, h32, w32 * 0.5, 0.0, 0.9),
        clip(w32, h32, 0.0, h32 * 0.5, 0.9),
        0x0000_00FF,
        0x0000_00FF,
        0x0000_00FF,
    );
    r.end_frame(&mut px3c);
    let tl = pixel(&px3c, w, w / 6, h / 6);
    let bl = pixel(&px3c, w, w / 6, h * 5 / 6);
    let br = pixel(&px3c, w, w * 5 / 6, h * 5 / 6);
    rep.check(
        "朝向左上蓝、其余背景",
        tl == 0x0000_00FF && bl == 0 && br == 0,
        format!("左上={tl:06X} 左下={bl:06X} 右下={br:06X}"),
    );

    // 3d) additive 真实 GL 像素：SRC_ALPHA,ONE 双三角累加，对比 CPU add_bl。
    additive_pixel_probe(r, w, h, rep);

    // 4) 性能：2 万三角 + 满屏覆盖 + 回读（仅打印，不计入通过/失败）。
    let mut px4 = vec![0u32; w * h];
    let n = 20000usize;
    let t0 = Instant::now();
    r.new_frame();
    r.begin(w as i32, h as i32, &px4, (0.0, 0.0, w as f32, h as f32));
    for i in 0..n {
        let fx = ((i * 37) % w) as f32;
        let fy = ((i * 91) % h) as f32;
        let inv = 0.3 + ((i % 50) as f32) * 0.01;
        let s = 12.0f32;
        r.tri_flat3(
            clip(w32, h32, fx, fy, inv),
            clip(w32, h32, fx + s, fy, inv),
            clip(w32, h32, fx, fy + s, inv),
            0x00FF_FF00,
            0x00FF_FF00,
            0x00FF_FF00,
        );
    }
    let stats = r.end_frame(&mut px4);
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "[gpu-probe] {tag} 性能: {n} 三角 {ms:.2}ms/帧（含回读）stats.tris={} gpu_us={}",
        stats.tris, stats.us
    );

    if let Some(e) = r.fatal_error() {
        rep.check("无帧内致命错误", false, e);
        return false;
    }
    true
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let out = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "target/gpu_raster.bmp".to_string());
    let w: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(800);
    let h: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(600);
    let pick_arg = args.get(4).map(|s| s.to_ascii_lowercase());
    let pick: Option<&str> = match pick_arg.as_deref() {
        Some("vk") | Some("gl") => pick_arg.as_deref(),
        _ => None, // auto：vk 优先、失败回 gl
    };
    let frames: u32 = args
        .get(5)
        .and_then(|s| s.parse().ok())
        .unwrap_or(3)
        .max(1);

    let mut r = match becf_gpu::create_raster_with(w as i32, h as i32, pick) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[gpu-probe] 建后端失败: {e}");
            std::process::exit(2);
        }
    };
    println!(
        "[gpu-probe] 后端 kind={} name={} 尺寸={w}x{h} 连续帧数={frames}",
        r.kind(),
        r.name()
    );

    let mut rep = Report { failures: 0 };
    let mut all_ok = true;
    for f in 0..frames {
        let save = if f == 0 { Some(out.as_str()) } else { None };
        if !run_frame(r.as_mut(), w, h, f, &mut rep, save) {
            all_ok = false;
        }
    }

    if all_ok && rep.failures == 0 {
        println!("[gpu-probe] 结论: 通过（{frames} 帧像素断言全部正确，无 device lost）");
        std::process::exit(0);
    } else {
        println!(
            "[gpu-probe] 结论: 失败（{} 项断言失败，或后端致命错误）",
            rep.failures
        );
        std::process::exit(1);
    }
}

fn checker(w: u32, h: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let white = (x + y) % 2 == 0;
            let c = if white { 255 } else { 20 } as u8;
            v.extend_from_slice(&[c, c, c, 255]);
        }
    }
    v
}

fn save_bmp(path: &str, px: &[u32], w: usize, h: usize) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let row = w * 4;
    let size = 54 + row * h;
    f.write_all(b"BM")?;
    f.write_all(&(size as u32).to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&54u32.to_le_bytes())?;
    f.write_all(&40u32.to_le_bytes())?;
    f.write_all(&(w as i32).to_le_bytes())?;
    f.write_all(&(h as i32).to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&32u16.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&((row * h) as u32).to_le_bytes())?;
    f.write_all(&2835u32.to_le_bytes())?;
    f.write_all(&2835u32.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    f.write_all(&0u32.to_le_bytes())?;
    let mut line = vec![0u8; row];
    for y in (0..h).rev() {
        for x in 0..w {
            let c = px[y * w + x];
            line[x * 4] = ((c >> 16) & 0xFF) as u8;
            line[x * 4 + 1] = ((c >> 8) & 0xFF) as u8;
            line[x * 4 + 2] = (c & 0xFF) as u8;
            line[x * 4 + 3] = 255;
        }
        f.write_all(&line)?;
    }
    f.flush()
}
