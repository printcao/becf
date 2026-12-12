//! 新增内建 `same` / `splice` / `random` 的行为与对拍确定性测试。
//!
//! 出处：
//! - `same`：combat/enemy.js:305 `this.atk === a`、combat/attacks.js:178 `timers[i].owner === owner`
//! - `splice`：combat/attacks.js:178/184 `timers.splice(i, 1)`
//! - `random`：combat/types.js:69/92/116/160/215/308/319/361、combat/enemy.js:81、combat/duel.js:107/109/118
//!
//! 运行：`cargo test -p becf-script --test js2becf_builtins`

use becf_script::js2becf_shim::JsShimHost;
use becf_script::{clear_random_sequence, compile_named, set_random_seed, set_random_sequence, Value, Vm};

fn run(src: &str, func: &str) -> Value {
    let prog = compile_named(src, "builtins_test.becf").expect("编译失败");
    let mut vm = Vm::new(&prog);
    let mut host = JsShimHost::new();
    vm.run_init(&prog, &mut host).expect("init 失败");
    vm.call_function(&prog, func, &[], &mut host)
        .expect("调用失败")
        .expect("无返回值")
}

fn arr(v: &Value) -> Vec<Value> {
    match v {
        Value::Arr(a) => a.borrow().clone(),
        other => panic!("不是数组: {other:?}"),
    }
}

#[test]
fn same_is_identity_for_containers() {
    let src = r#"
fn run() {
    let a = [1, 2];
    let b = a;
    let c = [1, 2];
    let d = {"k": 1};
    let e = {"k": 1};
    return [same(a, b), same(a, c), same(d, e), same(a, a), same(1, 1), same("x", "x")];
}
"#;
    let r = arr(&run(src, "run"));
    assert_eq!(r[0].num(), 1.0, "别名必须同一");
    assert_eq!(r[1].num(), 0.0, "内容相同但不同对象必须不同一");
    assert_eq!(r[2].num(), 0.0, "字典同理");
    assert_eq!(r[3].num(), 1.0);
    assert_eq!(r[4].num(), 1.0, "标量按值");
    assert_eq!(r[5].num(), 1.0);
}

#[test]
fn same_distinguishes_after_reassign() {
    // 对应 attacks.js:178：遍历 timers 找 owner 相同的项
    let src = r#"
fn run() {
    let ownerA = {"n": "a"};
    let ownerB = {"n": "b"};
    let timers = [{"owner": ownerA}, {"owner": ownerB}];
    let found = -1;
    for (let i = 0; i < len(timers); i = i + 1) {
        if (same(timers[i]["owner"], ownerB)) { found = i; }
    }
    return found;
}
"#;
    assert_eq!(run(src, "run").num(), 1.0);
}

#[test]
fn splice_removes_and_returns_removed() {
    let src = r#"
fn run() {
    let a = [10, 20, 30, 40];
    let out = splice(a, 1, 2);
    return [len(a), len(out), a[0], a[1], out[0], out[1]];
}
"#;
    let r = arr(&run(src, "run"));
    assert_eq!(r[0].num(), 2.0);
    assert_eq!(r[1].num(), 2.0);
    assert_eq!(r[2].num(), 10.0);
    assert_eq!(r[3].num(), 40.0);
    assert_eq!(r[4].num(), 20.0);
    assert_eq!(r[5].num(), 30.0);
}

#[test]
fn splice_matches_js_edge_cases() {
    // 省略 deleteCount -> 删到尾；start 负数从末尾；插入项
    let src = r#"
fn run() {
    let a = [1, 2, 3, 4, 5];
    let tail = splice(a, 2);             // [3,4,5]
    let a2 = [1, 2, 3];
    let neg = splice(a2, -1, 1);         // 删最后 1 个
    let a3 = [1, 2, 3];
    let ins = splice(a3, 1, 1, 9, 8);    // 替换 2 -> 9,8
    return [len(tail), len(a), neg[0], len(a2), a3[0], a3[1], a3[2], a3[3], len(ins)];
}
"#;
    let r = arr(&run(src, "run"));
    assert_eq!(r[0].num(), 3.0, "tail 长度");
    assert_eq!(r[1].num(), 2.0, "a 剩余");
    assert_eq!(r[2].num(), 3.0, "负数 start 删掉最后一项");
    assert_eq!(r[3].num(), 2.0);
    assert_eq!(r[4].num(), 1.0);
    assert_eq!(r[5].num(), 9.0);
    assert_eq!(r[6].num(), 8.0);
    assert_eq!(r[7].num(), 3.0);
    assert_eq!(r[8].num(), 1.0, "insert 返回被删的 1 项");
}

#[test]
fn splice_in_loop_like_cancel_timers() {
    // 对应 attacks.js:178 cancelTimers：倒序遍历删匹配项
    let src = r#"
fn run() {
    let owner = {"n": 1};
    let other = {"n": 2};
    let timers = [{"owner": owner}, {"owner": other}, {"owner": owner}];
    let i = len(timers) - 1;
    while (i >= 0) {
        if (same(timers[i]["owner"], owner)) { splice(timers, i, 1); }
        i = i - 1;
    }
    return len(timers);
}
"#;
    assert_eq!(run(src, "run").num(), 1.0);
}

#[test]
fn random_replays_injected_sequence() {
    set_random_sequence(vec![0.1, 0.2, 0.3]);
    let src = r#"
fn run() {
    return [random(), random(), random()];
}
"#;
    let r = arr(&run(src, "run"));
    assert!((r[0].num() - 0.1).abs() <= 1e-12);
    assert!((r[1].num() - 0.2).abs() <= 1e-12);
    assert!((r[2].num() - 0.3).abs() <= 1e-12);
    clear_random_sequence();
}

#[test]
fn random_seeded_sequence_is_stable_and_in_range() {
    set_random_seed(314159);
    let src = r#"
fn run() {
    return [random(), random(), random(), random()];
}
"#;
    let a = arr(&run(src, "run"));
    set_random_seed(314159);
    let b = arr(&run(src, "run"));
    for i in 0..a.len() {
        assert!((a[i].num() - b[i].num()).abs() <= 1e-12, "同种子必须同序列");
        assert!(a[i].num() >= 0.0 && a[i].num() < 1.0, "必须在 [0,1)");
    }
    // 不同种子应不同（避免常量实现）
    set_random_seed(7);
    let c = arr(&run(src, "run"));
    assert!((c[0].num() - a[0].num()).abs() > 1e-9);
    clear_random_sequence();
}
