//! 构建期：把 C# 内存加载引导器 `src/csharp/memloader.cs` 编成
//! `becf_memloader.dll` 放进 `OUT_DIR`，供 `include_bytes!` 内嵌进 mainstream.dll。
//!
//! 正式包运行期不需要 csc：脚本程序集在打包期已编译，运行期只通过本引导器
//! `Assembly.Load(byte[])`。
//!
//! 策略（保证无 .NET SDK / csc 传参异常时也能编译 Rust 侧）：
//! 1. 若设置 `BECF_REBUILD_MEMLOADER=1` 且本机有 csc，则尝试重新编译；
//! 2. 否则（或编译失败）复制仓库内已提交的 `src/csharp/becf_memloader.dll`。
//!
//! 修改 `memloader.cs` 后，请用 Framework64 csc 重新生成并提交 DLL：
//! ```text
//! C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe /nologo /target:library \
//!   /out:crates\becf-script\src\csharp\becf_memloader.dll \
//!   crates\becf-script\src\csharp\memloader.cs
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into()),
    );
    let src = manifest.join("src/csharp/memloader.cs");
    let checked_in = manifest.join("src/csharp/becf_memloader.dll");
    let out_dir = PathBuf::from(
        std::env::var("OUT_DIR").unwrap_or_else(|_| "target/build".into()),
    );
    let out = out_dir.join("becf_memloader.dll");

    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed={}", checked_in.display());

    let want_rebuild = std::env::var("BECF_REBUILD_MEMLOADER")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    if want_rebuild {
        if let Some(csc) = find_csc() {
            let status = Command::new(&csc)
                .arg("/nologo")
                .arg("/target:library")
                .arg(format!("/out:{}", out.display()))
                .arg(&src)
                .status();
            if matches!(status, Ok(s) if s.success() && out.is_file()) {
                return;
            }
            println!(
                "cargo:warning=memloader.cs 重新编译失败（csc={}），回退已提交 DLL",
                csc.display()
            );
        } else {
            println!("cargo:warning=未找到 csc，回退已提交 becf_memloader.dll");
        }
    }

    if !checked_in.is_file() {
        panic!(
            "找不到已提交引导器：{}（且未启用 BECF_REBUILD_MEMLOADER 或无 csc）",
            checked_in.display()
        );
    }
    std::fs::copy(&checked_in, &out).expect("复制 becf_memloader.dll 到 OUT_DIR 失败");
}

fn find_csc() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BECF_CSC") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    #[cfg(windows)]
    {
        let candidates = [
            r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
            r"C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe",
        ];
        for c in candidates {
            let p = PathBuf::from(c);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Ok(path) = std::env::var("PATH") {
            for dir in path.split(';') {
                let p = Path::new(dir).join("csc.exe");
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}
