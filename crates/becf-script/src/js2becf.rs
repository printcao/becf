//! JS→BECF 编译期转译器（离线工具链，运行期不嵌入任何 JS 引擎）。
//!
//! 设计口径（见 docs/port/js2becf/JS转译与副流库-交付说明.md）：
//! * 只支持纯逻辑子集：ESM import/export、const/let/var、函数/箭头、
//!   if/while/for(C)/for..of、三元/逻辑/位运算/指数、数组/对象字面量、
//!   解构、展开、模板串、默认参数、Map/Set/Object/JSON/Math/console 垫片。
//! * generator/yield、Proxy、Symbol、eval、async/await、class 等无法忠实
//!   降级的构造，一律编译期硬报错，错误带 `file:line:col`。
//! * 无法在 BECF 语义内等价表达的高阶回调/闭包，按"显式 GAP 跳过"处理：
//!   跳过的函数/顶层声明会在结果 `gaps` 里逐条列出（含原因与位置），
//!   绝不在生成代码里静默改语义。
//!
//! 产出为 BECF 源码文本（可直接喂给 `compile_named` / `compile_library_source`），
//! 也可由 `becfbc --from-js` 直接编译成字节码。

use std::collections::HashMap;

pub use crate::js2becf_emit::{emit_module, EmitOptions};
pub use crate::js2becf_shim::{value_to_json, JsShimHost};

#[derive(Clone, Debug)]
pub struct JsError {
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub msg: String,
}

impl JsError {
    pub fn new(file: impl Into<String>, line: u32, col: u32, msg: impl Into<String>) -> Self {
        Self { file: file.into(), line, col, msg: msg.into() }
    }
}

impl std::fmt::Display for JsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}: {}", self.file, self.line, self.col, self.msg)
    }
}

impl std::error::Error for JsError {}

#[derive(Clone, Debug, Default)]
pub struct TranspileOptions {
    /// 源文件名（错误定位与 BECF source_name）。
    pub file: String,
    /// 模块名（dr.terrain 等）；用于导出/命名空间。
    pub module_name: String,
    /// 相对 import 路径 → dr 命名空间库名（如 ./ground.js -> dr.terrain）。
    pub module_map: HashMap<String, String>,
    /// 跳过无法降级的函数/声明（记录 GAP），而不是整体失败。
    pub skip_unsupported: bool,
    /// 把所有相对依赖合并进同一 BECF 程序（bundle），消除跨库函数值限制。
    pub bundle: bool,
    /// 仅导出字面量数据声明（PAL/常量），跳过函数与顶层调用；用于数值对拍。
    pub data_only: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TranspileResult {
    pub becf: String,
    pub exports: Vec<String>,
    pub imports: Vec<String>,
    pub gaps: Vec<String>,
}

// ============================== 词法 ==============================

#[derive(Clone, Debug, PartialEq)]
pub enum JTok {
    Ident(String),
    Num(f64),
    Str(String),
    Template(Vec<TplPart>),
    Kw(&'static str),
    Punct(String),
    Eof,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TplPart {
    Lit(String),
    Expr(String), // 原始表达式子串（解析时再递归 tokenize）
}

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: JTok,
    pub line: u32,
    pub col: u32,
}

pub fn tokenize(src: &str, file: &str) -> Result<Vec<Token>, JsError> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut line = 1u32;
    let mut col = 1u32;
    let n = bytes.len();

    macro_rules! push {
        ($t:expr) => {{
            out.push(Token { tok: $t, line, col });
        }};
    }

    while i < n {
        let c = bytes[i] as char;
        if c == '\n' {
            line += 1;
            col = 1;
            i += 1;
            continue;
        }
        if c == ' ' || c == '\t' || c == '\r' {
            i += 1;
            col += 1;
            continue;
        }
        // 行注释
        if c == '/' && i + 1 < n && bytes[i + 1] == b'/' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
                col += 1;
            }
            continue;
        }
        // 块注释
        if c == '/' && i + 1 < n && bytes[i + 1] == b'*' {
            let sl = line;
            let sc = col;
            i += 2;
            col += 2;
            while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                i += 1;
            }
            if i + 1 >= n {
                return Err(JsError::new(file.clone(), sl, sc, "未闭合的块注释"));
            }
            i += 2;
            col += 2;
            continue;
        }
        let start_line = line;
        let start_col = col;

        // 字符串
        if c == '"' || c == '\'' {
            let quote = c;
            i += 1;
            col += 1;
            let mut s = String::new();
            while i < n && bytes[i] as char != quote {
                let ch = bytes[i] as char;
                if ch == '\\' && i + 1 < n {
                    let e = bytes[i + 1] as char;
                    match e {
                        'n' => s.push('\n'),
                        't' => s.push('\t'),
                        'r' => s.push('\r'),
                        '\\' => s.push('\\'),
                        '\'' => s.push('\''),
                        '"' => s.push('"'),
                        '0' => s.push('\0'),
                        'x' if i + 3 < n => {
                            let h = std::str::from_utf8(&bytes[i + 2..i + 4]).unwrap_or("00");
                            if let Ok(v) = u8::from_str_radix(h, 16) {
                                s.push(v as char);
                                i += 2;
                                col += 2;
                            } else {
                                s.push(e);
                            }
                        }
                        'u' if i + 5 < n && bytes[i + 2] == b'{' => {
                            if let Some(end) = bytes[i + 3..].iter().position(|&b| b == b'}') {
                                let hex = std::str::from_utf8(&bytes[i + 3..i + 3 + end]).unwrap_or("0");
                                if let Ok(cp) = u32::from_str_radix(hex, 16) {
                                    if let Some(ch) = char::from_u32(cp) {
                                        s.push(ch);
                                    }
                                    i += end + 3;
                                    col += (end + 3) as u32;
                                    continue;
                                }
                            }
                            s.push(e);
                        }
                        _ => s.push(e),
                    }
                    i += 2;
                    col += 2;
                } else if ch == '\n' {
                    return Err(JsError::new(file.clone(), line, col, "字符串跨行（需用模板串）"));
                } else {
                    s.push(ch);
                    i += 1;
                    col += 1;
                }
            }
            if i >= n {
                return Err(JsError::new(file.clone(), start_line, start_col, "未闭合字符串"));
            }
            i += 1;
            col += 1;
            push!(JTok::Str(s));
            continue;
        }

        // 模板字符串（含 ${...}，表达式保留原始子串，解析阶段再 tokenize）
        if c == '`' {
            i += 1;
            col += 1;
            let mut parts = Vec::new();
            let mut lit = String::new();
            while i < n && bytes[i] != b'`' {
                if bytes[i] == b'\\' && i + 1 < n {
                    let e = bytes[i + 1] as char;
                    match e {
                        'n' => lit.push('\n'),
                        't' => lit.push('\t'),
                        'r' => lit.push('\r'),
                        '`' => lit.push('`'),
                        '$' => lit.push('$'),
                        '\\' => lit.push('\\'),
                        _ => lit.push(e),
                    }
                    i += 2;
                    col += 2;
                    continue;
                }
                if bytes[i] == b'$' && i + 1 < n && bytes[i + 1] == b'{' {
                    if !lit.is_empty() {
                        parts.push(TplPart::Lit(std::mem::take(&mut lit)));
                    }
                    i += 2;
                    col += 2;
                    let mut depth = 1i32;
                    let start = i;
                    while i < n && depth > 0 {
                        if bytes[i] == b'{' {
                            depth += 1;
                        } else if bytes[i] == b'}' {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        if bytes[i] == b'\n' {
                            line += 1;
                            col = 1;
                        } else {
                            col += 1;
                        }
                        i += 1;
                    }
                    let expr = std::str::from_utf8(&bytes[start..i]).unwrap_or("").to_string();
                    parts.push(TplPart::Expr(expr));
                    if i < n {
                        i += 1;
                        col += 1;
                    }
                    continue;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                lit.push(bytes[i] as char);
                i += 1;
            }
            if i >= n {
                return Err(JsError::new(file.clone(), start_line, start_col, "未闭合模板串"));
            }
            i += 1;
            col += 1;
            if !lit.is_empty() {
                parts.push(TplPart::Lit(lit));
            }
            push!(JTok::Template(parts));
            continue;
        }

        // 数字
        if c.is_ascii_digit() || (c == '.' && i + 1 < n && bytes[i + 1].is_ascii_digit()) {
            let start = i;
            if c == '0' && i + 1 < n && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
                i += 2;
                while i < n && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
                    i += 1;
                }
                let raw: String = std::str::from_utf8(&bytes[start..i]).unwrap_or("0").chars().filter(|&ch| ch != '_').collect();
                let v = u64::from_str_radix(&raw[2..], 16).unwrap_or(0) as f64;
                col += (i - start) as u32;
                push!(JTok::Num(v));
                continue;
            }
            while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b'.' || bytes[i] == b'_' || bytes[i] == b'e' || bytes[i] == b'E' || (bytes[i] == b'+' || bytes[i] == b'-') && i > start && (bytes[i - 1] == b'e' || bytes[i - 1] == b'E')) {
                i += 1;
            }
            let raw: String = std::str::from_utf8(&bytes[start..i]).unwrap_or("0").chars().filter(|&ch| ch != '_').collect();
            let v = raw.parse::<f64>().unwrap_or(0.0);
            col += (i - start) as u32;
            push!(JTok::Num(v));
            continue;
        }

        // 标识符 / 关键字
        if c.is_alphabetic() || c == '_' || c == '$' {
            let start = i;
            while i < n && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$') {
                i += 1;
            }
            let word = std::str::from_utf8(&bytes[start..i]).unwrap_or("").to_string();
            col += (i - start) as u32;
            let is_kw = matches!(word.as_str(),
                "var" | "let" | "const" | "function" | "return" | "if" | "else" | "for" | "while"
                | "do" | "break" | "continue" | "switch" | "case" | "default" | "new" | "typeof"
                | "instanceof" | "in" | "of" | "delete" | "void" | "this" | "class" | "extends"
                | "super" | "import" | "export" | "from" | "as" | "async" | "await" | "yield"
                | "try" | "catch" | "finally" | "throw" | "true" | "false" | "null" | "undefined"
                | "static" | "get" | "set");
            if is_kw {
                let leaked: &'static str = Box::leak(word.into_boxed_str());
                push!(JTok::Kw(leaked));
            } else {
                push!(JTok::Ident(word));
            }
            continue;
        }

        // 多字符运算符
        let three: String = bytes[i..].iter().take(3).map(|&b| b as char).collect();
        let two: String = bytes[i..].iter().take(2).map(|&b| b as char).collect();
        let op3 = ["===", "!==", ">>>", "**=", "<<=", ">>=", "..."];
        let op2 = ["==", "!=", "<=", ">=", "&&", "||", "??", "?.", "++", "--", "+=", "-=", "*=", "/=", "%=", "**", "<<", ">>", "=>", ".."];
        if op3.contains(&three.as_str()) {
            i += 3;
            col += 3;
            push!(JTok::Punct(three));
            continue;
        }
        if op2.contains(&two.as_str()) {
            i += 2;
            col += 2;
            push!(JTok::Punct(two));
            continue;
        }
        // 单字符
        i += 1;
        col += 1;
        push!(JTok::Punct(c.to_string()));
    }
    out.push(Token { tok: JTok::Eof, line, col });
    Ok(out)
}

// ============================== AST ==============================

#[derive(Clone, Debug)]
pub enum Pat {
    Ident(String),
    Array(Vec<Option<Pat>>),
    Object(Vec<(String, Pat)>),
    Rest(Box<Pat>),
}

#[derive(Clone, Debug)]
pub enum Expr {
    Num(f64),
    Str(String),
    Bool(bool),
    Null,
    Undefined,
    Ident(String),
    This,
    Array(Vec<Expr>),
    /// (key, value, shorthand)
    Object(Vec<(String, Expr, bool)>),
    Unary(String, Box<Expr>),
    Binary(String, Box<Expr>, Box<Expr>),
    Logical(String, Box<Expr>, Box<Expr>),
    Assign(String, Box<Expr>, Box<Expr>),
    Update(String, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    New(Box<Expr>, Vec<Expr>),
    Member(Box<Expr>, Box<Expr>, bool), // computed
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    Arrow(Vec<Pat>, Option<Box<Expr>>, Vec<Stmt>),
    FunctionExpr(String, Vec<Pat>, Vec<Stmt>),
    Template(Vec<TplPart>),
    Spread(Box<Expr>),
    Sequence(Vec<Expr>),
    Yield(Option<Box<Expr>>),
    Await(Box<Expr>),
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Var(Vec<(Pat, Option<Expr>)>),
    Expr(Expr),
    Block(Vec<Stmt>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    While(Expr, Box<Stmt>),
    Do(Box<Stmt>, Expr),
    ForC(Option<Box<Stmt>>, Option<Expr>, Option<Expr>, Box<Stmt>),
    ForIn(Pat, Expr, Box<Stmt>, bool), // of=true 表示 for..of
    Return(Option<Expr>),
    Break,
    Continue,
    Throw(Expr),
    Try(Box<Stmt>, Option<(String, Box<Stmt>)>, Option<Box<Stmt>>),
    Switch(Expr, Vec<(Option<Expr>, Vec<Stmt>)>),
    Function(String, Vec<Pat>, Vec<Stmt>),
    Empty,
}

#[derive(Clone, Debug)]
pub enum Item {
    Import {
        spec: String,
        names: Vec<(String, Option<String>)>, // (本地名, 导入原名)；空=整库
        namespace: Option<String>,
        wildcard: bool,
        line: u32,
        col: u32,
    },
    Export {
        /// 导出的声明（函数/变量）；default 等其它形态暂记 GAP。
        kind: String,
        name: String,
        stmt: Option<Box<Stmt>>,
        expr: Option<Expr>,
        line: u32,
        col: u32,
    },
    Stmt(Stmt),
}

#[derive(Clone, Debug, Default)]
pub struct Module {
    pub items: Vec<Item>,
}

// ============================== 解析器 ==============================

pub struct Parser {
    toks: Vec<Token>,
    pos: usize,
    file: String,
    gaps: Vec<String>,
}

impl Parser {
    pub fn new(src: &str, file: &str) -> Result<Self, JsError> {
        let toks = tokenize(src, file)?;
        Ok(Self { toks, pos: 0, file: file.to_string(), gaps: Vec::new() })
    }

    fn cur(&self) -> &JTok {
        &self.toks[self.pos.min(self.toks.len() - 1)].tok
    }
    fn loc(&self) -> (u32, u32) {
        let t = &self.toks[self.pos.min(self.toks.len() - 1)];
        (t.line, t.col)
    }
    fn bump(&mut self) -> JTok {
        let t = self.toks[self.pos.min(self.toks.len() - 1)].tok.clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }
    fn eat_punct(&mut self, p: &str) -> bool {
        if matches!(self.cur(), JTok::Punct(x) if x == p) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn eat_kw(&mut self, k: &str) -> bool {
        if matches!(self.cur(), JTok::Kw(x) if *x == k) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn expect_kw(&mut self, k: &str) -> Result<(), JsError> {
        if self.eat_kw(k) {
            Ok(())
        } else {
            let (l, c) = self.loc();
            Err(JsError::new(&self.file, l, c, format!("期望关键字 {k}，实际 {:?}", self.cur())))
        }
    }
    fn at_case_or_close(&self) -> bool {
        match self.cur() {
            JTok::Kw(k) if *k == "case" || *k == "default" => true,
            JTok::Punct(p) if p == "}" => true,
            _ => false,
        }
    }
    fn expect_punct(&mut self, p: &str) -> Result<(), JsError> {
        if self.eat_punct(p) {
            Ok(())
        } else {
            let (l, c) = self.loc();
            Err(JsError::new(&self.file, l, c, format!("期望 '{p}'，实际 {:?}", self.cur())))
        }
    }
    fn expect_ident(&mut self) -> Result<String, JsError> {
        match self.bump() {
            JTok::Ident(s) => Ok(s),
            JTok::Kw(k) => Ok(k.to_string()),
            other => {
                let (l, c) = self.loc();
                Err(JsError::new(&self.file, l, c, format!("期望标识符，实际 {other:?}")))
            }
        }
    }

    pub fn parse_module(&mut self) -> Result<Module, JsError> {
        let mut items = Vec::new();
        while !matches!(self.cur(), JTok::Eof) {
            items.push(self.parse_item()?);
        }
        Ok(Module { items })
    }

    fn parse_item(&mut self) -> Result<Item, JsError> {
        let (l, c) = self.loc();
        match self.cur() {
            JTok::Kw("import") => self.parse_import(l, c),
            JTok::Kw("export") => self.parse_export(l, c),
            JTok::Kw("function") => {
                let (name, params, body) = self.parse_function()?;
                Ok(Item::Export { kind: "function".into(), name: name.clone(), stmt: Some(Box::new(Stmt::Function(name.clone(), params, body))), expr: None, line: l, col: c })
            }
            JTok::Kw("var") | JTok::Kw("let") | JTok::Kw("const") => {
                let s = self.parse_var_decl()?;
                Ok(Item::Stmt(s))
            }
            _ => {
                let s = self.parse_stmt()?;
                Ok(Item::Stmt(s))
            }
        }
    }

    fn parse_import(&mut self, l: u32, c: u32) -> Result<Item, JsError> {
        self.bump(); // import
        // import "x"
        if let JTok::Str(spec) = self.cur().clone() {
            self.bump();
            self.eat_punct(";");
            return Ok(Item::Import { spec, names: vec![], namespace: None, wildcard: false, line: l, col: c });
        }
        // import * as ns from "x"
        let mut namespace = None;
        let mut wildcard = false;
        let mut names: Vec<(String, Option<String>)> = Vec::new();
        if self.eat_punct("*") {
            wildcard = true;
            if self.eat_kw("as") {
                namespace = Some(self.expect_ident()?);
            }
        } else if self.eat_punct("{") {
            while !self.eat_punct("}") {
                let imported = self.expect_ident()?;
                let local = if self.eat_kw("as") { Some(self.expect_ident()?) } else { None };
                names.push((imported, local));
                if !self.eat_punct(",") {
                    self.expect_punct("}")?;
                    break;
                }
            }
        } else if matches!(self.cur(), JTok::Ident(_) | JTok::Kw(_)) {
            // default import
            let def = self.expect_ident()?;
            names.push(("default".into(), Some(def)));
            if self.eat_punct(",") {
                if self.eat_punct("*") {
                    wildcard = true;
                    if self.eat_kw("as") {
                        namespace = Some(self.expect_ident()?);
                    }
                } else if self.eat_punct("{") {
                    while !self.eat_punct("}") {
                        let imported = self.expect_ident()?;
                        let local = if self.eat_kw("as") { Some(self.expect_ident()?) } else { None };
                        names.push((imported, local));
                        if !self.eat_punct(",") {
                            self.expect_punct("}")?;
                            break;
                        }
                    }
                }
            }
        }
        self.eat_kw("from");
        let spec = match self.bump() {
            JTok::Str(s) => s,
            other => return Err(JsError::new(&self.file, l, c, format!("import 需要字符串模块说明，实际 {other:?}"))),
        };
        self.eat_punct(";");
        Ok(Item::Import { spec, names, namespace, wildcard, line: l, col: c })
    }

    fn parse_export(&mut self, l: u32, c: u32) -> Result<Item, JsError> {
        self.bump(); // export
        if self.eat_kw("default") {
            // export default <expr/function>
            if matches!(self.cur(), JTok::Kw("function")) {
                let (name, params, body) = self.parse_function()?;
                return Ok(Item::Export { kind: "default-function".into(), name: name.clone(), stmt: Some(Box::new(Stmt::Function(name.clone(), params, body))), expr: None, line: l, col: c });
            }
            let e = self.parse_expr()?;
            self.eat_punct(";");
            return Ok(Item::Export { kind: "default".into(), name: "__default".into(), stmt: None, expr: Some(e), line: l, col: c });
        }
        if self.eat_kw("function") {
            let name = self.expect_ident()?;
            let (params, body) = self.parse_function_body()?;
            return Ok(Item::Export { kind: "function".into(), name: name.clone(), stmt: Some(Box::new(Stmt::Function(name.clone(), params, body))), expr: None, line: l, col: c });
        }
        if self.eat_kw("const") || self.eat_kw("let") || self.eat_kw("var") {
            let s = self.parse_var_decl_after_kw()?;
            let names = match &s {
                Stmt::Var(decls) => decls.iter().filter_map(|(p, _)| match p {
                    Pat::Ident(n) => Some(n.clone()),
                    _ => None,
                }).collect::<Vec<_>>(),
                _ => vec![],
            };
            // 多声明时只把第一个作为导出符号（其余仍在语句里）；BECF 单导出 per decl。
            let name = names.first().cloned().unwrap_or_default();
            return Ok(Item::Export { kind: "let".into(), name, stmt: Some(Box::new(s)), expr: None, line: l, col: c });
        }
        if self.eat_punct("{") {
            // export { a, b as c }
            let mut names = Vec::new();
            while !self.eat_punct("}") {
                let imported = self.expect_ident()?;
                let local = if self.eat_kw("as") { Some(self.expect_ident()?) } else { None };
                names.push((imported, local));
                if !self.eat_punct(",") {
                    self.expect_punct("}")?;
                    break;
                }
            }
            self.eat_punct(";");
            return Ok(Item::Export { kind: "list".into(), name: names.iter().map(|(a, b)| b.clone().unwrap_or_else(|| a.clone())).collect::<Vec<_>>().join(","), stmt: None, expr: None, line: l, col: c });
        }
        if self.eat_kw("from") {
            // export { x } from "m" —— 转成 import 再导出（bundle 模式下由 emitter 处理）
            let spec = match self.bump() {
                JTok::Str(s) => s,
                other => return Err(JsError::new(&self.file, l, c, format!("export ... from 需要字符串，实际 {other:?}"))),
            };
            self.eat_punct(";");
            return Ok(Item::Export { kind: "reexport".into(), name: spec, stmt: None, expr: None, line: l, col: c });
        }
        Err(JsError::new(&self.file, l, c, "export 后只支持 function/const/let/var/{...}/default"))
    }

    fn parse_function(&mut self) -> Result<(String, Vec<Pat>, Vec<Stmt>), JsError> {
        self.expect_kw("function")?;
        let name = self.expect_ident()?;
        let (params, body) = self.parse_function_body()?;
        Ok((name, params, body))
    }

    fn parse_function_body(&mut self) -> Result<(Vec<Pat>, Vec<Stmt>), JsError> {
        self.expect_punct("(")?;
        let (params, defaults) = self.parse_params()?;
        self.expect_punct(")")?;
        self.expect_punct("{")?;
        let mut body = self.parse_block_inner()?;
        self.expect_punct("}")?;
        let mut init = Self::default_init_stmts(&params, &defaults);
        init.extend(body);
        Ok((params, init))
    }

    /// 解析形参列表，返回 (参数模式, 每个参数的默认值表达式)。
    /// 注意：本函数不消费结尾 ')'，由各调用方统一 expect_punct(")")。
    fn parse_params(&mut self) -> Result<(Vec<Pat>, Vec<Option<Expr>>), JsError> {
        let mut out = Vec::new();
        let mut defaults = Vec::new();
        if matches!(self.cur(), JTok::Punct(x) if x == ")") {
            return Ok((out, defaults));
        }
        loop {
            if self.eat_punct("...") {
                out.push(Pat::Rest(Box::new(self.parse_pat()?)));
            } else {
                out.push(self.parse_pat()?);
            }
            // 默认值：仅标识符形参可在函数体开头注入 nil 判定；
            // 解构形参的默认值暂不支持（记录为 None，调用方会按 GAP 处理）。
            let def = if self.eat_punct("=") {
                Some(self.parse_assignment()?)
            } else {
                None
            };
            defaults.push(def);
            if self.eat_punct(",") {
                continue;
            }
            // 结尾 ')' 留给调用方消费。
            break;
        }
        Ok((out, defaults))
    }

    /// 为带默认值的标识符形参生成函数体开头的 `if (x == nil) { x = <默认>; }`。
    /// JS 中仅当实参为 undefined（BECF 缺参/ nil）时应用默认值；null 不触发，
    /// 但 BECF 无法区分 null 与 undefined，此为已知语义差异（数值默认场景无影响）。
    fn default_init_stmts(params: &[Pat], defaults: &[Option<Expr>]) -> Vec<Stmt> {
        let mut out = Vec::new();
        for (p, d) in params.iter().zip(defaults.iter()) {
            if let (Pat::Ident(n), Some(def)) = (p, d) {
                let cond = Expr::Binary(
                    "==".into(),
                    Box::new(Expr::Ident(n.clone())),
                    Box::new(Expr::Null),
                );
                let assign = Stmt::Expr(Expr::Assign(
                    "=".into(),
                    Box::new(Expr::Ident(n.clone())),
                    Box::new(def.clone()),
                ));
                out.push(Stmt::If(cond, Box::new(assign), None));
            }
        }
        out
    }

    fn parse_pat(&mut self) -> Result<Pat, JsError> {
        if self.eat_punct("[") {
            let mut items = Vec::new();
            if !self.eat_punct("]") {
                loop {
                    if self.eat_punct(",") {
                        items.push(None);
                    } else {
                        items.push(Some(self.parse_pat()?));
                        if self.eat_punct(",") {
                            if self.eat_punct("]") {
                                break;
                            }
                            continue;
                        }
                        self.expect_punct("]")?;
                        break;
                    }
                }
            }
            return Ok(Pat::Array(items));
        }
        if self.eat_punct("{") {
            let mut items = Vec::new();
            if !self.eat_punct("}") {
                loop {
                    let key = self.expect_ident()?;
                    let pat = if self.eat_punct(":") { self.parse_pat()? } else { Pat::Ident(key.clone()) };
                    items.push((key, pat));
                    if self.eat_punct(",") {
                        if self.eat_punct("}") {
                            break;
                        }
                        continue;
                    }
                    self.expect_punct("}")?;
                    break;
                }
            }
            return Ok(Pat::Object(items));
        }
        let name = self.expect_ident()?;
        Ok(Pat::Ident(name))
    }

    fn parse_var_decl(&mut self) -> Result<Stmt, JsError> {
        self.bump(); // var/let/const
        self.parse_var_decl_after_kw()
    }

    fn parse_var_decl_after_kw(&mut self) -> Result<Stmt, JsError> {
        let mut decls = Vec::new();
        loop {
            let pat = self.parse_pat()?;
            let init = if self.eat_punct("=") { Some(self.parse_expr()?) } else { None };
            decls.push((pat, init));
            if !self.eat_punct(",") {
                break;
            }
        }
        self.eat_punct(";");
        Ok(Stmt::Var(decls))
    }

    fn parse_block_inner(&mut self) -> Result<Vec<Stmt>, JsError> {
        let mut body = Vec::new();
        while !matches!(self.cur(), JTok::Punct(x) if x == "}") && !matches!(self.cur(), JTok::Eof) {
            body.push(self.parse_stmt()?);
        }
        Ok(body)
    }

    fn parse_stmt(&mut self) -> Result<Stmt, JsError> {
        let (l, c) = self.loc();
        match self.cur() {
            JTok::Punct(x) if x == "{" => {
                self.bump();
                let b = self.parse_block_inner()?;
                self.expect_punct("}")?;
                Ok(Stmt::Block(b))
            }
            JTok::Kw("if") => {
                self.bump();
                self.expect_punct("(")?;
                let cond = self.parse_expr()?;
                self.expect_punct(")")?;
                let then = Box::new(self.parse_stmt()?);
                let els = if self.eat_kw("else") { Some(Box::new(self.parse_stmt()?)) } else { None };
                Ok(Stmt::If(cond, then, els))
            }
            JTok::Kw("while") => {
                self.bump();
                self.expect_punct("(")?;
                let cond = self.parse_expr()?;
                self.expect_punct(")")?;
                let body = Box::new(self.parse_stmt()?);
                Ok(Stmt::While(cond, body))
            }
            JTok::Kw("do") => {
                self.bump();
                let body = Box::new(self.parse_stmt()?);
                self.expect_kw("while")?;
                self.expect_punct("(")?;
                let cond = self.parse_expr()?;
                self.expect_punct(")")?;
                self.eat_punct(";");
                Ok(Stmt::Do(body, cond))
            }
            JTok::Kw("for") => self.parse_for(l, c),
            JTok::Kw("return") => {
                self.bump();
                let val = if matches!(self.cur(), JTok::Punct(x) if x == ";" || x == "}") {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                self.eat_punct(";");
                Ok(Stmt::Return(val))
            }
            JTok::Kw("break") => {
                self.bump();
                self.eat_punct(";");
                Ok(Stmt::Break)
            }
            JTok::Kw("continue") => {
                self.bump();
                self.eat_punct(";");
                Ok(Stmt::Continue)
            }
            JTok::Kw("throw") => {
                self.bump();
                let e = self.parse_expr()?;
                self.eat_punct(";");
                Ok(Stmt::Throw(e))
            }
            JTok::Kw("try") => {
                self.bump();
                self.expect_punct("{")?;
                let b = Box::new(Stmt::Block(self.parse_block_inner()?));
                self.expect_punct("}")?;
                let catch = if self.eat_kw("catch") {
                    let name = if self.eat_punct("(") {
                        let n = self.expect_ident()?;
                        self.expect_punct(")")?;
                        n
                    } else {
                        self.expect_ident()?
                    };
                    self.expect_punct("{")?;
                    let cb = self.parse_block_inner()?;
                    self.expect_punct("}")?;
                    Some((name, Box::new(Stmt::Block(cb))))
                } else {
                    None
                };
                let finally = if self.eat_kw("finally") {
                    self.expect_punct("{")?;
                    let fb = self.parse_block_inner()?;
                    self.expect_punct("}")?;
                    Some(Box::new(Stmt::Block(fb)))
                } else {
                    None
                };
                Ok(Stmt::Try(b, catch, finally))
            }
            JTok::Kw("switch") => {
                self.bump();
                self.expect_punct("(")?;
                let disc = self.parse_expr()?;
                self.expect_punct(")")?;
                self.expect_punct("{")?;
                let mut cases = Vec::new();
                while !self.eat_punct("}") {
                    let test = if self.eat_kw("case") {
                        Some(self.parse_expr()?)
                    } else if self.eat_kw("default") {
                        None
                    } else {
                        return Err(JsError::new(&self.file, l, c, "switch 内需要 case/default"));
                    };
                    self.expect_punct(":")?;
                    let mut body = Vec::new();
                    while !self.at_case_or_close() {
                        body.push(self.parse_stmt()?);
                    }
                    cases.push((test, body));
                }
                Ok(Stmt::Switch(disc, cases))
            }
            JTok::Kw("var") | JTok::Kw("let") | JTok::Kw("const") => self.parse_var_decl(),
            JTok::Kw("function") => {
                let (name, params, body) = self.parse_function()?;
                self.eat_punct(";");
                Ok(Stmt::Function(name, params, body))
            }
            JTok::Kw("class") => Err(JsError::new(&self.file, l, c, "class 暂不支持（请改为工厂函数/对象字面量）")),
            JTok::Kw("async") => Err(JsError::new(&self.file, l, c, "async/await 暂不支持（BECF 无协程）")),
            JTok::Kw("yield") => Err(JsError::new(&self.file, l, c, "generator/yield 必须编译期报错（BECF 无生成器）")),
            JTok::Kw("eval") => Err(JsError::new(&self.file, l, c, "eval 必须编译期报错（禁止动态求值）")),
            _ => {
                // 表达式语句允许逗号序列（如 `i++, k++`）。
                let e = self.parse_sequence()?;
                self.eat_punct(";");
                Ok(Stmt::Expr(e))
            }
        }
    }

    fn parse_for(&mut self, l: u32, c: u32) -> Result<Stmt, JsError> {
        self.bump(); // for
        self.expect_punct("(")?;
        // for..of / for..in：const/let/var 或裸标识符 + of/in
        let mut pat: Option<Pat> = None;
        let mut is_decl = false;
        if matches!(self.cur(), JTok::Kw("const") | JTok::Kw("let") | JTok::Kw("var")) {
            self.bump();
            is_decl = true;
            pat = Some(self.parse_pat()?);
        } else if matches!(self.cur(), JTok::Ident(_)) {
            // 可能是 for (x of ...) 或 C 风格表达式
            let save = self.pos;
            let first = self.parse_expr()?;
            if matches!(self.cur(), JTok::Kw("of") | JTok::Kw("in")) {
                // 回退：把 first 当 pat（仅简单标识符）
                if let Expr::Ident(n) = first {
                    pat = Some(Pat::Ident(n));
                } else {
                    return Err(JsError::new(&self.file, l, c, "for..of 变量必须是标识符/解构模式"));
                }
            } else {
                // C 风格：init 已解析为表达式，继续 ; cond ; step
                self.expect_punct(";")?;
                let (cond, step) = self.parse_cfor_tail()?;
                let body = Box::new(self.parse_stmt()?);
                let init = Some(Box::new(Stmt::Expr(first)));
                return Ok(Stmt::ForC(init, cond, step, body));
            }
            let _ = save;
        }
        if let Some(p) = pat {
            // for..of / for..in
            if matches!(self.cur(), JTok::Kw("of") | JTok::Kw("in")) {
                let is_of = self.eat_kw("of");
                let _ = self.eat_kw("in");
                let iter = self.parse_expr()?;
                self.expect_punct(")")?;
                let body = Box::new(self.parse_stmt()?);
                let _ = is_decl;
                return Ok(Stmt::ForIn(p, iter, body, is_of));
            }
            // C 风格：for (let i = init; cond; step)，pat 后是 = 或 ;。
            if matches!(self.cur(), JTok::Punct(p) if p == "=" || p == ";") {
                let mut decls: Vec<(Pat, Option<Expr>)> = Vec::new();
                let mut first = p;
                loop {
                    let init = if self.eat_punct("=") {
                        Some(self.parse_expr()?)
                    } else {
                        None
                    };
                    decls.push((first, init));
                    if self.eat_punct(",") {
                        first = self.parse_pat()?;
                        continue;
                    }
                    break;
                }
                self.expect_punct(";")?;
                let (cond, step) = self.parse_cfor_tail()?;
                let body = Box::new(self.parse_stmt()?);
                let _ = is_decl;
                return Ok(Stmt::ForC(
                    Some(Box::new(Stmt::Var(decls))),
                    cond,
                    step,
                    body,
                ));
            }
            return Err(JsError::new(
                &self.file,
                l,
                c,
                "for 后需要 of/in 或 C 风格分号",
            ));
        }
        // C 风格 init（var 声明）
        let init = if self.eat_punct(";") {
            None
        } else if matches!(self.cur(), JTok::Kw("var") | JTok::Kw("let") | JTok::Kw("const")) {
            Some(Box::new(self.parse_var_decl()?))
        } else {
            let e = self.parse_expr()?;
            self.expect_punct(";")?;
            Some(Box::new(Stmt::Expr(e)))
        };
        let (cond, step) = self.parse_cfor_tail()?;
        let body = Box::new(self.parse_stmt()?);
        Ok(Stmt::ForC(init, cond, step, body))
    }

    /// 解析 C 风格 for 的 `cond ; step )`。调用前 init 与其后的第一个 `;` 已消费。
    fn parse_cfor_tail(&mut self) -> Result<(Option<Expr>, Option<Expr>), JsError> {
        // cond：空条件时当前是第二个 `;`，吃掉它；否则解析后必须有 `;`。
        let cond = if self.eat_punct(";") {
            None
        } else {
            let c = self.parse_expr()?;
            self.expect_punct(";")?;
            Some(c)
        };
        // step：空步长时当前是 `)`，吃掉；否则解析逗号序列（i++, k++）后由 expect 消费 `)`。
        let step = if self.eat_punct(")") {
            None
        } else {
            let s = self.parse_sequence()?;
            self.expect_punct(")")?;
            Some(s)
        };
        Ok((cond, step))
    }

    // ---------- 表达式 ----------
    fn parse_expr(&mut self) -> Result<Expr, JsError> {
        self.parse_assignment()
    }

    /// 逗号运算符序列：`a, b, c`（仅用于表达式语句、for-step 等顶层位置；
    /// 函数实参/数组/对象/变量声明的逗号由各自解析器显式切分，不走这里）。
    fn parse_sequence(&mut self) -> Result<Expr, JsError> {
        let mut items = vec![self.parse_assignment()?];
        while self.eat_punct(",") {
            items.push(self.parse_assignment()?);
        }
        if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(Expr::Sequence(items))
        }
    }

    fn parse_assignment(&mut self) -> Result<Expr, JsError> {
        let left = self.parse_conditional()?;
        let op = match self.cur() {
            JTok::Punct(p) if matches!(p.as_str(), "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "**=" | "<<=" | ">>=" | "&=" | "|=" | "^=") => Some(p.clone()),
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            let right = self.parse_assignment()?;
            return Ok(Expr::Assign(op, Box::new(left), Box::new(right)));
        }
        Ok(left)
    }

    fn parse_conditional(&mut self) -> Result<Expr, JsError> {
        let cond = self.parse_logical_or()?;
        if self.eat_punct("?") {
            let a = self.parse_assignment()?;
            self.expect_punct(":")?;
            let b = self.parse_conditional()?;
            return Ok(Expr::Cond(Box::new(cond), Box::new(a), Box::new(b)));
        }
        Ok(cond)
    }

    fn parse_logical_or(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_logical_and()?;
        while matches!(self.cur(), JTok::Punct(p) if p == "||" || p == "??") {
            let op = self.bump();
            let r = self.parse_logical_and()?;
            e = Expr::Logical(if let JTok::Punct(o) = op { o } else { "||".into() }, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_logical_and(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_bit_or()?;
        while matches!(self.cur(), JTok::Punct(p) if p == "&&") {
            self.bump();
            let r = self.parse_bit_or()?;
            e = Expr::Logical("&&".into(), Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_bit_or(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_bit_xor()?;
        while matches!(self.cur(), JTok::Punct(p) if p == "|") {
            self.bump();
            let r = self.parse_bit_xor()?;
            e = Expr::Binary("|".into(), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_bit_xor(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_bit_and()?;
        while matches!(self.cur(), JTok::Punct(p) if p == "^") {
            self.bump();
            let r = self.parse_bit_and()?;
            e = Expr::Binary("^".into(), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_bit_and(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_equality()?;
        while matches!(self.cur(), JTok::Punct(p) if p == "&") {
            self.bump();
            let r = self.parse_equality()?;
            e = Expr::Binary("&".into(), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_equality(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_relational()?;
        loop {
            let op = match self.cur() {
                JTok::Punct(p) if matches!(p.as_str(), "==" | "!=" | "===" | "!==") => p.clone(),
                _ => break,
            };
            self.bump();
            let r = self.parse_relational()?;
            e = Expr::Binary(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_relational(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_shift()?;
        loop {
            let op = match self.cur() {
                JTok::Punct(p) if matches!(p.as_str(), "<" | ">" | "<=" | ">=") => p.clone(),
                JTok::Kw(k) if *k == "in" || *k == "instanceof" => k.to_string(),
                _ => break,
            };
            self.bump();
            let r = self.parse_shift()?;
            e = Expr::Binary(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_shift(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_add()?;
        loop {
            let op = match self.cur() {
                JTok::Punct(p) if matches!(p.as_str(), "<<" | ">>" | ">>>") => p.clone(),
                _ => break,
            };
            self.bump();
            let r = self.parse_add()?;
            e = Expr::Binary(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_add(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_mul()?;
        loop {
            let op = match self.cur() {
                JTok::Punct(p) if p == "+" || p == "-" => p.clone(),
                _ => break,
            };
            self.bump();
            let r = self.parse_mul()?;
            e = Expr::Binary(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_mul(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_exp()?;
        loop {
            let op = match self.cur() {
                JTok::Punct(p) if matches!(p.as_str(), "*" | "/" | "%") => p.clone(),
                _ => break,
            };
            self.bump();
            let r = self.parse_exp()?;
            e = Expr::Binary(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_exp(&mut self) -> Result<Expr, JsError> {
        let e = self.parse_unary()?;
        if matches!(self.cur(), JTok::Punct(p) if p == "**") {
            self.bump();
            let r = self.parse_exp()?; // 右结合
            return Ok(Expr::Binary("**".into(), Box::new(e), Box::new(r)));
        }
        Ok(e)
    }
    fn parse_unary(&mut self) -> Result<Expr, JsError> {
        match self.cur() {
            JTok::Punct(p) if matches!(p.as_str(), "!" | "-" | "+" | "~") => {
                let op = p.clone();
                self.bump();
                Ok(Expr::Unary(op, Box::new(self.parse_unary()?)))
            }
            JTok::Kw(k) if *k == "typeof" || *k == "void" || *k == "delete" => {
                let op = k.to_string();
                self.bump();
                Ok(Expr::Unary(op, Box::new(self.parse_unary()?)))
            }
            JTok::Kw(k) if *k == "await" => {
                self.bump();
                Ok(Expr::Await(Box::new(self.parse_unary()?)))
            }
            JTok::Kw(k) if *k == "yield" => {
                self.bump();
                let arg = if matches!(self.cur(), JTok::Punct(x) if x == ";" || x == ")") {
                    None
                } else {
                    Some(Box::new(self.parse_unary()?))
                };
                Ok(Expr::Yield(arg))
            }
            JTok::Punct(p) if p == "++" || p == "--" => {
                let op = p.clone();
                self.bump();
                Ok(Expr::Update(op, Box::new(self.parse_unary()?)))
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, JsError> {
        let mut e = self.parse_primary()?;
        loop {
            match self.cur() {
                JTok::Punct(p) if p == "." || p == "?." => {
                    // MVP：可选链先按普通成员访问解析（保证整文件可解析）；
                    // emitter 对含 ?. 的函数记 GAP/人工映射，不宣称空值短路语义已等价。
                    self.bump();
                    let name = self.expect_ident()?;
                    e = Expr::Member(Box::new(e), Box::new(Expr::Str(name)), false);
                }
                JTok::Punct(p) if p == "[" => {
                    self.bump();
                    let idx = self.parse_expr()?;
                    self.expect_punct("]")?;
                    e = Expr::Member(Box::new(e), Box::new(idx), true);
                }
                JTok::Punct(p) if p == "(" => {
                    self.bump();
                    let args = self.parse_args()?;
                    self.expect_punct(")")?;
                    e = Expr::Call(Box::new(e), args);
                }
                JTok::Punct(p) if p == "++" || p == "--" => {
                    let op = p.clone();
                    self.bump();
                    e = Expr::Update(op, Box::new(e));
                }
                _ => break,
            }
        }
        Ok(e)
    }

    fn parse_args(&mut self) -> Result<Vec<Expr>, JsError> {
        // 不消费结尾 ')'：由调用方（postfix 调用 / new）统一 expect_punct(")")。
        let mut args = Vec::new();
        if matches!(self.cur(), JTok::Punct(x) if x == ")") {
            return Ok(args);
        }
        loop {
            if self.eat_punct("...") {
                args.push(Expr::Spread(Box::new(self.parse_assignment()?)));
            } else {
                args.push(self.parse_assignment()?);
            }
            if self.eat_punct(",") {
                if matches!(self.cur(), JTok::Punct(x) if x == ")") {
                    break; // 尾逗号：'(' 由调用方消费
                }
                continue;
            }
            break; // 结尾 ')' 留给调用方
        }
        Ok(args)
    }

    fn parse_primary(&mut self) -> Result<Expr, JsError> {
        let (l, c) = self.loc();
        match self.cur().clone() {
            JTok::Num(v) => {
                self.bump();
                Ok(Expr::Num(v))
            }
            JTok::Str(s) => {
                self.bump();
                Ok(Expr::Str(s))
            }
            JTok::Template(parts) => {
                self.bump();
                Ok(Expr::Template(parts))
            }
            JTok::Kw(k) if k == "true" => {
                self.bump();
                Ok(Expr::Bool(true))
            }
            JTok::Kw(k) if k == "false" => {
                self.bump();
                Ok(Expr::Bool(false))
            }
            JTok::Kw(k) if k == "null" => {
                self.bump();
                Ok(Expr::Null)
            }
            JTok::Kw(k) if k == "undefined" => {
                self.bump();
                Ok(Expr::Undefined)
            }
            JTok::Kw(k) if k == "this" => {
                self.bump();
                Ok(Expr::This)
            }
            JTok::Kw(k) if k == "new" => {
                self.bump();
                let callee = self.parse_postfix_no_call()?;
                let args = if self.eat_punct("(") {
                    let a = self.parse_args()?;
                    self.expect_punct(")")?;
                    a
                } else {
                    vec![]
                };
                Ok(Expr::New(Box::new(callee), args))
            }
            JTok::Kw(k) if k == "function" => {
                self.bump();
                let name = if matches!(self.cur(), JTok::Ident(_)) { Some(self.expect_ident()?) } else { None };
                self.expect_punct("(")?;
                let (params, defaults) = self.parse_params()?;
                self.expect_punct(")")?;
                self.expect_punct("{")?;
                let mut body = self.parse_block_inner()?;
                self.expect_punct("}")?;
                let mut init = Self::default_init_stmts(&params, &defaults);
                init.extend(body);
                Ok(Expr::FunctionExpr(name.unwrap_or_else(|| "__anon".into()), params, init))
            }
            JTok::Ident(name) => {
                self.bump();
                // 箭头函数：ident => ...
                if matches!(self.cur(), JTok::Punct(p) if p == "=>") {
                    self.bump();
                    return self.parse_arrow_body(vec![Pat::Ident(name)], vec![None]);
                }
                Ok(Expr::Ident(name))
            }
            JTok::Punct(p) if p == "(" => {
                self.bump();
                // 箭头函数参数列表 / 括号表达式
                if self.is_arrow_params() {
                    let (params, defaults) = self.parse_params()?;
                    self.expect_punct(")")?;
                    self.expect_punct("=>")?;
                    return self.parse_arrow_body(params, defaults);
                }
                let e = self.parse_expr()?;
                self.expect_punct(")")?;
                Ok(e)
            }
            JTok::Punct(p) if p == "[" => self.parse_array_lit(),
            JTok::Punct(p) if p == "{" => self.parse_object_lit(),
            JTok::Kw(k) if k == "async" => Err(JsError::new(&self.file, l, c, "async 不支持")),
            JTok::Kw(k) if k == "class" => Err(JsError::new(&self.file, l, c, "class 不支持")),
            JTok::Kw(k) if k == "yield" => Err(JsError::new(&self.file, l, c, "generator/yield 必须编译期报错")),
            JTok::Kw(k) if k == "eval" => Err(JsError::new(&self.file, l, c, "eval 必须编译期报错")),
            other => Err(JsError::new(&self.file, l, c, format!("表达式不能以 {other:?} 开头"))),
        }
    }

    fn parse_postfix_no_call(&mut self) -> Result<Expr, JsError> {
        // new 后的构造表达式：允许 a.b.c，但不吞掉后续 (args)（args 由调用方处理）
        let mut e = match self.cur().clone() {
            JTok::Ident(n) => {
                self.bump();
                Expr::Ident(n)
            }
            _ => return self.parse_primary(),
        };
        while matches!(self.cur(), JTok::Punct(p) if p == ".") {
            self.bump();
            let name = self.expect_ident()?;
            e = Expr::Member(Box::new(e), Box::new(Expr::Str(name)), false);
        }
        Ok(e)
    }

    fn is_arrow_params(&self) -> bool {
        // 前瞻：调用方已 bump 掉开头的 '('，self.pos 指向其后第一个 token；
        // 因此初始深度为 1，遇到匹配的 ')' 时 depth 归 0。
        let mut depth = 1i32;
        let mut i = self.pos;
        while i < self.toks.len() {
            match &self.toks[i].tok {
                JTok::Punct(p) if p == "(" => depth += 1,
                JTok::Punct(p) if p == ")" => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(self.toks.get(i + 1).map(|t| &t.tok), Some(JTok::Punct(p)) if p == "=>");
                    }
                }
                JTok::Eof => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn parse_arrow_body(
        &mut self,
        params: Vec<Pat>,
        defaults: Vec<Option<Expr>>,
    ) -> Result<Expr, JsError> {
        let mut init = Self::default_init_stmts(&params, &defaults);
        if self.eat_punct("{") {
            let body = self.parse_block_inner()?;
            self.expect_punct("}")?;
            init.extend(body);
            Ok(Expr::Arrow(params, None, init))
        } else {
            let e = self.parse_assignment()?;
            init.push(Stmt::Return(Some(e)));
            Ok(Expr::Arrow(params, None, init))
        }
    }

    fn parse_array_lit(&mut self) -> Result<Expr, JsError> {
        self.expect_punct("[")?;
        let mut items = Vec::new();
        if !self.eat_punct("]") {
            loop {
                if self.eat_punct(",") {
                    // 空洞
                    continue;
                }
                if self.eat_punct("...") {
                    items.push(Expr::Spread(Box::new(self.parse_assignment()?)));
                } else {
                    items.push(self.parse_assignment()?);
                }
                if self.eat_punct(",") {
                    if self.eat_punct("]") {
                        break;
                    }
                    continue;
                }
                self.expect_punct("]")?;
                break;
            }
        }
        Ok(Expr::Array(items))
    }

    fn parse_object_lit(&mut self) -> Result<Expr, JsError> {
        self.expect_punct("{")?;
        let mut pairs = Vec::new();
        if !self.eat_punct("}") {
            loop {
                if self.eat_punct("...") {
                    let e = self.parse_assignment()?;
                    pairs.push(("__spread__".into(), e, false));
                } else {
                    let key = match self.cur().clone() {
                        JTok::Ident(s) => {
                            self.bump();
                            s
                        }
                        JTok::Str(s) => {
                            self.bump();
                            s
                        }
                        JTok::Num(n) => {
                            self.bump();
                            format!("{n}")
                        }
                        JTok::Kw(k) => {
                            self.bump();
                            k.to_string()
                        }
                        other => return Err(JsError::new(&self.file, self.loc().0, self.loc().1, format!("对象键非法 {other:?}"))),
                    };
                    if self.eat_punct(":") {
                        let v = self.parse_assignment()?;
                        pairs.push((key, v, false));
                    } else {
                        // 简写 { x }
                        pairs.push((key.clone(), Expr::Ident(key), true));
                    }
                }
                if self.eat_punct(",") {
                    if self.eat_punct("}") {
                        break;
                    }
                    continue;
                }
                self.expect_punct("}")?;
                break;
            }
        }
        Ok(Expr::Object(pairs))
    }
}

/// 顶层入口：解析 JS 模块。
pub fn parse_js(src: &str, file: &str) -> Result<Module, JsError> {
    let mut p = Parser::new(src, file)?;
    p.parse_module()
}

/// 解析单个表达式（模板串 ${...} 递归用）。
pub fn parse_js_expr(src: &str, file: &str) -> Result<Expr, JsError> {
    let mut p = Parser::new(src, file)?;
    let e = p.parse_expr()?;
    Ok(e)
}

/// 权威命名映射表（唯一事实来源，写进 docs）。
/// key = JS 文件名（不含目录、不含 `.js`），value = `dr.` 子库名（不含 `dr.` 前缀）。
///
/// - ground.js / terrain.js -> terrain
/// - mats.js -> mats
/// - flora.js -> flora
/// - journey-weather.js -> weather
/// - journey-rooms.js -> rooms
/// - home-house.js / home-parts.js -> house
pub fn dr_basename_map() -> HashMap<&'static str, &'static str> {
    let mut m = HashMap::new();
    m.insert("ground", "terrain");
    m.insert("terrain", "terrain");
    m.insert("mats", "mats");
    m.insert("flora", "flora");
    m.insert("journey-weather", "weather");
    m.insert("journey-rooms", "rooms");
    m.insert("home-house", "house");
    m.insert("home-parts", "house");
    m
}

/// 由源文件路径推断 `dr` 库名（用于产物文件名 / `--name` 默认值）。
/// 未在显式表中的文件按文件名 stem 兜底：`./x.js` -> `dr.x`。
pub fn dr_module_name_for_file(path: &str) -> String {
    let base = path.replace('\\', "/");
    let last = base.rsplit('/').next().unwrap_or(&base);
    let stem = last.trim_end_matches(".js").trim_end_matches(".mjs");
    if let Some(sub) = dr_basename_map().get(stem) {
        format!("dr.{sub}")
    } else {
        format!("dr.{stem}")
    }
}

/// 把一条 JS import 说明符映射成 `dr.xxx` 库名。
///
/// 优先级：
/// 1. 已是 `dr.x`（去掉可能的 `@version` 仅用于库名匹配时保留原样由调用方决定）；
/// 2. `extra` 精确匹配（CLI/调用方注入的 `./ground.js` 全路径表）；
/// 3. 文件名 stem 显式表（ground.js -> dr.terrain）；
/// 4. 兜底 `./x.js` -> `dr.x`。
///
/// 注意：**没有** `lib:x` 别名——命名口径只认 `dr.*`，`lib:` 在下游 `parse_lib_spec`
/// 与 `import "lib:x"` 都是编译期硬错（parser.rs `Tok::Import` 分支）。
pub fn map_js_spec(spec: &str, extra: &HashMap<String, String>) -> String {
    let s = spec.trim();
    if let Some(rest) = s.strip_prefix("dr.") {
        // 去掉版本后缀 @1（编译期默认取最新；版本解析在 library resolver）。
        let name = rest.split('@').next().unwrap_or(rest);
        return format!("dr.{name}");
    }
    if let Some(mapped) = extra.get(s) {
        return mapped.clone();
    }
    // 去掉查询串/版本与目录，取文件名 stem。
    let no_query = s.split(['?', '@']).next().unwrap_or(s);
    let last = no_query.replace('\\', "/").rsplit('/').next().unwrap_or(no_query).to_string();
    let stem = last.trim_end_matches(".js").trim_end_matches(".mjs");
    if let Some(sub) = dr_basename_map().get(stem) {
        return format!("dr.{sub}");
    }
    format!("dr.{stem}")
}
