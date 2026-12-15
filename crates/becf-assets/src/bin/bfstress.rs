//! bfstress：批量模型解析压测。
//!
//! 用法：
//!   bfstress --glb-dir <dir> [--fbx-dir <dir>] [--out report.json]
//!
//! 递归扫描 .glb/.fbx/.obj，逐个真实解析，输出成功率、耗时、顶点/三角总数、
//! 失败原因分类。报告 JSON 同时落盘，供 docs/port/C-资产管线.md 引用。

use becf_assets::{load_model_file, AssetError};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Serialize)]
struct FileResult {
    path: String,
    ext: String,
    ok: bool,
    meshes: usize,
    verts: usize,
    tris: usize,
    ms: f64,
    category: String,
    error: String,
}

#[derive(Serialize, Default)]
struct Summary {
    total: usize,
    ok: usize,
    failed: usize,
    total_verts: usize,
    total_tris: usize,
    total_ms: f64,
    avg_ms: f64,
    by_category: std::collections::BTreeMap<String, usize>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut glb_dir = None;
    let mut fbx_dir = None;
    let mut obj_dir = None;
    let mut out = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--glb-dir" => {
                glb_dir = args.get(i + 1).cloned();
                i += 2;
            }
            "--fbx-dir" => {
                fbx_dir = args.get(i + 1).cloned();
                i += 2;
            }
            "--obj-dir" => {
                obj_dir = args.get(i + 1).cloned();
                i += 2;
            }
            "--out" => {
                out = args.get(i + 1).cloned();
                i += 2;
            }
            other => {
                eprintln!("未知参数 {other}");
                std::process::exit(2);
            }
        }
    }

    let mut files: Vec<PathBuf> = Vec::new();
    for d in [glb_dir, fbx_dir, obj_dir].into_iter().flatten() {
        collect_files(Path::new(&d), &mut files);
    }
    files.sort();

    let mut results = Vec::new();
    let mut summary = Summary::default();

    for path in &files {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "glb" | "fbx" | "obj") {
            continue;
        }
        summary.total += 1;
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                summary.failed += 1;
                *summary.by_category.entry("io".into()).or_default() += 1;
                results.push(FileResult {
                    path: path.display().to_string(),
                    ext,
                    ok: false,
                    meshes: 0,
                    verts: 0,
                    tris: 0,
                    ms: 0.0,
                    category: "io".into(),
                    error: e.to_string(),
                });
                continue;
            }
        };

        let t0 = Instant::now();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            load_model_file(&path.to_string_lossy(), &bytes)
        }));
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        summary.total_ms += ms;
        let outcome = match outcome {
            Ok(r) => r,
            Err(_) => Err(AssetError::Format(
                "解析过程 panic（已被压测工具捕获，未中断批量）".into(),
            )),
        };

        match outcome {
            Ok(meshes) => {
                summary.ok += 1;
                let verts: usize = meshes.iter().map(|m| m.positions.len()).sum();
                let tris: usize = meshes.iter().map(|m| m.triangle_count()).sum();
                summary.total_verts += verts;
                summary.total_tris += tris;
                println!(
                    "OK   {:<70} m={:<3} v={:<8} t={:<8} {:.1}ms",
                    short(&path),
                    meshes.len(),
                    verts,
                    tris,
                    ms
                );
                results.push(FileResult {
                    path: path.display().to_string(),
                    ext,
                    ok: true,
                    meshes: meshes.len(),
                    verts,
                    tris,
                    ms,
                    category: "ok".into(),
                    error: String::new(),
                });
            }
            Err(e) => {
                summary.failed += 1;
                let cat = classify(&e.to_string());
                *summary.by_category.entry(cat.clone()).or_default() += 1;
                println!(
                    "FAIL [{cat:<10}] {:<60} {:.1}ms  {}",
                    short(&path),
                    ms,
                    e
                );
                results.push(FileResult {
                    path: path.display().to_string(),
                    ext,
                    ok: false,
                    meshes: 0,
                    verts: 0,
                    tris: 0,
                    ms,
                    category: cat,
                    error: e.to_string(),
                });
            }
        }
    }

    summary.avg_ms = if summary.total > 0 {
        summary.total_ms / summary.total as f64
    } else {
        0.0
    };

    println!("\n==== 汇总 ====");
    println!(
        "总数 {}  成功 {} ({:.1}%)  失败 {}",
        summary.total,
        summary.ok,
        if summary.total > 0 {
            summary.ok as f64 * 100.0 / summary.total as f64
        } else {
            0.0
        },
        summary.failed
    );
    println!(
        "顶点 {}  三角 {}  总耗时 {:.1}ms  平均 {:.2}ms/文件",
        summary.total_verts, summary.total_tris, summary.total_ms, summary.avg_ms
    );
    for (k, v) in &summary.by_category {
        println!("  分类 {k}: {v}");
    }

    if let Some(out) = out {
        let report = serde_json::json!({
            "summary": summary,
            "files": results,
        });
        if let Err(e) = std::fs::write(&out, serde_json::to_string_pretty(&report).unwrap()) {
            eprintln!("写报告 {out} 失败: {e}");
            std::process::exit(1);
        }
        println!("报告已写 {out}");
    }
}

fn classify(err: &str) -> String {
    let l = err.to_ascii_lowercase();
    if l.contains("panic") {
        "panic".into()
    } else if l.contains("unsupported") {
        "unsupported".into()
    } else if l.contains("format") || l.contains("截断") || l.contains("越界") || l.contains("magic") {
        "format".into()
    } else if l.contains("io:") || l.contains("读取") {
        "io".into()
    } else {
        "other".into()
    }
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        eprintln!("跳过不可读目录: {}", dir.display());
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_files(&p, out);
        } else if p
            .extension()
            .and_then(|x| x.to_str())
            .map(|x| matches!(x.to_ascii_lowercase().as_str(), "glb" | "fbx" | "obj"))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
}

fn short(p: &Path) -> String {
    let s = p.to_string_lossy();
    if s.len() > 68 {
        format!("...{}", &s[s.len() - 65..])
    } else {
        s.into_owned()
    }
}
