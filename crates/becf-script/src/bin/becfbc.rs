//! `becfbc`：`.becf` 源码 → `.becfbc` BECF 字节码容器；
//! `becfbc --lib <src.becf> -o <out.becflib>` 编译 BECF 脚本库。
//!
//! 普通用法：`becfbc <in.becf> -o <out.becfbc> [--strip]`
//! 库用法：`becfbc --lib <in.becf> -o <out.becflib> [--name N] [--version V] [--abi A] [--strip] [--lib-dir D] [--dll] [--strict]`

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use becf_script::library::{
    encode_library, symbols_from_compiled, CliLibraryResolver, LIB_ABI,
};
use becf_script::{compile_library_source, CompileOptions};
use becf_script::js2becf::{
    dr_module_name_for_file, emit_module, parse_js, EmitOptions, TranspileOptions,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--from-js") {
        return run_js(&args);
    }
    if args.iter().any(|a| a == "--run") {
        return run_script(&args);
    }
    if args.first().map(|s| s == "--lib").unwrap_or(false) {
        return run_lib(&args[1..]);
    }

    let (input, output, strip) = match parse_args(&args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("becfbc: {e}");
            eprintln!("用法: becfbc <in.becf> -o <out.becfbc> [--strip]");
            return ExitCode::FAILURE;
        }
    };
    let source = match fs::read_to_string(&input) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("becfbc: 读取 {input} 失败: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut prog = match becf_script::compile_named(&source, &input) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("becfbc: {input}: {e}");
            }
            return ExitCode::FAILURE;
        }
    };
    // 可选：实跑初始化并把某个全局（如 PAL）导出为 JSON，供数值对拍。
    if let Some(gname) = arg_value(&args, "--run-dump") {
        let mut vm = becf_script::vm::Vm::new(&prog);
        let mut host = becf_script::js2becf::JsShimHost::new();
        if let Err(e) = vm.run_init(&prog, &mut host) {
            eprintln!("becfbc: run_init 失败: {e}");
            return ExitCode::FAILURE;
        }
        let v = vm.get_global(&prog, &gname);
        let json = becf_script::js2becf::value_to_json(&v);
        if let Some(jp) = arg_value(&args, "--json-out") {
            if let Some(parent) = std::path::Path::new(&jp).parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = fs::create_dir_all(parent);
                }
            }
            if let Err(e) = fs::write(&jp, format!("{json}\n")) {
                eprintln!("becfbc: 写入 {jp} 失败: {e}");
                return ExitCode::FAILURE;
            }
            println!("becfbc: 全局 {gname} -> {jp} ({} bytes)", json.len());
        } else {
            println!("{json}");
        }
    }

    // --strip：除丢弃源文件名/行号位置表（源映射）外，再删除从未被
    // Op::Const 引用的常量池项并重排索引（ArrayLit/MapLit 操作数是元素数，
    // 不是常量索引，故只需扫描 Const）。
    let consts_before = prog.consts.len();
    let pruned = if strip {
        prog.prune_unused_constants()
    } else {
        0
    };
    let consts_after = prog.consts.len();

    let bytes = match prog.to_bytes(strip) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("becfbc: 序列化失败: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(parent) = std::path::Path::new(&output).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                eprintln!("becfbc: 创建输出目录失败: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Err(e) = fs::write(&output, &bytes) {
        eprintln!("becfbc: 写入 {output} 失败: {e}");
        return ExitCode::FAILURE;
    }
    println!(
        "becfbc: {input} -> {output} ({} bytes{}, consts {consts_before}->{consts_after}, pruned={pruned})",
        bytes.len(),
        if strip { ", stripped" } else { "" }
    );
    ExitCode::SUCCESS
}

fn run_lib(args: &[String]) -> ExitCode {
    let parsed = match parse_lib_args(args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("becfbc: {e}");
            eprintln!("用法: becfbc --lib <src.becf> -o <out.becflib> [--name N] [--version V] [--abi A] [--strip] [--lib-dir D] [--dll] [--strict]");
            return ExitCode::FAILURE;
        }
    };

    let source = match fs::read_to_string(&parsed.input) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("becfbc: 读取 {} 失败: {e}", parsed.input);
            return ExitCode::FAILURE;
        }
    };

    let name = parsed.name.unwrap_or_else(|| {
        Path::new(&parsed.input)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("library")
            .to_string()
    });
    let version = parsed.version.unwrap_or_else(|| "1".to_string());
    let abi = parsed.abi.unwrap_or(LIB_ABI);
    let base = parsed
        .lib_dir
        .unwrap_or_else(|| std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| ".".into()));

    let mut resolver = CliLibraryResolver::new(&base, parsed.prefer_dll);
    let mut opts = CompileOptions::library(&name, &version, &parsed.input, abi);
    opts.resolver = Some(&mut resolver);
    opts.strip = parsed.strip;
    // 引擎宿主名由具体游戏注入；CLI 默认保留旧行为（未知调用登记为宿主）。
    opts.strict_unknown_calls = parsed.strict;

    let compiled = match compile_library_source(&source, opts) {
        Ok(v) => v,
        Err(errs) => {
            for e in errs {
                eprintln!("becfbc: {e}");
            }
            return ExitCode::FAILURE;
        }
    };

    let symbols = symbols_from_compiled(&compiled, &parsed.input);
    let imports = compiled
        .imports
        .iter()
        .map(|i| i.spec.clone())
        .collect::<Vec<_>>();
    let bytes = match encode_library(
        &name,
        &version,
        &source,
        &compiled.program,
        &imports,
        &symbols,
        parsed.strip,
    ) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("becfbc: 编码 BECFLIB 失败: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(parent) = Path::new(&parsed.output).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                eprintln!("becfbc: 创建输出目录失败: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Err(e) = fs::write(&parsed.output, &bytes) {
        eprintln!("becfbc: 写入 {} 失败: {e}", parsed.output);
        return ExitCode::FAILURE;
    }

    println!(
        "becfbc: {} -> {} ({} bytes, abi={abi}, symbols={}, imports={})",
        parsed.input,
        parsed.output,
        bytes.len(),
        symbols.len(),
        imports.len()
    );
    ExitCode::SUCCESS
}

/// `becfbc --from-js <in.js> -o <out.becf|out.becflib> [--lib] [--name dr.x] ...`
fn run_js(args: &[String]) -> ExitCode {
    let mut input = None;
    let mut output = None;
    let mut name = None;
    let mut version = Some("1".to_string());
    let mut abi = Some(LIB_ABI);
    let mut strip = false;
    let mut lib_dir = None;
    let mut prefer_dll = false;
    let mut strict = false;
    let mut as_lib = false;
    let mut data_only = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let next = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| format!("{a} 后缺少参数值"))
        };
        match a.as_str() {
            "--from-js" => {
                // 该开关本身不取值；输入由位置参数或紧随其后的路径给出。
                if let Some(v) = args.get(i + 1) {
                    if !v.starts_with('-') {
                        input = Some(v.clone());
                        i += 1;
                    }
                }
            }
            "--lib" => as_lib = true,
            "-o" | "--out" => output = Some(next(&mut i).unwrap_or_default()),
            "--name" => name = Some(next(&mut i).unwrap_or_default()),
            "--version" => version = Some(next(&mut i).unwrap_or_default()),
            "--abi" => abi = Some(next(&mut i).ok().and_then(|s| s.parse().ok()).unwrap_or(LIB_ABI)),
            "--lib-dir" => lib_dir = Some(next(&mut i).unwrap_or_default()),
            "--strip" => strip = true,
            "--dll" => prefer_dll = true,
            "--strict" => strict = true,
            "--data-only" => data_only = true,
            other if !other.starts_with('-') && input.is_none() => input = Some(other.to_string()),
            other => eprintln!("becfbc: 忽略未知参数 {other}"),
        }
        i += 1;
    }

    let input = match input {
        Some(v) => v,
        None => {
            eprintln!("becfbc: --from-js 缺少 <in.js>");
            return ExitCode::FAILURE;
        }
    };
    let output = match output {
        Some(v) => v,
        None => {
            eprintln!("becfbc: 缺少 -o <out>");
            return ExitCode::FAILURE;
        }
    };

    let source = match fs::read_to_string(&input) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("becfbc: 读取 {input} 失败: {e}");
            return ExitCode::FAILURE;
        }
    };

    let module_name = name
        .clone()
        .unwrap_or_else(|| dr_module_name_for_file(&input));

    let module = match parse_js(&source, &input) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("becfbc: {input}:{}:{}: JS 解析失败: {}", e.line, e.col, e.msg);
            return ExitCode::FAILURE;
        }
    };
    let opts = TranspileOptions {
        file: input.clone(),
        module_name: module_name.clone(),
        module_map: Default::default(),
        skip_unsupported: true,
        bundle: false,
        data_only,
    };
    let emit_opts = EmitOptions::from(&opts);
    let tr = match emit_module(&module, &emit_opts, &input) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("becfbc: {input}:{}:{}: 转译失败: {}", e.line, e.col, e.msg);
            return ExitCode::FAILURE;
        }
    };

    if !tr.gaps.is_empty() {
        eprintln!("becfbc: {input} 转译 GAP {} 条：", tr.gaps.len());
        for g in &tr.gaps {
            eprintln!("  - {g}");
        }
    }
    println!(
        "becfbc: JS->BECF {input} (module={module_name}, exports={}, imports={}, gaps={})",
        tr.exports.len(),
        tr.imports.len(),
        tr.gaps.len()
    );

    if !as_lib {
        if let Some(parent) = Path::new(&output).parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        if let Err(e) = fs::write(&output, &tr.becf) {
            eprintln!("becfbc: 写入 {output} 失败: {e}");
            return ExitCode::FAILURE;
        }
        println!("becfbc: 写出 BECF 源码 {output} ({} bytes)", tr.becf.len());
        return ExitCode::SUCCESS;
    }

    // --lib：把转译产物当库编译并编码为 BECFLIB。
    let version = version.unwrap_or_else(|| "1".into());
    let abi = abi.unwrap_or(LIB_ABI);
    let base = lib_dir.unwrap_or_else(|| {
        std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| ".".into())
    });
    let mut resolver = CliLibraryResolver::new(&base, prefer_dll);
    let mut copts = CompileOptions::library(&module_name, &version, &input, abi);
    copts.resolver = Some(&mut resolver);
    copts.strip = strip;
    copts.strict_unknown_calls = strict;

    let compiled = match compile_library_source(&tr.becf, copts) {
        Ok(v) => v,
        Err(errs) => {
            for e in errs {
                eprintln!("becfbc: {e}");
            }
            return ExitCode::FAILURE;
        }
    };
    let symbols = symbols_from_compiled(&compiled, &input);
    let imports = compiled.imports.iter().map(|i| i.spec.clone()).collect::<Vec<_>>();
    let bytes = match encode_library(
        &module_name,
        &version,
        &tr.becf,
        &compiled.program,
        &imports,
        &symbols,
        strip,
    ) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("becfbc: 编码 BECFLIB 失败: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(parent) = Path::new(&output).parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    if let Err(e) = fs::write(&output, &bytes) {
        eprintln!("becfbc: 写入 {output} 失败: {e}");
        return ExitCode::FAILURE;
    }
    println!(
        "becfbc: {} -> {} ({} bytes, abi={abi}, symbols={}, imports={})",
        input,
        output,
        bytes.len(),
        symbols.len(),
        imports.len()
    );
    ExitCode::SUCCESS
}

/// `becfbc --run <in.becf> [--lib-dir D] [--dll] [--call on:start]`
/// 用库解析器编译（合并跨库字节码），执行 init 与指定函数/事件，打印宿主日志与返回值。
fn run_script(args: &[String]) -> ExitCode {
    let mut input = None;
    let mut lib_dir = None;
    let mut prefer_dll = false;
    let mut call = "on:start".to_string();
    let mut name = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let next = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| format!("{a} 后缺少参数值"))
        };
        match a.as_str() {
            "--run" => {}
            "--lib-dir" => lib_dir = Some(next(&mut i).unwrap_or_default()),
            "--dll" => prefer_dll = true,
            "--call" => call = next(&mut i).unwrap_or_else(|_| "on:start".into()),
            "--name" => name = Some(next(&mut i).unwrap_or_default()),
            other if !other.starts_with('-') && input.is_none() => input = Some(other.to_string()),
            _ => {}
        }
        i += 1;
    }
    let input = match input {
        Some(v) => v,
        None => {
            eprintln!("becfbc: --run 缺少 <in.becf>");
            return ExitCode::FAILURE;
        }
    };
    let source = match fs::read_to_string(&input) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("becfbc: 读取 {input} 失败: {e}");
            return ExitCode::FAILURE;
        }
    };
    let base = lib_dir.unwrap_or_else(|| {
        std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| ".".into())
    });
    let lib_name = name.unwrap_or_else(|| {
        Path::new(&input)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("__main__")
            .to_string()
    });
    let mut resolver = CliLibraryResolver::new(&base, prefer_dll);
    let mut opts = CompileOptions::library(&lib_name, "1", &input, LIB_ABI);
    opts.resolver = Some(&mut resolver);
    opts.strict_unknown_calls = false;

    let compiled = match compile_library_source(&source, opts) {
        Ok(v) => v,
        Err(errs) => {
            for e in errs {
                eprintln!("becfbc: {e}");
            }
            return ExitCode::FAILURE;
        }
    };
    println!(
        "becfbc: 编译合并完成 {} (funcs={}, imports={}, exports={})",
        input,
        compiled.program.funcs.len(),
        compiled.imports.len(),
        compiled.exports.len()
    );

    let mut vm = becf_script::vm::Vm::new(&compiled.program);
    let mut host = becf_script::js2becf::JsShimHost::with_inner(Box::new(EchoHost));
    if let Err(e) = vm.run_init(&compiled.program, &mut host) {
        eprintln!("becfbc: run_init 失败: {e}");
        return ExitCode::FAILURE;
    }
    match vm.call_function(&compiled.program, &call, &[], &mut host) {
        Ok(Some(v)) => println!("becfbc: call {call} => {}", becf_script::js2becf::value_to_json(&v)),
        Ok(None) => println!("becfbc: 函数/事件 {call} 不存在（已执行 init）"),
        Err(e) => {
            eprintln!("becfbc: call {call} 运行错误: {e}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// `--run` 专用兜底宿主。
///
/// 引擎侧宿主函数（`terrain_*` / `weather_*` / `flag_*` …）在 CLI 里没有引擎实例，
/// 给不出真值。这里把「函数名 + 实参」回显成字符串，让验收 stdout 能证明库门面
/// 确实被调用、实参确实传到位。返回串固定带 `unimpl ` 前缀，避免被误读成真实结果。
struct EchoHost;

impl becf_script::vm::Host for EchoHost {
    fn call(&mut self, name: &str, args: &[becf_script::vm::Value]) -> becf_script::vm::Value {
        let mut s = String::from("unimpl ");
        s.push_str(name);
        s.push('(');
        for (i, a) in args.iter().enumerate() {
            if i > 0 {
                s.push_str(", ");
            }
            s.push_str(&becf_script::js2becf::value_to_json(a));
        }
        s.push(')');
        becf_script::vm::Value::Str(s)
    }
}

struct LibArgs {
    input: String,
    output: String,
    name: Option<String>,
    version: Option<String>,
    abi: Option<u32>,
    strip: bool,
    lib_dir: Option<String>,
    prefer_dll: bool,
    strict: bool,
}

fn parse_lib_args(args: &[String]) -> Result<LibArgs, String> {
    let mut input = None;
    let mut output = None;
    let mut name = None;
    let mut version = None;
    let mut abi = None;
    let mut strip = false;
    let mut lib_dir = None;
    let mut prefer_dll = false;
    let mut strict = false;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let next = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{arg} 后缺少参数值"))
        };
        match arg.as_str() {
            "--lib" => input = Some(next(&mut i)?),
            "-o" | "--out" => output = Some(next(&mut i)?),
            "--name" => name = Some(next(&mut i)?),
            "--version" => version = Some(next(&mut i)?),
            "--abi" => {
                abi = Some(
                    next(&mut i)?
                        .parse()
                        .map_err(|e: std::num::ParseIntError| e.to_string())?,
                )
            }
            "--lib-dir" => lib_dir = Some(next(&mut i)?),
            "--strip" => strip = true,
            "--dll" => prefer_dll = true,
            "--strict" => strict = true,
            other if !other.starts_with('-') && input.is_none() => input = Some(other.to_string()),
            other => return Err(format!("未知参数 {other}")),
        }
        i += 1;
    }

    Ok(LibArgs {
        input: input.ok_or_else(|| "缺少 --lib <src.becf>".to_string())?,
        output: output.ok_or_else(|| "缺少 -o <out.becflib>".to_string())?,
        name,
        version,
        abi,
        strip,
        lib_dir,
        prefer_dll,
        strict,
    })
}

/// 取 `--flag value` 形式的参数值（用于 --run-dump/--json-out）。
fn arg_value(args: &[String], flag: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            return args.get(i + 1).cloned();
        }
        i += 1;
    }
    None
}

fn parse_args(args: &[String]) -> Result<(String, String, bool), String> {
    if args.is_empty() {
        return Err("缺少输入文件".into());
    }
    let mut input = None;
    let mut output = None;
    let mut strip = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--out" => {
                i += 1;
                output = Some(args.get(i).ok_or("-o 后缺少输出路径")?.clone());
            }
            "--strip" => strip = true,
            "--run-dump" | "--json-out" => {
                i += 1; // 跳过其值（由 arg_value 单独读取）
            }
            other if !other.starts_with('-') && input.is_none() => {
                input = Some(other.to_string());
            }
            other => return Err(format!("未知参数 {other}")),
        }
        i += 1;
    }
    Ok((
        input.ok_or("缺少输入 .becf")?,
        output.ok_or("缺少 -o <out.becfbc>")?,
        strip,
    ))
}
