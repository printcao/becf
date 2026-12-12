//! E 线 Python 运行时验收（第 12 轮）。
//!
//! 覆盖：最小执行+返回值、import json、异常真实行号、超时、运行期 3D 拒绝、
//! `.pybe` 容器校验与执行、embed `python(...)`（表达式/return 包装/浅转换/
//! 函数不跨语言/超时/3D/宿主桥）。
//!
//! 所有用例共享进程内唯一 CPython 解释器与事件超时原子量，故用一把全局锁串行化，
//! 避免并行线程互相干扰超时设置与 GIL 状态。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use becf_script::backend::{BackendError, CompiledScript};
use becf_script::container::build_pybe;
use becf_script::embed::{EmbedErrorKind, EmbedEval, DEFAULT_BUDGET_MS};
use becf_script::pyhost::{self, PyScript};
use becf_script::vm::{Host, Value};

static PY_LOCK: Mutex<()> = Mutex::new(());

/// 串行化守卫：持有全局 Python 锁；Drop 时取消外层墙钟守护。
struct TestGuard {
    _m: std::sync::MutexGuard<'static, ()>,
    cancel: Arc<AtomicBool>,
}

impl Drop for TestGuard {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

/// 串行化；即使某个用例 panic 毒化锁，后续用例仍可继续（取内部数据）。
/// 同时启动 10s 外层硬守护：任一用例（含 ensure 初始化/死循环）超过 10s，
/// 直接以 124 退出进程，杜绝无限挂起占住 cargo 锁。正常用例远低于 10s，不会触发。
fn lock() -> TestGuard {
    let m = PY_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let cancel = Arc::new(AtomicBool::new(false));
    let c = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(10));
        if !c.load(Ordering::SeqCst) {
            eprintln!("[E-PY] 单测超过 10s，外层守护强制退出(124)，防止无限挂起");
            std::process::exit(124);
        }
    });
    TestGuard { _m: m, cancel }
}

/// 记录宿主调用、可指定返回值的测试 Host。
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

fn num(v: f64) -> Value {
    Value::Num(v)
}

fn require_pyflow() {
    if let Err(error) = pyhost::runtime_status() {
        panic!(
            "pyflow.dll 未 stage，请先跑 tools\\stage-pyflow.ps1；原始错误: {error}"
        );
    }
}

fn compile(src: &str) -> PyScript {
    require_pyflow();
    match PyScript::compile(src) {
        Ok(s) => s,
        Err(e) => panic!("Python 脚本应编译并完成顶层执行: {e:?}"),
    }
}

/// `Box<dyn CompiledScript>` 未实现 Debug，不能用 unwrap/expect，统一 match。
fn must_box(r: Result<Box<dyn CompiledScript>, BackendError>, what: &str) -> Box<dyn CompiledScript> {
    match r {
        Ok(s) => s,
        Err(e) => panic!("{what} 失败: {e:?}"),
    }
}

fn call_tick(script: &mut PyScript, args: &[Value], host: &mut RecHost) -> Option<Value> {
    script
        .call_event("tick", args, host)
        .expect("on_tick 应成功返回")
}

// ───────────────────────── 1. 最小执行 + 返回值 ─────────────────────────

#[test]
fn e_py_minimal_exec_and_return() {
    let _g = lock();
    let mut s = compile("def on_tick(dt):\n    return dt * 2\n");
    let mut host = RecHost::default();
    let r = call_tick(&mut s, &[num(21.0)], &mut host);
    assert!(
        r.as_ref().unwrap().eq_value(&num(42.0)),
        "期望 42，实际 {r:?}"
    );
}

// ───────────────────────── 2. import json ─────────────────────────

#[test]
fn e_py_import_json_and_dict_return() {
    let _g = lock();
    let mut s = compile(
        "import json\n\
         def on_tick():\n\
         \x20   return json.dumps({'a': 1, 'b': [True, None]})\n",
    );
    let mut host = RecHost::default();
    let r = call_tick(&mut s, &[], &mut host);
    match r {
        Some(Value::Str(t)) => {
            assert!(t.contains("\"a\""), "json 缺 a: {t}");
            assert!(t.contains("1"), "json 缺值: {t}");
            assert!(t.contains("true"), "json 缺 true: {t}");
            assert!(t.contains("null"), "json 缺 null: {t}");
        }
        other => panic!("期望 JSON 字符串，实际 {other:?}"),
    }
}

// ───────────────────────── 3. 异常带 Python 真实行号 ─────────────────────────

#[test]
fn e_py_exception_has_real_line() {
    let _g = lock();
    let mut s = compile("def on_tick():\n    raise ValueError('boom')\n");
    let mut host = RecHost::default();
    let err = s
        .call_event("tick", &[], &mut host)
        .expect_err("应返回运行时错误");
    match err {
        BackendError::Runtime(m) => {
            assert!(m.contains("boom"), "错误消息应含 boom: {m}");
            // raise 位于源码第 2 行（def 为第 1 行）。
            assert!(m.contains(":2:"), "应带第 2 行行号: {m}");
        }
        other => panic!("期望 Runtime，实际 {other:?}"),
    }
}

// ───────────────────────── 4. 超时（看门狗 + KeyboardInterrupt） ─────────────────────────

#[test]
fn e_py_event_timeout() {
    let _g = lock();
    pyhost::set_event_timeout_ms(80);
    let mut s = compile("def on_tick():\n    while True:\n        pass\n");
    let mut host = RecHost::default();
    let err = s.call_event("tick", &[], &mut host);
    pyhost::set_event_timeout_ms(5000);
    let err = err.expect_err("死循环应超时");
    match err {
        BackendError::Runtime(m) => assert!(m.contains("timeout"), "应提示超时: {m}"),
        other => panic!("期望 Runtime(timeout)，实际 {other:?}"),
    }
}

// ───────────────────────── 5. 运行期 3D 拒绝（非仅静态） ─────────────────────────

#[test]
fn e_py_runtime_dim3_rejected() {
    let _g = lock();
    let mut s = compile(
        "import becf\n\
         def on_tick():\n\
         \x20   becf.call('set_position3', 1, 2, 3)\n",
    );
    let mut host = RecHost::default();
    let err = s
        .call_event("tick", &[], &mut host)
        .expect_err("3D 调用必须被运行期拒绝");
    match err {
        BackendError::Dim3Call {
            language,
            line,
            fn_name,
        } => {
            assert_eq!(language, "Python");
            assert_eq!(fn_name, "set_position3");
            assert_eq!(line, 3, "调用位于第 3 行，实际 {line}");
        }
        other => panic!("期望 Dim3Call，实际 {other:?}"),
    }
    // 3D 函数不得真正到达 Host。
    assert!(host.calls.is_empty(), "3D 调用不应转发到 Host");
}

// ───────────────────────── 6. .pybe 容器校验 + 执行 ─────────────────────────

#[test]
fn e_pybe_container_verify_and_run() {
    let _g = lock();
    let src = b"def on_tick():\n    return 7\n";
    let bytes = build_pybe(src, src, "cp311-x64");

    let mut script = must_box(
        PyScript::compile_pybe(&bytes, "case.pybe", "cp311-x64"),
        "合法 PYBE 应通过 magic/version/abi/sha/crc 校验",
    );
    let mut host = RecHost::default();
    let r = script.call_event("tick", &[], &mut host).unwrap();
    assert!(r.as_ref().unwrap().eq_value(&num(7.0)));

    // ABI 不符：明确拒绝。
    let wrong_abi = build_pybe(src, src, "cp310-x64");
    assert!(
        PyScript::compile_pybe(&wrong_abi, "case.pybe", "cp311-x64").is_err(),
        "ABI 不符必须报错"
    );

    // 篡改最后一个字节（CRC）：校验失败。
    let mut tampered = bytes.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0xFF;
    assert!(
        PyScript::compile_pybe(&tampered, "case.pybe", "cp311-x64").is_err(),
        "CRC 被篡改必须报错"
    );
}

// ───────────────────────── 7. 后端注册：info + 静态 3D 拦截 ─────────────────────────

#[test]
fn e_py_backend_info_and_static_dim3() {
    let _g = lock();
    require_pyflow();
    let backend = pyhost::backend();
    let info = backend.info();
    assert_eq!(info.id, "python");
    assert_eq!(info.language, "Python");
    assert!(info.executable);

    // 静态检查命中 3D：编译期即拒绝（运行期是第二道闸，见用例 5）。
    let err = match backend.compile("def on_tick():\n    model_load('x')\n") {
        Ok(_) => panic!("静态 3D 调用应在编译期被拒"),
        Err(e) => e,
    };
    assert!(
        matches!(err, BackendError::Dim3Call { .. }),
        "期望 Dim3Call，实际 {err:?}"
    );

    // 正常 2D 源码可编译并经 trait 调用。
    let mut script = must_box(
        backend.compile("def on_tick():\n    return 5\n"),
        "正常 2D 源码应编译",
    );
    let mut host = RecHost::default();
    let r = script.call_event("tick", &[], &mut host).unwrap();
    assert!(r.as_ref().unwrap().eq_value(&num(5.0)));
}

// ───────────────────────── 8. embed python(...)：表达式与 return 包装 ─────────────────────────

fn embed() -> Box<dyn EmbedEval> {
    require_pyflow();
    match pyhost::embed_eval() {
        Some(e) => e,
        None => panic!(
            "pyflow.dll 已 stage 但 embed_eval 为 None；初始化错误: {:?}",
            pyhost::runtime_status().err()
        ),
    }
}

#[test]
fn e_embed_expression_and_return_wrapper() {
    let _g = lock();
    let mut ev = embed();
    assert_eq!(ev.lang(), becf_script::embed::EmbedLang::Python);

    let v = ev.eval("1+2", DEFAULT_BUDGET_MS).expect("表达式求值");
    assert!(v.eq_value(&num(3.0)), "1+2 = {v:?}");

    // 顶层 return：包装成函数体后仍能取到返回值。
    let v = ev
        .eval("return 1+2", DEFAULT_BUDGET_MS)
        .expect("return 片段应被包装执行");
    assert!(v.eq_value(&num(3.0)), "return 1+2 = {v:?}");

    // exec 只求副作用。
    ev.exec("x = 41", DEFAULT_BUDGET_MS).expect("exec 应成功");
}

// ───────────────────────── 9. embed 浅转换：None/bool/int/float/str/list/dict ─────────────────────────

#[test]
fn e_embed_shallow_value_mapping() {
    let _g = lock();
    let mut ev = embed();

    let v = ev.eval("None", 50).unwrap();
    assert!(matches!(v, Value::Nil), "None -> Nil: {v:?}");

    let v = ev.eval("True", 50).unwrap();
    assert!(matches!(v, Value::Bool(true)));

    let v = ev.eval("2.5", 50).unwrap();
    assert!(v.eq_value(&num(2.5)));

    let v = ev.eval("'hi'", 50).unwrap();
    assert!(matches!(v, Value::Str(s) if s == "hi"));

    let v = ev.eval("[1, 'a', False]", 50).unwrap();
    match v {
        Value::Arr(a) => {
            let a = a.borrow();
            assert_eq!(a.len(), 3);
            assert!(a[0].eq_value(&num(1.0)));
            assert!(matches!(&a[1], Value::Str(s) if s == "a"));
            assert!(matches!(a[2], Value::Bool(false)));
        }
        other => panic!("期望 Arr，实际 {other:?}"),
    }

    let v = ev.eval("{'k': [1, 2]}", 50).unwrap();
    match v {
        Value::Map(m) => {
            let m = m.borrow();
            let arr = m.get("k").expect("应有 k");
            match arr {
                Value::Arr(a) => assert_eq!(a.borrow().len(), 2),
                other => panic!("k 应为数组: {other:?}"),
            }
        }
        other => panic!("期望 Map，实际 {other:?}"),
    }
}

// ───────────────────────── 10. embed 函数/闭包不跨语言 ─────────────────────────

#[test]
fn e_embed_function_not_cross_language() {
    let _g = lock();
    let mut ev = embed();
    let err = ev
        .eval("lambda: 1", 50)
        .expect_err("函数对象不得跨语言返回");
    assert_eq!(err.kind, EmbedErrorKind::Runtime);
}

// ───────────────────────── 11. embed 异常行号（包装偏移修正） ─────────────────────────

#[test]
fn e_embed_error_line_offset() {
    let _g = lock();
    let mut ev = embed();
    // 第 2 行抛错；包装函数在最前面插入了 def 行，必须减 1 还原为源码行号。
    let err = ev
        .eval("x = 1\nraise ValueError('boom')\n", 50)
        .expect_err("应抛 Runtime");
    assert_eq!(err.kind, EmbedErrorKind::Runtime);
    assert_eq!(err.lang_line, 2, "实际行号 {}", err.lang_line);
    assert!(err.msg.contains("boom"), "消息: {}", err.msg);
}

// ───────────────────────── 12. embed 超时 ─────────────────────────

#[test]
fn e_embed_timeout() {
    let _g = lock();
    let mut ev = embed();
    let err = ev
        .eval("while True:\n    pass\n", 80)
        .expect_err("死循环应超时");
    assert_eq!(err.kind, EmbedErrorKind::Timeout);
}

// ───────────────────────── 13. embed 运行期 3D 拒绝 + 2D 宿主桥 ─────────────────────────

#[test]
fn e_embed_dim3_rejected_and_2d_bridge() {
    let _g = lock();
    let mut ev = embed();

    // host_allowed 覆盖默认实现：同时认 DIM3_HOST_FNS 与 3D 节点类型。
    assert!(!ev.host_allowed("set_position3"));
    assert!(!ev.host_allowed("Camera3D"));
    assert!(ev.host_allowed("ui_click"));

    // 运行期 3D：必须返回 Dim3Rejected，而不是只靠静态检查。
    let mut host = RecHost::default();
    let err = pyhost::with_embed_host(&mut host, || {
        ev.eval("import becf\nbecf.call('set_position3', 1)", 50)
    })
    .expect_err("运行期 3D 必须拒绝");
    assert_eq!(
        err.kind,
        EmbedErrorKind::Dim3Rejected,
        "3D 拒绝映射错误: msg={} line={}",
        err.msg,
        err.lang_line
    );
    assert!(host.calls.is_empty());

    // 2D 宿主调用经 with_embed_host 转发到 Host，返回值回到 Python。
    let mut host = RecHost {
        calls: Vec::new(),
        ret: num(99.0),
    };
    let v = pyhost::with_embed_host(&mut host, || {
        // 多行片段需显式 return（包装成函数体）；裸末行表达式在 exec 语义下不产生返回值。
        ev.eval(
            "import becf\nreturn becf.call('ui_click', 'ok')",
            50,
        )
    })
    .expect("2D 宿主调用应成功");
    assert!(v.eq_value(&num(99.0)), "宿主返回值应回传: {v:?}");
    assert_eq!(host.calls.len(), 1);
    assert_eq!(host.calls[0].0, "ui_click");
    assert_eq!(host.calls[0].1.len(), 1);
}

// ───────────────────────── 14. embed 未绑定 Host 时明确报错（不假装成功） ─────────────────────────

#[test]
fn e_embed_host_unbound_is_runtime_error() {
    let _g = lock();
    let mut ev = embed();
    // 不包 with_embed_host：becf.call 非 print/log 应明确 Runtime。
    let err = ev
        .eval("import becf\nbecf.call('ui_click')", 50)
        .expect_err("未绑定 Host 应报错");
    assert_eq!(err.kind, EmbedErrorKind::Runtime);
    assert!(
        err.msg.contains("未绑定") || err.msg.contains("Host"),
        "未绑定 Host 的错误文本不符: kind={:?} msg={}",
        err.kind,
        err.msg
    );
}
