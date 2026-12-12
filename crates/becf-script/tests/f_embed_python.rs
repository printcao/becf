//! F 线内嵌调用测试：`python("...")` 走完整 BECF 编译→VM→`pyhost::embed_eval()`。
//!
//! 与 `f_embed_python_missing.rs` 分开：后者用 `BECF_PYTHON_HOME` 缺失目录模拟
//! 后端未接通；本文件在 E 线 CPython 已接通时做真实端到端断言。
//!
//! CPython 解释器与超时原子量是进程内全局状态，所有运行期用例用一把全局锁串行
//! （`cargo test --test f_embed_python -- --test-threads=1` 亦可），并带 10s 硬守护。
//!
//! 运行：`cargo test -p becf-script --test f_embed_python -- --test-threads=1`

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use becf_script::compiler::compile_named;
use becf_script::{Host, Value, Vm};

static PY_LOCK: Mutex<()> = Mutex::new(());

struct TestGuard {
    _m: std::sync::MutexGuard<'static, ()>,
    cancel: Arc<AtomicBool>,
}
impl Drop for TestGuard {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}
fn lock() -> TestGuard {
    let m = PY_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(10));
        if !c.load(Ordering::SeqCst) {
            eprintln!("[F-PY] 单测超过 10s，外层守护强制退出(124)");
            std::process::exit(124);
        }
    });
    TestGuard { _m: m, cancel }
}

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

fn require_pyflow() {
    if let Err(error) = becf_script::pyhost::runtime_status() {
        panic!(
            "pyflow.dll 未 stage，请先跑 tools\\stage-pyflow.ps1；原始错误: {error}"
        );
    }
}

fn compile(src: &str) -> becf_script::Program {
    compile_named(src, "f_py.becf").unwrap_or_else(|es| {
        panic!(
            "python 内嵌语法必须可解析: {}",
            es.iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        )
    })
}

fn run_named(src: &str, file: &str, host: &mut dyn Host) -> Result<Value, String> {
    require_pyflow();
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

// ── 语法/编译层（不初始化 CPython）─────────────────────────────────────────

#[test]
fn python_expression_parses_and_compiles() {
    let prog = compile("fn main(){ var r = python(\"return 1+2\"); return r; }");
    assert_eq!(prog.funcs.len(), 1);
}

#[test]
fn python_statement_parses_and_compiles() {
    let prog = compile(r#"fn main(){ python("bb_set('ui.x', 1)"); return 1; }"#);
    assert_eq!(prog.funcs.len(), 1);
}

#[test]
fn python_raw_multiline_parses() {
    let prog = compile(
        r#"fn main(){
  var r = python(r"x = 1
return x + 2");
  return r;
}"#,
    );
    assert_eq!(prog.funcs.len(), 1);
}

#[test]
fn python_alias_py_parses() {
    let prog = compile("fn main(){ var r = py(\"return 1\"); return r; }");
    assert_eq!(prog.funcs.len(), 1);
}

// ── 端到端：编译 → VM → pyhost::embed_eval() ────────────────────────────────

#[test]
fn e2e_python_return_1_plus_2_through_vm() {
    let _g = lock();
    let mut h = RecHost::default();
    let v = run_named(
        "fn main() {\n  var r = python(\"return 1+2\");\n  return r;\n}",
        "f_py_e2e.becf",
        &mut h,
    )
    .expect("python 1+2 应经 VM 真执行成功");
    eprintln!("[F-PY] python(\"return 1+2\") => {v:?}");
    assert!(
        matches!(v, Value::Num(n) if (n - 3.0).abs() < 1e-9),
        "期望 Num(3.0)，实际 {v:?}"
    );
}

#[test]
fn e2e_python_scalar_and_container_roundtrip() {
    let _g = lock();
    let mut h = RecHost::default();
    // int/float/str/bool/None/list/dict 一次性返回。
    let src = "fn main() {\n  var r = python(\"return {'i':1,'f':2.5,'s':'hi','b':True,'n':None,'l':[1,2,3]}\");\n  return r;\n}";
    let v = run_named(src, "f_py_types.becf", &mut h).expect("类型往返应成功");
    let map = match v {
        Value::Map(m) => m,
        other => panic!("期望 Map，实际 {other:?}"),
    };
    let m = map.borrow();
    assert!(matches!(m.get("i"), Some(Value::Num(n)) if (*n - 1.0).abs() < 1e-9));
    assert!(matches!(m.get("f"), Some(Value::Num(n)) if (*n - 2.5).abs() < 1e-9));
    assert!(matches!(m.get("s"), Some(Value::Str(s)) if s == "hi"));
    assert!(matches!(m.get("b"), Some(Value::Bool(true))));
    assert!(matches!(m.get("n"), Some(Value::Nil)));
    match m.get("l") {
        Some(Value::Arr(a)) => {
            let a = a.borrow();
            assert_eq!(a.len(), 3);
            assert!(matches!(&a[0], Value::Num(n) if (*n - 1.0).abs() < 1e-9));
            assert!(matches!(&a[2], Value::Num(n) if (*n - 3.0).abs() < 1e-9));
        }
        other => panic!("l 应为 Arr，实际 {other:?}"),
    }
}

#[test]
fn e2e_python_host_args_and_return_bidirectional() {
    let _g = lock();
    // Host 返回一个 dict（BECF→Python），Python 再把它 return（Python→BECF）。
    let mut h = RecHost {
        calls: Vec::new(),
        ret: Value::Map(std::rc::Rc::new(std::cell::RefCell::new(
            vec![("ok".to_string(), Value::Bool(true))]
                .into_iter()
                .collect(),
        ))),
    };
    let src = "fn main() {\n  var r = python(\"import becf\\nreturn becf.call('echo', {'a':[1,2],'b':True})\");\n  return r;\n}";
    let v = run_named(src, "f_py_host.becf", &mut h).expect("宿主桥往返应成功");

    // Python→BECF：dict 参数到达 Host。
    assert_eq!(h.calls.len(), 1, "应调用一次 echo");
    assert_eq!(h.calls[0].0, "echo");
    let args = &h.calls[0].1;
    assert_eq!(args.len(), 1);
    match &args[0] {
        Value::Map(m) => {
            let m = m.borrow();
            assert!(matches!(m.get("b"), Some(Value::Bool(true))));
            match m.get("a") {
                Some(Value::Arr(a)) => assert_eq!(a.borrow().len(), 2),
                other => panic!("a 应为数组: {other:?}"),
            }
        }
        other => panic!("参数应为 Map，实际 {other:?}"),
    }

    // BECF→Python→BECF：Host 返回的 dict 原样回到 BECF。
    match v {
        Value::Map(m) => {
            let m = m.borrow();
            assert!(matches!(m.get("ok"), Some(Value::Bool(true))));
        }
        other => panic!("返回应为 Map，实际 {other:?}"),
    }
}

#[test]
fn e2e_python_dim3_runtime_rejected_with_dual_coord() {
    let _g = lock();
    let mut h = RecHost::default();
    // BECF 调用在第 2 行；Python 片段第 2 行是 becf.call（import 为第 1 行）。
    let src = "fn main() {\n  var r = python(\"import becf\\nbecf.call('set_position3', 1, 2, 3)\");\n  return r;\n}";
    let err = run_named(src, "f_py_3d.becf", &mut h).expect_err("3D 必须运行期拒绝");
    assert!(err.contains("Dim3Rejected"), "实际: {err}");
    assert!(err.contains("set_position3"), "应附函数名: {err}");
    assert!(err.contains("f_py_3d.becf:2"), "应带 BECF 坐标: {err}");
    assert!(err.contains("python:2"), "应带 Python 行号: {err}");
    assert!(h.calls.is_empty(), "3D 调用不得转发到 Host: {:?}", h.calls);
}

#[test]
fn e2e_python_timeout_default_budget() {
    let _g = lock();
    let mut h = RecHost::default();
    let src = "fn main() {\n  var r = python(\"while True:\\n    pass\");\n  return r;\n}";
    let err = run_named(src, "f_py_to.becf", &mut h).expect_err("死循环必须超时");
    assert!(err.contains("Timeout"), "实际: {err}");
    assert!(err.contains("50ms"), "应标明预算: {err}");
    assert!(err.contains("f_py_to.becf:2"), "应带 BECF 坐标: {err}");
}

#[test]
fn e2e_python_runtime_error_has_dual_coord() {
    let _g = lock();
    let mut h = RecHost::default();
    // return 包装后 Python 源码第 1 行即 `return 1/0`（包装偏移已由 E 修正）。
    let src = "fn main() {\n  var r = python(\"return 1/0\");\n  return r;\n}";
    let err = run_named(src, "f_py_err.becf", &mut h).expect_err("除零应报错");
    assert!(err.contains("Runtime"), "实际: {err}");
    assert!(err.contains("f_py_err.becf:2"), "BECF 坐标: {err}");
    assert!(err.contains("python:1"), "Python 行号应为 1: {err}");
    assert!(err.contains("division by zero"), "应含 Python 原始错误: {err}");
}

#[test]
fn e2e_python_function_not_silently_dropped() {
    let _g = lock();
    let mut h = RecHost::default();
    let src = "fn main() {\n  var r = python(\"return lambda: 1\");\n  return r;\n}";
    let err = run_named(src, "f_py_fn.becf", &mut h).expect_err("函数不得静默转 None");
    assert!(err.contains("Runtime"), "实际: {err}");
    assert!(
        err.contains("不支持跨语言") || err.contains("函数"),
        "应明确函数不跨语言: {err}"
    );
    assert!(err.contains("f_py_fn.becf:2"), "BECF 坐标: {err}");
}

#[test]
fn e2e_python_statement_form_side_effect() {
    let _g = lock();
    let mut h = RecHost::default();
    let src = "fn main() {\n  python(\"import becf\\nbecf.call('mark')\");\n  return 1;\n}";
    let v = run_named(src, "f_py_stmt.becf", &mut h).expect("语句形式应成功");
    assert!(matches!(v, Value::Num(n) if (n - 1.0).abs() < 1e-9));
    assert_eq!(h.calls.len(), 1);
    assert_eq!(h.calls[0].0, "mark");
}
