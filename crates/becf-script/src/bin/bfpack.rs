//! `bfpack`：
//! 1. `bfpack --libs <a.becflib> <b.becflib> ... -o <libs.bin>`：打包 BECF 脚本库。
//! 2. 旧用法 `bfpack <becfbc> <luabe> <pybe> -o <out.bfpk>`：统一发布包。

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use becf_script::bundle::{
    build, encode_manifest, ModuleInfo, KIND_BECF, KIND_LUA, KIND_MANIFEST, KIND_PY,
};
use becf_script::container::sha256_hex;
use becf_script::library::{decode_library, pack_libraries};
use becf_script::{
    build_package, compile_source_file, embed_package_file, host_descriptor, parse_files_list,
    parse_package, read_tail, strip_package_file,
};

fn file_stem(p: &str) -> String {
    Path::new(p)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("module")
        .to_string()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // 全脚本内嵌 mainstream.dll 尾块（BECFPKG1 + BECFSCR1）。
    match args.first().map(String::as_str) {
        Some("embed-scripts") => return cmd_embed_scripts(&args[1..]),
        Some("inspect-scripts") => return cmd_inspect_scripts(&args[1..]),
        Some("strip-scripts") => return cmd_strip_scripts(&args[1..]),
        _ => {}
    }

    if args.first().map(|s| s == "--libs").unwrap_or(false) {
        return run_libs(&args[1..]);
    }

    // 位置参数：<becfbc> <luabe> <pybe>；选项：-o/--out、--manifest、
    // --manifest-json <path>、--names <becf>,<lua>,<py>。
    let mut positional: Vec<String> = Vec::new();
    let mut out: Option<String> = None;
    let mut with_manifest = false;
    let mut manifest_json: Option<String> = None;
    let mut names: Option<[String; 3]> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--out" => {
                i += 1;
                out = args.get(i).cloned();
            }
            "--manifest" => with_manifest = true,
            "--manifest-json" => {
                i += 1;
                manifest_json = args.get(i).cloned();
            }
            "--names" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    let parts: Vec<String> = v.split(',').map(str::to_string).collect();
                    if parts.len() == 3 {
                        names = Some([
                            parts[0].clone(),
                            parts[1].clone(),
                            parts[2].clone(),
                        ]);
                    } else {
                        eprintln!("bfpack: --names 需要 3 个逗号分隔名称");
                        return ExitCode::FAILURE;
                    }
                }
            }
            other if !other.starts_with('-') => positional.push(other.to_string()),
            other => {
                eprintln!("bfpack: 未知参数 {other}");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    if positional.len() < 3 || out.is_none() {
        eprintln!("用法: bfpack <becfbc> <luabe> <pybe> -o <out.bfpk> [--manifest]");
        eprintln!("      [--manifest-json <manifest.json>] [--names b,l,p]");
        eprintln!("      bfpack --libs <a.becflib> <b.becflib> ... -o <libs.bin>");
        return ExitCode::FAILURE;
    }
    let becf = &positional[0];
    let lua = &positional[1];
    let py = &positional[2];
    let out = out.unwrap();

    let read = |p: &str| match fs::read(p) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("bfpack: 读取 {p} 失败: {e}");
            std::process::exit(2);
        }
    };
    let becf_b = read(becf);
    let lua_b = read(lua);
    let py_b = read(py);

    let becf_name = names
        .as_ref()
        .map(|n| n[0].clone())
        .unwrap_or_else(|| format!("becf.{}", file_stem(becf)));
    let lua_name = names
        .as_ref()
        .map(|n| n[1].clone())
        .unwrap_or_else(|| format!("lua.{}", file_stem(lua)));
    let py_name = names
        .as_ref()
        .map(|n| n[2].clone())
        .unwrap_or_else(|| format!("py.{}", file_stem(py)));

    let mut segments: Vec<(u32, &[u8])> = vec![
        (KIND_BECF, &becf_b),
        (KIND_LUA, &lua_b),
        (KIND_PY, &py_b),
    ];

    let mut manifest_bytes: Option<Vec<u8>> = None;
    if with_manifest {
        let modules = vec![
            ModuleInfo {
                name: becf_name.clone(),
                kind: "becf".into(),
                order: 0,
                deps: vec![],
                sha256: sha256_hex(&becf_b),
                bytes: becf_b.len() as u64,
            },
            ModuleInfo {
                name: lua_name.clone(),
                kind: "lua".into(),
                order: 1,
                deps: vec![becf_name.clone()],
                sha256: sha256_hex(&lua_b),
                bytes: lua_b.len() as u64,
            },
            ModuleInfo {
                name: py_name.clone(),
                kind: "py".into(),
                order: 2,
                deps: vec![becf_name.clone()],
                sha256: sha256_hex(&py_b),
                bytes: py_b.len() as u64,
            },
        ];
        let manifest = encode_manifest(&modules);
        if let Some(json_path) = &manifest_json {
            let json = modules_to_json(&modules);
            if let Some(parent) = Path::new(json_path).parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = fs::create_dir_all(parent);
                }
            }
            if let Err(e) = fs::write(json_path, json) {
                eprintln!("bfpack: 写入 manifest JSON {json_path} 失败: {e}");
                return ExitCode::FAILURE;
            }
        }
        manifest_bytes = Some(manifest);
    }
    if let Some(m) = &manifest_bytes {
        segments.push((KIND_MANIFEST, m));
    }

    let packed = build(&segments);
    if let Some(parent) = std::path::Path::new(&out).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                eprintln!("bfpack: 创建输出目录失败: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Err(e) = fs::write(&out, &packed) {
        eprintln!("bfpack: 写入 {out} 失败: {e}");
        return ExitCode::FAILURE;
    }
    println!(
        "bfpack: {becf} + {lua} + {py} -> {out} ({} bytes; raw {} bytes; manifest={})",
        packed.len(),
        becf_b.len() + lua_b.len() + py_b.len(),
        if manifest_bytes.is_some() { "yes" } else { "no" }
    );
    ExitCode::SUCCESS
}

/// 手写 JSON（字段均为受控字符：名称/十六进制/数字），避免引入 serde 依赖。
fn modules_to_json(modules: &[ModuleInfo]) -> String {
    let mut s = String::from("{\n  \"format\": \"becf-manifest/1\",\n  \"modules\": [\n");
    for (i, m) in modules.iter().enumerate() {
        let deps = m
            .deps
            .iter()
            .map(|d| format!("\"{d}\""))
            .collect::<Vec<_>>()
            .join(", ");
        s.push_str(&format!(
            "    {{\"name\":\"{}\",\"kind\":\"{}\",\"order\":{},\"deps\":[{}],\"sha256\":\"{}\",\"bytes\":{}}}",
            m.name, m.kind, m.order, deps, m.sha256, m.bytes
        ));
        s.push_str(if i + 1 == modules.len() { "\n" } else { ",\n" });
    }
    s.push_str("  ]\n}\n");
    s
}

fn run_libs(args: &[String]) -> ExitCode {
    let mut inputs = Vec::new();
    let mut output = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--out" => {
                i += 1;
                output = args.get(i).cloned();
            }
            other if !other.starts_with('-') => inputs.push(other.to_string()),
            other => {
                eprintln!("bfpack: 未知参数 {other}");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }
    let Some(output) = output else {
        eprintln!("bfpack: 缺少 -o <libs.bin>");
        return ExitCode::FAILURE;
    };
    if inputs.is_empty() {
        eprintln!("bfpack: 至少需要一个 .becflib 输入");
        return ExitCode::FAILURE;
    }

    let mut libs = Vec::new();
    for path in &inputs {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("bfpack: 读取 {path} 失败: {e}");
                return ExitCode::FAILURE;
            }
        };
        let lib = match decode_library(&bytes) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("bfpack: {path} 不是有效 BECFLIB：{e}");
                return ExitCode::FAILURE;
            }
        };
        println!(
            "bfpack: 收录 {} abi={} symbols={} bytes={}",
            lib.manifest.name,
            lib.manifest.abi(),
            lib.manifest.symbols.len(),
            bytes.len()
        );
        libs.push((lib.manifest.name.clone(), bytes));
    }

    let packed = pack_libraries(&libs);
    if let Some(parent) = Path::new(&output).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                eprintln!("bfpack: 创建输出目录失败: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Err(e) = fs::write(&output, &packed) {
        eprintln!("bfpack: 写入 {output} 失败: {e}");
        return ExitCode::FAILURE;
    }
    println!("bfpack: {} 个库 -> {output} ({} bytes)", libs.len(), packed.len());
    ExitCode::SUCCESS
}

// ===================== BECFPKG1 / BECFSCR1 脚本内嵌 =====================

/// 解析 `--key value` 与 `--key=value`；返回 (键, 值) 列表。
fn parse_kv_args(args: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(eq) = a.find('=') {
            let (k, v) = a.split_at(eq);
            out.push((k.trim_start_matches('-').to_string(), v[1..].to_string()));
            i += 1;
        } else if a.starts_with("--") {
            let key = a.trim_start_matches('-').to_string();
            let val = args
                .get(i + 1)
                .filter(|v| !v.starts_with("--"))
                .cloned()
                .ok_or_else(|| format!("参数 --{key} 缺少值"))?;
            out.push((key, val));
            i += 2;
        } else {
            return Err(format!("无法识别的参数：{a}"));
        }
    }
    Ok(out)
}

fn opt_value(kv: &[(String, String)], key: &str) -> Option<String> {
    kv.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

fn cmd_embed_scripts(args: &[String]) -> ExitCode {
    let kv = match parse_kv_args(args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("bfpack embed-scripts: {e}");
            eprintln!("用法: bfpack embed-scripts --project <P> --files <list.json> --dll <mainstream.dll>");
            return ExitCode::FAILURE;
        }
    };
    let project = match opt_value(&kv, "project") {
        Some(p) => p,
        None => {
            eprintln!("bfpack embed-scripts: 缺少 --project <项目根目录>");
            return ExitCode::FAILURE;
        }
    };
    let files_path = match opt_value(&kv, "files") {
        Some(p) => p,
        None => {
            eprintln!("bfpack embed-scripts: 缺少 --files <list.json>");
            return ExitCode::FAILURE;
        }
    };
    let dll_path = match opt_value(&kv, "dll") {
        Some(p) => p,
        None => {
            eprintln!("bfpack embed-scripts: 缺少 --dll <mainstream.dll>");
            return ExitCode::FAILURE;
        }
    };

    let list_text = match fs::read_to_string(&files_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("bfpack embed-scripts: 读取清单 {files_path} 失败：{e}");
            return ExitCode::FAILURE;
        }
    };
    let rels = match parse_files_list(&list_text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("bfpack embed-scripts: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut entries = Vec::with_capacity(rels.len());
    let mut payload_bytes = 0u64;
    for rel in &rels {
        match compile_source_file(Path::new(&project), rel) {
            Ok(entry) => {
                payload_bytes += entry.bytes.len() as u64;
                println!(
                    "[scripts] compile path={} lang={} artifact={} bytes={}",
                    entry.path,
                    entry.lang.as_str(),
                    entry.lang.artifact(),
                    entry.bytes.len()
                );
                entries.push(entry);
            }
            Err(e) => {
                eprintln!("bfpack embed-scripts: 编译失败 {rel}: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    let package = match build_package(&entries) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("bfpack embed-scripts: 打包失败：{e}");
            return ExitCode::FAILURE;
        }
    };

    let (total, replaced) = match embed_package_file(Path::new(&dll_path), &package) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("bfpack embed-scripts: 写入尾块失败：{e}");
            return ExitCode::FAILURE;
        }
    };

    // 契约行：[scripts] embedded=N bytes=B host=...
    println!(
        "[scripts] embedded={} bytes={} host={}",
        entries.len(),
        payload_bytes,
        host_descriptor()
    );
    println!(
        "[scripts] package={} dll={} replaced_old_tail={} dll={}",
        package.len(),
        total,
        replaced,
        dll_path
    );
    ExitCode::SUCCESS
}

fn cmd_inspect_scripts(args: &[String]) -> ExitCode {
    let mut dll_path: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--dll" => {
                i += 1;
                dll_path = args.get(i).cloned();
            }
            other if !other.starts_with('-') => dll_path = Some(other.to_string()),
            other => {
                eprintln!("bfpack inspect-scripts: 未知参数 {other}");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }
    let Some(dll_path) = dll_path else {
        eprintln!("用法: bfpack inspect-scripts <mainstream.dll> [--json]");
        return ExitCode::FAILURE;
    };

    let data = match fs::read(&dll_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("bfpack inspect-scripts: 读取 {dll_path} 失败：{e}");
            return ExitCode::FAILURE;
        }
    };
    let tail = match read_tail(&data) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("bfpack inspect-scripts: {e}");
            return ExitCode::FAILURE;
        }
    };
    let Some(pkg_bytes) = tail else {
        println!("[scripts] inspect dll={dll_path} entries=0 tail=none");
        return ExitCode::SUCCESS;
    };
    let pkg = match parse_package(&pkg_bytes) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("bfpack inspect-scripts: 尾块包解析失败：{e}");
            return ExitCode::FAILURE;
        }
    };

    if as_json {
        println!("{}", pkg.manifest_text());
        return ExitCode::SUCCESS;
    }

    println!(
        "[scripts] inspect dll={dll_path} entries={} package={} payload={}",
        pkg.entries.len(),
        pkg.len(),
        pkg.payload_bytes()
    );
    for e in &pkg.entries {
        println!(
            "[scripts] entry path={} lang={} artifact={} bytes={}",
            e.path, e.lang, e.artifact, e.len
        );
    }
    ExitCode::SUCCESS
}

fn cmd_strip_scripts(args: &[String]) -> ExitCode {
    let kv = match parse_kv_args(args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("bfpack strip-scripts: {e}");
            return ExitCode::FAILURE;
        }
    };
    let Some(dll_path) = opt_value(&kv, "dll") else {
        eprintln!("用法: bfpack strip-scripts --dll <mainstream.dll>");
        return ExitCode::FAILURE;
    };
    match strip_package_file(Path::new(&dll_path)) {
        Ok(removed) => {
            println!("[scripts] stripped dll={dll_path} removed={removed}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("bfpack strip-scripts: {e}");
            ExitCode::FAILURE
        }
    }
}
