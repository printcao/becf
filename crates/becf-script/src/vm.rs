//! 栈式虚拟机。
//!
//! v0.2：
//! * `Value` 增加数组 / 字典（`Rc<RefCell<_>>` 引用语义）、脚本函数值、宿主函数值、内建函数；
//! * 数组/字典/字符串内建库；
//! * `Host::statement` 私有语句分派（默认转 `call`，引擎可覆盖）；
//! * 未定义全局变量的严格模式与警告开关；
//! * 运行时错误带源码行号/列号（来自 `FuncProto.positions`）。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::compiler::{Op, Program};
use crate::embed::{EmbedError, EmbedErrorKind, EmbedLang, DEFAULT_BUDGET_MS};

/// 内建函数标识。名字见 [`Builtin::from_name`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    Len,
    Push,
    Pop,
    Has,
    Keys,
    Substr,
    Find,
    Format,
    Split,
    Trim,
    Upper,
    Lower,
    // 数学库（移植 journey-rooms.js 的 Math.sin/cos/sqrt/... 所需；v0.3 增补）
    Sin,
    Cos,
    /// 三角函数余项（JS `Math.tan/asin/acos/atan`；`atan2(y,x)` 是两参版）。
    /// 出处：combat/attacks.js:38 派生 `inArc` 的角度差诊断、world/flora/deepwood.js:19 `Math.hypot`。
    Tan,
    Asin,
    Acos,
    Atan,
    Atan2,
    /// JS `Math.hypot(...)`。
    Hypot,
    Sqrt,
    Abs,
    Floor,
    Ceil,
    Round,
    Min,
    Max,
    Pow,
    // 32 位位运算（移植 core/util.js mulberry32 的 |0 / ^ / >>> / Math.imul；v0.3 增补）
    ToInt32,
    ToUint32,
    Band,
    Bor,
    Bxor,
    Shl,
    Shr,
    Ushr,
    Imul,
    /// 引用同一性（对应 JS `===` 对对象/函数的语义；`==`/`!=` 是深比较）。
    /// 出处：combat/enemy.js:305 `this.atk === a`、combat/attacks.js:178 `timers[i].owner === owner`。
    Same,
    /// 数组原地删除/插入（对应 JS `arr.splice(start, deleteCount, ...items)`）。
    /// 出处：combat/attacks.js:178/184 `timers.splice(i, 1)`。
    Splice,
    /// 随机数 [0,1)（对应 `Math.random()`；可注入种子/序列以做确定性对拍）。
    /// 出处：combat/types.js:69/92/116/160/215/308/319/361、combat/enemy.js:81、combat/duel.js:107/109/118。
    Random,
}

impl Builtin {
    pub fn from_name(name: &str) -> Option<Builtin> {
        Some(match name {
            "len" => Builtin::Len,
            "push" => Builtin::Push,
            "pop" => Builtin::Pop,
            "has" => Builtin::Has,
            "keys" => Builtin::Keys,
            "substr" => Builtin::Substr,
            "find" => Builtin::Find,
            "format" => Builtin::Format,
            "split" => Builtin::Split,
            "trim" => Builtin::Trim,
            "upper" => Builtin::Upper,
            "lower" => Builtin::Lower,
            "sin" => Builtin::Sin,
            "cos" => Builtin::Cos,
            "tan" => Builtin::Tan,
            "asin" => Builtin::Asin,
            "acos" => Builtin::Acos,
            "atan" => Builtin::Atan,
            "atan2" => Builtin::Atan2,
            "hypot" => Builtin::Hypot,
            "sqrt" => Builtin::Sqrt,
            "abs" => Builtin::Abs,
            "floor" => Builtin::Floor,
            "ceil" => Builtin::Ceil,
            "round" => Builtin::Round,
            "min" => Builtin::Min,
            "max" => Builtin::Max,
            "pow" => Builtin::Pow,
            "to_int32" => Builtin::ToInt32,
            "to_uint32" => Builtin::ToUint32,
            "band" => Builtin::Band,
            "bor" => Builtin::Bor,
            "bxor" => Builtin::Bxor,
            "shl" => Builtin::Shl,
            "shr" => Builtin::Shr,
            "ushr" => Builtin::Ushr,
            "imul" => Builtin::Imul,
            "same" => Builtin::Same,
            "splice" => Builtin::Splice,
            "random" => Builtin::Random,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Builtin::Len => "len",
            Builtin::Push => "push",
            Builtin::Pop => "pop",
            Builtin::Has => "has",
            Builtin::Keys => "keys",
            Builtin::Substr => "substr",
            Builtin::Find => "find",
            Builtin::Format => "format",
            Builtin::Split => "split",
            Builtin::Trim => "trim",
            Builtin::Upper => "upper",
            Builtin::Lower => "lower",
            Builtin::Sin => "sin",
            Builtin::Cos => "cos",
            Builtin::Tan => "tan",
            Builtin::Asin => "asin",
            Builtin::Acos => "acos",
            Builtin::Atan => "atan",
            Builtin::Atan2 => "atan2",
            Builtin::Hypot => "hypot",
            Builtin::Sqrt => "sqrt",
            Builtin::Abs => "abs",
            Builtin::Floor => "floor",
            Builtin::Ceil => "ceil",
            Builtin::Round => "round",
            Builtin::Min => "min",
            Builtin::Max => "max",
            Builtin::Pow => "pow",
            Builtin::ToInt32 => "to_int32",
            Builtin::ToUint32 => "to_uint32",
            Builtin::Band => "band",
            Builtin::Bor => "bor",
            Builtin::Bxor => "bxor",
            Builtin::Shl => "shl",
            Builtin::Shr => "shr",
            Builtin::Ushr => "ushr",
            Builtin::Imul => "imul",
            Builtin::Same => "same",
            Builtin::Splice => "splice",
            Builtin::Random => "random",
        }
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    Nil,
    Num(f64),
    Str(String),
    Bool(bool),
    /// 数组：引用语义，赋值/传参只复制句柄，原地修改对所有别名可见。
    Arr(Rc<RefCell<Vec<Value>>>),
    /// 字典：键为字符串，引用语义同数组。
    Map(Rc<RefCell<HashMap<String, Value>>>),
    /// 脚本函数值（`FuncProto` 下标）。
    Func(usize),
    /// 宿主函数值（`Program.host_names` 下标）。
    HostFn(u16),
    /// 内建函数值。
    Builtin(Builtin),
}

impl Value {
    /// 类型名（内嵌参数校验/报错用）。
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Nil => "nil",
            Value::Num(_) => "number",
            Value::Str(_) => "string",
            Value::Bool(_) => "bool",
            Value::Arr(_) => "array",
            Value::Map(_) => "map",
            Value::Func(_) => "function",
            Value::HostFn(_) => "host_function",
            Value::Builtin(_) => "builtin",
        }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Value::Nil => false,
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0.0,
            Value::Str(s) => !s.is_empty(),
            // 数组/字典/函数对象在 JS 语义里恒为真（空集合也为真）。
            Value::Arr(_) | Value::Map(_) | Value::Func(_)
            | Value::HostFn(_) | Value::Builtin(_) => true,
        }
    }

    pub fn num(&self) -> f64 {
        match self {
            Value::Num(n) => *n,
            Value::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            Value::Str(s) => s.parse().unwrap_or(0.0),
            Value::Nil
            | Value::Arr(_)
            | Value::Map(_)
            | Value::Func(_)
            | Value::HostFn(_)
            | Value::Builtin(_) => 0.0,
        }
    }

    pub fn as_str(&self) -> String {
        match self {
            Value::Str(s) => s.clone(),
            Value::Num(n) => {
                if n.fract() == 0.0 {
                    format!("{}", *n as i64)
                } else {
                    format!("{}", n)
                }
            }
            Value::Bool(b) => b.to_string(),
            Value::Nil => "nil".into(),
            Value::Arr(a) => {
                let items: Vec<String> = a.borrow().iter().map(Value::as_str).collect();
                format!("[{}]", items.join(", "))
            }
            Value::Map(m) => {
                let pairs: Vec<String> = m
                    .borrow()
                    .iter()
                    .map(|(k, v)| format!("{}: {}", k, v.as_str()))
                    .collect();
                format!("{{{}}}", pairs.join(", "))
            }
            Value::Func(id) => format!("<fn#{}>", id),
            Value::HostFn(h) => format!("<host_fn#{}>", h),
            Value::Builtin(b) => format!("<builtin:{}>", b.name()),
        }
    }

    /// 常量池去重用：数组/字典是运行时可变对象，不会进常量池；
    /// 这里对它们按 Rc 指针判等。
    pub fn same(&self, o: &Value) -> bool {
        match (self, o) {
            (Value::Nil, Value::Nil) => true,
            (Value::Num(a), Value::Num(b)) => a.to_bits() == b.to_bits(),
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Func(a), Value::Func(b)) => a == b,
            (Value::HostFn(a), Value::HostFn(b)) => a == b,
            (Value::Builtin(a), Value::Builtin(b)) => a == b,
            (Value::Arr(a), Value::Arr(b)) => Rc::ptr_eq(a, b),
            (Value::Map(a), Value::Map(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// `==` 语义：数组/字典做深度比较，其余沿用 v0.1 的宽松转换。
    pub fn eq_value(&self, o: &Value) -> bool {
        match (self, o) {
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Nil, Value::Nil) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Arr(a), Value::Arr(b)) => {
                let aa = a.borrow();
                let bb = b.borrow();
                aa.len() == bb.len()
                    && aa.iter().zip(bb.iter()).all(|(x, y)| x.eq_value(y))
            }
            (Value::Map(a), Value::Map(b)) => {
                let aa = a.borrow();
                let bb = b.borrow();
                aa.len() == bb.len()
                    && aa.iter().all(|(k, v)| {
                        bb.get(k).map_or(false, |w| v.eq_value(w))
                    })
            }
            // 数组/字典只与同类型做深度比较；与 nil/数字/字符串等一律不等。
            // 否则会落到下面的数值回退，把空对象的 num()=0 与 nil 的 0 判等，
            // 导致 `if (o == nil)` 对已传入的字典误判为真。
            (Value::Arr(_), _)
            | (_, Value::Arr(_))
            | (Value::Map(_), _)
            | (_, Value::Map(_)) => false,
            // nil 只与 nil 相等（JS：`null == undefined` 仅此；`0 == null`、`false == null`
            // 均为 false）。此前会落到 `num() == num()` 回退，把 Nil 的 num()=0 与
            // Number 0 / Bool false 判等，使 `x == nil` 形式的 `??` 守卫把合法的 0
            // 当成缺省值（combat/attacks.js:48 `e.atkMul ?? 1`、:125 `o.damage ?? 10`）。
            (Value::Nil, _) | (_, Value::Nil) => false,
            // 函数对象只与自身（同 id/同指针）相等，不与 0 相等。
            (Value::Func(a), Value::Func(b)) => a == b,
            (Value::Func(_), _) | (_, Value::Func(_)) => false,
            (Value::HostFn(a), Value::HostFn(b)) => a == b,
            (Value::HostFn(_), _) | (_, Value::HostFn(_)) => false,
            (Value::Builtin(a), Value::Builtin(b)) => a == b,
            (Value::Builtin(_), _) | (_, Value::Builtin(_)) => false,
            (Value::Str(_), _) | (_, Value::Str(_)) => self.as_str() == o.as_str(),
            _ => self.num() == o.num(),
        }
    }

    pub fn is_callable(&self) -> bool {
        matches!(
            self,
            Value::Func(_) | Value::HostFn(_) | Value::Builtin(_)
        )
    }
}

/// 引擎注入给脚本的能力。实现者把脚本调用映射到游戏世界。
///
/// v0.2：新增 [`Host::statement`]，用于"私有语句/节点操作"分派。
/// 默认实现把语句调用转发给 [`Host::call`]，因此 v0.1 的宿主实现无需改动；
/// 引擎侧（D 线 / Secondaryflow）可覆盖该方法，在内部维护
/// `名字 → 处理函数` 的注册表，实现"只写一个 trait 方法即可接入"。
pub trait Host {
    fn call(&mut self, name: &str, args: &[Value]) -> Value;

    /// 无括号语句形态（`node_move 1, 2;`）与括号调用形态
    /// （`node_move(1, 2)`）统一进入这里。默认转发到 [`Host::call`]。
    fn statement(&mut self, name: &str, args: &[Value]) -> Value {
        self.call(name, args)
    }

    /// 本宿主明确实现的函数名清单。
    ///
    /// 空切片（默认）表示"兜底宿主"：接受任意名字（v0.1 的 `ScoreHost` 即如此）。
    /// [`crate::CompositeHost`] 据此决定分派顺序：显式声明的宿主优先，兜底宿主最后。
    fn known_names(&self) -> &[&str] {
        &[]
    }
}

#[derive(Debug)]
pub struct VmError {
    pub msg: String,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

impl VmError {
    pub fn new(msg: impl Into<String>) -> Self {
        VmError {
            msg: msg.into(),
            line: None,
            col: None,
        }
    }

    fn at(mut self, line: u32, col: u32) -> Self {
        if line > 0 {
            self.line = Some(line);
        }
        if col > 0 {
            self.col = Some(col);
        }
        self
    }
}

impl std::fmt::Display for VmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.line, self.col) {
            (Some(l), Some(c)) => write!(f, "第 {} 行第 {} 列: {}", l, c, self.msg),
            (Some(l), None) => write!(f, "第 {} 行: {}", l, self.msg),
            _ => write!(f, "{}", self.msg),
        }
    }
}

pub struct Vm {
    pub globals: Vec<Value>,
    stack: Vec<Value>,
    depth: u32,
    pub budget: i64,
    pub steps: u64,
    /// 严格模式：读取从未赋值的全局变量直接报错（默认关闭，保留隐式全局语义）。
    pub strict_undefined: bool,
    /// 警告模式：读取未赋值全局变量时向 [`Vm::warnings`] 追加一条（每个槽位只警告一次）。
    pub warn_undefined: bool,
    /// 运行期警告（如未定义全局读取）。
    pub warnings: Vec<String>,
    /// 已被写入过的全局槽位。
    initialized: HashSet<usize>,
    /// 已产生过警告的全局槽位（去重）。
    warned: HashSet<usize>,
}

const MAX_DEPTH: u32 = 64;

impl Vm {
    pub fn new(prog: &Program) -> Self {
        Vm {
            globals: vec![Value::Nil; prog.globals.len()],
            stack: Vec::with_capacity(256),
            depth: 0,
            budget: 400_000,
            steps: 0,
            strict_undefined: false,
            warn_undefined: false,
            warnings: Vec::new(),
            initialized: HashSet::new(),
            warned: HashSet::new(),
        }
    }

    pub fn get_global(&self, prog: &Program, name: &str) -> Value {
        prog.globals
            .iter()
            .position(|g| g == name)
            .and_then(|i| self.globals.get(i).cloned())
            .unwrap_or(Value::Nil)
    }

    pub fn set_global(&mut self, prog: &Program, name: &str, v: Value) {
        if let Some(i) = prog.globals.iter().position(|g| g == name) {
            if i < self.globals.len() {
                self.globals[i] = v;
                self.initialized.insert(i);
            }
        }
    }

    /// 单次初始化/事件的指令预算。默认 40 万；离线批量数值对拍可用 BECF_BUDGET 调高。
    fn default_budget() -> i64 {
        std::env::var("BECF_BUDGET")
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|b| *b > 0)
            .unwrap_or(400_000)
    }

    pub fn run_init(&mut self, prog: &Program, host: &mut dyn Host) -> Result<(), VmError> {
        for id in &prog.library_inits {
            self.budget = Self::default_budget();
            self.exec(prog, *id, &[], host)?;
        }
        if let Some(id) = prog.init {
            self.budget = Self::default_budget();
            self.exec(prog, id, &[], host)?;
        }
        Ok(())
    }

    pub fn call_event(
        &mut self,
        prog: &Program,
        name: &str,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, VmError> {
        let Some(&id) = prog.events.get(name) else {
            return Ok(None);
        };
        // 事件回调同样允许 BECF_BUDGET 调高（默认 40 万）；此前这里硬编码 40 万，
        // 导致 BECF_BUDGET 对 on start/tick 等事件不生效（stall 自测需要长跑忙等）。
        self.budget = Self::default_budget();
        self.exec(prog, id, args, host).map(Some)
    }

    /// 按名字调用一个脚本函数（供引擎/测试使用）。
    pub fn call_function(
        &mut self,
        prog: &Program,
        name: &str,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, VmError> {
        let Some(id) = prog.funcs.iter().position(|f| f.name == name) else {
            return Ok(None);
        };
        self.budget = Self::default_budget();
        self.exec(prog, id, args, host).map(Some)
    }

    pub fn has_event(&self, prog: &Program, name: &str) -> bool {
        prog.events.contains_key(name)
    }

    fn exec(
        &mut self,
        prog: &Program,
        fid: usize,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Value, VmError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            return Err(VmError::new("脚本递归过深（上限 64 层）"));
        }
        let proto = &prog.funcs[fid];
        let mut locals = vec![Value::Nil; (proto.locals as usize).max(proto.params as usize)];
        for (i, a) in args.iter().take(proto.params as usize).enumerate() {
            locals[i] = a.clone();
        }
        let r = self.run_code(prog, fid, &mut locals, host);
        self.depth -= 1;
        r
    }

    fn err_at(
        &self,
        prog: &Program,
        fid: usize,
        pc: usize,
        msg: impl Into<String>,
    ) -> VmError {
        let (line, col) = prog
            .funcs
            .get(fid)
            .and_then(|f| f.positions.get(pc))
            .copied()
            .unwrap_or((0, 0));
        VmError::new(msg).at(line, col)
    }

    /// 把内嵌语言错误包装成带「BECF 文件:行 ← 内嵌语言:行」双坐标的 VmError。
    /// BECF 行/列来自调用指令的 positions（parser AST 调用 span → compiler）。
    fn embed_error(
        &self,
        prog: &Program,
        fid: usize,
        pc: usize,
        e: EmbedError,
    ) -> VmError {
        let (line, col) = prog
            .funcs
            .get(fid)
            .and_then(|f| f.positions.get(pc))
            .copied()
            .unwrap_or((0, 0));
        let file = if prog.source_name.is_empty() {
            "<unnamed>"
        } else {
            prog.source_name.as_str()
        };
        let msg = crate::embed::format_dual_error(file, line, &e);
        VmError::new(msg).at(line, col)
    }

    /// 调用一个已经取出的可调用值（脚本函数 / 宿主函数 / 内建）。
    fn invoke_value(
        &mut self,
        prog: &Program,
        fid: usize,
        pc: usize,
        callee: &Value,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Value, VmError> {
        match callee {
            Value::Func(id) => self.exec(prog, *id, args, host),
            Value::HostFn(h) => {
                let name = prog
                    .host_names
                    .get(*h as usize)
                    .cloned()
                    .unwrap_or_else(|| "?".into());
                Ok(host.call(&name, args))
            }
            Value::Builtin(b) => call_builtin(*b, args)
                .map_err(|m| self.err_at(prog, fid, pc, m)),
            _ => Err(self.err_at(
                prog,
                fid,
                pc,
                "不能调用非函数值（需要 fn、宿主函数或内建函数）",
            )),
        }
    }

    /// 名字分派：先内建，再"同名全局变量里的可调用值"（一等函数），最后宿主。
    /// `as_statement` 决定走 `Host::statement` 还是 `Host::call`。
    fn dispatch_named(
        &mut self,
        prog: &Program,
        fid: usize,
        pc: usize,
        name: &str,
        args: &[Value],
        host: &mut dyn Host,
        as_statement: bool,
    ) -> Result<Value, VmError> {
        if let Some(b) = Builtin::from_name(name) {
            return call_builtin(b, args).map_err(|m| self.err_at(prog, fid, pc, m));
        }
        if let Some(i) = prog.globals.iter().position(|g| g == name) {
            let callable = self.globals.get(i).filter(|v| v.is_callable()).cloned();
            if let Some(v) = callable {
                return self.invoke_value(prog, fid, pc, &v, args, host);
            }
        }
        if as_statement {
            Ok(host.statement(name, args))
        } else {
            Ok(host.call(name, args))
        }
    }

    fn run_code(
        &mut self,
        prog: &Program,
        fid: usize,
        locals: &mut Vec<Value>,
        host: &mut dyn Host,
    ) -> Result<Value, VmError> {
        let code = &prog.funcs[fid].code;
        let base = self.stack.len();
        let mut pc: usize = 0;

        macro_rules! pop_val {
            () => {
                self.stack.pop().unwrap_or(Value::Nil)
            };
        }

        while pc < code.len() {
            self.steps = self.steps.wrapping_add(1);
            self.budget -= 1;
            if self.budget < 0 {
                return Err(self.err_at(
                    prog,
                    fid,
                    pc,
                    "脚本执行超出指令预算（可能有死循环，上限 40 万条/次事件）",
                ));
            }

            match &code[pc] {
                Op::Const(i) => {
                    let v = prog.consts.get(*i as usize).cloned().unwrap_or(Value::Nil);
                    self.stack.push(v);
                }
                Op::Nil => self.stack.push(Value::Nil),
                Op::True => self.stack.push(Value::Bool(true)),
                Op::False => self.stack.push(Value::Bool(false)),
                Op::LoadGlobal(i) => {
                    let i = *i as usize;
                    let name = prog.globals.get(i).map(String::as_str).unwrap_or("?");
                    if self.strict_undefined && !self.initialized.contains(&i) {
                        return Err(self.err_at(
                            prog,
                            fid,
                            pc,
                            format!("未定义变量 '{}'：严格模式下读取前必须先赋值", name),
                        ));
                    }
                    if self.warn_undefined
                        && !self.initialized.contains(&i)
                        && self.warned.insert(i)
                    {
                        self.warnings.push(format!(
                            "第 {} 行: 读取未赋值全局变量 '{}'，按 nil 处理",
                            prog.funcs[fid].positions.get(pc).map(|p| p.0).unwrap_or(0),
                            name
                        ));
                    }
                    let v = self.globals.get(i).cloned().unwrap_or(Value::Nil);
                    self.stack.push(v);
                }
                Op::StoreGlobal(i) => {
                    let v = pop_val!();
                    let i = *i as usize;
                    if i >= self.globals.len() {
                        self.globals.resize(i + 1, Value::Nil);
                    }
                    self.globals[i] = v;
                    self.initialized.insert(i);
                }
                Op::LoadLocal(i) => {
                    let v = locals.get(*i as usize).cloned().unwrap_or(Value::Nil);
                    self.stack.push(v);
                }
                Op::StoreLocal(i) => {
                    let v = pop_val!();
                    let i = *i as usize;
                    if i >= locals.len() {
                        locals.resize(i + 1, Value::Nil);
                    }
                    locals[i] = v;
                }
                Op::Add => {
                    let b = pop_val!();
                    let a = pop_val!();
                    let v = match (&a, &b) {
                        (Value::Str(_), _) | (_, Value::Str(_)) => {
                            Value::Str(format!("{}{}", a.as_str(), b.as_str()))
                        }
                        _ => Value::Num(a.num() + b.num()),
                    };
                    self.stack.push(v);
                }
                Op::Sub => bin_num(self, |a, b| a - b),
                Op::Mul => bin_num(self, |a, b| a * b),
                Op::Div => {
                    let b = pop_val!().num();
                    let a = pop_val!().num();
                    let v = if b == 0.0 { 0.0 } else { a / b };
                    self.stack.push(Value::Num(v));
                }
                Op::Mod => {
                    let b = pop_val!().num();
                    let a = pop_val!().num();
                    let v = if b == 0.0 { 0.0 } else { a % b };
                    self.stack.push(Value::Num(v));
                }
                Op::Eq => {
                    let b = pop_val!();
                    let a = pop_val!();
                    self.stack.push(Value::Bool(a.eq_value(&b)));
                }
                Op::Ne => {
                    let b = pop_val!();
                    let a = pop_val!();
                    self.stack.push(Value::Bool(!a.eq_value(&b)));
                }
                Op::Lt => cmp_num(self, |a, b| a < b),
                Op::Le => cmp_num(self, |a, b| a <= b),
                Op::Gt => cmp_num(self, |a, b| a > b),
                Op::Ge => cmp_num(self, |a, b| a >= b),
                Op::And => {
                    let b = pop_val!();
                    let a = pop_val!();
                    self.stack.push(Value::Bool(a.truthy() && b.truthy()));
                }
                Op::Or => {
                    let b = pop_val!();
                    let a = pop_val!();
                    self.stack.push(Value::Bool(a.truthy() || b.truthy()));
                }
                Op::Neg => {
                    let a = pop_val!();
                    self.stack.push(Value::Num(-a.num()));
                }
                Op::Not => {
                    let a = pop_val!();
                    self.stack.push(Value::Bool(!a.truthy()));
                }
                Op::Jump(t) => {
                    pc = *t as usize;
                    continue;
                }
                Op::JumpFalse(t) => {
                    let a = pop_val!();
                    if !a.truthy() {
                        pc = *t as usize;
                        continue;
                    }
                }
                // 短路 && 的跳转：栈顶为假就跳走并**保留该值**（整式取 a），否则弹掉 a 继续求 b。
                Op::JumpFalsePeek(t) => {
                    let truthy = self
                        .stack
                        .last()
                        .map(|v| v.truthy())
                        .unwrap_or(false);
                    if !truthy {
                        pc = *t as usize;
                        continue;
                    }
                    self.stack.pop();
                }
                // 短路 || 的跳转：栈顶为真就跳走并保留该值，否则弹掉 a 继续求 b。
                Op::JumpTruePeek(t) => {
                    let truthy = self
                        .stack
                        .last()
                        .map(|v| v.truthy())
                        .unwrap_or(false);
                    if truthy {
                        pc = *t as usize;
                        continue;
                    }
                    self.stack.pop();
                }
                Op::Call(id, argc) => {
                    let n = *argc as usize;
                    let mut args = Vec::with_capacity(n);
                    for _ in 0..n {
                        args.push(pop_val!());
                    }
                    args.reverse();
                    let mark = self.stack.len();
                    let r = self.exec(prog, *id as usize, &args, host)?;
                    self.stack.truncate(mark);
                    self.stack.push(r);
                }
                Op::CallValue(argc) => {
                    let n = *argc as usize;
                    let mut args = Vec::with_capacity(n);
                    for _ in 0..n {
                        args.push(pop_val!());
                    }
                    args.reverse();
                    let callee = pop_val!();
                    let mark = self.stack.len();
                    let r = self.invoke_value(prog, fid, pc, &callee, &args, host)?;
                    self.stack.truncate(mark);
                    self.stack.push(r);
                }
                Op::CallHost(h, argc) => {
                    let n = *argc as usize;
                    let mut args = Vec::with_capacity(n);
                    for _ in 0..n {
                        args.push(pop_val!());
                    }
                    args.reverse();
                    let name = prog
                        .host_names
                        .get(*h as usize)
                        .cloned()
                        .unwrap_or_else(|| "?".into());
                    let r = self.dispatch_named(
                        prog, fid, pc, &name, &args, host, false,
                    )?;
                    self.stack.push(r);
                }
                Op::CallHostStmt(h, argc) => {
                    let n = *argc as usize;
                    let mut args = Vec::with_capacity(n);
                    for _ in 0..n {
                        args.push(pop_val!());
                    }
                    args.reverse();
                    let name = prog
                        .host_names
                        .get(*h as usize)
                        .cloned()
                        .unwrap_or_else(|| "?".into());
                    let r = self.dispatch_named(
                        prog, fid, pc, &name, &args, host, true,
                    )?;
                    self.stack.push(r);
                }
                Op::EmbedCall(lang, argc, as_stmt) => {
                    let n = *argc as usize;
                    let mut args = Vec::with_capacity(n);
                    for _ in 0..n {
                        args.push(pop_val!());
                    }
                    args.reverse();
                    let lang_enum = match *lang {
                        0 => EmbedLang::Lua,
                        1 => EmbedLang::Python,
                        _ => EmbedLang::Lua,
                    };

                    // 参数校验：恰好一个，且求值为字符串（字面量主路径；变量持有字符串也接受）。
                    if n != 1 {
                        let e = EmbedError::new(
                            lang_enum,
                            EmbedErrorKind::Runtime,
                            0,
                            format!("内嵌调用需要恰好 1 个字符串参数，实际为 {n} 个"),
                        );
                        return Err(self.embed_error(prog, fid, pc, e));
                    }
                    let source = match &args[0] {
                        Value::Str(s) => s.clone(),
                        other => {
                            let e = EmbedError::new(
                                lang_enum,
                                EmbedErrorKind::Runtime,
                                0,
                                format!(
                                    "内嵌参数必须是字符串（字面量），实际为 {}",
                                    other.type_name()
                                ),
                            );
                            return Err(self.embed_error(prog, fid, pc, e));
                        }
                    };

                    let result = crate::embed::invoke(
                        lang_enum,
                        &source,
                        DEFAULT_BUDGET_MS,
                        *as_stmt == 1,
                        host,
                    );
                    match result {
                        Ok(v) => {
                            // 语句形式（as_stmt=1）不压栈；表达式形式压回结果。
                            if *as_stmt == 0 {
                                self.stack.push(v);
                            }
                        }
                        Err(e) => return Err(self.embed_error(prog, fid, pc, e)),
                    }
                }
                Op::ArrayLit(n) => {
                    let n = *n as usize;
                    let mut items = Vec::with_capacity(n);
                    for _ in 0..n {
                        items.push(pop_val!());
                    }
                    items.reverse();
                    self.stack
                        .push(Value::Arr(Rc::new(RefCell::new(items))));
                }
                Op::MapLit(n) => {
                    let n = *n as usize;
                    let mut map = HashMap::with_capacity(n);
                    for _ in 0..n {
                        let value = pop_val!();
                        let key = pop_val!();
                        map.insert(key.as_str(), value);
                    }
                    self.stack.push(Value::Map(Rc::new(RefCell::new(map))));
                }
                Op::IndexGet => {
                    let key = pop_val!();
                    let obj = pop_val!();
                    let v = index_get(&obj, &key)
                        .map_err(|m| self.err_at(prog, fid, pc, m))?;
                    self.stack.push(v);
                }
                Op::IndexSet => {
                    let value = pop_val!();
                    let key = pop_val!();
                    let obj = pop_val!();
                    index_set(&obj, &key, value)
                        .map_err(|m| self.err_at(prog, fid, pc, m))?;
                }
                Op::Len => {
                    let obj = pop_val!();
                    let n = match &obj {
                        Value::Arr(a) => a.borrow().len(),
                        Value::Map(m) => m.borrow().len(),
                        Value::Str(s) => s.chars().count(),
                        _ => 0,
                    };
                    self.stack.push(Value::Num(n as f64));
                }
                Op::ArrPush => {
                    let value = pop_val!();
                    let obj = pop_val!();
                    let arr = as_arr(&obj)
                        .map_err(|m| self.err_at(prog, fid, pc, m))?;
                    let mut a = arr.borrow_mut();
                    a.push(value);
                    self.stack.push(Value::Num(a.len() as f64));
                }
                Op::ArrPop => {
                    let obj = pop_val!();
                    let arr = as_arr(&obj)
                        .map_err(|m| self.err_at(prog, fid, pc, m))?;
                    let v = arr.borrow_mut().pop().unwrap_or(Value::Nil);
                    self.stack.push(v);
                }
                Op::MapHas => {
                    let key = pop_val!();
                    let obj = pop_val!();
                    let b = match &obj {
                        Value::Map(m) => m.borrow().contains_key(&key.as_str()),
                        _ => false,
                    };
                    self.stack.push(Value::Bool(b));
                }
                Op::MapKeys => {
                    let obj = pop_val!();
                    let map = match &obj {
                        Value::Map(m) => m,
                        _ => {
                            return Err(self.err_at(
                                prog,
                                fid,
                                pc,
                                "keys() 要求字典参数",
                            ))
                        }
                    };
                    let keys: Vec<Value> = map
                        .borrow()
                        .keys()
                        .map(|k| Value::Str(k.clone()))
                        .collect();
                    self.stack
                        .push(Value::Arr(Rc::new(RefCell::new(keys))));
                }
                Op::Return => {
                    let v = if self.stack.len() > base {
                        self.stack.pop().unwrap_or(Value::Nil)
                    } else {
                        Value::Nil
                    };
                    self.stack.truncate(base);
                    return Ok(v);
                }
                Op::Pop => {
                    if self.stack.len() > base {
                        self.stack.pop();
                    }
                }
            }
            pc += 1;
        }
        let v = if self.stack.len() > base {
            self.stack.pop().unwrap_or(Value::Nil)
        } else {
            Value::Nil
        };
        self.stack.truncate(base);
        Ok(v)
    }
}

fn as_arr(v: &Value) -> Result<Rc<RefCell<Vec<Value>>>, String> {
    match v {
        Value::Arr(a) => Ok(a.clone()),
        _ => Err("push/pop 要求数组参数".into()),
    }
}

fn index_get(obj: &Value, key: &Value) -> Result<Value, String> {
    match obj {
        Value::Arr(a) => {
            let idx = key.num();
            if idx < 0.0 || idx.fract() != 0.0 {
                return Err(format!("数组下标必须是非负整数，得到 {}", idx));
            }
            let i = idx as usize;
            let a = a.borrow();
            if i >= a.len() {
                return Err(format!(
                    "数组下标越界：index {}，长度 {}",
                    i,
                    a.len()
                ));
            }
            Ok(a[i].clone())
        }
        Value::Map(m) => {
            let k = key.as_str();
            Ok(m.borrow().get(&k).cloned().unwrap_or(Value::Nil))
        }
        Value::Str(s) => {
            // 字符串取下标：数字或数字串按字符取；**非数字键返回 nil**（对应 JS
            // `"abc".foo === undefined`）。旧实现无条件 `key.num()`，非数字键被当成
            // 0，于是 `'E'.cfg` 静默返回首个字符 'E'，转译件的可选字段探测
            // （`el.cfg?.x`）会误判成"字段存在"。
            let idx = match key {
                Value::Str(k) => match k.trim().parse::<f64>() {
                    Ok(v) => v,
                    Err(_) => return Ok(Value::Nil),
                },
                other => other.num(),
            };
            if idx < 0.0 || idx.fract() != 0.0 {
                return Ok(Value::Nil);
            }
            let i = idx as usize;
            Ok(s
                .chars()
                .nth(i)
                .map(|c| Value::Str(c.to_string()))
                .unwrap_or(Value::Nil))
        }
        _ => Err("下标访问要求数组、字典或字符串".into()),
    }
}

fn index_set(obj: &Value, key: &Value, value: Value) -> Result<(), String> {
    match obj {
        Value::Arr(a) => {
            let idx = key.num();
            if idx < 0.0 || idx.fract() != 0.0 {
                return Err(format!("数组下标必须是非负整数，得到 {}", idx));
            }
            let i = idx as usize;
            let mut a = a.borrow_mut();
            if i >= a.len() {
                return Err(format!(
                    "数组下标越界：index {}，长度 {}（不能用下标写越界位置，请用 push）",
                    i,
                    a.len()
                ));
            }
            a[i] = value;
            Ok(())
        }
        Value::Map(m) => {
            m.borrow_mut().insert(key.as_str(), value);
            Ok(())
        }
        _ => Err("下标赋值要求数组或字典".into()),
    }
}

fn bin_num(vm: &mut Vm, f: impl Fn(f64, f64) -> f64) {
    let b = vm.stack.pop().unwrap_or(Value::Nil);
    let a = vm.stack.pop().unwrap_or(Value::Nil);
    vm.stack.push(Value::Num(f(a.num(), b.num())));
}

fn cmp_num(vm: &mut Vm, f: impl Fn(f64, f64) -> bool) {
    let b = vm.stack.pop().unwrap_or(Value::Nil);
    let a = vm.stack.pop().unwrap_or(Value::Nil);
    vm.stack.push(Value::Bool(f(a.num(), b.num())));
}

// ───────────────────────────── 内建函数 ─────────────────────────────

fn call_builtin(b: Builtin, args: &[Value]) -> Result<Value, String> {
    match b {
        Builtin::Len => Ok(Value::Num(len_of(args.first()) as f64)),
        Builtin::Push => {
            let arr = as_arr(args.get(0).unwrap_or(&Value::Nil))?;
            let v = args.get(1).cloned().unwrap_or(Value::Nil);
            let mut a = arr.borrow_mut();
            a.push(v);
            Ok(Value::Num(a.len() as f64))
        }
        Builtin::Pop => {
            let arr = as_arr(args.get(0).unwrap_or(&Value::Nil))?;
            let popped = arr.borrow_mut().pop().unwrap_or(Value::Nil);
            Ok(popped)
        }
        Builtin::Has => {
            let m = match args.get(0).unwrap_or(&Value::Nil) {
                Value::Map(m) => m,
                _ => return Err("has(d, k) 要求字典参数".into()),
            };
            let key = args.get(1).map(Value::as_str).unwrap_or_default();
            Ok(Value::Bool(m.borrow().contains_key(&key)))
        }
        Builtin::Keys => {
            let m = match args.get(0).unwrap_or(&Value::Nil) {
                Value::Map(m) => m,
                _ => return Err("keys(d) 要求字典参数".into()),
            };
            let keys: Vec<Value> = m
                .borrow()
                .keys()
                .map(|k| Value::Str(k.clone()))
                .collect();
            Ok(Value::Arr(Rc::new(RefCell::new(keys))))
        }
        Builtin::Substr => {
            let s = args.first().map(Value::as_str).unwrap_or_default();
            let chars: Vec<char> = s.chars().collect();
            let mut start = args
                .get(1)
                .map(|v| v.num())
                .unwrap_or(0.0)
                .max(0.0) as usize;
            if start > chars.len() {
                start = chars.len();
            }
            let end = match args.get(2) {
                Some(l) => {
                    let len = l.num().max(0.0) as usize;
                    (start + len).min(chars.len())
                }
                None => chars.len(),
            };
            Ok(Value::Str(chars[start..end].iter().collect()))
        }
        Builtin::Find => {
            let hay = args.first().map(Value::as_str).unwrap_or_default();
            let needle = args.get(1).map(Value::as_str).unwrap_or_default();
            if needle.is_empty() {
                return Ok(Value::Num(0.0));
            }
            match hay.find(&needle) {
                Some(byte) => {
                    let char_idx = hay[..byte].chars().count();
                    Ok(Value::Num(char_idx as f64))
                }
                None => Ok(Value::Num(-1.0)),
            }
        }
        Builtin::Format => {
            let tmpl = args.first().map(Value::as_str).unwrap_or_default();
            Ok(Value::Str(format_template(&tmpl, args)))
        }
        Builtin::Split => {
            let s = args.first().map(Value::as_str).unwrap_or_default();
            let sep = args.get(1).map(Value::as_str).unwrap_or_default();
            let parts: Vec<Value> = if sep.is_empty() {
                s.chars().map(|c| Value::Str(c.to_string())).collect()
            } else {
                s.split(&sep)
                    .map(|p| Value::Str(p.to_string()))
                    .collect()
            };
            Ok(Value::Arr(Rc::new(RefCell::new(parts))))
        }
        Builtin::Trim => Ok(Value::Str(
            args.first().map(|v| v.as_str().trim().to_string()).unwrap_or_default(),
        )),
        Builtin::Upper => Ok(Value::Str(
            args.first().map(|v| v.as_str().to_uppercase()).unwrap_or_default(),
        )),
        Builtin::Lower => Ok(Value::Str(
            args.first().map(|v| v.as_str().to_lowercase()).unwrap_or_default(),
        )),
        // ── 数学库（与 JS Math.* 同名同义；除零/非法输入按 f64 语义返回 NaN，不 panic） ──
        Builtin::Sin => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).sin())),
        Builtin::Cos => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).cos())),
        Builtin::Tan => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).tan())),
        Builtin::Asin => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).asin())),
        Builtin::Acos => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).acos())),
        Builtin::Atan => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).atan())),
        Builtin::Atan2 => {
            // JS `Math.atan2(y, x)`：第一个参数是 y。f64 版语义逐位一致。
            let y = args.first().map(|v| v.num()).unwrap_or(0.0);
            let x = args.get(1).map(|v| v.num()).unwrap_or(0.0);
            Ok(Value::Num(y.atan2(x)))
        }
        Builtin::Hypot => {
            // JS `Math.hypot(...)`：多参平方和开方。逐项 f64::hypot 折叠，
            // 两参时与 `Math.hypot(a,b)` 完全一致（deepwood.js:19-22 只用两参）。
            let mut acc = 0.0f64;
            for v in args.iter() {
                acc = acc.hypot(v.num());
            }
            Ok(Value::Num(acc))
        }
        Builtin::Sqrt => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).sqrt())),
        Builtin::Abs => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).abs())),
        Builtin::Floor => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).floor())),
        Builtin::Ceil => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).ceil())),
        Builtin::Round => Ok(Value::Num(args.first().map(|v| v.num()).unwrap_or(0.0).round())),
        Builtin::Min => {
            // JS `Math.min(a,b,c,...)` 变参：旧实现只看前两个参数，第三个起被**静默忽略**，
            // 转译件 `Math.min(a,b,c)`（projectiles.js 的 impact 三向取最小）会算错却不报错。
            let mut acc = f64::INFINITY;
            for v in args.iter() {
                acc = acc.min(v.num());
            }
            Ok(Value::Num(acc))
        }
        Builtin::Max => {
            let mut acc = f64::NEG_INFINITY;
            for v in args.iter() {
                acc = acc.max(v.num());
            }
            Ok(Value::Num(acc))
        }
        Builtin::Pow => {
            let a = args.first().map(|v| v.num()).unwrap_or(0.0);
            let b = args.get(1).map(|v| v.num()).unwrap_or(0.0);
            Ok(Value::Num(a.powf(b)))
        }
        Builtin::ToInt32 => {
            let a = args.first().map(|v| v.num()).unwrap_or(0.0);
            Ok(Value::Num(js_to_int32(a) as f64))
        }
        Builtin::ToUint32 => {
            let a = args.first().map(|v| v.num()).unwrap_or(0.0);
            Ok(Value::Num(js_to_uint32(a) as f64))
        }
        Builtin::Band => {
            let a = args.first().map(|v| v.num()).unwrap_or(0.0);
            let b = args.get(1).map(|v| v.num()).unwrap_or(0.0);
            Ok(Value::Num((js_to_int32(a) & js_to_int32(b)) as f64))
        }
        Builtin::Bor => {
            let a = args.first().map(|v| v.num()).unwrap_or(0.0);
            let b = args.get(1).map(|v| v.num()).unwrap_or(0.0);
            Ok(Value::Num((js_to_int32(a) | js_to_int32(b)) as f64))
        }
        Builtin::Bxor => {
            let a = args.first().map(|v| v.num()).unwrap_or(0.0);
            let b = args.get(1).map(|v| v.num()).unwrap_or(0.0);
            Ok(Value::Num((js_to_int32(a) ^ js_to_int32(b)) as f64))
        }
        Builtin::Shl => {
            let a = args.first().map(|v| v.num()).unwrap_or(0.0);
            let b = args.get(1).map(|v| v.num()).unwrap_or(0.0);
            let shift = (js_to_uint32(b) & 31) as u32;
            Ok(Value::Num((js_to_int32(a) << shift) as f64))
        }
        Builtin::Shr => {
            let a = args.first().map(|v| v.num()).unwrap_or(0.0);
            let b = args.get(1).map(|v| v.num()).unwrap_or(0.0);
            let shift = (js_to_uint32(b) & 31) as u32;
            Ok(Value::Num((js_to_int32(a) >> shift) as f64))
        }
        Builtin::Ushr => {
            let a = args.first().map(|v| v.num()).unwrap_or(0.0);
            let b = args.get(1).map(|v| v.num()).unwrap_or(0.0);
            let shift = (js_to_uint32(b) & 31) as u32;
            Ok(Value::Num((js_to_uint32(a) >> shift) as f64))
        }
        Builtin::Imul => {
            let a = args.first().map(|v| v.num()).unwrap_or(0.0);
            let b = args.get(1).map(|v| v.num()).unwrap_or(0.0);
            Ok(Value::Num(
                js_to_int32(a).wrapping_mul(js_to_int32(b)) as f64
            ))
        }
        // same(a, b)：引用同一性（对象/函数按地址，标量按值）。
        // 对应 JS `===` 在对象上的语义，`==` 仍是深比较（vm.rs 的 Value::eq）。
        Builtin::Same => {
            let a = args.first().unwrap_or(&Value::Nil);
            let b = args.get(1).unwrap_or(&Value::Nil);
            Ok(Value::Bool(a.same(b)))
        }
        // splice(arr, start, deleteCount, ...items) -> 被删数组
        // JS 语义：负数 start 从末尾算；deleteCount 省略则删到尾；返回值是被删元素的新数组。
        Builtin::Splice => {
            let arr = as_arr(args.get(0).unwrap_or(&Value::Nil))?;
            let len = arr.borrow().len() as i64;
            let raw_start = args.get(1).map(|v| v.num()).unwrap_or(0.0);
            let start_i = if raw_start.is_nan() { 0 } else { raw_start.trunc() as i64 };
            let start = if start_i < 0 {
                (len + start_i).max(0)
            } else {
                start_i.min(len)
            };
            let del = match args.get(2) {
                None => len - start,
                Some(v) => {
                    let d = v.num();
                    if d.is_nan() || d < 0.0 {
                        0
                    } else {
                        (d.trunc() as i64).min(len - start)
                    }
                }
            };
            let items: Vec<Value> = args.iter().skip(3).cloned().collect();
            let mut a = arr.borrow_mut();
            let removed: Vec<Value> = a
                .splice(start as usize..(start + del) as usize, items)
                .collect();
            Ok(Value::Arr(Rc::new(RefCell::new(removed))))
        }
        // random() -> [0,1)：先消费注入序列（对拍回放），否则推进内置 mulberry32。
        Builtin::Random => Ok(Value::Num(random_next())),
    }
}

// ─────────────────────────── 随机数（可注入） ───────────────────────────
//
// `random()` 的两种用途：
// 1. 游戏运行：默认 mulberry32 序列（算法与 `refs/engine-main/src/core/util.js` 的
//    mulberry32 位运算一致，同种子同序列）；
// 2. 对拍：`set_random_sequence` 注入 JS 侧 `Math.random()` 实际吐出的序列，
//    让 BECF 侧逐次消费同一串值，从而把"随机"从对拍里消掉。

thread_local! {
    static RANDOM_STATE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static RANDOM_QUEUE: std::cell::RefCell<std::collections::VecDeque<f64>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

/// 设定 `random()` 的 mulberry32 种子（注入序列为空时生效）。
pub fn set_random_seed(seed: u32) {
    RANDOM_STATE.with(|s| s.set(seed));
}

/// 注入一串固定随机值：`random()` 依次消费，耗尽后回到种子序列。
/// 用于对拍：把 JS 侧 `Math.random()` 的实跑序列喂进来。
pub fn set_random_sequence(seq: Vec<f64>) {
    RANDOM_QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        q.clear();
        q.extend(seq);
    });
}

/// 清空注入序列。
pub fn clear_random_sequence() {
    RANDOM_QUEUE.with(|q| q.borrow_mut().clear());
}

/// 取下一个随机值。
pub fn random_next() -> f64 {
    if let Some(v) = RANDOM_QUEUE.with(|q| q.borrow_mut().pop_front()) {
        return v;
    }
    RANDOM_STATE.with(|cell| {
        // mulberry32（与 core/util.js 同位运算一致）
        let a = cell.get().wrapping_add(0x6D2B_79F5);
        cell.set(a);
        let mut t = (a ^ (a >> 15)).wrapping_mul(1 | a);
        t = t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t)) ^ t;
        ((t ^ (t >> 14)) as f64) / 4_294_967_296.0
    })
}

/// JS ToInt32：先截断小数，再按 2^32 取模，最后映射到有符号区间。
fn js_to_int32(x: f64) -> i32 {
    js_to_uint32(x) as i32
}

/// JS ToUint32。
fn js_to_uint32(x: f64) -> u32 {
    if !x.is_finite() || x == 0.0 {
        return 0;
    }
    let int = x.trunc();
    let m = int % 4294967296.0;
    let u = if m < 0.0 { m + 4294967296.0 } else { m };
    u as u32
}

fn len_of(v: Option<&Value>) -> usize {
    match v {
        Some(Value::Arr(a)) => a.borrow().len(),
        Some(Value::Map(m)) => m.borrow().len(),
        Some(Value::Str(s)) => s.chars().count(),
        _ => 0,
    }
}

/// 格式化模板：`{}` 按顺序替换；`{0}`/`{1}` 按显式下标替换；
/// `{{` / `}}` 转义为字面花括号。参数从 args[1] 开始（args[0] 是模板）。
fn format_template(tmpl: &str, args: &[Value]) -> String {
    let mut out = String::with_capacity(tmpl.len());
    let mut auto = 0usize;
    let mut chars = tmpl.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            if chars.peek() == Some(&'{') {
                chars.next();
                out.push('{');
                continue;
            }
            let mut num = String::new();
            let mut closed = false;
            for d in chars.by_ref() {
                if d == '}' {
                    closed = true;
                    break;
                }
                num.push(d);
            }
            if !closed {
                out.push('{');
                out.push_str(&num);
                continue;
            }
            let idx: Option<usize> = if num.is_empty() {
                Some(auto)
            } else {
                num.parse::<usize>().ok()
            };
            if let Some(i) = idx {
                if let Some(v) = args.get(i + 1) {
                    out.push_str(&v.as_str());
                }
                if num.is_empty() {
                    auto += 1;
                }
            } else {
                out.push('{');
                out.push_str(&num);
                out.push('}');
            }
        } else if c == '}' {
            if chars.peek() == Some(&'}') {
                chars.next();
                out.push('}');
            } else {
                out.push('}');
            }
        } else {
            out.push(c);
        }
    }
    out
}
