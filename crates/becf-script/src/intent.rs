//! AI 意图队列（决策后端 → 执行后端，下一帧消费）。
//!
//! 定位：Lua/Python 等 2D 决策层读取 `ai.*` 投影后，把"想做什么"推进队列；
//! BECF/C# 执行器在下一帧用 `intent_next` 取出并真正改节点/世界，消费后清除。
//! 这样 2D 后端**拿不到任何节点句柄**，只产出意图标量。
//!
//! 与事件总线的区别：意图是"待执行命令"，有明确消费者与清除语义；
//! 事件是"发生了什么"的广播。二者都遵循"当帧写入、下一帧可见"。
//!
//! 权限（[`IntentRole`]）：
//! * 决策端（Lua/Python）：`intent_push`；
//! * 执行端（BECF/C#）：`intent_next` / `intent_clear`；
//! * 引擎：全部。
//! 越权返回 `intent_denied`（不静默）。

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use crate::blackboard::Writer;
use crate::vm::{Host, Value};

/// 一条意图。
#[derive(Clone, Debug)]
pub struct Intent {
    pub name: String,
    pub args: Vec<Value>,
    /// 产出该意图的后端/脚本（预算日志与调试用）。
    pub source: String,
}

/// 意图队列：当帧 push 进 pending，帧边界 `advance` 后进入 current 供消费。
#[derive(Debug, Default)]
pub struct IntentQueue {
    pending: VecDeque<Intent>,
    current: VecDeque<Intent>,
    /// 越权/异常记录。
    pub errors: Vec<String>,
}

impl IntentQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// 决策端入队（当帧不可被消费）。
    pub fn push(&mut self, name: impl Into<String>, args: Vec<Value>, source: &str) {
        self.pending.push_back(Intent {
            name: name.into(),
            args,
            source: source.to_string(),
        });
    }

    /// 帧边界：把本帧产出的意图切换为下一帧可消费。
    pub fn advance(&mut self) {
        self.current.append(&mut self.pending);
    }

    /// 执行端取下一条（FIFO）；空队列返回 None。
    pub fn next(&mut self) -> Option<Intent> {
        self.current.pop_front()
    }

    /// 清空当前待消费意图（执行器每帧消费完后调用）。
    pub fn clear(&mut self) {
        self.current.clear();
    }

    pub fn current_len(&self) -> usize {
        self.current.len()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// 转成 BECF 字典：`{name="move_to", args=[...], source="lua"}`。
    pub fn next_as_value(&mut self) -> Value {
        match self.next() {
            Some(it) => {
                let mut map = HashMap::new();
                map.insert("name".to_string(), Value::Str(it.name));
                map.insert(
                    "args".to_string(),
                    Value::Arr(Rc::new(RefCell::new(it.args))),
                );
                map.insert("source".to_string(), Value::Str(it.source));
                Value::Map(Rc::new(RefCell::new(map)))
            }
            None => Value::Nil,
        }
    }

    fn deny(&mut self, role: &str, op: &str) -> Value {
        let msg = format!("intent_denied: {role} 无权 {op}（仅决策端可 push，执行端可 next/clear）");
        self.errors.push(msg.clone());
        Value::Str(msg)
    }
}

/// 意图宿主：绑定队列与调用方角色。
pub struct IntentHost {
    pub queue: Rc<RefCell<IntentQueue>>,
    pub role: IntentRole,
    pub script_id: String,
}

/// 调用方在意图流水线中的角色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntentRole {
    /// 决策端（Lua/Python）：只可 push。
    Decider,
    /// 执行端（BECF/C#）：只可 next/clear。
    Executor,
    /// 引擎：全部。
    Engine,
}

impl IntentRole {
    pub fn from_writer(w: Writer) -> Self {
        match w {
            Writer::Lua | Writer::Python => IntentRole::Decider,
            Writer::Becf | Writer::CSharp => IntentRole::Executor,
            Writer::Engine => IntentRole::Engine,
        }
    }
}

impl IntentHost {
    pub fn new(
        queue: Rc<RefCell<IntentQueue>>,
        role: IntentRole,
        script_id: impl Into<String>,
    ) -> Self {
        IntentHost {
            queue,
            role,
            script_id: script_id.into(),
        }
    }
}

impl Host for IntentHost {
    fn known_names(&self) -> &[&str] {
        &["intent_push", "intent_next", "intent_clear", "intent_count"]
    }

    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        match name {
            "intent_push" => {
                if !matches!(self.role, IntentRole::Decider | IntentRole::Engine) {
                    return self
                        .queue
                        .borrow_mut()
                        .deny(self.role_label(), "intent_push");
                }
                let intent_name = args.first().map(Value::as_str).unwrap_or_default();
                let rest: Vec<Value> = args.iter().skip(1).cloned().collect();
                self.queue
                    .borrow_mut()
                    .push(intent_name, rest, &self.script_id);
                Value::Num(1.0)
            }
            "intent_next" => {
                if !matches!(self.role, IntentRole::Executor | IntentRole::Engine) {
                    return self
                        .queue
                        .borrow_mut()
                        .deny(self.role_label(), "intent_next");
                }
                self.queue.borrow_mut().next_as_value()
            }
            "intent_clear" => {
                if !matches!(self.role, IntentRole::Executor | IntentRole::Engine) {
                    return self
                        .queue
                        .borrow_mut()
                        .deny(self.role_label(), "intent_clear");
                }
                self.queue.borrow_mut().clear();
                Value::Num(1.0)
            }
            "intent_count" => Value::Num(self.queue.borrow().current_len() as f64),
            _ => Value::Nil,
        }
    }
}

impl IntentHost {
    fn role_label(&self) -> &'static str {
        match self.role {
            IntentRole::Decider => "decider",
            IntentRole::Executor => "executor",
            IntentRole::Engine => "engine",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_next_frame_and_consume() {
        let q = Rc::new(RefCell::new(IntentQueue::new()));
        let mut dec = IntentHost::new(q.clone(), IntentRole::Decider, "lua_hud");
        dec.call(
            "intent_push",
            &[Value::Str("move_to".into()), Value::Num(3.0)],
        );
        // 当帧不可见
        assert_eq!(q.borrow().current_len(), 0);
        q.borrow_mut().advance();
        assert_eq!(q.borrow().current_len(), 1);

        let mut exec = IntentHost::new(q.clone(), IntentRole::Executor, "becf_world");
        let v = exec.call("intent_next", &[]);
        match v {
            Value::Map(m) => {
                let m = m.borrow();
                assert_eq!(m.get("name").unwrap().as_str(), "move_to");
                assert_eq!(m.get("source").unwrap().as_str(), "lua_hud");
            }
            other => panic!("期望字典，得到 {other:?}"),
        }
        assert_eq!(q.borrow().current_len(), 0);
    }

    #[test]
    fn decider_cannot_consume_and_executor_cannot_push() {
        let q = Rc::new(RefCell::new(IntentQueue::new()));
        let mut dec = IntentHost::new(q.clone(), IntentRole::Decider, "lua");
        let denied = dec.call("intent_next", &[]);
        assert!(denied.as_str().contains("intent_denied"));

        let mut exec = IntentHost::new(q.clone(), IntentRole::Executor, "becf");
        let denied = exec.call("intent_push", &[Value::Str("x".into())]);
        assert!(denied.as_str().contains("intent_denied"));
    }

    #[test]
    fn clear_removes_pending_current() {
        let q = Rc::new(RefCell::new(IntentQueue::new()));
        q.borrow_mut().push("a", vec![], "x");
        q.borrow_mut().advance();
        q.borrow_mut().clear();
        assert_eq!(q.borrow().current_len(), 0);
    }
}
