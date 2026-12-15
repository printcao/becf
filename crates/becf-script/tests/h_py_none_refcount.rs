//! H 线回归：Python 返回值引用计数（`none_dealloc` 崩溃）。
//!
//! 背景：`json_dumps` 用 `PyTuple_SetItem` 把返回值**窃取**进参数元组，调用方随后又
//! `Py_DecRef(value)`，等于每次序列化多扣一次返回值引用。脚本事件普遍返回 None，
//! 于是每调用一次 `on_tick`/`on_update` 就把 Py_None 计数扣 1；Py_None 起始计数约
//! 4460，Play 长跑约 495 帧（≈4460 次事件）归零，进程直接
//! `Fatal Python error: none_dealloc ... bug likely caused by a refcount error in a C extension`。
//!
//! 本用例把“事件返回 None”压缩成纯 eval（与 `on_tick(dt)` 同一条 `run_source(mode=258)`
//! 路径），断言 Py_None 引用计数在稳定窗口内不掉。修复前每 2000 次会稳定掉 2000。
//!
//! 运行：`cargo +nightly test -p becf-script --test h_py_none_refcount -- --test-threads=1`

use std::sync::Mutex;

use becf_script::pyhost;
use becf_script::Value;

static PY_LOCK: Mutex<()> = Mutex::new(());

fn require_pyflow() {
    // pyhost 用 OnceLock 缓存首次加载结果（含失败），所以必须先定位 dll 再调 runtime_status；
    // 测试 exe 常被放在 build/<crate>/<hash>/out/ 且该目录会被重建清空，故回退到 stage 目录。
    if std::env::var("BECF_PYFLOW_DLL").is_err() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("仓库根")
            .to_path_buf();
        for rel in [
            r"target\debug\pyflow.dll",
            r"target\release\pyflow.dll",
            r"target_pyflow\release\pyflow.dll",
        ] {
            let candidate = root.join(rel);
            if candidate.is_file() {
                std::env::set_var("BECF_PYFLOW_DLL", &candidate);
                break;
            }
        }
    }
    if let Err(error) = pyhost::runtime_status() {
        panic!("pyflow.dll 未 stage，请先跑 tools\\stage-pyflow.ps1；原始错误: {error}");
    }
}

fn refcount_none(ev: &mut Box<dyn becf_script::embed::EmbedEval>, tag: &str) -> f64 {
    match ev.eval("sys.getrefcount(None)", 0) {
        Ok(Value::Num(n)) => n,
        Ok(other) => panic!("{tag}: 期望数字，实际 {other:?}"),
        Err(e) => panic!("{tag}: 取引用计数失败: {e:?}"),
    }
}

fn eval_none(ev: &mut Box<dyn becf_script::embed::EmbedEval>, n: usize, tag: &str) {
    for i in 0..n {
        // 与引擎 `on_tick(dt)` / `on_update(dt)` 返回 None 完全同一条 eval 路径。
        ev.eval("None", 0)
            .unwrap_or_else(|e| panic!("{tag}: 第 {} 次 eval None 失败: {e:?}", i + 1));
    }
}

#[test]
fn eval_returning_none_keeps_none_refcount_stable() {
    let _guard = PY_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    require_pyflow();

    let mut ev = pyhost::embed_eval().expect("pyflow 已可用但 embed_eval 为空");
    ev.exec("import sys", 0).expect("import sys 失败");

    // 预热：解释器前几千次调用会自己释放若干 None 引用（frozen 模块/解码缓存等一次性衰减），
    // 这不是回归信号；回归信号是“每次 eval 掉 1”的线性掉落。
    eval_none(&mut ev, 2000, "预热");
    let before = refcount_none(&mut ev, "稳定窗口起点");
    eval_none(&mut ev, 2000, "稳定窗口");
    let after = refcount_none(&mut ev, "稳定窗口终点");
    eprintln!("[H-PY] 稳定窗口 2000 次：before={before} after={after} 掉落={}", before - after);

    // 允许 ±2 的测量噪声（getrefcount 自身参数栈）；修复前这里会掉 2000。
    assert!(
        after + 2.0 >= before,
        "eval 返回 None 多扣了返回值引用：before={before} after={after} 掉落={}；\
         这正是 none_dealloc 的成因（线性掉落时 ~4400 次事件后进程 abort）",
        before - after
    );
}
