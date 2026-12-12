//! F 线内嵌调用测试：`lua("...")` 真执行（Lua 5.4）。
//!
//! 覆盖：1+2 真值、类型往返（number/string/bool/array/map/嵌套）、
//! 多行原始字符串、语句形式、Lua→BECF 宿主参数转换、BECF→Lua 函数拒绝、
//! 3D 运行期拒绝（含函数名/caps/双坐标）、50ms 超时（直连 + VM）、
//! 双坐标错误、非字符串/参数个数错误、`[[...]]` 与嵌套数组的歧义回归。
//!
//! 运行：`cargo test -p becf-script --test f_embed_lua`

use becf_script::embed::{EmbedErrorKind, EmbedLang};
use becf_script::compiler::compile_named;
use becf_script::{Host, Value, Vm};

/// 记录宿主调用，并可配置返回值（用于 BECF→Lua 方向的函数拒绝测试）。
struct RecHost {
    calls: Vec<(String, Vec<Value>)>,
    ret: Value,
}

impl Default for RecHost {
    fn default() -> Self {
        Self {
            calls: Vec::new(),
            ret: Value::Nil,
        }
    }
}

impl Host for RecHost {
    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        self.calls.push((name.to_string(), args.to_vec()));
        self.ret.clone()
    }
}

fn run_named(src: &str, file: &str, host: &mut dyn Host) -> Result<Value, String> {
    let prog = compile_named(src, file).map_err(|es| {
        es.iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    let mut vm = Vm::new(&prog);
    vm.run_init(&prog, host).map_err(|e| e.to_string())?;
    vm.call_function(&prog, "main", &[], host)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "main 未返回值".to_string())
}

fn run(src: &str, host: &mut dyn Host) -> Result<Value, String> {
    run_named(src, "f_embed.becf", host)
}

#[test]
fn lua_add_returns_three() {
    // NC-01：必须由真实 Lua 5.4 计算，不能是字符串特判。
    let src = "fn main() { return lua(\"return 1+2\"); }";
    let mut h = RecHost::default();
    let v = run(src, &mut h).unwrap();
    assert_eq!(v.num(), 3.0);
}

#[test]
fn lua_scalar_type_roundtrip() {
    let mut h = RecHost::default();

    let n = run("fn main(){ return lua(\"return 42\"); }", &mut h).unwrap();
    assert_eq!(n.num(), 42.0);

    let s = run("fn main(){ return lua(\"return 'hi'\"); }", &mut h).unwrap();
    assert_eq!(s.as_str(), "hi");

    let b = run("fn main(){ return lua(\"return true\"); }", &mut h).unwrap();
    assert!(matches!(b, Value::Bool(true)));

    let nil = run("fn main(){ return lua(\"return nil\"); }", &mut h).unwrap();
    assert!(matches!(nil, Value::Nil));
}

#[test]
fn lua_table_array_and_dict_roundtrip() {
    let mut h = RecHost::default();
    let v = run(
        r#"fn main(){ return lua("return {s='hi', b=true, n=3, arr={10,20,30}}"); }"#,
        &mut h,
    )
    .unwrap();
    let m = match v {
        Value::Map(m) => m,
        other => panic!("期望 Map，实际 {:?}", other),
    };
    let m = m.borrow();
    assert_eq!(m["s"].as_str(), "hi");
    assert!(matches!(m["b"], Value::Bool(true)));
    assert_eq!(m["n"].num(), 3.0);
    let arr = match &m["arr"] {
        Value::Arr(a) => a.clone(),
        other => panic!("期望 Arr，实际 {:?}", other),
    };
    let arr = arr.borrow();
    assert_eq!(arr.len(), 3);
    assert_eq!(arr[0].num(), 10.0);
    assert_eq!(arr[2].num(), 30.0);
}

#[test]
fn lua_nested_table_shallow_data_conversion() {
    // 嵌套纯数据表仍递归转换（"浅"指不保留 metatable/对象身份/函数）。
    let mut h = RecHost::default();
    let v = run(
        r#"fn main(){ return lua("return {a={1,2}, d={x='y'}}"); }"#,
        &mut h,
    )
    .unwrap();
    let m = match v {
        Value::Map(m) => m,
        other => panic!("期望 Map，实际 {:?}", other),
    };
    let m = m.borrow();
    let a = match &m["a"] {
        Value::Arr(a) => a.clone(),
        other => panic!("期望嵌套 Arr，实际 {:?}", other),
    };
    assert_eq!(a.borrow()[1].num(), 2.0);
    let d = match &m["d"] {
        Value::Map(d) => d.clone(),
        other => panic!("期望嵌套 Map，实际 {:?}", other),
    };
    assert_eq!(d.borrow()["x"].as_str(), "y");
}

#[test]
fn lua_multiline_raw_string_literal() {
    // r"..." 原始串：跨行且不处理反斜杠转义。
    let src = r#"fn main() {
  var r = lua(r"local a = 1
return a + 2");
  return r;
}"#;
    let mut h = RecHost::default();
    let v = run(src, &mut h).unwrap();
    assert_eq!(v.num(), 3.0);
}

#[test]
fn lua_ordinary_quoted_multiline_string() {
    // 普通双引号串也允许字面换行（lexer 既有行为）。
    let src = "fn main(){ return lua(\"return 1+\\n2\"); }";
    let mut h = RecHost::default();
    let v = run(src, &mut h).unwrap();
    assert_eq!(v.num(), 3.0);
}

#[test]
fn double_bracket_nested_array_not_misread_as_raw_string() {
    // 回归：`[[0.0, wlen]]` 是 BECF 嵌套数组（room_elaina_home.becf:3659），
    // 不能因为 Lua 长括号语法而把 `[[` 一律当原始串。
    let src = "fn main(){ var p = [[1,2],[3,4]]; return p[1][0]; }";
    let mut h = RecHost::default();
    let v = run(src, &mut h).unwrap();
    assert_eq!(v.num(), 3.0);
}

#[test]
fn lua_statement_form_has_side_effect_and_balanced_stack() {
    let mut h = RecHost::default();
    let src = r#"fn main() {
  lua("bb_set('ui.x', 7)");
  var y = 41;
  return y + 1;
}"#;
    let v = run(src, &mut h).unwrap();
    assert_eq!(v.num(), 42.0);
    assert_eq!(h.calls.len(), 1);
    assert_eq!(h.calls[0].0, "bb_set");
    assert_eq!(h.calls[0].1[0].as_str(), "ui.x");
    assert_eq!(h.calls[0].1[1].num(), 7.0);
}

#[test]
fn lua_host_args_converted_from_lua_table() {
    let mut h = RecHost::default();
    let src = r#"fn main(){ lua("bb_set('k', {1,2,3})"); return 1; }"#;
    run(src, &mut h).unwrap();
    let (name, args) = h.calls.first().unwrap();
    assert_eq!(name, "bb_set");
    assert_eq!(args[0].as_str(), "k");
    match &args[1] {
        Value::Arr(a) => assert_eq!(a.borrow().len(), 3),
        other => panic!("期望数组参数，实际 {:?}", other),
    }
}

#[test]
fn lua_function_returned_from_host_is_rejected_not_silently_nil() {
    // BECF→Lua 方向：宿主返回函数值时必须明确报错，不能静默转 nil。
    let mut h = RecHost::default();
    h.ret = Value::Func(0);
    let src = r#"fn main(){ var x = lua("return bb_get('k')"); return 1; }"#;
    let err = run(src, &mut h).unwrap_err();
    assert!(
        err.contains("函数") || err.contains("Runtime"),
        "实际错误: {err}"
    );
}

#[test]
fn lua_3d_call_rejected_at_runtime_with_name_and_caps() {
    // 运行期拒绝（静态编译通过），并附被拒函数名与 caps 名。
    for fname in ["set_position3", "node_box", "camera_set", "world_to_screen"] {
        let src = format!(
            "fn main() {{\n  var r = lua(\"{fname}(1,2,3)\");\n  return r;\n}}"
        );
        let mut h = RecHost::default();
        let err = run_named(&src, "f3.becf", &mut h).unwrap_err();
        assert!(err.contains("Dim3Rejected"), "fname={fname} err={err}");
        assert!(err.contains(fname), "fname={fname} err={err}");
        assert!(err.contains("3d_node_api"), "fname={fname} err={err}");
        // 双坐标：BECF 第 2 行（调用行）+ Lua 第 1 行。
        assert!(err.contains("f3.becf:2"), "fname={fname} err={err}");
        assert!(err.contains("lua:1"), "fname={fname} err={err}");
    }
}

#[test]
fn lua_timeout_interrupts_infinite_loop_direct() {
    // 直连执行器：10ms 预算，连跑 5 次必须稳定 Timeout（不许 flaky）。
    let mut eval = becf_script::lua_exec::embed_eval().expect("Lua 执行器应可用");
    for _ in 0..5 {
        let e = eval
            .eval("while true do end", 10)
            .expect_err("死循环必须被超时中断");
        assert_eq!(e.kind, EmbedErrorKind::Timeout);
        assert!(e.msg.contains("10ms"), "{}", e.msg);
    }
}

#[test]
fn lua_timeout_vm_default_budget() {
    // VM 端默认 50ms 预算也能中断。
    let src = "fn main() {\n  var r = lua(\"while true do end\");\n  return r;\n}";
    let mut h = RecHost::default();
    let err = run_named(src, "timeout.becf", &mut h).unwrap_err();
    assert!(err.contains("Timeout"), "实际: {err}");
    assert!(err.contains("timeout.becf:2"), "实际: {err}");
}

#[test]
fn lua_runtime_error_has_dual_coordinates() {
    // BECF 文件:行（parser AST span）+ Lua 自身报错行。
    let src = "fn main() {\n  var r = lua(\"local x = 1\\nreturn x + nil\");\n  return r;\n}";
    let mut h = RecHost::default();
    let err = run_named(src, "scripts/x.becf", &mut h).unwrap_err();
    assert!(err.contains("scripts/x.becf:2"), "实际: {err}");
    assert!(err.contains("lua:2"), "实际: {err}");
    assert!(err.contains("Runtime"), "实际: {err}");
}

#[test]
fn lua_non_string_argument_is_runtime_error() {
    let mut h = RecHost::default();
    let err = run("fn main(){ var r = lua(123); return r; }", &mut h).unwrap_err();
    assert!(err.contains("Runtime"), "实际: {err}");
    assert!(err.contains("字符串"), "实际: {err}");
}

#[test]
fn lua_wrong_argument_count_is_runtime_error() {
    let mut h = RecHost::default();
    let err = run(
        "fn main(){ var r = lua(\"a\", \"b\"); return r; }",
        &mut h,
    )
    .unwrap_err();
    assert!(err.contains("Runtime"), "实际: {err}");
    assert!(err.contains("恰好 1 个"), "实际: {err}");
}

#[test]
fn lua_unsupported_error_shape() {
    // 直接验证双坐标格式化对 Unsupported 的形态（Python 未接时走同一函数）。
    let e = becf_script::embed::EmbedError::unsupported(EmbedLang::Lua, "Lua 未启用");
    let s = becf_script::embed::format_dual_error("a.becf", 7, &e);
    assert!(s.contains("[Unsupported]"));
    assert!(s.contains("a.becf:7"));
    assert!(s.contains("lua"));
}
