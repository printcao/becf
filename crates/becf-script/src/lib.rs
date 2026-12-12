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
pub mod backend;
pub mod blackboard;
pub mod bytecode;
pub mod bundle;
pub mod compiler;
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
pub mod pyhost;
pub mod runtime;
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
pub use stdhost::StdHost;
pub use vm::{Builtin, Host, Value, Vm};
pub use vm::{clear_random_sequence, random_next, set_random_seed, set_random_sequence};
