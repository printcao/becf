//! 单次 Python 执行的硬超时看门狗。
//!
//! 为什么不用 `PyErr_SetInterrupt`：初始化时 `Py_InitializeEx(0)` 不安装 Python
//! SIGINT 处理器，CPython 3.11 的 `PyErr_SetInterruptEx` 检测到 SIGINT 仍是
//! default/ignore 处理器时**不会 trip 信号**（源码 signalmodule.c），紧密
//! `while True: pass` 因此永远不被打断，测试会无限挂起。
//!
//! 可靠手段：看门狗线程到点后
//! 1. `PyGILState_Ensure()` 取得 GIL（纯 Python 循环每 switch interval 释放一次，
//!    故不会永久阻塞；若目标卡在不释放 GIL 的 C 调用里，由测试层 10s 外层守护杀进程）；
//! 2. `PyThreadState_SetAsyncExc(tid, TimeoutError)` 向执行线程异步注入异常，
//!    解释器在下一条字节码检查点抛出，`PyEval_EvalCode` 返回 null；
//! 3. `PyGILState_Release()`。
//!
//! 若异步注入返回 0（找不到线程）或 -1，回退一次 `PyErr_SetInterrupt`。
//! 若调用恰好在超时瞬间正常返回，主线程清空可能残留的异常，避免污染下一次调用。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::ffi::{PyApi, PyObject};

/// 执行 Python 调用；`timed_out=true` 表示看门狗已触发（无论返回值是否为 null）。
pub fn call_with_timeout<F>(api: &PyApi, timeout_ms: u64, f: F) -> (*mut PyObject, bool)
where
    F: FnOnce() -> *mut PyObject,
{
    if timeout_ms == 0 {
        return (f(), false);
    }

    // 目标执行线程就是当前线程（f 在本线程同步运行），先记下 OS 线程 ID。
    let target_tid = unsafe { super::ffi::GetCurrentThreadId() };

    let cancel = Arc::new(AtomicBool::new(false));
    let fired = Arc::new(AtomicBool::new(false));

    // 复制函数指针/异常对象（均为 Copy 的裸指针/函数项），供 move 进看门狗线程。
    let gil_ensure = api.PyGILState_Ensure;
    let gil_release = api.PyGILState_Release;
    let set_async_exc = api.PyThreadState_SetAsyncExc;
    let set_interrupt = api.PyErr_SetInterrupt;
    // 原始指针 !Send，转成 usize 跨线程传递；异常类为解释器静态对象，仅在 GIL 下解引用。
    let timeout_exc_addr = api.PyExc_TimeoutError as usize;

    let c = cancel.clone();
    let fired_wd = fired.clone();
    std::thread::spawn(move || {
        let mut waited = 0u64;
        while waited < timeout_ms {
            if c.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
            waited += 10;
        }
        if c.load(Ordering::Relaxed) {
            return;
        }
        fired_wd.store(true, Ordering::Relaxed);

        unsafe {
            // 取 GIL 后再注入（PyThreadState_SetAsyncExc 要求调用方持有 GIL）。
            let gil = gil_ensure();
            let exc = timeout_exc_addr as *mut PyObject;
            let rc = set_async_exc(target_tid as std::os::raw::c_ulong, exc);
            if rc != 1 {
                // 线程未找到或注入失败：回退到信号中断（在装有 SIGINT 处理器的场景有效）。
                set_interrupt();
            }
            gil_release(gil);
        }
    });

    let result = f();
    cancel.store(true, Ordering::Relaxed);

    // 超时触发但调用已正常返回（竞态：循环在注入前刚好结束）：
    // 清掉可能残留的当前异常，防止下一次调用被误杀。
    if fired.load(Ordering::Relaxed) && !result.is_null() {
        unsafe { (api.PyErr_Clear)() };
    }

    (result, fired.load(Ordering::Relaxed))
}
