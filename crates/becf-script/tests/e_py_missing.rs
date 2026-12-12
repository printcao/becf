//! E 线失败路径：pyflow.dll 真空缺失时必须返回明确错误，绝不能崩进程。
//!
//! 本文件是独立测试二进制（独立进程、独立 OnceLock）。测试通过
//! `BECF_PYFLOW_DLL` 指向不存在的文件制造“真空缺”；该环境变量仅用于测试/诊断，
//! 正式包不设置。不能依赖“没 stage 到 deps”这种不确定状态。

use becf_script::pyhost;

#[test]
fn missing_runtime_returns_error_and_none_without_panic() {
    // SAFETY: 测试进程内单线程运行该二进制，且在任何 ensure() 之前设置。
    let missing_dll = r"target\_no_such_pyflow_runtime_e2e\pyflow.dll";
    std::env::set_var("BECF_PYFLOW_DLL", missing_dll);

    let status = pyhost::runtime_status();
    assert!(
        status.is_err(),
        "缺失 pyflow.dll 时应返回 Err，实际 {status:?}"
    );
    let msg = status.unwrap_err();
    assert!(
        msg.contains("Unsupported") && msg.contains("pyflow.dll"),
        "错误信息应明确标记 Unsupported 并点名 pyflow.dll，实际: {msg}"
    );
    assert!(
        msg.contains("1.0.0 abi3.11-becf1"),
        "错误信息应带期望 ABI，实际: {msg}"
    );

    // embed_eval 必须是 None（VM 映射为 Unsupported），而不是 panic/崩溃。
    assert!(
        pyhost::embed_eval().is_none(),
        "运行时缺失时 embed_eval 必须返回 None"
    );
}
