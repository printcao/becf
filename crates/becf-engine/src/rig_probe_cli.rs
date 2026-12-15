//! 无头骨骼/动画验收探针（`--rig-probe`）。
//!
//! 用途：不打开编辑器/渲染器，直接读 `.bf` 内的 SKN1/ANM1/MFP1 段，用共享内核
//! [`becf_assets::skin`] 计算指定 clip 在若干时刻的变形顶点位移与包围盒，打印
//! 可核查的 `[skin] ...` 行并落 JSON（可选 SVG 对照帧）。
//!
//! 这是**资产验收/回归工具**，不是运行时播放：不依赖 editor_render、scene_runtime，
//! 也不硬编码任何项目资产名/关节数/clip 名（全部从文件解码得到）。
//!
//! 命令：
//! ```text
//! rig-probe [--rig-probe] <file.bf> <clip|--list> [t...] [--out DIR]
//! ```
//! 不带时间时默认 `0.0 0.6 1.2`。

use std::path::{Path, PathBuf};

use becf_assets::skin::{deform_positions, pose_skin_matrices};
use becf_assets::{decode_clips, decode_models, decode_rig, BfVolume, SegKind, SkinWeight};

/// 位移小于该阈值（米）视为未移动，避免量化噪声（MFP1 顶点为 u16 量化）。
const MOVE_EPS: f32 = 1e-4;

#[derive(Clone, Debug)]
pub struct MeshStat {
    pub name: String,
    pub vertices: usize,
    pub moved: usize,
    pub max_disp: f32,
    pub mean_disp: f32,
    pub bbox_before: ([f32; 3], [f32; 3]),
    pub bbox_after: ([f32; 3], [f32; 3]),
}

#[derive(Clone, Debug)]
pub struct FrameStat {
    pub clip: String,
    pub t: f32,
    pub vertices: usize,
    pub moved: usize,
    pub max_disp: f32,
    pub mean_disp: f32,
    pub bbox_before: ([f32; 3], [f32; 3]),
    pub bbox_after: ([f32; 3], [f32; 3]),
    pub meshes: Vec<MeshStat>,
}

#[derive(Clone, Debug)]
pub struct ProbeReport {
    pub bf: String,
    pub joints: usize,
    pub clips: Vec<(String, f32, usize)>,
    pub frames: Vec<FrameStat>,
    pub out_dir: PathBuf,
}

/// 解析命令行并执行；返回进程退出码（0 成功，2 参数/IO/解码错误）。
pub fn run_args(args: &[String]) -> i32 {
    let mut positional: Vec<String> = Vec::new();
    let mut out_dir: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--rig-probe" {
            i += 1;
            continue;
        }
        if a == "--out" {
            i += 1;
            out_dir = args.get(i).cloned();
            i += 1;
            continue;
        }
        if let Some(v) = a.strip_prefix("--out=") {
            out_dir = Some(v.to_string());
            i += 1;
            continue;
        }
        positional.push(a.clone());
        i += 1;
    }

    if positional.is_empty() {
        eprintln!("用法: rig-probe [--rig-probe] <file.bf> <clip|--list> [t...] [--out DIR]");
        return 2;
    }
    let bf = PathBuf::from(&positional[0]);
    let clip_arg = positional.get(1).map(String::as_str).unwrap_or("--list");
    let times: Vec<f32> = if positional.len() > 2 {
        positional[2..]
            .iter()
            .filter_map(|s| s.parse::<f32>().ok())
            .collect()
    } else {
        vec![0.0, 0.6, 1.2]
    };

    match probe_file(&bf, clip_arg, &times, out_dir.as_deref()) {
        Ok(report) => {
            print_report(&report);
            0
        }
        Err(e) => {
            eprintln!("[skin] ERROR: {e}");
            2
        }
    }
}

/// 若进程参数含 `--rig-probe`，在创建窗口前接管；返回退出码。
pub fn handle_cli_if_present() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--rig-probe") {
        Some(run_args(&args))
    } else {
        None
    }
}

/// 读取 bf 并对指定 clip/时刻做变形统计。`clip="--list"` 仅枚举剪辑。
pub fn probe_file(
    bf: &Path,
    clip: &str,
    times: &[f32],
    out_dir: Option<&str>,
) -> Result<ProbeReport, String> {
    if !bf.is_file() {
        return Err(format!("找不到资产文件：{}", bf.display()));
    }
    let path_str = bf
        .to_str()
        .ok_or_else(|| format!("路径不是合法 UTF-8：{}", bf.display()))?;
    let vol = BfVolume::open(path_str).map_err(|e| format!("打开 bf 失败：{e}"))?;

    let mut rig = None;
    let mut clips: Vec<becf_assets::AnimClip> = Vec::new();
    // (name, positions, skins)；仅 skins 非空且长度匹配的网格参与蒙皮统计。
    let mut meshes: Vec<(String, Vec<[f32; 3]>, Vec<SkinWeight>)> = Vec::new();

    for (idx, seg) in vol.segments.iter().enumerate() {
        let Ok(bytes) = vol.segment_bytes(idx) else { continue };
        let name = seg.name.as_str();
        let is_skin = name.starts_with("skin/") || bytes.starts_with(b"SKN1");
        let is_anim = name.starts_with("anim/") || bytes.starts_with(b"ANM1");
        let is_model = seg.kind == SegKind::Model || bytes.starts_with(b"MFP1");

        if is_skin {
            if let Ok(r) = decode_rig(&bytes) {
                rig = Some(r);
            }
        }
        if is_anim {
            if let Ok(mut c) = decode_clips(&bytes) {
                clips.append(&mut c);
            }
        }
        if is_model {
            if let Ok(ms) = decode_models(&bytes) {
                for m in ms {
                    meshes.push((m.name, m.positions, m.skins));
                }
            }
        }
    }

    let joints = rig.as_ref().map(|r| r.joints.len()).unwrap_or(0);
    let clip_infos: Vec<(String, f32, usize)> = clips
        .iter()
        .map(|c| (c.name.clone(), c.duration, c.channels.len()))
        .collect();

    // 枚举模式：不要求 rig/clip 存在。
    if clip == "--list" {
        println!("[skin] file={}", bf.display());
        println!("[skin] joints={joints} clips={}", clip_infos.len());
        for (n, d, ch) in &clip_infos {
            println!("[skin]   clip={n} duration={d:.3}s channels={ch}");
        }
        let dir = resolve_out_dir(bf, out_dir);
        let report = ProbeReport {
            bf: bf.display().to_string(),
            joints,
            clips: clip_infos,
            frames: Vec::new(),
            out_dir: dir,
        };
        write_json(&report)?;
        return Ok(report);
    }

    let rig = rig.ok_or_else(|| {
        format!("bf 中未找到 SKN1 骨骼段（skin/*）；无法蒙皮。clips={}", clip_infos.len())
    })?;
    let clip_obj = clips
        .iter()
        .find(|c| c.name == clip)
        .ok_or_else(|| {
            let names = clip_infos
                .iter()
                .map(|(n, d, _)| format!("{n}({d:.3}s)"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("未找到 clip `{clip}`；可用：{names}")
        })?;

    let mut frames = Vec::new();
    for &t in times {
        let mats = pose_skin_matrices(&rig, Some(clip_obj), t);
        let mut frame = FrameStat {
            clip: clip.to_string(),
            t,
            vertices: 0,
            moved: 0,
            max_disp: 0.0,
            mean_disp: 0.0,
            bbox_before: ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]),
            bbox_after: ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]),
            meshes: Vec::new(),
        };
        let mut sum_disp = 0.0f64;

        for (mname, positions, skins) in &meshes {
            if skins.is_empty() || skins.len() != positions.len() {
                continue;
            }
            let deformed = deform_positions(positions, skins, &mats);
            let (bmin, bmax) = bbox(positions);
            let (amin, amax) = bbox(&deformed);

            let mut moved = 0usize;
            let mut max_d = 0.0f32;
            let mut sum = 0.0f64;
            for (a, b) in positions.iter().zip(deformed.iter()) {
                let d = ((a[0] - b[0]).powi(2)
                    + (a[1] - b[1]).powi(2)
                    + (a[2] - b[2]).powi(2))
                .sqrt();
                sum += d as f64;
                if d > max_d {
                    max_d = d;
                }
                if d > MOVE_EPS {
                    moved += 1;
                }
            }
            let n = positions.len();
            let mean = if n > 0 { sum / n as f64 } else { 0.0 };

            frame.vertices += n;
            frame.moved += moved;
            frame.max_disp = frame.max_disp.max(max_d);
            sum_disp += sum;
            merge_bbox(&mut frame.bbox_before, bmin, bmax);
            merge_bbox(&mut frame.bbox_after, amin, amax);
            frame.meshes.push(MeshStat {
                name: mname.clone(),
                vertices: n,
                moved,
                max_disp: max_d,
                mean_disp: mean as f32,
                bbox_before: (bmin, bmax),
                bbox_after: (amin, amax),
            });
        }

        if frame.vertices > 0 {
            frame.mean_disp = (sum_disp / frame.vertices as f64) as f32;
        }
        frames.push(frame);
    }

    let dir = resolve_out_dir(bf, out_dir);
    let report = ProbeReport {
        bf: bf.display().to_string(),
        joints,
        clips: clip_infos,
        frames,
        out_dir: dir.clone(),
    };
    write_json(&report)?;

    // 首个时刻出一张 XY 正视图对照 SVG（可行时；失败不影响主流程）。
    if let Some(first) = report.frames.first() {
        if let Some((mname, positions, skins)) = meshes.iter().find(|(_, _, s)| !s.is_empty()) {
            let mats = pose_skin_matrices(&rig, Some(clip_obj), first.t);
            let deformed = deform_positions(positions, skins, &mats);
            let _ = write_compare_svg(
                &dir.join(format!("compare_{}_{:.3}.svg", sanitize(clip), first.t)),
                mname,
                positions,
                &deformed,
            );
        }
    }

    Ok(report)
}

fn resolve_out_dir(bf: &Path, override_dir: Option<&str>) -> PathBuf {
    match override_dir {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => bf
            .parent()
            .map(|p| p.join("rig_probe_out"))
            .unwrap_or_else(|| PathBuf::from("rig_probe_out")),
    }
}

fn bbox(pos: &[[f32; 3]]) -> ([f32; 3], [f32; 3]) {
    let mut mn = [f32::INFINITY; 3];
    let mut mx = [f32::NEG_INFINITY; 3];
    for p in pos {
        for k in 0..3 {
            mn[k] = mn[k].min(p[k]);
            mx[k] = mx[k].max(p[k]);
        }
    }
    (mn, mx)
}

fn merge_bbox(
    acc: &mut ([f32; 3], [f32; 3]),
    mn: [f32; 3],
    mx: [f32; 3],
) {
    for k in 0..3 {
        acc.0[k] = acc.0[k].min(mn[k]);
        acc.1[k] = acc.1[k].max(mx[k]);
    }
}

fn print_report(r: &ProbeReport) {
    println!("[skin] file={}", r.bf);
    if r.frames.is_empty() {
        // --list 枚举模式：打印全部剪辑。
        let clip_list = r
            .clips
            .iter()
            .map(|(n, d, c)| format!("{n}({d:.3}s,{c}ch)"))
            .collect::<Vec<_>>()
            .join(",");
        println!("[skin] joints={} clips={}", r.joints, clip_list);
    } else {
        println!(
            "[skin] joints={} clip_count={} (selected: {})",
            r.joints,
            r.clips.len(),
            r.frames.first().map(|f| f.clip.as_str()).unwrap_or("?")
        );
    }
    for f in &r.frames {
        println!(
            "[skin] joints={} clip={} t={:.3} vertices={} moved={} max={:.6} mean={:.6} \
             bbox_min=[{:.4},{:.4},{:.4}] bbox_max=[{:.4},{:.4},{:.4}]",
            r.joints,
            f.clip,
            f.t,
            f.vertices,
            f.moved,
            f.max_disp,
            f.mean_disp,
            f.bbox_after.0[0],
            f.bbox_after.0[1],
            f.bbox_after.0[2],
            f.bbox_after.1[0],
            f.bbox_after.1[1],
            f.bbox_after.1[2],
        );
        for m in &f.meshes {
            println!(
                "[skin]   mesh={} vtx={} moved={} max={:.6} mean={:.6} \
                 before=[{:.3},{:.3},{:.3}]-[{:.3},{:.3},{:.3}] \
                 after=[{:.3},{:.3},{:.3}]-[{:.3},{:.3},{:.3}]",
                m.name,
                m.vertices,
                m.moved,
                m.max_disp,
                m.mean_disp,
                m.bbox_before.0[0],
                m.bbox_before.0[1],
                m.bbox_before.0[2],
                m.bbox_before.1[0],
                m.bbox_before.1[1],
                m.bbox_before.1[2],
                m.bbox_after.0[0],
                m.bbox_after.0[1],
                m.bbox_after.0[2],
                m.bbox_after.1[0],
                m.bbox_after.1[1],
                m.bbox_after.1[2],
            );
        }
    }
    let json_name = if let Some(first) = r.frames.first() {
        format!("rig_probe_{}.json", sanitize(&first.clip))
    } else {
        "rig_probe_report.json".to_string()
    };
    println!("[skin] json={}", r.out_dir.join(json_name).display());
}

fn write_json(r: &ProbeReport) -> Result<(), String> {
    std::fs::create_dir_all(&r.out_dir).map_err(|e| format!("创建输出目录失败：{e}"))?;
    let mut s = String::new();
    s.push_str("{\n");
    s.push_str(&format!("  \"bf\": {},\n", json_str(&r.bf)));
    s.push_str(&format!("  \"joints\": {},\n", r.joints));
    s.push_str("  \"clips\": [\n");
    for (i, (n, d, c)) in r.clips.iter().enumerate() {
        let comma = if i + 1 == r.clips.len() { "" } else { "," };
        s.push_str(&format!(
            "    {{\"name\": {}, \"duration\": {:.6}, \"channels\": {}}}{comma}\n",
            json_str(n),
            d,
            c
        ));
    }
    s.push_str("  ],\n");
    s.push_str("  \"frames\": [\n");
    for (fi, f) in r.frames.iter().enumerate() {
        let fcomma = if fi + 1 == r.frames.len() { "" } else { "," };
        s.push_str("    {\n");
        s.push_str(&format!(
            "      \"clip\": {}, \"t\": {:.6},\n",
            json_str(&f.clip),
            f.t
        ));
        s.push_str(&format!(
            "      \"vertices\": {}, \"moved\": {}, \"max_disp\": {:.8}, \"mean_disp\": {:.8},\n",
            f.vertices, f.moved, f.max_disp, f.mean_disp
        ));
        s.push_str(&format!(
            "      \"bbox_before\": {{\"min\": {:.6?}, \"max\": {:.6?}}},\n",
            f.bbox_before.0, f.bbox_before.1
        ));
        s.push_str(&format!(
            "      \"bbox_after\": {{\"min\": {:.6?}, \"max\": {:.6?}}},\n",
            f.bbox_after.0, f.bbox_after.1
        ));
        s.push_str("      \"meshes\": [\n");
        for (mi, m) in f.meshes.iter().enumerate() {
            let mcomma = if mi + 1 == f.meshes.len() { "" } else { "," };
            s.push_str(&format!(
                "        {{\"name\": {}, \"vertices\": {}, \"moved\": {}, \"max_disp\": {:.8}, \"mean_disp\": {:.8}, \
                 \"bbox_before\": {{\"min\": {:.6?}, \"max\": {:.6?}}}, \
                 \"bbox_after\": {{\"min\": {:.6?}, \"max\": {:.6?}}}}}{mcomma}\n",
                json_str(&m.name),
                m.vertices,
                m.moved,
                m.max_disp,
                m.mean_disp,
                m.bbox_before.0,
                m.bbox_before.1,
                m.bbox_after.0,
                m.bbox_after.1,
            ));
        }
        s.push_str("      ]\n");
        s.push_str(&format!("    }}{fcomma}\n"));
    }
    s.push_str("  ]\n");
    s.push_str("}\n");

    let file_name = if let Some(first) = r.frames.first() {
        format!("rig_probe_{}.json", sanitize(&first.clip))
    } else {
        "rig_probe_report.json".to_string()
    };
    let path = r.out_dir.join(file_name);
    std::fs::write(&path, s).map_err(|e| format!("写 JSON 失败：{}: {e}", path.display()))?;
    Ok(())
}

/// 最佳努力的 XY 正视图对照 SVG（灰=绑定，红=变形）。采样上限避免文件过大。
fn write_compare_svg(
    path: &Path,
    mesh_name: &str,
    before: &[[f32; 3]],
    after: &[[f32; 3]],
) -> Result<(), String> {
    let (bmin, bmax) = bbox(before);
    let (amin, amax) = bbox(after);
    let mut mn = [f32::INFINITY; 3];
    let mut mx = [f32::NEG_INFINITY; 3];
    for k in 0..3 {
        mn[k] = bmin[k].min(amin[k]);
        mx[k] = bmax[k].max(amax[k]);
    }
    let w = 900.0f32;
    let h = 700.0f32;
    let pad = 40.0;
    let sx = (w - 2.0 * pad) / (mx[0] - mn[0]).max(1e-4);
    let sy = (h - 2.0 * pad) / (mx[1] - mn[1]).max(1e-4);
    let scale = sx.min(sy);
    let project = |p: [f32; 3]| -> (f32, f32) {
        let x = pad + (p[0] - mn[0]) * scale;
        // Y 向上 → SVG 向下，翻转。
        let y = h - pad - (p[1] - mn[1]) * scale;
        (x, y)
    };

    let cap = 4000usize;
    let stride = (before.len() / cap).max(1);
    let mut svg = String::new();
    svg.push_str(&format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='{h}' viewBox='0 0 {w} {h}'>\n"
    ));
    svg.push_str("<rect width='100%' height='100%' fill='white'/>\n");
    svg.push_str(&format!(
        "<text x='10' y='20' font-family='monospace' font-size='14'>{}</text>\n",
        json_str(mesh_name)
    ));
    svg.push_str("<g fill='#9aa0a6'>\n");
    for p in before.iter().step_by(stride) {
        let (x, y) = project(*p);
        svg.push_str(&format!("<circle cx='{x:.2}' cy='{y:.2}' r='1.1'/>\n"));
    }
    svg.push_str("</g>\n<g fill='#d93025'>\n");
    for p in after.iter().step_by(stride) {
        let (x, y) = project(*p);
        svg.push_str(&format!("<circle cx='{x:.2}' cy='{y:.2}' r='1.1'/>\n"));
    }
    svg.push_str("</g>\n");
    svg.push_str(
        "<text x='10' y='690' font-family='monospace' font-size='12' fill='#5f6368'>灰=绑定/T-pose 红=变形后（XY 正视，采样）</text>\n",
    );
    svg.push_str("</svg>\n");

    std::fs::write(path, svg).map_err(|e| format!("写 SVG 失败：{}: {e}", path.display()))
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
