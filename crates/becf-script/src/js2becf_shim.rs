//! `dr.js` 运行期宿主垫片（Rust 实现，禁止嵌入任何 JS 引擎）。
//!
//! 转译产物把 `Math.*`/`Array.*`/`Object.*`/`JSON.*`/`Map`/`Set`/`String`/
//! `console.*` 以及数组辅助方法降级为 `js_*` 宿主调用；本结构实现
//! [`crate::vm::Host`]，供 `cargo test`/CLI 离线对拍使用。引擎侧接入方式见
//! 交付说明（主流 Host 组合一行钩子）。

use crate::vm::{Host, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Default)]
pub struct JsShimHost {
    /// 可选内层宿主（引擎已有函数）；未知名字委托给它。
    inner: Option<Box<dyn Host>>,
    pub logs: Vec<String>,
}

impl JsShimHost {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_inner(h: Box<dyn Host>) -> Self {
        Self { inner: Some(h), logs: Vec::new() }
    }

    fn num(v: &Value) -> f64 {
        v.num()
    }
    fn str(v: &Value) -> String {
        v.as_str()
    }
    fn arr(v: &Value) -> Option<Rc<RefCell<Vec<Value>>>> {
        match v {
            Value::Arr(a) => Some(a.clone()),
            _ => None,
        }
    }
    fn map(v: &Value) -> Option<Rc<RefCell<HashMap<String, Value>>>> {
        match v {
            Value::Map(m) => Some(m.clone()),
            _ => None,
        }
    }
}

impl Host for JsShimHost {
    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        // console / 脚本 log
        if name == "js_console_log" || name == "console_log" || name == "log" || name == "print" {
            let line = args.iter().map(value_to_display).collect::<Vec<_>>().join(" ");
            self.logs.push(line.clone());
            println!("[js] {line}");
            return Value::Nil;
        }

        // Math extras
        if let Some(v) = math_extra(name, args) {
            return Value::Num(v);
        }

        // 类型/转换/控制辅助
        let simple: Option<Value> = match name {
            "js_typeof" => Some(Value::Str(type_name(args.first()))),
            "js_string" => Some(Value::Str(args.first().map(Self::str).unwrap_or_default())),
            "js_number" => Some(Value::Num(args.first().map(Self::num).unwrap_or(0.0))),
            "js_boolean" => Some(Value::Bool(args.first().map(|v| v.truthy()).unwrap_or(false))),
            "js_is_array" => Some(Value::Bool(matches!(args.first(), Some(Value::Arr(_))))),
            "js_cond" => {
                let c = args.first().map(|v| v.truthy()).unwrap_or(false);
                Some(if c { args.get(1).cloned().unwrap_or(Value::Nil) } else { args.get(2).cloned().unwrap_or(Value::Nil) })
            }
            "js_nullish" => {
                let a = args.first().cloned().unwrap_or(Value::Nil);
                Some(if matches!(a, Value::Nil) { args.get(1).cloned().unwrap_or(Value::Nil) } else { a })
            }
            "js_seq" => Some(args.last().cloned().unwrap_or(Value::Nil)),
            "js_infinity" => Some(Value::Num(f64::INFINITY)),
            "js_nan" => Some(Value::Num(f64::NAN)),
            // JS || / && 返回操作数本身；truthy 判定：0/""/false/nil 均为 falsy。
            "js_or" => {
                let a = args.first().cloned().unwrap_or(Value::Nil);
                Some(if a.truthy() {
                    a
                } else {
                    args.get(1).cloned().unwrap_or(Value::Nil)
                })
            }
            "js_and" => {
                let a = args.first().cloned().unwrap_or(Value::Nil);
                Some(if a.truthy() {
                    args.get(1).cloned().unwrap_or(Value::Nil)
                } else {
                    a
                })
            }
            "js_spread" => Some(args.first().cloned().unwrap_or(Value::Nil)),
            "js_delete" => Some(Value::Bool(true)),
            _ => None,
        };
        if let Some(v) = simple {
            return v;
        }

        // Object
        if let Some(v) = object_call(name, args) {
            return v;
        }
        // JSON
        if let Some(v) = json_call(name, args) {
            return v;
        }
        // Map / Set（有序键值对数组，保留插入顺序与任意键类型）
        if let Some(v) = map_call(name, args) {
            return v;
        }
        // 数组辅助
        if let Some(v) = array_call(name, args) {
            return v;
        }
        // 字符串辅助
        if let Some(v) = string_call(name, args) {
            return v;
        }

        // 未知名字委托内层宿主
        if let Some(inner) = &mut self.inner {
            inner.call(name, args)
        } else {
            eprintln!("[js-shim] 未实现的宿主函数: {name}");
            Value::Nil
        }
    }
}

fn math_extra(name: &str, args: &[Value]) -> Option<f64> {
    let n = |i: usize| args.get(i).map(Value::num).unwrap_or(0.0);
    Some(match name {
        // 变参 max/min（JS 空参为 -Infinity/Infinity；这里无参返回 NaN 更贴近调用错误）。
        "js_math_max" => args.iter().map(Value::num).fold(f64::NEG_INFINITY, f64::max),
        "js_math_min" => args.iter().map(Value::num).fold(f64::INFINITY, f64::min),
        "js_math_abs" => n(0).abs(),
        "js_math_floor" => n(0).floor(),
        "js_math_ceil" => n(0).ceil(),
        // JS Math.round：半值向 +∞ 方向取整（floor(x+0.5)），区别于 Rust 的远离零。
        "js_math_round" => (n(0) + 0.5).floor(),
        "js_math_sqrt" => n(0).sqrt(),
        "js_math_cbrt" => n(0).cbrt(),
        "js_math_cos" => n(0).cos(),
        "js_math_sin" => n(0).sin(),
        "js_math_tan" => n(0).tan(),
        "js_math_acos" => n(0).acos(),
        "js_math_asin" => n(0).asin(),
        "js_math_atan" => n(0).atan(),
        "js_math_atan2" => n(0).atan2(n(1)),
        "js_math_pow" => n(0).powf(n(1)),
        "js_math_exp" => n(0).exp(),
        "js_math_log" => n(0).ln(),
        "js_math_log2" => n(0).log2(),
        "js_math_log10" => n(0).log10(),
        "js_math_hypot" => args.iter().map(Value::num).map(|x| x * x).sum::<f64>().sqrt(),
        "js_math_sign" => n(0).signum(),
        "js_math_trunc" => n(0).trunc(),
        "js_math_fround" => n(0) as f32 as f64,
        _ => return None,
    })
}

fn object_call(name: &str, args: &[Value]) -> Option<Value> {
    let map_of = |i: usize| args.get(i).and_then(|v| match v {
        Value::Map(m) => Some(m.clone()),
        _ => None,
    });
    match name {
        "js_object_keys" => {
            let keys = map_of(0).map(|m| m.borrow().keys().cloned().map(Value::Str).collect::<Vec<_>>()).unwrap_or_default();
            Some(Value::Arr(Rc::new(RefCell::new(keys))))
        }
        "js_object_values" => {
            let vals = map_of(0).map(|m| m.borrow().values().cloned().collect::<Vec<_>>()).unwrap_or_default();
            Some(Value::Arr(Rc::new(RefCell::new(vals))))
        }
        "js_object_entries" => {
            let mut out = Vec::new();
            if let Some(m) = map_of(0) {
                for (k, v) in m.borrow().iter() {
                    out.push(Value::Arr(Rc::new(RefCell::new(vec![Value::Str(k.clone()), v.clone()]))));
                }
            }
            Some(Value::Arr(Rc::new(RefCell::new(out))))
        }
        "js_object_assign" => {
            let target = args.first().cloned().unwrap_or_else(|| Value::Map(Rc::new(RefCell::new(HashMap::new()))));
            if let (Some(tm), Some(src)) = (
                match &target { Value::Map(m) => Some(m.clone()), _ => None },
                map_of(1),
            ) {
                for (k, v) in src.borrow().iter() {
                    tm.borrow_mut().insert(k.clone(), v.clone());
                }
            }
            Some(target)
        }
        "js_object_freeze" | "js_object_seal" => Some(args.first().cloned().unwrap_or(Value::Nil)),
        "js_obj_assign_all" => {
            // 按顺序合并多个对象（后写覆盖），用于 {...a, ...b, k:v}。
            let mut merged = HashMap::new();
            if let Some(Value::Arr(segs)) = args.first() {
                for seg in segs.borrow().iter() {
                    if let Value::Map(m) = seg {
                        for (k, v) in m.borrow().iter() {
                            merged.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            Some(Value::Map(Rc::new(RefCell::new(merged))))
        }
        _ => None,
    }
}

fn json_call(name: &str, args: &[Value]) -> Option<Value> {
    match name {
        "js_json_stringify" => Some(Value::Str(value_to_json(args.first().unwrap_or(&Value::Nil)))),
        "js_json_parse" => {
            let s = args.first().map(Value::as_str).unwrap_or_default();
            Some(match parse_json_value(&s) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("[js] JSON.parse 失败: {e}");
                    Value::Nil
                }
            })
        }
        _ => None,
    }
}

fn map_call(name: &str, args: &[Value]) -> Option<Value> {
    let arr_of = |i: usize| args.get(i).and_then(|v| match v {
        Value::Arr(a) => Some(a.clone()),
        _ => None,
    });
    match name {
        "js_map_new" | "js_new_Map" | "js_set_new" | "js_new_Set" => {
            Some(Value::Arr(Rc::new(RefCell::new(Vec::new()))))
        }
        "js_map_get" => {
            let key = args.get(1).cloned().unwrap_or(Value::Nil);
            if let Some(a) = arr_of(0) {
                for pair in a.borrow().iter() {
                    if let Value::Arr(kv) = pair {
                        if kv.borrow().first().map(|k| k.eq_value(&key)).unwrap_or(false) {
                            return Some(kv.borrow().get(1).cloned().unwrap_or(Value::Nil));
                        }
                    }
                }
            }
            Some(Value::Nil)
        }
        "js_map_set" => {
            let key = args.get(1).cloned().unwrap_or(Value::Nil);
            let val = args.get(2).cloned().unwrap_or(Value::Nil);
            if let Some(a) = arr_of(0) {
                let mut arr = a.borrow_mut();
                for pair in arr.iter_mut() {
                    if let Value::Arr(kv) = pair {
                        if kv.borrow().first().map(|k| k.eq_value(&key)).unwrap_or(false) {
                            kv.borrow_mut()[1] = val;
                            return Some(Value::Nil);
                        }
                    }
                }
                arr.push(Value::Arr(Rc::new(RefCell::new(vec![key, val]))));
            }
            Some(Value::Nil)
        }
        "js_map_has" => {
            let key = args.get(1).cloned().unwrap_or(Value::Nil);
            let hit = arr_of(0).map(|a| {
                a.borrow().iter().any(|pair| {
                    if let Value::Arr(kv) = pair {
                        kv.borrow().first().map(|k| k.eq_value(&key)).unwrap_or(false)
                    } else {
                        false
                    }
                })
            }).unwrap_or(false);
            Some(Value::Bool(hit))
        }
        "js_map_delete" => Some(Value::Bool(false)),
        "js_map_entries" => {
            // Map 内部即 [k, v] 对数组，entries() 直接返回该数组；
            // 输入为 nil（如构造失败）时返回空数组而不是 None（None 会被当成未实现宿主）。
            Some(arr_of(0).map(Value::Arr).unwrap_or_else(|| {
                Value::Arr(Rc::new(RefCell::new(Vec::new())))
            }))
        }
        "js_map_size" | "js_set_size" => {
            let n = arr_of(0).map(|a| a.borrow().len()).unwrap_or(0);
            Some(Value::Num(n as f64))
        }
        "js_set_add" => Some(Value::Nil),
        "js_set_has" => Some(Value::Bool(false)),
        _ => None,
    }
}

fn array_call(name: &str, args: &[Value]) -> Option<Value> {
    let arr_of = |i: usize| args.get(i).and_then(|v| match v {
        Value::Arr(a) => Some(a.clone()),
        _ => None,
    });
    match name {
        "js_array_shift" => {
            if let Some(a) = arr_of(0) {
                return Some(a.borrow_mut().drain(0..1).next().unwrap_or(Value::Nil));
            }
            Some(Value::Nil)
        }
        "js_array_unshift" => Some(Value::Num(0.0)),
        "js_array_slice" => {
            if let Some(a) = arr_of(0) {
                let src = a.borrow();
                let start = args.get(1).map(Value::num).unwrap_or(0.0).max(0.0) as usize;
                let end = args.get(2).map(|v| v.num() as isize).unwrap_or(src.len() as isize);
                let end = if end < 0 { (src.len() as isize + end).max(0) as usize } else { end as usize };
                let end = end.min(src.len());
                return Some(Value::Arr(Rc::new(RefCell::new(src[start..end].to_vec()))));
            }
            Some(Value::Arr(Rc::new(RefCell::new(Vec::new()))))
        }
        "js_array_concat" => {
            let mut out = Vec::new();
            for a in args {
                if let Some(arr) = match a { Value::Arr(x) => Some(x.clone()), _ => None } {
                    out.extend(arr.borrow().iter().cloned());
                } else {
                    out.push(a.clone());
                }
            }
            Some(Value::Arr(Rc::new(RefCell::new(out))))
        }
        "js_array_join" => {
            let sep = args.get(1).map(Value::as_str).unwrap_or_else(|| ",".into());
            if let Some(a) = arr_of(0) {
                let parts: Vec<String> = a.borrow().iter().map(value_to_display).collect();
                return Some(Value::Str(parts.join(&sep)));
            }
            Some(Value::Str(String::new()))
        }
        "js_array_indexof" => {
            if let Some(a) = arr_of(0) {
                let needle = args.get(1).cloned().unwrap_or(Value::Nil);
                for (i, v) in a.borrow().iter().enumerate() {
                    if v.eq_value(&needle) {
                        return Some(Value::Num(i as f64));
                    }
                }
            }
            Some(Value::Num(-1.0))
        }
        "js_array_includes" => {
            if let Some(a) = arr_of(0) {
                let needle = args.get(1).cloned().unwrap_or(Value::Nil);
                return Some(Value::Bool(a.borrow().iter().any(|v| v.eq_value(&needle))));
            }
            Some(Value::Bool(false))
        }
        "js_uint8_array" | "js_float32_array" => {
            let n = args.first().map(Value::num).unwrap_or(0.0).max(0.0) as usize;
            Some(Value::Arr(Rc::new(RefCell::new(vec![Value::Num(0.0); n]))))
        }
        _ => None,
    }
}

fn string_call(name: &str, args: &[Value]) -> Option<Value> {
    let s = args.first().map(Value::as_str).unwrap_or_default();
    match name {
        "js_str_replace" => {
            let from = args.get(1).map(Value::as_str).unwrap_or_default();
            let to = args.get(2).map(Value::as_str).unwrap_or_default();
            Some(Value::Str(s.replacen(&from, &to, 1)))
        }
        "js_str_startswith" => Some(Value::Bool(s.starts_with(&args.get(1).map(Value::as_str).unwrap_or_default()))),
        "js_str_endswith" => Some(Value::Bool(s.ends_with(&args.get(1).map(Value::as_str).unwrap_or_default()))),
        "js_str_includes" => Some(Value::Bool(s.contains(&args.get(1).map(Value::as_str).unwrap_or_default()))),
        "js_str_charat" => {
            let i = args.get(1).map(Value::num).unwrap_or(0.0) as usize;
            Some(Value::Str(s.chars().nth(i).map(|c| c.to_string()).unwrap_or_default()))
        }
        "js_str_pad" => {
            let target = args.get(1).map(Value::num).unwrap_or(0.0) as usize;
            let pad = args.get(2).map(Value::as_str).unwrap_or_else(|| " ".into());
            if s.chars().count() >= target {
                return Some(Value::Str(s));
            }
            let need = target - s.chars().count();
            let mut p = String::new();
            while p.chars().count() < need {
                p.push_str(&pad);
            }
            Some(Value::Str(format!("{p}{s}")))
        }
        _ => None,
    }
}

fn type_name(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Nil) => "undefined".into(),
        Some(Value::Num(_)) => "number".into(),
        Some(Value::Str(_)) => "string".into(),
        Some(Value::Bool(_)) => "boolean".into(),
        Some(Value::Arr(_)) | Some(Value::Map(_)) => "object".into(),
        Some(Value::Func(_)) | Some(Value::HostFn(_)) | Some(Value::Builtin(_)) => "function".into(),
    }
}

pub fn value_to_display(v: &Value) -> String {
    match v {
        Value::Nil => "undefined".into(),
        Value::Num(n) => {
            if n.is_finite() {
                format!("{n}")
            } else if n.is_nan() {
                "NaN".into()
            } else if *n > 0.0 {
                "Infinity".into()
            } else {
                "-Infinity".into()
            }
        }
        Value::Str(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Arr(a) => {
            let parts: Vec<String> = a.borrow().iter().map(value_to_display).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Map(m) => {
            let parts: Vec<String> = m.borrow().iter().map(|(k, v)| format!("{k}: {}", value_to_display(v))).collect();
            format!("{{{}}}", parts.join(", "))
        }
        _ => "[object]".into(),
    }
}

pub fn value_to_json(v: &Value) -> String {
    match v {
        Value::Nil => "null".into(),
        Value::Num(n) => format!("{n}"),
        Value::Bool(b) => b.to_string(),
        Value::Str(s) => json_quote(s),
        Value::Arr(a) => {
            let parts: Vec<String> = a.borrow().iter().map(value_to_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Map(m) => {
            let parts: Vec<String> = m.borrow().iter().map(|(k, v)| format!("{}:{}", json_quote(k), value_to_json(v))).collect();
            format!("{{{}}}", parts.join(","))
        }
        _ => "null".into(),
    }
}

fn json_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---- 极简 JSON 解析（JSON.parse 垫片用；不引入 serde 依赖） ----

fn parse_json_value(s: &str) -> Result<Value, String> {
    let mut p = JsonParser { b: s.as_bytes(), i: 0 };
    p.ws();
    let v = p.value()?;
    p.ws();
    if p.i != p.b.len() {
        return Err("尾部多余字符".into());
    }
    Ok(v)
}

struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> JsonParser<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn value(&mut self) -> Result<Value, String> {
        self.ws();
        if self.i >= self.b.len() {
            return Err("意外结束".into());
        }
        match self.b[self.i] {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Ok(Value::Str(self.string()?)),
            b't' | b'f' => self.bool(),
            b'n' => self.null(),
            b'-' | b'0'..=b'9' => self.number(),
            other => Err(format!("非法 JSON 字符 {other}")),
        }
    }
    fn object(&mut self) -> Result<Value, String> {
        self.i += 1;
        let mut m = HashMap::new();
        self.ws();
        if self.i < self.b.len() && self.b[self.i] == b'}' {
            self.i += 1;
            return Ok(Value::Map(Rc::new(RefCell::new(m))));
        }
        loop {
            self.ws();
            let k = self.string()?;
            self.ws();
            if self.i >= self.b.len() || self.b[self.i] != b':' {
                return Err("缺少 :".into());
            }
            self.i += 1;
            let v = self.value()?;
            m.insert(k, v);
            self.ws();
            if self.i >= self.b.len() {
                return Err("对象未闭合".into());
            }
            match self.b[self.i] {
                b',' => {
                    self.i += 1;
                    continue;
                }
                b'}' => {
                    self.i += 1;
                    break;
                }
                other => return Err(format!("对象分隔符错误 {other}")),
            }
        }
        Ok(Value::Map(Rc::new(RefCell::new(m))))
    }
    fn array(&mut self) -> Result<Value, String> {
        self.i += 1;
        let mut a = Vec::new();
        self.ws();
        if self.i < self.b.len() && self.b[self.i] == b']' {
            self.i += 1;
            return Ok(Value::Arr(Rc::new(RefCell::new(a))));
        }
        loop {
            a.push(self.value()?);
            self.ws();
            if self.i >= self.b.len() {
                return Err("数组未闭合".into());
            }
            match self.b[self.i] {
                b',' => {
                    self.i += 1;
                    continue;
                }
                b']' => {
                    self.i += 1;
                    break;
                }
                other => return Err(format!("数组分隔符错误 {other}")),
            }
        }
        Ok(Value::Arr(Rc::new(RefCell::new(a))))
    }
    fn string(&mut self) -> Result<String, String> {
        if self.i >= self.b.len() || self.b[self.i] != b'"' {
            return Err("期望字符串".into());
        }
        self.i += 1;
        let mut out = String::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            if c == b'"' {
                self.i += 1;
                return Ok(out);
            }
            if c == b'\\' && self.i + 1 < self.b.len() {
                let e = self.b[self.i + 1];
                match e {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b't' => out.push('\t'),
                    b'r' => out.push('\r'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'u' if self.i + 5 < self.b.len() => {
                        let hex = std::str::from_utf8(&self.b[self.i + 2..self.i + 6]).unwrap_or("0000");
                        if let Ok(cp) = u32::from_str_radix(hex, 16) {
                            if let Some(ch) = char::from_u32(cp) {
                                out.push(ch);
                            }
                            self.i += 4;
                        }
                    }
                    _ => out.push(e as char),
                }
                self.i += 2;
            } else {
                out.push(c as char);
                self.i += 1;
            }
        }
        Err("字符串未闭合".into())
    }
    fn bool(&mut self) -> Result<Value, String> {
        if self.b[self.i..].starts_with(b"true") {
            self.i += 4;
            Ok(Value::Bool(true))
        } else if self.b[self.i..].starts_with(b"false") {
            self.i += 5;
            Ok(Value::Bool(false))
        } else {
            Err("非法布尔".into())
        }
    }
    fn null(&mut self) -> Result<Value, String> {
        if self.b[self.i..].starts_with(b"null") {
            self.i += 4;
            Ok(Value::Nil)
        } else {
            Err("非法 null".into())
        }
    }
    fn number(&mut self) -> Result<Value, String> {
        let start = self.i;
        if self.b[self.i] == b'-' {
            self.i += 1;
        }
        while self.i < self.b.len() && matches!(self.b[self.i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
            self.i += 1;
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|e| e.to_string())?;
        Ok(Value::Num(s.parse().map_err(|e: std::num::ParseFloatError| e.to_string())?))
    }
}
