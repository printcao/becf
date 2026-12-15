//! becf-json：引擎自带的 JSON 解析 / 序列化，零第三方依赖。
//!
//! 用途仅限**文本配置与清单**：场景描述、DLL 模块清单、存档、编辑器设置。
//! `.bf` 是二进制资产容器，两者不混用（见 `docs/port/00-资产与产物架构.md`）。
//!
//! 覆盖：对象 / 数组 / 字符串（含全部转义与 \uXXXX）/ 数字（整数、小数、指数）/
//! true / false / null / 嵌套；错误带行号与列号。

use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct JsonError {
    pub msg: String,
    pub line: usize,
    pub col: usize,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON 错误 第{}行 第{}列：{}", self.line, self.col, self.msg)
    }
}

impl std::error::Error for JsonError {}

pub type Result<T> = std::result::Result<T, JsonError>;

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn at(&self, idx: usize) -> Option<&Json> {
        match self {
            Json::Arr(v) => v.get(idx),
            _ => None,
        }
    }

    pub fn set(&mut self, key: &str, val: Json) -> bool {
        if let Json::Obj(kv) = self {
            if let Some(slot) = kv.iter_mut().find(|(k, _)| k == key) {
                slot.1 = val;
                return true;
            }
            kv.push((key.to_string(), val));
            return true;
        }
        false
    }

    pub fn push(&mut self, val: Json) -> bool {
        if let Json::Arr(v) = self {
            v.push(val);
            return true;
        }
        false
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_arr(&self) -> Option<&[Json]> {
        match self {
            Json::Arr(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_obj(&self) -> Option<&[(String, Json)]> {
        match self {
            Json::Obj(kv) => Some(kv),
            _ => None,
        }
    }

    /// 紧凑序列化
    pub fn dump(&self) -> String {
        let mut out = String::new();
        self.write_compact(&mut out);
        out
    }

    /// 两空格缩进序列化（人读清单用）
    pub fn dump_pretty(&self) -> String {
        let mut out = String::new();
        self.write_pretty(&mut out, 0);
        out.push('\n');
        out
    }

    fn write_compact(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => out.push_str(&fmt_num(*n)),
            Json::Str(s) => write_escaped(out, s),
            Json::Arr(v) => {
                out.push('[');
                for (i, e) in v.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    e.write_compact(out);
                }
                out.push(']');
            }
            Json::Obj(kv) => {
                out.push('{');
                for (i, (k, e)) in kv.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_escaped(out, k);
                    out.push(':');
                    e.write_compact(out);
                }
                out.push('}');
            }
        }
    }

    fn write_pretty(&self, out: &mut String, depth: usize) {
        let pad = |d: usize| "  ".repeat(d);
        match self {
            Json::Arr(v) if !v.is_empty() => {
                out.push_str("[\n");
                for (i, e) in v.iter().enumerate() {
                    out.push_str(&pad(depth + 1));
                    e.write_pretty(out, depth + 1);
                    if i + 1 < v.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push_str(&pad(depth));
                out.push(']');
            }
            Json::Obj(kv) if !kv.is_empty() => {
                out.push_str("{\n");
                for (i, (k, e)) in kv.iter().enumerate() {
                    out.push_str(&pad(depth + 1));
                    write_escaped(out, k);
                    out.push_str(": ");
                    e.write_pretty(out, depth + 1);
                    if i + 1 < kv.len() {
                        out.push(',');
                    }
                    out.push('\n');
                }
                out.push_str(&pad(depth));
                out.push('}');
            }
            other => other.write_compact(out),
        }
    }
}

fn fmt_num(n: f64) -> String {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        let s = format!("{n}");
        if s.contains('e') || s.contains("inf") || s.contains("NaN") {
            format!("{n}")
        } else {
            s
        }
    }
}

fn write_escaped(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// 解析入口
pub fn parse(src: &str) -> Result<Json> {
    let mut p = Parser { b: src.as_bytes(), i: 0, line: 1, col: 1 };
    p.skip_ws();
    let v = p.value()?;
    p.skip_ws();
    if p.i != p.b.len() {
        return Err(p.err("结尾有多余内容"));
    }
    Ok(v)
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    line: usize,
    col: usize,
}

impl<'a> Parser<'a> {
    fn err(&self, msg: &str) -> JsonError {
        JsonError { msg: msg.to_string(), line: self.line, col: self.col }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.i += 1;
        if c == b'\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(c)
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            match c {
                b' ' | b'\t' | b'\r' | b'\n' => {
                    self.bump();
                }
                _ => break,
            }
        }
    }

    fn expect(&mut self, c: u8) -> Result<()> {
        match self.peek() {
            Some(x) if x == c => {
                self.bump();
                Ok(())
            }
            _ => Err(self.err(&format!("期望 '{}'", c as char))),
        }
    }

    fn value(&mut self) -> Result<Json> {
        match self.peek() {
            None => Err(self.err("意外的文件结尾")),
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Json::Str(self.string()?)),
            Some(b't') => {
                self.literal("true")?;
                Ok(Json::Bool(true))
            }
            Some(b'f') => {
                self.literal("false")?;
                Ok(Json::Bool(false))
            }
            Some(b'n') => {
                self.literal("null")?;
                Ok(Json::Null)
            }
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            Some(c) => Err(self.err(&format!("非法字符 '{}'", c as char))),
        }
    }

    fn literal(&mut self, word: &str) -> Result<()> {
        for expected in word.as_bytes() {
            match self.peek() {
                Some(c) if c == *expected => {
                    self.bump();
                }
                _ => return Err(self.err(&format!("非法字面量，期望 {word}"))),
            }
        }
        Ok(())
    }

    fn object(&mut self) -> Result<Json> {
        self.expect(b'{')?;
        let mut kv = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.bump();
            return Ok(Json::Obj(kv));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("对象的键必须是字符串"));
            }
            let key = self.string()?;
            self.skip_ws();
            self.expect(b':')?;
            self.skip_ws();
            let val = self.value()?;
            kv.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.bump();
                }
                Some(b'}') => {
                    self.bump();
                    break;
                }
                _ => return Err(self.err("对象中期望 ',' 或 '}'")),
            }
        }
        Ok(Json::Obj(kv))
    }

    fn array(&mut self) -> Result<Json> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.bump();
            return Ok(Json::Arr(items));
        }
        loop {
            self.skip_ws();
            items.push(self.value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.bump();
                }
                Some(b']') => {
                    self.bump();
                    break;
                }
                _ => return Err(self.err("数组中期望 ',' 或 ']'")),
            }
        }
        Ok(Json::Arr(items))
    }

    fn string(&mut self) -> Result<String> {
        self.expect(b'"')?;
        let mut s = String::new();
        loop {
            let c = match self.bump() {
                Some(c) => c,
                None => return Err(self.err("字符串未闭合")),
            };
            match c {
                b'"' => return Ok(s),
                b'\\' => {
                    let e = self.bump().ok_or_else(|| self.err("转义未完成"))?;
                    match e {
                        b'"' => s.push('"'),
                        b'\\' => s.push('\\'),
                        b'/' => s.push('/'),
                        b'b' => s.push('\u{08}'),
                        b'f' => s.push('\u{0c}'),
                        b'n' => s.push('\n'),
                        b'r' => s.push('\r'),
                        b't' => s.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            // 代理对
                            if (0xD800..0xDC00).contains(&hi) {
                                if self.peek() == Some(b'\\') {
                                    self.bump();
                                    if self.bump() != Some(b'u') {
                                        return Err(self.err("\\u 转义格式错误"));
                                    }
                                    let lo = self.hex4()?;
                                    if (0xDC00..0xE000).contains(&lo) {
                                        let cp = 0x10000 + ((hi as u32 - 0xD800) * 0x400) + (lo as u32 - 0xDC00);
                                        s.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                    } else {
                                        return Err(self.err("代理对低字节非法"));
                                    }
                                } else {
                                    return Err(self.err("代理对缺少低位"));
                                }
                            } else {
                                s.push(char::from_u32(hi as u32).unwrap_or('\u{FFFD}'));
                            }
                        }
                        _ => return Err(self.err("非法转义字符")),
                    }
                }
                c if c < 0x20 => return Err(self.err("字符串中出现未转义控制字符")),
                c => {
                    // UTF-8 回填：把当前字节及后续字节整体解码
                    let start = self.i - 1;
                    let len = utf8_len(c);
                    for _ in 1..len {
                        self.bump();
                    }
                    let raw = &self.b[start..(start + len).min(self.b.len())];
                    match std::str::from_utf8(raw) {
                        Ok(t) => s.push_str(t),
                        Err(_) => return Err(self.err("非法 UTF-8 序列")),
                    }
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u16> {
        let mut v: u16 = 0;
        for _ in 0..4 {
            let c = self.bump().ok_or_else(|| self.err("\\u 转义不完整"))?;
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return Err(self.err("\\u 转义出现非十六进制字符")),
            };
            v = v.wrapping_mul(16).wrapping_add(d as u16);
        }
        Ok(v)
    }

    fn number(&mut self) -> Result<Json> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.bump();
        }
        let int_start = self.i;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                self.bump();
            } else {
                break;
            }
        }
        if self.i == int_start {
            return Err(self.err("数字缺少整数部分"));
        }
        if self.peek() == Some(b'.') {
            self.bump();
            let mut frac = 0;
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    self.bump();
                    frac += 1;
                } else {
                    break;
                }
            }
            if frac == 0 {
                return Err(self.err("小数点后缺少数字"));
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.bump();
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.bump();
            }
            let mut exp = 0;
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    self.bump();
                    exp += 1;
                } else {
                    break;
                }
            }
            if exp == 0 {
                return Err(self.err("指数部分缺少数字"));
            }
        }
        let text = std::str::from_utf8(&self.b[start..self.i]).unwrap_or("");
        text.parse::<f64>()
            .map(Json::Num)
            .map_err(|_| JsonError { msg: format!("无法解析数字 {text}"), line: self.line, col: self.col })
    }
}

fn utf8_len(b: u8) -> usize {
    match b {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

/// 文档表：给脚本 / 宿主函数用的句柄注册表（句柄 1 起，0 表示无效）。
#[derive(Default)]
pub struct DocTable {
    docs: Vec<Json>,
}

impl DocTable {
    pub fn new() -> Self {
        DocTable { docs: Vec::new() }
    }

    pub fn insert(&mut self, doc: Json) -> u64 {
        self.docs.push(doc);
        self.docs.len() as u64
    }

    pub fn get(&self, h: u64) -> Option<&Json> {
        h.checked_sub(1).and_then(|i| self.docs.get(i as usize))
    }

    pub fn get_mut(&mut self, h: u64) -> Option<&mut Json> {
        h.checked_sub(1).and_then(|i| self.docs.get_mut(i as usize))
    }

    pub fn remove(&mut self, h: u64) -> bool {
        if let Some(i) = h.checked_sub(1).map(|i| i as usize) {
            if i < self.docs.len() {
                self.docs.remove(i);
                return true;
            }
        }
        false
    }

    pub fn load(&mut self, src: &str) -> Result<u64> {
        let doc = parse(src)?;
        Ok(self.insert(doc))
    }

    pub fn load_file(&mut self, path: &str) -> std::result::Result<u64, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
        self.load(&text).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_object_and_get() {
        let v = parse(r#"{"name":"engine","stage":1,"ok":true,"tags":["a","b"]}"#).unwrap();
        assert_eq!(v.get("name").and_then(|x| x.as_str()), Some("engine"));
        assert_eq!(v.get("stage").and_then(|x| x.as_f64()), Some(1.0));
        assert_eq!(v.get("ok").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(v.get("tags").and_then(|x| x.as_arr()).map(|a| a.len()), Some(2));
    }

    #[test]
    fn parse_nested_and_numbers() {
        let v = parse("[1, -2.5, 3e2, {\"k\":null}]").unwrap();
        let a = v.as_arr().unwrap();
        assert_eq!(a[2].as_f64(), Some(300.0));
        assert!(matches!(a[3].get("k"), Some(Json::Null)));
    }

    #[test]
    fn parse_escapes() {
        let v = parse(r#""a\nb\t\"c\" \u4e2d\u6587""#).unwrap();
        assert_eq!(v.as_str(), Some("a\nb\t\"c\" 中文"));
    }

    #[test]
    fn error_has_line_col() {
        let e = parse("{\n  \"a\": 1,\n  \"b\" 2\n}").unwrap_err();
        assert_eq!(e.line, 3);
        assert!(e.col > 1);
        assert!(e.to_string().contains("第3行"));
    }

    #[test]
    fn dump_roundtrip() {
        let src = r#"{"modules":[{"name":"mainstream","order":1}],"enc":false,"n":null}"#;
        let v = parse(src).unwrap();
        let out = v.dump();
        assert_eq!(parse(&out).unwrap(), v);
        assert!(v.dump_pretty().contains("\n  \"modules\""));
    }

    #[test]
    fn set_and_push() {
        let mut v = parse(r#"{"a":1}"#).unwrap();
        assert!(v.set("a", Json::Num(2.0)));
        assert!(v.set("b", Json::Str("x".into())));
        assert_eq!(v.get("b").and_then(|x| x.as_str()), Some("x"));
        let mut arr = parse("[]").unwrap();
        assert!(arr.push(Json::Bool(true)));
        assert_eq!(arr.as_arr().map(|a| a.len()), Some(1));
    }

    #[test]
    fn doc_table_handles() {
        let mut t = DocTable::new();
        let h = t.load(r#"{"k":1}"#).unwrap();
        assert!(h > 0);
        assert_eq!(t.get(h).and_then(|d| d.get("k")).and_then(|x| x.as_f64()), Some(1.0));
        assert!(t.remove(h));
        assert!(t.get(h).is_none());
    }
}
