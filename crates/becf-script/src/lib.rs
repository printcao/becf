//! BECF 语言 —— becf 引擎的原生脚本语言。
//!
//! 设计目标：手写起来像 C，跑起来像字节码，嵌进引擎零依赖。
//!
//! ```becf
//! var score = 0;
//!
//! fn on_kill() {
//!     score = score + 100;
//!     emit("hit", 1);
//! }
//!
//! on tick(dt) {
//!     if (score >= 1000) {
//!         set_level(2);
//!     }
//! }
//! ```
//!
//! 事件 `start` / `tick` / `key` / `draw` 由引擎调度，脚本可调用宿主函数（host）。
//!
//! v0.2 新增数组/字典/字段、C 风格 for 与 for-in、break/continue、
//! 字符串库、受限一等函数、私有语句分派（[`Host::statement`]）、
//! 标准 JSON 宿主 [`StdHost`]。
//!
//! 多语言与混用：[`backend`]（注册表/维度/3D 校验）、[`host`]（统一宿主目录）、
//! [`blackboard`]（共享黑板）、[`runtime`]（事件总线 + 帧序）、
//! [`container`]（`.luabe`/`.pybe` 容器）、[`net`]（网络白名单与写盘边界）。

pub mod ai;
pub mod ast;
pub mod audio_api;
pub mod backend;
pub mod blackboard;
pub mod bytecode;
pub mod bundle;
pub mod compiler;
pub mod component_api;
pub mod container;
pub mod csharp;
pub mod embed;
pub mod host;
pub mod intent;
pub mod js2becf;
pub mod js2becf_emit;
pub mod js2becf_shim;
pub mod lexer;
pub mod library;
pub mod lua_exec;
pub mod net;
pub mod parser;
// 2026-12-15 Android 交叉编译：pyhost 是无条件 Windows 模块（OsStrExt/LoadLibraryExW）。
// Windows 仍走原文件，行为零变化；Android 走同名桩模块，runtime_status 返回 Unsupported。
#[cfg(not(target_os = "android"))]
pub mod pyhost;
#[cfg(target_os = "android")]
#[path = "pyhost_android.rs"]
pub mod pyhost;
pub mod runtime;
pub mod scriptpkg;
pub mod scripttail;
pub mod stdhost;
pub mod vm;

pub use ai::{AiBudget, DecisionScheduler};
pub use backend::{
    check_dim3_calls, check_lua_source, BackendError, BackendInfo, BackendRegistry,
    Capabilities, CompiledScript, Dimension, DIM3_HOST_FNS, DIM3_NODE_KINDS, Maturity,
    NodeBinding,
};
pub use blackboard::{Blackboard, BlackboardHost, BbValue, Namespace, Writer};
pub use intent::{Intent, IntentHost, IntentQueue, IntentRole};
pub use lua_exec::LuaScript;
pub use compiler::{
    compile, compile_library_source, compile_named, compile_with_hosts, compile_with_options,
    CompileOptions, CompiledModule, ExportSymbol, Program, ScriptError,
};
pub use component_api::{
    bridge_names as component_bridge_names, dispatch as component_dispatch,
    ENGINE_COMPONENT_HOST_FNS, SCRIPT_ALIASES as COMPONENT_SCRIPT_ALIASES,
};
pub use library::{
    decode_library, encode_library, pack_libraries, unpack_libraries, CliLibraryResolver,
    DllLibraryResolver, FileLibraryResolver, LibraryError, LibManifest, LibraryResolver,
    LibrarySourceMode, LoadedLibrary, LibSymbol, SymbolKind, LIB_ABI, LIB_MAGIC, PACK_MAGIC,
};
pub use container::{
    build_luabe, build_pybe, load_luabe, load_pybe, Chunk, ContainerError, LUABE_MAGIC,
    PYBE_MAGIC,
};
pub use host::{CompositeHost, HostCategory, HostFnInfo, LogHost, HOST_CATALOG};
pub use net::{CancelToken, NetPolicy, DEFAULT_TIMEOUT};
pub use runtime::{Event, EventBus, EventHost, ScriptRuntime, ScriptSlot};
pub use scriptpkg::{
    build_package, compile_source_file, host_descriptor, normalize_key, parse_files_list,
    parse_package, ManifestEntry, ScriptEntry, ScriptLang, ScriptPackage, PY_ABI, PKG_MAGIC,
    PKG_VERSION,
};
pub use scripttail::{
    append_tail, embed_package_file, read_dll_stripped, read_tail, strip_package_file,
    strip_tail, TailError, TAIL_MAGIC, FOOTER_LEN,
};
pub use stdhost::StdHost;
pub use vm::{Builtin, Host, Value, Vm};
pub use vm::{clear_random_sequence, random_next, set_random_seed, set_random_sequence};
