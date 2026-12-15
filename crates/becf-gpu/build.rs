//! becf-gpu 构建脚本。
//!
//! 仅在 Android 交叉编译时，把 `src/win32_android_stubs.c` 编成静态库并链接，
//! 用于满足桌面 WGL/GDI/固定管线 GL 符号在 dlopen 时的解析（见该 C 文件头注释）。
//! Windows / 其它平台不做任何事，PC 构建路径零变化。

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "android" {
        return;
    }

    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let src = format!("{manifest}/src/win32_android_stubs.c");
    println!("cargo:rerun-if-changed={src}");

    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR");
    let obj = format!("{out_dir}/win32_android_stubs.o");
    let lib = format!("{out_dir}/libbecf_win32_stubs.a");

    let ndk_bin = "E:/AndroidSDK/ndk/27.0.12077973/toolchains/llvm/prebuilt/windows-x86_64/bin";
    let cc = std::env::var("CC_aarch64_linux_android")
        .unwrap_or_else(|_| format!("{ndk_bin}/clang.exe"));
    let ar = std::env::var("AR_aarch64_linux_android")
        .unwrap_or_else(|_| format!("{ndk_bin}/llvm-ar.exe"));

    let status = std::process::Command::new(&cc)
        .arg("--target=aarch64-linux-android26")
        .arg("-c")
        .arg(&src)
        .arg("-o")
        .arg(&obj)
        .status()
        .expect("编译 win32_android_stubs.c 失败");
    assert!(status.success(), "clang 编译 win32_android_stubs.c 失败");

    let _ = std::fs::remove_file(&lib);
    let status = std::process::Command::new(&ar)
        .arg("rcs")
        .arg(&lib)
        .arg(&obj)
        .status()
        .expect("llvm-ar 归档失败");
    assert!(status.success(), "llvm-ar 归档失败");

    println!("cargo:rustc-link-search=native={out_dir}");
    println!("cargo:rustc-link-lib=static=becf_win32_stubs");
}
