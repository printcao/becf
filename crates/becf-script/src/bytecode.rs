//! BECF 字节码发布容器（`.becfbc`）。
//!
//! 发布包只加载本容器，不再在 DLL 里放 `.becf` 源码。布局是自描述的二进制，
//! 版本/长度/枚举值都做边界检查；`--strip` 版本丢弃函数源码位置表和源文件名，
//! 只保留运行所需的事件/全局/常量/指令。
//!
//! 设计目标不是兼容旧文本格式，而是把词法/语法/常量池/函数表在打包期做完，
//! 运行时只做反序列化与 VM 执行。

use crate::compiler::{FuncProto, Op, Program};
use crate::vm::{Builtin, Value};
use std::collections::HashMap;

pub const MAGIC: &[u8; 8] = b"BECFBC01";
pub const VERSION: u32 = 1;
pub const FLAG_STRIPPED: u32 = 1;

fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}
fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_str(out: &mut Vec<u8>, s: &str) {
    put_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}
fn get_u8(b: &[u8], at: &mut usize) -> Result<u8, String> {
    let v = *b.get(*at).ok_or_else(|| "字节码损坏：u8 越界".to_string())?;
    *at += 1;
    Ok(v)
}
fn get_u16(b: &[u8], at: &mut usize) -> Result<u16, String> {
    if *at + 2 > b.len() { return Err("字节码损坏：u16 越界".into()); }
    let v = u16::from_le_bytes([b[*at], b[*at + 1]]);
    *at += 2;
    Ok(v)
}
fn get_u32(b: &[u8], at: &mut usize) -> Result<u32, String> {
    if *at + 4 > b.len() { return Err("字节码损坏：u32 越界".into()); }
    let v = u32::from_le_bytes([b[*at], b[*at + 1], b[*at + 2], b[*at + 3]]);
    *at += 4;
    Ok(v)
}
fn get_str(b: &[u8], at: &mut usize) -> Result<String, String> {
    let n = get_u32(b, at)? as usize;
    if *at + n > b.len() { return Err("字节码损坏：字符串越界".into()); }
    let s = std::str::from_utf8(&b[*at..*at + n])
        .map_err(|e| format!("字节码损坏：字符串不是 UTF-8（{e}）"))?
        .to_string();
    *at += n;
    Ok(s)
}

fn put_value(out: &mut Vec<u8>, v: &Value) -> Result<(), String> {
    match v {
        Value::Nil => put_u8(out, 0),
        Value::Bool(x) => { put_u8(out, 1); put_u8(out, *x as u8); }
        Value::Num(x) => { put_u8(out, 2); out.extend_from_slice(&x.to_le_bytes()); }
        Value::Str(s) => { put_u8(out, 3); put_str(out, s); }
        Value::Arr(a) => {
            put_u8(out, 4);
            let a = a.borrow();
            put_u32(out, a.len() as u32);
            for x in a.iter() { put_value(out, x)?; }
        }
        Value::Map(m) => {
            put_u8(out, 5);
            let m = m.borrow();
            put_u32(out, m.len() as u32);
            for (k, x) in m.iter() {
                put_str(out, k);
                put_value(out, x)?;
            }
        }
        Value::Func(i) => { put_u8(out, 6); put_u32(out, *i as u32); }
        Value::HostFn(i) => { put_u8(out, 7); put_u16(out, *i); }
        Value::Builtin(b) => { put_u8(out, 8); put_str(out, b.name()); }
    }
    Ok(())
}

fn get_value(b: &[u8], at: &mut usize) -> Result<Value, String> {
    match get_u8(b, at)? {
        0 => Ok(Value::Nil),
        1 => Ok(Value::Bool(get_u8(b, at)? != 0)),
        2 => {
            if *at + 8 > b.len() { return Err("字节码损坏：f64 越界".into()); }
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[*at..*at + 8]);
            *at += 8;
            Ok(Value::Num(f64::from_le_bytes(a)))
        }
        3 => Ok(Value::Str(get_str(b, at)?)),
        4 => {
            let n = get_u32(b, at)? as usize;
            let mut a = Vec::with_capacity(n);
            for _ in 0..n { a.push(get_value(b, at)?); }
            Ok(Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(a))))
        }
        5 => {
            let n = get_u32(b, at)? as usize;
            let mut m = HashMap::with_capacity(n);
            for _ in 0..n {
                let k = get_str(b, at)?;
                m.insert(k, get_value(b, at)?);
            }
            Ok(Value::Map(std::rc::Rc::new(std::cell::RefCell::new(m))))
        }
        6 => Ok(Value::Func(get_u32(b, at)? as usize)),
        7 => Ok(Value::HostFn(get_u16(b, at)?)),
        8 => {
            let name = get_str(b, at)?;
            Builtin::from_name(&name)
                .map(Value::Builtin)
                .ok_or_else(|| format!("字节码损坏：未知 builtin {name}"))
        }
        t => Err(format!("字节码损坏：未知常量 tag {t}")),
    }
}

fn put_op(out: &mut Vec<u8>, op: &Op) {
    match op {
        Op::Const(i) => { put_u8(out, 0); put_u16(out, *i); }
        Op::Nil => put_u8(out, 1),
        Op::True => put_u8(out, 2),
        Op::False => put_u8(out, 3),
        Op::LoadGlobal(i) => { put_u8(out, 4); put_u16(out, *i); }
        Op::StoreGlobal(i) => { put_u8(out, 5); put_u16(out, *i); }
        Op::LoadLocal(i) => { put_u8(out, 6); put_u16(out, *i); }
        Op::StoreLocal(i) => { put_u8(out, 7); put_u16(out, *i); }
        Op::Add => put_u8(out, 8),
        Op::Sub => put_u8(out, 9),
        Op::Mul => put_u8(out, 10),
        Op::Div => put_u8(out, 11),
        Op::Mod => put_u8(out, 12),
        Op::Eq => put_u8(out, 13),
        Op::Ne => put_u8(out, 14),
        Op::Lt => put_u8(out, 15),
        Op::Le => put_u8(out, 16),
        Op::Gt => put_u8(out, 17),
        Op::Ge => put_u8(out, 18),
        Op::And => put_u8(out, 19),
        Op::Or => put_u8(out, 20),
        Op::Neg => put_u8(out, 21),
        Op::Not => put_u8(out, 22),
        Op::Jump(i) => { put_u8(out, 23); put_u32(out, *i); }
        Op::JumpFalse(i) => { put_u8(out, 24); put_u32(out, *i); }
        Op::JumpFalsePeek(i) => { put_u8(out, 41); put_u32(out, *i); }
        Op::JumpTruePeek(i) => { put_u8(out, 42); put_u32(out, *i); }
        Op::Call(a, b) => { put_u8(out, 25); put_u16(out, *a); put_u8(out, *b); }
        Op::CallHost(a, b) => { put_u8(out, 26); put_u16(out, *a); put_u8(out, *b); }
        Op::CallHostStmt(a, b) => { put_u8(out, 27); put_u16(out, *a); put_u8(out, *b); }
        Op::EmbedCall(a, b, c) => { put_u8(out, 28); put_u8(out, *a); put_u8(out, *b); put_u8(out, *c); }
        Op::CallValue(a) => { put_u8(out, 29); put_u8(out, *a); }
        Op::Return => put_u8(out, 30),
        Op::Pop => put_u8(out, 31),
        Op::ArrayLit(i) => { put_u8(out, 32); put_u16(out, *i); }
        Op::MapLit(i) => { put_u8(out, 33); put_u16(out, *i); }
        Op::IndexGet => put_u8(out, 34),
        Op::IndexSet => put_u8(out, 35),
        Op::Len => put_u8(out, 36),
        Op::ArrPush => put_u8(out, 37),
        Op::ArrPop => put_u8(out, 38),
        Op::MapHas => put_u8(out, 39),
        Op::MapKeys => put_u8(out, 40),
    }
}

fn get_op(b: &[u8], at: &mut usize) -> Result<Op, String> {
    Ok(match get_u8(b, at)? {
        0 => Op::Const(get_u16(b, at)?),
        1 => Op::Nil,
        2 => Op::True,
        3 => Op::False,
        4 => Op::LoadGlobal(get_u16(b, at)?),
        5 => Op::StoreGlobal(get_u16(b, at)?),
        6 => Op::LoadLocal(get_u16(b, at)?),
        7 => Op::StoreLocal(get_u16(b, at)?),
        8 => Op::Add,
        9 => Op::Sub,
        10 => Op::Mul,
        11 => Op::Div,
        12 => Op::Mod,
        13 => Op::Eq,
        14 => Op::Ne,
        15 => Op::Lt,
        16 => Op::Le,
        17 => Op::Gt,
        18 => Op::Ge,
        19 => Op::And,
        20 => Op::Or,
        21 => Op::Neg,
        22 => Op::Not,
        23 => Op::Jump(get_u32(b, at)?),
        24 => Op::JumpFalse(get_u32(b, at)?),
        41 => Op::JumpFalsePeek(get_u32(b, at)?),
        42 => Op::JumpTruePeek(get_u32(b, at)?),
        25 => Op::Call(get_u16(b, at)?, get_u8(b, at)?),
        26 => Op::CallHost(get_u16(b, at)?, get_u8(b, at)?),
        27 => Op::CallHostStmt(get_u16(b, at)?, get_u8(b, at)?),
        28 => Op::EmbedCall(get_u8(b, at)?, get_u8(b, at)?, get_u8(b, at)?),
        29 => Op::CallValue(get_u8(b, at)?),
        30 => Op::Return,
        31 => Op::Pop,
        32 => Op::ArrayLit(get_u16(b, at)?),
        33 => Op::MapLit(get_u16(b, at)?),
        34 => Op::IndexGet,
        35 => Op::IndexSet,
        36 => Op::Len,
        37 => Op::ArrPush,
        38 => Op::ArrPop,
        39 => Op::MapHas,
        40 => Op::MapKeys,
        t => return Err(format!("字节码损坏：未知指令 tag {t}")),
    })
}

impl Program {
    /// 打包为 `.becfbc`。`strip=true` 时丢弃函数源码位置表和源文件名。
    pub fn to_bytes(&self, strip: bool) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        put_u32(&mut out, VERSION);
        put_u32(&mut out, if strip { FLAG_STRIPPED } else { 0 });

        put_str(&mut out, if strip { "" } else { &self.source_name });
        put_u32(&mut out, self.consts.len() as u32);
        for v in &self.consts { put_value(&mut out, v)?; }

        put_u32(&mut out, self.globals.len() as u32);
        for s in &self.globals { put_str(&mut out, s); }
        put_u32(&mut out, self.host_names.len() as u32);
        for s in &self.host_names { put_str(&mut out, s); }

        put_u32(&mut out, self.funcs.len() as u32);
        for f in &self.funcs {
            put_str(&mut out, &f.name);
            put_u8(&mut out, f.params);
            put_u16(&mut out, f.locals);
            put_u32(&mut out, f.code.len() as u32);
            for op in &f.code { put_op(&mut out, op); }
            if strip {
                put_u32(&mut out, 0);
            } else {
                put_u32(&mut out, f.positions.len() as u32);
                for (line, col) in &f.positions {
                    put_u32(&mut out, *line);
                    put_u32(&mut out, *col);
                }
            }
        }

        put_u32(&mut out, self.events.len() as u32);
        for (k, i) in &self.events {
            put_str(&mut out, k);
            put_u32(&mut out, *i as u32);
        }
        put_u8(&mut out, self.init.is_some() as u8);
        if let Some(i) = self.init { put_u32(&mut out, i as u32); }
        put_u32(&mut out, self.library_inits.len() as u32);
        for i in &self.library_inits { put_u32(&mut out, *i as u32); }
        Ok(out)
    }

    /// 删除从未被 `Op::Const` 引用的常量，并重写剩余 `Const` 索引。
    ///
    /// 注意：`ArrayLit/MapLit` 的 u16 操作数是元素个数（不是常量池索引），
    /// 因此常量池的唯一代码引用来源是 `Op::Const`。事件表/init/library_inits
    /// 引用的是函数 ID，不受影响。返回被删除的常量个数。
    pub fn prune_unused_constants(&mut self) -> usize {
        let n = self.consts.len();
        if n == 0 {
            return 0;
        }
        let mut used = vec![false; n];
        for f in &self.funcs {
            for op in &f.code {
                if let Op::Const(i) = op {
                    let idx = *i as usize;
                    if idx < n {
                        used[idx] = true;
                    }
                }
            }
        }

        let mut remap = vec![u16::MAX; n];
        let mut kept: Vec<Value> = Vec::with_capacity(n);
        for (old, is_used) in used.iter().enumerate() {
            if *is_used {
                remap[old] = kept.len() as u16;
                kept.push(self.consts[old].clone());
            }
        }
        let removed = n - kept.len();
        if removed == 0 {
            return 0;
        }

        for f in &mut self.funcs {
            for op in &mut f.code {
                if let Op::Const(i) = op {
                    let new = remap[*i as usize];
                    // 理论上不会是 MAX（被引用的常量一定在 kept 中）；防御性跳过。
                    if new != u16::MAX {
                        *i = new;
                    }
                }
            }
        }
        self.consts = kept;
        removed
    }

    /// 从 `.becfbc` 反序列化；任何截断/坏 tag 都返回人话错误，不 panic。
    pub fn from_bytes(bytes: &[u8]) -> Result<Program, String> {
        if bytes.len() < 8 + 8 || &bytes[..8] != MAGIC {
            return Err("BECFBC 魔数错误（不是合法的 BECF 字节码）".into());
        }
        let mut at = 8;
        let version = get_u32(bytes, &mut at)?;
        if version != VERSION {
            return Err(format!("BECFBC 版本不符：期望 {VERSION} 实际 {version}"));
        }
        let flags = get_u32(bytes, &mut at)?;
        let source_name = get_str(bytes, &mut at)?;

        let n = get_u32(bytes, &mut at)? as usize;
        if n > 1_000_000 { return Err("BECFBC 常量数量异常".into()); }
        let mut consts = Vec::with_capacity(n);
        for _ in 0..n { consts.push(get_value(bytes, &mut at)?); }

        let n = get_u32(bytes, &mut at)? as usize;
        let mut globals = Vec::with_capacity(n);
        for _ in 0..n { globals.push(get_str(bytes, &mut at)?); }
        let n = get_u32(bytes, &mut at)? as usize;
        let mut host_names = Vec::with_capacity(n);
        for _ in 0..n { host_names.push(get_str(bytes, &mut at)?); }

        let n = get_u32(bytes, &mut at)? as usize;
        if n > 1_000_000 { return Err("BECFBC 函数数量异常".into()); }
        let mut funcs = Vec::with_capacity(n);
        for _ in 0..n {
            let name = get_str(bytes, &mut at)?;
            let params = get_u8(bytes, &mut at)?;
            let locals = get_u16(bytes, &mut at)?;
            let code_len = get_u32(bytes, &mut at)? as usize;
            let mut code = Vec::with_capacity(code_len);
            for _ in 0..code_len { code.push(get_op(bytes, &mut at)?); }
            let pos_len = get_u32(bytes, &mut at)? as usize;
            let mut positions = Vec::with_capacity(pos_len);
            for _ in 0..pos_len {
                positions.push((get_u32(bytes, &mut at)?, get_u32(bytes, &mut at)?));
            }
            funcs.push(FuncProto { name, params, locals, code, positions });
        }

        let n = get_u32(bytes, &mut at)? as usize;
        let mut events = HashMap::with_capacity(n);
        for _ in 0..n {
            let k = get_str(bytes, &mut at)?;
            events.insert(k, get_u32(bytes, &mut at)? as usize);
        }
        let init = if get_u8(bytes, &mut at)? != 0 {
            Some(get_u32(bytes, &mut at)? as usize)
        } else {
            None
        };
        let library_init_count = get_u32(bytes, &mut at)? as usize;
        let mut library_inits = Vec::with_capacity(library_init_count);
        for _ in 0..library_init_count {
            library_inits.push(get_u32(bytes, &mut at)? as usize);
        }
        if at != bytes.len() {
            return Err(format!("BECFBC 尾部多余 {} 字节", bytes.len() - at));
        }
        if flags & FLAG_STRIPPED != 0 && !positions_empty(&funcs) {
            return Err("BECFBC 标记 stripped 但仍带位置表".into());
        }
        Ok(Program { consts, globals, funcs, events, init, library_inits, host_names, source_name })
    }
}

fn positions_empty(funcs: &[FuncProto]) -> bool {
    funcs.iter().all(|f| f.positions.is_empty())
}
