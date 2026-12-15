//! 标准宿主实现：把引擎无关的通用能力（JSON 文档表）暴露给 BECF 脚本。
//!
//! 引擎侧（D 线 / mainstream）可以直接 `StdHost::new()`，也可以用
//! [`StdHost::with_fallback`] 组合自己的游戏宿主（如自定义 `add_score`、
//! Secondaryflow 的私有语句）：未命中 `json_*` 的调用会转发给 fallback。
//!
//! ## 脚本侧 JSON 函数
//!
//! | 函数 | 说明 |
//! |---|---|
//! | `json_load(text_or_path) -> handle` | 文本以 `{`/`[` 开头时按 JSON 解析；否则按文件路径读取（配置引导用）。失败返回 `0`，错误见 [`StdHost::last_error`] |
//! | `json_free(h) -> 1/0` | 释放句柄 |
//! | `json_get(h, "a.b[0].c") -> 值` | 点路径 + 下标取值；路径不存在返回 `nil` |
//! | `json_set(h, "a.b", v) -> 1/0` | 按路径写值，中间对象/数组自动创建；路径类型冲突返回 `0` |
//! | `json_dump(h) -> 文本` | 紧凑序列化；坏句柄返回空串 |
//!
//! 注意：JSON 只用于**文本配置与清单**（场景清单、`.becfcfg`、存档）。
//! `.bf` 是二进制资产容器，配置不进 `.bf`（见 `docs/port/00-资产与产物架构.md`）。
//! 配置三层优先级（引擎默认 < 项目 `.becfcfg` < 用户 `.usercfg`）由 D 线实现，
//! 脚本侧只通过 `json_*` 读取已加载的文档。

use std::cell::RefCell;
use std::rc::Rc;

use becf_json::{DocTable, Json};

use crate::vm::{Host, Value};

/// 标准宿主：JSON 文档表 + 可选的自定义 fallback 宿主。
pub struct StdHost {
    docs: DocTable,
    last_error: Option<String>,
    fallback: Option<Box<dyn Host>>,
}

impl Default for StdHost {
    fn default() -> Self {
        Self::new()
    }
}

impl StdHost {
    pub fn new() -> Self {
        StdHost {
            docs: DocTable::new(),
            last_error: None,
            fallback: None,
        }
    }

    /// 组合一个自定义宿主：`json_*` 由本类型处理，其余调用（含私有语句）转发。
    pub fn with_fallback(fallback: Box<dyn Host>) -> Self {
        StdHost {
            docs: DocTable::new(),
            last_error: None,
            fallback: Some(fallback),
        }
    }

    /// 最近一次 JSON 操作的错误（含行列号）；成功后清空。
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// 直接拿到文档表（引擎侧 Rust 代码也可读写）。
    pub fn docs(&mut self) -> &mut DocTable {
        &mut self.docs
    }

    fn set_err(&mut self, msg: String) {
        self.last_error = Some(msg);
    }

    fn clear_err(&mut self) {
        self.last_error = None;
    }
}

impl Host for StdHost {
    fn known_names(&self) -> &[&str] {
        &[
            "json_load",
            "json_free",
            "json_get",
            "json_set",
            "json_dump",
        ]
    }

    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        match name {
            "json_load" => self.json_load(args),
            "json_free" => self.json_free(args),
            "json_get" => self.json_get(args),
            "json_set" => self.json_set(args),
            "json_dump" => self.json_dump(args),
            _ => match self.fallback.as_deref_mut() {
                Some(h) => h.call(name, args),
                None => Value::Nil,
            },
        }
    }

    fn statement(&mut self, name: &str, args: &[Value]) -> Value {
        // json_* 是表达式函数；语句形态同样允许（忽略返回值）。
        match name {
            "json_load" | "json_free" | "json_get" | "json_set" | "json_dump" => {
                self.call(name, args)
            }
            _ => match self.fallback.as_deref_mut() {
                Some(h) => h.statement(name, args),
                None => Value::Nil,
            },
        }
    }
}

impl StdHost {
    fn json_load(&mut self, args: &[Value]) -> Value {
        let text = args.first().map(Value::as_str).unwrap_or_default();
        let trimmed = text.trim_start();
        let looks_like_json = trimmed.starts_with('{') || trimmed.starts_with('[');

        if looks_like_json {
            match becf_json::parse(&text) {
                Ok(doc) => {
                    self.clear_err();
                    Value::Num(self.docs.insert(doc) as f64)
                }
                Err(e) => {
                    self.set_err(format!("{e}"));
                    Value::Num(0.0)
                }
            }
        } else {
            // 非 JSON 文本：按文件路径读取（配置引导 / 工具链）。
            match self.docs.load_file(&text) {
                Ok(h) => {
                    self.clear_err();
                    Value::Num(h as f64)
                }
                Err(fe) => {
                    self.set_err(format!("JSON 解析失败且文件读取失败: {fe}"));
                    Value::Num(0.0)
                }
            }
        }
    }

    fn json_free(&mut self, args: &[Value]) -> Value {
        let h = args.first().map(|v| v.num()).unwrap_or(0.0) as u64;
        let ok = self.docs.remove(h);
        if ok {
            self.clear_err();
        } else {
            self.set_err(format!("json_free: 无效句柄 {h}"));
        }
        Value::Num(if ok { 1.0 } else { 0.0 })
    }

    fn json_get(&mut self, args: &[Value]) -> Value {
        let h = args.first().map(|v| v.num()).unwrap_or(0.0) as u64;
        let path = args.get(1).map(Value::as_str).unwrap_or_default();
        self.clear_err();
        let Some(doc) = self.docs.get(h) else {
            self.set_err(format!("json_get: 无效句柄 {h}"));
            return Value::Nil;
        };
        match navigate(doc, &path) {
            Some(j) => json_to_value(j),
            None => Value::Nil,
        }
    }

    fn json_set(&mut self, args: &[Value]) -> Value {
        let h = args.first().map(|v| v.num()).unwrap_or(0.0) as u64;
        let path = args.get(1).map(Value::as_str).unwrap_or_default();
        let val = args.get(2).cloned().unwrap_or(Value::Nil);
        let Some(doc) = self.docs.get_mut(h) else {
            self.set_err(format!("json_set: 无效句柄 {h}"));
            return Value::Num(0.0);
        };
        let segs = tokenize_path(&path);
        let ok = set_path(doc, &segs, value_to_json(&val));
        if ok {
            self.clear_err();
        } else {
            self.set_err(format!(
                "json_set: 路径 {path:?} 类型冲突（中间节点不是对象/数组，或下标越界）"
            ));
        }
        Value::Num(if ok { 1.0 } else { 0.0 })
    }

    fn json_dump(&mut self, args: &[Value]) -> Value {
        let h = args.first().map(|v| v.num()).unwrap_or(0.0) as u64;
        self.clear_err();
        let Some(doc) = self.docs.get(h) else {
            self.set_err(format!("json_dump: 无效句柄 {h}"));
            return Value::Str(String::new());
        };
        Value::Str(doc.dump())
    }
}

// ───────────────────────── 路径导航 ─────────────────────────

#[derive(Debug, PartialEq)]
enum Seg {
    Key(String),
    Idx(usize),
}

/// 解析 `a.b[0].c` / `a[0][1]` / `$`（根）。
fn tokenize_path(path: &str) -> Vec<Seg> {
    let mut out = Vec::new();
    let bytes = path.as_bytes();
    let mut i = 0;
    // 跳过开头的 '$' 与 '.'
    if bytes.first() == Some(&b'$') {
        i += 1;
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
    }
    while i < bytes.len() {
        // 键：读到 '.' 或 '['
        let start = i;
        while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
            i += 1;
        }
        if i > start {
            out.push(Seg::Key(path[start..i].to_string()));
        }
        // 连续的 [n]
        while i < bytes.len() && bytes[i] == b'[' {
            i += 1;
            let s = i;
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b']' {
                let num = path[s..i].parse::<usize>().unwrap_or(0);
                out.push(Seg::Idx(num));
                i += 1; // 跳过 ']'
            }
        }
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
        }
    }
    out
}

fn navigate<'a>(root: &'a Json, path: &str) -> Option<&'a Json> {
    let mut cur = root;
    for seg in tokenize_path(path) {
        cur = match seg {
            Seg::Key(k) => cur.get(&k)?,
            Seg::Idx(n) => cur.at(n)?,
        };
    }
    Some(cur)
}

/// 按路径写值；中间缺失的对象/数组按"下一段类型"自动创建。
fn set_path(doc: &mut Json, segs: &[Seg], val: Json) -> bool {
    if segs.is_empty() {
        *doc = val;
        return true;
    }
    let mut cur = doc;
    for (i, seg) in segs.iter().enumerate() {
        let last = i + 1 == segs.len();
        match seg {
            Seg::Key(k) => {
                if last {
                    if matches!(cur, Json::Obj(_)) {
                        cur.set(k, val);
                        return true;
                    }
                    return false;
                }
                let child_is_array = matches!(segs[i + 1], Seg::Idx(_));
                if let Json::Obj(kv) = cur {
                    if !kv.iter().any(|(kk, _)| kk == k) {
                        kv.push((
                            k.clone(),
                            if child_is_array {
                                Json::Arr(Vec::new())
                            } else {
                                Json::Obj(Vec::new())
                            },
                        ));
                    }
                    cur = &mut kv
                        .iter_mut()
                        .find(|(kk, _)| kk == k)
                        .expect("刚插入的键必然存在")
                        .1;
                } else {
                    return false;
                }
            }
            Seg::Idx(n) => {
                if last {
                    if let Json::Arr(a) = cur {
                        if *n <= a.len() {
                            if *n == a.len() {
                                a.push(val);
                            } else {
                                a[*n] = val;
                            }
                            return true;
                        }
                    }
                    return false;
                }
                let child_is_array = matches!(segs[i + 1], Seg::Idx(_));
                if let Json::Arr(a) = cur {
                    while a.len() <= *n {
                        a.push(Json::Null);
                    }
                    let child = &mut a[*n];
                    let want = if child_is_array {
                        Json::Arr(Vec::new())
                    } else {
                        Json::Obj(Vec::new())
                    };
                    if !matches!(child, Json::Obj(_) | Json::Arr(_)) {
                        *child = want;
                    }
                    cur = child;
                } else {
                    return false;
                }
            }
        }
    }
    false
}

// ───────────────────────── Value ↔ Json ─────────────────────────

fn value_to_json(v: &Value) -> Json {
    match v {
        Value::Nil => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Num(n) => Json::Num(*n),
        Value::Str(s) => Json::Str(s.clone()),
        Value::Arr(a) => Json::Arr(
            a.borrow()
                .iter()
                .map(value_to_json)
                .collect::<Vec<_>>(),
        ),
        Value::Map(m) => Json::Obj(
            m.borrow()
                .iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect::<Vec<_>>(),
        ),
        // 函数值不能进 JSON。
        Value::Func(_) | Value::HostFn(_) | Value::Builtin(_) => Json::Null,
    }
}

fn json_to_value(j: &Json) -> Value {
    match j {
        Json::Null => Value::Nil,
        Json::Bool(b) => Value::Bool(*b),
        Json::Num(n) => Value::Num(*n),
        Json::Str(s) => Value::Str(s.clone()),
        Json::Arr(a) => Value::Arr(Rc::new(RefCell::new(
            a.iter().map(json_to_value).collect(),
        ))),
        Json::Obj(o) => Value::Map(Rc::new(RefCell::new(
            o.iter()
                .map(|(k, v)| (k.clone(), json_to_value(v)))
                .collect(),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_scene_list_and_get_nested() {
        let mut h = StdHost::new();
        let src = r#"{"scenes":[{"name":"room","id":1},{"name":"forest","id":2}]}"#;
        let handle = match h.call("json_load", &[Value::Str(src.into())]) {
            Value::Num(n) => n as u64,
            other => panic!("期望句柄，得到 {:?}", other),
        };
        assert!(handle > 0);

        let name = h.call(
            "json_get",
            &[
                Value::Num(handle as f64),
                Value::Str("scenes[1].name".into()),
            ],
        );
        assert_eq!(name.as_str(), "forest");

        let id = h.call(
            "json_get",
            &[
                Value::Num(handle as f64),
                Value::Str("scenes[0].id".into()),
            ],
        );
        assert_eq!(id.num(), 1.0);
    }

    #[test]
    fn set_value_then_dump() {
        let mut h = StdHost::new();
        let handle = h
            .call(
                "json_load",
                &[Value::Str(r#"{"player":{"hp":10}}"#.into())],
            )
            .num() as u64;

        let ok = h.call(
            "json_set",
            &[
                Value::Num(handle as f64),
                Value::Str("player.hp".into()),
                Value::Num(7.0),
            ],
        );
        assert_eq!(ok.num(), 1.0);

        // 中间缺失对象自动创建
        let ok2 = h.call(
            "json_set",
            &[
                Value::Num(handle as f64),
                Value::Str("quests.main.done".into()),
                Value::Bool(true),
            ],
        );
        assert_eq!(ok2.num(), 1.0);

        let dump = h
            .call("json_dump", &[Value::Num(handle as f64)])
            .as_str();
        let reparsed = becf_json::parse(&dump).unwrap();
        assert_eq!(
            reparsed
                .get("player")
                .and_then(|p| p.get("hp"))
                .and_then(|v| v.as_f64()),
            Some(7.0)
        );
        assert_eq!(
            reparsed
                .get("quests")
                .and_then(|q| q.get("main"))
                .and_then(|m| m.get("done"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn bad_json_reports_line_col() {
        let mut h = StdHost::new();
        let r = h.call(
            "json_load",
            &[Value::Str("{\n  \"a\": 1,\n  \"b\" 2\n}".into())],
        );
        assert_eq!(r.num(), 0.0);
        let err = h.last_error().expect("应有错误");
        assert!(err.contains("第3行"), "错误应带行号: {err}");
        assert!(err.contains("列"), "错误应带列号: {err}");
    }

    #[test]
    fn invalid_handle_and_free() {
        let mut h = StdHost::new();
        assert_eq!(h.call("json_get", &[Value::Num(99.0), Value::Str("a".into())]).num(), 0.0);
        assert_eq!(h.call("json_free", &[Value::Num(99.0)]).num(), 0.0);

        let handle = h
            .call("json_load", &[Value::Str(r#"{"x":1}"#.into())])
            .num() as u64;
        assert_eq!(h.call("json_free", &[Value::Num(handle as f64)]).num(), 1.0);
        assert_eq!(h.call("json_dump", &[Value::Num(handle as f64)]).as_str(), "");
    }

    #[test]
    fn fallback_host_receives_unknown_names() {
        struct Echo;
        impl Host for Echo {
            fn call(&mut self, name: &str, _args: &[Value]) -> Value {
                Value::Str(name.to_string())
            }
        }
        let mut h = StdHost::with_fallback(Box::new(Echo));
        assert_eq!(h.call("add_score", &[]).as_str(), "add_score");
        // json_* 不进 fallback
        assert_eq!(h.call("json_free", &[Value::Num(1.0)]).num(), 0.0);
    }

    #[test]
    fn path_tokenizer() {
        assert_eq!(
            tokenize_path("a.b[0].c"),
            vec![
                Seg::Key("a".into()),
                Seg::Key("b".into()),
                Seg::Idx(0),
                Seg::Key("c".into()),
            ]
        );
        assert_eq!(tokenize_path("$"), vec![]);
    }
}
