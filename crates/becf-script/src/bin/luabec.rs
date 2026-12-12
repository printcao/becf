//! `luabec`：把开发期 `.lua` 打包成发布期 `.luabe` 容器。
//!
//! 用法：`luabec <in.lua> -o <out.luabe> [--strip]`
//!
//! 当前为**纯 Rust 回退路径**：body 存放 Lua 源码载荷并置 `flags bit1`
//! （SUBSET），并非标准 Lua 5.4 `string.dump` 字节码；运行时解码与
//! CRC/SHA/版本校验均为真实实现。接入 mlua/lua-src 后，body 替换为
//! `string.dump` 产物并清除 bit1。

use std::fs;
use std::process::ExitCode;

use becf_script::container::{build_luabe, luabe_flags};
use mlua::{Function, Lua};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (input, output, strip) = match parse_args(&args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("luabec: {e}");
            eprintln!("用法: luabec <in.lua> -o <out.luabe> [--strip]");
            return ExitCode::FAILURE;
        }
    };

    let source = match fs::read_to_string(&input) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("luabec: 读取 {input} 失败: {e}");
            return ExitCode::FAILURE;
        }
    };

    // 真 Lua 5.4 字节码：编译 chunk 后 string.dump；--strip 同时剥调试信息。
    let lua = Lua::new();
    let func: Function = match lua.load(&source).set_name(input.clone()).into_function() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("luabec: 编译 {input} 失败: {e}");
            return ExitCode::FAILURE;
        }
    };
    let dump: mlua::String = match lua.globals().get::<mlua::Table>("string").and_then(|string| {
        string.get::<Function>("dump")
    }).and_then(|dump| dump.call((func, strip))) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("luabec: string.dump 失败: {e}");
            return ExitCode::FAILURE;
        }
    };
    let body = dump.as_bytes();
    let mut flags = 0;
    if strip {
        flags |= luabe_flags::STRIPPED;
    }
    let bytes = build_luabe(source.as_bytes(), body.as_ref(), flags);

    if let Some(parent) = std::path::Path::new(&output).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = fs::create_dir_all(parent) {
                eprintln!("luabec: 创建输出目录失败: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Err(e) = fs::write(&output, &bytes) {
        eprintln!("luabec: 写入 {output} 失败: {e}");
        return ExitCode::FAILURE;
    }

    println!(
        "luabec: {input} -> {output} ({} bytes, body={} bytes, flags=0x{flags:08x}{})",
        bytes.len(),
        body.as_ref().len(),
        if strip { ", stripped" } else { "" }
    );
    ExitCode::SUCCESS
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
                output = Some(
                    args.get(i)
                        .ok_or_else(|| "-o 后缺少输出路径".to_string())?
                        .clone(),
                );
            }
            "--strip" => strip = true,
            other if !other.starts_with('-') && input.is_none() => {
                input = Some(other.to_string());
            }
            other => return Err(format!("未知参数 {other}")),
        }
        i += 1;
    }
    let input = input.ok_or_else(|| "缺少输入 .lua".to_string())?;
    let output = output.ok_or_else(|| "缺少 -o <out.luabe>".to_string())?;
    Ok((input, output, strip))
}
