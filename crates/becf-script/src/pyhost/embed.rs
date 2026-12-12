//! `python(...)` 内嵌调用的 [`crate::embed::EmbedEval`] 实现。
//!
//! 契约（`embed.rs`）：
//! * 值只浅转换 None/int/float/str/bool/list/dict；函数/闭包不跨语言（Runtime）；
//! * 单次预算默认 50ms（`DEFAULT_BUDGET_MS`），超时 `EmbedErrorKind::Timeout`；
//! * 异常带 Python 侧真实行号（BECF 侧文件:行由 VM 补）；
//! * 运行期命中 3D 宿主函数 → `EmbedErrorKind::Dim3Rejected`（不只靠静态检查）；
//! * 网络白名单由引擎 Host/`net.rs` 执行，本层不绕过：`becf.call` 只转发 Host。
//!
//! Host 注入：`eval/exec` 签名不带 Host，F 线 VM 需用
//! [`super::with_embed_host`] 包裹调用；未包裹时宿主调用返回明确 Runtime。

use std::ffi::c_char;
use std::os::raw::c_int;

use super::bridge;
use super::convert::py_to_value;
use super::error::{fetch, PyErrInfo};
use super::ffi::GilGuard;
use super::script::{compile_code, new_globals};
use super::timeout::call_with_timeout;
use crate::embed::{EmbedError, EmbedErrorKind, EmbedEval, EmbedLang, DEFAULT_BUDGET_MS};
use crate::vm::Value;

// CPython 3.x 输入类型（compile.h）：Py_file_input=257、Py_eval_input=258。
// 切勿用 Python2 旧值 2/3（会触发解析器内部空指针访问违例）。
const PY_FILE_INPUT: c_int = 257;
const PY_EVAL_INPUT: c_int = 258;

/// Python 内嵌执行器（无状态；CPython 全局初始化在 ffi 层）。
pub struct PyEmbedEval;

impl PyEmbedEval {
    pub fn new() -> Self {
        Self
    }
}

impl Default for PyEmbedEval {
    fn default() -> Self {
        Self::new()
    }
}

impl EmbedEval for PyEmbedEval {
    fn lang(&self) -> EmbedLang {
        EmbedLang::Python
    }

    fn eval(&mut self, source: &str, budget_ms: u32) -> Result<Value, EmbedError> {
        let api = super::ffi::ensure()
            .map_err(|e| EmbedError::unsupported(EmbedLang::Python, e))?;
        let _g = GilGuard::ensure(api);
        bridge::clear_dim3();

        // 先按表达式编译（支持 `1+2`）；失败再包成函数体（支持 `return 1+2`）。
        // wrapped=true 时模块级 eval 只完成 def，需再调用 `__becf_eval__` 取返回值。
        let (code, line_offset, wrapped) = match compile_code(api, source, "<becf-embed>", PY_EVAL_INPUT) {
            Ok(code) => (code, 0u32, false),
            Err(_) => {
                let wrapped_src = wrap_as_function(source);
                let code = compile_code(api, &wrapped_src, "<becf-embed>", PY_FILE_INPUT)
                    .map_err(|info| embed_error(info, 1, EmbedErrorKind::Runtime))?;
                (code, 1u32, true)
            }
        };

        let globals = match new_globals(api) {
            Ok(g) => g,
            Err(e) => {
                unsafe { (api.Py_DecRef)(code) };
                return Err(EmbedError::new(
                    EmbedLang::Python,
                    EmbedErrorKind::Runtime,
                    0,
                    e.to_string(),
                ));
            }
        };

        let ms = if budget_ms == 0 {
            DEFAULT_BUDGET_MS as u64
        } else {
            budget_ms as u64
        };
        let (ret, timed_out) = call_with_timeout(api, ms, || unsafe {
            let module_ret = (api.PyEval_EvalCode)(code, globals, globals);
            if module_ret.is_null() {
                return std::ptr::null_mut();
            }
            if !wrapped {
                // 表达式结果是新引用，直接交给外层释放。
                return module_ret;
            }
            // 模块级结果是 None，释放后查找并调用包装函数。
            (api.Py_DecRef)(module_ret);
            let name = b"__becf_eval__\0".as_ptr() as *const c_char;
            let func = (api.PyDict_GetItemString)(globals, name);
            if func.is_null() {
                // 未找到函数时 PyDict 已置 KeyError，由外层 fetch。
                return std::ptr::null_mut();
            }
            // 借用引用：调用期间防止 globals 变动导致函数被释放。
            (api.Py_IncRef)(func);
            let call_ret = (api.PyObject_CallObject)(func, std::ptr::null_mut());
            (api.Py_DecRef)(func);
            call_ret
        });

        unsafe {
            (api.Py_DecRef)(code);
            (api.Py_DecRef)(globals);
        }

        if ret.is_null() {
            if timed_out {
                let _ = fetch(api);
                return Err(EmbedError::new(
                    EmbedLang::Python,
                    EmbedErrorKind::Timeout,
                    0,
                    format!("python 内嵌调用超过 {ms}ms"),
                ));
            }
            let info = fetch(api).unwrap_or_else(|| PyErrInfo {
                filename: "<becf-embed>".into(),
                line: 0,
                message: "执行失败（无错误详情）".into(),
                kind: String::new(),
            });
            if let Some(name) = bridge::take_dim3_name() {
                return Err(EmbedError::new(
                    EmbedLang::Python,
                    EmbedErrorKind::Dim3Rejected,
                    info.line.saturating_sub(line_offset),
                    format!("Python 内嵌调用拒绝三维宿主函数: {name}"),
                ));
            }
            return Err(embed_error(info, line_offset, EmbedErrorKind::Runtime));
        }

        let converted = py_to_value(api, ret);
        unsafe { (api.Py_DecRef)(ret) };
        let value = converted.map_err(|e| {
            EmbedError::new(EmbedLang::Python, EmbedErrorKind::Runtime, 0, e)
        })?;
        bridge::clear_dim3();
        Ok(value)
    }

    fn exec(&mut self, source: &str, budget_ms: u32) -> Result<(), EmbedError> {
        let api = super::ffi::ensure()
            .map_err(|e| EmbedError::unsupported(EmbedLang::Python, e))?;
        let _g = GilGuard::ensure(api);
        bridge::clear_dim3();

        let code = compile_code(api, source, "<becf-embed>", PY_FILE_INPUT)
            .map_err(|info| embed_error(info, 0, EmbedErrorKind::Runtime))?;
        let globals = match new_globals(api) {
            Ok(g) => g,
            Err(e) => {
                unsafe { (api.Py_DecRef)(code) };
                return Err(EmbedError::new(
                    EmbedLang::Python,
                    EmbedErrorKind::Runtime,
                    0,
                    e.to_string(),
                ));
            }
        };

        let ms = if budget_ms == 0 {
            DEFAULT_BUDGET_MS as u64
        } else {
            budget_ms as u64
        };
        let (ret, timed_out) = call_with_timeout(api, ms, || unsafe {
            (api.PyEval_EvalCode)(code, globals, globals)
        });

        unsafe {
            (api.Py_DecRef)(code);
            (api.Py_DecRef)(globals);
        }

        if ret.is_null() {
            if timed_out {
                let _ = fetch(api);
                return Err(EmbedError::new(
                    EmbedLang::Python,
                    EmbedErrorKind::Timeout,
                    0,
                    format!("python 内嵌执行超过 {ms}ms"),
                ));
            }
            let info = fetch(api).unwrap_or_else(|| PyErrInfo {
                filename: "<becf-embed>".into(),
                line: 0,
                message: "执行失败（无错误详情）".into(),
                kind: String::new(),
            });
            if let Some(name) = bridge::take_dim3_name() {
                return Err(EmbedError::new(
                    EmbedLang::Python,
                    EmbedErrorKind::Dim3Rejected,
                    info.line,
                    format!("Python 内嵌调用拒绝三维宿主函数: {name}"),
                ));
            }
            return Err(embed_error(info, 0, EmbedErrorKind::Runtime));
        }

        unsafe { (api.Py_DecRef)(ret) };
        bridge::clear_dim3();
        Ok(())
    }

    /// 运行期 3D 判定：覆盖 `embed.rs` 默认实现（默认只认节点类型，
    /// 对 `set_position3` 这类宿主函数名漏判）。
    fn host_allowed(&self, host_fn_name: &str) -> bool {
        !bridge::is_dim3_name(host_fn_name)
    }
}

fn embed_error(info: PyErrInfo, line_offset: u32, kind: EmbedErrorKind) -> EmbedError {
    let line = info.line.saturating_sub(line_offset);
    let msg = if info.kind.is_empty() {
        info.message
    } else {
        format!("{}: {}", info.kind, info.message)
    };
    EmbedError::new(EmbedLang::Python, kind, line, msg)
}

/// 把用户片段包成 `def __becf_eval__():` 函数体，使顶层 `return` 合法。
/// 空行保持空行（不缩进），保证行号偏移只来自首行 `def`。
fn wrap_as_function(source: &str) -> String {
    let mut out = String::from("def __becf_eval__():\n");
    for line in source.lines() {
        if line.trim().is_empty() {
            out.push('\n');
        } else {
            out.push_str("    ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("    return None\n");
    out
}
