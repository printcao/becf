//! bfpack：`.bf` 烘焙 / 信息查看工具。
//!
//! 子命令：
//! - `bake --scene <name> --manifest <json> --out <file.bf>`
//! - `info <file.bf>`
//!
//! 烘焙规则见 `docs/port/00-资产与产物架构.md` 第 3 节：只烘清单引用的模型/纹理；
//! 单卷目标 ≤30MB，超过按 `_a/_b` 拆分；纹理解码失败回退占位色并告警。

use becf_assets::bf::{BfVolume, SegKind, BfWriter};
use becf_assets::manifest::Manifest;
use becf_assets::model::{decode_models, decode_texture, encode_models, encode_texture};
use becf_assets::segment_index::SegmentIndex;
use becf_assets::{
    load_glb_full, load_model_file, load_texture_file, materials_json, GlbImport,
};
use std::path::{Path, PathBuf};
use std::time::Instant;

const TARGET_VOLUME_BYTES: u64 = 30 * 1024 * 1024;

#[derive(Debug)]
struct CliError(String);

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("bfpack: {e}");
            std::process::exit(1);
        }
    };
    std::process::exit(code);
}

fn run(args: &[String]) -> Result<(), CliError> {
    let (cmd, rest) = args
        .split_first()
        .ok_or_else(|| CliError("缺少子命令（bake / info）".into()))?;
    match cmd.as_str() {
        "bake" => cmd_bake(rest),
        "bake-dir" => cmd_bake_dir(rest),
        "bake-audio" => cmd_bake_audio(rest),
        "bundle-audio" => cmd_bundle_audio(rest),
        "inspect-audio" => cmd_inspect_audio(rest),
        "reencode" => cmd_reencode(rest),
        "index-dir" => cmd_index_dir(rest),
        "volume-index" => cmd_volume_index(rest),
        "scene-audit" => cmd_scene_audit(rest),
        "info" => cmd_info(rest),
        "-h" | "--help" | "help" => {
            print_help();
            Ok(())
        }
        other => Err(CliError(format!(
            "未知子命令 {other}（bake/bake-dir/bake-audio/bundle-audio/inspect-audio/reencode/index-dir/scene-audit/info）"
        ))),
    }
}

fn print_help() {
    println!(
        "bfasset（原 bfpack）— becf .bf 烘焙工具\n\
         \n\
         USAGE:\n  \
         bfasset bake --manifest <scene.json> [--scene <name>] --out <file.bf>\n  \
         bfasset bake-dir --dir <assets 根> [--out-dir <dir>] [--report <csv>] [--skip-existing] [--merge-index]\n  \
         bfasset bake-audio --dir <audio 根> [--out-dir <dir>] [--report <csv>] [--skip-existing]\n  \
         bfasset bundle-audio --project <项目根> --files <list.json> --out <dir>\\assets\n  \
         bfasset inspect-audio <assets 文件>\n  \
         bfasset reencode --dir <旧 .bf 目录> --out-dir <新目录> [--report <csv>] [--skip-existing]\n  \
         bfasset info <file.bf>\n"
    );
}

fn parse_kv(args: &[String]) -> Result<std::collections::HashMap<String, String>, CliError> {
    let mut map = std::collections::HashMap::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(key) = a.strip_prefix("--") {
            // 布尔开关（--skip-existing / --merge-index）不带值：下一个参数以 `--` 开头或没有下一个，
            // 都按"存在即真"处理。此前这里强制要求值，导致 `--skip-existing` 直接报错。
            match args.get(i + 1) {
                Some(v) if !v.starts_with("--") => {
                    map.insert(key.to_string(), v.clone());
                    i += 2;
                }
                _ => {
                    map.insert(key.to_string(), String::new());
                    i += 1;
                }
            }
        } else {
            return Err(CliError(format!("无法识别的参数 {a}")));
        }
    }
    Ok(map)
}

fn cmd_bake(args: &[String]) -> Result<(), CliError> {
    let kv = parse_kv(args)?;
    let manifest_path = kv
        .get("manifest")
        .ok_or_else(|| CliError("bake 需要 --manifest <json>".into()))?;
    let out = kv
        .get("out")
        .ok_or_else(|| CliError("bake 需要 --out <file.bf>".into()))?;
    let scene_override = kv.get("scene").cloned();

    let manifest = Manifest::load(Path::new(manifest_path))
        .map_err(|e| CliError(e.to_string()))?;
    let scene_name = scene_override
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if !manifest.scene.is_empty() {
                manifest.scene.clone()
            } else {
                manifest.name.clone()
            }
        });

    println!("== bfpack bake ==");
    println!("scene: {scene_name}");
    println!("manifest: {manifest_path}");
    println!("out: {out}");

    // 收集段（kind, name, bytes）。
    let mut segments: Vec<(SegKind, String, Vec<u8>)> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    // Meta 段：依赖 + 场景信息。
    let mut meta = String::new();
    meta.push_str(&format!("scene={scene_name}\n"));
    for dep in &manifest.depends {
        meta.push_str(&format!("dep={dep}\n"));
    }
    meta.push_str(&format!("models={}\n", manifest.models.len()));
    meta.push_str(&format!("textures={}\n", manifest.textures.len()));
    segments.push((SegKind::Meta, "meta".to_string(), meta.into_bytes()));

    // 模型。
    for m in &manifest.models {
        let t0 = Instant::now();
        let bytes = std::fs::read(&m.path).map_err(|e| {
            CliError(format!("读模型 {} 失败: {e}", m.path))
        })?;
        let meshes = load_model_file(&m.path, &bytes).map_err(|e| {
            CliError(format!("解析模型 {} 失败: {e}", m.path))
        })?;
        let payload = encode_models(&meshes);
        let tris: usize = meshes.iter().map(|x| x.triangle_count()).sum();
        let verts: usize = meshes.iter().map(|x| x.positions.len()).sum();
        println!(
            "  model {:<28} meshes={:<3} verts={:<7} tris={:<7} {:>8}B  {:.1}ms",
            m.name,
            meshes.len(),
            verts,
            tris,
            payload.len(),
            t0.elapsed().as_secs_f64() * 1000.0
        );
        segments.push((
            SegKind::Model,
            format!("model/{}", m.name),
            payload,
        ));
    }

    // 纹理。
    for t in &manifest.textures {
        let bytes = std::fs::read(&t.path)
            .map_err(|e| CliError(format!("读纹理 {} 失败: {e}", t.path)))?;
        let tex = match load_texture_file(&t.path, &bytes) {
            Ok(tex) => tex,
            Err(e) => {
                let msg = format!("纹理 {} 解码失败（{e}），回退占位色", t.name);
                eprintln!("  WARN: {msg}");
                warnings.push(msg);
                becf_assets::Texture::placeholder(&t.name)
            }
        };
        let payload = encode_texture(tex.width, tex.height, &tex.rgba);
        println!(
            "  tex   {:<28} {}x{} {:>8}B",
            t.name, tex.width, tex.height, payload.len()
        );
        segments.push((
            SegKind::Texture,
            format!("tex/{}", t.name),
            payload,
        ));
    }

    // 按 30MB 贪心分卷。
    let out_path = PathBuf::from(out);
    let volumes = split_volumes(segments, TARGET_VOLUME_BYTES);
    let parent = out_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&parent)
        .map_err(|e| CliError(format!("创建目录 {} 失败: {e}", parent.display())))?;

    let total = volumes.len();
    for (vi, segs) in volumes.iter().enumerate() {
        let path = if total == 1 {
            out_path.clone()
        } else {
            let stem = out_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("scene");
            let ext = out_path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("bf");
            let suffix = char::from_u32(b'a' as u32 + vi as u32).unwrap_or('a');
            parent.join(format!("{stem}_{suffix}.{ext}"))
        };

        let mut w = BfWriter::new();
        for (kind, name, data) in segs {
            w.add_segment(*kind, name.clone(), data.clone());
        }
        w.finish(&path)
            .map_err(|e| CliError(format!("写 {} 失败: {e}", path.display())))?;
        println!(
            "  -> {} ({} 段, {:.2} MB)",
            path.display(),
            segs.len(),
            std::fs::metadata(&path).map(|m| m.len() as f64 / 1e6).unwrap_or(0.0)
        );
    }

    if !warnings.is_empty() {
        println!("警告 {} 条：", warnings.len());
        for w in &warnings {
            println!("  - {w}");
        }
    }
    println!("bake 完成。");
    Ok(())
}

/// 贪心把段分到多个卷；单段超过目标也独占一卷（无法再拆）。
fn split_volumes(
    segments: Vec<(SegKind, String, Vec<u8>)>,
    target: u64,
) -> Vec<Vec<(SegKind, String, Vec<u8>)>> {
    let mut out: Vec<Vec<(SegKind, String, Vec<u8>)>> = Vec::new();
    let mut cur: Vec<(SegKind, String, Vec<u8>)> = Vec::new();
    let mut cur_size: u64 = 32; // 头
    for seg in segments {
        // 估算：段数据 16 对齐 + 段表 32B + 名称字节。
        let data_aligned = (seg.2.len() as u64 + 15) & !15;
        let need = data_aligned + 32 + seg.1.len() as u64;
        if !cur.is_empty() && cur_size + need > target {
            out.push(std::mem::take(&mut cur));
            cur_size = 32;
        }
        cur_size += need;
        cur.push(seg);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

// ============================ bake-dir（全量烘焙） ============================

#[derive(Clone, Debug, Default)]
struct BakeRow {
    file: String,
    status: String,
    tris: usize,
    verts: usize,
    materials: usize,
    joints: usize,
    skins: usize,
    images_decoded: usize,
    images_total: usize,
    model_bytes: u64,
    tex_bytes: u64,
    mat_bytes: u64,
    bf_bytes: u64,
    out_file: String,
    reason: String,
}

fn sanitize_seg(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect();
    if out.is_empty() {
        out = "img".into();
    }
    if out.len() > 48 {
        out.truncate(48);
    }
    out
}

fn collect_glb(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), CliError> {
    collect_by_extension(dir, "glb", out)
}

fn collect_bf(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), CliError> {
    collect_by_extension(dir, "bf", out)
}

fn collect_by_extension(
    dir: &Path,
    extension: &str,
    out: &mut Vec<PathBuf>,
) -> Result<(), CliError> {
    for ent in std::fs::read_dir(dir)
        .map_err(|e| CliError(format!("读目录 {} 失败: {e}", dir.display())))?
    {
        let ent = ent.map_err(|e| CliError(format!("目录项失败: {e}")))?;
        let p = ent.path();
        if p.is_dir() {
            collect_by_extension(&p, extension, out)?;
        } else if p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case(extension))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn bake_one(
    path: &Path,
    stem: &str,
    logical: &str,
    out_path: &Path,
    index: &mut SegmentIndex,
) -> BakeRow {
    let mut row = BakeRow {
        file: path.file_name().and_then(|s| s.to_str()).unwrap_or("?").to_string(),
        out_file: out_path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string(),
        ..Default::default()
    };

    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            row.status = "failed".into();
            row.reason = format!("读文件失败: {e}");
            return row;
        }
    };

    let import: GlbImport = match load_glb_full(&bytes) {
        Ok(v) => v,
        Err(e) => {
            row.status = "failed".into();
            row.reason = format!("GLB 解析失败: {e}");
            return row;
        }
    };

    row.tris = import.stats.triangle_count;
    row.verts = import.stats.vertex_count;
    row.materials = import.stats.material_count;
    row.joints = import.stats.joint_count;
    row.skins = import.stats.skin_count;
    row.images_decoded = import.stats.decoded_image_count;
    row.images_total = import.stats.image_count;

    let model_payload = encode_models(&import.meshes);
    row.model_bytes = model_payload.len() as u64;

    let mut segments: Vec<(SegKind, String, Vec<u8>)> = Vec::new();
    let mut seg_names: Vec<String> = Vec::new();

    // Meta 段（卷名/计数）。
    let mut meta = format!("scene={stem}\n");
    meta.push_str(&format!("models={}\n", import.meshes.len()));
    meta.push_str(&format!("textures={}\n", import.images.len()));
    meta.push_str(&format!("materials={}\n", import.materials.len()));
    let decode_errors = import
        .images
        .iter()
        .filter(|i| i.decode_error.is_some())
        .count();
    meta.push_str(&format!("decode_errors={decode_errors}\n"));
    segments.push((SegKind::Meta, "meta".into(), meta.into_bytes()));

    let model_name = format!("model/{stem}");
    seg_names.push(model_name.clone());
    segments.push((SegKind::Model, model_name, model_payload));

    // 内嵌图像：解码成功进 Texture 段；失败也写占位纹理并在材质 JSON/报告里留原因。
    let mut tex_total = 0u64;
    let mut used_names: std::collections::HashSet<String> = Default::default();
    for (ti, img) in import.images.iter().enumerate() {
        let tex = img.to_texture();
        let payload = encode_texture(tex.width, tex.height, &tex.rgba);
        tex_total += payload.len() as u64;
        let base = sanitize_seg(&img.name);
        let mut name = format!("tex/{stem}/{ti}_{base}");
        let mut k = 1;
        while used_names.contains(&name) {
            name = format!("tex/{stem}/{ti}_{base}_{k}");
            k += 1;
        }
        used_names.insert(name.clone());
        seg_names.push(name.clone());
        segments.push((SegKind::Texture, name, payload));
    }
    row.tex_bytes = tex_total;

    // PBR 材质 + 贴图绑定 + 骨骼/动画元数据（Text 段）。
    let mat_payload = materials_json(&import).into_bytes();
    row.mat_bytes = mat_payload.len() as u64;
    let mat_name = format!("mat/{stem}");
    seg_names.push(mat_name.clone());
    segments.push((SegKind::Text, mat_name, mat_payload));

    if let Some(parent) = out_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            row.status = "failed".into();
            row.reason = format!("创建目录 {} 失败: {e}", parent.display());
            return row;
        }
    }
    let mut w = BfWriter::new();
    for (kind, name, data) in &segments {
        w.add_segment(*kind, name.clone(), data.clone());
    }
    if let Err(e) = w.finish(out_path) {
        row.status = "failed".into();
        row.reason = format!("写 {} 失败: {e}", out_path.display());
        return row;
    }
    row.bf_bytes = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
    row.status = "ok".into();

    // 解码缺口逐条进 reason（不静默）。WebP 等不支持的内嵌贴图按失败计数；
    // BF 仍会写入占位纹理以便审计，但不能把“贴图未生效”报成成功。
    let gaps: Vec<String> = import
        .images
        .iter()
        .filter_map(|i| i.decode_error.as_ref().map(|e| format!("{}: {e}", i.name)))
        .collect();
    if !gaps.is_empty() {
        row.status = "failed".into();
        row.reason = format!(
            "{} 张图未解码（已写占位纹理，贴图未生效）：{}",
            gaps.len(),
            gaps.join("; ")
        );
    }

    let file_name = out_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    index.add_volume(logical, file_name, seg_names);
    row
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn md_escape(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

fn write_bake_reports(
    rows: &[BakeRow],
    csv_path: &Path,
    md_path: &Path,
) -> Result<(), CliError> {
    if let Some(parent) = csv_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| CliError(format!("创建报告目录失败: {e}")))?;
    }
    let mut csv = String::new();
    csv.push_str("文件名,状态,三角数,顶点数,材质数,骨骼关节数,骨骼皮肤数,纹理解码/总数,模型段B,纹理段B,材质段B,bf文件B,输出文件,失败原因\n");
    for r in rows {
        csv.push_str(&[
            r.file.clone(),
            r.status.clone(),
            r.tris.to_string(),
            r.verts.to_string(),
            r.materials.to_string(),
            r.joints.to_string(),
            r.skins.to_string(),
            format!("{}/{}", r.images_decoded, r.images_total),
            r.model_bytes.to_string(),
            r.tex_bytes.to_string(),
            r.mat_bytes.to_string(),
            r.bf_bytes.to_string(),
            r.out_file.clone(),
            r.reason.clone(),
        ].iter().map(|s| csv_escape(s)).collect::<Vec<_>>().join(","));
        csv.push('\n');
    }
    std::fs::write(csv_path, csv).map_err(|e| CliError(format!("写 CSV 失败: {e}")))?;

    let mut md = String::new();
    md.push_str("# GLB 批量烘焙清单（bake-dir）\n\n");
    md.push_str("| 文件名 | 三角数 | 顶点数 | 材质数 | 骨骼数 | 纹理数 | .bf 段体积(B) | 状态/原因 |\n");
    md.push_str("|---|---:|---:|---:|---:|---:|---:|---|\n");
    for r in rows {
        let bones = if r.skins > 0 {
            format!("{}（{} skin）", r.joints, r.skins)
        } else {
            "0".to_string()
        };
        let tex = format!("{}/{}", r.images_decoded, r.images_total);
        let seg_bytes = r.model_bytes + r.tex_bytes + r.mat_bytes;
        let status = if r.status == "ok" {
            if r.reason.is_empty() {
                "ok".to_string()
            } else {
                format!("ok（{}）", r.reason)
            }
        } else {
            format!("**失败**：{}", r.reason)
        };
        md.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {}（文件 {}） | {} |\n",
            md_escape(&r.file),
            r.tris,
            r.verts,
            r.materials,
            md_escape(&bones),
            tex,
            seg_bytes,
            r.bf_bytes,
            md_escape(&status)
        ));
    }
    let ok = rows.iter().filter(|r| r.status == "ok").count();
    let skipped = rows.iter().filter(|r| r.status == "skipped").count();
    let failed = rows.len() - ok - skipped;
    md.push_str(&format!(
        "\n合计 {n} 个：成功 {ok}，跳过 {skipped}，失败 {failed}。\n",
        n = rows.len()
    ));
    std::fs::write(md_path, md).map_err(|e| CliError(format!("写 MD 失败: {e}")))?;
    Ok(())
}

// ── 音频烘焙（2026-12-11） ─────────────────────────────────────────────────
//
// 口径（用户硬要求）：不许"静默丢 ogg"。`bake-dir` 扫到 .ogg 必须真烘，
// `bake-audio` 单独跑也必须对每个文件给出 成功/跳过/失败 三态之一。
// 每张 .ogg → 一个只含 `AUD1` 段的 .bf（保留相对子目录），段名 `audio/<父目录>/<stem>`。

struct AudioRow {
    file: String,
    status: &'static str,
    duration: String,
    ch: String,
    src_rate: String,
    frames: String,
    packets: String,
    peak: String,
    rms: String,
    ogg_bytes: u64,
    seg_bytes: u64,
    bf_bytes: u64,
    out: String,
    reason: String,
}

fn run_bake_audio(
    root: &Path,
    out_dir: &Path,
    report_csv: &Path,
    skip_existing: bool,
) -> Result<(usize, usize, usize), CliError> {
    let mut files = Vec::new();
    collect_by_extension(root, "ogg", &mut files)?;
    files.sort();
    println!(
        "== bake-audio ==\n目录: {}\nOGG 数: {}\n输出: {}\n跳过已存在: {}",
        root.display(),
        files.len(),
        out_dir.display(),
        skip_existing
    );
    if files.is_empty() {
        // 静默成功是明令禁止的：目录里一个 ogg 都没有，必须报错。
        return Err(CliError(format!(
            "{} 下没有 .ogg，拒绝静默成功",
            root.display()
        )));
    }
    std::fs::create_dir_all(out_dir)
        .map_err(|e| CliError(format!("创建 out-dir 失败: {e}")))?;

    let mut rows: Vec<AudioRow> = Vec::with_capacity(files.len());
    let (mut ok, mut skipped, mut failed) = (0usize, 0usize, 0usize);
    for p in &files {
        let rel_raw = p.strip_prefix(root).unwrap_or(p);
        // 源根是 assets 根时，ogg 都在 `audio/` 下；输出目录已经叫 `audio`，
        // 不剥这一层就会得到 `audio/audio/ambience/...` 这种双层目录。
        // 段名仍统一是 `audio/<父目录>/<stem>`。
        let stripped: PathBuf;
        let rel: &Path = if rel_raw
            .components()
            .next()
            .map(|c| c.as_os_str().eq_ignore_ascii_case("audio"))
            .unwrap_or(false)
        {
            stripped = rel_raw.components().skip(1).collect();
            &stripped
        } else {
            rel_raw
        };
        let stem = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("audio")
            .to_string();
        let rel_parent = rel.parent().filter(|d| !d.as_os_str().is_empty());
        let out_path = match rel_parent {
            Some(d) => out_dir.join(d).join(format!("{stem}.bf")),
            None => out_dir.join(format!("{stem}.bf")),
        };
        let seg_name = match rel_parent {
            Some(d) => format!(
                "audio/{}/{}",
                d.display().to_string().replace('\\', "/"),
                stem
            ),
            None => format!("audio/{stem}"),
        };

        let mut row = AudioRow {
            file: rel.display().to_string(),
            status: "失败",
            duration: String::new(),
            ch: String::new(),
            src_rate: String::new(),
            frames: String::new(),
            packets: String::new(),
            peak: String::new(),
            rms: String::new(),
            ogg_bytes: p.metadata().map(|m| m.len()).unwrap_or(0),
            seg_bytes: 0,
            bf_bytes: 0,
            out: out_path.display().to_string(),
            reason: String::new(),
        };

        if skip_existing && out_path.exists() {
            row.status = "跳过(已存在)";
            skipped += 1;
            rows.push(row);
            continue;
        }

        let bytes = match std::fs::read(p) {
            Ok(b) => b,
            Err(e) => {
                row.reason = format!("读文件失败: {e}");
                failed += 1;
                rows.push(row);
                continue;
            }
        };
        match becf_assets::audio::bake_ogg_segment(&bytes) {
            Ok(baked) => {
                let mut w = BfWriter::new();
                w.add_segment(SegKind::Audio, seg_name, baked.segment.clone());
                if let Err(e) = w.finish(&out_path) {
                    row.reason = format!("写 .bf 失败: {e}");
                    failed += 1;
                    rows.push(row);
                    continue;
                }
                row.status = "成功";
                row.duration = format!("{:.3}", baked.header.duration_secs());
                row.ch = baked.header.channels.to_string();
                row.src_rate = baked.source_rate.to_string();
                row.frames = baked.header.frames.to_string();
                row.packets = baked.header.packets.to_string();
                row.peak = format!("{:.4}", baked.peak);
                row.rms = format!("{:.4}", baked.rms);
                row.seg_bytes = baked.segment.len() as u64;
                row.bf_bytes = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
                ok += 1;
            }
            Err(e) => {
                row.reason = e;
                failed += 1;
            }
        }
        rows.push(row);
    }

    // CSV（覆盖写，避免多条线并发合并出脏数据）
    if let Some(parent) = report_csv.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let mut csv = String::from(
        "文件,状态,时长s,声道,源采样率,48k帧数,包数,峰值,RMS,OGG字节,AUD1段字节,.bf字节,输出文件,失败原因\n",
    );
    for r in &rows {
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
            r.file,
            r.status,
            r.duration,
            r.ch,
            r.src_rate,
            r.frames,
            r.packets,
            r.peak,
            r.rms,
            r.ogg_bytes,
            r.seg_bytes,
            r.bf_bytes,
            r.out,
            r.reason.replace(',', "，")
        ));
    }
    std::fs::write(report_csv, csv.as_bytes())
        .map_err(|e| CliError(format!("写 {} 失败: {e}", report_csv.display())))?;

    println!("成功: {ok}  跳过: {skipped}  失败: {failed}");
    println!("报告: {}", report_csv.display());
    if failed > 0 {
        return Err(CliError(format!("{failed} 个 ogg 烘焙失败，见 CSV")));
    }
    Ok((ok, skipped, failed))
}

fn cmd_bake_audio(args: &[String]) -> Result<(), CliError> {
    let kv = parse_kv(args)?;
    let dir = kv
        .get("dir")
        .ok_or_else(|| CliError("bake-audio 需要 --dir <audio 根目录>".into()))?;
    let out_dir = kv
        .get("out-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("assets/bf/audio"));
    let report = kv
        .get("report")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("assets/bake/audio_bake.csv"));
    let root = Path::new(dir);
    if !root.is_dir() {
        return Err(CliError(format!("--dir 不是目录: {}", root.display())));
    }
    run_bake_audio(root, &out_dir, &report, kv.contains_key("skip-existing")).map(|_| ())
}

// ============================ bundle-audio（全部音频 → 单个 assets 文件） ============================
//
// 口径（2026-12-13）：打包期把 wav/ogg/opus 统一解码成 PCM s16le，写进
// BECFAST1 容器（magic/段表/16B 对齐/CRC32）。段键 `audio/<相对路径>` 与
// `<asset_id>` 双键；解不了的格式显式失败，绝不静默跳过。

use becf_assets::audio_bundle::{self, AudioBundle, BundleInput};

/// `--out` 既可以是完整文件路径（…\assets），也可以是目录（自动补 `assets`）。
fn resolve_bundle_out(out: &str) -> PathBuf {
    let p = PathBuf::from(out);
    if p.is_dir() {
        p.join("assets")
    } else if p
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.eq_ignore_ascii_case("assets"))
        .unwrap_or(false)
    {
        p
    } else {
        p.join("assets")
    }
}

/// 从源文件同目录的 v2 asset.json 读 importer.settings.looping/volume 默认值。
fn audio_asset_defaults(source_abs: &Path) -> (Option<bool>, Option<f32>) {
    let json_path = source_abs.parent().map(|d| d.join("asset.json"));
    let Some(json_path) = json_path.filter(|p| p.is_file()) else {
        return (None, None);
    };
    let Ok(text) = std::fs::read_to_string(&json_path) else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (None, None);
    };
    let settings = v
        .get("importer")
        .and_then(|i| i.get("settings"))
        .or_else(|| v.get("settings"));
    let looping = settings
        .and_then(|s| s.get("looping"))
        .and_then(|x| x.as_bool());
    let volume = settings
        .and_then(|s| s.get("volume"))
        .and_then(|x| x.as_f64())
        .map(|f| f as f32);
    (looping, volume)
}

/// 把 files 清单（数组或 {files:[...]}）解析成带字节的 BundleInput。
fn build_bundle_inputs(
    project_root: &Path,
    arr: &[serde_json::Value],
) -> Result<Vec<BundleInput>, CliError> {
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        // 字符串条目：只给路径。
        let (rel, asset_id, loop_override, vol_override) = if let Some(s) = item.as_str() {
            (s.to_string(), None, None, None)
        } else if let Some(obj) = item.as_object() {
            let pick = |keys: &[&str]| -> Option<String> {
                for k in keys {
                    if let Some(v) = obj.get(*k).and_then(|x| x.as_str()) {
                        if !v.trim().is_empty() {
                            return Some(v.to_string());
                        }
                    }
                }
                None
            };
            let rel = pick(&["path", "file", "src", "source", "rel"]).ok_or_else(|| {
                CliError(format!("files[{i}] 缺少 path/file/src 字段"))
            })?;
            let asset_id = pick(&["asset_id", "id"]);
            let loop_override = obj
                .get("looping")
                .or_else(|| obj.get("loop"))
                .and_then(|x| x.as_bool());
            let vol_override = obj
                .get("volume")
                .or_else(|| obj.get("vol"))
                .and_then(|x| x.as_f64())
                .map(|f| f as f32);
            (rel, asset_id, loop_override, vol_override)
        } else {
            return Err(CliError(format!("files[{i}] 必须是字符串或对象")));
        };

        let abs = if Path::new(&rel).is_absolute() {
            PathBuf::from(&rel)
        } else {
            project_root.join(&rel)
        };
        let bytes = std::fs::read(&abs)
            .map_err(|e| CliError(format!("读取音频 {} 失败: {e}", abs.display())))?;

        // 清单未显式给 looping/volume 时，回退 asset.json 的导入设置。
        let (def_loop, def_vol) = audio_asset_defaults(&abs);
        let looping = loop_override.or(def_loop).unwrap_or(false);
        let volume = vol_override.or(def_vol).unwrap_or(1.0);

        let mut input = BundleInput::new(rel.replace('\\', "/"), bytes);
        input.asset_id = asset_id;
        input.looping = looping;
        input.volume = volume;
        out.push(input);
    }
    Ok(out)
}

fn cmd_bundle_audio(args: &[String]) -> Result<(), CliError> {
    let kv = parse_kv(args)?;
    let project = kv
        .get("project")
        .ok_or_else(|| CliError("bundle-audio 需要 --project <项目根>".into()))?;
    let files_json = kv
        .get("files")
        .ok_or_else(|| CliError("bundle-audio 需要 --files <list.json>".into()))?;
    let out_arg = kv
        .get("out")
        .ok_or_else(|| CliError("bundle-audio 需要 --out <dir>\\assets".into()))?;

    let project_root = PathBuf::from(project);
    if !project_root.is_dir() {
        return Err(CliError(format!(
            "--project 不是目录: {}",
            project_root.display()
        )));
    }

    let list_text = std::fs::read_to_string(files_json)
        .map_err(|e| CliError(format!("读 files 清单 {files_json} 失败: {e}")))?;
    let list: serde_json::Value = serde_json::from_str(&list_text)
        .map_err(|e| CliError(format!("files 清单 JSON 解析失败: {e}")))?;

    // 兼容顶层数组，或 {files|clips|audio:[...]}。
    let arr: Vec<serde_json::Value> = if let Some(a) = list.as_array() {
        a.clone()
    } else {
        let mut found = None;
        for key in ["files", "clips", "audio"] {
            if let Some(a) = list.get(key).and_then(|v| v.as_array()) {
                found = Some(a.clone());
                break;
            }
        }
        found.ok_or_else(|| {
            CliError("files 清单必须是数组，或含 files/clips/audio 数组字段".into())
        })?
    };

    let inputs = build_bundle_inputs(&project_root, &arr)?;
    if inputs.is_empty() {
        return Err(CliError("files 清单为空，拒绝生成空 assets 包".into()));
    }

    println!(
        "== bundle-audio ==\nproject: {}\nclips: {}\noutput: {}",
        project_root.display(),
        inputs.len(),
        out_arg
    );
    for (i, f) in inputs.iter().enumerate() {
        println!(
            "  [{i}] {} id={} loop={} vol={:.2} {}B",
            f.project_rel,
            f.asset_id.as_deref().unwrap_or("-"),
            f.looping,
            f.volume,
            f.source.len()
        );
    }

    let bytes = audio_bundle::encode_bundle(&inputs)
        .map_err(|e| CliError(format!("编码 BECFAST1 失败: {e}")))?;

    let out_path = resolve_bundle_out(out_arg);
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            CliError(format!("创建输出目录 {} 失败: {e}", parent.display()))
        })?;
    }
    std::fs::write(&out_path, &bytes)
        .map_err(|e| CliError(format!("写 {} 失败: {e}", out_path.display())))?;

    // 验收要求的固定末行（organizer/打包脚本按此解析）。
    println!(
        "[audio] bundle=assets clips={} bytes={}",
        inputs.len(),
        bytes.len()
    );
    Ok(())
}

fn cmd_inspect_audio(args: &[String]) -> Result<(), CliError> {
    let path = args
        .first()
        .ok_or_else(|| CliError("inspect-audio 需要 <assets 文件>".into()))?;
    let bytes = std::fs::read(path)
        .map_err(|e| CliError(format!("读 {path} 失败: {e}")))?;
    let bundle = AudioBundle::open(bytes)
        .map_err(|e| CliError(format!("{path}: {e}")))?;

    println!(
        "[audio] bundle={path} clips={} bytes={}",
        bundle.clips().len(),
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    );
    for (i, m) in bundle.clips().iter().enumerate() {
        println!(
            "  [{i}] key={} id={} codec={} ch={} sr={} bits={} frames={} dur={}ms loop={} vol={:.3} pcm={}B crc={:08x}",
            m.path_key,
            if m.asset_id.is_empty() { "-" } else { &m.asset_id },
            m.codec_name,
            m.channels,
            m.sample_rate,
            m.bits,
            m.frames,
            m.duration_ms,
            m.looping,
            m.volume,
            m.pcm_bytes,
            m.crc32
        );
    }
    Ok(())
}

fn cmd_bake_dir(args: &[String]) -> Result<(), CliError> {
    let kv = parse_kv(args)?;
    let dir = kv
        .get("dir")
        .ok_or_else(|| CliError("bake-dir 需要 --dir <samples 根目录>".into()))?;
    let out_dir = kv
        .get("out-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("assets/bf/models"));
    let report_csv = kv
        .get("report")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("assets/bake/models_bake.csv"));
    let report_md = report_csv.with_extension("md");
    let index_path = kv
        .get("index")
        .map(PathBuf::from)
        .unwrap_or_else(|| out_dir.join("segment_index.json"));
    let skip_existing = kv.contains_key("skip-existing");
    let merge_index = kv.contains_key("merge-index");

    let root = Path::new(dir);
    if !root.is_dir() {
        return Err(CliError(format!("--dir 不是目录: {}", root.display())));
    }
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| CliError(format!("创建 out-dir 失败: {e}")))?;

    let mut files = Vec::new();
    collect_glb(root, &mut files)?;
    files.sort();
    println!("== bfpack bake-dir ==\n目录: {}\nGLB 数: {}\n输出: {}\n跳过已存在: {}",
        root.display(), files.len(), out_dir.display(), skip_existing);

    let mut index = if merge_index {
        SegmentIndex::load(&index_path).unwrap_or_default()
    } else {
        SegmentIndex::new()
    };
    let mut rows = Vec::with_capacity(files.len());
    let mut used_stems: std::collections::HashSet<String> = Default::default();
    for p in &files {
        let stem = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("model")
            .to_string();
        let rel_path = p
            .strip_prefix(root)
            .map(|x| x.to_path_buf())
            .unwrap_or_else(|_| p.clone());
        let rel = rel_path.display().to_string();
        let out_path = match rel_path.parent() {
            Some(d) if !d.as_os_str().is_empty() => {
                out_dir.join(d).join(format!("{stem}.bf"))
            }
            _ => out_dir.join(format!("{stem}.bf")),
        };
        // 同名（如 glb/props 与 room 都有 prop_andon）：保留子目录，逻辑名加父目录前缀，
        // 并把裸 stem 别名指向后处理的卷，避免静默覆盖。
        let mut logical = if used_stems.insert(stem.clone()) {
            stem.clone()
        } else {
            let parent = rel_path
                .parent()
                .and_then(|d| d.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("dup");
            let key = format!("{parent}_{stem}");
            index.add_alias(stem.clone(), key.clone());
            key
        };

        // 跨批次合并索引时，若同一逻辑名已指向另一个物理文件，也必须加父目录前缀，
        // 不能让后一批静默覆盖前一批的卷登记。
        let out_file_name = out_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if let Some(existing) = index.volumes.get(&logical) {
            if existing.file != out_file_name {
                let parent = rel_path
                    .parent()
                    .and_then(|d| d.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("dup");
                let key = format!("{parent}_{stem}");
                index.add_alias(stem.clone(), key.clone());
                logical = key;
            }
        }

        if skip_existing && out_path.is_file() {
            if let Ok(vol) = BfVolume::open(&out_path.to_string_lossy()) {
                let has_model = vol
                    .segments
                    .iter()
                    .any(|s| s.kind == SegKind::Model);
                let decode_ok = vol
                    .segments
                    .iter()
                    .position(|s| s.kind == SegKind::Meta)
                    .and_then(|i| vol.segment_bytes(i).ok())
                    .map(|b| String::from_utf8_lossy(&b).to_string())
                    .map(|meta| {
                        meta.lines()
                            .any(|line| line == "decode_errors=0")
                    })
                    .unwrap_or(true);
                if has_model && decode_ok {
                    let names: Vec<String> =
                        vol.segments.iter().map(|s| s.name.clone()).collect();
                    index.add_volume(logical.clone(), out_file_name.clone(), names);
                    let row = BakeRow {
                        file: rel.clone(),
                        status: "skipped".into(),
                        out_file: out_file_name.clone(),
                        reason: "输出已存在、可解析且无解码失败；按 --skip-existing 跳过".into(),
                        ..Default::default()
                    };
                    println!("  [SKIP] {:<42} {}", row.file, row.reason);
                    rows.push(row);
                    continue;
                }
            }
        }

        let mut row = bake_one(p, &stem, &logical, &out_path, &mut index);
        row.file = rel;
        let tag = if row.status == "ok" { "OK " } else { "ERR" };
        println!(
            "  [{tag}] {:<42} v={:<7} tri={:<7} mat={:<3} bone={:<4} tex={}/{} {:>9}B  {}",
            row.file,
            row.verts,
            row.tris,
            row.materials,
            row.joints,
            row.images_decoded,
            row.images_total,
            row.bf_bytes,
            if row.reason.is_empty() { String::new() } else { row.reason.clone() }
        );
        rows.push(row);
    }

    // 额外别名（场景逻辑卷名 → 物理卷名），可重复 --alias a=b。
    if let Some(aliases) = kv.get("alias") {
        for pair in aliases.split(',') {
            if let Some((a, b)) = pair.split_once('=') {
                index.add_alias(a.trim(), b.trim());
            }
        }
    }

    index
        .save(&index_path)
        .map_err(CliError)?;
    write_bake_reports(&rows, &report_csv, &report_md)?;

    let ok = rows.iter().filter(|r| r.status == "ok").count();
    let skipped = rows.iter().filter(|r| r.status == "skipped").count();
    let failed = rows.len() - ok - skipped;
    println!("\n完成：成功 {ok}，跳过 {skipped}，失败 {failed}。");
    println!("CSV: {}", report_csv.display());
    println!("MD : {}", report_md.display());
    println!("索引: {}", index_path.display());
    if failed > 0 {
        println!("失败项（不静默跳过）：");
        for r in rows.iter().filter(|r| r.status == "failed") {
            println!("  - {}: {}", r.file, r.reason);
        }
    }

    // 音频：同一根目录下的 .ogg 必须一起烘（不能"只烘模型、ogg 静默丢掉"）。
    // 输出到 <out-dir 的父目录>/audio，报告写 audio_bake.csv。
    let audio_out = out_dir
        .parent()
        .map(|p| p.join("audio"))
        .unwrap_or_else(|| PathBuf::from("assets/bf/audio"));
    let audio_report = report_csv.with_file_name("audio_bake.csv");
    let mut oggs = Vec::new();
    collect_by_extension(root, "ogg", &mut oggs)?;
    if oggs.is_empty() {
        println!("\n音频：{} 下没有 .ogg（本轮无音频段产出）", root.display());
    } else {
        println!("\n音频：发现 {} 个 .ogg，开始烘焙 → {}", oggs.len(), audio_out.display());
        let (aok, askip, afail) = run_bake_audio(root, &audio_out, &audio_report, skip_existing)?;
        println!("音频完成：成功 {aok}，跳过 {askip}，失败 {afail}");
    }
    Ok(())
}

// ============================ reencode（旧卷 → 新格式，不改布局） ============================
//
// 为什么需要它：场景卷（engine_home.bf 这类）是 `bake --scene` 按清单合成的，源 glb 路径
// 和逻辑段名只有清单知道；`bake-dir` 重跑会得到另一套目录（models\props vs
// models\glb\props），不是"原地换格式"。
// `reencode` 直接读旧卷、按段升级编码（Model → MFP1 v2 量化、Texture → RGB8 可压），
// 段名/顺序/依赖元数据原样保留，所以新目录是旧目录的**严格替代品**，只是更小。
fn cmd_reencode(args: &[String]) -> Result<(), CliError> {
    let kv = parse_kv(args)?;
    let dir = kv
        .get("dir")
        .ok_or_else(|| CliError("reencode 需要 --dir <旧 .bf 目录>".into()))?;
    let out_dir = kv
        .get("out-dir")
        .ok_or_else(|| CliError("reencode 需要 --out-dir <新目录>".into()))?;
    let root = Path::new(dir);
    let out = Path::new(out_dir);
    if !root.is_dir() {
        return Err(CliError(format!("--dir 不是目录: {}", root.display())));
    }
    if root == out {
        return Err(CliError(
            "reencode 的 --out-dir 不能与 --dir 相同（禁止就地覆盖旧卷）".into(),
        ));
    }
    let report = kv.get("report").map(PathBuf::from);
    let skip_existing = kv.contains_key("skip-existing");

    let mut files = Vec::new();
    collect_by_extension(root, "bf", &mut files)?;
    files.sort();
    println!(
        "== reencode ==\n源: {}\n.bf 数: {}\n输出: {}\n跳过已存在: {}",
        root.display(),
        files.len(),
        out.display(),
        skip_existing
    );
    if files.is_empty() {
        return Err(CliError(format!("{} 下没有 .bf", root.display())));
    }
    std::fs::create_dir_all(out).map_err(|e| CliError(format!("创建 out-dir 失败: {e}")))?;

    let mut csv = String::from("file,segments,in_bytes,out_bytes,status,reason\n");
    let (mut ok, mut skipped, mut failed) = (0usize, 0usize, 0usize);
    let mut in_total = 0u64;
    let mut out_total = 0u64;

    for p in &files {
        let rel = p.strip_prefix(root).unwrap_or(p);
        let dst = out.join(rel);
        let in_bytes = p.metadata().map(|m| m.len()).unwrap_or(0);
        in_total += in_bytes;

        if skip_existing && dst.is_file() {
            skipped += 1;
            out_total += dst.metadata().map(|m| m.len()).unwrap_or(0);
            csv.push_str(&format!(
                "{},{},0,0,跳过(已存在),\n",
                rel.display(),
                "-"
            ));
            continue;
        }

        let vol = match BfVolume::open(&p.to_string_lossy()) {
            Ok(v) => v,
            Err(e) => {
                failed += 1;
                csv.push_str(&format!(
                    "{},0,{in_bytes},0,失败,\"打开失败: {}\"\n",
                    rel.display(),
                    e.to_string().replace('"', "'")
                ));
                continue;
            }
        };

        let mut w = BfWriter::new();
        let mut reason = String::new();
        let mut dumped = 0usize;
        for (i, seg) in vol.segments.iter().enumerate() {
            let bytes = match vol.segment_bytes(i) {
                Ok(b) => b,
                Err(e) => {
                    reason = format!("段 {i} 读取失败: {e}");
                    break;
                }
            };
            let new_bytes = match seg.kind {
                SegKind::Model => match decode_models(bytes) {
                    Ok(meshes) => encode_models(&meshes),
                    Err(e) => {
                        reason = format!("段 {} 模型解码失败: {e}", seg.name);
                        break;
                    }
                },
                SegKind::Texture => match decode_texture(bytes) {
                    Ok((dw, dh, _fmt, rgba)) => encode_texture(dw, dh, &rgba),
                    Err(e) => {
                        reason = format!("段 {} 贴图解码失败: {e}", seg.name);
                        break;
                    }
                },
                // 音频/动画/文本/元数据：字节不动，只搬。
                _ => bytes.to_vec(),
            };
            w.add_segment(seg.kind, seg.name.clone(), new_bytes);
            dumped += 1;
        }

        if !reason.is_empty() {
            failed += 1;
            csv.push_str(&format!(
                "{},{},{in_bytes},0,失败,\"{}\"\n",
                rel.display(),
                dumped,
                reason.replace('"', "'")
            ));
            continue;
        }

        if let Some(parent) = dst.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                failed += 1;
                csv.push_str(&format!(
                    "{},{},{in_bytes},0,失败,\"建目录失败: {}\"\n",
                    rel.display(),
                    dumped,
                    e
                ));
                continue;
            }
        }
        match w.finish(&dst) {
            Ok(()) => {
                let ob = dst.metadata().map(|m| m.len()).unwrap_or(0);
                out_total += ob;
                ok += 1;
                csv.push_str(&format!(
                    "{},{},{in_bytes},{ob},成功,\n",
                    rel.display(),
                    dumped
                ));
            }
            Err(e) => {
                failed += 1;
                csv.push_str(&format!(
                    "{},{},{in_bytes},0,失败,\"写入失败: {}\"\n",
                    rel.display(),
                    dumped,
                    e.to_string().replace('"', "'")
                ));
            }
        }
    }

    if let Some(rp) = report {
        if let Some(parent) = rp.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&rp, csv);
        println!("报告: {}", rp.display());
    }
    println!(
        "成功: {ok}  跳过: {skipped}  失败: {failed}\n入 {in_total} B → 出 {out_total} B（{:.3}×）",
        if in_total > 0 {
            out_total as f64 / in_total as f64
        } else {
            0.0
        }
    );
    if failed > 0 {
        return Err(CliError(format!("{failed} 个卷 reencode 失败")));
    }
    Ok(())
}

// ============================ index-dir ============================

fn cmd_index_dir(args: &[String]) -> Result<(), CliError> {
    let kv = parse_kv(args)?;
    let bf_dir = kv
        .get("bf-dir")
        .ok_or_else(|| CliError("index-dir 需要 --bf-dir <目录>".into()))?;
    let out = kv
        .get("out")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("assets/bf/segment_index.json"));
    let dir = Path::new(bf_dir);
    let recursive = kv.contains_key("recursive");
    let mut index = if kv.contains_key("merge-index") {
        SegmentIndex::load(&out).unwrap_or_default()
    } else {
        SegmentIndex::new()
    };

    let mut bf_files = Vec::new();
    if recursive {
        collect_bf(dir, &mut bf_files)?;
    } else if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("bf")).unwrap_or(false) {
                bf_files.push(p);
            }
        }
    }
    bf_files.sort();
    for p in bf_files {
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("vol").to_string();
        let file_name = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let vol = match BfVolume::open(&p.to_string_lossy()) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("WARN: 打开 {} 失败: {e}", p.display());
                continue;
            }
        };
        let names: Vec<String> = vol.segments.iter().map(|s| s.name.clone()).collect();
        let mut logical = stem.clone();
        if index.volumes.contains_key(&logical) {
            let parent = p
                .parent()
                .and_then(|d| d.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("dup");
            let key = format!("{parent}_{stem}");
            index.add_alias(stem.clone(), key.clone());
            logical = key;
        }
        index.add_volume(logical.clone(), file_name, names);
        println!("  {logical}: {} 段 ({})", vol.segments.len(), p.display());
    }
    if let Some(aliases) = kv.get("alias") {
        for pair in aliases.split(',') {
            if let Some((a, b)) = pair.split_once('=') {
                index.add_alias(a.trim(), b.trim());
            }
        }
    }
    index.save(&out).map_err(CliError)?;
    println!("段索引已写: {}", out.display());
    Ok(())
}

// ============================ volume-index ============================
//
// 产出 `volume_index.json`：逻辑卷名 → 相对路径 + 段数 + 字节 + sha256 + 优先级。
// 目录里同名卷有多份（如 prop_bench 在 models\glb\props、models\glb\refined、models\room 各一份），
// 没有优先级就只能靠"递归首命中"，换个文件系统顺序就换实现——打包不允许这种不确定。
//
// 优先级规则（写进 JSON 的 priority_rule 字段，可审计）：
//   models/glb/props/ = 100 > models/room/ = 90 > models/glb/* = 80 > models/* = 70
//   > 根层 = 60 > audio/ = 40 > 其它 = 50
//   同优先级比路径长度（短的优先），再比字典序 —— 结果与文件系统枚举顺序无关。

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for v in h {
        out.push_str(&format!("{v:08x}"));
    }
    out
}

fn volume_priority(rel: &str) -> i32 {
    let r = rel.replace('\\', "/");
    let r = r.trim_start_matches("./");
    if !r.contains('/') {
        // 根层：交付版（_pack_final_libs12）一直在用的 6 个顶层卷（char_akari / elaina_* / engine_home*），
        // 段数比 models/glb/chars 的烘焙副本更全（18 段 vs 15 段），必须继续优先。
        100
    } else if r.starts_with("models/glb/props/") {
        // 道具主目录：v1 打包一直取这份，_pack_v2g 里的 prop_bench/prop_book_stack 也是它。
        98
    } else if r.starts_with("models/glb/chars/") || r.starts_with("models/glb/journey/") {
        96
    } else if r.starts_with("models/room/") {
        90
    } else if r.starts_with("models/glb/refined/") {
        // 精修派生卷：与 creatures/nature/structures 同名时优先；但让位给 props/room/根层。
        85
    } else if r.starts_with("models/glb/nature/nature/") {
        // 同一源目录被重复烘焙出来的副本，垫底。
        70
    } else if r.starts_with("models/") {
        80
    } else if r.starts_with("audio/") {
        40
    } else {
        50
    }
}

#[derive(Clone)]
struct VolCand {
    rel: String,
    bytes: u64,
    segments: usize,
    sha256: String,
    priority: i32,
}

fn cmd_volume_index(args: &[String]) -> Result<(), CliError> {
    let kv = parse_kv(args)?;
    let bf_dir = kv
        .get("bf-dir")
        .ok_or_else(|| CliError("volume-index 需要 --bf-dir <目录>".into()))?
        .clone();
    let dir = PathBuf::from(&bf_dir);
    if !dir.is_dir() {
        return Err(CliError(format!("--bf-dir 不是目录: {bf_dir}")));
    }
    let out = kv
        .get("out")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("volume_index.json"));

    let mut files = Vec::new();
    collect_bf(&dir, &mut files)?;
    files.sort();
    println!("volume-index: 扫描 {} 个 .bf（递归）", files.len());

    let mut by_name: std::collections::BTreeMap<String, Vec<VolCand>> = std::collections::BTreeMap::new();
    let mut bad = 0usize;
    for p in &files {
        let rel = p
            .strip_prefix(&dir)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/");
        let name = p.file_stem().and_then(|s| s.to_str()).unwrap_or("vol").to_string();
        let data = match std::fs::read(p) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("WARN: 读 {} 失败: {e}", p.display());
                bad += 1;
                continue;
            }
        };
        let segs = match BfVolume::open(&p.to_string_lossy()) {
            Ok(v) => v.segments.len(),
            Err(e) => {
                eprintln!("WARN: 解析 {} 失败: {e}", p.display());
                bad += 1;
                continue;
            }
        };
        by_name.entry(name).or_default().push(VolCand {
            priority: volume_priority(&rel),
            rel,
            bytes: data.len() as u64,
            segments: segs,
            sha256: sha256_hex(&data),
        });
    }
    if bad > 0 {
        return Err(CliError(format!("{bad} 个卷读取/解析失败，索引未写")));
    }

    let mut volumes = Vec::new();
    let mut dup_names = 0usize;
    let mut chosen_bytes: u64 = 0;
    for (name, mut cands) in by_name {
        cands.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then(b.segments.cmp(&a.segments))
                .then(b.bytes.cmp(&a.bytes))
                .then(a.rel.cmp(&b.rel))
        });
        if cands.len() > 1 {
            dup_names += 1;
        }
        let chosen = &cands[0];
        chosen_bytes += chosen.bytes;
        let alternates: Vec<serde_json::Value> = cands[1..]
            .iter()
            .map(|c| {
                serde_json::json!({
                    "rel": c.rel, "bytes": c.bytes, "segments": c.segments,
                    "sha256": c.sha256, "priority": c.priority,
                    // 未收录副本：被优先级裁决掉，不进包（编辑器 Project 也不枚举它）
                    "chosen": false, "packed": false,
                })
            })
            .collect();
        volumes.push(serde_json::json!({
            "name": name,
            "rel": chosen.rel,
            "bytes": chosen.bytes,
            "segments": chosen.segments,
            "sha256": chosen.sha256,
            "priority": chosen.priority,
            "chosen": true,
            "packed": true,
            "alternates": alternates,
        }));
    }

    let total_all: u64 = files
        .iter()
        .map(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
        .sum();
    // 未收录副本 = 被优先级裁决掉的同名卷：它们仍在磁盘 assets\bf_v2 下，但不进包、Project 不枚举。
    let not_packed_files = files.len().saturating_sub(volumes.len());
    let not_packed_bytes = total_all.saturating_sub(chosen_bytes);
    let doc = serde_json::json!({
        "schema": "becf-volume-index/1",
        "tool": "bfasset volume-index",
        "root": bf_dir.replace('\\', "/"),
        "volume_files": files.len(),
        "logical_count": volumes.len(),
        "packed_count": volumes.len(),
        "duplicate_names": dup_names,
        "not_packed_files": not_packed_files,
        "not_packed_bytes": not_packed_bytes,
        "total_bytes_all": total_all,
        "chosen_bytes": chosen_bytes,
        "priority_rule": "root=100 > models/glb/props=98 > models/glb/chars|journey=96 > models/room=90 > models/glb/refined=85 > models/*=80 > models/glb/nature/nature=70 > other=50 > audio=40; tie -> more segments, then more bytes, then lexical rel",
        "volumes": volumes,
    });
    let txt = serde_json::to_string_pretty(&doc).map_err(|e| CliError(format!("JSON 序列化失败: {e}")))?;
    std::fs::write(&out, txt).map_err(|e| CliError(format!("写 {} 失败: {e}", out.display())))?;
    println!(
        "volume-index: {} 个文件 / {} 个逻辑卷（同名多份 {} 组），chosen 合计 {} B → {}",
        doc["volume_files"], doc["logical_count"], dup_names, chosen_bytes, out.display()
    );
    Ok(())
}

// ============================ scene-audit ============================

#[derive(Clone, Debug, Default)]
struct SceneRefRow {
    node: String,
    line: usize,
    reference: String,
    actual_segments: String,
    hit: bool,
    reason: String,
}

fn cmd_scene_audit(args: &[String]) -> Result<(), CliError> {
    let kv = parse_kv(args)?;
    let scene_path = kv
        .get("scene")
        .ok_or_else(|| CliError("scene-audit 需要 --scene <file.scene>".into()))?;
    let bf_dir = kv.get("bf-dir").map(PathBuf::from);
    let index_path = kv.get("index").map(PathBuf::from);
    let out_csv = kv.get("out").map(PathBuf::from);

    let mut index = if let Some(ip) = index_path {
        SegmentIndex::load(&ip).map_err(CliError)?
    } else if let Some(bd) = &bf_dir {
        let mut idx = SegmentIndex::new();
        if let Ok(rd) = std::fs::read_dir(bd) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("bf")).unwrap_or(false) {
                    if let Ok(vol) = BfVolume::open(&p.to_string_lossy()) {
                        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("vol").to_string();
                        let names: Vec<String> = vol.segments.iter().map(|s| s.name.clone()).collect();
                        idx.add_volume(stem, p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string(), names);
                    }
                }
            }
        }
        idx
    } else {
        return Err(CliError("scene-audit 需要 --bf-dir 或 --index".into()));
    };
    if let Some(aliases) = kv.get("alias") {
        for pair in aliases.split(',') {
            if let Some((a, b)) = pair.split_once('=') {
                index.add_alias(a.trim(), b.trim());
            }
        }
    }

    let text = std::fs::read_to_string(scene_path)
        .map_err(|e| CliError(format!("读场景 {scene_path} 失败: {e}")))?;

    let mut rows: Vec<SceneRefRow> = Vec::new();
    let mut cur_node = String::new();
    for (ln, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let toks: Vec<&str> = line.split_whitespace().collect();
        if toks.first() == Some(&"node") {
            cur_node = toks.get(1).unwrap_or(&"").to_string();
        } else if toks.first() == Some(&"model") {
            let reference = toks.get(1).copied().unwrap_or("").to_string();
            let (vol, seg) = match reference.split_once('#') {
                Some((v, s)) => (v, s),
                None => (reference.as_str(), ""),
            };
            let mut row = SceneRefRow {
                node: cur_node.clone(),
                line: ln + 1,
                reference: reference.clone(),
                ..Default::default()
            };
            match index.resolve(vol) {
                None => {
                    row.hit = false;
                    row.reason = format!(
                        "逻辑卷 '{vol}' 未在段索引中找到（未烘焙/卷名不一致/未加别名）"
                    );
                }
                Some((canon, vi)) => {
                    row.actual_segments = vi.segments.join(", ");
                    if seg.is_empty() || SegmentIndex::segment_exists(vi, seg) {
                        row.hit = true;
                        row.reason = if canon == vol {
                            "命中".into()
                        } else {
                            format!("命中（卷别名 {vol}→{canon}）")
                        };
                    } else {
                        row.hit = false;
                        row.reason = format!(
                            "段 '{seg}' 不存在于卷 {canon}（实际段：{}）；运行时不得静默回退盒体",
                            vi.segments.join(", ")
                        );
                    }
                }
            }
            rows.push(row);
        }
    }

    println!("场景引用审计：{scene_path}");
    println!("{:<28} {:<10} {:<8} {}", "引用", "节点:行", "命中", "原因/实际段", );
    for r in &rows {
        println!(
            "{:<28} {:<10} {:<8} {}",
            r.reference,
            format!("{}:{}", r.node, r.line),
            if r.hit { "YES" } else { "NO" },
            if r.hit { &r.reason } else { &r.reason }
        );
        if !r.hit {
            println!("    实际段: {}", r.actual_segments);
        }
    }
    let miss = rows.iter().filter(|r| !r.hit).count();
    println!("合计 {} 条 model 引用，未命中 {miss} 条。", rows.len());

    if let Some(out) = out_csv {
        let mut csv = String::new();
        csv.push_str("节点,行,场景引用,是否命中,失败原因,实际段\n");
        for r in &rows {
            csv.push_str(&[
                r.node.clone(),
                r.line.to_string(),
                r.reference.clone(),
                if r.hit { "yes" } else { "no" }.to_string(),
                r.reason.clone(),
                r.actual_segments.clone(),
            ].iter().map(|s| csv_escape(s)).collect::<Vec<_>>().join(","));
            csv.push('\n');
        }
        std::fs::write(&out, csv).map_err(|e| CliError(format!("写审计 CSV 失败: {e}")))?;
        println!("审计 CSV: {}", out.display());
    }

    // 有未命中时返回非 0，便于 CI/脚本拦截（但不 panic）。
    if miss > 0 {
        return Err(CliError(format!("{miss} 条场景 model 引用未命中")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(len: usize) -> (SegKind, String, Vec<u8>) {
        (SegKind::Model, "m".into(), vec![0u8; len])
    }

    #[test]
    fn greedy_split_respects_target_and_oversize_segment() {
        // 目标 100B：每段数据 64B（16 对齐）+ 段表 32B + 名称 1B ≈ 97B。
        // 第一段后再放会超 100，故每卷 1 段。
        let segs = vec![seg(64), seg(64), seg(64)];
        let vols = split_volumes(segs, 100);
        assert_eq!(vols.len(), 3);

        // 单段超过目标也独占一卷（无法再拆），不报错。
        let big = vec![seg(10_000), seg(10)];
        let vols = split_volumes(big, 100);
        assert_eq!(vols.len(), 2);
        assert_eq!(vols[0].len(), 1);
        assert_eq!(vols[1].len(), 1);

        // 空输入不产生卷。
        assert!(split_volumes(vec![], 100).is_empty());
    }
}

fn cmd_info(args: &[String]) -> Result<(), CliError> {
    let path = args
        .first()
        .ok_or_else(|| CliError("info 需要 <file.bf>".into()))?;
    let vol = BfVolume::open(path)
        .map_err(|e| CliError(format!("打开 {path} 失败: {e}")))?;

    println!("file: {path}");
    println!(
        "magic=BECFBF01 version={} flags=0x{:x} seg_count={} table_off={}",
        vol.version,
        vol.flags,
        vol.seg_count(),
        vol.table_off
    );
    println!(
        "{:<4} {:<8} {:<28} {:>12} {:>12} {:>10}  {}",
        "idx", "kind", "name", "offset", "len", "crc32", "crc"
    );
    for (i, s) in vol.segments.iter().enumerate() {
        let crc_ok = vol.segment_bytes(i).is_ok();
        println!(
            "{:<4} {:<8} {:<28} {:>12} {:>12} 0x{:08X}  {}",
            i,
            s.kind.as_str(),
            s.name,
            s.offset,
            s.len,
            s.crc32,
            if crc_ok { "OK" } else { "BAD" }
        );
    }

    let deps = vol.dependencies();
    if !deps.is_empty() {
        println!("dependencies: {}", deps.join(", "));
    }
    Ok(())
}
