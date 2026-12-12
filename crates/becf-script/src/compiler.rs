//! 字节码编译器：AST → 指令序列。
//!
//! 设计取舍（刻意保持简单）：
//! * 数值统一 f64，字符串不参与算术时按拼接处理；
//! * 变量不声明也可赋值（隐式全局），方便热重载与关卡脚本快速迭代；
//! * 函数独立 code 段，VM 用递归执行，深度受限；
//! * v0.2：数组/字典/下标/字段、for 循环与 break/continue、
//!   一等函数（脚本函数值 / 宿主函数值）、无括号宿主语句；
//! * 每条指令记录源码位置（行/列），运行时错误可定位。

use crate::ast::*;
use crate::lexer;
use crate::parser;
use crate::vm::{Builtin, Value};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
pub enum Op {
    Const(u16),
    Nil,
    True,
    False,
    LoadGlobal(u16),
    StoreGlobal(u16),
    LoadLocal(u16),
    StoreLocal(u16),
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
    Neg,
    Not,
    Jump(u32),
    JumpFalse(u32),
    /// 栈顶为假则跳转，**保留栈顶值**（`a && b` 短路 + 值语义）。
    JumpFalsePeek(u32),
    /// 栈顶为真则跳转，**保留栈顶值**（`a || b` 短路 + 值语义）。
    JumpTruePeek(u32),
    Call(u16, u8),
    CallHost(u16, u8),
    CallHostStmt(u16, u8),
    /// 内嵌脚本调用：`lang` 0=lua / 1=python；`argc` 参数个数；
    /// `as_stmt` 1=语句形式（只求副作用，不压返回值），0=表达式形式（压一个返回值）。
    /// 参数已在栈上（字符串字面量/变量求值结果），BECF 行号取本指令 positions。
    EmbedCall(u8, u8, u8),
    /// 调用栈顶的可调用值：参数在其下方。
    CallValue(u8),
    Return,
    Pop,
    ArrayLit(u16),
    MapLit(u16),
    IndexGet,
    IndexSet,
    Len,
    ArrPush,
    ArrPop,
    MapHas,
    MapKeys,
}

#[derive(Clone, Debug)]
pub struct FuncProto {
    pub name: String,
    pub params: u8,
    pub locals: u16,
    pub code: Vec<Op>,
    /// 与 `code` 等长的源码位置表（行, 列）。
    pub positions: Vec<(u32, u32)>,
}

/// 顶层语句合成的初始化函数名。库里每个库各有一个同名函数，
/// 合并时按库名加后缀去重（见 `merge_loaded_library`）。
pub const INIT_FN_NAME: &str = "__init";

#[derive(Clone, Debug)]
pub struct Program {
    pub consts: Vec<Value>,
    pub globals: Vec<String>,
    pub funcs: Vec<FuncProto>,
    pub events: HashMap<String, usize>,
    pub init: Option<usize>,
    /// 导入库的顶层初始化函数 ID；VM 在主 `init` 前依次执行。
    pub library_inits: Vec<usize>,
    pub host_names: Vec<String>,
    /// 源文件名（内嵌双坐标错误的 BECF 文件段）；空串表示未提供，VM 显示 `<unnamed>`。
    pub source_name: String,
}

impl Program {
    /// 是否声明了指定事件（供多后端运行时判断是否投递）。
    pub fn has_event(&self, name: &str) -> bool {
        self.events.contains_key(name)
    }

    /// 设置源文件名（链式）。引擎/测试在编译后调用；`compile` 默认空串。
    pub fn with_source_name(mut self, name: impl Into<String>) -> Self {
        self.source_name = name.into();
        self
    }
}

#[derive(Debug)]
pub struct ScriptError {
    pub line: u32,
    pub col: u32,
    pub msg: String,
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "第 {} 行第 {} 列: {}", self.line, self.col, self.msg)
    }
}

#[derive(Clone, Debug)]
pub struct ExportSymbol {
    pub name: String,
    pub kind: crate::ast::ExportKind,
    pub line: u32,
    pub col: u32,
    pub index: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct CompiledModule {
    pub program: Program,
    pub exports: Vec<ExportSymbol>,
    pub imports: Vec<crate::ast::ImportDecl>,
}

/// 编译选项。`resolver` 为 None 时只允许无 import 的单文件编译（旧行为）。
pub struct CompileOptions<'a> {
    pub source_name: String,
    pub known_hosts: &'a [&'a str],
    pub resolver: Option<&'a mut dyn crate::library::LibraryResolver>,
    pub strict_unknown_calls: bool,
    pub library_name: Option<String>,
    pub library_version: Option<String>,
    pub library_abi: Option<u32>,
    pub strip: bool,
}

impl<'a> CompileOptions<'a> {
    pub fn new(source_name: impl Into<String>) -> Self {
        Self {
            source_name: source_name.into(),
            known_hosts: &[],
            resolver: None,
            strict_unknown_calls: false,
            library_name: None,
            library_version: None,
            library_abi: None,
            strip: false,
        }
    }

    pub fn library(
        name: impl Into<String>,
        version: impl Into<String>,
        source_name: impl Into<String>,
        abi: u32,
    ) -> Self {
        Self {
            source_name: source_name.into(),
            known_hosts: &[],
            resolver: None,
            strict_unknown_calls: true,
            library_name: Some(name.into()),
            library_version: Some(version.into()),
            library_abi: Some(abi),
            strip: false,
        }
    }
}

struct Compiler {
    consts: Vec<Value>,
    funcs: Vec<FuncProto>,
    func_map: HashMap<String, usize>,
    host_names: Vec<String>,
    host_map: HashMap<String, usize>,
    globals: Vec<String>,
    global_map: HashMap<String, usize>,
    // 当前函数的编译状态
    code: Vec<Op>,
    positions: Vec<(u32, u32)>,
    locals: HashMap<String, usize>,
    local_count: usize,
    /// 当前体是否拥有独立局部作用域（fn / on 为 true，顶层为 false）
    local_scope: bool,
    cur_line: u32,
    cur_col: u32,
    /// 循环跳转补丁栈：每个循环一对 (break 补丁点, continue 补丁点)。
    loop_breaks: Vec<Vec<usize>>,
    loop_continues: Vec<Vec<usize>>,
    /// 已合并的导入库初始化函数 ID（按依赖顺序）。
    library_inits: Vec<usize>,
    /// 已登记的宿主名；strict 模式下未知调用直接编译报错。
    known_hosts: HashSet<String>,
    /// 已合并过的库（`name@version`）——避免同一库被内联路径重复合并。
    merged_libs: HashSet<String>,
    /// 已合并函数的规范签名（名字 → 签名），用于识别"同一函数的内联副本"。
    func_sigs: HashMap<String, String>,
    strict_unknown_calls: bool,
    source_name: String,
    /// `from dr.x import a as b` 的本地名 b -> 库内规范名 a。
    import_aliases: HashMap<String, String>,
    /// `import dr.x as T` 的命名空间本地名集合（调用 `T.foo()` 时特判为库函数）。
    import_namespaces: HashSet<String>,
}

pub fn compile(src: &str) -> Result<Program, Vec<ScriptError>> {
    compile_with_hosts(src, &[])
}

/// 同 [`compile`]，但预先登记引擎已知宿主函数名。
///
/// 用途：`var f = add_score;` 这种"取宿主函数值"的写法，编译器在值位置
/// 无法从调用点预扫描到名字，需要引擎把 [`crate::Host::known_names`] 传进来。
pub fn compile_with_hosts(
    src: &str,
    known_hosts: &[&str],
) -> Result<Program, Vec<ScriptError>> {
    let opts = CompileOptions {
        source_name: String::new(),
        known_hosts,
        resolver: None,
        strict_unknown_calls: false,
        library_name: None,
        library_version: None,
        library_abi: None,
        strip: false,
    };
    compile_with_options(src, opts).map(|m| m.program)
}

/// 编译库源码。库内 `import` 由 `opts.resolver` 递归解析。
pub fn compile_library_source(
    src: &str,
    opts: CompileOptions<'_>,
) -> Result<CompiledModule, Vec<ScriptError>> {
    compile_with_options(src, opts)
}

/// 带库解析、导出符号和严格未知调用检查的编译入口。
pub fn compile_with_options(
    src: &str,
    opts: CompileOptions<'_>,
) -> Result<CompiledModule, Vec<ScriptError>> {
    let file = opts.source_name.clone();
    compile_with_options_inner(src, opts).map_err(|mut errs| {
        for e in &mut errs {
            let prefix = format!("{file}:{}:{}:", e.line, e.col);
            if !file.is_empty() && !e.msg.starts_with(&prefix) {
                e.msg = format!("{file}:{}:{}: {}", e.line, e.col, e.msg);
            }
        }
        errs
    })
}

fn compile_with_options_inner(
    src: &str,
    mut opts: CompileOptions<'_>,
) -> Result<CompiledModule, Vec<ScriptError>> {
    let toks = match lexer::lex(src) {
        Ok(t) => t,
        Err(e) => {
            return Err(vec![ScriptError {
                line: e.line,
                col: e.col,
                msg: e.msg,
            }])
        }
    };
    let module = match parser::parse(toks) {
        Ok(m) => m,
        Err(e) => {
            return Err(vec![ScriptError {
                line: e.line,
                col: e.col,
                msg: e.msg,
            }])
        }
    };

    if let Err(e) = crate::library::check_duplicate_exports(&opts.source_name, &module) {
        return Err(vec![ScriptError {
            line: e.line,
            col: e.col,
            msg: e.msg,
        }]);
    }

    let mut c = Compiler {
        consts: Vec::new(),
        funcs: Vec::new(),
        func_map: HashMap::new(),
        host_names: Vec::new(),
        host_map: HashMap::new(),
        globals: Vec::new(),
        global_map: HashMap::new(),
        code: Vec::new(),
        positions: Vec::new(),
        locals: HashMap::new(),
        local_count: 0,
        local_scope: false,
        cur_line: 0,
        cur_col: 0,
        loop_breaks: Vec::new(),
        loop_continues: Vec::new(),
        library_inits: Vec::new(),
        known_hosts: opts.known_hosts.iter().map(|s| s.to_string()).collect(),
        merged_libs: HashSet::new(),
        func_sigs: HashMap::new(),
        strict_unknown_calls: opts.strict_unknown_calls,
        source_name: opts.source_name.clone(),
        import_aliases: HashMap::new(),
        import_namespaces: HashSet::new(),
    };

    // 预登记引擎已知宿主名（值位置取 HostFn 用）。
    for h in opts.known_hosts {
        c.host_idx(h);
    }

    // 0. 编译期跨库解析与字节码合并。循环依赖/ABI/缺库均在此处带 file:line 报错。
    if let Some(resolver) = opts.resolver.as_deref_mut() {
        let mut active = Vec::new();
        if let Some(name) = &opts.library_name {
            active.push(name.clone());
        }
        c.merge_imports(&module.imports, resolver, &mut active)?;
    }

    // 1. 先登记所有函数名与事件名，支持互相调用和递归
    for f in &module.funcs {
        if c.func_map.contains_key(&f.name) {
            return Err(vec![ScriptError {
                line: f.line,
                col: 0,
                msg: format!("函数 {} 重复定义", f.name),
            }]);
        }
        let id = c.funcs.len();
        c.func_map.insert(f.name.clone(), id);
        c.funcs.push(FuncProto {
            name: f.name.clone(),
            params: f.params.len() as u8,
            locals: 0,
            code: Vec::new(),
            positions: Vec::new(),
        });
    }

    // 2. 预扫描所有直接调用名（非脚本函数），登记为宿主名。
    //    这样 `var f = add_score;` 这类"函数值"上下文也能识别宿主函数。
    for s in &module.globals {
        c.collect_hosts_stmt(s);
    }
    for f in &module.funcs {
        for s in &f.body {
            c.collect_hosts_stmt(s);
        }
    }
    for e in &module.events {
        for s in &e.body {
            c.collect_hosts_stmt(s);
        }
    }

    // 3. 顶层语句 → __init（全局作用域）
    let mut init = None;
    if !module.globals.is_empty() {
        let id = c.funcs.len();
        c.funcs.push(FuncProto {
            name: "__init".into(),
            params: 0,
            locals: 0,
            code: Vec::new(),
            positions: Vec::new(),
        });
        c.push_func_body(id, &[], &module.globals, false)?;
        init = Some(id);
    }

    // 4. 普通函数
    for f in &module.funcs {
        let id = c.func_map[&f.name];
        c.push_func_body(id, &f.params, &f.body, true)?;
    }

    // 5. 事件
    let mut events = HashMap::new();
    for e in &module.events {
        let id = c.funcs.len();
        let fname = format!("on:{}", e.name);
        c.funcs.push(FuncProto {
            name: fname,
            params: e.params.len() as u8,
            locals: 0,
            code: Vec::new(),
            positions: Vec::new(),
        });
        c.push_func_body(id, &e.params, &e.body, true)?;
        events.insert(e.name.clone(), id);
    }

    let program = Program {
        consts: c.consts,
        globals: c.globals,
        funcs: c.funcs,
        events,
        init,
        library_inits: c.library_inits,
        host_names: c.host_names,
        source_name: opts.source_name,
    };
    // 导出表（`export func` / `export let`）：索引按最终 func/global 表回填，
    // 供 `.becflib` 符号表与跨库解析使用（`library.rs::symbols_from_compiled`）。
    let exports: Vec<ExportSymbol> = module
        .exports
        .iter()
        .map(|e| {
            let index = match e.kind {
                crate::ast::ExportKind::Func => program
                    .funcs
                    .iter()
                    .position(|f| f.name == e.name),
                crate::ast::ExportKind::Let => {
                    program.globals.iter().position(|g| *g == e.name)
                }
            };
            ExportSymbol {
                name: e.name.clone(),
                kind: e.kind.clone(),
                line: e.line,
                col: e.col,
                index,
            }
        })
        .collect();
    Ok(CompiledModule {
        program,
        exports,
        imports: module.imports.clone(),
    })
}

/// 编译并指定源文件名（内嵌双坐标错误用）。文件名仅用于报错展示，不影响语义。
pub fn compile_named(src: &str, source_name: &str) -> Result<Program, Vec<ScriptError>> {
    let opts = CompileOptions::new(source_name);
    compile_with_options(src, opts).map(|m| m.program)
}

impl Compiler {
    fn const_idx(&mut self, v: Value) -> u16 {
        // 小常量池，线性查重足够
        for (i, e) in self.consts.iter().enumerate() {
            if e.same(&v) {
                return i as u16;
            }
        }
        if self.consts.len() >= u16::MAX as usize {
            return 0;
        }
        self.consts.push(v);
        (self.consts.len() - 1) as u16
    }

    fn host_idx(&mut self, name: &str) -> u16 {
        if let Some(i) = self.host_map.get(name) {
            return *i as u16;
        }
        let i = self.host_names.len();
        self.host_names.push(name.to_string());
        self.host_map.insert(name.to_string(), i);
        i as u16
    }

    /// 全局槽位（不存在则隐式创建）
    fn global_idx(&mut self, name: &str) -> u16 {
        if let Some(i) = self.global_map.get(name) {
            return *i as u16;
        }
        let i = self.globals.len();
        self.globals.push(name.to_string());
        self.global_map.insert(name.to_string(), i);
        i as u16
    }

    fn local_idx(&self, name: &str) -> Option<u16> {
        self.locals.get(name).map(|v| *v as u16)
    }

    fn merge_imports(
        &mut self,
        imports: &[crate::ast::ImportDecl],
        resolver: &mut dyn crate::library::LibraryResolver,
        active: &mut Vec<String>,
    ) -> Result<(), Vec<ScriptError>> {
        let mut seen_exports = HashMap::new();
        for imp in imports {
            let key = match &imp.version {
                Some(v) => format!("{}@{v}", imp.name),
                None => imp.name.clone(),
            };
            if active.contains(&key) {
                return Err(vec![ScriptError {
                    line: imp.line,
                    col: imp.col,
                    msg: format!(
                        "循环依赖：{} -> {}",
                        active.join(" -> "),
                        key
                    ),
                }]);
            }
            active.push(key.clone());
            let lib = resolver
                .resolve(
                    &imp.name,
                    imp.version.as_deref(),
                    crate::library::LIB_ABI,
                    imp.line,
                    imp.col,
                )
                .map_err(|e| {
                    vec![ScriptError {
                        line: e.line,
                        col: e.col,
                        msg: format!("{}: {}", e.file, e.msg),
                    }]
                })?;

            // 具名导入：编译期校验每个符号确实由该库导出（带 file:line）。
            if !imp.symbols.is_empty() {
                for sym in &imp.symbols {
                    let exists = lib
                        .manifest
                        .symbols
                        .iter()
                        .any(|s| s.name == sym.canonical);
                    if !exists {
                        let available: Vec<String> = lib
                            .manifest
                            .symbols
                            .iter()
                            .map(|s| s.name.clone())
                            .collect();
                        return Err(vec![ScriptError {
                            line: imp.line,
                            col: imp.col,
                            msg: format!(
                                "库 {} 未导出符号 `{}`（from import 校验）；可用符号：{}",
                                imp.name,
                                sym.canonical,
                                available.join(", ")
                            ),
                        }]);
                    }
                }
            }

            self.merge_loaded_library(lib, imp.line, imp.col, resolver, active, &mut seen_exports)?;

            // 合并成功后登记本地别名与命名空间（调用解析阶段使用）。
            for sym in &imp.symbols {
                self.import_aliases
                    .insert(sym.local.clone(), sym.canonical.clone());
            }
            if let Some(ns) = &imp.namespace {
                self.import_namespaces.insert(ns.clone());
            }
            active.pop();
        }
        Ok(())
    }

    fn merge_loaded_library(
        &mut self,
        lib: crate::library::LoadedLibrary,
        import_line: u32,
        import_col: u32,
        resolver: &mut dyn crate::library::LibraryResolver,
        active: &mut Vec<String>,
        seen_exports: &mut HashMap<String, crate::library::SymbolKind>,
    ) -> Result<(), Vec<ScriptError>> {
        // 同一个库被两条路径 import（主子脚本 + 某个库的 deps）时只合并一次：
        // 库在编译期已把依赖内联进自己的 program，重复合并会得到两份同名函数。
        let lib_key = format!("{}@{}", lib.manifest.name, lib.manifest.version);
        if !self.merged_libs.insert(lib_key) {
            return Ok(());
        }

        // 先合并传递依赖，保证依赖初始化顺序在当前库之前。
        for spec in &lib.manifest.imports {
            let (name, version) = parser::parse_lib_spec(spec).map_err(|e| {
                vec![ScriptError {
                    line: import_line,
                    col: import_col,
                    msg: format!("{}: {}", lib.manifest.name, e),
                }]
            })?;
            let key = match &version {
                Some(v) => format!("{name}@{v}"),
                None => name.clone(),
            };
            if active.contains(&key) {
                return Err(vec![ScriptError {
                    line: import_line,
                    col: import_col,
                    msg: format!("循环依赖：{} -> {key}", active.join(" -> ")),
                }]);
            }
            active.push(key.clone());
            let dep = resolver
                .resolve(
                    &name,
                    version.as_deref(),
                    crate::library::LIB_ABI,
                    import_line,
                    import_col,
                )
                .map_err(|e| {
                    vec![ScriptError {
                        line: e.line,
                        col: e.col,
                        msg: format!("{}: {}", e.file, e.msg),
                    }]
                })?;
            self.merge_loaded_library(dep, import_line, import_col, resolver, active, seen_exports)?;
            active.pop();
        }

        let base_func = self.funcs.len();
        let old_func_count = lib.program.funcs.len();

        // 全局槽：同名复用，使库内 `export let` 与主脚本同名材料表可覆盖。
        let mut global_map = Vec::with_capacity(lib.program.globals.len());
        for name in &lib.program.globals {
            global_map.push(self.global_idx(name));
        }

        let mut host_map = Vec::with_capacity(lib.program.host_names.len());
        for name in &lib.program.host_names {
            host_map.push(self.host_idx(name));
        }

        // ---- 第一遍：定函数 ID 映射（含"内联副本"去重）----
        // 库在编译期就把依赖**内联**进自己的 program（同一个 `merge_loaded_library` 在库编译时跑过），
        // 所以 `import "dr.top"` 时 dr.top 里已带着 dr.a / dr.b 的一份副本；主脚本若同时
        // `import "dr.a"`，同一个函数就会来两遍。这里用「规范签名相同即同一函数」把第二份
        // 映射到已合并的那份（签名已把常量取值、全局名、调用目标名、宿主名归一，同一份源码
        // 编两遍签名一致，不同函数不会误并）。
        let mut func_map: Vec<usize> = Vec::with_capacity(old_func_count);
        let mut from_own_source: Vec<bool> = Vec::with_capacity(old_func_count);
        let mut next_id = base_func;
        let mut to_push: Vec<(String, &FuncProto)> = Vec::new();
        for (old_id, f) in lib.program.funcs.iter().enumerate() {
            // 每个库的顶层语句都会合成一个同名的 `__init`，而 `library_inits` 是**按函数 ID**
            // 逐个执行的（vm.rs `run_init`），不靠名字查找。所以这里必须允许 `__init` 重名，
            // 否则同一程序里 import 两个各自带顶层语句的库，第二个库一合并就报「重复」。
            // 名字按库名加后缀，保持符号表与栈帧显示唯一（`__init@dr.x`）。
            let merge_name = if f.name == INIT_FN_NAME {
                format!("{INIT_FN_NAME}@{}", lib.manifest.name)
            } else {
                f.name.clone()
            };
            if let Some(&existing) = self.func_map.get(&merge_name) {
                let sig = func_signature(&lib.program, f);
                if self.func_sigs.get(&merge_name).map(String::as_str) == Some(sig.as_str()) {
                    // 内联副本：复用已合并的那一份，不重复发射、不重复执行 init。
                    func_map.push(existing);
                    from_own_source.push(false);
                    continue;
                }
                let sym_line = lib
                    .manifest
                    .symbols
                    .iter()
                    .find(|s| s.name == f.name)
                    .map(|s| s.line)
                    .unwrap_or(import_line);
                return Err(vec![ScriptError {
                    line: sym_line,
                    col: 0,
                    msg: format!(
                        "{}:{}: 库函数 {} 与已合并符号重复",
                        lib.manifest.name, sym_line, f.name
                    ),
                }]);
            }
            self.func_map.insert(merge_name.clone(), next_id);
            self.func_sigs
                .insert(merge_name.clone(), func_signature(&lib.program, f));
            func_map.push(next_id);
            from_own_source.push(true);
            to_push.push((merge_name, f));
            next_id += 1;
        }

        // ---- 第二遍：常量池重定位（Value::Func 走最终 func_map）----
        let mut const_map = Vec::with_capacity(lib.program.consts.len());
        for v in &lib.program.consts {
            let relocated = Self::remap_const_value_by_map(v, &func_map);
            const_map.push(self.const_idx(relocated));
        }

        // ---- 第三遍：指令重定位并发射 ----
        for (merge_name, f) in to_push {
            let mut code = Vec::with_capacity(f.code.len());
            for op in &f.code {
                code.push(match op {
                    Op::Const(i) => Op::Const(const_map[*i as usize]),
                    // ArrayLit/MapLit 的 u16 操作数是元素个数（见 bytecode.rs 注释、
                    // vm.rs 按 n 弹栈、compiler.rs 发射 items.len()），不是常量池索引，
                    // 绝不能走 const_map 重定位；否则第二个及以后合并的库会把元素数
                    // 改成常量下标，数组/字典字面量被弹空（首库常量偏移为 0 时恰好不暴露）。
                    Op::ArrayLit(n) => Op::ArrayLit(*n),
                    Op::MapLit(n) => Op::MapLit(*n),
                    Op::LoadGlobal(i) => Op::LoadGlobal(global_map[*i as usize] as u16),
                    Op::StoreGlobal(i) => Op::StoreGlobal(global_map[*i as usize] as u16),
                    Op::Call(i, argc) => Op::Call(func_map[*i as usize] as u16, *argc),
                    Op::CallHost(i, argc) => {
                        Op::CallHost(host_map[*i as usize] as u16, *argc)
                    }
                    Op::CallHostStmt(i, argc) => {
                        Op::CallHostStmt(host_map[*i as usize] as u16, *argc)
                    }
                    other => other.clone(),
                });
            }

            self.funcs.push(FuncProto {
                name: merge_name,
                params: f.params,
                locals: f.locals,
                code,
                positions: f.positions.clone(),
            });
        }

        // 导出符号表：重复导出、全局槽和初始化函数在此校验。
        for sym in &lib.manifest.symbols {
            if let Some(prev_kind) = seen_exports.get(&sym.name) {
                // 两个库都导出同名函数、且第一遍已按规范签名判定为**同一函数**（签名不同早在
                // 函数合并处就报错了），这里放行：等价于同一实现的别名导出。
                // 典型场景：dr.flora 与 dr.spells_projectile 各自带一份 core/util.js 的 clamp。
                // 类型不同（函数 vs 变量）或变量重名仍然报错，不放过真正的冲突。
                let same_fn = *prev_kind == crate::library::SymbolKind::Func
                    && sym.kind == crate::library::SymbolKind::Func;
                if !same_fn {
                    return Err(vec![ScriptError {
                        line: sym.line,
                        col: sym.col,
                        msg: format!(
                            "{}:{}:{}: 重复导出符号 {}",
                            sym.source_file, sym.line, sym.col, sym.name
                        ),
                    }]);
                }
            } else {
                seen_exports.insert(sym.name.clone(), sym.kind);
            }
            match sym.kind {
                crate::library::SymbolKind::Func => {
                    if !self.func_map.contains_key(&sym.name) {
                        return Err(vec![ScriptError {
                            line: sym.line,
                            col: sym.col,
                            msg: format!(
                                "{}:{}:{}: 找不到导出函数符号 {}",
                                sym.source_file, sym.line, sym.col, sym.name
                            ),
                        }]);
                    }
                }
                crate::library::SymbolKind::Let => {
                    if !self.global_map.contains_key(&sym.name) {
                        return Err(vec![ScriptError {
                            line: sym.line,
                            col: sym.col,
                            msg: format!(
                                "{}:{}:{}: 找不到导出变量符号 {}",
                                sym.source_file, sym.line, sym.col, sym.name
                            ),
                        }]);
                    }
                }
            }
        }

        if let Some(old_init) = lib.program.init {
            // 只为「本库自己发射的那一份」登记初始化；内联副本的 init 已在首次合并时执行过。
            if from_own_source.get(old_init).copied().unwrap_or(false) {
                if let Some(new_init) = func_map.get(old_init) {
                    self.library_inits.push(*new_init);
                }
            }
        }
        Ok(())
    }

    /// 按最终函数 ID 映射重定位常量里的 `Value::Func`（跨库合并用）。
    fn remap_const_value_by_map(v: &Value, func_map: &[usize]) -> Value {
        match v {
            Value::Func(i) => Value::Func(
                func_map
                    .get(*i as usize)
                    .copied()
                    .unwrap_or(*i as usize) as usize,
            ),
            Value::Arr(a) => {
                {
                    let mut inner = a.borrow_mut();
                    for item in inner.iter_mut() {
                        *item = Self::remap_const_value_by_map(item, func_map);
                    }
                }
                Value::Arr(a.clone())
            }
            Value::Map(m) => {
                {
                    let mut inner = m.borrow_mut();
                    for (_, item) in inner.iter_mut() {
                        *item = Self::remap_const_value_by_map(item, func_map);
                    }
                }
                Value::Map(m.clone())
            }
            other => other.clone(),
        }
    }

    /// 为 for-in 迭代器/下标分配不会与用户变量冲突的隐藏局部槽。
    fn alloc_hidden(&mut self, tag: &str) -> u16 {
        let name = format!("\u{1}{}_{}", tag, self.local_count);
        let slot = self.local_count;
        self.local_count += 1;
        self.locals.insert(name, slot);
        slot as u16
    }

    fn emit(&mut self, op: Op) {
        self.code.push(op);
        self.positions.push((self.cur_line, self.cur_col));
    }

    /// 若 `name` 是内嵌语言（lua/python）且未被用户函数/局部/已赋值全局遮蔽，
    /// 返回语言 id（0=lua，1=python）。词法作用域优先：用户定义的 `fn lua`、
    /// 局部 `lua`、已赋值全局 `lua` 都会遮蔽内置，走普通调用编译。
    fn embed_lang_id(&self, name: &str) -> Option<u8> {
        let lang = match name {
            "lua" => 0u8,
            "python" | "py" => 1u8,
            _ => return None,
        };
        if self.func_map.contains_key(name)
            || self.local_idx(name).is_some()
            || self.global_map.contains_key(name)
        {
            return None;
        }
        Some(lang)
    }

    /// 编译内嵌调用：先把参数压栈，再发 EmbedCall。调用前由调用方设置好 cur_line。
    /// `as_stmt=1` 表示语句形式（VM 走 exec、不压返回值）。
    fn emit_embed(
        &mut self,
        lang: u8,
        args: &[Expr],
        as_stmt: u8,
    ) -> Result<(), ScriptError> {
        for a in args {
            self.expr(a)?;
        }
        self.emit(Op::EmbedCall(lang, args.len() as u8, as_stmt));
        Ok(())
    }

    fn push_func_body(
        &mut self,
        id: usize,
        params: &[String],
        body: &[Stmt],
        local_scope: bool,
    ) -> Result<(), Vec<ScriptError>> {
        self.code.clear();
        self.positions.clear();
        self.locals.clear();
        self.local_count = 0;
        self.local_scope = local_scope;
        self.loop_breaks.clear();
        self.loop_continues.clear();
        for p in params {
            self.locals.insert(p.clone(), self.local_count);
            self.local_count += 1;
        }
        if local_scope {
            // 函数作用域：所有 var/let 与 for 变量在编译前登记，
            // 这样"先使用后声明"也能解析到局部槽（运行时初值 nil）。
            Self::collect_locals(body, &mut self.locals, &mut self.local_count);
        }

        let mut errs = Vec::new();
        for s in body {
            if let Err(e) = self.stmt(s) {
                errs.push(e);
            }
        }
        self.emit(Op::Return);

        self.funcs[id].locals = self.local_count as u16;
        self.funcs[id].code = std::mem::take(&mut self.code);
        self.funcs[id].positions = std::mem::take(&mut self.positions);
        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs)
        }
    }

    /// 递归收集函数体内的局部变量声明（var/let、for 初始化、for-in 变量）。
    fn collect_locals(
        stmts: &[Stmt],
        locals: &mut HashMap<String, usize>,
        count: &mut usize,
    ) {
        for s in stmts {
            match s {
                Stmt::Var { name, .. } => {
                    if !locals.contains_key(name) {
                        locals.insert(name.clone(), *count);
                        *count += 1;
                    }
                }
                Stmt::If {
                    then_body,
                    else_body,
                    ..
                } => {
                    Self::collect_locals(then_body, locals, count);
                    Self::collect_locals(else_body, locals, count);
                }
                Stmt::While { body, .. } => {
                    Self::collect_locals(body, locals, count);
                }
                Stmt::For {
                    init, body, ..
                } => {
                    if let Some(init) = init {
                        Self::collect_locals(std::slice::from_ref(init), locals, count);
                    }
                    Self::collect_locals(body, locals, count);
                }
                Stmt::ForIn { var, body, .. } => {
                    if !locals.contains_key(var) {
                        locals.insert(var.clone(), *count);
                        *count += 1;
                    }
                    Self::collect_locals(body, locals, count);
                }
                _ => {}
            }
        }
    }

    /// 预扫描语句中的直接调用名（宿主候选）。
    fn collect_hosts_stmt(&mut self, s: &Stmt) {
        match s {
            Stmt::Var { init, .. } => {
                if let Some(e) = init {
                    self.collect_hosts_expr(e);
                }
            }
            Stmt::Assign { value, .. } => self.collect_hosts_expr(value),
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                self.collect_hosts_expr(cond);
                for x in then_body {
                    self.collect_hosts_stmt(x);
                }
                for x in else_body {
                    self.collect_hosts_stmt(x);
                }
            }
            Stmt::While { cond, body, .. } => {
                self.collect_hosts_expr(cond);
                for x in body {
                    self.collect_hosts_stmt(x);
                }
            }
            Stmt::For {
                init,
                cond,
                step,
                body,
                ..
            } => {
                if let Some(i) = init {
                    self.collect_hosts_stmt(i);
                }
                if let Some(c) = cond {
                    self.collect_hosts_expr(c);
                }
                if let Some(st) = step {
                    self.collect_hosts_stmt(st);
                }
                for x in body {
                    self.collect_hosts_stmt(x);
                }
            }
            Stmt::ForIn { iter, body, .. } => {
                self.collect_hosts_expr(iter);
                for x in body {
                    self.collect_hosts_stmt(x);
                }
            }
            Stmt::Return { value, .. } => {
                if let Some(e) = value {
                    self.collect_hosts_expr(e);
                }
            }
            Stmt::Expr { expr, .. } => self.collect_hosts_expr(expr),
            Stmt::HostStmt { name, args, .. } => {
                if !self.func_map.contains_key(name)
                    && (!self.strict_unknown_calls || self.known_hosts.contains(name))
                {
                    self.host_idx(name);
                }
                for a in args {
                    self.collect_hosts_expr(a);
                }
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
        }
    }

    fn collect_hosts_expr(&mut self, e: &Expr) {
        match e {
            Expr::Call(name, args, _line) => {
                if !self.func_map.contains_key(name)
                    && (!self.strict_unknown_calls || self.known_hosts.contains(name))
                {
                    self.host_idx(name);
                }
                for a in args {
                    self.collect_hosts_expr(a);
                }
            }
            Expr::CallIndirect(callee, args) => {
                self.collect_hosts_expr(callee);
                for a in args {
                    self.collect_hosts_expr(a);
                }
            }
            Expr::Unary(_, x) | Expr::Field(x, _) => self.collect_hosts_expr(x),
            Expr::Binary(_, l, r) | Expr::Index(l, r) => {
                self.collect_hosts_expr(l);
                self.collect_hosts_expr(r);
            }
            Expr::Array(xs) => {
                for x in xs {
                    self.collect_hosts_expr(x);
                }
            }
            Expr::Dict(pairs) => {
                for (k, v) in pairs {
                    self.collect_hosts_expr(k);
                    self.collect_hosts_expr(v);
                }
            }
            _ => {}
        }
    }

    fn stmt(&mut self, s: &Stmt) -> Result<(), ScriptError> {
        // 记录该语句的源码位置（语句内所有指令共享）。
        let (line, col) = match s {
            Stmt::Var { line, col, .. }
            | Stmt::Assign { line, col, .. }
            | Stmt::If { line, col, .. }
            | Stmt::While { line, col, .. }
            | Stmt::For { line, col, .. }
            | Stmt::ForIn { line, col, .. }
            | Stmt::Break { line, col }
            | Stmt::Continue { line, col }
            | Stmt::HostStmt { line, col, .. } => (*line, *col),
            Stmt::Return { line, col, .. } | Stmt::Expr { line, col, .. } => {
                (*line, *col)
            }
        };
        self.cur_line = line;
        self.cur_col = col;

        match s {
            Stmt::Var { name, init, .. } => {
                self.expr_opt(init.as_ref())?;
                if self.local_scope {
                    let slot = match self.locals.get(name) {
                        Some(&s) => s,
                        None => {
                            let s = self.local_count;
                            self.local_count += 1;
                            self.locals.insert(name.clone(), s);
                            s
                        }
                    };
                    self.emit(Op::StoreLocal(slot as u16));
                } else {
                    let slot = self.global_idx(name);
                    self.emit(Op::StoreGlobal(slot));
                }
            }
            Stmt::Assign { target, value, .. } => {
                match target {
                    Expr::Ident(name) => {
                        self.expr(value)?;
                        if let Some(slot) = self.local_idx(name) {
                            self.emit(Op::StoreLocal(slot));
                        } else {
                            let slot = self.global_idx(name);
                            self.emit(Op::StoreGlobal(slot));
                        }
                    }
                    Expr::Index(obj, idx) => {
                        // 栈顺序：obj, idx, value → IndexSet
                        self.expr(obj)?;
                        self.expr(idx)?;
                        self.expr(value)?;
                        self.emit(Op::IndexSet);
                    }
                    Expr::Field(obj, field) => {
                        self.expr(obj)?;
                        let key = self.const_idx(Value::Str(field.clone()));
                        self.emit(Op::Const(key));
                        self.expr(value)?;
                        self.emit(Op::IndexSet);
                    }
                    _ => {
                        return Err(ScriptError {
                            line,
                            col,
                            msg: "赋值左侧必须是变量、下标或字段".into(),
                        })
                    }
                }
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                self.expr(cond)?;
                let jf = self.code.len();
                self.emit(Op::JumpFalse(0));
                for s in then_body {
                    self.stmt(s)?;
                }
                if else_body.is_empty() {
                    let end = self.code.len() as u32;
                    self.patch(jf, Op::JumpFalse(end));
                } else {
                    let jend = self.code.len();
                    self.emit(Op::Jump(0));
                    let else_start = self.code.len() as u32;
                    self.patch(jf, Op::JumpFalse(else_start));
                    for s in else_body {
                        self.stmt(s)?;
                    }
                    let end = self.code.len() as u32;
                    self.patch(jend, Op::Jump(end));
                }
            }
            Stmt::While { cond, body, .. } => {
                let start = self.code.len() as u32;
                self.expr(cond)?;
                let jf = self.code.len();
                self.emit(Op::JumpFalse(0));
                self.loop_breaks.push(Vec::new());
                self.loop_continues.push(Vec::new());
                for s in body {
                    self.stmt(s)?;
                }
                self.emit(Op::Jump(start));
                let end = self.code.len() as u32;
                self.patch(jf, Op::JumpFalse(end));
                for site in self.loop_breaks.pop().unwrap_or_default() {
                    self.patch(site, Op::Jump(end));
                }
                // while 的 continue 直接回到条件判断。
                for site in self.loop_continues.pop().unwrap_or_default() {
                    self.patch(site, Op::Jump(start));
                }
            }
            Stmt::For {
                init,
                cond,
                step,
                body,
                ..
            } => {
                if let Some(init) = init {
                    self.stmt(init)?;
                    self.cur_line = line;
                    self.cur_col = col;
                }
                let start = self.code.len() as u32;
                let mut cond_jf = None;
                if let Some(c) = cond {
                    self.expr(c)?;
                    let jf = self.code.len();
                    self.emit(Op::JumpFalse(0));
                    cond_jf = Some(jf);
                }
                self.loop_breaks.push(Vec::new());
                self.loop_continues.push(Vec::new());
                for s in body {
                    self.stmt(s)?;
                }
                // continue 跳到 step（无 step 时回到条件判断）。
                let step_pos = self.code.len() as u32;
                if let Some(st) = step {
                    self.stmt(st)?;
                }
                self.emit(Op::Jump(start));
                let end = self.code.len() as u32;
                if let Some(jf) = cond_jf {
                    self.patch(jf, Op::JumpFalse(end));
                }
                for site in self.loop_breaks.pop().unwrap_or_default() {
                    self.patch(site, Op::Jump(end));
                }
                let cont_target = if step.is_some() { step_pos } else { start };
                for site in self.loop_continues.pop().unwrap_or_default() {
                    self.patch(site, Op::Jump(cont_target));
                }
            }
            Stmt::ForIn {
                var, iter, body, ..
            } => {
                let iter_slot = self.alloc_hidden("for_iter");
                let idx_slot = self.alloc_hidden("for_idx");
                self.expr(iter)?;
                self.emit(Op::StoreLocal(iter_slot));
                let zero = self.const_idx(Value::Num(0.0));
                self.emit(Op::Const(zero));
                self.emit(Op::StoreLocal(idx_slot));

                let start = self.code.len() as u32;
                // idx < len(iter) 才进循环体
                self.emit(Op::LoadLocal(idx_slot));
                self.emit(Op::LoadLocal(iter_slot));
                self.emit(Op::Len);
                self.emit(Op::Lt);
                let jf = self.code.len();
                self.emit(Op::JumpFalse(0));

                // 取元素到循环变量
                self.emit(Op::LoadLocal(iter_slot));
                self.emit(Op::LoadLocal(idx_slot));
                self.emit(Op::IndexGet);
                let var_slot = self
                    .local_idx(var)
                    .ok_or_else(|| ScriptError {
                        line,
                        col,
                        msg: format!("for-in 变量 {} 未登记", var),
                    })?;
                self.emit(Op::StoreLocal(var_slot));

                self.loop_breaks.push(Vec::new());
                self.loop_continues.push(Vec::new());
                for s in body {
                    self.stmt(s)?;
                }
                let step_pos = self.code.len() as u32;
                // idx += 1
                self.emit(Op::LoadLocal(idx_slot));
                let one = self.const_idx(Value::Num(1.0));
                self.emit(Op::Const(one));
                self.emit(Op::Add);
                self.emit(Op::StoreLocal(idx_slot));
                self.emit(Op::Jump(start));

                let end = self.code.len() as u32;
                self.patch(jf, Op::JumpFalse(end));
                for site in self.loop_breaks.pop().unwrap_or_default() {
                    self.patch(site, Op::Jump(end));
                }
                for site in self.loop_continues.pop().unwrap_or_default() {
                    self.patch(site, Op::Jump(step_pos));
                }
            }
            Stmt::Break { .. } => {
                if self.loop_breaks.is_empty() {
                    return Err(ScriptError {
                        line,
                        col,
                        msg: "break 只能出现在循环体内".into(),
                    });
                }
                let at = self.code.len();
                self.emit(Op::Jump(0));
                self.loop_breaks.last_mut().unwrap().push(at);
            }
            Stmt::Continue { .. } => {
                if self.loop_continues.is_empty() {
                    return Err(ScriptError {
                        line,
                        col,
                        msg: "continue 只能出现在循环体内".into(),
                    });
                }
                let at = self.code.len();
                self.emit(Op::Jump(0));
                self.loop_continues.last_mut().unwrap().push(at);
            }
            Stmt::Return { value, .. } => {
                self.expr_opt(value.as_ref())?;
                self.emit(Op::Return);
            }
            Stmt::Expr { expr, .. } => {
                // 语句形式的内嵌调用：只求副作用，VM 走 exec 且不压返回值，故不再 Pop。
                let mut embed_handled = false;
                if let Expr::Call(name, args, call_line) = expr {
                    if let Some(lang) = self.embed_lang_id(name) {
                        let saved_line = self.cur_line;
                        self.cur_line = *call_line;
                        self.emit_embed(lang, args, 1)?;
                        self.cur_line = saved_line;
                        embed_handled = true;
                    }
                }
                if !embed_handled {
                    self.expr(expr)?;
                    self.emit(Op::Pop);
                }
            }
            Stmt::HostStmt { name, args, line, col } => {
                if self.strict_unknown_calls
                    && !self.func_map.contains_key(name)
                    && !self.known_hosts.contains(name)
                {
                    return Err(ScriptError {
                        line: *line,
                        col: *col,
                        msg: format!("找不到宿主语句符号 {name}"),
                    });
                }
                for a in args {
                    self.expr(a)?;
                }
                let h = self.host_idx(name);
                self.emit(Op::CallHostStmt(h, args.len() as u8));
                self.emit(Op::Pop);
            }
        }
        Ok(())
    }

    fn patch(&mut self, at: usize, op: Op) {
        self.code[at] = op;
    }

    fn expr_opt(&mut self, e: Option<&Expr>) -> Result<(), ScriptError> {
        match e {
            Some(e) => self.expr(e),
            None => {
                self.emit(Op::Nil);
                Ok(())
            }
        }
    }

    fn expr(&mut self, e: &Expr) -> Result<(), ScriptError> {
        match e {
            Expr::Num(n) => {
                let i = self.const_idx(Value::Num(*n));
                self.emit(Op::Const(i));
            }
            Expr::Str(s) => {
                let i = self.const_idx(Value::Str(s.clone()));
                self.emit(Op::Const(i));
            }
            Expr::Bool(b) => self.emit(if *b { Op::True } else { Op::False }),
            Expr::Nil => self.emit(Op::Nil),
            Expr::Ident(name) => {
                if let Some(slot) = self.local_idx(name) {
                    self.emit(Op::LoadLocal(slot));
                } else if let Some(slot) = self.global_map.get(name).copied() {
                    self.emit(Op::LoadGlobal(slot as u16));
                } else if let Some(id) = self.func_map.get(name).copied() {
                    // 脚本函数值：`var f = cb; f()`、`after(sec, cb, owner)` 的第三参数、
                    // 回调存字典后 `t.fn()` —— 都要求函数名能求值成 Value::Func。
                    // 直接调用 `cb(x)` 仍走 Op::Call 快路径（compiler.rs 的 Call 分支），
                    // 这里只负责"把函数当值用"。
                    let i = self.const_idx(Value::Func(id));
                    self.emit(Op::Const(i));
                } else if let Some(h) = self.host_map.get(name).copied() {
                    // 宿主函数值：`var f = add_score;`
                    let i = self.const_idx(Value::HostFn(h as u16));
                    self.emit(Op::Const(i));
                } else if Builtin::from_name(name).is_some() {
                    let b = Builtin::from_name(name).unwrap();
                    let i = self.const_idx(Value::Builtin(b));
                    self.emit(Op::Const(i));
                } else {
                    // 隐式全局（读未声明变量 → nil，严格模式由 VM 拦截）
                    let slot = self.global_idx(name);
                    self.emit(Op::LoadGlobal(slot));
                }
            }
            Expr::Unary(op, inner) => {
                self.expr(inner)?;
                self.emit(match op {
                    UnOp::Neg => Op::Neg,
                    UnOp::Not => Op::Not,
                });
            }
            Expr::Binary(BinOp::And, l, r) => {
                // JS 语义：`a && b` —— a 为假时**不求值 b**，且整式取 a 的值（不是布尔）。
                // 出处：combat/attacks.js:182 `t.owner && t.owner.dead`（owner 为 nil 时右侧不得求值）。
                self.expr(l)?;
                let jf = self.code.len();
                self.emit(Op::JumpFalsePeek(0));
                self.emit(Op::Pop); // a 为真：丢掉 a，让 b 成为整式的值
                self.expr(r)?;
                let end = self.code.len() as u32;
                self.patch(jf, Op::JumpFalsePeek(end));
            }
            Expr::Binary(BinOp::Or, l, r) => {
                // JS 语义：`a || b` —— a 为真时**不求值 b**，整式取 a 的值。
                self.expr(l)?;
                let jt = self.code.len();
                self.emit(Op::JumpTruePeek(0));
                self.emit(Op::Pop);
                self.expr(r)?;
                let end = self.code.len() as u32;
                self.patch(jt, Op::JumpTruePeek(end));
            }
            Expr::Binary(op, l, r) => {
                self.expr(l)?;
                self.expr(r)?;
                self.emit(match op {
                    BinOp::Add => Op::Add,
                    BinOp::Sub => Op::Sub,
                    BinOp::Mul => Op::Mul,
                    BinOp::Div => Op::Div,
                    BinOp::Mod => Op::Mod,
                    BinOp::Eq => Op::Eq,
                    BinOp::Ne => Op::Ne,
                    BinOp::Lt => Op::Lt,
                    BinOp::Le => Op::Le,
                    BinOp::Gt => Op::Gt,
                    BinOp::Ge => Op::Ge,
                    // And/Or 已在上面用跳转实现（短路 + 值语义），这里不可达。
                    BinOp::And | BinOp::Or => {
                        return Err(ScriptError {
                            line: self.cur_line,
                            col: 0,
                            msg: "内部错误：And/Or 应由短路分支处理".into(),
                        })
                    }
                });
            }
            Expr::Call(name, args, call_line) => {
                // 内嵌 lua()/python()：未被词法遮蔽时走专用 Op，BECF 行取调用左括号行。
                if let Some(lang) = self.embed_lang_id(name) {
                    let saved_line = self.cur_line;
                    self.cur_line = *call_line;
                    self.emit_embed(lang, args, 0)?;
                    self.cur_line = saved_line;
                    return Ok(());
                }
                // 先按原名查；未命中再查 from import 的本地别名（as）。
                let func_id = self
                    .func_map
                    .get(name)
                    .copied()
                    .or_else(|| {
                        self.import_aliases
                            .get(name)
                            .and_then(|canon| self.func_map.get(canon))
                            .copied()
                    });
                if let Some(id) = func_id {
                    for a in args {
                        self.expr(a)?;
                    }
                    self.emit(Op::Call(id as u16, args.len() as u8));
                } else if let Some(slot) = self.local_idx(name) {
                    // 局部变量里的函数值：先压被调值，再压参数。
                    self.emit(Op::LoadLocal(slot));
                    for a in args {
                        self.expr(a)?;
                    }
                    self.emit(Op::CallValue(args.len() as u8));
                } else if let Some(slot) = self.global_map.get(name).copied() {
                    self.emit(Op::LoadGlobal(slot as u16));
                    for a in args {
                        self.expr(a)?;
                    }
                    self.emit(Op::CallValue(args.len() as u8));
                } else {
                    if self.strict_unknown_calls && !self.known_hosts.contains(name) {
                        return Err(ScriptError {
                            line: *call_line,
                            col: 0,
                            msg: format!("找不到符号 {name}（未在 import 库导出，也不是已知宿主函数）"),
                        });
                    }
                    for a in args {
                        self.expr(a)?;
                    }
                    let h = self.host_idx(name);
                    self.emit(Op::CallHost(h, args.len() as u8));
                }
            }
            Expr::CallIndirect(callee, args) => {
                // `import dr.x as T` 后 `T.foo(...)`：命名空间成员调用直接编译为库函数调用。
                let ns_func_id = match callee.as_ref() {
                    Expr::Field(base, method) => match base.as_ref() {
                        Expr::Ident(ns) if self.import_namespaces.contains(ns) => {
                            self.func_map.get(method).copied()
                        }
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(id) = ns_func_id {
                    for a in args {
                        self.expr(a)?;
                    }
                    self.emit(Op::Call(id as u16, args.len() as u8));
                    return Ok(());
                }
                self.expr(callee)?;
                for a in args {
                    self.expr(a)?;
                }
                self.emit(Op::CallValue(args.len() as u8));
            }
            Expr::Index(obj, idx) => {
                self.expr(obj)?;
                self.expr(idx)?;
                self.emit(Op::IndexGet);
            }
            Expr::Field(obj, field) => {
                self.expr(obj)?;
                let key = self.const_idx(Value::Str(field.clone()));
                self.emit(Op::Const(key));
                self.emit(Op::IndexGet);
            }
            Expr::Array(items) => {
                for it in items {
                    self.expr(it)?;
                }
                self.emit(Op::ArrayLit(items.len() as u16));
            }
            Expr::Dict(pairs) => {
                for (k, v) in pairs {
                    self.expr(k)?;
                    self.expr(v)?;
                }
                self.emit(Op::MapLit(pairs.len() as u16));
            }
        }
        Ok(())
    }
}

/// 函数的「规范签名」：把与合并位置相关的下标（常量池、全局槽、函数表、宿主表）
/// 全部换成可跨库比较的名字或取值，使**同一份源码编两遍得到同一字符串**，
/// 而不同函数不会碰撞。用于识别库编译期内联进来的依赖副本。
fn func_signature(prog: &Program, f: &FuncProto) -> String {
    fn const_txt(prog: &Program, v: Option<&Value>) -> String {
        match v {
            Some(Value::Func(id)) => format!(
                "F:{}",
                prog.funcs
                    .get(*id as usize)
                    .map(|x| x.name.as_str())
                    .unwrap_or("?")
            ),
            Some(other) => format!("{other:?}"),
            None => "?".to_string(),
        }
    }
    let mut out = format!("p{}l{}|", f.params, f.locals);
    for op in &f.code {
        match op {
            Op::Const(i) => {
                out.push_str("C(");
                out.push_str(&const_txt(prog, prog.consts.get(*i as usize)));
                out.push(')');
            }
            Op::LoadGlobal(i) => {
                out.push_str("LG(");
                out.push_str(prog.globals.get(*i as usize).map(String::as_str).unwrap_or("?"));
                out.push(')');
            }
            Op::StoreGlobal(i) => {
                out.push_str("SG(");
                out.push_str(prog.globals.get(*i as usize).map(String::as_str).unwrap_or("?"));
                out.push(')');
            }
            Op::Call(id, argc) => {
                out.push_str("K(");
                out.push_str(
                    prog.funcs
                        .get(*id as usize)
                        .map(|x| x.name.as_str())
                        .unwrap_or("?"),
                );
                out.push_str(&format!(",{argc})"));
            }
            Op::CallHost(i, argc) => {
                out.push_str("H(");
                out.push_str(prog.host_names.get(*i as usize).map(String::as_str).unwrap_or("?"));
                out.push_str(&format!(",{argc})"));
            }
            Op::CallHostStmt(i, argc) => {
                out.push_str("HS(");
                out.push_str(prog.host_names.get(*i as usize).map(String::as_str).unwrap_or("?"));
                out.push_str(&format!(",{argc})"));
            }
            other => out.push_str(&format!("{other:?}")),
        }
        out.push(';');
    }
    out
}

impl Default for Program {
    fn default() -> Self {
        Self {
            consts: Vec::new(),
            globals: Vec::new(),
            funcs: Vec::new(),
            events: HashMap::new(),
            init: None,
            library_inits: Vec::new(),
            host_names: Vec::new(),
            source_name: String::new(),
        }
    }
}