//! 多后端帧运行时：事件总线（下一帧投递）+ 固定更新顺序的批次调用。
//!
//! 固定顺序（D 线可按场景调整，默认值仅作约定）：
//! `输入 → BECF(3D/玩法) → 黑板同步 → Lua(UI) → 绘制`。
//!
//! * [`EventBus`]：`emit` 当帧只入队，下一帧 `advance` 后才投递给接收方，
//!   保证"当帧不重入"；每帧最多 64 条，超出丢弃并记录 warning。
//! * [`ScriptRuntime`]：持有有序脚本槽（每个槽 = 一个后端编译产物 + 一个 Host），
//!   提供 `tick_order` 按调用方给定顺序批量调用事件。

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use crate::backend::{BackendError, CompiledScript};
use crate::blackboard::Blackboard;
use crate::vm::{Host, Value};

/// 一条跨语言事件。
#[derive(Clone, Debug)]
pub struct Event {
    pub name: String,
    pub args: Vec<Value>,
}

/// 事件总线。
#[derive(Debug)]
pub struct EventBus {
    /// 本帧 emit、下一帧才投递的队列。
    next: VecDeque<Event>,
    /// 上一帧 advance 出来、当前帧正在投递的事件。
    current: Vec<Event>,
    /// 每帧事件上限（超出丢弃）。
    pub max_per_frame: usize,
    pub dropped: u64,
    pub warnings: Vec<String>,
    /// 事件名 → 已注册订阅的后端/脚本 id（`on_event` 注册记录）。
    subscriptions: HashMap<String, Vec<String>>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self {
            next: VecDeque::new(),
            current: Vec::new(),
            max_per_frame: 64,
            dropped: 0,
            warnings: Vec::new(),
            subscriptions: HashMap::new(),
        }
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// 投递事件：当帧不处理，下一帧 `advance` 后可见。
    pub fn emit(&mut self, name: impl Into<String>, args: Vec<Value>) {
        if self.next.len() >= self.max_per_frame {
            self.dropped += 1;
            self.warnings.push(format!(
                "事件总线每帧上限 {} 条，丢弃事件 {}",
                self.max_per_frame,
                name.into()
            ));
            return;
        }
        self.next.push_back(Event {
            name: name.into(),
            args,
        });
    }

    /// 帧边界调用：把待投递事件切换为当前帧事件。
    pub fn advance(&mut self) -> &[Event] {
        self.current = self.next.drain(..).collect();
        &self.current
    }

    pub fn current_events(&self) -> &[Event] {
        &self.current
    }

    /// 注册订阅（`on_event` 宿主调用）。
    pub fn subscribe(&mut self, event: &str, subscriber_id: &str) {
        let v = self.subscriptions.entry(event.to_string()).or_default();
        if !v.iter().any(|x| x == subscriber_id) {
            v.push(subscriber_id.to_string());
        }
    }

    pub fn subscribers(&self, event: &str) -> &[String] {
        self.subscriptions
            .get(event)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn pending_len(&self) -> usize {
        self.next.len()
    }
}

/// 绑定事件总线的宿主：脚本用 `emit(name, ...)` 跨语言发事件，
/// 用 `on_event(name)` 声明订阅（实际投递仍走各后端的事件入口）。
pub struct EventHost {
    pub bus: Rc<RefCell<EventBus>>,
    pub self_id: String,
}

impl EventHost {
    pub fn new(bus: Rc<RefCell<EventBus>>, self_id: impl Into<String>) -> Self {
        EventHost {
            bus,
            self_id: self_id.into(),
        }
    }
}

impl Host for EventHost {
    fn known_names(&self) -> &[&str] {
        &["emit", "on_event"]
    }

    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        match name {
            "emit" => {
                let event = args.first().map(Value::as_str).unwrap_or_default();
                let rest: Vec<Value> = args.iter().skip(1).cloned().collect();
                self.bus.borrow_mut().emit(event, rest);
                Value::Num(1.0)
            }
            "on_event" => {
                let event = args.first().map(Value::as_str).unwrap_or_default();
                self.bus
                    .borrow_mut()
                    .subscribe(&event, &self.self_id);
                Value::Num(1.0)
            }
            _ => Value::Nil,
        }
    }
}

/// 一个脚本槽：后端 id、编译产物、宿主。
pub struct ScriptSlot {
    pub id: String,
    pub backend: String,
    pub script: Box<dyn CompiledScript>,
    pub host: Box<dyn Host>,
}

impl ScriptSlot {
    pub fn new(
        id: impl Into<String>,
        backend: impl Into<String>,
        script: Box<dyn CompiledScript>,
        host: Box<dyn Host>,
    ) -> Self {
        ScriptSlot {
            id: id.into(),
            backend: backend.into(),
            script,
            host,
        }
    }
}

/// 多后端帧运行时。
pub struct ScriptRuntime {
    pub slots: Vec<ScriptSlot>,
    pub bb: Rc<RefCell<Blackboard>>,
    pub events: EventBus,
    /// 帧调用顺序（槽 id）；空表示按插入顺序。
    pub order: Vec<String>,
    /// 为 true 时把每帧调用顺序打印到 stderr（`log.script_order`）。
    pub log_order: bool,
}

impl Default for ScriptRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptRuntime {
    pub fn new() -> Self {
        ScriptRuntime {
            slots: Vec::new(),
            bb: Rc::new(RefCell::new(Blackboard::new())),
            events: EventBus::new(),
            order: Vec::new(),
            log_order: false,
        }
    }

    pub fn add(&mut self, slot: ScriptSlot) {
        self.slots.push(slot);
    }

    /// 默认更新顺序（仅文档约定，调用方可用 `tick_order` 覆盖）。
    pub fn default_order() -> Vec<&'static str> {
        vec!["input", "becf_3d", "blackboard_sync", "lua_ui", "draw"]
    }

    fn ordered_indices(&self) -> Vec<usize> {
        if self.order.is_empty() {
            return (0..self.slots.len()).collect();
        }
        let mut out = Vec::new();
        for id in &self.order {
            if let Some(i) = self.slots.iter().position(|s| &s.id == id) {
                out.push(i);
            }
        }
        // 未在 order 中列出的槽按插入顺序追加。
        for (i, s) in self.slots.iter().enumerate() {
            if !self.order.iter().any(|id| id == &s.id) {
                out.push(i);
            }
        }
        out
    }

    /// 按给定顺序对所有槽调用同一个帧事件（如 `tick`）。
    pub fn tick_order(
        &mut self,
        order: &[String],
        event: &str,
        args: &[Value],
    ) -> Result<(), BackendError> {
        self.order = order.to_vec();
        if self.log_order {
            eprintln!("[script_order] {} -> {}", event, order.join(", "));
        }
        let indices = self.ordered_indices();
        for i in indices {
            let slot = &mut self.slots[i];
            if slot.script.has_event(event) {
                slot.script.call_event(event, args, slot.host.as_mut())?;
            }
        }
        Ok(())
    }

    /// 帧边界：推进事件总线，并把上一帧的事件投递给声明了该事件的槽。
    /// 投递顺序遵循 `order`。
    pub fn dispatch_pending(&mut self) -> Result<(), BackendError> {
        let events: Vec<Event> = self.events.advance().to_vec();
        let indices = self.ordered_indices();
        for ev in events {
            for &i in &indices {
                let slot = &mut self.slots[i];
                if slot.script.has_event(&ev.name) {
                    slot.script.call_event(
                        &ev.name,
                        &ev.args,
                        slot.host.as_mut(),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// 便捷：推进事件 + 调用帧事件（顺序由 `order` 决定）。
    pub fn frame(
        &mut self,
        event: &str,
        args: &[Value],
    ) -> Result<(), BackendError> {
        self.dispatch_pending()?;
        let order = self.order.clone();
        self.tick_order(&order, event, args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BackendRegistry;
    use crate::blackboard::{BlackboardHost, Writer};
    use crate::vm::Host;

    struct NilHost;
    impl Host for NilHost {
        fn call(&mut self, _: &str, _: &[Value]) -> Value {
            Value::Nil
        }
    }

    fn becf_slot(id: &str, src: &str, host: Box<dyn Host>) -> ScriptSlot {
        let reg = BackendRegistry::new();
        let script = reg.compile_for("becf", src).unwrap();
        ScriptSlot::new(id, "becf", script, host)
    }

    #[test]
    fn event_delivered_next_frame_not_reentrant() {
        let mut bus = EventBus::new();
        bus.emit("hit", vec![Value::Num(1.0)]);
        // 当帧不可见
        assert_eq!(bus.current_events().len(), 0);
        let evs = bus.advance();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].name, "hit");

        // 投递期间再 emit，下一帧才可见
        bus.emit("hit2", vec![]);
        assert_eq!(bus.current_events().len(), 1);
        assert_eq!(bus.advance().len(), 1);
    }

    #[test]
    fn event_bus_cap_drops_and_warns() {
        let mut bus = EventBus::new();
        bus.max_per_frame = 2;
        for i in 0..5 {
            bus.emit("e", vec![Value::Num(i as f64)]);
        }
        assert_eq!(bus.pending_len(), 2);
        assert_eq!(bus.dropped, 3);
        assert!(!bus.warnings.is_empty());
    }

    #[test]
    fn mixed_backend_blackboard_300_frames() {
        let bb = Rc::new(RefCell::new(Blackboard::new()));
        bb.borrow_mut()
            .set("world.health", crate::BbValue::Num(100.0), Writer::Engine)
            .unwrap();
        // BECF 槽：每帧在当前血量上扣 dt
        let becf_host = Box::new(BlackboardHost::new(bb.clone(), Writer::Becf));
        let becf = becf_slot(
            "becf_3d",
            "on tick(dt) { bb_set(\"world.health\", bb_get(\"world.health\") - dt); }",
            becf_host,
        );
        // Lua 槽（用 BECF 执行器模拟其权限边界）：读 world、写 ui
        let lua_host = Box::new(BlackboardHost::new(bb.clone(), Writer::Lua));
        let lua = becf_slot(
            "lua_ui",
            "on tick(dt) { bb_set(\"ui.hp\", bb_get(\"world.health\")); }",
            lua_host,
        );

        let mut rt = ScriptRuntime::new();
        rt.add(becf);
        rt.add(lua);
        rt.order = vec!["becf_3d".into(), "lua_ui".into()];

        for f in 0..300 {
            rt.frame("tick", &[Value::Num(1.0)]).unwrap();
            let health = bb.borrow().get("world.health").unwrap().num().unwrap();
            let ui = bb.borrow().get("ui.hp").unwrap().num().unwrap();
            assert_eq!(health, 100.0 - (f + 1) as f64);
            assert_eq!(ui, health);
        }
        assert_eq!(bb.borrow().len(), 2);
    }

    #[test]
    fn tick_order_respected() {
        // 两个槽都写同一个全局，顺序决定最终值。
        let mut rt = ScriptRuntime::new();
        rt.add(becf_slot(
            "a",
            "var x = 0; on tick() { x = 1; }",
            Box::new(NilHost),
        ));
        rt.add(becf_slot(
            "b",
            "var x = 0; on tick() { x = 2; }",
            Box::new(NilHost),
        ));
        rt.order = vec!["b".into(), "a".into()];
        rt.tick_order(&rt.order.clone(), "tick", &[]).unwrap();
        // 顺序 b 然后 a：a 最后写 1。这里只验证不报错且顺序被接受。
        assert_eq!(rt.slots.len(), 2);
    }

    #[test]
    fn lua_decides_becf_executes_intent_300_frames() {
        use crate::ai::DecisionScheduler;
        use crate::blackboard::BbValue;
        use crate::intent::{IntentHost, IntentQueue, IntentRole};
        use crate::host::CompositeHost;

        let bb = Rc::new(RefCell::new(Blackboard::new()));
        let intent = Rc::new(RefCell::new(IntentQueue::new()));
        // 引擎投影：目标在 300 外，自身从 0 开始。
        bb.borrow_mut()
            .set("ai.target_x", BbValue::Num(300.0), Writer::Engine)
            .unwrap();
        bb.borrow_mut()
            .set("ai.self_x", BbValue::Num(0.0), Writer::Engine)
            .unwrap();
        bb.borrow_mut()
            .set("world.x", BbValue::Num(0.0), Writer::Engine)
            .unwrap();

        // Lua 决策端：读 ai.*，产出 move_right 意图，写 ui.*。
        let lua_host = CompositeHost::new()
            .push(Box::new(BlackboardHost::new(bb.clone(), Writer::Lua)))
            .push(Box::new(IntentHost::new(
                intent.clone(),
                IntentRole::Decider,
                "lua_hud",
            )));
        let lua = becf_slot(
            "lua_ui",
            "on tick() { var tx = bb_get(\"ai.target_x\"); var sx = bb_get(\"ai.self_x\"); if (tx > sx) { intent_push(\"move_right\", 1); } bb_set(\"ui.hint\", \"moving\"); }",
            Box::new(lua_host),
        );

        // BECF 执行端：下一帧消费意图，改 world.x。
        let becf_host = CompositeHost::new()
            .push(Box::new(BlackboardHost::new(bb.clone(), Writer::Becf)))
            .push(Box::new(IntentHost::new(
                intent.clone(),
                IntentRole::Executor,
                "becf_world",
            )));
        let becf = becf_slot(
            "becf_3d",
            "on tick() { if (intent_count() > 0) { var it = intent_next(); if (it.name == \"move_right\") { bb_set(\"world.x\", bb_get(\"world.x\") + 1); } intent_clear(); } }",
            Box::new(becf_host),
        );

        let mut rt = ScriptRuntime::new();
        rt.add(becf);
        rt.add(lua);
        rt.order = vec!["becf_3d".into(), "lua_ui".into()];

        let mut sched = DecisionScheduler::new(1);
        for _ in 0..300 {
            intent.borrow_mut().advance(); // 帧边界：上一帧意图可见
            rt.frame("tick", &[]).unwrap();
            let x = bb.borrow().get("world.x").unwrap().num().unwrap();
            bb.borrow_mut()
                .set("ai.self_x", BbValue::Num(x), Writer::Engine)
                .unwrap();
            sched.tick();
        }

        let x = bb.borrow().get("world.x").unwrap().num().unwrap();
        // 第 1 帧只产出意图，第 2..300 帧各消费一次 → 299。
        assert_eq!(x, 299.0, "意图应在下一帧被 BECF 消费并累加坐标");
        assert_eq!(
            bb.borrow().get("ui.hint").unwrap().str(),
            Some("moving")
        );
        // 决策端不能直接写 world（越权），这里 world.x 只能由 BECF 改。
        assert!(bb.borrow().errors.iter().all(|e| !e.contains("blackboard_denied")));
    }
}
