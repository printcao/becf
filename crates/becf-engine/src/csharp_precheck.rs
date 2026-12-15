//! 打包前的 C# 预编译闸（2026-12-13）。
//!
//! 目的（用户口径）：打包前先把项目里的 `.cs` 全部用 csc 编一遍，错误带**文件/行号**
//! 直接失败，而不是等到运行期才崩。
//!
//! 复用 `becf_script` 的 C# 后端（csc 探测、缓存、CS 码解析），不另写一套编译器。
//! 入口：`mainstream.dll` 的 `--precompile-csharp <项目目录>` → 本模块 → 退出码 0/2。

use std::path::{Path, PathBuf};

use becf_script::backend::BackendError;

/// 一个 C# 脚本的编译结果。
pub struct Checked {
    pub path: PathBuf,
    pub ok: bool,
    /// 每行 `文件:行:列 消息`（ok=false 时非空）。
    pub errors: Vec<String>,
}

/// 扫描项目下所有 `.cs`（跳过 `target`、`art\target*`、`dist*`、`.git`），逐个编译。
pub fn check_project(project: &Path) -> Result<Vec<Checked>, String> {
    let mut files = Vec::new();
    collect(project, &mut files, 0)?;
    files.sort();
    if files.is_empty() {
        return Err(format!(
            "项目里没有 .cs 脚本：{}（scripts 目录为空？）",
            project.display()
        ));
    }
    let reg = becf_script::backend::BackendRegistry::new();
    let mut out = Vec::new();
    for f in files {
        let src = std::fs::read_to_string(&f)
            .map_err(|e| format!("读 {} 失败：{e}", f.display()))?;
        let display = f.display().to_string();
        let res = reg.compile_named_for("cs", &src, &display);
        let mut errors = Vec::new();
        let ok = match res {
            Ok(_) => true,
            Err(e) => {
                errors.push(format_error(&f, &e));
                false
            }
        };
        out.push(Checked {
            path: f,
            ok,
            errors,
        });
    }
    Ok(out)
}

/// 把后端错误格式化成 `文件:行:列 消息`（C# 编译错误优先用这个）。
pub fn format_error(path: &Path, err: &BackendError) -> String {
    match err {
        BackendError::Compile {
            line,
            col,
            msg,
            backend,
        } => format!(
            "{}:{line}:{col} [{backend}] {msg}",
            path.display()
        ),
        other => format!("{}: {other}", path.display()),
    }
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) -> Result<(), String> {
    if depth > 8 {
        return Ok(());
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return Ok(()),
    };
    for e in rd.flatten() {
        let p = e.path();
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or_default();
        if p.is_dir() {
            if matches!(name, "target" | "target_ed" | "target-comp" | ".git" | "logs" | "cscache")
                || name.starts_with("dist")
                || name.starts_with("target")
            {
                continue;
            }
            collect(&p, out, depth + 1)?;
        } else if p.extension().and_then(|s| s.to_str()) == Some("cs") {
            out.push(p);
        }
    }
    Ok(())
}

/// CLI 入口：打印每个文件的结论，返回进程退出码。
pub fn run_cli(project: &Path) -> i32 {
    let checked = match check_project(project) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[csharp-precheck] {e}");
            return 2;
        }
    };
    report(&checked, "全项目")
}

/// 只编译**指定清单**（打包用：main_scene 引用闭包里的脚本）。
/// 清单里不存在的文件 → 直接算失败（引用悬空比编译错误更该在打包前炸）。
pub fn check_list(project: &Path, rels: &[String]) -> Result<Vec<Checked>, String> {
    let reg = becf_script::backend::BackendRegistry::new();
    let mut out = Vec::new();
    for rel in rels {
        let f = project.join(rel);
        if !f.is_file() {
            out.push(Checked {
                path: f.clone(),
                ok: false,
                errors: vec![format!("{}: 脚本不存在（闭包引用悬空）", f.display())],
            });
            continue;
        }
        let src = std::fs::read_to_string(&f)
            .map_err(|e| format!("读 {} 失败：{e}", f.display()))?;
        let display = f.display().to_string();
        let mut errors = Vec::new();
        let ok = match reg.compile_named_for("cs", &src, &display) {
            Ok(_) => true,
            Err(e) => {
                errors.push(format_error(&f, &e));
                false
            }
        };
        out.push(Checked { path: f, ok, errors });
    }
    Ok(out)
}

/// 预编译打包结果：源 `.cs` → 包内 `.dll`。
pub struct Packed {
    pub source: PathBuf,
    pub dll: PathBuf,
    pub events: Vec<String>,
}

/// 把清单里的 `.cs` 编成 DLL 并复制到 `out_root`（保持相对目录，扩展名换成 `.dll`）。
/// 正式包随后只保留 DLL，删除 `.cs`；运行期由 `CSharpBackend::load_compiled` 装载。
pub fn pack_list(project: &Path, rels: &[String], out_root: &Path) -> Result<Vec<Packed>, String> {
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for rel in rels {
        let src = project.join(rel);
        if !src.is_file() {
            errors.push(format!("{}: 脚本不存在（闭包引用悬空）", src.display()));
            continue;
        }
        let source = std::fs::read_to_string(&src)
            .map_err(|e| format!("读 {} 失败：{e}", src.display()))?;
        let display = src.display().to_string();
        let compiled = match becf_script::csharp::compile_source(&source, &display) {
            Ok(c) => c,
            Err(e) => {
                errors.push(format_error(&src, &e));
                continue;
            }
        };
        let dll_rel = Path::new(rel).with_extension("dll");
        let dst = out_root.join(&dll_rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 {} 失败：{e}", parent.display()))?;
        }
        std::fs::copy(&compiled.dll, &dst)
            .map_err(|e| format!("复制预编译 DLL 到 {} 失败：{e}", dst.display()))?;
        let events = becf_script::csharp::event_names(&source);
        out.push(Packed {
            source: src,
            dll: dst,
            events,
        });
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    Ok(out)
}

/// CLI：`--pack-csharp-list <清单 json>`。
/// 清单：`{ "project":"<项目根>", "out":"<包 staging 根>", "files":["scripts/a.cs"] }`。
pub fn run_cli_pack_list(list_json: &Path) -> i32 {
    let text = match std::fs::read_to_string(list_json) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[csharp-pack] 读清单失败 {}：{e}", list_json.display());
            return 2;
        }
    };
    let v = match crate::editor_assetdb::parse_json(&text) {
        Some(v) => v,
        None => {
            eprintln!("[csharp-pack] 清单不是合法 JSON：{}", list_json.display());
            return 2;
        }
    };
    let project = v
        .get("project")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let out_root = v
        .get("out")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    if project.is_empty() || out_root.is_empty() {
        eprintln!("[csharp-pack] 清单缺少 project 或 out");
        return 2;
    }
    let files: Vec<String> = v
        .get("files")
        .and_then(|f| f.as_arr())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    match pack_list(Path::new(&project), &files, Path::new(&out_root)) {
        Ok(packed) => {
            for p in &packed {
                println!(
                    "[csharp-pack] OK   {} -> {} (events={})",
                    p.source.display(),
                    p.dll.display(),
                    p.events.len()
                );
            }
            println!("[csharp-pack] 通过：{} 个 C# 脚本已预编译", packed.len());
            0
        }
        Err(e) => {
            for line in e.lines() {
                eprintln!("[csharp-pack] ERR  {line}");
            }
            2
        }
    }
}

/// CLI：`--precompile-csharp-list <清单 json>`。
/// 清单：`{ "project": "<项目根>", "files": ["scripts/a.cs", ...] }`（相对项目根）。
pub fn run_cli_list(list_json: &Path) -> i32 {
    let text = match std::fs::read_to_string(list_json) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[csharp-precheck] 读清单失败 {}：{e}", list_json.display());
            return 2;
        }
    };
    let v = match crate::editor_assetdb::parse_json(&text) {
        Some(v) => v,
        None => {
            eprintln!("[csharp-precheck] 清单不是合法 JSON：{}", list_json.display());
            return 2;
        }
    };
    let project = v
        .get("project")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    if project.is_empty() {
        eprintln!("[csharp-precheck] 清单缺少 project");
        return 2;
    }
    let files: Vec<String> = v
        .get("files")
        .and_then(|f| f.as_arr())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let checked = match check_list(Path::new(&project), &files) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[csharp-precheck] {e}");
            return 2;
        }
    };
    report(&checked, "闭包")
}

fn report(checked: &[Checked], scope: &str) -> i32 {
    let mut failed = 0usize;
    for c in checked {
        if c.ok {
            println!("[csharp-precheck] OK   {}", c.path.display());
        } else {
            failed += 1;
            for line in &c.errors {
                eprintln!("[csharp-precheck] ERR  {line}");
            }
        }
    }
    if failed > 0 {
        eprintln!(
            "[csharp-precheck] 失败：{failed}/{} 个 C# 脚本编译不通过（{scope}）",
            checked.len()
        );
        2
    } else {
        println!(
            "[csharp-precheck] 通过：{} 个 C# 脚本（{scope}）",
            checked.len()
        );
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_cs_and_skips_target_dirs() {
        let dir = std::env::temp_dir().join(format!("becf_cscheck_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("scripts/a.cs"), "public static class A { }").unwrap();
        std::fs::write(dir.join("target/b.cs"), "public static class B { }").unwrap();
        let mut files = Vec::new();
        collect(&dir, &mut files, 0).unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(files[0].ends_with("scripts/a.cs"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
