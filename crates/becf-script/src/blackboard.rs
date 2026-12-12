//! 跨语言共享黑板（shared blackboard）。
//!
//! 所有脚本后端（BECF / Lua / C# / Python）共用一份 key-value，
//! 值仅支持 num / str / bool。键按命名空间分区：
//!
//! | 命名空间 | 写入者 | 读取者 |
//! |---|---|---|
//! | `world.*` | BECF、C#、Python（3D/玩法层） | Lua（只读）、其它 |
//! | `ui.*` | Lua、C#、Python（HUD/对话层） | BECF（只读）、其它 |
//! | `ai.*` | 仅引擎（只读投影：self_x/target_x/dist/hp/vision…） | 四语言都可读 |
//! | `sys.*` | 仅引擎 | 所有脚本只读 |
//!
//! AI 决策意图（`intent_push`/`intent_next`）是独立队列，见 [`crate::intent`]，
//! 不放进 key-value 黑板（意图是一次性事件，不是状态）。
//!
//! 越权写不静默：[`Blackboard::set`] 返回 `blackboard_denied` 错误，
//! [`BlackboardHost`] 同时记录 `last_error` 并让 `bb_set` 返回 0。
//!
//! 注意：黑板只传**标量状态**（血量、分数、提示文本、开关）。
//! 节点属性、对象引用、大数据走宿主 API / 事件总线，不要用黑板直改节点。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::vm::{Host, Value};

/// 黑板标量值。
#[derive(Clone, Debug, PartialEq)]
pub enum BbValue {
    Num(f64),
    Str(String),
    Bool(bool),
}

impl BbValue {
    pub fn from_value(v: &Value) -> Result<Self, String> {
        match v {
            Value::Num(n) => Ok(BbValue::Num(*n)),
            Value::Str(s) => Ok(BbValue::Str(s.clone())),
            Value::Bool(b) => Ok(BbValue::Bool(*b)),
            _ => Err("黑板仅支持 num/str/bool".into()),
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            BbValue::Num(n) => Value::Num(*n),
            BbValue::Str(s) => Value::Str(s.clone()),
            BbValue::Bool(b) => Value::Bool(*b),
        }
    }

    pub fn num(&self) -> Option<f64> {
        match self {
            BbValue::Num(n) => Some(*n),
            _ => None,
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            BbValue::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn bool(&self) -> Option<bool> {
        match self {
            BbValue::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

/// 写入者身份（决定命名空间写权限）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writer {
    /// 引擎自身（可写 sys.* 与全部命名空间）。
    Engine,
    /// BECF 后端：可写 world.*。
    Becf,
    /// Lua 后端：可写 ui.*（仅 2D HUD 层）。
    Lua,
    /// C# 后端（全维度）：world.* 与 ui.*。
    CSharp,
    /// Python 后端（仅 2D）：world.* 与 ui.*。
    Python,
}

impl Writer {
    pub fn as_str(self) -> &'static str {
        match self {
            Writer::Engine => "engine",
            Writer::Becf => "becf",
            Writer::Lua => "lua",
            Writer::CSharp => "csharp",
            Writer::Python => "python",
        }
    }
}

/// 命名空间。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Namespace {
    Ui,
    World,
    Ai,
    Sys,
}

impl Namespace {
    pub fn parse(key: &str) -> Result<(Namespace, &str), String> {
        let (ns, rest) = key
            .split_once('.')
            .ok_or_else(|| format!("黑板键必须是 '命名空间.键' 形式：{key:?}"))?;
        if rest.is_empty() {
            return Err(format!("黑板键缺少名称：{key:?}"));
        }
        let ns = match ns {
            "ui" => Namespace::Ui,
            "world" => Namespace::World,
            "ai" => Namespace::Ai,
            "sys" => Namespace::Sys,
            other => {
                return Err(format!(
                    "未知黑板命名空间 {other:?}（仅 ui/world/ai/sys）"
                ))
            }
        };
        Ok((ns, rest))
    }

    /// 该写入者是否可写此命名空间。
    pub fn can_write(self, w: Writer) -> bool {
        match w {
            Writer::Engine => true,
            // ai.* 是引擎投影，脚本一律只读。
            Writer::Becf | Writer::Lua | Writer::CSharp | Writer::Python => {
                if self == Namespace::Ai || self == Namespace::Sys {
                    return false;
                }
                match w {
                    Writer::Becf => self == Namespace::World,
                    Writer::Lua => self == Namespace::Ui,
                    Writer::CSharp | Writer::Python => {
                        matches!(self, Namespace::Ui | Namespace::World)
                    }
                    Writer::Engine => unreachable!(),
                }
            }
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Namespace::Ui => "ui",
            Namespace::World => "world",
            Namespace::Ai => "ai",
            Namespace::Sys => "sys",
        }
    }
}

/// 黑板错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BbError {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for BbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// 共享黑板（引用语义，多后端共享同一份）。
#[derive(Default)]
pub struct Blackboard {
    map: HashMap<String, BbValue>,
    /// 越权/类型错误记录（调试与 `bb_error` 读取）。
    pub errors: Vec<String>,
}

impl Blackboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// 写入。越权返回 `blackboard_denied`；类型非法返回 `blackboard_type`。
    pub fn set(
        &mut self,
        key: &str,
        value: BbValue,
        writer: Writer,
    ) -> Result<(), BbError> {
        let (ns, _) = match Namespace::parse(key) {
            Ok(x) => x,
            Err(m) => {
                let e = BbError {
                    code: "blackboard_key",
                    message: m,
                };
                self.errors.push(e.to_string());
                return Err(e);
            }
        };
        if !ns.can_write(writer) {
            let e = BbError {
                code: "blackboard_denied",
                message: format!(
                    "{} 无权写 {}.{}（{} 仅可写 {}）",
                    writer.as_str(),
                    ns.as_str(),
                    key.split_once('.').map(|x| x.1).unwrap_or(key),
                    writer.as_str(),
                    match writer {
                        Writer::Becf => "world.*",
                        Writer::Lua => "ui.*",
                        Writer::CSharp | Writer::Python => "ui.*/world.*",
                        Writer::Engine => "全部",
                    }
                ),
            };
            self.errors.push(e.to_string());
            return Err(e);
        }
        self.map.insert(key.to_string(), value);
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<&BbValue> {
        self.map.get(key)
    }

    pub fn has(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    /// 调试转储（键排序，输出 `ui.hp = 3` 形式）。
    pub fn dump(&self) -> String {
        let mut keys: Vec<&String> = self.map.keys().collect();
        keys.sort();
        keys.iter()
            .map(|k| {
                let v = &self.map[*k];
                let text = match v {
                    BbValue::Num(n) => {
                        if n.fract() == 0.0 {
                            format!("{}", *n as i64)
                        } else {
                            format!("{n}")
                        }
                    }
                    BbValue::Str(s) => format!("\"{s}\""),
                    BbValue::Bool(b) => b.to_string(),
                };
                format!("{k} = {text}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// 绑定到某个写入者身份的黑板宿主。
///
/// 多个后端各自持有一个 `BlackboardHost`，但共享同一个 `Rc<RefCell<Blackboard>>`。
pub struct BlackboardHost {
    pub bb: Rc<RefCell<Blackboard>>,
    pub writer: Writer,
    pub last_error: Option<String>,
}

impl BlackboardHost {
    pub fn new(bb: Rc<RefCell<Blackboard>>, writer: Writer) -> Self {
        BlackboardHost {
            bb,
            writer,
            last_error: None,
        }
    }

    pub fn error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }
}

impl Host for BlackboardHost {
    fn known_names(&self) -> &[&str] {
        &["bb_set", "bb_get", "bb_has", "bb_dump", "bb_error"]
    }

    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        match name {
            "bb_set" => {
                let key = args.first().map(Value::as_str).unwrap_or_default();
                let value = match args.get(1).map(BbValue::from_value) {
                    Some(Ok(v)) => v,
                    Some(Err(m)) => {
                        self.last_error = Some(format!("blackboard_type: {m}"));
                        return Value::Num(0.0);
                    }
                    None => {
                        self.last_error = Some("blackboard_type: 缺少值".into());
                        return Value::Num(0.0);
                    }
                };
                match self.bb.borrow_mut().set(&key, value, self.writer) {
                    Ok(()) => {
                        self.last_error = None;
                        Value::Num(1.0)
                    }
                    Err(e) => {
                        self.last_error = Some(e.to_string());
                        Value::Num(0.0)
                    }
                }
            }
            "bb_get" => {
                let key = args.first().map(Value::as_str).unwrap_or_default();
                self.bb
                    .borrow()
                    .get(&key)
                    .map(BbValue::to_value)
                    .unwrap_or(Value::Nil)
            }
            "bb_has" => {
                let key = args.first().map(Value::as_str).unwrap_or_default();
                Value::Bool(self.bb.borrow().has(&key))
            }
            "bb_dump" => Value::Str(self.bb.borrow().dump()),
            "bb_error" => Value::Str(self.last_error.clone().unwrap_or_default()),
            _ => Value::Nil,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bb() -> Rc<RefCell<Blackboard>> {
        Rc::new(RefCell::new(Blackboard::new()))
    }

    #[test]
    fn becf_writes_world_lua_reads() {
        let b = bb();
        let mut becf = BlackboardHost::new(b.clone(), Writer::Becf);
        let r = becf.call(
            "bb_set",
            &[Value::Str("world.hp".into()), Value::Num(10.0)],
        );
        assert_eq!(r.num(), 1.0);

        let mut lua = BlackboardHost::new(b.clone(), Writer::Lua);
        let hp = lua.call("bb_get", &[Value::Str("world.hp".into())]);
        assert_eq!(hp.num(), 10.0);
    }

    #[test]
    fn lua_cannot_write_world_but_can_write_ui() {
        let b = bb();
        let mut lua = BlackboardHost::new(b.clone(), Writer::Lua);
        let denied = lua.call(
            "bb_set",
            &[Value::Str("world.score".into()), Value::Num(1.0)],
        );
        assert_eq!(denied.num(), 0.0);
        assert!(lua.error().unwrap().contains("blackboard_denied"));
        assert!(!b.borrow().has("world.score"));

        let ok = lua.call(
            "bb_set",
            &[Value::Str("ui.prompt".into()), Value::Str("按 E 对话".into())],
        );
        assert_eq!(ok.num(), 1.0);
        assert_eq!(
            b.borrow().get("ui.prompt").unwrap(),
            &BbValue::Str("按 E 对话".into())
        );
    }

    #[test]
    fn becf_cannot_write_ui_sys_engine_only() {
        let b = bb();
        let mut becf = BlackboardHost::new(b.clone(), Writer::Becf);
        assert_eq!(
            becf.call(
                "bb_set",
                &[Value::Str("ui.hp".into()), Value::Num(1.0)]
            )
            .num(),
            0.0
        );
        assert_eq!(
            becf.call(
                "bb_set",
                &[Value::Str("sys.frame".into()), Value::Num(1.0)]
            )
            .num(),
            0.0
        );
        // 引擎可写 sys
        let mut eng = BlackboardHost::new(b.clone(), Writer::Engine);
        assert_eq!(
            eng.call(
                "bb_set",
                &[Value::Str("sys.frame".into()), Value::Num(1.0)]
            )
            .num(),
            1.0
        );
    }

    #[test]
    fn only_scalar_values_allowed() {
        let b = bb();
        let mut becf = BlackboardHost::new(b, Writer::Becf);
        let arr = Value::Arr(Rc::new(RefCell::new(Vec::new())));
        assert_eq!(
            becf.call("bb_set", &[Value::Str("world.x".into()), arr]).num(),
            0.0
        );
        assert!(becf.error().unwrap().contains("blackboard_type"));
    }
}
