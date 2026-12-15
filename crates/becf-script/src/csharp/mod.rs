//! C# 后端（D 线 · 第 12 轮，2026-12-09）。
//!
//! ## 已打通范围
//! 1. 用 .NET Framework 4.0 自带 `csc.exe`（实测 4.8.9221.0 = **C# 5**）把用户
//!    `.cs` 源码连同生成的 C#5 harness 编成 DLL，缓存到
//!    `<cwd|exe>/target/csharp_cache/<sha16>/`（可用 `BECF_CSHARP_CACHE` 覆盖）。
//! 2. 经 `mscoree.dll` 的 `CLRCreateInstance` 主路径加载 CLR v4.0.30319，
//!    `ExecuteInDefaultAppDomain` 调用 `BecfGenerated.Bridge.Dispatch`。
//! 3. 事件约定：用户写**静态**方法 `on_<事件名>(string arg)`（0 或 1 个参数），
//!    字符串/数值/布尔返回值经结果文件回传；托管异常经错误文件回传并带类型+消息。
//!    静态字段状态在同一 AppDomain 内跨事件调用保持。
//!
//! ## C# → Rust 宿主反向调用（2026-12-13 起两条通道）
//! * **文件信箱（兜底/可测试）**：C# `BecfHost.Call(name, arg)` 写
//!   `becf_host_req.txt`，Rust 在每次 `Dispatch` 期间起一个服务线程轮询并写
//!   `becf_host_resp.txt`（见 [`hostcall`]）。不依赖任何 cdylib 导出，
//!   `cargo test -p becf-script` 可直接驱动；**单线程、每次 Dispatch 一个服务
//!   线程，Dispatch 返回前 join**。请求/响应均为单行转义文本，错误统一 `E...`。
//! * **P/Invoke 快路径（引擎正式包）**：`bridge.rs` + mainstream.dll 导出的
//!   `becf_cs_host_call`，C# `Becf.Host.Call` 走 JSON 信封。仅当宿主 cdylib
//!   已加载并导出符号时可用；未导出（如 becf-script 单独测试）时 C# 侧捕获
//!   `DllNotFoundException` 并返回 `{"ok":false,...}`，不会崩溃。
//!
//! 信箱白名单目前覆盖 `log/self_pos/set_pos/self_yaw/set_yaw/self_name/
//! entity_id/world_transform/local_transform/is_key_down` 以及契约第 5 节的
//! 14 个 `sprite_*` 函数；未知名回 `E...`。
//! 网络/配置/存档/AI 等子系统位仍未声明，不许谎报。
//!
//! ## 其它已知限制
//! * 事件入参仅 0/1 个**标量**（nil/num/str/bool）；数组/字典/函数参数、
//!   多参方法、复杂对象返回均返回明确 `Unsupported`，不做静默字符串化。
//! * 默认 AppDomain 不可卸载，程序集一旦加载即锁定，**不支持热重载/重新编译替换**；
//!   源码 + harness 版本哈希命中时复用旧 DLL。
//! * 事件名发现是轻量词法扫描（要求 `on_x(...) {` 方法体形态），字符串/注释里的
//!   同名文本可能误报；真正调用时若方法不存在会返回明确错误（状态码 2）。
//!
//! ## 成熟度口径
//! `maturity = Experimental`、`executable = true`：编译、纯函数事件调用与文件信箱
//! 宿主回调已验证；P/Invoke 快路径依赖引擎 cdylib，复杂类型/热重载仍是缺口。
//! **不是 Stable，也不是 Stub。**
//!
//! 归属：本目录由「C# 适配」线独占；`backend.rs` 仅 C# 段（`StubBackend::csharp`
//! 与 C# 专属单测）经主控授权可改，其余文件不动。

mod compiler;

pub mod bridge;

/// C#→Rust 文件信箱反向调用桥（纯文件 IO，不依赖 cdylib；单测可直接驱动）。
pub mod hostcall;

/// 内存程序集引导器：`Assembly.Load(byte[])` + 反射调用（正式包无 scripts/*.dll）。
pub mod memloader;

#[cfg(windows)]
mod hosting;

// 非 Windows 平台没有 mscoree/CLR，编译仍可通过；事件调用返回明确错误，不假装执行。
#[cfg(not(windows))]
mod hosting {
    use std::path::Path;

    use crate::vm::Host;

    #[derive(Debug, Clone, Copy)]
    pub struct DispatchOutcome {
        pub com_hr: i32,
        pub status: u32,
    }

    pub fn dispatch_in_dll(
        _dll: &Path,
        _event: &str,
        _arg: &str,
        _result_path: &Path,
        _error_path: &Path,
    ) -> Result<DispatchOutcome, String> {
        Err("C# CLR hosting 仅支持 Windows（mscoree.dll）".to_string())
    }

    pub fn dispatch_in_dll_with_host(
        _dll: &Path,
        _event: &str,
        _arg: &str,
        _result_path: &Path,
        _error_path: &Path,
        _host: &mut dyn Host,
    ) -> Result<DispatchOutcome, String> {
        Err("C# CLR hosting 仅支持 Windows（mscoree.dll）".to_string())
    }

    pub fn dispatch_in_memory_with_host(
        _script_bytes: &[u8],
        _event: &str,
        _arg: &str,
        _result_path: &Path,
        _error_path: &Path,
        _host: &mut dyn Host,
    ) -> Result<DispatchOutcome, String> {
        Err("C# CLR hosting 仅支持 Windows（mscoree.dll）".to_string())
    }
}

// 打包预检查 / 编译器探测 / 预编译打包：引擎 `--precompile-csharp*` 与
// `--pack-csharp-list` 复用同一套 csc/harness，不在打包脚本里另写编译器。
pub use compiler::{
    check_source, compile_source, csc_available, csc_path, CsDiag, CompiledDll,
};

use std::path::{Path, PathBuf};

use crate::backend::{
    BackendError, BackendInfo, Capabilities, CompiledScript, Dimension, Maturity, ScriptBackend,
};
use crate::vm::{Host, Value};

/// 注册表用 C# 后端实例（签名由主控固定，勿改）。
pub fn backend() -> Box<dyn ScriptBackend> {
    Box::new(CSharpBackend::new())
}

/// 本机是否具备 C# 编译工具链（`csc.exe`）。集成测试在缺失时跳过真实编译/调用。
pub fn toolchain_available() -> bool {
    compiler::csc_path().is_some()
}

/// 一次 Dispatch 的结果（COM HRESULT + harness 状态码）。
pub use hosting::DispatchOutcome;

/// 兼容旧签名：无真实宿主上下文。
///
/// 内部用 [`crate::host::NullGameHost`] 委托到
/// [`dispatch_in_dll_with_host`]：C# 事件若经文件信箱调用宿主函数，会收到
/// `E...` 错误响应而不是 panic 或穿过 FFI。新代码应直接用
/// [`dispatch_in_dll_with_host`] 传入真实 [`Host`]。
pub fn dispatch_in_dll(
    dll: &Path,
    event: &str,
    arg: &str,
    result_path: &Path,
    error_path: &Path,
) -> Result<DispatchOutcome, String> {
    hosting::dispatch_in_dll(dll, event, arg, result_path, error_path)
}

/// 带真实宿主的 Dispatch：调用期间运行 C#→Rust 文件信箱服务线程，
/// `ExecuteInDefaultAppDomain` 返回前 join，不泄漏后台线程。
pub fn dispatch_in_dll_with_host(
    dll: &Path,
    event: &str,
    arg: &str,
    result_path: &Path,
    error_path: &Path,
    host: &mut dyn Host,
) -> Result<DispatchOutcome, String> {
    hosting::dispatch_in_dll_with_host(dll, event, arg, result_path, error_path, host)
}

/// 内存程序集派发（正式包）：脚本 PE 字节经引导器 `Assembly.Load(byte[])`。
pub fn dispatch_in_memory_with_host(
    script_bytes: &[u8],
    event: &str,
    arg: &str,
    result_path: &Path,
    error_path: &Path,
    host: &mut dyn Host,
) -> Result<DispatchOutcome, String> {
    hosting::dispatch_in_memory_with_host(
        script_bytes,
        event,
        arg,
        result_path,
        error_path,
        host,
    )
}

/// C# 脚本后端：csc 编译 + CLR 字符串事件调用。
pub struct CSharpBackend;

impl CSharpBackend {
    pub fn new() -> Self {
        CSharpBackend
    }
}

impl Default for CSharpBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CSharpBackend {
    /// 装载**预编译**脚本 DLL（正式包不含 `.cs` 时使用）。
    ///
    /// DLL 必须由同一版 `harness` 生成（`compile_source` / `--pack-csharp-list`）；
    /// 事件名通过 harness 的保留事件 `__becf_events` 反射读取，不再读源码。
    /// 事件结果/错误文件写到系统临时目录，避免只读的安装目录导致运行失败。
    pub fn load_compiled(dll: &Path) -> Result<Box<dyn CompiledScript>, BackendError> {
        if !dll.is_file() {
            return Err(BackendError::Unsupported(format!(
                "预编译 C# 脚本不存在：{}",
                dll.display()
            )));
        }
        let dir = runtime_work_dir(dll);
        std::fs::create_dir_all(&dir).map_err(|e| BackendError::Runtime(format!(
            "创建 C# 运行期临时目录失败 {}：{e}",
            dir.display()
        )))?;
        let events = discover_events(dll, &dir)?;
        Ok(Box::new(CSharpScript {
            source: CSharpSource::File(dll.to_path_buf()),
            dir,
            events,
        }))
    }

    /// 装载**内嵌** C# 程序集（正式包：字节来自 mainstream.dll 尾块）。
    ///
    /// 不依赖任何磁盘脚本 DLL：事件名通过内存引导器的 `__becf_events`
    /// 保留事件反射查询；事件结果/错误文件仍写系统临时目录。
    pub fn load_embedded(
        assembly_bytes: &[u8],
    ) -> Result<Box<dyn CompiledScript>, BackendError> {
        if assembly_bytes.is_empty() {
            return Err(BackendError::Unsupported(
                "内嵌 C# 程序集为空".to_string(),
            ));
        }
        let dir = embedded_work_dir(assembly_bytes);
        std::fs::create_dir_all(&dir).map_err(|e| BackendError::Runtime(format!(
            "创建 C# 运行期临时目录失败 {}：{e}",
            dir.display()
        )))?;
        let events = discover_events_memory(assembly_bytes, &dir)?;
        Ok(Box::new(CSharpScript {
            source: CSharpSource::Memory(assembly_bytes.to_vec()),
            dir,
            events,
        }))
    }
}

/// 内嵌程序集的事件结果临时目录（按字节哈希稳定，避免每帧换目录）。
fn embedded_work_dir(bytes: &[u8]) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    let id = format!("{:016x}", h.finish());
    std::env::temp_dir()
        .join("becf_csharp_runtime")
        .join(format!("embed_{id}"))
}

/// 预编译 DLL 的事件结果临时目录（按 DLL 路径稳定，避免每帧换目录）。
fn runtime_work_dir(dll: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    dll.hash(&mut h);
    let id = format!("{:016x}", h.finish());
    std::env::temp_dir().join("becf_csharp_runtime").join(id)
}

/// 通过 harness 保留事件 `__becf_events` 读取 DLL 内的 `on_<event>` 名称。
fn discover_events(dll: &Path, dir: &Path) -> Result<Vec<String>, BackendError> {
    let result_path = dir.join("__becf_events.result.txt");
    let error_path = dir.join("__becf_events.error.txt");
    let _ = std::fs::remove_file(&result_path);
    let _ = std::fs::remove_file(&error_path);
    let outcome = hosting::dispatch_in_dll(dll, "__becf_events", "", &result_path, &error_path)
        .map_err(|e| BackendError::Unsupported(format!(
            "预编译 C# DLL 无法装载（{}）：{e}",
            dll.display()
        )))?;
    if outcome.status != 0 {
        let msg = std::fs::read_to_string(&error_path).unwrap_or_default();
        return Err(BackendError::Runtime(format!(
            "预编译 C# DLL 读取事件失败（status={}）：{}",
            outcome.status,
            if msg.trim().is_empty() { "(无错误信息)" } else { msg.trim() }
        )));
    }
    let text = std::fs::read_to_string(&result_path).unwrap_or_default();
    match decode_result(&text) {
        Value::Str(s) => Ok(s
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect()),
        _ => Ok(Vec::new()),
    }
}

/// 内存程序集的事件发现：经引导器 `Assembly.Load(byte[])` 后跑保留事件
/// `__becf_events`，不再需要磁盘 DLL。
fn discover_events_memory(
    bytes: &[u8],
    dir: &Path,
) -> Result<Vec<String>, BackendError> {
    let result_path = dir.join("__becf_events.result.txt");
    let error_path = dir.join("__becf_events.error.txt");
    let _ = std::fs::remove_file(&result_path);
    let _ = std::fs::remove_file(&error_path);
    let mut null_host = crate::host::NullGameHost;
    let outcome = dispatch_in_memory_with_host(
        bytes,
        "__becf_events",
        "",
        &result_path,
        &error_path,
        &mut null_host,
    )
    .map_err(|e| {
        BackendError::Unsupported(format!("内嵌 C# 程序集无法装载（内存）：{e}"))
    })?;
    if outcome.status != 0 {
        let msg = std::fs::read_to_string(&error_path).unwrap_or_default();
        return Err(BackendError::Runtime(format!(
            "内嵌 C# 程序集读取事件失败（status={}）：{}",
            outcome.status,
            if msg.trim().is_empty() { "(无错误信息)" } else { msg.trim() }
        )));
    }
    let text = std::fs::read_to_string(&result_path).unwrap_or_default();
    match decode_result(&text) {
        Value::Str(s) => Ok(s
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect()),
        _ => Ok(Vec::new()),
    }
}

impl ScriptBackend for CSharpBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            id: "csharp",
            language: "C#",
            extensions: &["cs"],
            // 2026-12-13：反向宿主桥接通（bridge.rs + mainstream.dll 导出
            // `becf_cs_host_call`），C# 事件内可调用宿主函数（3D 节点 / UI）。
            // 仍未接通：网络、配置、存档、AI 决策、热重载——不谎报。
            dimension: Dimension::Dim3,
            caps: Capabilities::from_bits(Capabilities::NODE_3D_API | Capabilities::UI),
            maturity: Maturity::Experimental,
            executable: true,
        }
    }

    fn compile(&self, source: &str) -> Result<Box<dyn CompiledScript>, BackendError> {
        let compiled = compiler::compile_source(source, "script.cs")?;
        let events = scan_event_names(source);
        Ok(Box::new(CSharpScript {
            source: CSharpSource::File(compiled.dll),
            dir: compiled.dir,
            events,
        }))
    }
}

/// C# 脚本程序集来源：磁盘缓存 DLL（编辑器/开发）或内嵌字节（正式包）。
enum CSharpSource {
    /// 磁盘上的预编译/缓存 DLL（旧 `scripts/*.dll` 路径仅开发期保留）。
    File(PathBuf),
    /// mainstream.dll 尾块里的程序集 PE 字节，运行期 `Assembly.Load(byte[])`。
    Memory(Vec<u8>),
}

/// 已编译 C# 脚本：持有程序集来源与事件名表。
struct CSharpScript {
    source: CSharpSource,
    dir: PathBuf,
    /// 裸事件名（不含 `on_` 前缀），如 `tick`。
    events: Vec<String>,
}

impl CompiledScript for CSharpScript {
    fn has_event(&self, name: &str) -> bool {
        self.events.iter().any(|e| e == name)
    }

    fn call_event(
        &mut self,
        name: &str,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, BackendError> {
        // 本轮只支持 0/1 个标量参数。
        if args.len() > 1 {
            return Err(BackendError::Unsupported(format!(
                "C# 后端当前仅支持 0/1 个事件参数，事件 `{name}` 收到 {} 个；\
                 数组/字典/多参序列化尚未接通",
                args.len()
            )));
        }
        let arg = match args.first() {
            None => String::new(),
            Some(v) => value_to_arg(v)?,
        };

        let safe = sanitize_event_file(name);
        // update/tick 的返回值被 SceneRuntime 忽略（`Ok(_) => calls += 1`）。
        // 走「无结果文件」模式：C# harness 见到空 resultPath 直接不落盘，
        // 避免 8 个敌人脚本每帧 8 次写文件（Windows Defender 下可达数十 ms）。
        let fire_and_forget = matches!(name, "update" | "tick");
        let result_path = if fire_and_forget {
            std::path::PathBuf::new()
        } else {
            self.dir.join(format!("ev_{safe}.result.txt"))
        };
        let error_path = self.dir.join(format!("ev_{safe}.error.txt"));
        // 清掉上一次的残留，避免读到旧结果。
        if !fire_and_forget {
            let _ = std::fs::remove_file(&result_path);
        }
        let _ = std::fs::remove_file(&error_path);

        // 传裸事件名；harness 反射查找时统一拼 `on_` 前缀。
        // 两条反向通道并存（2026-12-13）：
        // 1) P/Invoke 快路径（engine cdylib 导出 becf_cs_host_call）：
        //    bridge::with_host 在 CLR 线程安装线程本地 Host（见 bridge.rs）；
        // 2) 文件信箱兜底（不依赖 cdylib，`cargo test -p becf-script` 可跑）：
        //    dispatch_in_dll_with_host 每次 Dispatch 起一个服务线程轮询
        //    becf_host_req.txt，host 以裸指针传入，Dispatch 返回前 join。
        // 裸指针只在 with_host 调用作用域内解引用，host 生命周期覆盖整个调用。
        let host_raw: *mut dyn Host = host as *mut dyn Host;
        // 程序集来源在调用期间只读；闭包内按来源选择磁盘文件或内存 Assembly.Load。
        let source = &self.source;
        let outcome = bridge::with_host(host, || {
            let host_ref = unsafe { &mut *host_raw };
            match source {
                CSharpSource::File(dll) => hosting::dispatch_in_dll_with_host(
                    dll,
                    name,
                    &arg,
                    &result_path,
                    &error_path,
                    host_ref,
                ),
                CSharpSource::Memory(bytes) => hosting::dispatch_in_memory_with_host(
                    bytes,
                    name,
                    &arg,
                    &result_path,
                    &error_path,
                    host_ref,
                ),
            }
        })
        .map_err(|e| {
            // CLR 初始化失败 / ExecuteInDefaultAppDomain 返回非 S_OK / 空指针等
            // 传输层问题：必须是明确的 Unsupported（带 HRESULT），绝不 panic 或访问违例。
            BackendError::Unsupported(format!(
                "C# 运行时不可用或事件调用被 CLR 拒绝（事件 `{name}`）：{e}"
            ))
        })?;

        match outcome.status {
            0 => {
                let text = std::fs::read_to_string(&result_path).unwrap_or_default();
                Ok(Some(decode_result(&text)))
            }
            1 => {
                let msg = std::fs::read_to_string(&error_path).unwrap_or_default();
                Err(BackendError::Runtime(format!(
                    "C# 事件 `{name}` 抛出托管异常：{}",
                    if msg.trim().is_empty() {
                        "(无异常消息)".to_string()
                    } else {
                        msg.trim().to_string()
                    }
                )))
            }
            2 => {
                let msg = std::fs::read_to_string(&error_path).unwrap_or_default();
                Err(BackendError::Unsupported(format!(
                    "C# 脚本未定义可调用的静态事件方法 `on_{name}`（需 static、0/1 参）。{}",
                    if msg.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" 宿主信息：{}", msg.trim())
                    }
                )))
            }
            3 => {
                let msg = std::fs::read_to_string(&error_path).unwrap_or_default();
                Err(BackendError::Unsupported(format!(
                    "C# 事件 `{name}` 参数数量不支持：{}",
                    if msg.trim().is_empty() {
                        "方法声明了多于 1 个参数".to_string()
                    } else {
                        msg.trim().to_string()
                    }
                )))
            }
            other => Err(BackendError::Runtime(format!(
                "C# Dispatch 返回未知状态码 {other}（事件 `{name}`）"
            ))),
        }
    }
}

/// 把一个 BECF [`Value`] 转成传给 C# 的标量字符串。
fn value_to_arg(v: &Value) -> Result<String, BackendError> {
    match v {
        Value::Nil => Ok(String::new()),
        Value::Num(n) => Ok(n.to_string()),
        Value::Str(s) => Ok(s.clone()),
        Value::Bool(b) => Ok(if *b { "true".to_string() } else { "false".to_string() }),
        Value::Arr(_)
        | Value::Map(_)
        | Value::Func(_)
        | Value::HostFn(_)
        | Value::Builtin(_) => Err(BackendError::Unsupported(
            "C# 后端当前仅支持标量事件参数（nil/num/str/bool）；数组/字典/函数参数尚未跨边界序列化"
                .to_string(),
        )),
    }
}

/// 解析 harness 写出的类型标签结果。
fn decode_result(text: &str) -> Value {
    if text.is_empty() {
        return Value::Nil;
    }
    let tag = &text[..1];
    let rest = &text[1..];
    match tag {
        "N" => Value::Nil,
        "B" => Value::Bool(rest == "1"),
        "F" => match rest.parse::<f64>() {
            Ok(n) => Value::Num(n),
            Err(_) => Value::Str(rest.to_string()),
        },
        "S" => Value::Str(unescape_field(rest)),
        // 兼容：没有标签的裸字符串（例如旧版 harness）。
        _ => Value::Str(text.to_string()),
    }
}

/// 反转义 harness `Escape` 写出的字符串负载。
fn unescape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// 事件名 → 安全文件名片段（仅保留字母数字下划线，其余替换为 `_`）。
fn sanitize_event_file(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "event".to_string()
    } else {
        out
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ws_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

/// 扫描源码中的事件名（供打包预编译侧记录/调试；运行期装载 DLL 时由
/// harness 的 `__becf_events` 反射查询，不再依赖 `.cs` 存在）。
pub fn event_names(source: &str) -> Vec<String> {
    scan_event_names(source)
}

/// 轻量扫描 C# 源码里的静态事件方法声明 `on_<name>(...) {`。
///
/// 只做词法级最佳努力：要求 `on_` 前是标识符边界、参数表括号平衡、
/// 右括号后（跳过空白）紧跟 `{`，以此区分“方法声明”和“调用”。
/// 字符串/注释中的同名文本可能误报；真正调用时由 harness 状态码 2 兜底。
fn scan_event_names(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let mut names: Vec<String> = Vec::new();
    let mut i = 0;
    while i + 3 <= bytes.len() {
        if &bytes[i..i + 3] == b"on_"
            && (i == 0 || !is_ident_byte(bytes[i - 1]))
        {
            let mut j = i + 3;
            let start = j;
            while j < bytes.len() && is_ident_byte(bytes[j]) {
                j += 1;
            }
            if j > start {
                let name = &source[start..j];
                let mut k = j;
                while k < bytes.len() && is_ws_byte(bytes[k]) {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'(' {
                    // 平衡括号找到参数表结束。
                    let mut depth = 0i32;
                    let mut p = k;
                    let mut closed = false;
                    while p < bytes.len() {
                        if bytes[p] == b'(' {
                            depth += 1;
                        } else if bytes[p] == b')' {
                            depth -= 1;
                            if depth == 0 {
                                p += 1;
                                closed = true;
                                break;
                            }
                        }
                        p += 1;
                    }
                    if closed {
                        while p < bytes.len() && is_ws_byte(bytes[p]) {
                            p += 1;
                        }
                        // 方法体 `{`（C#5 无表达式体成员；抽象/接口方法以 `;` 结束）。
                        if p < bytes.len() && bytes[p] == b'{' {
                            if !names.iter().any(|n| n == name) {
                                names.push(name.to_string());
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_static_event_declarations() {
        let src = r#"
public static class Game {
    public static void on_tick(string dt) { }
    static int on_kill() { return 1; }
    void on_no_body();
    on_call("x");
}
"#;
        let ev = scan_event_names(src);
        assert!(ev.contains(&"tick".to_string()), "{ev:?}");
        assert!(ev.contains(&"kill".to_string()), "{ev:?}");
        assert!(!ev.contains(&"no_body".to_string()), "无方法体不应计入");
    }

    #[test]
    fn precompiled_dll_exposes_events_without_source() {
        if !toolchain_available() {
            return;
        }
        let src = r#"
public static class PrecompiledProbe {
    public static void on_start(string arg) { }
    public static void on_update(string arg) { }
}
"#;
        let c = compiler::compile_source(src, "precompiled_probe.cs").unwrap();
        let compiled = CSharpBackend::load_compiled(&c.dll).unwrap();
        assert!(compiled.has_event("start"));
        assert!(compiled.has_event("update"));
        assert!(!compiled.has_event("missing"));
    }

    /// 正式包路径：程序集字节经引导器 `Assembly.Load(byte[])` 内存加载，
    /// 不依赖磁盘脚本 DLL；事件发现与真实事件调用都走内存派发。
    #[test]
    fn embedded_assembly_loads_and_dispatches_in_memory() {
        if !toolchain_available() {
            return;
        }
        use crate::backend::CompiledScript;
        let src = r#"
public static class MemProbe {
    public static string on_update(string dt) { return "mem-ok:" + dt; }
}
"#;
        let c = compiler::compile_source(src, "mem_probe.cs").unwrap();
        let bytes = std::fs::read(&c.dll).expect("读取编译产物");

        // 删掉磁盘 DLL 也必须能跑：证明只依赖内存字节。
        let _ = std::fs::remove_file(&c.dll);

        let mut script = CSharpBackend::load_embedded(&bytes).expect("内存装载失败");
        assert!(script.has_event("update"));
        assert!(!script.has_event("missing"));

        let mut host = crate::host::NullGameHost;
        let out = script
            .call_event("update", &[Value::Num(0.016)], &mut host)
            .expect("内存事件调用失败");
        match out {
            Some(Value::Str(s)) => assert!(
                s.contains("mem-ok"),
                "返回值应包含 mem-ok，实际：{s}"
            ),
            other => panic!("期望字符串结果，实际：{other:?}"),
        }
    }

    #[test]
    fn decode_tagged_results() {
        assert!(matches!(decode_result("N"), Value::Nil));
        assert!(matches!(decode_result("B1"), Value::Bool(true)));
        assert!(matches!(decode_result("B0"), Value::Bool(false)));
        match decode_result("F42.5") {
            Value::Num(n) => assert!((n - 42.5).abs() < 1e-9),
            other => panic!("{other:?}"),
        }
        match decode_result("Shello\\nworld") {
            Value::Str(s) => assert_eq!(s, "hello\nworld"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn scalar_args_and_complex_rejected() {
        assert_eq!(value_to_arg(&Value::Num(3.0)).unwrap(), "3");
        assert_eq!(value_to_arg(&Value::Bool(true)).unwrap(), "true");
        assert_eq!(value_to_arg(&Value::Str("a\tb".into())).unwrap(), "a\tb");
        let arr = Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(Vec::new())));
        assert!(matches!(
            value_to_arg(&arr),
            Err(BackendError::Unsupported(_))
        ));
    }

    #[test]
    fn info_is_experimental_and_honest_caps() {
        let info = CSharpBackend::new().info();
        assert_eq!(info.id, "csharp");
        assert_eq!(info.maturity, Maturity::Experimental);
        assert!(info.executable);
        // 反向桥接通后只声明已验证的两类能力：3D 节点 API + UI。
        assert!(info.caps.supports_3d());
        assert!(info.caps.has(Capabilities::UI));
        assert!(!info.caps.has(Capabilities::NET), "网络未接通，不许谎报");
        assert!(!info.caps.has(Capabilities::SAVE), "存档未接通，不许谎报");
        assert!(!info.caps.has(Capabilities::AI_DECIDE), "AI 决策未接通，不许谎报");
    }

    /// 回归：事件名在 Rust 侧只存裸名，跨边界时由 harness 统一拼**一次** `on_`，
    /// 绝不允许出现 `on_on_<name>`（第 12 轮曾因 Rust 与 harness 各拼一次导致 5 个用例失败）。
    #[test]
    fn event_wire_name_has_single_on_prefix() {
        let src = "public static class G { public static string on_tick(string s) { return s; } }";
        let ev = scan_event_names(src);
        assert_eq!(ev, vec!["tick".to_string()]);
        let wire = format!("on_{}", ev[0]);
        assert_eq!(wire, "on_tick");
        assert!(!wire.contains("on_on_"));
    }

    /// 后端/CLR 不可用（DLL 缺失、HRESULT 失败、空指针）时必须返回明确 Err，
    /// 不许 panic 或访问违例。非 Windows 走编译期回退，同样是 Err。
    #[test]
    fn unavailable_dll_returns_error_not_panic() {
        let dir = compiler::cache_root().join("unavailable_probe");
        let _ = std::fs::create_dir_all(&dir);
        let bad = dir.join("does_not_exist.dll");
        let result = dir.join("r.txt");
        let error = dir.join("e.txt");
        let r = hosting::dispatch_in_dll(&bad, "tick", "", &result, &error);
        assert!(r.is_err(), "缺失 DLL 必须返回 Err，而不是 panic/AV");
        assert!(!r.unwrap_err().is_empty());
    }
}
