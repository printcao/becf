//! F 线：Python 后端缺失时的 Unsupported 行为（独立进程，避免真实 Python
//! 测试二进制的 OnceLock/环境变量污染）。
//!
//! 用 `BECF_PYFLOW_DLL` 指向不存在的 pyflow.dll 制造真空缺；该变量仅用于
//! 测试/诊断，正式包不设置。

use becf_script::compiler::compile_named;
use becf_script::embed::{EmbedErrorKind, EmbedLang};
use becf_script::{Host, Value, Vm};

#[derive(Default)]
struct RecHost;
impl Host for RecHost {
    fn call(&mut self, _name: &str, _args: &[Value]) -> Value {
        Value::Nil
    }
}

#[test]
fn python_runtime_unsupported_when_backend_absent() {
    // 必须在任何 pyhost ensure() 之前设置；本二进制不跑真实 Python 用例。
    std::env::set_var(
        "BECF_PYFLOW_DLL",
        r"target\_no_such_pyflow_runtime_f_embed\pyflow.dll",
    );

    let prog = compile_named(
        "fn main() {\n  var r = python(\"return 1+2\");\n  return r;\n}",
        "f_py_missing.becf",
    )
    .unwrap_or_else(|es| {
        panic!(
            "语法/编译不依赖 Python，必须通过: {}",
            es.iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        )
    });

    let mut vm = Vm::new(&prog);
    let mut host = RecHost;
    let err = vm
        .call_function(&prog, "main", &[], &mut host)
        .expect_err("后端缺失时必须返回错误，不能假装成功");
    let s = err.to_string();

    assert!(s.contains("Unsupported"), "应明确 Unsupported，实际: {s}");
    assert!(s.contains("python"), "应标明语言，实际: {s}");
    assert!(s.contains("f_py_missing.becf:2"), "应带 BECF 文件:行，实际: {s}");
}

#[test]
fn python_unsupported_dual_coord_format() {
    let e = becf_script::embed::EmbedError::unsupported(
        EmbedLang::Python,
        "pyflow.dll 未 stage（测试夹具）",
    );
    let s = becf_script::embed::format_dual_error("scripts/p.becf", 12, &e);
    assert!(s.contains("[Unsupported]"));
    assert!(s.contains("scripts/p.becf:12"));
    assert!(s.contains("python"));
    assert!(s.contains("pyflow.dll"));
}

#[test]
fn python_error_kind_is_unsupported() {
    let e = becf_script::embed::EmbedError::unsupported(EmbedLang::Python, "x");
    assert_eq!(e.kind, EmbedErrorKind::Unsupported);
    assert_eq!(e.lang, EmbedLang::Python);
}
