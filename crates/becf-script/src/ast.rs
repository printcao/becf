//! 语法树。
//!
//! v0.2 新增：数组/字典字面量、下标与字段访问、C 风格 `for` 与 `for-in`、
//! `break`/`continue`、无括号宿主语句（私有语句）。

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UnOp {
    Neg,
    Not,
}

#[derive(Clone, Debug)]
pub enum Expr {
    Num(f64),
    Str(String),
    Bool(bool),
    Nil,
    Ident(String),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    /// 直接按名字调用：`f(a, b)`。名字在编译期解析为脚本函数 / 宿主函数 / 变量值。
    /// 第三个字段是调用左括号 `(` 所在的真实行号（parser 词法位置），
    /// 供 `lua(...)`/`python(...)` 内嵌错误拼「BECF 文件:行」双坐标。
    Call(String, Vec<Expr>, u32),
    /// 间接调用：`a.b(x)`、`arr[0](y)`、`get_fn()(z)`。
    CallIndirect(Box<Expr>, Vec<Expr>),
    /// 下标读：`a[i]`、`d["k"]`。
    Index(Box<Expr>, Box<Expr>),
    /// 字段读：`obj.field`（语法糖，等价于 `obj["field"]`）。
    Field(Box<Expr>, String),
    /// 数组字面量：`[1, 2, 3]`。
    Array(Vec<Expr>),
    /// 字典字面量：`{ "k": v, k2: v2 }`，每项为 (键表达式, 值表达式)。
    Dict(Vec<(Expr, Expr)>),
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Var {
        name: String,
        init: Option<Expr>,
        line: u32,
        col: u32,
    },
    /// 赋值目标可以是变量、下标 `a[i]` 或字段 `obj.field`。
    Assign {
        target: Expr,
        value: Expr,
        line: u32,
        col: u32,
    },
    If {
        cond: Expr,
        then_body: Vec<Stmt>,
        else_body: Vec<Stmt>,
        line: u32,
        col: u32,
    },
    While {
        cond: Expr,
        body: Vec<Stmt>,
        line: u32,
        col: u32,
    },
    /// C 风格 for：`for (init; cond; step) { }`。
    /// init/step 都是语句形态（`var i=0`、`i=i+1`、`i++` 暂不支持自增）。
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        step: Option<Box<Stmt>>,
        body: Vec<Stmt>,
        line: u32,
        col: u32,
    },
    /// 遍历：`for x in arr { }`。
    ForIn {
        var: String,
        iter: Expr,
        body: Vec<Stmt>,
        line: u32,
        col: u32,
    },
    Break {
        line: u32,
        col: u32,
    },
    Continue {
        line: u32,
        col: u32,
    },
    Return {
        value: Option<Expr>,
        line: u32,
        col: u32,
    },
    Expr {
        expr: Expr,
        line: u32,
        col: u32,
    },
    /// 无括号宿主语句：`node_move 1, 2, 3;`（私有语句分派入口）。
    /// 与 `node_move(1, 2, 3);` 走同一条 Host 分派路径，仅语法形态不同。
    HostStmt {
        name: String,
        args: Vec<Expr>,
        line: u32,
        col: u32,
    },
}

#[derive(Clone, Debug)]
pub struct FuncDecl {
    pub name: String,
    pub params: Vec<String>,
    pub body: Vec<Stmt>,
    pub line: u32,
}

#[derive(Clone, Debug)]
pub struct EventDecl {
    pub name: String,
    pub params: Vec<String>,
    pub body: Vec<Stmt>,
    pub line: u32,
}

/// `from dr.terrain import height_at as h` 中的单个具名导入。
#[derive(Clone, Debug, Default)]
pub struct ImportSymbol {
    /// 本地绑定名（`as` 之后；无别名时等于 canonical）。
    pub local: String,
    /// 库内导出符号的真实名字。
    pub canonical: String,
}

/// 导入声明。支持三种形态：
/// - 字符串整库：`import "dr.terrain"`（`symbols` 为空、`namespace` 为 None）；
/// - 具名导入：`from dr.terrain import a, b as c`（`symbols` 非空）；
/// - 整库别名：`import dr.terrain as T`（`namespace = Some("T")`）。
#[derive(Clone, Debug, Default)]
pub struct ImportDecl {
    /// 原始模块说明，例如 `dr.terrain@1`。
    pub spec: String,
    pub name: String,
    pub version: Option<String>,
    pub line: u32,
    pub col: u32,
    /// 具名导入列表；为空表示整库导入。
    pub symbols: Vec<ImportSymbol>,
    /// `import dr.x as T` 的本地命名空间名。
    pub namespace: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportKind {
    Func,
    Let,
}

/// `export func foo(...)` / `export let bar = ...`。
#[derive(Clone, Debug)]
pub struct ExportDecl {
    pub name: String,
    pub kind: ExportKind,
    pub line: u32,
    pub col: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Module {
    pub globals: Vec<Stmt>,
    pub funcs: Vec<FuncDecl>,
    pub events: Vec<EventDecl>,
    pub imports: Vec<ImportDecl>,
    pub exports: Vec<ExportDecl>,
}
