//! C# → 宿主 反向桥（2026-12-13）。
//!
//! ## 背景（第 12 轮遗留缺口）
//! 第 12 轮结论是「C# 反向 P/Invoke 宿主不可行（`0x8007007E`）」：`becf-script`
//! 当时是纯 rlib，进程里没有可被 `DllImport` 解析的模块。真实原因不是 CLR 限制，
//! 而是**没有导出符号的宿主模块**——只要把桥接函数导出在「已经加载且静态链接了
//! `becf-script` 的那个 cdylib」里，C# 就能反过来调 Rust：
//!
//! * 进程里加载的是 `mainstream.dll`（launcher `becf.exe --dll` 或正式包），它静态
//!   链接了 `becf-script` 与 `becf-engine`；
//! * `[DllImport("mainstream.dll")]` 解析到的是**同一个已加载模块**（Windows 按模块名
//!   命中已加载模块，不会再加载第二份），因此线程本地指针、Host 实现都是同一份静态数据。
//!
//! ## 协议（跨 CLR 边界只用 ANSI 字符串）
//! `becf_cs_host_call(name: *const c_char, args_json: *const c_char) -> *const c_char`
//!
//! * `name`：宿主函数名（与 BECF 脚本同一套：`set_pos` / `spawn_empty` / `ui_text` …）；
//! * `args_json`：实参数组 JSON，如 `"[1,2,3]"`、`"[\"HUD Score\",\"分数 10\"]"`；
//! * 返回：`{"ok":true,"v":<JSON>}` 或 `{"ok":false,"err":"<消息>"}`。
//!
//! 返回指针指向**线程本地** `CString`，仅在本次调用到下次调用之间有效；C# 侧必须
//! 立刻用 `Marshal.PtrToStringAnsi` 拷走。
//!
//! ## 边界
//! * 没有正在执行的事件时调用 → `{"ok":false,"err":"没有正在执行的脚本事件…"}`，不 panic；
//! * 只支持标量/数组参数与标量/数组返回；字典进 Host 用 `Value::Map` 但出参不含对象。
//! * Host 侧能力仍由调用方传入的 `dyn Host` 决定（SceneRuntime 的 `EntityHost` 只实现
//!   它声明的那批函数），本模块不做任何“假装支持”。

use std::cell::Cell;
use std::ffi::CString;

use crate::vm::{Host, Value};

/// 线程本地保存的 `&mut dyn Host` 胖指针（数据指针 + vtable 指针）。
#[derive(Clone, Copy)]
struct HostPtr {
    data: *mut (),
    vt: *mut (),
}

thread_local! {
    static CURRENT_HOST: Cell<Option<HostPtr>> = const { Cell::new(None) };
}

impl HostPtr {
    fn from_host(host: &mut dyn Host) -> Self {
        // 胖指针的内存布局就是 (data, vtable)；用 transmute 拷贝两个机器字。
        let raw: [*mut (); 2] = unsafe { std::mem::transmute(host) };
        HostPtr {
            data: raw[0],
            vt: raw[1],
        }
    }

    /// # Safety
    /// 只能在指针仍然有效（即 `with_host` 的作用域内、同线程）时调用。
    unsafe fn as_host<'a>(self) -> &'a mut dyn Host {
        let raw: [*mut (); 2] = [self.data, self.vt];
        std::mem::transmute::<[*mut (); 2], &'a mut dyn Host>(raw)
    }
}

/// 在「当前线程正在执行的脚本事件」期间安装 Host，事件返回后恢复原值。
///
/// C# 事件在 CLR 的同一线程上执行，期间它通过 `DllImport` 回调 [`dispatch`]，
/// 因此这里用线程本地保存指针，而不是全局锁（多线程各自独立）。
pub fn with_host<R>(host: &mut dyn Host, f: impl FnOnce() -> R) -> R {
    struct Guard(Option<HostPtr>);
    impl Drop for Guard {
        fn drop(&mut self) {
            CURRENT_HOST.with(|c| c.set(self.0));
        }
    }
    let prev = CURRENT_HOST.with(|c| c.replace(Some(HostPtr::from_host(host))));
    let _guard = Guard(prev);
    f()
}

/// 是否有正在执行的事件（`with_host` 作用域内）。
pub fn has_current_host() -> bool {
    CURRENT_HOST.with(|c| c.get().is_some())
}

/// 调用当前事件 Host 的函数；返回 JSON 信封字符串。
///
/// 这是导出给 C# 的唯一入口（见模块文档）；错误一律变成 `{"ok":false,...}`。
pub fn dispatch(name: &str, args_json: &str) -> String {
    let slot = CURRENT_HOST.with(|c| c.get());
    let Some(slot) = slot else {
        return error_json(E_NO_HOST, "没有正在执行的脚本事件（C# 只能在 on_<事件> 内调用宿主）");
    };
    let name = name.trim();
    if name.is_empty() {
        return error_json(E_EMPTY_NAME, "宿主函数名为空");
    }
    let args = match parse_args(args_json) {
        Ok(a) => a,
        Err(e) => return error_json(E_BAD_ARGS, &format!("参数 JSON 解析失败：{e}")),
    };
    let host = unsafe { slot.as_host() };
    // 「宿主根本没实现」不能伪装成「调用成功、值为 null」。
    //
    // 为什么不在调用前就拦：`known_names` 目前是**不完全**的声明清单（例如
    // `key_down` / `set_scale_of` / `destroy_entity` 都有实现却没列进去），
    // 调用前拦截会误杀在跑的脚本。改成事后判定：宿主声明了清单、名字不在清单里、
    // 且返回值是 `Nil`（= 落到了 `_ => Value::Nil` 兜底分支）→ 判为未实现。
    // 返回了真实值的未列名字照旧放行（兼容历史宿主）。
    let declared: Vec<String> = host.known_names().iter().map(|s| s.to_string()).collect();
    let value = host.call(name, &args);
    if !declared.is_empty() && !declared.iter().any(|d| d == name) && matches!(value, Value::Nil) {
        return error_json(
            E_UNKNOWN_FN,
            &format!(
                "宿主未实现函数 {name:?}（共 {} 个已声明；见 Host::known_names）",
                declared.len()
            ),
        );
    }
    format!("{{\"ok\":true,\"v\":{}}}", value_to_json(&value))
}

/// 错误码前缀（C# 侧按前缀分类：`E_*` 全部是「宿主没做/没实现」，不是脚本 bug）。
///
/// 约定：`err` 字段一律以 `E_` 开头，便于脚本侧 `Becf.Host.Error()` 原样上报而不崩溃。
pub const E_NO_HOST: &str = "E_NO_HOST";
pub const E_EMPTY_NAME: &str = "E_NAME_EMPTY";
pub const E_BAD_ARGS: &str = "E_BAD_ARGS";
pub const E_UNKNOWN_FN: &str = "E_UNKNOWN_FN";

/// 把 JSON 参数数组转成 Host 调用需要的 `Value` 列表。
fn parse_args(json: &str) -> Result<Vec<Value>, String> {
    let text = json.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let root = becf_json::parse(text).map_err(|e| e.to_string())?;
    let arr = root.as_arr().ok_or_else(|| "参数必须是 JSON 数组".to_string())?;
    Ok(arr.iter().map(json_to_value).collect())
}

fn json_to_value(j: &becf_json::Json) -> Value {
    use becf_json::Json;
    match j {
        Json::Null => Value::Nil,
        Json::Bool(b) => Value::Bool(*b),
        Json::Num(n) => Value::Num(*n),
        Json::Str(s) => Value::Str(s.clone()),
        Json::Arr(items) => {
            let v: Vec<Value> = items.iter().map(json_to_value).collect();
            Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(v)))
        }
        Json::Obj(pairs) => {
            let mut out = std::collections::HashMap::new();
            for (k, val) in pairs {
                out.insert(k.clone(), json_to_value(val));
            }
            Value::Map(std::rc::Rc::new(std::cell::RefCell::new(out)))
        }
    }
}

/// 把 Host 返回值编码成 JSON（字典按对象、数组按数组、其它标量直出）。
pub fn value_to_json(v: &Value) -> String {
    match v {
        Value::Nil => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Num(n) => {
            if n.is_finite() {
                n.to_string()
            } else {
                "null".to_string()
            }
        }
        Value::Str(s) => format!("\"{}\"", escape_json(s)),
        Value::Arr(items) => {
            let inner: Vec<String> = items.borrow().iter().map(value_to_json).collect();
            format!("[{}]", inner.join(","))
        }
        Value::Map(map) => {
            let inner: Vec<String> = map
                .borrow()
                .iter()
                .map(|(k, val)| format!("\"{}\":{}", escape_json(k), value_to_json(val)))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        // 函数/宿主函数/内建函数不能跨边界：按 null 处理，不谎报可序列化。
        Value::Func(_) | Value::HostFn(_) | Value::Builtin(_) => "null".to_string(),
    }
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn error_json(code: &str, msg: &str) -> String {
    format!(
        "{{\"ok\":false,\"err\":\"{}: {}\"}}",
        escape_json(code),
        escape_json(msg)
    )
}

/// 导出函数用：把 Rust 字符串放进线程本地 `CString` 并返回裸指针。
///
/// # Safety
/// 指针只在下一次调用前有效；调用方必须立即拷贝。
pub unsafe fn to_c_ptr(text: &str) -> *const std::os::raw::c_char {
    thread_local! {
        static LAST: std::cell::RefCell<CString> =
            std::cell::RefCell::new(CString::new("").unwrap());
    }
    let bytes = text.replace('\0', " ");
    let c = CString::new(bytes).unwrap_or_else(|_| CString::new("").unwrap());
    LAST.with(|l| {
        *l.borrow_mut() = c;
        l.borrow().as_ptr()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::Host;

    struct FakeHost {
        calls: Vec<(String, Vec<String>)>,
    }

    impl Host for FakeHost {
        fn call(&mut self, name: &str, args: &[Value]) -> Value {
            self.calls.push((
                name.to_string(),
                args.iter()
                    .map(|a| match a {
                        Value::Num(n) => n.to_string(),
                        Value::Str(s) => s.clone(),
                        Value::Bool(b) => b.to_string(),
                        Value::Nil => "nil".into(),
                        _ => "complex".into(),
                    })
                    .collect(),
            ));
            match name {
                "set_pos" => Value::Num(1.0),
                "self_name" => Value::Str("Player".into()),
                "ok" => Value::Bool(true),
                _ => Value::Nil,
            }
        }
    }

    #[test]
    fn dispatch_without_host_is_error_not_panic() {
        let out = dispatch("set_pos", "[1,2,3]");
        assert!(out.contains("\"ok\":false"), "{out}");
        assert!(out.contains("没有正在执行的脚本事件"), "{out}");
    }

    #[test]
    fn dispatch_forwards_scalar_args_and_encodes_result() {
        let mut h = FakeHost { calls: Vec::new() };
        let out = with_host(&mut h, || dispatch("set_pos", "[1,2.5,-3]"));
        assert_eq!(out, "{\"ok\":true,\"v\":1}", "{out}");
        assert_eq!(h.calls[0].0, "set_pos");
        assert_eq!(h.calls[0].1, vec!["1", "2.5", "-3"]);

        let out = with_host(&mut h, || dispatch("self_name", "[]"));
        assert!(out.contains("\"Player\""), "{out}");

        let out = with_host(&mut h, || dispatch("ok", "[\"x\"]"));
        assert!(out.contains("true"), "{out}");
    }

    #[test]
    fn host_is_restored_after_scope() {
        let mut h = FakeHost { calls: Vec::new() };
        let _ = with_host(&mut h, || dispatch("ok", "[]"));
        assert!(!has_current_host());
        assert!(dispatch("ok", "[]").contains("\"ok\":false"));
    }

    #[test]
    fn bad_json_is_reported() {
        let mut h = FakeHost { calls: Vec::new() };
        let out = with_host(&mut h, || dispatch("ok", "not json"));
        assert!(out.contains("\"ok\":false"), "{out}");
    }

    #[test]
    fn json_roundtrip_shapes() {        assert_eq!(value_to_json(&Value::Nil), "null");
        assert_eq!(value_to_json(&Value::Num(2.5)), "2.5");
        assert_eq!(value_to_json(&Value::Str("a\"b".into())), "\"a\\\"b\"");
        let arr = Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
            Value::Num(1.0),
            Value::Bool(false),
        ])));
        assert_eq!(value_to_json(&arr), "[1,false]");
        let args = parse_args("[\"s\",3,true,null,[1,2]]").unwrap();
        assert_eq!(args.len(), 5);
        assert!(matches!(args[0], Value::Str(_)));
        assert!(matches!(args[4], Value::Arr(_)));
    }

    /// 信封必须是**合法 JSON**且形状固定（C# 侧用字符串搜索 `"ok":true` 判断，
    /// 形状一旦漂移，所有脚本的返回值解析都会静默变 fallback）。
    #[test]
    fn envelope_is_valid_json_with_fixed_shape() {
        let mut h = FakeHost { calls: Vec::new() };
        let ok = with_host(&mut h, || dispatch("set_pos", "[1,2,3]"));
        let v = becf_json::parse(&ok).expect("ok 信封必须是合法 JSON");
        assert!(v.get("ok").and_then(becf_json::Json::as_bool).unwrap_or(false));
        assert!(v.get("v").is_some());

        let bad = with_host(&mut h, || dispatch("set_pos", "{\"a\":1}"));
        let v = becf_json::parse(&bad).expect("err 信封必须是合法 JSON");
        assert_eq!(v.get("ok").and_then(becf_json::Json::as_bool), Some(false));
        assert!(v
            .get("err")
            .and_then(becf_json::Json::as_str)
            .unwrap_or("")
            .contains("必须是 JSON 数组"));
    }

    #[test]
    fn empty_name_is_rejected_not_forwarded() {
        let mut h = FakeHost { calls: Vec::new() };
        let out = with_host(&mut h, || dispatch("  ", "[]"));
        assert!(out.contains("\"ok\":false"), "{out}");
        assert!(out.contains("宿主函数名为空"), "{out}");
        assert!(h.calls.is_empty(), "空函数名不应打进 Host");
    }

    #[test]
    fn errors_carry_e_prefix_codes() {
        // C# 侧按 `E_` 前缀区分「宿主没实现」与「脚本自身异常」。
        let no_host = dispatch("set_pos", "[]");
        assert!(no_host.contains(E_NO_HOST), "{no_host}");
        let mut h = FakeHost { calls: Vec::new() };
        let bad = with_host(&mut h, || dispatch("set_pos", "{}"));
        assert!(bad.contains(E_BAD_ARGS), "{bad}");
        let empty = with_host(&mut h, || dispatch("", "[]"));
        assert!(empty.contains(E_EMPTY_NAME), "{empty}");
    }

    /// 白名单闸（事后判定）：宿主声明了 `known_names` 但没声明这个名字、
    /// 且落到 `Nil` 兜底时，桥必须报错，不能打成 `{"ok":true,"v":null}`
    /// （否则脚本把「没实现」误读成「值为空」）。返回真实值的未列名字仍放行。
    #[test]
    fn unknown_host_function_is_rejected_when_host_declares_names() {
        struct NarrowHost {
            calls: usize,
            value: Value,
        }
        impl Host for NarrowHost {
            fn call(&mut self, _name: &str, _args: &[Value]) -> Value {
                self.calls += 1;
                self.value.clone()
            }
            fn known_names(&self) -> &[&str] {
                &["set_pos", "rigidbody_velocity"]
            }
        }

        // 未实现（Nil 兜底）→ E_UNKNOWN_FN
        let mut h = NarrowHost {
            calls: 0,
            value: Value::Nil,
        };
        let out = with_host(&mut h, || dispatch("add_component", "[1,\"Rigidbody\"]"));
        assert!(out.contains("\"ok\":false"), "{out}");
        assert!(out.contains(E_UNKNOWN_FN), "{out}");
        assert_eq!(h.calls, 1);

        // 声明过、且返回真实值的照常放行。
        let mut h2 = NarrowHost {
            calls: 0,
            value: Value::Num(1.0),
        };
        let ok = with_host(&mut h2, || dispatch("rigidbody_velocity", "[1]"));
        assert!(ok.contains("\"ok\":true"), "{ok}");
        assert_eq!(h2.calls, 1);
    }

    /// 未列进 `known_names` 的**历史**函数（如 `key_down`）只要返回真实值就必须放行，
    /// 否则会误杀在跑的脚本。
    #[test]
    fn unlisted_legacy_function_with_real_value_still_passes() {
        struct LegacyHost;
        impl Host for LegacyHost {
            fn call(&mut self, _name: &str, _args: &[Value]) -> Value {
                Value::Bool(true)
            }
            fn known_names(&self) -> &[&str] {
                &["set_pos"]
            }
        }
        let mut h = LegacyHost;
        let out = with_host(&mut h, || dispatch("key_down", "[\"space\"]"));
        assert!(out.contains("\"ok\":true"), "{out}");
    }
}
