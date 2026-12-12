//! `pybec`：把开发期 `.py` 编译成发布期 `.pybe` 容器。
//!
//! 用法：`pybec <in.py> -o <out.pybe> [--abi cp311-x64] [--optimize 0|1|2] [--strip]`
//!
//! body 是 CPython 3.11 `compile(..., optimize=N)` + marshal 的 code object 字节；
//! 运行时用 `PyMarshal_ReadObjectFromString + PyEval_EvalCode` 执行，不再读 `.py`
//! 源码。ABI 标签默认 `cp311-x64`，与 pyflow 3.11 对齐。
//!
//! `--optimize 2`（默认）：去 assert 与 docstring；`--strip` 额外把
//! co_filename 替换为 `<pybe>`、清空行号表（co_linetable）、首行号置 1。
//! 不剥离局部变量名/参数名（关键字调用与 locals() 依赖，且 CPython 校验
//! varnames 数量），详见 `pyhost::marshal_source_ex`。

use std::fs;
use std::process::ExitCode;

use becf_script::container::build_pybe;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (input, output, abi, optimize, strip) = match parse_args(&args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("pybec: {e}");
            eprintln!(
                "用法: pybec <in.py> -o <out.pybe> [--abi cp311-x64] \
                 [--optimize 0|1|2] [--strip]"
            );
            return ExitCode::FAILURE;
        }
    };

    let source = match fs::read_to_string(&input) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("pybec: 读取 {input} 失败: {e}");
            return ExitCode::FAILURE;
        }
    };

    if abi.len() > 15 {
        eprintln!("pybec: ABI 标签最长 15 字节（16B 字段含 NUL）：{abi}");
        return ExitCode::FAILURE;
    }

    let file_label = std::path::Path::new(&input)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| input.clone());
    let body = match becf_script::pyhost::marshal_source_ex(
        &source,
        &file_label,
        optimize,
        strip,
    ) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("pybec: 编译 {input} 失败: {e}");
            return ExitCode::FAILURE;
        }
    };
    // source_sha256 仍是源码 SHA；body 是 marshal 字节码。
    let bytes = build_pybe(source.as_bytes(), &body, &abi);

    if let Some(parent) = std::path::Path::new(&output).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                eprintln!("pybec: 创建输出目录失败: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Err(e) = fs::write(&output, &bytes) {
        eprintln!("pybec: 写入 {output} 失败: {e}");
        return ExitCode::FAILURE;
    }

    println!(
        "pybec: {input} -> {output} ({} bytes, body={} bytes, abi={abi}, optimize={optimize}, strip={strip})",
        bytes.len(),
        body.len()
    );
    ExitCode::SUCCESS
}

fn parse_args(
    args: &[String],
) -> Result<(String, String, String, i32, bool), String> {
    if args.is_empty() {
        return Err("缺少输入文件".into());
    }
    let mut input = None;
    let mut output = None;
    let mut abi = "cp311-x64".to_string();
    let mut optimize: i32 = 2;
    let mut strip = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--out" => {
                i += 1;
                output = Some(
                    args.get(i)
                        .ok_or_else(|| "-o 后缺少输出路径".to_string())?
                        .clone(),
                );
            }
            "--abi" => {
                i += 1;
                abi = args
                    .get(i)
                    .ok_or_else(|| "--abi 后缺少标签".to_string())?
                    .clone();
            }
            "--optimize" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "--optimize 后缺少 0/1/2".to_string())?;
                optimize = v
                    .parse::<i32>()
                    .map_err(|_| format!("--optimize 只接受 0/1/2，收到 {v}"))?;
                if !(0..=2).contains(&optimize) {
                    return Err("--optimize 只接受 0/1/2".into());
                }
            }
            "--strip" => {
                strip = true;
            }
            "-h" | "--help" => {
                eprintln!(
                    "用法: pybec <in.py> -o <out.pybe> [--abi cp311-x64] \
                     [--optimize 0|1|2] [--strip]"
                );
                std::process::exit(0);
            }
            other if !other.starts_with('-') && input.is_none() => {
                input = Some(other.to_string());
            }
            other => return Err(format!("未知参数 {other}")),
        }
        i += 1;
    }
    let input = input.ok_or_else(|| "缺少输入 .py".to_string())?;
    let output = output.ok_or_else(|| "缺少 -o <out.pybe>".to_string())?;
    Ok((input, output, abi, optimize, strip))
}
