//! 脚本函数作为一等值（FuncRef）的回归测试。
//!
//! 覆盖：`var f = cb; f()`、把回调作为参数传递、函数存进字典再调用、
//! 跨库传递回调。函数值只携带函数原型 ID，不捕获定义时的局部环境。
//!
//! 运行：`cargo test -p becf-script --test js2becf_funcref`

use becf_script::js2becf_shim::JsShimHost;
use becf_script::{compile_named, Value, Vm};

fn run(src: &str, func: &str) -> Value {
    let prog = compile_named(src, "funcref_test.becf").expect("编译失败");
    let mut vm = Vm::new(&prog);
    let mut host = JsShimHost::new();
    vm.run_init(&prog, &mut host).expect("init 失败");
    vm.call_function(&prog, func, &[], &mut host)
        .expect("调用失败")
        .expect("无返回值")
}

#[test]
fn function_name_evaluates_to_value_and_is_callable() {
    let src = r#"
fn double(x) { return x * 2; }

fn run() {
    let f = double;
    return f(21);
}
"#;
    assert_eq!(run(src, "run").num(), 42.0);
}

#[test]
fn function_passed_as_argument_callback() {
    // 回调作为参数传递
    let src = r#"
fn double(x) { return x * 2; }

fn apply(sec, cb) { return cb(sec); }

fn run() {
    return apply(3, double);
}
"#;
    assert_eq!(run(src, "run").num(), 6.0);
}

#[test]
fn function_stored_in_dict_and_called_from_field() {
    // 函数存进字典，再按字段取出调用
    let src = r#"
fn bump() { return 7; }

fn run() {
    let t = {"fn": bump, "left": 0.5};
    return t["fn"]();
}
"#;
    assert_eq!(run(src, "run").num(), 7.0);
}

#[test]
fn forward_reference_works() {
    // 函数在文件后面定义时，前面的引用也应拿到 Func 值
    let src = r#"
fn run() {
    let f = later;
    return f(5);
}

fn later(x) { return x + 100; }
"#;
    assert_eq!(run(src, "run").num(), 105.0);
}

#[test]
fn same_builtin_works_on_function_values() {
    let src = r#"
fn a() { return 1; }
fn b() { return 1; }

fn run() {
    let f = a;
    let g = a;
    return [same(f, g), same(f, b)];
}
"#;
    match run(src, "run") {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), 1.0, "同一个函数必须同一");
            assert_eq!(v[1].num(), 0.0, "不同函数必须不同一");
        }
        other => panic!("不是数组: {other:?}"),
    }
}

/// 跨库把回调传进 `dr.*` 库（库内保存回调并调用）。
/// 回调定义在主线脚本里）。这条验证 `merge_imports` 的 `Value::Func` 重定位
/// （compiler.rs `Value::Func(i) => Value::Func(base_func + *i)`）确实覆盖函数值常量。
#[test]
fn callback_passed_into_library_after_merge() {
    use becf_script::library::FileLibraryResolver;
    use becf_script::{compile_with_options, CompileOptions};
    use std::fs;

    let tmp = std::env::temp_dir().join(format!("becf_funcref_lib_{}", std::process::id()));
    let lib_dir = tmp.join("libs");
    fs::create_dir_all(&lib_dir).unwrap();
    fs::write(
        lib_dir.join("dr.cbtest.becf"),
        r#"
// 模拟一个保存回调并在“到期”时调用的库
export func fire_once(cb, x) {
    return cb(x);
}
export func twice(cb, x) {
    return cb(cb(x));
}
"#,
    )
    .unwrap();

    let mut resolver = FileLibraryResolver::new(&tmp);
    let main_src = r#"
from dr.cbtest import fire_once, twice

fn inc(v) { return v + 1; }

fn run() {
    return [fire_once(inc, 10), twice(inc, 10)];
}
"#;
    let mut opts = CompileOptions::new("funcref_lib_main.becf");
    opts.resolver = Some(&mut resolver);
    let compiled = compile_with_options(main_src, opts).expect("跨库编译失败");
    let prog = compiled.program;
    let mut vm = Vm::new(&prog);
    let mut host = JsShimHost::new();
    vm.run_init(&prog, &mut host).expect("init 失败");
    let ret = vm
        .call_function(&prog, "run", &[], &mut host)
        .expect("run 调用失败")
        .expect("无返回");
    match ret {
        Value::Arr(v) => {
            let v = v.borrow();
            assert_eq!(v[0].num(), 11.0, "库里调用主线回调");
            assert_eq!(v[1].num(), 12.0, "二次调用");
        }
        other => panic!("不是数组: {other:?}"),
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn timer_queue_semantics_like_after_updateTimers() {
    // 计时器队列语义：先减后触发、倒序删除
    let src = r#"
fn tick(t, dt, out) {
    t["left"] = t["left"] - dt;
    if (t["left"] <= 0) { push(out, t["n"]); return 1; }
    return 0;
}

fn run() {
    let out = [];
    let timers = [
        {"n": "a", "left": 0.10, "fn": tick},
        {"n": "b", "left": 0.25, "fn": tick},
        {"n": "c", "left": 0.10, "fn": tick}
    ];
    let dt = 0.05;
    let step = 0;
    while (step < 6) {
        let i = 0;
        while (i < len(timers)) {
            let fired = timers[i]["fn"](timers[i], dt, out);
            if (fired == 1) { splice(timers, i, 1); } else { i = i + 1; }
        }
        step = step + 1;
    }
    return out;
}
"#;
    match run(src, "run") {
        Value::Arr(v) => {
            let names: Vec<String> = v.borrow().iter().map(|x| x.as_str()).collect();
            // 0.10s 在 dt=0.05 的第 2 帧到期；两帧后（t=0.10）a、c 同帧触发，顺序按数组序
            assert_eq!(names, vec!["a".to_string(), "c".to_string(), "b".to_string()]);
        }
        other => panic!("不是数组: {other:?}"),
    }
}
