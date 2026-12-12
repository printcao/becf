//! BECF [`Value`] ↔ Python 对象的**浅转换**。
//!
//! 边界纪律（任务 + embed 契约）：只传 None/bool/int/float/str/list/dict；
//! 函数/闭包/宿主函数不跨语言，遇到直接报错（embed 映射 Runtime）。
//! 不跨边界传 Rust 结构（`Rc<RefCell<...>>` 只在 Rust 侧解引用）。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::ffi::{py_str_to_rust, PyApi, PyObject};
use crate::vm::Value;

/// Python 对象 → BECF Value。失败（不支持的类型）返回错误描述。
pub fn py_to_value(api: &PyApi, obj: *mut PyObject) -> Result<Value, String> {
    if obj.is_null() {
        return Ok(Value::Nil);
    }
    unsafe {
        // Python None 单例（_Py_NoneStruct）：不是空指针，必须显式识别。
        if obj == api.Py_None {
            return Ok(Value::Nil);
        }
        // bool 必须先于 int 判断（Python bool 是 int 子类）。
        if api.bool_check(obj) {
            let v = (api.PyLong_AsLongLong)(obj);
            return Ok(Value::Bool(v != 0));
        }
        if api.long_check(obj) {
            let i = (api.PyLong_AsLongLong)(obj);
            if i == -1 && (api.PyErr_Occurred)() != std::ptr::null_mut() {
                // 超大整数退化为 f64（清掉溢出错误）；连 f64 都装不下则明确报错。
                (api.PyErr_Clear)();
                let d = (api.PyLong_AsDouble)(obj);
                if (api.PyErr_Occurred)() != std::ptr::null_mut() {
                    (api.PyErr_Clear)();
                    return Err("整数过大，无法转换为 BECF 数值".into());
                }
                return Ok(Value::Num(d));
            }
            return Ok(Value::Num(i as f64));
        }
        if api.float_check(obj) {
            return Ok(Value::Num((api.PyFloat_AsDouble)(obj)));
        }
        if api.unicode_check(obj) {
            return Ok(Value::Str(
                py_str_to_rust(api, obj).unwrap_or_default(),
            ));
        }
        if api.list_check(obj) {
            let n = (api.PyList_Size)(obj);
            let mut arr = Vec::with_capacity(n.max(0) as usize);
            for i in 0..n {
                let item = (api.PyList_GetItem)(obj, i); // 借用引用，不释放
                arr.push(py_to_value(api, item)?);
            }
            return Ok(Value::Arr(Rc::new(RefCell::new(arr))));
        }
        if api.tuple_check(obj) {
            let n = (api.PyTuple_Size)(obj);
            let mut arr = Vec::with_capacity(n.max(0) as usize);
            for i in 0..n {
                let item = (api.PyTuple_GetItem)(obj, i);
                arr.push(py_to_value(api, item)?);
            }
            return Ok(Value::Arr(Rc::new(RefCell::new(arr))));
        }
        if api.dict_check(obj) {
            let mut map: HashMap<String, Value> = HashMap::new();
            let mut pos: isize = 0;
            let mut key: *mut PyObject = std::ptr::null_mut();
            let mut val: *mut PyObject = std::ptr::null_mut();
            while (api.PyDict_Next)(obj, &mut pos, &mut key, &mut val) != 0 {
                let key_str = py_str_to_rust(api, key).ok_or_else(|| {
                    "dict 键必须是字符串（或可转字符串的标量）".to_string()
                })?;
                let v = py_to_value(api, val)?;
                map.insert(key_str, v);
            }
            return Ok(Value::Map(Rc::new(RefCell::new(map))));
        }
    }
    Err("不支持跨语言传递的 Python 类型（仅 None/bool/int/float/str/list/dict）".into())
}

/// BECF Value → 新引用的 Python 对象。
///
/// 函数/闭包/宿主函数**不跨语言传递**：这里返回 [`Err`] 而不是静默转成 `None`，
/// 由调用方把错误带上 BECF 调用点坐标与内嵌 Python 行号后上报（契约②）。
pub fn value_to_py(api: &PyApi, v: &Value) -> Result<*mut PyObject, String> {
    unsafe {
        match v {
            Value::Nil => {
                let p = api.Py_None;
                (api.Py_IncRef)(p);
                Ok(p)
            }
            Value::Bool(b) => Ok((api.PyBool_FromLong)(
                *b as i64 as std::os::raw::c_long,
            )),
            Value::Num(n) => {
                if n.fract() == 0.0
                    && *n >= i64::MIN as f64
                    && *n <= i64::MAX as f64
                {
                    Ok((api.PyLong_FromLongLong)(*n as i64))
                } else {
                    Ok((api.PyFloat_FromDouble)(*n))
                }
            }
            Value::Str(s) => Ok((api.PyUnicode_FromStringAndSize)(
                s.as_ptr() as *const std::ffi::c_char,
                s.len() as isize,
            )),
            Value::Arr(a) => {
                let arr = a.borrow();
                let list = (api.PyList_New)(arr.len() as isize);
                for (i, item) in arr.iter().enumerate() {
                    match value_to_py(api, item) {
                        Ok(o) => {
                            // SetItem 窃取 o 的引用。
                            (api.PyList_SetItem)(list, i as isize, o);
                        }
                        Err(e) => {
                            // 释放已装入前 i 项的 list（槽位引用随 list 一起释放）。
                            (api.Py_DecRef)(list);
                            return Err(e);
                        }
                    }
                }
                Ok(list)
            }
            Value::Map(m) => {
                let dict = (api.PyDict_New)();
                for (k, item) in m.borrow().iter() {
                    let o = match value_to_py(api, item) {
                        Ok(o) => o,
                        Err(e) => {
                            (api.Py_DecRef)(dict);
                            return Err(e);
                        }
                    };
                    let ckey = std::ffi::CString::new(k.as_str()).unwrap_or_default();
                    // PyDict_SetItemString 会 incref（不窃取），故随后释放本处新引用。
                    let rc = (api.PyDict_SetItemString)(dict, ckey.as_ptr(), o);
                    (api.Py_DecRef)(o);
                    if rc != 0 {
                        (api.Py_DecRef)(dict);
                        return Err(format!("dict 键 {k:?} 写入 Python 字典失败"));
                    }
                }
                Ok(dict)
            }
            // 函数/闭包/宿主函数/内建函数不跨语言：明确报错，绝不静默丢弃成 None。
            Value::Func(_) => Err(
                "BECF 函数/闭包不能作为参数传给 Python（函数不跨语言）；\
                 请在 BECF 侧先调用得到标量/容器，或改用可序列化数据"
                    .to_string(),
            ),
            Value::HostFn(_) => Err(
                "宿主函数（HostFn）不能作为参数传给 Python；\
                 请在 BECF 侧调用后只传递可序列化结果"
                    .to_string(),
            ),
            Value::Builtin(_) => Err(
                "内建函数（Builtin）不能作为参数传给 Python；\
                 请在 BECF 侧调用后只传递可序列化结果"
                    .to_string(),
            ),
        }
    }
}
