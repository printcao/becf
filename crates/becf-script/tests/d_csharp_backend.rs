//! D 线（C# 适配）集成测试：csc 编译 + CLR 字符串事件调用。
//!
//! 这些测试在本机（.NET Framework 4.x csc + CLR v4）真实执行；若缺少 csc
//! （例如非 Windows CI），编译/调用类用例直接 return（计为通过但不验证），
//! 不允许在无工具链环境里伪造成功。
//!
//! 注意：C# 源码严格停在 C# 5（本机 csc 4.8.9221.0），不要用字符串插值/元组等。

use becf_script::{
    csharp, BackendError, BackendRegistry, Capabilities, Host, Maturity, Value,
};

struct NoHost;
impl Host for NoHost {
    fn call(&mut self, _name: &str, _args: &[Value]) -> Value {
        Value::Nil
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
    // 宿主反向桥未通：8 个宿主子系统位均为 false，且不宣称 3D。
    assert_eq!(info.caps, Capabilities::NONE);
    assert!(!info.caps.supports_3d());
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
