//! 构建脚本：用 cc crate 的 `cpp(true)` 直接编译 C++ 渲染核心（静态库），
//! 再由本 crate 的 Rust 薄壳导出 `rf_*` C ABI 到 renderflow.dll。
//!
//! 为什么不用 cmake：本机 MSVC 19.44 在 E:\VSBuildTools（cl.exe 不在 PATH），
//! cc 能找到 MSVC 并把它传给 cl.exe；cmake/ninja 未安装。口径见
//! docs/port/00-资产与产物架构.md 第 15 节。
//!
//! 约束：/EHsc 只作用于 C++ 内部；所有 `extern "C"` 入口内部 catch(...) 后
//! 返回错误码，异常不跨 DLL 边界。

fn main() {
    println!("cargo:rerun-if-changed=src/raster.cpp");
    println!("cargo:rerun-if-changed=src/rf.h");

    let mut b = cc::Build::new();
    b.cpp(true)
        .file("src/raster.cpp")
        .include("src")
        .flag_if_supported("/std:c++17")
        .flag_if_supported("/EHsc")
        .flag_if_supported("/utf-8") // 源码是 UTF-8；避免 GBK 代码页把中文注释读成乱码
        .flag_if_supported("/O2")
        .flag_if_supported("/fp:precise") // 与 Rust 端逐位对齐：禁止 FMA 收缩
        .warnings(false);
    b.compile("renderflow_cpp");
}
