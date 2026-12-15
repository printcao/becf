//! 内置脚本编辑器核心（2026-12-13）。
//!
//! Unity 之外的增强：只做**缓冲区 + 光标 + 语法高亮**，不改变任何项目/场景语义。
//! 界面绘制在 `editor.rs::draw_script_editor`，本模块保持纯 std，便于独立单测
//! （`rustc --test editor_script.rs` 也能跑）。
//!
//! 高亮口径：
//! - `.becf` 的关键字/注释语法以 `becf-script` 的 lexer 为准（`//` `/* */`，
//!   关键字含 `var/let/fn/func/on/import/export/...`）。
//! - `.lua` 用 `--`、`--[[ ]]`；`.py` 用 `#` 与三引号；`.cs` 用 `//`、`/* */`。

use std::fs;
use std::path::{Path, PathBuf};

/// 支持高亮的语言（按扩展名判定，大小写不敏感）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Becf,
    Lua,
    Python,
    CSharp,
    Plain,
}

impl Lang {
    pub fn from_path(path: &str) -> Lang {
        let ext = path
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "becf" => Lang::Becf,
            "lua" => Lang::Lua,
            "py" => Lang::Python,
            "cs" => Lang::CSharp,
            _ => Lang::Plain,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Lang::Becf => "BECF",
            Lang::Lua => "Lua",
            Lang::Python => "Python",
            Lang::CSharp => "C#",
            Lang::Plain => "纯文本",
        }
    }

    pub fn keywords(self) -> &'static [&'static str] {
        match self {
            Lang::Becf => &[
                "var", "let", "fn", "func", "on", "import", "export", "if", "else", "while",
                "for", "in", "break", "continue", "return", "true", "false", "nil", "and",
                "or", "not",
            ],
            Lang::Lua => &[
                "and", "break", "do", "else", "elseif", "end", "false", "for", "function",
                "goto", "if", "in", "local", "nil", "not", "or", "repeat", "return", "then",
                "true", "until", "while",
            ],
            Lang::Python => &[
                "def", "class", "return", "if", "elif", "else", "for", "while", "in", "import",
                "from", "as", "with", "try", "except", "finally", "raise", "pass", "break",
                "continue", "lambda", "yield", "global", "nonlocal", "and", "or", "not", "is",
                "None", "True", "False", "async", "await", "del", "assert",
            ],
            Lang::CSharp => &[
                "using", "namespace", "class", "struct", "interface", "enum", "record", "public",
                "private", "protected", "internal", "static", "readonly", "const", "void",
                "new", "return", "if", "else", "for", "foreach", "while", "do", "switch",
                "case", "default", "break", "continue", "try", "catch", "finally", "throw",
                "get", "set", "null", "true", "false", "this", "base", "override", "virtual",
                "abstract", "sealed", "async", "await", "event", "delegate", "where", "out",
                "ref", "in", "params", "var", "is", "as", "typeof", "nameof", "operator",
            ],
            Lang::Plain => &[],
        }
    }

    /// 类型名单独上色（C#/BECF 常见内置类型）。
    fn types(self) -> &'static [&'static str] {
        match self {
            Lang::CSharp => &[
                "int", "uint", "long", "ulong", "short", "ushort", "byte", "sbyte", "float",
                "double", "decimal", "bool", "char", "string", "object", "void",
            ],
            Lang::Becf => &["number", "string", "bool", "vec2", "vec3", "color", "table", "array"],
            _ => &[],
        }
    }

    fn line_comment(self) -> &'static str {
        match self {
            Lang::Becf | Lang::CSharp => "//",
            Lang::Lua => "--",
            Lang::Python => "#",
            Lang::Plain => "",
        }
    }

    fn allows_block_comment(self) -> bool {
        matches!(self, Lang::Becf | Lang::CSharp | Lang::Lua)
    }
}

/// 高亮 token 类别（颜色由界面层决定）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tok {
    Keyword,
    Str,
    Comment,
    Num,
    Type,
    Punct,
}

/// 一段高亮：字符下标左闭右开。
#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub tok: Tok,
}

/// 跨行的词法状态（块注释 / 三引号字符串）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HighlightState {
    pub in_block_comment: bool,
    pub in_string: bool,
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c as u32 > 0x2E80
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c as u32 > 0x2E80
}

/// 单行扫描（跨行状态在 `st` 里延续）。返回按起点排序的 span。
pub fn highlight_line(lang: Lang, text: &str, st: &mut HighlightState) -> Vec<Span> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<Span> = Vec::new();
    let n = chars.len();
    let mut i = 0usize;
    let line_comment = lang.line_comment();

    // 上一行遗留的块注释 / 三引号字符串。
    if st.in_block_comment {
        let mut j = i;
        let mut closed = false;
        while j + 1 < n {
            if chars[j] == '*' && chars[j + 1] == '/' {
                j += 2;
                closed = true;
                break;
            }
            j += 1;
        }
        let end = if closed { j } else { n };
        out.push(Span { start: i, end, tok: Tok::Comment });
        i = end;
        if closed {
            st.in_block_comment = false;
        }
    }
    if st.in_string {
        // 三引号字符串：找收尾的同一引号三连。
        let quote = if lang == Lang::Python { '"' } else { '"' };
        let mut j = i;
        let mut closed = false;
        while j + 2 < n {
            if chars[j] == quote && chars[j + 1] == quote && chars[j + 2] == quote {
                j += 3;
                closed = true;
                break;
            }
            j += 1;
        }
        let end = if closed { j } else { n };
        out.push(Span { start: i, end, tok: Tok::Str });
        i = end;
        if closed {
            st.in_string = false;
        }
    }

    while i < n {
        let c = chars[i];

        // 行注释
        if !line_comment.is_empty() {
            let lc: Vec<char> = line_comment.chars().collect();
            if i + lc.len() <= n && chars[i..i + lc.len()] == lc[..] {
                out.push(Span { start: i, end: n, tok: Tok::Comment });
                i = n;
                break;
            }
        }
        // 块注释 /* */（Lua 是 --[[ ]]）
        if lang.allows_block_comment() {
            let open: Option<(usize, char, char)> = if lang == Lang::Lua {
                if i + 3 < n && chars[i] == '-' && chars[i + 1] == '-' && chars[i + 2] == '[' {
                    Some((3, ']', ']'))
                } else {
                    None
                }
            } else if i + 1 < n && chars[i] == '/' && chars[i + 1] == '*' {
                Some((2, '*', '/'))
            } else {
                None
            };
            if let Some((skip, a, b)) = open {
                let start = i;
                let mut j = i + skip;
                let mut closed = false;
                while j + 1 < n {
                    if chars[j] == a && chars[j + 1] == b {
                        j += 2;
                        closed = true;
                        break;
                    }
                    j += 1;
                }
                let end = if closed { j } else { n };
                out.push(Span { start, end, tok: Tok::Comment });
                i = end;
                if !closed {
                    st.in_block_comment = true;
                }
                continue;
            }
        }
        // Python 字符串前缀 r/b/f/u（含组合）
        let mut prefix_end = i;
        if lang == Lang::Python {
            while prefix_end < n
                && matches!(chars[prefix_end], 'r' | 'b' | 'f' | 'u' | 'R' | 'B' | 'F' | 'U')
                && prefix_end - i < 2
            {
                prefix_end += 1;
            }
        }
        let quote_at = if prefix_end > i && prefix_end < n
            && (chars[prefix_end] == '"' || chars[prefix_end] == '\'')
        {
            prefix_end
        } else {
            i
        };
        if quote_at < n && (chars[quote_at] == '"' || chars[quote_at] == '\'') {
            let quote = chars[quote_at];
            let triple = quote_at + 2 < n && chars[quote_at + 1] == quote && chars[quote_at + 2] == quote;
            let start = i;
            let mut j = quote_at + if triple { 3 } else { 1 };
            let mut closed = false;
            while j < n {
                if triple {
                    if j + 2 < n && chars[j] == quote && chars[j + 1] == quote && chars[j + 2] == quote {
                        j += 3;
                        closed = true;
                        break;
                    }
                } else if chars[j] == '\\' {
                    j += 2;
                    continue;
                } else if chars[j] == quote {
                    j += 1;
                    closed = true;
                    break;
                }
                j += 1;
            }
            let end = j.min(n);
            out.push(Span { start, end, tok: Tok::Str });
            i = end;
            if triple && !closed {
                st.in_string = true;
            }
            continue;
        }
        // 数字
        if c.is_ascii_digit() {
            let start = i;
            let mut j = i;
            if c == '0' && j + 1 < n && (chars[j + 1] == 'x' || chars[j + 1] == 'X') {
                j += 2;
                while j < n && (chars[j].is_ascii_hexdigit() || chars[j] == '_') {
                    j += 1;
                }
            } else {
                while j < n && (chars[j].is_ascii_digit() || chars[j] == '_') {
                    j += 1;
                }
                if j < n && chars[j] == '.' && j + 1 < n && chars[j + 1].is_ascii_digit() {
                    j += 1;
                    while j < n && chars[j].is_ascii_digit() {
                        j += 1;
                    }
                }
                if j < n && (chars[j] == 'e' || chars[j] == 'E') {
                    let mut k = j + 1;
                    if k < n && (chars[k] == '+' || chars[k] == '-') {
                        k += 1;
                    }
                    if k < n && chars[k].is_ascii_digit() {
                        j = k;
                        while j < n && chars[j].is_ascii_digit() {
                            j += 1;
                        }
                    }
                }
            }
            out.push(Span { start, end: j, tok: Tok::Num });
            i = j;
            continue;
        }
        // 标识符 / 关键字 / 类型
        if is_ident_start(c) {
            let start = i;
            let mut j = i + 1;
            while j < n && is_ident_char(chars[j]) {
                j += 1;
            }
            let word: String = chars[start..j].iter().collect();
            let tok = if lang.keywords().iter().any(|k| *k == word) {
                Some(Tok::Keyword)
            } else if lang.types().iter().any(|k| *k == word) {
                Some(Tok::Type)
            } else {
                None
            };
            if let Some(tok) = tok {
                out.push(Span { start, end: j, tok });
            }
            i = j;
            continue;
        }
        // 其它符号按单字符标点上色（括号/运算符），让代码看起来有层次。
        if "(){}[];,.:=+-*/%<>!&|^~?".contains(c) {
            out.push(Span { start: i, end: i + 1, tok: Tok::Punct });
        }
        i += 1;
    }
    out.sort_by_key(|s| s.start);
    out
}

/// 外部脚本导入项目后的落盘结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedScript {
    /// 项目相对路径（正斜杠），可直接写入场景 Script 组件。
    pub rel_path: String,
    /// `lua` / `becf` / `py` / `cs`。
    pub lang: &'static str,
    pub bytes: u64,
    pub source_name: String,
}

/// 把外部真实脚本复制进项目 `scripts/`（或指定的项目相对目标路径）。
///
/// 与模型导入同口径：源文件必须存在、扩展名受支持、目标路径不得越界；
/// 默认不覆盖已有资产。返回的 `rel_path` 是场景唯一应保存的标识。
pub fn import_script(
    project: &Path,
    source: &Path,
    target_rel: Option<&str>,
    overwrite: bool,
) -> Result<ImportedScript, String> {
    let source_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("源脚本路径没有文件名：{}", source.display()))?
        .to_string();
    if !source.is_file() {
        return Err(format!("脚本文件不存在：{}", source.display()));
    }

    let source_ext = source
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let lang = crate::editor_assetdb::script_lang_code(&source_name).ok_or_else(|| {
        format!(
            "不支持的脚本扩展名 .{source_ext}（仅支持 .lua/.becf/.py/.cs）：{}",
            source.display()
        )
    })?;

    let bytes = fs::read(source).map_err(|e| format!("读取脚本失败 {}：{e}", source.display()))?;

    let rel_path = match target_rel {
        Some(target) => {
            let normalized = crate::editor_assetdb::validate_project_rel(target)?;
            let target_ext = Path::new(&normalized)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if target_ext != source_ext {
                return Err(format!(
                    "目标扩展名 .{target_ext} 与源扩展名 .{source_ext} 不一致；拒绝静默改类型"
                ));
            }
            normalized
        }
        None => format!("scripts/{source_name}"),
    };

    let dest = project.join(&rel_path);
    if dest.exists() {
        if !overwrite {
            return Err(format!(
                "脚本资产已存在：{rel_path}（改名后重试，或显式 overwrite=true）"
            ));
        }
        if let (Ok(source_abs), Ok(dest_abs)) = (fs::canonicalize(source), fs::canonicalize(&dest)) {
            if source_abs == dest_abs {
                return Ok(ImportedScript {
                    rel_path,
                    lang,
                    bytes: bytes.len() as u64,
                    source_name,
                });
            }
        }
    }

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建脚本目录失败 {}：{e}", parent.display()))?;
    }
    fs::copy(source, &dest).map_err(|e| {
        format!(
            "复制脚本失败 {} → {}：{e}",
            source.display(),
            dest.display()
        )
    })?;

    Ok(ImportedScript {
        rel_path,
        lang,
        bytes: bytes.len() as u64,
        source_name,
    })
}

/// 文本缓冲区 + 光标 + 滚动。行以 `\n` 分隔，`lines` 至少一行。
#[derive(Clone, Debug)]
pub struct CodeBuffer {
    pub path: Option<PathBuf>,
    pub lines: Vec<String>,
    pub cursor_line: usize,
    pub cursor_col: usize,
    /// 顶部可见行（绘制用）。
    pub scroll: usize,
    pub dirty: bool,
    /// 原文件是否 CRLF（保存时保持原格式，外部 IDE 不产生整文件 diff）。
    crlf: bool,
}

impl CodeBuffer {
    pub fn open(path: &Path) -> std::io::Result<CodeBuffer> {
        let raw = std::fs::read_to_string(path)?;
        let crlf = raw.contains("\r\n");
        let text = raw.replace("\r\n", "\n").replace('\r', "\n");
        Ok(CodeBuffer::from_text(Some(path.to_path_buf()), &text).with_crlf(crlf))
    }

    fn with_crlf(mut self, crlf: bool) -> Self {
        self.crlf = crlf;
        self
    }

    pub fn from_text(path: Option<PathBuf>, text: &str) -> CodeBuffer {
        let mut lines: Vec<String> = text.split('\n').map(|s| s.to_string()).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        let crlf = text.contains("\r\n");
        CodeBuffer {
            path,
            lines,
            cursor_line: 0,
            cursor_col: 0,
            scroll: 0,
            dirty: false,
            crlf,
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn lang(&self) -> Lang {
        match &self.path {
            Some(p) => Lang::from_path(&p.to_string_lossy()),
            None => Lang::Plain,
        }
    }

    pub fn save(&mut self) -> std::io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "没有文件路径",
            ));
        };
        let mut body = self.text();
        if self.crlf {
            body = body.replace('\n', "\r\n");
        }
        std::fs::write(&path, body)?;
        self.dirty = false;
        Ok(())
    }

    pub fn total_lines(&self) -> usize {
        self.lines.len()
    }

    /// 1-based（行, 列），供 C# 预检查/状态栏显示。
    pub fn line_col(&self) -> (usize, usize) {
        (self.cursor_line + 1, self.cursor_col + 1)
    }

    pub fn set_cursor(&mut self, line: usize, col: usize) {
        self.cursor_line = line.min(self.lines.len().saturating_sub(1));
        let max = self.lines[self.cursor_line].chars().count();
        self.cursor_col = col.min(max);
    }

    pub fn insert_char(&mut self, ch: char) {
        let line = &mut self.lines[self.cursor_line];
        let byte = char_to_byte(line, self.cursor_col);
        line.insert(byte, ch);
        self.cursor_col += 1;
        self.dirty = true;
    }

    pub fn insert_str(&mut self, s: &str) {
        for ch in s.chars() {
            self.insert_char(ch);
        }
    }

    pub fn insert_newline(&mut self) {
        let line = &mut self.lines[self.cursor_line];
        let byte = char_to_byte(line, self.cursor_col);
        let tail = line.split_off(byte);
        self.lines.insert(self.cursor_line + 1, tail);
        self.cursor_line += 1;
        self.cursor_col = 0;
        self.dirty = true;
    }

    pub fn backspace(&mut self) {
        if self.cursor_col > 0 {
            let line = &mut self.lines[self.cursor_line];
            let end = char_to_byte(line, self.cursor_col);
            let start = char_to_byte(line, self.cursor_col - 1);
            line.replace_range(start..end, "");
            self.cursor_col -= 1;
            self.dirty = true;
        } else if self.cursor_line > 0 {
            let cur = self.lines.remove(self.cursor_line);
            self.cursor_line -= 1;
            let prev_len = self.lines[self.cursor_line].chars().count();
            self.lines[self.cursor_line].push_str(&cur);
            self.cursor_col = prev_len;
            self.dirty = true;
        }
    }

    pub fn delete_forward(&mut self) {
        let len = self.lines[self.cursor_line].chars().count();
        if self.cursor_col < len {
            let line = &mut self.lines[self.cursor_line];
            let start = char_to_byte(line, self.cursor_col);
            let end = char_to_byte(line, self.cursor_col + 1);
            line.replace_range(start..end, "");
            self.dirty = true;
        } else if self.cursor_line + 1 < self.lines.len() {
            let next = self.lines.remove(self.cursor_line + 1);
            self.lines[self.cursor_line].push_str(&next);
            self.dirty = true;
        }
    }

    pub fn move_left(&mut self) {
        if self.cursor_col > 0 {
            self.cursor_col -= 1;
        } else if self.cursor_line > 0 {
            self.cursor_line -= 1;
            self.cursor_col = self.lines[self.cursor_line].chars().count();
        }
    }

    pub fn move_right(&mut self) {
        let len = self.lines[self.cursor_line].chars().count();
        if self.cursor_col < len {
            self.cursor_col += 1;
        } else if self.cursor_line + 1 < self.lines.len() {
            self.cursor_line += 1;
            self.cursor_col = 0;
        }
    }

    pub fn move_up(&mut self) {
        if self.cursor_line > 0 {
            self.cursor_line -= 1;
            let max = self.lines[self.cursor_line].chars().count();
            self.cursor_col = self.cursor_col.min(max);
        }
    }

    pub fn move_down(&mut self) {
        if self.cursor_line + 1 < self.lines.len() {
            self.cursor_line += 1;
            let max = self.lines[self.cursor_line].chars().count();
            self.cursor_col = self.cursor_col.min(max);
        }
    }

    pub fn home(&mut self) {
        self.cursor_col = 0;
    }

    pub fn end(&mut self) {
        self.cursor_col = self.lines[self.cursor_line].chars().count();
    }

    pub fn page_up(&mut self, view_h: usize) {
        let step = view_h.max(1);
        self.cursor_line = self.cursor_line.saturating_sub(step);
        let max = self.lines[self.cursor_line].chars().count();
        self.cursor_col = self.cursor_col.min(max);
        self.scroll = self.scroll.saturating_sub(step);
    }

    pub fn page_down(&mut self, view_h: usize) {
        let step = view_h.max(1);
        self.cursor_line = (self.cursor_line + step).min(self.lines.len() - 1);
        let max = self.lines[self.cursor_line].chars().count();
        self.cursor_col = self.cursor_col.min(max);
        self.scroll += step;
        self.ensure_cursor_visible(view_h);
    }

    pub fn ensure_cursor_visible(&mut self, view_h: usize) {
        let view_h = view_h.max(1);
        if self.cursor_line < self.scroll {
            self.scroll = self.cursor_line;
        } else if self.cursor_line >= self.scroll + view_h {
            self.scroll = self.cursor_line + 1 - view_h;
        }
    }

    pub fn status_text(&self) -> String {
        let (line, col) = self.line_col();
        format!(
            "{}  行 {}, 列 {}  |  {}",
            self.lang().display_name(),
            line,
            col,
            if self.dirty { "已修改" } else { "已保存" }
        )
    }
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("editor-script-tests")
            .join(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tmp_file(name: &str, body: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = tmp_dir(&format!("files-{}-{unique}", std::process::id()));
        let p = dir.join(name);
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        p
    }

    #[test]
    fn roundtrip_open_edit_save() {
        let p = tmp_file("a.becf", "// 中文注释\nfn main() {\n  var x = 1\n}\n");
        let mut buf = CodeBuffer::open(&p).unwrap();
        assert_eq!(buf.lang(), Lang::Becf);
        buf.set_cursor(2, 2);
        buf.insert_str("hello ");
        assert!(buf.dirty);
        buf.save().unwrap();
        let again = CodeBuffer::open(&p).unwrap();
        assert!(again.text().contains("  hello var x = 1"));
        assert!(!again.dirty);
    }

    #[test]
    fn crlf_preserved() {
        let p = tmp_file("crlf.lua", "a\r\nb\r\n");
        let mut buf = CodeBuffer::open(&p).unwrap();
        assert_eq!(buf.total_lines(), 3);
        buf.set_cursor(0, 1);
        buf.insert_char('X');
        buf.save().unwrap();
        let raw = std::fs::read_to_string(&p).unwrap();
        assert!(raw.contains("aX\r\nb\r\n"));
    }

    #[test]
    fn highlight_cs() {
        let mut st = HighlightState::default();
        let spans = highlight_line(Lang::CSharp, "int a = 42; // ok", &mut st);
        assert!(spans.iter().any(|s| s.tok == Tok::Type && s.start == 0));
        assert!(spans.iter().any(|s| s.tok == Tok::Num));
        assert!(spans.iter().any(|s| s.tok == Tok::Comment && s.end == 17));
    }

    #[test]
    fn highlight_lua() {
        let mut st = HighlightState::default();
        let spans = highlight_line(Lang::Lua, "local s = \"hi\" -- c", &mut st);
        assert!(spans.iter().any(|s| s.tok == Tok::Keyword));
        assert!(spans.iter().any(|s| s.tok == Tok::Str));
        assert!(spans.iter().any(|s| s.tok == Tok::Comment));
    }

    #[test]
    fn highlight_python_and_block_comment() {
        let mut st = HighlightState::default();
        let a = highlight_line(Lang::Python, "def f():  # c", &mut st);
        assert!(a.iter().any(|s| s.tok == Tok::Keyword));
        assert!(a.iter().any(|s| s.tok == Tok::Comment));

        let mut st = HighlightState::default();
        let _ = highlight_line(Lang::CSharp, "/* start", &mut st);
        assert!(st.in_block_comment);
        let b = highlight_line(Lang::CSharp, "still */ int x;", &mut st);
        assert!(!st.in_block_comment);
        assert!(b.iter().any(|s| s.tok == Tok::Comment && s.start == 0));
        assert!(b.iter().any(|s| s.tok == Tok::Type));
    }

    #[test]
    fn highlight_python_triple_string() {
        let mut st = HighlightState::default();
        let _ = highlight_line(Lang::Python, "s = \"\"\"abc", &mut st);
        assert!(st.in_string);
        let b = highlight_line(Lang::Python, "def still string\"\"\"", &mut st);
        assert!(!st.in_string);
        assert_eq!(b[0].tok, Tok::Str);
    }

    #[test]
    fn cursor_edges() {
        let mut buf = CodeBuffer::from_text(None, "ab\n\ncd");
        buf.set_cursor(0, 0);
        buf.backspace();
        assert_eq!((buf.cursor_line, buf.cursor_col), (0, 0));
        buf.set_cursor(0, 2);
        buf.delete_forward(); // 合并下一行
        assert_eq!(buf.total_lines(), 2);
        assert_eq!(buf.lines[0], "ab");
        buf.set_cursor(0, 0);
        buf.move_left();
        assert_eq!(buf.cursor_col, 0);
        buf.move_right();
        assert_eq!(buf.cursor_col, 1);
        assert_eq!(buf.line_col(), (1, 2));
    }

    #[test]
    fn ensure_visible() {
        let text = (0..50).map(|i| format!("l{i}")).collect::<Vec<_>>().join("\n");
        let mut buf = CodeBuffer::from_text(None, &text);
        buf.set_cursor(20, 0);
        buf.ensure_cursor_visible(10);
        assert_eq!(buf.scroll, 11);
        buf.set_cursor(1, 0);
        buf.ensure_cursor_visible(10);
        assert_eq!(buf.scroll, 1);
    }

    #[test]
    fn import_cs_then_resolve_from_project() {
        let root = tmp_dir("import-cs");
        let source = root.join("plane.cs");
        std::fs::write(&source, "using UnityEngine;\nclass Plane : MonoBehaviour {}\n").unwrap();
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();

        let imported = import_script(&project, &source, None, false).expect("导入真实 .cs");
        assert_eq!(imported.rel_path, "scripts/plane.cs");
        assert_eq!(imported.lang, "cs");
        assert_eq!(imported.bytes, source.metadata().unwrap().len());

        let copied = project.join("scripts/plane.cs");
        assert!(copied.is_file());
        assert_eq!(std::fs::read(&copied).unwrap(), std::fs::read(&source).unwrap());

        let (rel, lang) = crate::editor_assetdb::resolve_script(&project, "scripts/plane.cs")
            .expect("导入后可解析");
        assert_eq!(rel, "scripts/plane.cs");
        assert_eq!(lang, "cs");

        let duplicate = import_script(&project, &source, None, false);
        assert!(duplicate.is_err(), "默认不得覆盖已有脚本");
        let overwritten = import_script(&project, &source, None, true).expect("显式覆盖");
        assert_eq!(overwritten.rel_path, "scripts/plane.cs");
    }

    #[test]
    fn import_script_rejects_missing_bad_extension_and_escape() {
        let root = tmp_dir("import-invalid");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();

        let missing = root.join("missing.cs");
        assert!(import_script(&project, &missing, None, false).is_err());

        let bad = root.join("plane.txt");
        std::fs::write(&bad, "x").unwrap();
        assert!(import_script(&project, &bad, None, false).is_err());

        let cs = root.join("plane.cs");
        std::fs::write(&cs, "class Plane {}\n").unwrap();
        let escape = import_script(&project, &cs, Some("../outside.cs"), false);
        assert!(escape.is_err(), "越界目标必须失败");

        let mismatch = import_script(&project, &cs, Some("scripts/plane.lua"), false);
        assert!(mismatch.is_err(), "目标扩展名不一致必须失败");
    }
}
