//! CPython 异常 → Rust 错误信息。
//!
//! 口径（任务要求）：`PyErr_Fetch` + traceback 取 `文件名:行号: 消息`，
//! 不许吞错、不许只回"执行失败"。语法错误没有 traceback，改从异常对象的
//! `filename/lineno/msg` 属性取行号。

use super::ffi::{attr_i64, attr_str, py_str_to_rust, PyApi, PyObject};

/// 提取后的 Python 错误。
#[derive(Debug, Clone)]
pub struct PyErrInfo {
    /// 最深帧的文件名（语法错误时为异常 filename）。
    pub filename: String,
    /// 真实行号（1 起；取不到为 0）。
    pub line: u32,
    /// 异常消息（不含类型名）。
    pub message: String,
    /// 异常类型名（如 `ValueError`）。
    pub kind: String,
}

impl PyErrInfo {
    /// 拼成 `文件名:行号: 消息`（行号为 0 时退化为 `文件名: 消息`）。
    pub fn display(&self) -> String {
        if self.line > 0 {
            format!("{}:{}: {}", self.filename, self.line, self.message)
        } else if !self.filename.is_empty() {
            format!("{}: {}", self.filename, self.message)
        } else {
            self.message.clone()
        }
    }
}

/// 从当前 Python 错误指示器抓取并清空错误。无错误返回 None。
pub fn fetch(api: &PyApi) -> Option<PyErrInfo> {
    unsafe {
        let mut ty: *mut PyObject = std::ptr::null_mut();
        let mut val: *mut PyObject = std::ptr::null_mut();
        let mut tb: *mut PyObject = std::ptr::null_mut();
        (api.PyErr_Fetch)(&mut ty, &mut val, &mut tb);
        if ty.is_null() && val.is_null() {
            return None;
        }
        (api.PyErr_NormalizeException)(&mut ty, &mut val, &mut tb);

        let kind = if !ty.is_null() {
            attr_str(api, ty, "__name__").unwrap_or_default()
        } else {
            String::new()
        };

        // 消息：优先异常对象 str()，失败再取 msg 属性。
        let mut message = String::new();
        if !val.is_null() {
            let s = (api.PyObject_Str)(val);
            if !s.is_null() {
                message = py_str_to_rust(api, s).unwrap_or_default();
                (api.Py_DecRef)(s);
            }
            if message.is_empty() {
                if let Some(m) = attr_str(api, val, "msg") {
                    message = m;
                }
            }
        }

        // 行号/文件名：先沿 traceback 走到最深帧；语法错误 tb 为空时读异常属性。
        let (mut filename, mut line) = deepest_frame(api, tb);
        if line == 0 {
            if let Some(l) = attr_i64(api, val, "lineno") {
                line = l.max(0) as u32;
            }
            if filename.is_empty() {
                if let Some(f) = attr_str(api, val, "filename") {
                    filename = f;
                }
            }
        }

        // Fetch 取得的是新引用，统一释放。
        if !ty.is_null() {
            (api.Py_DecRef)(ty);
        }
        if !val.is_null() {
            (api.Py_DecRef)(val);
        }
        if !tb.is_null() {
            (api.Py_DecRef)(tb);
        }

        Some(PyErrInfo {
            filename,
            line,
            message,
            kind,
        })
    }
}

/// 沿 `tb_next` 走到最深帧，返回 `(co_filename, tb_lineno)`。
///
/// 所有权：初始 `tb` 由调用方释放（Fetch 的新引用）；遍历时 `tb_next`
/// 是 getattr 产生的新引用，移动指针时释放上一个 `tb_next`。
fn deepest_frame(api: &PyApi, tb: *mut PyObject) -> (String, u32) {
    let mut filename = String::new();
    let mut line: u32 = 0;
    let mut cur = tb;
    let mut cur_owned = false;
    while !cur.is_null() {
        if let Some(l) = attr_i64(api, cur, "tb_lineno") {
            line = l.max(0) as u32;
        }
        let frame = attr_obj(api, cur, "tb_frame");
        if !frame.is_null() {
            let code = attr_obj(api, frame, "f_code");
            if !code.is_null() {
                if let Some(f) = attr_str(api, code, "co_filename") {
                    filename = f;
                }
                unsafe { (api.Py_DecRef)(code) };
            }
            unsafe { (api.Py_DecRef)(frame) };
        }

        let next = attr_obj(api, cur, "tb_next");
        if next.is_null() {
            break;
        }
        if cur_owned {
            unsafe { (api.Py_DecRef)(cur) };
        }
        cur = next;
        cur_owned = true;
    }
    if cur_owned && !cur.is_null() {
        unsafe { (api.Py_DecRef)(cur) };
    }
    (filename, line)
}

/// 取对象属性（新引用）；失败清空错误并返回 null。
pub(crate) fn attr_obj(api: &PyApi, obj: *mut PyObject, name: &str) -> *mut PyObject {
    let cname = match std::ffi::CString::new(name) {
        Ok(c) => c,
        Err(_) => return std::ptr::null_mut(),
    };
    let attr = unsafe { (api.PyObject_GetAttrString)(obj, cname.as_ptr()) };
    if attr.is_null() {
        unsafe { (api.PyErr_Clear)() };
    }
    attr
}
