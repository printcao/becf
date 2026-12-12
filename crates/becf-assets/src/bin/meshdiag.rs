//! 临时诊断：打印 .bf 卷里每个网格的顶点包围盒与「按三角面积加权」的平均法线，
//! 用来判断模型各部件朝向（正面/背面）、以及蒙皮权重是否挂在预期骨骼上。
//!
//! 用法：meshdiag <卷.bf> [关节名过滤关键字]

use becf_assets::runtime_model::load_runtime_volume;
use std::path::PathBuf;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("用法：meshdiag <卷.bf> [关节关键字]");
        std::process::exit(2);
    };
    let filter = args.next();
    let vol_path = PathBuf::from(&path);
    let vol = match load_runtime_volume("diag", &vol_path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("装载失败：{e}");
            std::process::exit(1);
        }
    };
    println!(
        "卷 {} 网格={} 顶点={} 三角={} 贴图={} 骨架={}",
        vol.volume,
        vol.meshes.len(),
        vol.vertex_count,
        vol.triangle_count,
        vol.texture_count,
        vol.rig.as_ref().map(|r| r.joints.len()).unwrap_or(0)
    );

    for m in &vol.meshes {
        let n = m.positions.len();
        let mut lo = [f32::MAX; 3];
        let mut hi = [f32::MIN; 3];
        for p in &m.positions {
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        // 面积加权法线
        let mut acc = [0.0f64; 3];
        let mut area = 0.0f64;
        for t in 0..m.indices.len() / 3 {
            let ia = m.indices[t * 3] as usize;
            let ib = m.indices[t * 3 + 1] as usize;
            let ic = m.indices[t * 3 + 2] as usize;
            if ia >= n || ib >= n || ic >= n {
                continue;
            }
            let a = m.positions[ia];
            let b = m.positions[ib];
            let c = m.positions[ic];
            let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let cr = [
                (e1[1] * e2[2] - e1[2] * e2[1]) as f64,
                (e1[2] * e2[0] - e1[0] * e2[2]) as f64,
                (e1[0] * e2[1] - e1[1] * e2[0]) as f64,
            ];
            let ar = (cr[0] * cr[0] + cr[1] * cr[1] + cr[2] * cr[2]).sqrt() * 0.5;
            for k in 0..3 {
                acc[k] += cr[k] * 0.5;
            }
            area += ar;
        }
        let len = (acc[0] * acc[0] + acc[1] * acc[1] + acc[2] * acc[2]).sqrt().max(1e-9);
        println!(
            "\n[{}/{}] 顶点={} 三角={} 材质={:?} 贴图={:?}",
            m.segment,
            m.name,
            n,
            m.indices.len() / 3,
            m.kind,
            m.texture_name
        );
        println!(
            "  AABB x[{:.3},{:.3}] y[{:.3},{:.3}] z[{:.3},{:.3}]  面积={:.4}",
            lo[0], hi[0], lo[1], hi[1], lo[2], hi[2], area
        );
        println!(
            "  平均法线（未归一）=({:.3},{:.3},{:.3}) |n|={:.1}",
            acc[0], acc[1], acc[2], len
        );
    }

    if let Some(rig) = vol.rig.as_ref() {
        println!("\n骨架 关节={}", rig.joints.len());
        let want = filter.unwrap_or_default();
        for (i, j) in rig.joints.iter().enumerate() {
            if want.is_empty() || j.name.contains(&want) {
                println!(
                    "  #{i} {} parent={} t=({:.3},{:.3},{:.3})",
                    j.name, j.parent, j.translation[0], j.translation[1], j.translation[2]
                );
            }
        }
    }
    if !vol.clips.is_empty() {
        println!("\n剪辑:");
        for (name, c) in &vol.clips {
            println!("  {name} 时长={:.3}s 通道={}", c.duration, c.channels.len());
        }
    }

    println!("\n贴图 alpha 分布（判断 BLEND/MASK 材质是否丢了透明）：");
    for (name, t) in &vol.textures {
        let mut a0 = 0usize;
        let mut a255 = 0usize;
        let mut am = 0usize;
        for px in t.rgba.chunks_exact(4) {
            match px[3] {
                0 => a0 += 1,
                255 => a255 += 1,
                _ => am += 1,
            }
        }
        let total = t.width as usize * t.height as usize;
        println!(
            "  {name} {}x{}  全透明={} 不透明={} 半透明={}（共{}）",
            t.width, t.height, a0, a255, am, total
        );
    }
}
