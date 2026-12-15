//! D 线（C# 适配）集成测试：csc 编译 + CLR 字符串事件调用。
//!
//! 这些测试在本机（.NET Framework 4.x csc + CLR v4）真实执行；若缺少 csc
//! （例如非 Windows CI），编译/调用类用例直接 return（计为通过但不验证），
//! 不允许在无工具链环境里伪造成功。
//!
//! 注意：C# 源码严格停在 C# 5（本机 csc 4.8.9221.0），不要用字符串插值/元组等。

use std::cell::RefCell;
use std::rc::Rc;

use becf_script::{
    csharp, BackendError, BackendRegistry, Capabilities, Host, Maturity, Value,
};

struct NoHost;
impl Host for NoHost {
    fn call(&mut self, _name: &str, _args: &[Value]) -> Value {
        Value::Nil
    }
}

/// 记录 log、并让 self_pos 返回三维数组的测试宿主（驱动文件信箱桥）。
struct MailboxHost {
    logs: Vec<String>,
}

impl MailboxHost {
    fn new() -> Self {
        MailboxHost { logs: Vec::new() }
    }
}

impl Host for MailboxHost {
    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        match name {
            "log" => {
                let msg = args.first().map(Value::as_str).unwrap_or_default();
                self.logs.push(msg);
                Value::Num(1.0)
            }
            "self_pos" => Value::Arr(Rc::new(RefCell::new(vec![
                Value::Num(1.0),
                Value::Num(2.0),
                Value::Num(3.0),
            ]))),
            _ => Value::Nil,
        }
    }
}

fn csharp_ready() -> bool {
    csharp::toolchain_available()
}

fn compile_ok(src: &str) -> Box<dyn becf_script::CompiledScript> {
    let backend = csharp::backend();
    backend
        .compile(src)
        .unwrap_or_else(|e| panic!("C# 编译应成功：{e}\n源码:\n{src}"))
}

// Value 未派生 PartialEq（内含 Rc<RefCell>），这里按标量变体提取比较。
fn as_str(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        other => panic!("期望 Str，得到 {other:?}"),
    }
}
fn as_num(v: &Value) -> f64 {
    match v {
        Value::Num(n) => *n,
        other => panic!("期望 Num，得到 {other:?}"),
    }
}
fn as_bool(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        other => panic!("期望 Bool，得到 {other:?}"),
    }
}

#[test]
fn info_is_experimental_but_honest_caps() {
    let info = csharp::backend().info();
    assert_eq!(info.id, "csharp");
    assert_eq!(info.language, "C#");
    assert_eq!(info.extensions, &["cs"]);
    assert_eq!(info.maturity, Maturity::Experimental);
    assert!(info.executable, "已打通编译+字符串事件，应标记 executable=true");
    // 2026-12-13：文件信箱 + P/Invoke 反向桥已通，3D 节点 API 与 UI 位打开。
    assert!(info.caps.supports_3d(), "反向桥已通，应宣称 3d_node_api");
    assert!(info.caps.has(Capabilities::NODE_3D_API));
    assert!(info.caps.has(Capabilities::UI));
    // 未逐项验证的子系统不许谎报。
    assert!(!info.caps.has(Capabilities::NET));
    assert!(!info.caps.has(Capabilities::SAVE));
    assert!(!info.caps.has(Capabilities::AI_DECIDE));
}

#[test]
fn registry_dispatches_cs_and_compiles() {
    if !csharp_ready() {
        return;
    }
    let reg = BackendRegistry::new();
    let info = reg.for_extension("cs").unwrap().info();
    assert_eq!(info.id, "csharp");
    assert_eq!(info.maturity, Maturity::Experimental);

    let src = "public static class RegProbe { public static string on_ping(string s) { return \"pong:\" + s; } }";
    let mut script = reg.compile_for("cs", src).unwrap();
    assert!(script.has_event("ping"));
    let out = script
        .call_event("ping", &[Value::Str("x".into())], &mut NoHost)
        .unwrap()
        .expect("应有返回值");
    assert_eq!(as_str(&out), "pong:x");
}

#[test]
fn string_event_roundtrip_and_arg() {
    if !csharp_ready() {
        return;
    }
    let src = "public static class Greet { public static string on_greet(string name) { return \"hello \" + name; } }";
    let mut script = compile_ok(src);
    assert!(script.has_event("greet"));
    assert!(!script.has_event("missing"));

    let out = script
        .call_event("greet", &[Value::Str("world".into())], &mut NoHost)
        .unwrap()
        .expect("返回 Some");
    assert_eq!(as_str(&out), "hello world");
}

#[test]
fn numeric_and_bool_return_are_typed() {
    if !csharp_ready() {
        return;
    }
    let src = r#"
public static class Types {
    public static double on_num(string s) { return 3.5; }
    public static bool on_flag(string s) { return true; }
}
"#;
    let mut script = compile_ok(src);
    let n = script
        .call_event("num", &[], &mut NoHost)
        .unwrap()
        .unwrap();
    assert!((as_num(&n) - 3.5).abs() < 1e-9);
    let b = script
        .call_event("flag", &[], &mut NoHost)
        .unwrap()
        .unwrap();
    assert!(as_bool(&b));
}

#[test]
fn static_state_persists_across_calls() {
    if !csharp_ready() {
        return;
    }
    let src = r#"
public static class Counter {
    static long n = 0;
    public static long on_bump(string s) { n = n + 1; return n; }
}
"#;
    let mut script = compile_ok(src);
    let first = script
        .call_event("bump", &[], &mut NoHost)
        .unwrap()
        .unwrap();
    let second = script
        .call_event("bump", &[], &mut NoHost)
        .unwrap()
        .unwrap();
    assert!((as_num(&first) - 1.0).abs() < 1e-9);
    assert!((as_num(&second) - 2.0).abs() < 1e-9);
}

#[test]
fn compile_error_carries_line_and_cs_code() {
    if !csharp_ready() {
        return;
    }
    let src = "public static class Bad { public static void on_x(string s) { undefinedName(); } }";
    let err = match csharp::backend().compile(src) {
        Err(e) => e,
        Ok(_) => panic!("非法源码必须编译失败"),
    };
    match err {
        BackendError::Compile { line, col, msg, .. } => {
            assert!(line >= 1, "应带真实行号，实际 line={line}");
            assert!(col >= 1, "应带列号，实际 col={col}");
            assert!(msg.contains("CS"), "诊断应含 CS 错误码，实际: {msg}");
            assert!(
                msg.contains("undefinedName") || msg.contains("不存在"),
                "应保留原始诊断信息，实际: {msg}"
            );
        }
        other => panic!("期望 Compile 错误，得到 {other:?}"),
    }
}

#[test]
fn csharp6_syntax_is_reported_as_version_error() {
    if !csharp_ready() {
        return;
    }
    // 字符串插值是 C#6 语法；本机旧 csc 会报 CS1056/CS1525 等，
    // 若编译器给出 CS1644/CS8059 一类版本错误，则必须带“目标 C# 5”提示。
    let src = "public static class V6 { public static string on_x(string n) { return $\"hi {n}\"; } }";
    let err = match csharp::backend().compile(src) {
        Err(e) => e,
        Ok(_) => panic!("C#6 语法在 C#5 编译器下必须失败"),
    };
    match err {
        BackendError::Compile { line, msg, .. } => {
            assert!(line >= 1);
            assert!(!msg.is_empty());
            // 本机 csc 对插值报 CS1056；无论 CS1056 还是 CS1644，都要明确提示 C#5。
            assert!(
                msg.contains("C# 5"),
                "C#6+ 语法错误应带目标语言版本提示，实际: {msg}"
            );
        }
        other => panic!("期望 Compile 错误，得到 {other:?}"),
    }
}

#[test]
fn missing_event_is_explicit_unsupported() {
    if !csharp_ready() {
        return;
    }
    let src = "public static class Only { public static string on_other(string s) { return \"x\"; } }";
    let mut script = compile_ok(src);
    let err = script
        .call_event("nope", &[], &mut NoHost)
        .unwrap_err();
    match err {
        BackendError::Unsupported(msg) => {
            assert!(msg.contains("on_nope"), "消息应含方法名，实际: {msg}");
        }
        other => panic!("期望 Unsupported，得到 {other:?}"),
    }
}

#[test]
fn managed_exception_is_surfaced_with_message() {
    if !csharp_ready() {
        return;
    }
    let src = r#"
public static class Boom {
    public static string on_boom(string s) {
        throw new System.InvalidOperationException("boom-marker-xyz");
    }
}
"#;
    let mut script = compile_ok(src);
    let err = script
        .call_event("boom", &[], &mut NoHost)
        .unwrap_err();
    match err {
        BackendError::Runtime(msg) => {
            assert!(msg.contains("boom-marker-xyz"), "应回传托管异常消息: {msg}");
            assert!(msg.contains("InvalidOperationException"), "应带异常类型: {msg}");
        }
        other => panic!("期望 Runtime，得到 {other:?}"),
    }
}

#[test]
fn multiple_args_are_rejected_before_clr() {
    if !csharp_ready() {
        return;
    }
    let src = "public static class Two { public static string on_a(string s) { return s; } }";
    let mut script = compile_ok(src);
    let err = script
        .call_event(
            "a",
            &[Value::Num(1.0), Value::Num(2.0)],
            &mut NoHost,
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::Unsupported(_)), "实际: {err:?}");
}

#[test]
fn complex_arg_is_rejected_not_stringified() {
    if !csharp_ready() {
        return;
    }
    use std::cell::RefCell;
    use std::rc::Rc;
    let src = "public static class C { public static string on_a(string s) { return s; } }";
    let mut script = compile_ok(src);
    let arr = Value::Arr(Rc::new(RefCell::new(Vec::new())));
    let err = script
        .call_event("a", &[arr], &mut NoHost)
        .unwrap_err();
    assert!(matches!(err, BackendError::Unsupported(_)), "实际: {err:?}");
}

/// 真实 csc 编译 + CLR Dispatch：C# `BecfHost.Log` / `BecfHost.Call("self_pos")`
/// 经文件信箱回调 Rust Host，脚本拼接后的返回值必须出现在 result 文件里
/// （call_event 从 result 文件解码得到）。
///
/// csc 不可用时显式 eprintln 跳过，绝不假装通过。
#[test]
fn csharp_host_mailbox_roundtrip_with_real_csc() {
    if !csharp_ready() {
        eprintln!(
            "skip csharp_host_mailbox_roundtrip_with_real_csc: csc.exe 不可用（BECF_CSC 未设置且默认路径不存在）"
        );
        return;
    }

    let src = r#"
public static class HostMailboxProbe {
    public static string on_run(string s) {
        BecfHost.Log("hi-from-csharp");
        string p = BecfHost.Call("self_pos", "");
        return "pos=" + p;
    }

    public static string on_unknown(string s) {
        return BecfHost.Call("totally_missing_fn", "");
    }
}
"#;
    let mut script = compile_ok(src);
    let mut host = MailboxHost::new();

    // 1) log + self_pos：脚本返回 "pos=[1,2,3]"，证明请求/响应文件往返成功。
    let out = script
        .call_event("run", &[], &mut host)
        .unwrap_or_else(|e| panic!("on_run Dispatch 应成功：{e}"))
        .expect("应有返回值");
    assert_eq!(as_str(&out), "pos=[1,2,3]");
    assert_eq!(host.logs, vec!["hi-from-csharp"]);

    // 2) 未知名：Rust 回 E<msg>，C# 原样带回，Dispatch 状态仍为 0（不抛托管异常）。
    let unknown = script
        .call_event("unknown", &[], &mut host)
        .unwrap_or_else(|e| panic!("on_unknown 不应把 E 当托管异常：{e}"))
        .expect("应有返回值");
    let text = as_str(&unknown);
    assert!(
        text.starts_with('E'),
        "未知名应原样回 E 行，实际 result 解码为：{text}"
    );
    assert!(
        text.contains("totally_missing_fn"),
        "E 消息应带函数名：{text}"
    );
}

/// 打包预检查公开 API：`csharp::check_source` / `CsDiag` / `csc_available`。
#[test]
fn check_source_public_export_reports_errors() {
    if !csharp::csc_available() {
        eprintln!("skip check_source_public_export: csc.exe 不可用");
        return;
    }
    csharp::check_source("public static class A { }", "a.cs").unwrap();

    let errs: Vec<csharp::CsDiag> = csharp::check_source(
        "public static class B {\n    void x() { undefinedName(); }\n}\n",
        "proj/b.cs",
    )
    .unwrap_err();
    let d = errs
        .iter()
        .find(|d| d.line >= 1 && d.code.starts_with("CS"))
        .expect("应至少一条带行号的 CS 诊断");
    assert_eq!(d.line, 2, "用户源第 2 行，实际 {}", d.line);
    assert!(d.file.ends_with("b.cs"), "file 应回显逻辑名：{}", d.file);
}

/// 模拟 becf-script 单独测试（进程里没有可导出 `becf_cs_host_call` 的宿主 cdylib）：
/// C# `Becf.Host.Call` 的 DllImport 失败必须被 C# 自己 catch 成 JSON 错误信封，
/// Dispatch 仍返回状态 0，绝不能让进程崩溃或把异常抛成托管异常状态 1。
#[test]
fn pinvoke_missing_cdylib_returns_json_error_not_crash() {
    if !csharp_ready() {
        eprintln!("skip pinvoke_missing_cdylib: csc.exe 不可用");
        return;
    }

    // 强制一个确定不存在的宿主 DLL 名（harness 编译期读取该环境变量）。
    let prev = std::env::var_os("BECF_CSHARP_HOST_DLL");
    std::env::set_var("BECF_CSHARP_HOST_DLL", "becf_missing_host_xyz.dll");

    let src = r#"
public static class PiMissingProbe {
    public static string on_pi(string s) {
        return Becf.Host.Call("log", "hi");
    }
}
"#;
    let compile = csharp::backend().compile(src);

    // 编译完成后立即恢复环境（DLL 名已固化进 IL）。
    match prev {
        Some(v) => std::env::set_var("BECF_CSHARP_HOST_DLL", v),
        None => std::env::remove_var("BECF_CSHARP_HOST_DLL"),
    }

    let mut script = compile.unwrap_or_else(|e| panic!("编译应成功：{e}"));
    let out = script
        .call_event("pi", &[], &mut NoHost)
        .unwrap_or_else(|e| panic!("DllNotFound 应在 C# 内被捕获，不应变成 Rust Err：{e}"))
        .expect("应有返回值");
    let reply = as_str(&out);
    eprintln!("[pinvoke-missing] C# 原始返回：{reply}");
    assert!(reply.contains("\"ok\":false"), "应为错误 JSON 信封：{reply}");
    assert!(
        reply.contains("DllNotFoundException") || reply.contains("err"),
        "应明确报告 DLL/符号缺失：{reply}"
    );
}
