//! `==` / `!=` 与 nil 的宽松相等语义回归测试。
//!
//! 背景：`eq_value` 的兜底是 `self.num() == o.num()`，而 Nil 的 `num()` 是 0，
//! 于是 `0 == nil`、`false == nil` 被判为真。JS 语义里 `null`/`undefined` **只彼此相等**，
//! 与 0 / false / "" 都不等。
//!
//! 影响面：所有 `x == nil` 形式的 `??` 守卫。原作 `e.atkMul ?? 1`（combat/attacks.js:48）
//! 在 atkMul=0 时被误判成"缺省"回退成 1、`o.damage ?? 10`（:125）在 damage=0 时回退成 10，
//! 使 `mul_zero` / `orb_zero` 两组对拍失败。
//!
//! 运行：`cargo test -p becf-script --test nil_eq`

use becf_script::js2becf_shim::JsShimHost;
use becf_script::{compile_named, Value, Vm};

fn run(src: &str, func: &str) -> Value {
    let prog = compile_named(src, "nil_eq.becf").expect("编译失败");
    let mut vm = Vm::new(&prog);
    let mut host = JsShimHost::new();
    vm.run_init(&prog, &mut host).expect("init 失败");
    vm.call_function(&prog, func, &[], &mut host)
        .expect("调用失败")
        .expect("无返回值")
}

#[test]
fn zero_is_not_nil() {
    // attacks.js:48 `e.atkMul ?? 1`：0 是合法值，不能当缺省
    let src = r#"
fn run() {
    let x = 0;
    let y = nil;
    return [x == nil, x != nil, y == nil, y != nil];
}
"#;
    let v = run(src, "run");
    let Value::Arr(a) = v else { panic!("应返回数组") };
    let a = a.borrow();
    assert_eq!(a[0].truthy(), false, "0 == nil 必须为 false");
    assert_eq!(a[1].truthy(), true, "0 != nil 必须为 true");
    assert_eq!(a[2].truthy(), true, "nil == nil 必须为 true");
    assert_eq!(a[3].truthy(), false, "nil != nil 必须为 false");
}

#[test]
fn false_and_empty_string_are_not_nil() {
    let src = r#"
fn run() {
    return [false == nil, "" == nil];
}
"#;
    let v = run(src, "run");
    let Value::Arr(a) = v else { panic!("应返回数组") };
    let a = a.borrow();
    assert_eq!(a[0].truthy(), false, "false == nil 必须为 false");
    assert_eq!(a[1].truthy(), false, "'' == nil 必须为 false");
}

#[test]
fn js_loose_equality_still_holds_between_numbers_and_bools() {
    // JS：0 == false、1 == true、"1" == 1
    let src = r#"
fn run() {
    return [0 == false, 1 == true, "1" == 1];
}
"#;
    let v = run(src, "run");
    let Value::Arr(a) = v else { panic!("应返回数组") };
    let a = a.borrow();
    assert!(a[0].truthy());
    assert!(a[1].truthy());
    assert!(a[2].truthy());
}

#[test]
fn containers_and_funcs_are_not_equal_to_nil_or_zero() {
    let src = r#"
fn cb() { return 1; }
fn run() {
    let d = {"a": 1};
    let arr = [1];
    return [d == nil, arr == nil, d == 0, cb == nil, cb == 0];
}
"#;
    let v = run(src, "run");
    let Value::Arr(a) = v else { panic!("应返回数组") };
    let a = a.borrow();
    for (i, got) in a.iter().enumerate() {
        assert_eq!(got.truthy(), false, "第 {} 项必须为 false", i);
    }
}

#[test]
fn nil_guard_pattern_used_by_libs() {
    // 库里的写法：`if (v == nil) { v = 缺省 }`，v=0 时不得触发
    let src = r#"
fn coerce(mul) {
    if (mul == nil) { mul = 1; }
    return mul * 10;
}
fn run() {
    return [coerce(0), coerce(nil), coerce(2)];
}
"#;
    let v = run(src, "run");
    let Value::Arr(a) = v else { panic!("应返回数组") };
    let a = a.borrow();
    assert_eq!(a[0].num(), 0.0, "0 不能回退成 1");
    assert_eq!(a[1].num(), 10.0, "nil 回退成 1");
    assert_eq!(a[2].num(), 20.0);
}
