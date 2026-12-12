//! 把角色骨架（SKN1）与共享动画库剪辑（ANM1）追加进已有 `.bf` 卷。
//!
//! 用法：
//!   bakerig <char.glb> <anim.glb> <in.bf> <out.bf> <clip1,clip2,...|all>
//!
//! 例：
//!   bakerig char_akari.glb anim_ual.glb char_akari.bf char_akari_rig.bf Idle_Loop,Walk_Loop
//!
//! 不重编码既有模型/贴图段：逐段原样复制（CRC 由写入器重算），仅新增
//! `skin/<stem>` 与 `anim/<stem>/<clip>`（BF Anim=3 段）。

use std::collections::HashMap;
use std::path::Path;

use becf_assets::bf::{BfVolume, BfWriter, SegKind};
use becf_assets::rig::{encode_clips, encode_rig};
use becf_assets::{parse_glb_clips_mapped, parse_glb_rig};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 6 {
        eprintln!("用法: bakerig <char.glb> <anim.glb> <in.bf> <out.bf> <clip1,clip2,...|all>");
        std::process::exit(2);
    }
    let char_path = &args[1];
    let anim_path = &args[2];
    let in_bf = &args[3];
    let out_bf = &args[4];
    let clip_arg = &args[5];

    let char_bytes = std::fs::read(char_path).expect("读取 char.glb 失败");
    let anim_bytes = std::fs::read(anim_path).expect("读取 anim.glb 失败");

    let rig = parse_glb_rig(&char_bytes).expect("解析角色骨架失败");
    if rig.joints.is_empty() {
        eprintln!("错误：{char_path} 没有 skin/joints，无法烘焙骨架");
        std::process::exit(1);
    }
    let mut name_to_joint = HashMap::new();
    for (i, j) in rig.joints.iter().enumerate() {
        name_to_joint.insert(j.name.clone(), i as u32);
    }

    let only: Option<Vec<String>> = if clip_arg == "all" {
        None
    } else {
        Some(
            clip_arg
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        )
    };
    let clips = parse_glb_clips_mapped(&anim_bytes, &name_to_joint, only.as_deref())
        .expect("解析/重映射动画剪辑失败");
    if clips.is_empty() {
        eprintln!("错误：没有匹配到任何剪辑（clip_arg={clip_arg}）");
        std::process::exit(1);
    }

    // 打开既有卷并逐段复制。
    let vol = BfVolume::open(in_bf).expect("打开输入 BF 失败");
    let mut w = BfWriter::new();
    let mut copied = 0usize;
    for (i, meta) in vol.segments.iter().enumerate() {
        let bytes = vol
            .segment_bytes(i)
            .unwrap_or_else(|e| panic!("读取段 {} 失败: {e}", meta.name));
        w.add_segment(meta.kind, meta.name.clone(), bytes.to_vec());
        copied += 1;
    }

    let stem = Path::new(char_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("char")
        .to_string();

    let skin_name = format!("skin/{stem}");
    w.add_segment(SegKind::Anim, skin_name.clone(), encode_rig(&rig));

    let mut total_channels = 0usize;
    for c in &clips {
        total_channels += c.channels.len();
        let name = format!("anim/{stem}/{}", c.name);
        w.add_segment(SegKind::Anim, name, encode_clips(std::slice::from_ref(c)));
    }

    w.finish(out_bf).expect("写出 BF 失败");

    let out_len = std::fs::metadata(out_bf).map(|m| m.len()).unwrap_or(0);
    println!(
        "bakerig OK: joints={} clips={} channels={} copied_segments={} -> {out_bf} ({out_len} B)",
        rig.joints.len(),
        clips.len(),
        total_channels,
        copied
    );
    for c in &clips {
        println!(
            "  clip `{}` duration={:.3}s channels={}",
            c.name,
            c.duration,
            c.channels.len()
        );
    }
}
