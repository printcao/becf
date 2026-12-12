//! 内嵌脚本调用（F 线 · 第 12 轮）：BECF 里写 `lua("return 1+2")` / `python("return 1+2")`，
//! 值在 BECF ↔ Lua ↔ Python 之间按浅转换桥接。
//!
//! 契约（用户口径 2026-12-09，改动须先报备）：
//! * 参数是字符串字面量（支持多行原始字符串），返回值回到 BECF 表达式位置；
//! * 同一进程、同一个 Host/黑板；仅 2D 能力（RENDER_2D / PHYSICS_2D / UI / NET / CONFIG /
//!   SAVE / AI_DECIDE），命中 3D 宿主函数必须**运行期**拒绝；
//! * 单次调用有时间预算（默认 50ms），超时=错误，不许静默；
//! * 异常必须带「BECF 文件:行 + 内嵌语言行」双坐标；
//! * 后端不可用（Python 未装 / Lua 未启用）返回明确的 Unsupported，禁止假装执行。
//!
//! 归属：本文件由「内嵌调用语法」线独占；`backend.rs` / `lib.rs` 由主控独占。

use crate::vm::Value;

/// 内嵌语言。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbedLang {
    Lua,
    Python,
}

impl EmbedLang {
    pub fn parse(name: &str) -> Option<EmbedLang> {
        match name.trim().to_ascii_lowercase().as_str() {
            "lua" => Some(EmbedLang::Lua),
            "python" | "py" => Some(EmbedLang::Python),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            EmbedLang::Lua => "lua",
            EmbedLang::Python => "python",
        }
    }
}

/// 内嵌片段允许的宿主能力位（只有 2D；3D 一律运行期拒绝）。
pub mod allow {
    pub const RENDER_2D: u32 = 1 << 0;
    pub const PHYSICS_2D: u32 = 1 << 1;
    pub const UI: u32 = 1 << 2;
    pub const NET: u32 = 1 << 3;
    pub const CONFIG: u32 = 1 << 4;
    pub const SAVE: u32 = 1 << 5;
    pub const AI_DECIDE: u32 = 1 << 6;
    /// 内嵌片段的全部许可位。
    pub const ALL: u32 = RENDER_2D | PHYSICS_2D | UI | NET | CONFIG | SAVE | AI_DECIDE;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmbedErrorKind {
    /// 后端没接（Python 未装 / Lua 未启用）。
    Unsupported,
    /// 片段里调了 3D 宿主函数（运行期拒绝，不是静态检查）。
    Dim3Rejected,
    /// 超时（默认 50ms 预算）。
    Timeout,
    /// 语法/运行期错误（`line` 是内嵌语言的行号）。
    Runtime,
}

/// 内嵌调用错误：`lang_line` 为内嵌语言的行号，BECF 侧的文件:行由 VM 补上。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbedError {
    pub lang: EmbedLang,
    pub kind: EmbedErrorKind,
    pub lang_line: u32,
    pub msg: String,
}

impl EmbedError {
    pub fn new(lang: EmbedLang, kind: EmbedErrorKind, lang_line: u32, msg: impl Into<String>) -> Self {
        EmbedError {
            lang,
            kind,
            lang_line,
            msg: msg.into(),
        }
    }

    pub fn unsupported(lang: EmbedLang, msg: impl Into<String>) -> Self {
        EmbedError::new(lang, EmbedErrorKind::Unsupported, 0, msg)
    }
}

/// 后端实现这个 trait，VM 通过 [`open`] 拿到它执行片段。
///
/// 约定：`eval` 的返回值只允许 Nil/Num/Str/Bool/Arr/Map（浅转换，函数不跨语言）；
/// `exec` 只求副作用。
pub trait EmbedEval {
    fn lang(&self) -> EmbedLang;

    /// 求一个表达式的值（片段的最后一个表达式结果）。
    fn eval(&mut self, source: &str, budget_ms: u32) -> Result<Value, EmbedError>;

    /// 只执行，丢弃结果。
    fn exec(&mut self, source: &str, budget_ms: u32) -> Result<(), EmbedError>;

    /// 运行期 3D 拒绝：后端在自己的宿主分派里必须调用这个判定。
    fn host_allowed(&self, host_fn_name: &str) -> bool {
        // 静态清单里被判为 3D 名字的一律拒；其余按 2D 白名单走。
        !crate::backend::is_3d_node_kind(host_fn_name)
    }
}

/// 打开某语言的内嵌执行器；没接上就返回 `None`（VM 映射成 Unsupported）。
pub fn open(lang: EmbedLang) -> Option<Box<dyn EmbedEval>> {
    match lang {
        EmbedLang::Lua => crate::lua_exec::embed_eval(),
        EmbedLang::Python => crate::pyhost::embed_eval(),
    }
}

/// 把当前 BECF Host 注入对应语言的线程局部桥接，闭包结束后恢复。
/// Lua 与 Python 各自维护线程局部指针，这里按语言分派（E 线 `pyhost::with_embed_host`）。
pub fn with_embed_host<R>(
    lang: EmbedLang,
    host: &mut dyn crate::vm::Host,
    f: impl FnOnce() -> R,
) -> R {
    match lang {
        EmbedLang::Lua => crate::lua_exec::with_embed_host(host, f),
        EmbedLang::Python => crate::pyhost::with_embed_host(host, f),
    }
}

/// VM 调用内嵌片段的统一入口：打开后端 → 注入同一个 Host/黑板 → 按语句/表达式走 exec/eval。
///
/// * `as_stmt=true`：语句形式，只求副作用，返回 [`Value::Nil`]；
/// * `as_stmt=false`：表达式形式，返回片段结果（已做浅转换）。
///
/// 后端不可用（`open` 返回 None）时返回 [`EmbedErrorKind::Unsupported`]，绝不假装执行。
pub fn invoke(
    lang: EmbedLang,
    source: &str,
    budget_ms: u32,
    as_stmt: bool,
    host: &mut dyn crate::vm::Host,
) -> Result<Value, EmbedError> {
    let mut evaluator = open(lang).ok_or_else(|| {
        EmbedError::unsupported(
            lang,
            format!(
                "{} 内嵌后端不可用（运行时未启用/未安装），未执行任何代码",
                lang.name()
            ),
        )
    })?;
    with_embed_host(lang, host, || {
        if as_stmt {
            evaluator.exec(source, budget_ms).map(|_| Value::Nil)
        } else {
            evaluator.eval(source, budget_ms)
        }
    })
}

/// 默认时间预算（毫秒）。
pub const DEFAULT_BUDGET_MS: u32 = 50;

/// 把内嵌错误格式化为「BECF 文件:行 ← 内嵌语言:行: 详情」双坐标文本。
/// `becf_line` 来自 parser AST 调用 span（经 compiler positions）；
/// `e.lang_line` 来自 Lua/Python 自身报错（为 0 时省略内嵌行号）。
pub fn format_dual_error(file: &str, becf_line: u32, e: &EmbedError) -> String {
    let lang = e.lang.name();
    let inner = if e.lang_line > 0 {
        format!("{lang}:{}", e.lang_line)
    } else {
        lang.to_string()
    };
    let kind = match e.kind {
        EmbedErrorKind::Unsupported => "Unsupported",
        EmbedErrorKind::Dim3Rejected => "Dim3Rejected",
        EmbedErrorKind::Timeout => "Timeout",
        EmbedErrorKind::Runtime => "Runtime",
    };
    format!("[{kind}] {file}:{becf_line} ← {inner}: {}", e.msg)
}
