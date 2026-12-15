//! 离屏软件光栅预览（**非游戏运行时截图**）。
//!
//! 用途：在不接入游戏渲染循环（becf-engine 的 draw_world 目前仍是盒体）的前提下，
//! 直接从烘焙好的 `.bf` 解码 MFP1 几何 + Texture 段 + mat JSON 绑定，用
//! becf-core 的透视正确 UV 光栅器渲染成 PNG，证明：
//!   1. 模型段顶点/索引可解码、三角数 > 0；
//!   2. Texture 段像素可解码并按材质绑定采样（角色五官不是灰模）；
//!   3. 几何能被光栅化（深度/UV/着色）。
//!
//! 它**不能**证明"游戏内已显示该模型"——那需要把 mfp 几何接进 draw_world 并
//! 出运行时截图（当前未完成，见 docs/port/C-资产管线.md 缺口章节）。
//!
//! 用法：
//!   bfpreview <file.bf> <out.png> [--w 720] [--h 900] [--yaw 0.0]

use std::collections::HashMap;
use std::fs::File;
use std::io::BufWriter;

use becf_assets::{decode_models, decode_texture, BfVolume, CpuMesh, SegKind};
use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Mat4, Vec3};
use becf_core::texture::Texture as CoreTex;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: bfpreview <file.bf> <out.png> [--w W] [--h H] [--yaw RAD]");
        std::process::exit(2);
    }
    let bf_path = &args[0];
    let out_path = &args[1];
    let mut w = 720usize;
    let mut h = 900usize;
    let mut yaw = 0.0f32;
    let mut i = 2;
    while i + 1 < args.len() {
        match args[i].as_str() {
            "--w" => w = args[i + 1].parse().unwrap_or(w),
            "--h" => h = args[i + 1].parse().unwrap_or(h),
            "--yaw" => yaw = args[i + 1].parse().unwrap_or(yaw),
            _ => {}
        }
        i += 2;
    }

    let vol = BfVolume::open(bf_path).expect("打开 .bf 失败");

    // 1) 几何：每个 model 段一个/多个网格。
    let mut meshes: Vec<(String, CpuMesh)> = Vec::new();
    for seg in &vol.segments {
        if seg.kind != SegKind::Model {
            continue;
        }
        let bytes = vol.segment_bytes(seg_idx_of(&vol, seg.name.as_str())).unwrap_or_else(|e| {
            panic!("段 {} CRC/读取失败: {e}", seg.name)
        });
        for m in decode_models(bytes).expect("MFP1 解码失败") {
            meshes.push((seg.name.clone(), m));
        }
    }
    if meshes.is_empty() {
        eprintln!("错误：该 .bf 没有 model 段，无法渲染（禁止用盒体冒充）");
        std::process::exit(1);
    }

    // 2) 纹理：tex/<stem>/<ti>_<imageName> → CoreTex。
    let mut tex_by_base: HashMap<String, CoreTex> = HashMap::new();
    for seg in &vol.segments {
        if seg.kind != SegKind::Texture {
            continue;
        }
        let bytes = vol
            .segment_bytes(seg_idx_of(&vol, seg.name.as_str()))
            .unwrap();
        let (tw, th, _fmt, rgba) = decode_texture(bytes).expect("Texture 解码失败");
        let leaf = seg.name.rsplit('/').next().unwrap_or(&seg.name);
        let base = leaf.split_once('_').map(|(_, b)| b).unwrap_or(leaf).to_string();
        let tex = CoreTex::new(tw, th, rgba).expect("CoreTex 构造失败");
        tex_by_base.entry(base).or_insert(tex);
    }

    // 3) mat JSON：mesh 名 → baseColorTexture 图像名。
    let mut mesh_tex: HashMap<String, String> = HashMap::new();
    for seg in &vol.segments {
        if seg.kind != SegKind::Text || !seg.name.starts_with("mat/") {
            continue;
        }
        let bytes = vol.segment_bytes(seg_idx_of(&vol, seg.name.as_str())).unwrap();
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(bytes) {
            if let Some(arr) = v.get("mesh_bindings").and_then(|x| x.as_array()) {
                for b in arr {
                    if let (Some(mesh), Some(img)) = (
                        b.get("mesh").and_then(|x| x.as_str()),
                        b.get("base_color_texture").and_then(|x| x.as_str()),
                    ) {
                        mesh_tex.insert(mesh.to_string(), img.to_string());
                    }
                }
            }
        }
    }

    // 4) 全局 AABB（仅用位置）。
    let mut mn = [f32::INFINITY; 3];
    let mut mx = [f32::NEG_INFINITY; 3];
    let mut total_v = 0usize;
    let mut total_tri = 0usize;
    for (_, m) in &meshes {
        total_v += m.positions.len();
        total_tri += m.indices.len() / 3;
        for p in &m.positions {
            for k in 0..3 {
                mn[k] = mn[k].min(p[k]);
                mx[k] = mx[k].max(p[k]);
            }
        }
    }
    let cx = (mn[0] + mx[0]) * 0.5;
    let cz = (mn[2] + mx[2]) * 0.5;
    let height = (mx[1] - mn[1]).max(0.001);
    let radius = ((mx[0] - mn[0]).max(mx[2] - mn[2])) * 0.5;

    // 5) 相机 + 模型变换（居中 x/z，脚底 y=0，绕 Y 旋转）。
    let dist = height * 1.9 + radius;
    let target = Vec3::new(0.0, height * 0.5, 0.0);
    let eye = Vec3::new(0.0, height * 0.58, dist);
    let proj = Mat4::perspective(40.0_f32.to_radians(), w as f32 / h as f32, 0.05, 200.0);
    let view = Mat4::look_at(eye, target, Vec3::UP);
    let model = Mat4::translation(Vec3::new(-cx, -mn[1], -cz)).mul(&Mat4::rotation_y(yaw));
    let mvp = proj.mul(&view).mul(&model);

    let mut fb = Framebuffer::new(w, h);
    let bg = 0x2b2f3a_u32;
    fb.clear(bg);
    fb.clear_depth();

    // 地面（仅参考，非游戏场景）。
    let floor_r = radius.max(height) * 2.2;
    let fy = -0.01;
    let f0 = Vec3::new(-floor_r, fy, -floor_r);
    let f1 = Vec3::new(floor_r, fy, -floor_r);
    let f2 = Vec3::new(floor_r, fy, floor_r);
    let f3 = Vec3::new(-floor_r, fy, floor_r);
    fb.tri_world(&mvp, f0, f1, f2, 0x3a4050);
    fb.tri_world(&mvp, f0, f2, f3, 0x3a4050);

    let light = Vec3::new(-0.45, 0.85, 0.55).normalized();
    let white = CoreTex::new(1, 1, vec![255, 255, 255, 255]).unwrap();

    let mut textured_tris = 0usize;
    let mut flat_tris = 0usize;
    for (seg_name, m) in &meshes {
        let img = mesh_tex
            .get(&m.name)
            .or_else(|| mesh_tex.get(seg_name.trim_start_matches("model/")));
        let tex = img
            .and_then(|name| tex_by_base.get(name))
            .unwrap_or(&white);
        let has_tex = img.is_some_and(|n| tex_by_base.contains_key(n));
        if has_tex {
            textured_tris += m.indices.len() / 3;
        } else {
            flat_tris += m.indices.len() / 3;
        }

        for t in 0..m.indices.len() / 3 {
            let ia = m.indices[t * 3] as usize;
            let ib = m.indices[t * 3 + 1] as usize;
            let ic = m.indices[t * 3 + 2] as usize;
            let (a, b, c) = (m.positions[ia], m.positions[ib], m.positions[ic]);
            let n = Vec3::new(b[0] - a[0], b[1] - a[1], b[2] - a[2])
                .cross(Vec3::new(c[0] - a[0], c[1] - a[1], c[2] - a[2]));
            let nl = n.normalized();
            let diff = nl.dot(light).max(0.0);
            let shade = (0.32 + 0.68 * diff).clamp(0.0, 1.0);
            let tint = ((shade * 255.0) as u32) << 16
                | ((shade * 255.0) as u32) << 8
                | (shade * 255.0) as u32;

            let ua = m.uvs.get(ia).map(|u| u[0]).unwrap_or(0.0);
            let va = m.uvs.get(ia).map(|u| u[1]).unwrap_or(0.0);
            let ub = m.uvs.get(ib).map(|u| u[0]).unwrap_or(0.0);
            let vb = m.uvs.get(ib).map(|u| u[1]).unwrap_or(0.0);
            let uc = m.uvs.get(ic).map(|u| u[0]).unwrap_or(0.0);
            let vc = m.uvs.get(ic).map(|u| u[1]).unwrap_or(0.0);

            fb.tri_world_uv(
                &mvp,
                Vec3::new(a[0], a[1], a[2]),
                Vec3::new(b[0], b[1], b[2]),
                Vec3::new(c[0], c[1], c[2]),
                ua, va, ub, vb, uc, vc, tex, tint,
            );
        }
    }

    // 6) 统计非灰像素（饱和度），作为"贴图确实参与着色"的旁证。
    let mut colored = 0usize;
    let mut drawn = 0usize;
    for &p in &fb.pixels {
        let r = (p >> 16) & 255;
        let g = (p >> 8) & 255;
        let b = p & 255;
        if p != bg && p != 0x3a4050 {
            drawn += 1;
            if r.max(g).max(b) - r.min(g).min(b) > 18 {
                colored += 1;
            }
        }
    }

    // 7) 写 PNG（0xRRGGBB → RGB8）。
    let file = File::create(out_path).expect("无法创建输出 PNG");
    let mut enc = png::Encoder::new(BufWriter::new(file), w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().expect("PNG 头失败");
    let mut rgb = Vec::with_capacity(w * h * 3);
    for p in &fb.pixels {
        rgb.push((*p >> 16) as u8);
        rgb.push((*p >> 8) as u8);
        rgb.push(*p as u8);
    }
    writer.write_image_data(&rgb).expect("PNG 写失败");

    println!("bfpreview: {bf_path}");
    println!("  meshes={} vertices={total_v} triangles={total_tri}", meshes.len());
    println!("  textured_tris={textured_tris} flat_tris={flat_tris}");
    println!("  drawn_pixels={drawn} colored_pixels={colored} ({:.1}% of drawn)",
        if drawn > 0 { 100.0 * colored as f32 / drawn as f32 } else { 0.0 });
    println!("  yaw={yaw} -> {out_path}");
}

fn seg_idx_of(vol: &BfVolume, name: &str) -> usize {
    vol.segments
        .iter()
        .position(|s| s.name == name)
        .unwrap_or_else(|| panic!("段不存在: {name}"))
}
