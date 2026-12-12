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
//! ## 明确**未接通**的通道（不许谎报）
//! * **C# → Rust 宿主反向调用未通**：`becf-script` 当前是 rlib（无 `cdylib` 导出），
//!   C# `[DllImport("becf_script.dll")]` 实测抛 `DllNotFoundException`（HRESULT
//!   `0x8007007E`）。因此 `Host` 上的渲染/物理/UI/网络/配置/存档/AI/3D 等函数
//!   **当前都不能从 C# 事件里调用**。对应地 [`Capabilities`] 保守置
//!   [`Capabilities::NONE`]，`dimension` 取最保守的 [`Dimension::Dim2`]（仅展示；
//!   加载校验以 caps 为准，故 C# 绑定 3D 节点会被拒绝）。
//! * 仅支持 0/1 个**标量**事件参数（nil/num/str/bool）；数组/字典/函数参数、
//!   多参方法、复杂对象返回均返回明确 `Unsupported`，不做静默字符串化。
//! * 默认 AppDomain 不可卸载，程序集一旦加载即锁定，**不支持热重载/重新编译替换**；
//!   源码内容哈希命中时复用旧 DLL。
//! * 事件名发现是轻量词法扫描（要求 `on_x(...) {` 方法体形态），字符串/注释里的
//!   同名文本可能误报；真正调用时若方法不存在会返回明确错误（状态码 2）。
//!
//! ## 成熟度口径
//! `maturity = Experimental`、`executable = true`：编译与纯函数事件调用已验证，
//! 但宿主桥、复杂类型、热重载等仍是已知缺口。**不是 Stable，也不是 Stub。**
//!
//! 归属：本目录由「C# 适配」线独占；`backend.rs` 仅 C# 段（`StubBackend::csharp`
//! 与 C# 专属单测）经主控授权可改，其余文件不动。

mod compiler;

#[cfg(windows)]
mod hosting;

// 非 Windows 平台没有 mscoree/CLR，编译仍可通过；事件调用返回明确错误，不假装执行。
#[cfg(not(windows))]
mod hosting {
    use std::path::Path;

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
}

use std::path::PathBuf;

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

impl ScriptBackend for CSharpBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            id: "csharp",
            language: "C#",
            extensions: &["cs"],
            // 保守展示值：宿主反向桥未通，不宣称 3D；加载校验以 caps=NONE 为准。
            dimension: Dimension::Dim2,
            // 8 个宿主子系统位均未真正接通（无 C#→Rust 反向调用），故 NONE。
            caps: Capabilities::NONE,
            maturity: Maturity::Experimental,
            executable: true,
        }
    }

    fn compile(&self, source: &str) -> Result<Box<dyn CompiledScript>, BackendError> {
        let compiled = compiler::compile_source(source, "script.cs")?;
        let events = scan_event_names(source);
        Ok(Box::new(CSharpScript {
            dll: compiled.dll,
            dir: compiled.dir,
            events,
        }))
    }
}

/// 已编译 C# 脚本：持有缓存 DLL 与事件名表。
struct CSharpScript {
    dll: PathBuf,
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
        _host: &mut dyn Host,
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
        let result_path = self.dir.join(format!("ev_{safe}.result.txt"));
        let error_path = self.dir.join(format!("ev_{safe}.error.txt"));
        // 清掉上一次的残留，避免读到旧结果。
        let _ = std::fs::remove_file(&result_path);
        let _ = std::fs::remove_file(&error_path);

        // 传裸事件名；harness 反射查找时统一拼 `on_` 前缀。
        let outcome = hosting::dispatch_in_dll(
            &self.dll,
            name,
            &arg,
            &result_path,
            &error_path,
        )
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
        assert_eq!(info.caps, Capabilities::NONE);
        assert!(!info.caps.supports_3d());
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
