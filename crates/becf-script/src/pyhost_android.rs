//! Android 平台 pyflow 桩（仅 `target_os = "android"` 编译）。
//!
//! 背景：Windows 版 `pyhost`（`pyhost/mod.rs`）无条件使用
//! `std::os::windows::ffi::OsStrExt` 与 `LoadLibraryExW`，无法在 Android 编译。
//! 本文件只提供 becf-script 其余部分编译所需的**同名公共函数**，不实现 Python 执行。
//!
//! 运行时口径（G18）：Android 上 Python 后端返回明确的 Unsupported，
//! 不回退到其它 Python 运行时、不假装执行。真正的 Android CPython（libpyflow.so）
//! 由独立 worker 路线提供；届时替换本桩的 `runtime_status`/`backend` 即可。

use std::ffi::c_int;

use crate::backend::{ScriptBackend, StubBackend};
use crate::embed::EmbedEval;
use crate::vm::Host;

/// Python 运行时状态：Android 暂无 libpyflow.so。
pub fn runtime_status() -> Result<(), String> {
    Err(
        "[Unsupported] pyflow 仅 Windows 构建（pyflow.dll）；Android 尚未提供 libpyflow.so \
         （GAP-ANDROID-PYFLOW，独立 CPython 交叉构建进行中）"
            .to_string(),
    )
}

/// 内嵌 Python 执行器：不可用，返回 None（embed::open 据此映射 Unsupported）。
pub fn embed_eval() -> Option<Box<dyn EmbedEval>> {
    None
}

/// 注入 BECF Host 的线程局部桥：Android 无 Python 执行器，直接执行闭包。
pub fn with_embed_host<R>(_host: &mut dyn Host, f: impl FnOnce() -> R) -> R {
    f()
}

/// 脚本后端注册表中的 Python 项：用 StubBackend（executable=false，compile 报 Unsupported）。
pub fn backend() -> Box<dyn ScriptBackend> {
    Box::new(StubBackend::python())
}

/// 打包期 marshal 编译：Android 不支持。
pub fn marshal_source_ex(
    _source: &str,
    _file: &str,
    _optimize: c_int,
    _strip_debug: bool,
) -> Result<Vec<u8>, String> {
    Err(
        "Android 不支持 pyflow marshal 编译（GAP-ANDROID-PYFLOW）；请在 Windows 打包期生成 .pybe"
            .to_string(),
    )
}
