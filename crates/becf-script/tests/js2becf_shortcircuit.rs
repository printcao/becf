//! `&&` / `||` 短路与值语义的回归测试。
//!
//! 背景：原实现把两侧都求值再压 `Bool`——既不短路（`t.owner && t.owner.dead` 在 owner=nil 时
//! 会对 nil 取字段直接抛错），也不是 JS 的值语义（`a && b` 应返回 a 或 b 本身）。
//! 对应源码调用点：combat/attacks.js:182 `t.owner && t.owner.dead`、
//! `!owner || same(...)`（cancelTimers）、types/duel 里的 `x && x.f()` 形态。
//!
//! 运行：`cargo test -p becf-script --test js2becf_shortcircuit`

use becf_script::js2becf_shim::JsShimHost;
use becf_script::{compile_named, Value, Vm};

fn run(src: &str, func: &str) -> Value {
    let prog = compile_named(src, "shortcircuit.becf").expect("编译失败");
    let mut vm = Vm::new(&prog);
    let mut host = JsShimHost::new();
    vm.run_init(&prog, &mut host).expect("init 失败");
    vm.call_function(&prog, func, &[], &mut host)
        .expect("调用失败")
        .expect("无返回值")
}

#[test]
fn and_does_not_evaluate_rhs_when_lhs_falsy() {
    // 对应 attacks.js:182：owner 为 nil 时右侧 `t.owner.dead` 不得求值
    let src = r#"
fn run() {
    let owner = nil;
    let t = {"owner": owner};
    if (t["owner"] && t["owner"]["dead"]) { return 1; }
    return 0;
}
"#;
    assert_eq!(run(src, "run").num(), 0.0);
}

#[test]
fn or_does_not_evaluate_rhs_when_lhs_truthy() {
    let src = r#"
fn boom() { return 1 / 0; }
fn run() {
    let owner = {"n": 1};
    if (owner || boom()) { return 7; }
    return 0;
}
"#;
    assert_eq!(run(src, "run").num(), 7.0);
}

#[test]
fn and_or_return_operand_values_not_bools() {
    let src = r#"
fn run() {
    let a = 0 && 5;      // 0 为假 -> 返回 0
    let b = 3 && 5;      // 3 为真 -> 返回 5
    let c = 7 || 9;      // 7 为真 -> 返回 7
    let d = nil || "x";  // nil 为假 -> 返回 "x"
    return [a, b, c, d];
}
"#;
    match run(src, "run") {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), 0.0);
            assert_eq!(v[1].num(), 5.0);
            assert_eq!(v[2].num(), 7.0);
            assert_eq!(v[3].as_str(), "x");
        }
        other => panic!("不是数组: {other:?}"),
    }
}

#[test]
fn chained_shortcircuit_keeps_order() {
    // `a && b && c` 左结合；c 只在 a、b 都为真时求值
    let src = r#"
fn run() {
    let a = 1;
    let b = 0;
    let c = 9;
    let r = a && b && c;
    let s = a || b || c;
    return [r, s];
}
"#;
    match run(src, "run") {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), 0.0, "a&&b 得 0，不再求 c");
            assert_eq!(v[1].num(), 1.0, "a 为真即短路，得 1");
        }
        other => panic!("不是数组: {other:?}"),
    }
}

#[test]
fn side_effect_only_runs_when_reached() {
    // 用全局计数器验证右侧副作用次数
    let src = r#"
var hits = 0;
fn bump() { hits = hits + 1; return 1; }

fn run() {
    let zero = 0;
    let one = 1;
    let a = zero && bump();
    let b = one || bump();
    let c = one && bump();
    return [hits, a, b, c];
}
"#;
    match run(src, "run") {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), 1.0, "只有 c 那次真调用 bump");
            assert_eq!(v[1].num(), 0.0);
            assert_eq!(v[2].num(), 1.0);
            assert_eq!(v[3].num(), 1.0);
        }
        other => panic!("不是数组: {other:?}"),
    }
}

#[test]
fn nil_guard_chain_like_cancel_timers() {
    // 对应 attacks.js:178-180 风格的 `!owner || same(...)`
    let src = r#"
fn cancel_match(owner, item) {
    if (!owner || same(item["owner"], owner)) { return 1; }
    return 0;
}
fn run() {
    let a = cancel_match(nil, {"owner": nil});
    let b = cancel_match(nil, {"owner": {"x": 1}});
    let o = {"x": 1};
    let c = cancel_match(o, {"owner": o});
    let d = cancel_match(o, {"owner": {"x": 1}});
    return [a, b, c, d];
}
"#;
    match run(src, "run") {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), 1.0, "owner 为 nil 时全命中");
            assert_eq!(v[1].num(), 1.0);
            assert_eq!(v[2].num(), 1.0, "同引用命中");
            assert_eq!(v[3].num(), 0.0, "内容相同但非同引用不命中");
        }
        other => panic!("不是数组: {other:?}"),
    }
}
