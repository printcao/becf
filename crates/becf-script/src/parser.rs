//! 递归下降解析器。优先级从低到高：or → and → 比较 → 加减 → 乘除模 → 一元 → 后缀（调用/下标/字段）。
//!
//! v0.2 新增：数组/字典字面量、`a[i]` 下标、`obj.field` 字段、
//! C 风格 `for(;;)` 与 `for x in arr`、`break`/`continue`、
//! 无括号宿主语句 `name arg, arg;`（私有语句分派）。

use crate::ast::*;
use crate::lexer::{Tok, Token};

pub struct ParseError {
    pub line: u32,
    pub col: u32,
    pub msg: String,
}

struct Parser {
    toks: Vec<Token>,
    pos: usize,
    depth: u32,
}

pub fn parse(toks: Vec<Token>) -> Result<Module, ParseError> {
    let mut p = Parser {
        toks,
        pos: 0,
        depth: 0,
    };
    p.module()
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos.min(self.toks.len() - 1)].tok
    }

    fn peek_next(&self) -> Option<&Tok> {
        self.toks.get(self.pos + 1).map(|t| &t.tok)
    }

    fn line(&self) -> u32 {
        self.toks[self.pos.min(self.toks.len() - 1)].line
    }

    fn col(&self) -> u32 {
        self.toks[self.pos.min(self.toks.len() - 1)].col
    }

    fn bump(&mut self) -> Tok {
        let t = self.toks[self.pos.min(self.toks.len() - 1)].tok.clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == t {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, t: &Tok, what: &str) -> Result<(), ParseError> {
        if self.eat(t) {
            Ok(())
        } else {
            Err(self.err(format!("期望 {} 但遇到 {}", what, self.peek())))
        }
    }

    fn err(&self, msg: impl Into<String>) -> ParseError {
        ParseError {
            line: self.line(),
            col: self.col(),
            msg: msg.into(),
        }
    }

    fn ident(&mut self, what: &str) -> Result<String, ParseError> {
        match self.peek().clone() {
            Tok::Ident(s) => {
                self.bump();
                Ok(s)
            }
            other => Err(self.err(format!("{} 需要标识符，但遇到 {}", what, other))),
        }
    }

    /// 当前 token 是否是一个表达式的起始（用于无括号宿主语句的参数判定）。
    fn starts_expr(&self) -> bool {
        matches!(
            self.peek(),
            Tok::Num(_)
                | Tok::Str(_)
                | Tok::True
                | Tok::False
                | Tok::Nil
                | Tok::Ident(_)
                | Tok::LParen
                | Tok::LBracket
                | Tok::LBrace
                | Tok::Minus
                | Tok::Not
        )
    }

    fn module(&mut self) -> Result<Module, ParseError> {
        let mut m = Module::default();
        while self.peek() != &Tok::Eof {
            // `from` 软关键字：仅当语句首且后面是 `dr.` 路径时按导入解析，
            // 否则仍作为普通标识符（变量/函数名）走 stmt。
            if self.is_from_import_start() {
                let imp = self.parse_from_import()?;
                m.imports.push(imp);
                continue;
            }
            match self.peek() {
                Tok::Fn => {
                    let f = self.parse_func()?;
                    m.funcs.push(f);
                }
                Tok::On => {
                    self.bump();
                    let line = self.line();
                    let name = self.ident("事件名")?;
                    self.expect(&Tok::LParen, "(")?;
                    let params = self.params()?;
                    let body = self.block()?;
                    m.events.push(EventDecl {
                        name,
                        params,
                        body,
                        line,
                    });
                }
                Tok::Import => {
                    let line = self.line();
                    let col = self.col();
                    self.bump();
                    // 形态一：import "dr.x"（旧 lib: 一律编译期硬错，不做别名兼容）。
                    if let Tok::Str(spec) = self.peek().clone() {
                        self.bump();
                        self.eat(&Tok::Semi);
                        if spec.starts_with("lib:") {
                            let hint = spec
                                .trim_start_matches("lib:")
                                .split('@')
                                .next()
                                .unwrap_or("x");
                            return Err(ParseError {
                                line,
                                col,
                                msg: format!(
                                    "旧命名空间 lib: 已废弃，不做静默兼容；请改用 from dr.{hint} import ... 或 import dr.{hint}（原写法：{spec}）"
                                ),
                            });
                        }
                        let (name, version) = parse_lib_spec(&spec).map_err(|msg| ParseError {
                            line,
                            col,
                            msg,
                        })?;
                        m.imports.push(ImportDecl {
                            spec,
                            name,
                            version,
                            line,
                            col,
                            symbols: Vec::new(),
                            namespace: None,
                        });
                    } else {
                        // 形态二：import dr.x [as T]
                        let (spec, name, version) = self.parse_dotted_lib_path()?;
                        let mut namespace = None;
                        if matches!(self.peek(), Tok::Ident(a) if a == "as") {
                            self.bump();
                            namespace = Some(self.ident("命名空间别名")?);
                        }
                        self.eat(&Tok::Semi);
                        m.imports.push(ImportDecl {
                            spec,
                            name,
                            version,
                            line,
                            col,
                            symbols: Vec::new(),
                            namespace,
                        });
                    }
                }
                Tok::Export => {
                    let line = self.line();
                    let col = self.col();
                    self.bump();
                    match self.peek() {
                        Tok::Fn => {
                            let f = self.parse_func()?;
                            m.exports.push(ExportDecl {
                                name: f.name.clone(),
                                kind: ExportKind::Func,
                                line: f.line,
                                col: 0,
                            });
                            m.funcs.push(f);
                        }
                        Tok::Var | Tok::Let => {
                            let s = self.stmt()?;
                            if let Stmt::Var { name, line: l, col: c, .. } = &s {
                                m.exports.push(ExportDecl {
                                    name: name.clone(),
                                    kind: ExportKind::Let,
                                    line: *l,
                                    col: *c,
                                });
                            } else {
                                return Err(ParseError {
                                    line,
                                    col,
                                    msg: "export 后只能跟 func 或 let/var 声明".into(),
                                });
                            }
                            m.globals.push(s);
                        }
                        other => {
                            return Err(ParseError {
                                line,
                                col,
                                msg: format!("export 后需要 func 或 let，但遇到 {other}"),
                            })
                        }
                    }
                }
                _ => {
                    let s = self.stmt()?;
                    m.globals.push(s);
                }
            }
        }
        Ok(m)
    }

    fn parse_func(&mut self) -> Result<FuncDecl, ParseError> {
        self.expect(&Tok::Fn, "fn")?;
        let line = self.line();
        let name = self.ident("函数名")?;
        self.expect(&Tok::LParen, "(")?;
        let params = self.params()?;
        let body = self.block()?;
        Ok(FuncDecl {
            name,
            params,
            body,
            line,
        })
    }

    fn params(&mut self) -> Result<Vec<String>, ParseError> {
        let mut out = Vec::new();
        if self.eat(&Tok::RParen) {
            return Ok(out);
        }
        loop {
            out.push(self.ident("参数名")?);
            if self.eat(&Tok::Comma) {
                continue;
            }
            self.expect(&Tok::RParen, ")")?;
            break;
        }
        Ok(out)
    }

    fn block(&mut self) -> Result<Vec<Stmt>, ParseError> {
        self.expect(&Tok::LBrace, "{")?;
        self.depth += 1;
        if self.depth > 64 {
            return Err(self.err("代码块嵌套过深"));
        }
        let mut out = Vec::new();
        while self.peek() != &Tok::RBrace && self.peek() != &Tok::Eof {
            out.push(self.stmt()?);
        }
        self.depth -= 1;
        self.expect(&Tok::RBrace, "}")?;
        Ok(out)
    }

    fn stmt(&mut self) -> Result<Stmt, ParseError> {
        let line = self.line();
        let col = self.col();
        match self.peek().clone() {
            Tok::Var | Tok::Let => {
                self.bump();
                let name = self.ident("变量名")?;
                let init = if self.eat(&Tok::Assign) {
                    Some(self.expr()?)
                } else {
                    None
                };
                self.eat(&Tok::Semi);
                Ok(Stmt::Var {
                    name,
                    init,
                    line,
                    col,
                })
            }
            Tok::If => {
                self.bump();
                self.expect(&Tok::LParen, "(")?;
                let cond = self.expr()?;
                self.expect(&Tok::RParen, ")")?;
                let then_body = self.block()?;
                let else_body = if self.eat(&Tok::Else) {
                    if self.peek() == &Tok::If {
                        vec![self.stmt()?]
                    } else {
                        self.block()?
                    }
                } else {
                    Vec::new()
                };
                Ok(Stmt::If {
                    cond,
                    then_body,
                    else_body,
                    line,
                    col,
                })
            }
            Tok::While => {
                self.bump();
                self.expect(&Tok::LParen, "(")?;
                let cond = self.expr()?;
                self.expect(&Tok::RParen, ")")?;
                let body = self.block()?;
                Ok(Stmt::While {
                    cond,
                    body,
                    line,
                    col,
                })
            }
            Tok::For => self.for_stmt(line, col),
            Tok::Break => {
                self.bump();
                self.eat(&Tok::Semi);
                Ok(Stmt::Break { line, col })
            }
            Tok::Continue => {
                self.bump();
                self.eat(&Tok::Semi);
                Ok(Stmt::Continue { line, col })
            }
            Tok::Return => {
                self.bump();
                if self.peek() == &Tok::Semi || self.peek() == &Tok::RBrace {
                    self.eat(&Tok::Semi);
                    Ok(Stmt::Return {
                        value: None,
                        line,
                        col,
                    })
                } else {
                    let e = self.expr()?;
                    self.eat(&Tok::Semi);
                    Ok(Stmt::Return {
                        value: Some(e),
                        line,
                        col,
                    })
                }
            }
            Tok::Semi => {
                self.bump();
                self.stmt()
            }
            _ => {
                // 表达式语句 / 赋值 / 无括号宿主语句
                let e = self.expr()?;
                if self.eat(&Tok::Assign) {
                    let value = self.expr()?;
                    if !is_lvalue(&e) {
                        return Err(self.err("赋值左侧必须是变量、下标 a[i] 或字段 obj.field"));
                    }
                    self.eat(&Tok::Semi);
                    return Ok(Stmt::Assign {
                        target: e,
                        value,
                        line,
                        col,
                    });
                }
                // 无括号私有语句：`node_move 1, 2, 3;`
                // 仅当裸标识符后紧跟表达式起始 token 时成立（普通表达式语句后只会是 ; } 等）。
                if let Expr::Ident(name) = &e {
                    if self.starts_expr() {
                        let mut args = vec![self.expr()?];
                        while self.eat(&Tok::Comma) {
                            args.push(self.expr()?);
                        }
                        self.eat(&Tok::Semi);
                        return Ok(Stmt::HostStmt {
                            name: name.clone(),
                            args,
                            line,
                            col,
                        });
                    }
                }
                self.eat(&Tok::Semi);
                Ok(Stmt::Expr {
                    expr: e,
                    line,
                    col,
                })
            }
        }
    }

    fn for_stmt(&mut self, line: u32, col: u32) -> Result<Stmt, ParseError> {
        self.bump(); // for

        // 可选括号：`for x in arr` 与 `for (x in arr)` 都支持
        let paren = self.eat(&Tok::LParen);

        // for-in：`for x in expr`
        let is_foreach = matches!(self.peek(), Tok::Ident(_))
            && matches!(self.peek_next(), Some(Tok::In));
        if is_foreach {
            let var = self.ident("循环变量")?;
            self.expect(&Tok::In, "in")?;
            let iter = self.expr()?;
            if paren {
                self.expect(&Tok::RParen, ")")?;
            }
            let body = self.block()?;
            return Ok(Stmt::ForIn {
                var,
                iter,
                body,
                line,
                col,
            });
        }

        if !paren {
            return Err(self.err("C 风格 for 循环需要括号：for (init; cond; step)"));
        }

        // init：空 / var 声明 / 表达式（含赋值）
        let init = if self.eat(&Tok::Semi) {
            None
        } else if matches!(self.peek(), Tok::Var | Tok::Let) {
            self.bump();
            let name = self.ident("变量名")?;
            let init_expr = if self.eat(&Tok::Assign) {
                Some(self.expr()?)
            } else {
                None
            };
            self.expect(&Tok::Semi, ";")?;
            Some(Box::new(Stmt::Var {
                name,
                init: init_expr,
                line,
                col,
            }))
        } else {
            let e = self.expr()?;
            let init_stmt = if self.eat(&Tok::Assign) {
                let value = self.expr()?;
                if !is_lvalue(&e) {
                    return Err(self.err("for 初始化赋值左侧必须是变量、下标或字段"));
                }
                Stmt::Assign {
                    target: e,
                    value,
                    line,
                    col,
                }
            } else {
                Stmt::Expr {
                    expr: e,
                    line,
                    col,
                }
            };
            self.expect(&Tok::Semi, ";")?;
            Some(Box::new(init_stmt))
        };

        let cond = if self.eat(&Tok::Semi) {
            None
        } else {
            let c = self.expr()?;
            self.expect(&Tok::Semi, ";")?;
            Some(c)
        };

        let step = if self.peek() == &Tok::RParen {
            None
        } else {
            // step 可以是表达式，也可以是赋值（`i = i + 1`）。
            let e = self.expr()?;
            if self.eat(&Tok::Assign) {
                let value = self.expr()?;
                if !is_lvalue(&e) {
                    return Err(self.err("for 步进赋值左侧必须是变量、下标或字段"));
                }
                Some(Box::new(Stmt::Assign {
                    target: e,
                    value,
                    line,
                    col,
                }))
            } else {
                Some(Box::new(Stmt::Expr {
                    expr: e,
                    line,
                    col,
                }))
            }
        };
        self.expect(&Tok::RParen, ")")?;

        let body = self.block()?;
        Ok(Stmt::For {
            init,
            cond,
            step,
            body,
            line,
            col,
        })
    }

    fn expr(&mut self) -> Result<Expr, ParseError> {
        self.or_expr()
    }

    fn or_expr(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.and_expr()?;
        while self.eat(&Tok::Or) {
            let r = self.and_expr()?;
            e = Expr::Binary(BinOp::Or, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn and_expr(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.cmp_expr()?;
        while self.eat(&Tok::And) {
            let r = self.cmp_expr()?;
            e = Expr::Binary(BinOp::And, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn cmp_expr(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.add_expr()?;
        loop {
            let op = match self.peek() {
                Tok::Eq => BinOp::Eq,
                Tok::Ne => BinOp::Ne,
                Tok::Lt => BinOp::Lt,
                Tok::Le => BinOp::Le,
                Tok::Gt => BinOp::Gt,
                Tok::Ge => BinOp::Ge,
                _ => break,
            };
            self.bump();
            let r = self.add_expr()?;
            e = Expr::Binary(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn add_expr(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.mul_expr()?;
        loop {
            let op = match self.peek() {
                Tok::Plus => BinOp::Add,
                Tok::Minus => BinOp::Sub,
                _ => break,
            };
            self.bump();
            let r = self.mul_expr()?;
            e = Expr::Binary(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn mul_expr(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.unary()?;
        loop {
            let op = match self.peek() {
                Tok::Star => BinOp::Mul,
                Tok::Slash => BinOp::Div,
                Tok::Percent => BinOp::Mod,
                _ => break,
            };
            self.bump();
            let r = self.unary()?;
            e = Expr::Binary(op, Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn unary(&mut self) -> Result<Expr, ParseError> {
        match self.peek() {
            Tok::Minus => {
                self.bump();
                Ok(Expr::Unary(UnOp::Neg, Box::new(self.unary()?)))
            }
            Tok::Not => {
                self.bump();
                Ok(Expr::Unary(UnOp::Not, Box::new(self.unary()?)))
            }
            _ => self.primary(),
        }
    }

    fn primary(&mut self) -> Result<Expr, ParseError> {
        let mut e = self.atom()?;
        // 后缀：调用 / 下标 / 字段，可链式：`a.b[0](x)`
        loop {
            match self.peek().clone() {
                Tok::LParen => {
                    // 调用左括号的真实行（内嵌双坐标用）；在 bump 前取当前 token 行。
                    let call_line = self.line();
                    self.bump();
                    let mut args = Vec::new();
                    if !self.eat(&Tok::RParen) {
                        loop {
                            args.push(self.expr()?);
                            if self.eat(&Tok::Comma) {
                                continue;
                            }
                            self.expect(&Tok::RParen, ")")?;
                            break;
                        }
                    }
                    e = match e {
                        Expr::Ident(name) => Expr::Call(name, args, call_line),
                        other => Expr::CallIndirect(Box::new(other), args),
                    };
                }
                Tok::LBracket => {
                    self.bump();
                    let idx = self.expr()?;
                    self.expect(&Tok::RBracket, "]")?;
                    e = Expr::Index(Box::new(e), Box::new(idx));
                }
                Tok::Dot => {
                    self.bump();
                    let name = self.ident("字段名")?;
                    e = Expr::Field(Box::new(e), name);
                }
                _ => break,
            }
        }
        Ok(e)
    }

    fn atom(&mut self) -> Result<Expr, ParseError> {
        match self.peek().clone() {
            Tok::Num(n) => {
                self.bump();
                Ok(Expr::Num(n))
            }
            Tok::Str(s) => {
                self.bump();
                Ok(Expr::Str(s))
            }
            Tok::True => {
                self.bump();
                Ok(Expr::Bool(true))
            }
            Tok::False => {
                self.bump();
                Ok(Expr::Bool(false))
            }
            Tok::Nil => {
                self.bump();
                Ok(Expr::Nil)
            }
            Tok::LParen => {
                self.bump();
                let e = self.expr()?;
                self.expect(&Tok::RParen, ")")?;
                Ok(e)
            }
            Tok::LBracket => self.array_literal(),
            Tok::LBrace => self.dict_literal(),
            Tok::Ident(name) => {
                self.bump();
                Ok(Expr::Ident(name))
            }
            other => Err(self.err(format!("表达式不能以 {} 开头", other))),
        }
    }

    fn array_literal(&mut self) -> Result<Expr, ParseError> {
        self.expect(&Tok::LBracket, "[")?;
        let mut items = Vec::new();
        if !self.eat(&Tok::RBracket) {
            loop {
                items.push(self.expr()?);
                if self.eat(&Tok::Comma) {
                    if self.eat(&Tok::RBracket) {
                        break; // 允许尾逗号
                    }
                    continue;
                }
                self.expect(&Tok::RBracket, "]")?;
                break;
            }
        }
        Ok(Expr::Array(items))
    }

    fn dict_literal(&mut self) -> Result<Expr, ParseError> {
        self.expect(&Tok::LBrace, "{")?;
        let mut pairs = Vec::new();
        if !self.eat(&Tok::RBrace) {
            loop {
                // 键：字符串字面量或裸标识符（裸键按字符串处理）
                let key = match self.peek().clone() {
                    Tok::Str(s) => {
                        self.bump();
                        Expr::Str(s)
                    }
                    Tok::Ident(s) => {
                        self.bump();
                        Expr::Str(s)
                    }
                    other => {
                        return Err(self.err(format!(
                            "字典键必须是字符串或标识符，但遇到 {}",
                            other
                        )))
                    }
                };
                self.expect(&Tok::Colon, ":")?;
                let value = self.expr()?;
                pairs.push((key, value));
                if self.eat(&Tok::Comma) {
                    if self.eat(&Tok::RBrace) {
                        break;
                    }
                    continue;
                }
                self.expect(&Tok::RBrace, "}")?;
                break;
            }
        }
        Ok(Expr::Dict(pairs))
    }

    /// `from` 软关键字判定：仅当语句首且后随 `dr.` 路径时按导入解析，
    /// 否则 `from` 仍是普通标识符（变量/函数名）。
    fn is_from_import_start(&self) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s == "from")
            && matches!(self.peek_next(), Some(Tok::Ident(d)) if d == "dr")
    }

    /// 消费 `dr.a.b` 点路径（token 形式不支持 `@version`；版本请用字符串形式）。
    /// 返回 (原始 spec, 库名, 版本)。
    fn parse_dotted_lib_path(&mut self) -> Result<(String, String, Option<String>), ParseError> {
        let first = self.ident("库命名空间 dr")?;
        if first != "dr" {
            return Err(self.err(format!("import/from 仅支持 dr.<name>，实际为 {first:?}")));
        }
        let mut segs = vec![first];
        while self.eat(&Tok::Dot) {
            let seg = self.ident("库名段")?;
            segs.push(seg);
        }
        let spec = segs.join(".");
        let (name, version) = parse_lib_spec(&spec).map_err(|msg| self.err(msg))?;
        Ok((spec, name, version))
    }

    /// 解析 `from dr.x import a, b as c`（末尾分号可选）。
    fn parse_from_import(&mut self) -> Result<ImportDecl, ParseError> {
        let line = self.line();
        let col = self.col();
        self.bump(); // from
        let (spec, name, version) = self.parse_dotted_lib_path()?;
        self.expect(&Tok::Import, "import")?;
        let mut symbols = Vec::new();
        loop {
            let canonical = self.ident("导入符号名")?;
            let mut local = canonical.clone();
            if matches!(self.peek(), Tok::Ident(a) if a == "as") {
                self.bump();
                local = self.ident("导入别名")?;
            }
            symbols.push(ImportSymbol { local, canonical });
            if self.eat(&Tok::Comma) {
                continue;
            }
            break;
        }
        self.eat(&Tok::Semi);
        Ok(ImportDecl {
            spec,
            name,
            version,
            line,
            col,
            symbols,
            namespace: None,
        })
    }
}

/// 解析库说明符。
///
/// 只认 `dr.name` / `dr.name@version`（返回完整 `dr.name`，磁盘文件名与
/// `sf_lib_open` 均使用该名）。旧 `lib:name` 是**编译期硬错**，不做别名兼容
/// ——与 `import "lib:x"` 的处理口径一致（见本文件 `Tok::Import` 分支）。
pub fn parse_lib_spec(spec: &str) -> Result<(String, Option<String>), String> {
    if let Some(rest) = spec.strip_prefix("dr.") {
        if rest.is_empty() {
            return Err("import 缺少 dr 子库名".into());
        }
        let (name, version) = match rest.split_once('@') {
            Some((n, v)) => {
                if n.is_empty() || v.is_empty() {
                    return Err(format!("库名/版本不能为空：{spec:?}"));
                }
                (format!("dr.{n}"), Some(v.to_string()))
            }
            None => (format!("dr.{rest}"), None),
        };
        return Ok((name, version));
    }
    if let Some(rest) = spec.strip_prefix("lib:") {
        let hint = rest.split('@').next().unwrap_or("x");
        return Err(format!(
            "旧命名空间 lib: 已废弃，不做静默兼容；请改用 from dr.{hint} import ... 或 import dr.{hint}（原写法：{spec}）"
        ));
    }
    Err(format!("import 只支持 \"dr.<name>[@version]\"，实际为 {spec:?}"))
}

/// 赋值左侧是否为合法左值：变量 / 下标 / 字段。
fn is_lvalue(e: &Expr) -> bool {
    matches!(e, Expr::Ident(_) | Expr::Index(_, _) | Expr::Field(_, _))
}
