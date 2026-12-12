//! 词法分析：把源码切成 token，带行号用于报错。

use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Num(f64),
    Str(String),
    Ident(String),

    Var,
    Let,
    Fn,
    On,
    Import,
    Export,
    If,
    Else,
    While,
    For,
    In,
    Break,
    Continue,
    Return,
    True,
    False,
    Nil,
    And,
    Or,
    Not,

    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Assign,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Dot,
    Colon,
    Comma,
    Semi,

    Eof,
}

impl fmt::Display for Tok {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Tok::Num(n) => write!(f, "{}", n),
            Tok::Str(s) => write!(f, "\"{}\"", s),
            Tok::Ident(s) => write!(f, "{}", s),
            Tok::Var => write!(f, "var"),
            Tok::Let => write!(f, "let"),
            Tok::Fn => write!(f, "fn"),
            Tok::On => write!(f, "on"),
            Tok::Import => write!(f, "import"),
            Tok::Export => write!(f, "export"),
            Tok::If => write!(f, "if"),
            Tok::Else => write!(f, "else"),
            Tok::While => write!(f, "while"),
            Tok::For => write!(f, "for"),
            Tok::In => write!(f, "in"),
            Tok::Break => write!(f, "break"),
            Tok::Continue => write!(f, "continue"),
            Tok::Return => write!(f, "return"),
            Tok::True => write!(f, "true"),
            Tok::False => write!(f, "false"),
            Tok::Nil => write!(f, "nil"),
            Tok::And => write!(f, "and"),
            Tok::Or => write!(f, "or"),
            Tok::Not => write!(f, "not"),
            Tok::Plus => write!(f, "+"),
            Tok::Minus => write!(f, "-"),
            Tok::Star => write!(f, "*"),
            Tok::Slash => write!(f, "/"),
            Tok::Percent => write!(f, "%"),
            Tok::Assign => write!(f, "="),
            Tok::Eq => write!(f, "=="),
            Tok::Ne => write!(f, "!="),
            Tok::Lt => write!(f, "<"),
            Tok::Le => write!(f, "<="),
            Tok::Gt => write!(f, ">"),
            Tok::Ge => write!(f, ">="),
            Tok::LParen => write!(f, "("),
            Tok::RParen => write!(f, ")"),
            Tok::LBrace => write!(f, "{{"),
            Tok::RBrace => write!(f, "}}"),
            Tok::LBracket => write!(f, "["),
            Tok::RBracket => write!(f, "]"),
            Tok::Dot => write!(f, "."),
            Tok::Colon => write!(f, ":"),
            Tok::Comma => write!(f, ","),
            Tok::Semi => write!(f, ";"),
            Tok::Eof => write!(f, "<eof>"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: Tok,
    pub line: u32,
    pub col: u32,
}

#[derive(Debug)]
pub struct LexError {
    pub line: u32,
    pub col: u32,
    pub msg: String,
}

pub fn lex(src: &str) -> Result<Vec<Token>, LexError> {
    let bytes: Vec<char> = src.chars().collect();
    let mut i = 0usize;
    let mut line = 1u32;
    let mut col = 1u32;
    let mut out = Vec::new();

    macro_rules! push {
        ($t:expr) => {
            out.push(Token {
                tok: $t,
                line,
                col,
            })
        };
    }

    while i < bytes.len() {
        let c = bytes[i];
        if c == '\n' {
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            col += 1;
            continue;
        }
        // 注释
        if c == '/' && i + 1 < bytes.len() && bytes[i + 1] == '/' {
            while i < bytes.len() && bytes[i] != '\n' {
                i += 1;
                col += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < bytes.len() && bytes[i + 1] == '*' {
            i += 2;
            col += 2;
            while i + 1 < bytes.len() && !(bytes[i] == '*' && bytes[i + 1] == '/') {
                if bytes[i] == '\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                i += 1;
            }
            i += 2;
            col += 2;
            continue;
        }

        let start_col = col;

        // 数字（含 0x 十六进制，颜色常量照抄原作）
        if c.is_ascii_digit() {
            let start = i;
            // 0x / 0X 十六进制
            if c == '0' && i + 1 < bytes.len() && (bytes[i + 1] == 'x' || bytes[i + 1] == 'X') {
                i += 2;
                col += 2;
                let hstart = i;
                while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == '_') {
                    i += 1;
                    col += 1;
                }
                let hs: String = bytes[hstart..i]
                    .iter()
                    .filter(|ch| **ch != '_')
                    .collect();
                match u64::from_str_radix(&hs, 16) {
                    Ok(n) => {
                        out.push(Token {
                            tok: Tok::Num(n as f64),
                            line,
                            col: start_col,
                        });
                        continue;
                    }
                    Err(_) => {
                        return Err(LexError {
                            line,
                            col: start_col,
                            msg: format!("十六进制数字格式错误: 0x{}", hs),
                        })
                    }
                }
            }
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == '.') {
                i += 1;
                col += 1;
            }
            // 指数部分：1e-6 / 1E-6 / 2.5e+3。
            // 原作 JS 的容差常量大量写成 `1e-6`，此前只吃 digits 与 '.'，导致
            // `if (x < 1e-6)` 被切成 Num(1) Ident("e") Minus Num(6)，报"期望 ) 但遇到 e"。
            // 只有 `e/E` 后面确实跟着 [±]digits 才吞掉，`1e` 这类仍按原样切开（保持旧行为）。
            if i < bytes.len() && (bytes[i] == 'e' || bytes[i] == 'E') {
                let mut j = i + 1;
                if j < bytes.len() && (bytes[j] == '+' || bytes[j] == '-') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j].is_ascii_digit() {
                    while j < bytes.len() && bytes[j].is_ascii_digit() {
                        j += 1;
                    }
                    col += (j - i) as u32;
                    i = j;
                }
            }
            let s: String = bytes[start..i].iter().collect();
            match s.parse::<f64>() {
                Ok(n) => push!(Tok::Num(n)),
                Err(_) => {
                    return Err(LexError {
                        line,
                        col: start_col,
                        msg: format!("数字格式错误: {}", s),
                    })
                }
            }
            continue;
        }

        // 字符串
        if c == '"' || c == '\'' {
            let quote = c;
            i += 1;
            col += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < bytes.len() {
                let d = bytes[i];
                if d == quote {
                    i += 1;
                    col += 1;
                    closed = true;
                    break;
                }
                if d == '\\' && i + 1 < bytes.len() {
                    let e = bytes[i + 1];
                    s.push(match e {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '\\' => '\\',
                        '"' => '"',
                        '\'' => '\'',
                        other => other,
                    });
                    i += 2;
                    col += 2;
                    continue;
                }
                if d == '\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                s.push(d);
                i += 1;
            }
            if !closed {
                return Err(LexError {
                    line,
                    col: start_col,
                    msg: "字符串没有闭合".into(),
                });
            }
            push!(Tok::Str(s));
            continue;
        }

        // 原始字符串：r"..." / r'...'（多行、不处理反斜杠转义）。
        // 用于内嵌 lua/python 源码，避免 `\n` 被 BECF 先解释。
        // 注意：不支持 Lua 风格 `[[...]]`，因为 BECF 嵌套数组 `[[0.0, wlen]]`
        // （games/engine/scripts/room_elaina_home.becf:3659）与之冲突；用 r"..." 消歧。
        if c == 'r'
            && i + 1 < bytes.len()
            && (bytes[i + 1] == '"' || bytes[i + 1] == '\'')
        {
            let quote = bytes[i + 1];
            let raw_start_col = col;
            i += 2;
            col += 2;
            let mut s = String::new();
            let mut closed = false;
            while i < bytes.len() {
                let d = bytes[i];
                if d == quote {
                    i += 1;
                    col += 1;
                    closed = true;
                    break;
                }
                if d == '\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                s.push(d);
                i += 1;
            }
            if !closed {
                return Err(LexError {
                    line,
                    col: raw_start_col,
                    msg: "原始字符串没有闭合".into(),
                });
            }
            push!(Tok::Str(s));
            continue;
        }

        // 标识符 / 关键字
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_alphanumeric() || bytes[i] == '_' || bytes[i] as u32 > 0x2E80)
            {
                i += 1;
                col += 1;
            }
            let s: String = bytes[start..i].iter().collect();
            let t = match s.as_str() {
                "var" => Tok::Var,
                "let" => Tok::Let,
                "fn" | "func" => Tok::Fn,
                "on" => Tok::On,
                "import" => Tok::Import,
                "export" => Tok::Export,
                "if" => Tok::If,
                "else" => Tok::Else,
                "while" => Tok::While,
                "for" => Tok::For,
                "in" => Tok::In,
                "break" => Tok::Break,
                "continue" => Tok::Continue,
                "return" => Tok::Return,
                "true" => Tok::True,
                "false" => Tok::False,
                "nil" => Tok::Nil,
                "and" => Tok::And,
                "or" => Tok::Or,
                "not" => Tok::Not,
                _ => Tok::Ident(s),
            };
            push!(t);
            continue;
        }

        // 运算符
        let two: Option<Tok> = if i + 1 < bytes.len() {
            match (c, bytes[i + 1]) {
                ('=', '=') => Some(Tok::Eq),
                ('!', '=') => Some(Tok::Ne),
                ('<', '=') => Some(Tok::Le),
                ('>', '=') => Some(Tok::Ge),
                ('&', '&') => Some(Tok::And),
                ('|', '|') => Some(Tok::Or),
                _ => None,
            }
        } else {
            None
        };
        if let Some(t) = two {
            i += 2;
            col += 2;
            push!(t);
            continue;
        }
        let one = match c {
            '+' => Some(Tok::Plus),
            '-' => Some(Tok::Minus),
            '*' => Some(Tok::Star),
            '/' => Some(Tok::Slash),
            '%' => Some(Tok::Percent),
            '=' => Some(Tok::Assign),
            '<' => Some(Tok::Lt),
            '>' => Some(Tok::Gt),
            '(' => Some(Tok::LParen),
            ')' => Some(Tok::RParen),
            '{' => Some(Tok::LBrace),
            '}' => Some(Tok::RBrace),
            '[' => Some(Tok::LBracket),
            ']' => Some(Tok::RBracket),
            '.' => Some(Tok::Dot),
            ':' => Some(Tok::Colon),
            ',' => Some(Tok::Comma),
            ';' => Some(Tok::Semi),
            '!' => Some(Tok::Not),
            _ => None,
        };
        match one {
            Some(t) => {
                i += 1;
                col += 1;
                push!(t);
            }
            None => {
                return Err(LexError {
                    line,
                    col: start_col,
                    msg: format!("无法识别的字符 '{}'", c),
                })
            }
        }
    }

    out.push(Token {
        tok: Tok::Eof,
        line,
        col,
    });
    Ok(out)
}
