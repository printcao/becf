//! `Math.min/max` 变参与"字符串非数字键取下标返回 nil"的回归测试。
//!
//! 缺口背景（`gameplay/` 第一批 spells 移植时实测）：
//! 1. `min/max` 旧实现只读前两个参数，`Math.min(a,b,c)`（`spells/projectiles.js`
//!    的 impact 三向取最小）第三个被**静默忽略**——不报错但结果错；
//! 2. 字符串下标旧实现无条件 `key.num()`，`'E'.cfg` 返回首字符 `'E'`，
//!    于是 `el.cfg?.x` 这类可选字段探测被误判为"有字段"。
//!
//! 运行：`cargo test -p becf-script --test builtin_arity`

use becf_script::{compile_named, Value, Vm};

fn run(src: &str, func: &str) -> Value {
    let prog = compile_named(src, "builtin_arity.becf").expect("编译失败");
    let mut vm = Vm::new(&prog);
    let mut host = becf_script::js2becf_shim::JsShimHost::new();
    vm.run_init(&prog, &mut host).expect("init 失败");
    vm.call_function(&prog, func, &[], &mut host)
        .expect("调用失败")
        .expect("无返回值")
}

#[test]
fn min_max_are_variadic() {
    let src = r#"
fn run() {
    return [min(3, 1, 2), max(3, 1, 2), min(5, 4), max(-1, -7, -3), min(2, 2, 2)];
}
"#;
    match run(src, "run") {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), 1.0, "min(3,1,2) 必须是 1（第三参不能被忽略）");
            assert_eq!(v[1].num(), 3.0, "max(3,1,2) 必须是 3");
            assert_eq!(v[2].num(), 4.0);
            assert_eq!(v[3].num(), -1.0, "max(-1,-7,-3) 是 -1");
            assert_eq!(v[4].num(), 2.0);
        }
        other => panic!("不是数组: {other:?}"),
    }
}

#[test]
fn empty_min_max_follow_js_identity() {
    // JS: Math.min() === Infinity，Math.max() === -Infinity
    let src = r#"
fn run() {
    return [min(), max()];
}
"#;
    match run(src, "run") {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), f64::INFINITY);
            assert_eq!(v[1].num(), f64::NEG_INFINITY);
        }
        other => panic!("不是数组: {other:?}"),
    }
}

#[test]
fn string_index_by_non_numeric_key_is_nil() {
    // `'E'.cfg` 在 JS 里是 undefined；不能被当成下标 0 返回 'E'
    let src = r#"
fn run() {
    let s = "E";
    let a = s["cfg"];
    let b = s["0"];
    let c = s["1"];
    return [a == nil, b, c == nil];
}
"#;
    match run(src, "run") {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), 1.0, "非数字键必须返回 nil");
            assert_eq!(v[1].as_str(), "E", "数字串键仍按字符取");
            assert_eq!(v[2].num(), 1.0, "越界返回 nil");
        }
        other => panic!("不是数组: {other:?}"),
    }
}

#[test]
fn string_index_by_number_still_works() {
    let src = r#"
fn run() {
    let s = "abc";
    return [s[0], s[1], s[2], s[3] == nil];
}
"#;
    match run(src, "run") {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].as_str(), "a");
            assert_eq!(v[1].as_str(), "b");
            assert_eq!(v[2].as_str(), "c");
            assert_eq!(v[3].num(), 1.0);
        }
        other => panic!("不是数组: {other:?}"),
    }
}
