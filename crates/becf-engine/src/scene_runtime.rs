//! 场景运行时：Unity 语义的 **Play 生命周期**（`start` / `update`）。
//!
//! 定位：编辑器与无头模式共用同一套对象模型 API。
//! - 场景数据仍由 [`EditorModel`] 持有（与编辑器同一份，所有修改走 [`EntityCommand`]）；
//! - 本模块只负责"进入 Play 后，把挂在实体上的脚本按 Unity 顺序跑起来"：
//!   每个启用的脚本组件 = 一个 `Program` + 一个 `Vm` 实例（实例级状态跨事件保持），
//!   `play()` 派发一次 `start`，之后每帧 `update(dt)`；
//! - 组件 `enabled` 与实体 `activeInHierarchy` 每帧重查：Play 中禁用脚本/关掉对象
//!   立即停跑（同 Unity），重新启用后继续（不重发 `start`，GAP-RT-06）。
//!
//! 不做的事（属其它线）：渲染、物理积分、输入分发、编辑器 UI。
//!
//! ```ignore
//! let mut rt = SceneRuntime::new("demo");
//! rt.set_script_base("projects/demo");
//! let cube = rt.new_game_object("Cube", None)?;
//! rt.add_mesh_renderer(cube, "obj", "cube")?;
//! rt.add_box_collider(cube, [1.0, 1.0, 1.0])?;
//! rt.bind_script(cube, "scripts/spin.becf", "update")?;
//! rt.play()?;                     // => start 一次
//! for _ in 0..3 { rt.update(1.0 / 60.0)?; }  // => update 三次
//! rt.stop();
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use becf_script::{Host, Program, Value, Vm};

use crate::component::{self, ComponentKind, FieldValue};
use crate::entity::{EntityId, EntityWorld};
use crate::entity_ui::{EditorModel, EntityCommand};
use crate::skin_runtime::{deform_normals, deform_positions, SkinRuntime};

/// [`SceneRuntime::play`] 的结果（不 panic：失败逐条记录）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayReport {
    /// 参与 Play 的脚本组件数（enabled && path 非空 && activeInHierarchy）。
    pub scripts: usize,
    /// 实际调用 `start` 的次数（脚本没声明 `start` 就不计）。
    pub started: usize,
    /// 因实体不在活动层级而跳过。
    pub skipped_inactive: usize,
    /// 因组件 `enabled=false` 而跳过。
    pub skipped_disabled: usize,
    /// 编译/初始化/运行失败（逐条可读原因，不影响其它脚本）。
    pub failed: Vec<String>,
}

/// 打包冒烟抓取用的机器可读播放统计（键名固定、单行、stderr）。
///
/// 输出形如：
/// `[scripts] play started=3 skipped_disabled=0 skipped_inactive=0 failed=0`
/// 有失败时追加 `failed_reason="..."`（多条以 ` | ` 连接），并逐条打印
/// `[script-failed] reason="..."`，绝不只给数字。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayStats {
    pub started: usize,
    pub skipped_disabled: usize,
    pub skipped_inactive: usize,
    pub failed: usize,
    pub failed_reason: Option<String>,
}

impl PlayStats {
    pub fn from_report(report: &PlayReport) -> Self {
        let failed_reason = if report.failed.is_empty() {
            None
        } else {
            let joined = report
                .failed
                .iter()
                .map(|s| sanitize_reason(s))
                .collect::<Vec<_>>()
                .join(" | ");
            Some(joined.chars().take(1200).collect())
        };
        Self {
            started: report.started,
            skipped_disabled: report.skipped_disabled,
            skipped_inactive: report.skipped_inactive,
            failed: report.failed.len(),
            failed_reason,
        }
    }

    /// 渲染成固定键序的单行（不含换行）。
    pub fn format_line(&self) -> String {
        let mut line = format!(
            "[scripts] play started={} skipped_disabled={} skipped_inactive={} failed={}",
            self.started, self.skipped_disabled, self.skipped_inactive, self.failed
        );
        if let Some(reason) = &self.failed_reason {
            if !reason.is_empty() {
                line.push_str(&format!(" failed_reason=\"{reason}\""));
            }
        }
        line
    }

    /// 真实发射到 stderr，并把每条失败写进 runlog（带原因）。
    pub fn emit(&self) {
        eprintln!("{}", self.format_line());
        if let Some(reason) = &self.failed_reason {
            for part in reason.split(" | ") {
                if !part.is_empty() {
                    eprintln!("[script-failed] reason=\"{part}\"");
                    crate::runlog::script_failed("", "", part);
                }
            }
        }
    }
}

/// 去掉会破坏单行/引号的字符（换行、反斜杠、双引号）。
fn sanitize_reason(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            '"' => '\'',
            '\\' => '/',
            c => c,
        })
        .collect()
}

/// 从一行 `[scripts] play ...` 文本解析统计（纯函数，供单测/外部工具复用）。
///
/// 只要求 `started` 与 `failed` 两个数字键；`failed_reason`/`reason` 可选。
pub fn parse_play_stats_line(line: &str) -> Option<PlayStats> {
    let body = line.trim().strip_prefix("[scripts] play")?;
    let started = num_field(body, "started")?;
    let failed = num_field(body, "failed").unwrap_or(0);
    let skipped_disabled = num_field(body, "skipped_disabled").unwrap_or(0);
    let skipped_inactive = num_field(body, "skipped_inactive").unwrap_or(0);
    let failed_reason = reason_field(body);
    Some(PlayStats {
        started,
        skipped_disabled,
        skipped_inactive,
        failed,
        failed_reason,
    })
}

/// 在 `body` 中找 `key=<digits>`，要求键名前不是字母/数字/下划线（避免
/// `script_started=` 误匹配 `started=`）。
fn num_field(body: &str, key: &str) -> Option<usize> {
    let needle = format!("{key}=");
    let mut search_from = 0;
    while let Some(rel) = body[search_from..].find(&needle) {
        let idx = search_from + rel;
        let prev_ok = idx == 0
            || !body[..idx]
                .chars()
                .last()
                .map(|c| c.is_ascii_alphanumeric() || c == '_')
                .unwrap_or(false);
        if prev_ok {
            let rest = &body[idx + needle.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(v) = digits.parse::<usize>() {
                return Some(v);
            }
        }
        search_from = idx + needle.len();
    }
    None
}

/// 取 `key="..."` 的引号内容（支持反斜杠转义）；无引号时返回 None。
fn quoted_field(body: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = body.find(&needle)? + needle.len();
    let mut out = String::new();
    let mut chars = body[start..].chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else if c == '"' {
            return Some(out);
        } else {
            out.push(c);
        }
    }
    None
}

/// 失败原因：优先 `failed_reason="..."`，其次 `reason="..."`，最后兼容
/// 行尾无引号的 `reason=...`（旧格式）。
fn reason_field(body: &str) -> Option<String> {
    if let Some(s) = quoted_field(body, "failed_reason") {
        if !s.is_empty() {
            return Some(s);
        }
    }
    if let Some(s) = quoted_field(body, "reason") {
        if !s.is_empty() {
            return Some(s);
        }
    }
    for key in ["failed_reason", "reason"] {
        let needle = format!("{key}=");
        let mut search_from = 0;
        while let Some(rel) = body[search_from..].find(&needle) {
            let idx = search_from + rel;
            let prev_ok = idx == 0
                || !body[..idx]
                    .chars()
                    .last()
                    .map(|c| c.is_ascii_alphanumeric() || c == '_')
                    .unwrap_or(false);
            if prev_ok {
                let rest = body[idx + needle.len()..].trim();
                // 无引号值取到行尾（reason 约定为最后一个字段）。
                let value = rest.trim_end_matches('"').trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
            search_from = idx + needle.len();
        }
    }
    None
}

/// 已编译脚本体：BECF VM 或真实 Lua 5.4（`.lua`，2D/HUD 后端）。
enum ScriptBody {
    Becf { program: Program, vm: Vm },
    Lua(becf_script::lua_exec::LuaScript),
    /// C#（2026-12-13 接通）：csc 编译 + CLR 静态事件；事件内可经
    /// `becf_cs_host_call` 反向调用宿主函数（见 `becf_script::csharp::bridge`）。
    CSharp(Box<dyn becf_script::backend::CompiledScript>),
    /// Python（2026-12-13 接通）：`becf_script::pyhost::script::PyScript`（嵌入式解释器，
    /// pyflow.dll 内；自建 globals 并注入 `Entity`/`Physics`/`log` 前置层），
    /// 与项目 Python 脚本 / `--play-script` 同一实现；事件内反向调用宿主函数。
    Python(Box<dyn becf_script::backend::CompiledScript>),
}

impl ScriptBody {
    fn has_event(&self, name: &str) -> bool {
        use becf_script::backend::CompiledScript as _;
        match self {
            ScriptBody::Becf { program, .. } => program.has_event(name),
            ScriptBody::Lua(s) => s.has_event(name) || s.has_event(&lua_event_alias(name)),
            ScriptBody::CSharp(s) => s.has_event(name),
            ScriptBody::Python(s) => s.has_event(name),
        }
    }

    fn call(
        &mut self,
        name: &str,
        args: &[Value],
        host: &mut EntityHost<'_>,
    ) -> Result<Option<Value>, String> {
        use becf_script::backend::CompiledScript as _;
        match self {
            ScriptBody::Becf { program, vm } => vm
                .call_event(program, name, args, host)
                .map_err(|e| e.to_string()),
            ScriptBody::Lua(s) => s
                .call_event(&lua_event_alias(name), args, host)
                .map_err(|e| e.to_string()),
            // C# 事件里只有 0/1 个标量参数：`update` 的 dt 用 Value::Num 传，
            // 后端会把它转成字符串（"0.0167"）交给 on_update(string)。
            ScriptBody::CSharp(s) => s.call_event(name, args, host).map_err(|e| e.to_string()),
            ScriptBody::Python(s) => s.call_event(name, args, host).map_err(|e| e.to_string()),
        }
    }
}

/// BECF 事件名 → Lua 事件后缀（Lua 用 `on_start` / `on_tick`）。
fn lua_event_alias(name: &str) -> String {
    match name {
        "update" => "tick".to_string(),
        other => other.to_string(),
    }
}

/// 把 mainstream.dll 尾块里取出的脚本产物按语言反序列化为可执行 [`ScriptBody`]。
///
/// * `becf`：strip 后的 BECF 字节码 → [`Program::from_bytes`] + VM；
/// * `lua`：LUABE 容器校验后取 body（源码或真字节码）→ `compile_body`；
/// * `python`：PYBE 容器（ABI `cp311-x64`）→ `compile_pybe`；
/// * `csharp`：程序集 PE → 内存引导器 `Assembly.Load(byte[])`（不落地 DLL）。
fn build_embedded_script_body(
    emb: &crate::embedded_scripts::EmbeddedScript,
    display: &str,
) -> Result<(ScriptBody, &'static str), String> {
    let bytes = &emb.bytes;
    match emb.lang.as_str() {
        "becf" => {
            let program = Program::from_bytes(bytes)
                .map_err(|e| format!("BECF 字节码反序列化失败：{e}"))?;
            let vm = Vm::new(&program);
            Ok((ScriptBody::Becf { program, vm }, "becf"))
        }
        "lua" => {
            let chunk = becf_script::container::load_luabe(bytes, display)
                .map_err(|e| format!("LUABE 容器校验失败：{e}"))?;
            let script = becf_script::lua_exec::LuaScript::compile_body(&chunk.body, display)
                .map_err(|e| format!("Lua 产物加载失败：{e}"))?;
            Ok((ScriptBody::Lua(script), "lua"))
        }
        "python" => {
            #[cfg(not(target_os = "android"))]
            {
                let script = becf_script::pyhost::script::PyScript::compile_pybe(
                    bytes,
                    display,
                    becf_script::scriptpkg::PY_ABI,
                )
                .map_err(|e| format!("PYBE 产物加载失败：{e}"))?;
                Ok((ScriptBody::Python(script), "py"))
            }
            #[cfg(target_os = "android")]
            {
                // Android 侧 pyhost 为桩（CPython 3.11 由独立 worker 交付）；
                // 3D 坦克不依赖 Python，返回明确错误而非伪造脚本。
                Err("Android 构建暂不支持 Python(PYBE) 脚本：pyhost 未接入".to_string())
            }
        }
        "csharp" => {
            let script = becf_script::csharp::CSharpBackend::load_embedded(bytes)
                .map_err(|e| format!("C# 内存程序集装载失败：{e}"))?;
            Ok((ScriptBody::CSharp(script), "cs"))
        }
        other => Err(format!("未知内嵌脚本语言：{other}")),
    }
}

/// 一条已经进入 Play 的脚本实例。
struct LiveScript {
    entity: EntityId,
    comp_index: usize,
    path: String,
    /// 组件声明的事件名（旧脚本 `tick` 等，`update` 缺失时作为帧事件）。
    event: String,
    /// 是否按 `update` 派发（脚本声明了 `update` 事件）。
    uses_update: bool,
    name: String,
    body: ScriptBody,
    /// `becf` / `lua` / `py` / `cs`（日志用；py/cs 不可执行）。
    language: String,
}

/// 脚本可见的宿主：作用域是"一个实体"。
struct EntityHost<'a> {
    world: &'a mut EntityWorld,
    entity: EntityId,
    name: String,
    log: &'a mut Vec<String>,
    /// 生成资产（`assets/models/gen_*.obj`）的写入根 = 脚本解析根（项目根）。
    base: &'a Path,
    /// 触发本次调用的脚本相对路径（写进 `t=spawn` 日志）。
    script: &'a str,
    /// 运行期生成登记簿（P0-E）。
    spawns: &'a mut crate::runtime_spawn::SpawnLog,
    /// 运行期能力（组件 `created` 账本 / 物理 / 音频）。
    ///
    /// **脚本与无头 op 必须共用这一份实现**：`add_component` 走它才会记账，
    /// 运行期新建的组件才不会在保存场景时写回 `.bscene`。
    api: &'a mut crate::runtime_api::RuntimeApi,
    /// 本帧 UI 布局（只读；脚本查询点击/悬停用）。None = 尚未布局。
    ui: Option<&'a crate::ui_runtime::UiFrame>,
    /// 本帧指针状态（只读）。
    ptr: Option<&'a crate::ui_runtime::UiPointer>,
}

impl<'a> EntityHost<'a> {
    fn new(
        world: &'a mut EntityWorld,
        entity: EntityId,
        name: String,
        log: &'a mut Vec<String>,
        base: &'a Path,
        script: &'a str,
        spawns: &'a mut crate::runtime_spawn::SpawnLog,
        api: &'a mut crate::runtime_api::RuntimeApi,
    ) -> Self {
        Self {
            world,
            entity,
            name,
            log,
            base,
            script,
            spawns,
            api,
            ui: None,
            ptr: None,
        }
    }

    fn with_ui(
        mut self,
        ui: Option<&'a crate::ui_runtime::UiFrame>,
        ptr: Option<&'a crate::ui_runtime::UiPointer>,
    ) -> Self {
        self.ui = ui;
        self.ptr = ptr;
        self
    }

    /// 参数 → UI 实体 id：数字 = id，字符串 = 名字，空/0 = 当前实体。
    fn arg_ui_id(&self, v: Option<&Value>) -> Option<EntityId> {
        match v {
            Some(Value::Num(n)) if *n > 0.0 => Some(EntityId::from_u64(*n as u64)),
            Some(Value::Str(s)) if !s.trim().is_empty() => self
                .world
                .entities
                .iter()
                .find(|e| e.name == s.trim() && !e.uis.is_empty())
                .map(|e| e.id),
            _ => self
                .world
                .get(self.entity)
                .filter(|e| !e.uis.is_empty())
                .map(|e| e.id),
        }
    }

    fn ui_comp_mut(&mut self, id: EntityId) -> Option<&mut crate::entity::UiComp> {
        self.world.get_mut(id).and_then(|e| e.uis.first_mut())
    }

    /// 建 UI 子对象（Canvas 或 Graphic），返回 id；同名同父复用。
    fn spawn_ui(
        &mut self,
        parent: EntityId,
        name: &str,
        widget: crate::entity::UiWidget,
    ) -> EntityId {
        use crate::entity::{EntityKind, UiComp, UiWidget};
        let nm = if name.trim().is_empty() {
            match widget {
                UiWidget::Canvas => "Canvas".to_string(),
                _ => "UI".to_string(),
            }
        } else {
            name.trim().to_string()
        };
        if let Some(e) = self.world.get(parent) {
            if let Some(cid) = e.children.iter().copied().find(|c| {
                self.world
                    .get(*c)
                    .map(|ce| ce.name == nm && !ce.uis.is_empty())
                    .unwrap_or(false)
            }) {
                return cid;
            }
        }
        let scene_id = format!("{}_{}", nm, self.world.entities.len());
        let id = self.world.insert(&scene_id, &nm, EntityKind::Group);
        if let Some(e) = self.world.get_mut(id) {
            let mut u = UiComp::default();
            u.widget = widget;
            u.text = String::new();
            if widget == UiWidget::Canvas {
                u.anchor = [0.0, 0.0];
                u.anchor_max = [1.0, 1.0];
                u.size = [0.0, 0.0];
                u.font_size = 0.0;
            } else {
                u.anchor = [0.0, 0.0];
                u.anchor_max = [0.0, 0.0];
                u.pivot = [0.0, 1.0];
                u.size = [160.0, 32.0];
                u.font_size = 18.0;
            }
            e.uis.push(u);
            e.runtime_only = true;
        }
        self.world.set_parent(id, Some(parent));
        self.log.push(format!(
            "[script] {}: ui_spawn name={nm} widget={} id=#{}",
            self.name,
            widget.as_str(),
            id.as_u64()
        ));
        id
    }

    fn arg_f(args: &[Value], i: usize) -> f32 {
        args.get(i).map(|v| v.num() as f32).unwrap_or(0.0)
    }

    /// 取 `[x,y,z]` 数组参数（从 `start` 起）；非数组/长度不足返回 None。
    fn arg_vec3(args: &[Value], start: usize) -> Option<[f32; 3]> {
        let Value::Arr(a) = args.get(start)? else {
            // 也接受三个独立数值参数（set_velocity(me,x,y,z)）。
            if args.len() >= start + 3 {
                return Some([
                    Self::arg_f(args, start),
                    Self::arg_f(args, start + 1),
                    Self::arg_f(args, start + 2),
                ]);
            }
            return None;
        };
        let b = a.borrow();
        if b.len() < 3 {
            return None;
        }
        Some([b[0].num() as f32, b[1].num() as f32, b[2].num() as f32])
    }

    /// 实体参数：数字 id / `"#12"` / `"12"`；缺省回退当前脚本实体。
    ///
    /// 显式 `0` 是**合法实体 id**（主相机通常就是 0）。旧实现用
    /// `n > 0.0` 把 0 当“缺省”，导致 `camera_set_pitch(0, ...)` 落到脚本
    /// 自身实体上：玩家只有一根 yaw 轴能动、上下 pitch 永远不生效。这里只把
    /// 缺失/`nil`/非法值回退到 `self.entity`，显式 0 不再被吞。
    fn arg_entity(&self, args: &[Value], i: usize) -> EntityId {
        match args.get(i) {
            Some(v) if !matches!(v, Value::Nil) => {
                let n = v.num();
                if n.is_finite() && n >= 0.0 {
                    return EntityId::from_u64(n as u64);
                }
                let s = v.as_str();
                if let Ok(n) = s.trim().trim_start_matches('#').parse::<f64>() {
                    if n.is_finite() && n >= 0.0 {
                        return EntityId::from_u64(n as u64);
                    }
                }
            }
            _ => {}
        }
        self.entity
    }

    /// 鼠标按键参数：`"left"/"right"/"middle"` 或 0/1/2；缺省左键。
    fn arg_mouse_button(args: &[Value], i: usize) -> usize {
        match args.get(i) {
            Some(Value::Str(s)) => crate::script_input::mouse_button_from_name(s).unwrap_or(0),
            Some(v) => (v.num() as i64).clamp(0, 2) as usize,
            None => 0,
        }
    }

    /// UI 目标解析：`"@self"`/空 = 当前实体；否则按实体名找（必须带 Ui 组件）。
    fn find_ui(&self, target: &str) -> Option<EntityId> {
        let t = target.trim();
        if t.is_empty() || t == "@self" || t == "self" {
            return self
                .world
                .get(self.entity)
                .filter(|e| !e.uis.is_empty())
                .map(|e| e.id);
        }
        self.world
            .entities
            .iter()
            .find(|e| e.name == t && !e.uis.is_empty())
            .map(|e| e.id)
    }

    // ── 组件 / 物理 / 音频宿主：全部转发给 RuntimeApi ────────────────────────
    //
    // 这里是「四语言共用的一份实现」：BECF/Lua/Python/C# 都只是把名字和参数送到
    // `Host::call`，语义（字段校验、`created` 记账、物理固定步、音频 voice）只在
    // `RuntimeApi` 里有一份。**不要**在这里直调 `component::add_default`。
    fn api_call(&mut self, name: &str, args: &[Value]) -> Result<Value, String> {
        use crate::component::{self, ComponentKind, FieldValue};
        use becf_script::component_api as ca;

        let eid = |i: usize| -> Result<EntityId, String> {
            let n = ca::as_entity(args.get(i))
                .ok_or_else(|| format!("{name}：参数 {i} 需要实体 id"))?;
            u64::try_from(n)
                .map(EntityId::from_u64)
                .map_err(|_| format!("{name}：实体 id 非法 {n}"))
        };
        let kind = |i: usize| -> Result<ComponentKind, String> {
            let raw = ca::as_text(args.get(i));
            ComponentKind::parse(&raw)
                .ok_or_else(|| format!("{name}：未知组件 {raw:?}（用 Inspector 里的名字）"))
        };
        // 数值/布尔/字符串 → FieldValue；三个数当 Vec3（`set_component(e,k,0,"size",1,2,3)`）。
        let fv = |v: Option<&Value>, next: &[Value]| -> FieldValue {
            if let Some(Value::Arr(a)) = v {
                let a = a.borrow();
                if a.len() >= 3 {
                    let f = |i: usize| match a.get(i) {
                        Some(Value::Num(n)) => *n as f32,
                        _ => 0.0,
                    };
                    return FieldValue::Vec3([f(0), f(1), f(2)]);
                }
            }
            // 变参形态：value 之后的连续 3 个数字
            if matches!(v, Some(Value::Num(_))) && next.len() >= 3 {
                let all_num = next.iter().take(3).all(|x| matches!(x, Value::Num(_)));
                if all_num {
                    return FieldValue::Vec3([
                        next[0].num() as f32,
                        next[1].num() as f32,
                        next[2].num() as f32,
                    ]);
                }
            }
            match v {
                Some(Value::Num(n)) => FieldValue::F32(*n as f32),
                Some(Value::Bool(b)) => FieldValue::Bool(*b),
                Some(Value::Str(s)) => FieldValue::Text(s.clone()),
                _ => FieldValue::Text(String::new()),
            }
        };
        let vec3 = |from: &[Value]| -> Option<[f32; 3]> {
            if from.len() == 1 {
                if let Value::Arr(a) = &from[0] {
                    let a = a.borrow();
                    if a.len() >= 3 {
                        let f = |i: usize| match a.get(i) {
                            Some(Value::Num(n)) => *n as f32,
                            _ => 0.0,
                        };
                        return Some([f(0), f(1), f(2)]);
                    }
                    return None;
                }
            }
            if from.len() >= 3 && from[..3].iter().all(|v| matches!(v, Value::Num(_))) {
                return Some([from[0].num() as f32, from[1].num() as f32, from[2].num() as f32]);
            }
            None
        };

        Ok(match name {
            "add_component" => {
                let id = eid(0)?;
                let raw = ca::as_text(args.get(1));
                let k = kind(1)?;
                let idx = self.api.add_component(self.world, id, k)?;
                // Unity 形状别名：SphereCollider/CapsuleCollider/MeshCollider/CharacterController
                if let Some(shape) = ComponentKind::unity_shape_hint(&raw) {
                    if let Some(pos) = component::COLLIDER_SHAPES.iter().position(|s| *s == shape) {
                        let _ = self.api.set_component(
                            self.world,
                            id,
                            k,
                            idx,
                            "shape",
                            FieldValue::Choice(pos as u8),
                        );
                    }
                }
                self.log.push(format!(
                    "[script] {}: add_component id=#{} name={raw} kind={} index={idx}",
                    self.name,
                    id.as_u64(),
                    k.as_str()
                ));
                Value::Num(idx as f64)
            }
            "get_component" => {
                let (id, k, idx) = (eid(0)?, kind(1)?, ca::as_index(args.get(2)));
                let field = ca::as_text(args.get(3));
                let field = canon_field_for(k, &field);
                match self.api.get_component(self.world, id, k, idx, &field) {
                    Ok(v) => value_of_fv(&v),
                    Err(_) => Value::Nil,
                }
            }
            "set_component" => {
                let (id, k, idx) = (eid(0)?, kind(1)?, ca::as_index(args.get(2)));
                let field = ca::as_text(args.get(3));
                let field = canon_field_for(k, &field);
                let value = fv(args.get(4), args.get(5..).unwrap_or(&[]));
                match self
                    .api
                    .set_component(self.world, id, k, idx, &field, value)
                {
                    Ok(()) => Value::Num(1.0),
                    Err(e) => {
                        // 失败必须可诊断（字段名错/下标错/类型错各有原文）。
                        self.log.push(format!(
                            "[script] {}: set_component 失败 id=#{} kind={} index={idx} field={field}：{e}",
                            self.name,
                            id.as_u64(),
                            k.as_str()
                        ));
                        Value::Num(0.0)
                    }
                }
            }
            "remove_component" => {
                let (id, k, idx) = (eid(0)?, kind(1)?, ca::as_index(args.get(2)));
                let ok = self.api.remove_component(self.world, id, k, idx).is_ok();
                Value::Num(if ok { 1.0 } else { 0.0 })
            }
            "component_count" => {
                let (id, k) = (eid(0)?, kind(1)?);
                match self.world.get(id) {
                    Some(e) => Value::Num(component::count(e, k) as f64),
                    None => Value::Num(0.0),
                }
            }
            // 实体上的组件清单 `Kind#index#display;…`（C# `GetComponents<T>()` 的线格式；
            // 也是「组件是否存在」的正确判定入口——`get_component` 对缺失组件只能回 Nil）。
            "components" => {
                let id = eid(0)?;
                let text = self
                    .api
                    .components(self.world, id)
                    .into_iter()
                    .map(|(k, i, s)| format!("{}#{i}#{s}", k.as_str()))
                    .collect::<Vec<_>>()
                    .join(";");
                Value::Str(text)
            }
            "component_schema" => {
                let k = kind(0)?;
                let names: Vec<Value> = component::schema(k)
                    .fields
                    .iter()
                    .map(|f| Value::Str(f.name.to_string()))
                    .collect();
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(names)))
            }
            "set_gravity" => {
                let g = vec3(args).ok_or("set_gravity 需要 [x, y, z]")?;
                self.api.set_gravity(g);
                Value::Num(1.0)
            }
            "get_gravity" | "gravity" => {
                let g = self.api.gravity();
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(
                    g.iter().map(|x| Value::Num(*x as f64)).collect(),
                )))
            }
            "rigidbody_velocity" | "velocity" => {
                let v = self.api.velocity(eid(0)?);
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(
                    v.iter().map(|x| Value::Num(*x as f64)).collect(),
                )))
            }
            "set_rigidbody_velocity" | "set_velocity" => {
                let id = eid(0)?;
                let v = vec3(args.get(1..).unwrap_or(&[])).ok_or("set_velocity 需要 [x, y, z]")?;
                self.api.set_velocity(id, v);
                Value::Num(1.0)
            }
            "add_force" | "add_impulse" => {
                let id = eid(0)?;
                let f = vec3(args.get(1..).unwrap_or(&[]))
                    .ok_or_else(|| format!("{name} 需要 [x, y, z]"))?;
                let r = if name == "add_force" {
                    self.api.add_force(self.world, id, f)
                } else {
                    self.api.add_impulse(self.world, id, f)
                };
                Value::Num(if r.is_ok() { 1.0 } else { 0.0 })
            }
            "try_jump" | "jump" => {
                let id = eid(0)?;
                let speed = ca::as_num(args.get(1)).unwrap_or(6.0) as f32;
                let ok = self.api.try_jump(id, speed).is_ok();
                if !ok {
                    self.log.push(format!(
                        "[script] {}: try_jump id=#{} 被拒绝（grounded=false，不支持二段跳）",
                        self.name,
                        id.as_u64()
                    ));
                }
                Value::Num(if ok { 1.0 } else { 0.0 })
            }
            "is_grounded" | "grounded" => Value::Bool(self.api.is_grounded(eid(0)?)),
            "physics_step" => {
                let dt = ca::as_num(args.first()).unwrap_or(1.0 / 60.0) as f32;
                let st = self.api.step(self.world, dt);
                let _ = st;
                Value::Num(st.steps as f64)
            }
            // ── 音频（语义在 audio::AudioRuntime，见 docs/port/音频组件-20261213.md）──
            "audio_play" => {
                let id = eid(0)?;
                let idx = ca::as_index(args.get(1));
                let root = self.base.to_path_buf();
                let e = self.api.audio_play(self.world, id, idx, &root).is_ok();
                Value::Num(if e { 1.0 } else { 0.0 })
            }
            "audio_play_one_shot" => {
                let id = eid(0)?;
                let clip = ca::as_text(args.get(1));
                let vol = ca::as_num(args.get(2)).unwrap_or(1.0) as f32;
                let root = self.base.to_path_buf();
                let ok = self
                    .api
                    .audio_play_one_shot(self.world, id, &clip, vol, &root)
                    .is_ok();
                Value::Num(if ok { 1.0 } else { 0.0 })
            }
            "audio_stop" => {
                let id = eid(0)?;
                Value::Num(if self.api.audio_stop_entity(id) > 0 { 1.0 } else { 0.0 })
            }
            "audio_pause" | "audio_resume" => {
                let id = eid(0)?;
                let paused = name == "audio_pause";
                let mut n = 0;
                for v in self.api.audio.voices.iter_mut().filter(|v| v.entity == id.0) {
                    v.paused = paused;
                    n += 1;
                }
                Value::Num(if n > 0 { 1.0 } else { 0.0 })
            }
            "audio_state" => {
                let (playing, t, clip, n) = self.api.audio_state(eid(0)?);
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Num(if playing { 1.0 } else { 0.0 }),
                    Value::Num(t as f64),
                    Value::Str(clip),
                    Value::Num(n as f64),
                ])))
            }
            "audio_listener_volume" => Value::Num(self.api.audio_listener_volume_get() as f64),
            "set_audio_listener_volume" => {
                let v = ca::as_num(args.first()).unwrap_or(1.0) as f32;
                Value::Num(self.api.audio_listener_volume(v) as f64)
            }
            "audio_stats" => {
                let plays = self.api.audio.voices.len();
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Num(plays as f64),
                    Value::Num(self.api.audio.mixed_frames as f64),
                ])))
            }
            other => return Err(format!("未知组件宿主函数 {other}")),
        })
    }
}

/// `FieldValue` → 脚本值（`get_component` 返回值口径）。
fn value_of_fv(v: &crate::component::FieldValue) -> Value {
    use crate::component::FieldValue as F;
    let arr = |a: &[f32]| {
        Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(
            a.iter().map(|x| Value::Num(*x as f64)).collect(),
        )))
    };
    match v {
        F::F32(n) => Value::Num(*n as f64),
        F::I32(n) => Value::Num(*n as f64),
        F::U32(n) => Value::Num(*n as f64),
        F::Bool(b) => Value::Bool(*b),
        F::Color(c) => Value::Num(*c as f64),
        F::Choice(c) => Value::Num(*c as f64),
        F::Vec3(a) => arr(a),
        F::Vec2(a) => arr(a),
        F::Text(s) => Value::Str(s.clone()),
    }
}

/// 字段名归一：Unity 口语（`useGravity`/`mass`）→ schema 名。
fn canon_field_for(kind: crate::component::ComponentKind, field: &str) -> String {
    crate::component::canon_field(kind, field)
}

impl<'a> EntityHost<'a> {
    /// 2D 宿主函数：目标实体（首个数字参数 = 实体 id；省略 = 当前脚本实体）。
    ///
    /// 返回 `(EntityId, 参数起点)`。只有"至少两个参数"才把首个数字当实体，
    /// 这样 `sprite_set_frame(3)` 仍然表示"给当前实体设第 3 帧"。
    fn sprite_target(&self, args: &[Value]) -> (EntityId, usize) {
        if args.len() >= 2 {
            if let Value::Num(n) = args[0] {
                let id = EntityId::from_u64(n.max(0.0) as u64);
                if self.world.get(id).is_some() {
                    return (id, 1);
                }
            }
        }
        (self.entity, 0)
    }

    fn sprite_call(&mut self, name: &str, args: &[Value]) -> Result<Value, String> {
        use becf_script::component_api as ca;
        let (id, base) = self.sprite_target(args);
        let arg = |i: usize| -> Option<&Value> { args.get(base + i) };
        let num = |i: usize| ca::as_num(arg(i));
        let text = |i: usize| ca::as_text(arg(i));
        let bool_at = |i: usize| -> Option<bool> {
            match arg(i) {
                Some(Value::Bool(b)) => Some(*b),
                Some(Value::Num(n)) => Some(*n != 0.0),
                _ => None,
            }
        };
        let flag = |b: bool| Value::Num(if b { 1.0 } else { 0.0 });

        let e = self
            .world
            .get_mut(id)
            .ok_or_else(|| format!("{name}：实体不存在 #{:?}", id))?;
        // 需要精灵的调用：没有组件就补一个默认实例（与 Inspector 加组件同语义）。
        let need_sprite = !matches!(
            name,
            "sprite_is_playing" | "sprite_animation_frame" | "sprite_sorting"
        );
        if need_sprite && e.sprites.is_empty() {
            let _ = crate::component::add_default(e, crate::component::ComponentKind::Sprite);
        }
        let need_anim = matches!(
            name,
            "sprite_play"
                | "sprite_pause"
                | "sprite_resume"
                | "sprite_stop"
                | "sprite_is_playing"
                | "sprite_animation_frame"
                | "sprite_direction"
        );
        if need_anim && e.sprite_anims.is_empty() {
            let _ = crate::component::add_default(e, crate::component::ComponentKind::SpriteAnimation);
        }

        match name {
            "sprite_set_texture" => {
                let p = text(0);
                if p.trim().is_empty() {
                    return Err("sprite_set_texture：纹理路径为空".into());
                }
                let s = e.sprites.first_mut().ok_or("Sprite 组件不存在")?;
                s.texture = p;
                Ok(flag(true))
            }
            "sprite_set_atlas" => {
                let cw = num(0).ok_or("sprite_set_atlas：需要 cell_w")? as i32;
                let ch = num(1).ok_or("sprite_set_atlas：需要 cell_h")? as i32;
                let cols = num(2).unwrap_or(0.0) as i32;
                let rows = num(3).unwrap_or(0.0) as i32;
                if cw <= 0 || ch <= 0 {
                    return Err("sprite_set_atlas：cell_w/cell_h 必须 > 0".into());
                }
                let s = e.sprites.first_mut().ok_or("Sprite 组件不存在")?;
                s.cell_w = cw;
                s.cell_h = ch;
                s.columns = cols;
                s.rows = rows;
                Ok(flag(true))
            }
            "sprite_set_region" => {
                let x = num(0).ok_or("sprite_set_region：需要 x")?;
                let y = num(1).ok_or("sprite_set_region：需要 y")?;
                let w = num(2).ok_or("sprite_set_region：需要 w")?;
                let h = num(3).ok_or("sprite_set_region：需要 h")?;
                let s = e.sprites.first_mut().ok_or("Sprite 组件不存在")?;
                s.region = format!("{x},{y},{w},{h}");
                Ok(flag(true))
            }
            "sprite_set_frame" => {
                let f = num(0).ok_or("sprite_set_frame：需要帧号")? as i32;
                let s = e.sprites.first_mut().ok_or("Sprite 组件不存在")?;
                s.frame = f.max(0);
                Ok(flag(true))
            }
            "sprite_frame" => {
                let s = e.sprites.first().ok_or("Sprite 组件不存在")?;
                Ok(Value::Num(s.frame as f64))
            }
            "sprite_direction" => {
                let dir = num(0).ok_or("sprite_direction：需要方向 0..3")? as i32;
                if !(0..=3).contains(&dir) {
                    return Err("sprite_direction：方向需为 0(down)..3(right)".into());
                }
                let cols = e.sprites.first().map(|s| s.columns.max(1)).unwrap_or(1);
                let cur = e.sprites.first().map(|s| s.frame).unwrap_or(0);
                let col = cur.rem_euclid(cols);
                if let Some(a) = e.sprite_anims.first_mut() {
                    a.row = dir;
                }
                if let Some(s) = e.sprites.first_mut() {
                    s.frame = dir * cols + col;
                }
                Ok(flag(true))
            }
            "sprite_play" => {
                let clip = text(0);
                let launch = bool_at(1);
                let spd = num(2);
                let a = e.sprite_anims.first_mut().ok_or("SpriteAnimation 组件不存在")?;
                if !clip.is_empty() {
                    a.clip = clip;
                }
                if let Some(l) = launch {
                    a.r#loop = l;
                }
                if let Some(s) = spd {
                    a.speed = s as f32;
                }
                a.playing = true;
                a.time = 0.0;
                if let Some(sp) = e.sprites.first_mut() {
                    sp.frame = a.row.max(0)
                        * if sp.columns > 0 { sp.columns } else { 1 };
                }
                Ok(flag(true))
            }
            "sprite_pause" => {
                let a = e.sprite_anims.first_mut().ok_or("SpriteAnimation 组件不存在")?;
                let was = a.playing;
                a.playing = false;
                Ok(flag(was))
            }
            "sprite_resume" => {
                let a = e.sprite_anims.first_mut().ok_or("SpriteAnimation 组件不存在")?;
                a.playing = true;
                Ok(flag(true))
            }
            "sprite_stop" => {
                let a = e.sprite_anims.first_mut().ok_or("SpriteAnimation 组件不存在")?;
                a.playing = false;
                a.time = 0.0;
                let row = a.row.max(0);
                let frames = a.frames.clone();
                let seq = crate::sprite2d::split_list(&a.sequence);
                let first_col = frames
                    .split(',')
                    .filter_map(|x| x.trim().parse::<i32>().ok())
                    .next()
                    .unwrap_or(0);
                if let Some(sp) = e.sprites.first_mut() {
                    sp.frame = if seq.is_empty() {
                        row * sp.columns.max(1) + first_col
                    } else {
                        0
                    };
                    if let Some(t) = seq.first() {
                        sp.texture = t.clone();
                    }
                }
                Ok(flag(true))
            }
            "sprite_is_playing" => {
                let p = e.sprite_anims.first().map(|a| a.playing).unwrap_or(false);
                Ok(flag(p))
            }
            "sprite_animation_frame" => {
                let a = match e.sprite_anims.first() {
                    Some(a) => a,
                    None => return Ok(Value::Num(-1.0)),
                };
                let seq = crate::sprite2d::split_list(&a.sequence);
                let frames = crate::sprite2d::public_frame_list(a, &seq, e.sprites.first());
                if frames.is_empty() {
                    return Ok(Value::Num(-1.0));
                }
                let fps = (a.fps.max(0.0) * a.speed.max(0.0)).max(1e-6);
                let idx = crate::sprite2d::public_frame_index_at(a.time, fps, frames.len(), a.r#loop);
                Ok(Value::Num(idx as f64))
            }
            "sprite_sorting" => {
                let raw = text(0);
                let layer = if raw.trim().is_empty() {
                    "Default".to_string()
                } else {
                    raw
                };
                let order = num(1).unwrap_or(0.0) as i32;
                if e.sprites.is_empty() {
                    let _ = crate::component::add_default(e, crate::component::ComponentKind::Sprite);
                }
                let s = e.sprites.first_mut().ok_or("Sprite 组件不存在")?;
                s.sorting_layer = layer;
                s.order = order;
                Ok(flag(true))
            }
            "sprite_flip" => {
                let fx = bool_at(0).unwrap_or(false);
                let fy = bool_at(1).unwrap_or(false);
                let s = e.sprites.first_mut().ok_or("Sprite 组件不存在")?;
                s.flip_x = fx;
                s.flip_y = fy;
                Ok(flag(true))
            }
            // ── 2D 物理查询（P0-4）──────────────────────────────────────
            "raycast2d" => {
                let ox = num(0).unwrap_or(0.0) as f32;
                let oy = num(1).unwrap_or(0.0) as f32;
                let dx = num(2).unwrap_or(0.0) as f32;
                let dy = num(3).unwrap_or(0.0) as f32;
                let maxd = num(4).unwrap_or(0.0) as f32;
                let mask = num(5).unwrap_or(255.0) as i64 as u8;
                let hit = crate::physics2d::raycast2d(&*self.world, ox, oy, dx, dy, maxd, mask);
                let arr = match hit {
                    Some(h) => vec![
                        Value::Bool(true),
                        Value::Num(h.entity.0 as f64),
                        Value::Num(h.x as f64),
                        Value::Num(h.y as f64),
                        Value::Num(h.nx as f64),
                        Value::Num(h.ny as f64),
                    ],
                    None => vec![
                        Value::Bool(false),
                        Value::Num(-1.0),
                        Value::Num(0.0),
                        Value::Num(0.0),
                        Value::Num(0.0),
                        Value::Num(0.0),
                    ],
                };
                Ok(Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(arr))))
            }
            "overlap_box2d" => {
                let cx = num(0).unwrap_or(0.0) as f32;
                let cy = num(1).unwrap_or(0.0) as f32;
                let hx = num(2).unwrap_or(0.0) as f32;
                let hy = num(3).unwrap_or(0.0) as f32;
                let mask = num(4).unwrap_or(255.0) as i64 as u8;
                let ids = crate::physics2d::overlap_box2d(&*self.world, cx, cy, hx, hy, mask);
                if std::env::var_os("BECF_PLAY_TRACE").is_some() { eprintln!("[play-bracket] host END overlap_box2d n={}", ids.len()); }
                let arr: Vec<Value> = ids
                    .iter()
                    .map(|id| Value::Num(id.0 as f64))
                    .collect();
                Ok(Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(arr))))
            }
            "overlap_circle2d" => {
                let cx = num(0).unwrap_or(0.0) as f32;
                let cy = num(1).unwrap_or(0.0) as f32;
                let r = num(2).unwrap_or(0.0) as f32;
                let mask = num(3).unwrap_or(255.0) as i64 as u8;
                let ids = crate::physics2d::overlap_circle2d(&*self.world, cx, cy, r, mask);
                let arr: Vec<Value> = ids
                    .iter()
                    .map(|id| Value::Num(id.0 as f64))
                    .collect();
                Ok(Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(arr))))
            }
            other => Err(format!("未知 2D 宿主函数 {other}")),
        }
    }
}

impl Host for EntityHost<'_> {
    fn known_names(&self) -> &[&str] {
        &[
            "log",
            // Python 注入的 `print`/`log` 全局都转发到宿主 "print"。
            "print",
            "self_pos",
            "set_pos",
            "self_yaw",
            "set_yaw",
            "self_name",
            "self_active",
            // ── P0-E：实体句柄 / 变换 / 动态生成 / 继续挂组件 ──────────
            "entity_id",
            "find_entity",
            "set_scale",
            "spawn_empty",
            "spawn_camera",
            "spawn_terrain",
            "spawn_cloud",
            "spawn_count",
            "add_component",
            // 组件反射（四语言共用契约；权威清单 = becf_script::component_api::ENGINE_COMPONENT_HOST_FNS）
            "get_component",
            "set_component",
            "remove_component",
            "component_count",
            "component_schema",
            "components",
            "set_gravity",
            "get_gravity",
            "gravity",
            "rigidbody_velocity",
            "set_rigidbody_velocity",
            "velocity",
            "set_velocity",
            "add_force",
            "add_impulse",
            "try_jump",
            "jump",
            "is_grounded",
            "grounded",
            "physics_step",
            // 运动学积分（管道小鸟：自控重力/速度，不做物理碰撞解算）
            "apply_gravity",
            "integrate",
            "move_with_velocity",
            // AABB / 管道缺口碰撞
            "aabb_overlap",
            "box_overlap",
            "point_in_box",
            "pipe_gap_hit",
            "gap_hit",
            // 鼠标（左键/右键/中键；空格走 key_pressed("space")）
            "mouse_down",
            "mouse_pressed",
            "mouse_clicked",
            "mouse_pos",
            // 帧内鼠标位移（Play 抓取态为原始位移；见 `script_input::mouse_delta`）
            "mouse_delta",
            "mouse_dx",
            "mouse_dy",
            // 运行期生成/回收（模板实例化 + 对象池）
            "spawn_template",
            "pool_spawn",
            "pool_release",
            "pool_count",
            // 分数 / HUD
            "score_get",
            "score_set",
            "score_add",
            "hud_set_text",
            "hud_get_text",
            // 重开场景
            "restart_scene",
            "restart",
            // 相机固定/跟随/看向
            "camera_set_pos",
            "camera_look_at",
            "camera_pitch",
            "camera_set_pitch",
            // 鼠标视角唯一换算 + 基向量（M-F2：枪战「只能左右/方向反」的引擎侧口径）
            "mouse_look",
            "camera_mouse_look",
            "camera_basis",
            "camera_follow",
            "camera_follow_stop",
            // 枪战最小集（M-E）：程序化后坐力 + 枪口火光
            "camera_recoil",
            "light_flash",
            // 音频（AudioSource / AudioListener 播放控制）
            "audio_play",
            "audio_stop",
            "audio_pause",
            "audio_resume",
            "audio_play_one_shot",
            "audio_state",
            "audio_listener_volume",
            "set_audio_listener_volume",
            "audio_stats",
            "bind_script",
            "set_pos_of",
            "set_yaw_of",
            // 2D 输入轴别名 + 整格网格碰撞（2026-12-14 坠星之子移植）
            "input_axis",
            "input_axis_x",
            "input_axis_y",
            "axis_x",
            "axis_y",
            "grid_solid",
            "grid_blocked",
            "grid_size",
            // 屏幕 ↔ 世界（2026-12-15）：鼠标点地 → 世界坐标，四语言同一份口径。
            // 与 `world_to_screen` 对称：无相机时两者都返回全 0。
            "world_to_screen",
            "screen_to_world",
            // P0-H：2D HUD 文本读写
            "ui_set_text",
            "ui_get_text",
            "ui_count",
            // Canvas-first 运行时 UI（2026-12-13）
            "ui_canvas",
            "ui_node",
            "ui_find",
            "ui_text",
            "ui_color",
            "ui_font",
            "ui_rect",
            "ui_anchor",
            "ui_pivot",
            "ui_visible",
            "ui_canvas_of",
            "ui_clicked",
            "ui_hover",
            "ui_pressed",
            "ui_dump",
            // 2D 精灵 / 逐帧动画（四语言同一份契约，字段见 docs/2d/）
            "sprite_set_texture",
            "sprite_set_atlas",
            "sprite_set_region",
            "sprite_set_frame",
            "sprite_frame",
            "sprite_direction",
            "sprite_play",
            "sprite_pause",
            "sprite_resume",
            "sprite_stop",
            "sprite_is_playing",
            "sprite_animation_frame",
            "sprite_sorting",
            "sprite_flip",
            // 2D 物理查询（P0-4，四语言同一份契约）：
            //   raycast2d(ox,oy,dx,dy,max,mask) → [hit, entity, x, y, nx, ny]
            //   overlap_box2d(cx,cy,hx,hy,mask) → [id, …]
            //   overlap_circle2d(cx,cy,r,mask)  → [id, …]
            "raycast2d",
            "overlap_box2d",
            "overlap_circle2d",
        ]
    }

    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        let pt = std::env::var_os("BECF_PLAY_TRACE").is_some();
        if pt && matches!(name, "find_entity" | "entity_id" | "overlap_box2d" | "overlap_circle2d" | "raycast2d") {
            eprintln!("[play-bracket] host BEGIN {name}");
        }
        match name {
            // 组件/物理/音频：统一走 RuntimeApi（记录 created → 运行期组件默认不写回 .bscene）
            "add_component" | "get_component" | "set_component" | "remove_component"
            | "component_count" | "component_schema" | "components"
            | "set_gravity" | "get_gravity" | "gravity"
            | "rigidbody_velocity" | "set_rigidbody_velocity" | "velocity" | "set_velocity"
            | "add_force" | "add_impulse"
            | "try_jump" | "jump" | "is_grounded" | "grounded" | "physics_step"
            | "audio_play" | "audio_stop" | "audio_pause" | "audio_resume"
            | "audio_play_one_shot" | "audio_state" | "audio_listener_volume"
            | "set_audio_listener_volume" | "audio_stats" => match self.api_call(name, args) {
                Ok(v) => v,
                Err(e) => {
                    self.log.push(format!("[script] {}: {e}", self.name));
                    Value::Num(-1.0)
                }
            },
            // 2D：精灵 / 逐帧动画。实体参数可省略（= 当前脚本实体）。
            "sprite_set_texture" | "sprite_set_atlas" | "sprite_set_region"
            | "sprite_set_frame" | "sprite_frame" | "sprite_direction" | "sprite_play"
            | "sprite_pause" | "sprite_resume" | "sprite_stop" | "sprite_is_playing"
            | "sprite_animation_frame" | "sprite_sorting" | "sprite_flip" => {
                match self.sprite_call(name, args) {
                    Ok(v) => v,
                    Err(e) => {
                        self.log.push(format!("[script] {}: {e}", self.name));
                        Value::Num(-1.0)
                    }
                }
            }
            // `print` 是 Python 侧的同一个入口（pyhost 把注入的 `print`/`log`
            // 全局都转发到宿主 "print"，见 becf-script/src/pyhost/bridge.rs:232）。
            "log" | "print" => {
                let msg = args
                    .iter()
                    .map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ");
                self.log.push(format!("[script] {}: {msg}", self.name));
                Value::Num(1.0)
            }
            "self_pos" => match self.world.get(self.entity) {
                Some(e) => Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(
                    e.transform.pos.iter().map(|x| Value::Num(*x as f64)).collect(),
                ))),
                None => Value::Nil,
            },
            "set_pos" => {
                let (x, y, z) = (Self::arg_f(args, 0), Self::arg_f(args, 1), Self::arg_f(args, 2));
                match self.world.get_mut(self.entity) {
                    Some(e) => {
                        e.transform.pos = [x, y, z];
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "self_yaw" => match self.world.get(self.entity) {
                Some(e) => Value::Num(e.transform.yaw as f64),
                None => Value::Nil,
            },
            "set_yaw" => {
                let yaw = Self::arg_f(args, 0);
                match self.world.get_mut(self.entity) {
                    Some(e) => {
                        e.transform.yaw = yaw;
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "self_name" => Value::Str(self.name.clone()),
            "self_active" => match self.world.get(self.entity) {
                Some(e) => Value::Bool(e.active_in_hierarchy(self.world)),
                None => Value::Bool(false),
            },
            "entity_id" => Value::Num(self.entity.as_u64() as f64),
            // 按名字找实体（管道/分数 UI/相机等跨实体引用）；找不到返回 0。
            "find_entity" => {
                let want = args.first().map(Value::as_str).unwrap_or_default();
                let id = self
                    .world
                    .entities
                    .iter()
                    .find(|e| e.name == want.trim())
                    .map(|e| e.id);
                if pt { eprintln!("[play-bracket] host END find_entity want={want} id={}", id.map(|i| i.as_u64()).unwrap_or(0)); }
                Value::Num(id.map(|i| i.as_u64()).unwrap_or(0) as f64)
            }
            "set_scale" => {
                let (x, y, z) = (Self::arg_f(args, 0), Self::arg_f(args, 1), Self::arg_f(args, 2));
                match self.world.get_mut(self.entity) {
                    Some(e) => {
                        e.transform.scale = [x, y, z];
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "spawn_empty" => {
                let nm = args.first().map(Value::as_str).unwrap_or_else(|| "空对象".to_string());
                let nm = if nm.trim().is_empty() { "空对象".to_string() } else { nm };
                let pos = [Self::arg_f(args, 1), Self::arg_f(args, 2), Self::arg_f(args, 3)];
                let id = crate::runtime_spawn::spawn_empty(
                    self.world, self.script, self.spawns, &nm, pos,
                );
                self.log.push(format!(
                    "[script] {}: spawn_empty name={nm} id=#{}",
                    self.name,
                    id.as_u64()
                ));
                Value::Num(id.as_u64() as f64)
            }
            "spawn_camera" => {
                let nm = args.first().map(Value::as_str).unwrap_or_else(|| "相机".to_string());
                let nm = if nm.trim().is_empty() { "相机".to_string() } else { nm };
                let pos = [Self::arg_f(args, 1), Self::arg_f(args, 2), Self::arg_f(args, 3)];
                let yaw = Self::arg_f(args, 4);
                let fov = if args.len() > 5 { Self::arg_f(args, 5) } else { 60.0 };
                let id = crate::runtime_spawn::spawn_camera(
                    self.world, self.script, self.spawns, &nm, pos, yaw, fov,
                );
                self.log.push(format!(
                    "[script] {}: spawn_camera name={nm} id=#{} pos={:.2},{:.2},{:.2} yaw={yaw:.3} fov={fov:.1}",
                    self.name,
                    id.as_u64(),
                    pos[0],
                    pos[1],
                    pos[2]
                ));
                Value::Num(id.as_u64() as f64)
            }
            "spawn_terrain" => {
                let nm = args.first().map(Value::as_str).unwrap_or_else(|| "地形".to_string());
                let nm = if nm.trim().is_empty() { "地形".to_string() } else { nm };
                let pos = [Self::arg_f(args, 1), Self::arg_f(args, 2), Self::arg_f(args, 3)];
                let sx = if args.len() > 4 { Self::arg_f(args, 4) } else { 100.0 };
                let sz = if args.len() > 5 { Self::arg_f(args, 5) } else { sx };
                let seg = if args.len() > 6 { Self::arg_f(args, 6) as i32 } else { 32 };
                let h = if args.len() > 7 { Self::arg_f(args, 7) } else { 4.0 };
                let seed = if args.len() > 8 { Self::arg_f(args, 8) as u32 } else { 1337 };
                let id = crate::runtime_spawn::spawn_terrain(
                    self.world, self.script, self.spawns, &nm, pos, [sx, sz], seg, h, seed,
                );
                self.log.push(format!(
                    "[script] {}: spawn_terrain name={nm} id=#{} pos={:.2},{:.2},{:.2} size={sx:.1}x{sz:.1} seg={seg} h={h:.2} seed={seed}",
                    self.name,
                    id.as_u64(),
                    pos[0],
                    pos[1],
                    pos[2]
                ));
                Value::Num(id.as_u64() as f64)
            }
            "spawn_cloud" => {
                let nm = args.first().map(Value::as_str).unwrap_or_else(|| "体积云".to_string());
                let nm = if nm.trim().is_empty() { "体积云".to_string() } else { nm };
                let pos = [Self::arg_f(args, 1), Self::arg_f(args, 2), Self::arg_f(args, 3)];
                let sx = if args.len() > 4 { Self::arg_f(args, 4) } else { 60.0 };
                let sy = if args.len() > 5 { Self::arg_f(args, 5) } else { 20.0 };
                let sz = if args.len() > 6 { Self::arg_f(args, 6) } else { 60.0 };
                let density = if args.len() > 7 { Self::arg_f(args, 7) } else { 0.55 };
                let color = if args.len() > 8 { (Self::arg_f(args, 8) as u32) & 0x00ff_ffff } else { 0x00f2_f6ff };
                let seed = if args.len() > 9 { Self::arg_f(args, 9) as u32 } else { 7 };
                let id = crate::runtime_spawn::spawn_volume_cloud(
                    self.world,
                    self.script,
                    self.spawns,
                    &nm,
                    pos,
                    [sx, sy, sz],
                    density,
                    color,
                    crate::entity::VolumeCloudComp::default().wind,
                    seed,
                );
                self.log.push(format!(
                    "[script] {}: spawn_cloud name={nm} id=#{} pos={:.2},{:.2},{:.2} size={sx:.1}x{sy:.1}x{sz:.1} density={density:.2} tier={}",
                    self.name,
                    id.as_u64(),
                    pos[0],
                    pos[1],
                    pos[2],
                    crate::cloud_volume::QUALITY_TIER
                ));
                Value::Num(id.as_u64() as f64)
            }
            // ── 输入（2026-12-13，脚本只读）────────────────────────────────
            // 宿主每帧调 `becf_engine::script_input::set(&ctx.input)`；脚本用
            // key_down("w") / key_pressed("space") / key_axis("x") 读取。
            "key_down" => {
                let k = args.first().map(Value::as_str).unwrap_or_default();
                Value::Bool(crate::script_input::key_down(&k))
            }
            "key_pressed" => {
                let k = args.first().map(Value::as_str).unwrap_or_default();
                Value::Bool(crate::script_input::key_pressed(&k))
            }
            "key_axis" => {
                let axis = args
                    .first()
                    .map(Value::as_str)
                    .unwrap_or_else(|| "x".to_string());
                Value::Num(crate::script_input::key_axis(&axis))
            }
            // 2D 输入轴别名（2026-12-14 坠星之子移植）：与 `key_axis("x"/"y")` 完全等价，
            // 只是把 `BecfHost`（script_host.rs:1124）里的同名入口在这台宿主上补齐，
            // 这样同一份 Lua 控制器在编辑器 Play 与打包运行时都能读到输入。
            "input_axis_x" | "axis_x" => {
                Value::Num(crate::script_input::key_axis("x"))
            }
            "input_axis_y" | "axis_y" => {
                Value::Num(crate::script_input::key_axis("y"))
            }
            "input_axis" => Value::Num(crate::script_input::key_axis("x")),
            // 2D 网格碰撞（2026-12-14 坠星之子移植）：整格实心掩码查询（**世界单位**口径）。
            // `grid_solid(x,y)` 世界点是否实心；`grid_blocked(cx,cy,hw,hh)` AABB 是否撞墙；
            // `grid_size()` 返回 "宽,高"（世界单位）。缺失 collision 数据时退化为无碰撞。
            "grid_solid" => Value::Bool(
                crate::grid_collision::load_for_project()
                    .map(|g| g.solid_at_units(Self::arg_f(args, 0), Self::arg_f(args, 1)))
                    .unwrap_or(false),
            ),
            "grid_blocked" => Value::Bool(
                crate::grid_collision::load_for_project()
                    .map(|g| {
                        g.aabb_blocked_units(
                            Self::arg_f(args, 0),
                            Self::arg_f(args, 1),
                            Self::arg_f(args, 2),
                            Self::arg_f(args, 3),
                        )
                    })
                    .unwrap_or(false),
            ),
            "grid_size" => match crate::grid_collision::load_for_project() {
                Some(g) => {
                    let (w, h) = g.world_size_units();
                    Value::Str(format!("{w},{h}"))
                }
                None => Value::Str(String::new()),
            },
            // 屏幕 ↔ 世界（2026-12-15）。上一轮 grid_*/input_axis* 只在 BecfHost 里有臂、
            // EntityHost 缺，脚本一调就 nil；这次两个宿主一次补齐。
            // 实现统一走 `projection` 的当前视图快照（渲染端每帧发布）。
            "world_to_screen" => {
                let p = crate::projection::world_to_screen_current([
                    Self::arg_f(args, 0),
                    Self::arg_f(args, 1),
                    Self::arg_f(args, 2),
                ]);
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Num(p[0]),
                    Value::Num(p[1]),
                    Value::Num(p[2]),
                ])))
            }
            "screen_to_world" => {
                // 第 3 参可选：缺省 = 近平面（3D）/ 忽略（2D 正交）。
                let depth = args.get(2).and_then(|v| match v {
                    Value::Num(n) => Some(*n as f32),
                    _ => None,
                });
                let p = crate::projection::screen_to_world_current(
                    Self::arg_f(args, 0),
                    Self::arg_f(args, 1),
                    depth,
                );
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Num(p[0]),
                    Value::Num(p[1]),
                    Value::Num(p[2]),
                ])))
            }
            // ── 模型引用（2026-12-13）：脚本生成子弹/敌机时挂几何 ────────────
            // 只写 MeshRef，不从磁盘加载；渲染侧按 `segment` 在自己已加载的
            // 模型表里查（同名 segment 复用同一份网格）。
            "set_mesh" => {
                let id = EntityId::from_u64(Self::arg_f(args, 0) as u64);
                let volume = args
                    .get(1)
                    .map(Value::as_str)
                    .unwrap_or_else(|| "obj".to_string());
                let segment = args.get(2).map(Value::as_str).unwrap_or_default();
                match self.world.get_mut(id) {
                    Some(e) => {
                        e.mesh = Some(crate::entity::MeshRef {
                            volume,
                            segment: segment.clone(),
                            line: 0,
                            material: String::new(),
                            cast_shadow: true,
                            receive_shadow: true,
                            visible: true,
                            ..Default::default()
                        });
                        self.log.push(format!(
                            "[script] {}: set_mesh #{} segment={segment}",
                            self.name,
                            id.as_u64()
                        ));
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            // 销毁实体（含子级），Unity Destroy 语义；返回 1=成功，0=不存在。
            // 墓碑化而不是硬删：`id == entities 下标` 是引擎不变量（GAP-D2-9），
            // 硬删会让后续 get(id) 错位（子弹位置写错、存盘报「根实体不存在」）。
            "destroy_entity" => {
                let id = EntityId::from_u64(Self::arg_f(args, 0) as u64);
                let removed = self.world.retire(id);
                if removed {
                    self.log.push(format!(
                        "[script] {}: destroy_entity #{}",
                        self.name,
                        id.as_u64()
                    ));
                }
                Value::Num(if removed { 1.0 } else { 0.0 })
            }
            "spawn_count" => Value::Num(self.spawns.records.len() as f64),
            "bind_script" => {
                let id = EntityId::from_u64(Self::arg_f(args, 0) as u64);
                let path = args.get(1).map(Value::as_str).unwrap_or_default().replace('\\', "/");
                let event = args.get(2).map(Value::as_str).unwrap_or_else(|| "update".to_string());
                match self.world.get_mut(id) {
                    Some(e) => {
                        e.scripts.push(crate::entity::ScriptComp {
                            path,
                            event,
                            ..crate::entity::ScriptComp::default()
                        });
                        self.log.push(format!(
                            "[script] {}: bind_script id=#{} path={} event={}",
                            self.name,
                            id.as_u64(),
                            e.scripts.last().map(|c| c.path.as_str()).unwrap_or(""),
                            e.scripts.last().map(|c| c.event.as_str()).unwrap_or("")
                        ));
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "set_pos_of" => {
                let id = EntityId::from_u64(Self::arg_f(args, 0) as u64);
                let p = [Self::arg_f(args, 1), Self::arg_f(args, 2), Self::arg_f(args, 3)];
                match self.world.get_mut(id) {
                    Some(e) => {
                        e.transform.pos = p;
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "set_yaw_of" => {
                let id = EntityId::from_u64(Self::arg_f(args, 0) as u64);
                let yaw = Self::arg_f(args, 1);
                match self.world.get_mut(id) {
                    Some(e) => {
                        e.transform.yaw = yaw;
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            // 任意实体的缩放（2026-12-13）：C# 玩法做受击闪烁/爆炸缩放用。
            "set_scale_of" => {
                let id = EntityId::from_u64(Self::arg_f(args, 0) as u64);
                let s = Self::arg_f(args, 1);
                match self.world.get_mut(id) {
                    Some(e) => {
                        e.transform.scale = [s, s, s];
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            // ── UI 运行时（Canvas-first，2026-12-13）：创建/改属性/查询 ──────
            // 全部直接读写实体上的 UiComp，不返回、不解析整段 UI 文本。
            "ui_canvas" => {
                let name = args.first().map(Value::as_str).unwrap_or_else(|| "Canvas".to_string());
                let mode_s = args.get(1).map(Value::as_str).unwrap_or_else(|| "overlay".to_string());
                let Some(mode) = crate::entity::CanvasMode::parse(&mode_s) else {
                    self.log.push(format!(
                        "[script] {}: ui_canvas 未知模式 {mode_s:?}（overlay|screen_space_camera|world_space）",
                        self.name
                    ));
                    return Value::Num(0.0);
                };
                let camera = args.get(2).map(Value::as_str).unwrap_or_default();
                let sort = args.get(3).map(|v| v.num() as i32).unwrap_or(0);
                let id = self.spawn_ui(self.entity, &name, crate::entity::UiWidget::Canvas);
                if let Some(u) = self.ui_comp_mut(id) {
                    u.widget = crate::entity::UiWidget::Canvas;
                    u.render_mode = mode;
                    u.camera = camera.clone();
                    u.sorting_order = sort;
                }
                self.log.push(format!(
                    "[script] {}: ui_canvas name={name} mode={} camera={camera:?} sort={sort} id=#{}",
                    self.name,
                    mode.as_str(),
                    id.as_u64()
                ));
                Value::Num(id.as_u64() as f64)
            }
            "ui_node" => {
                let parent = self.arg_ui_id(args.first()).unwrap_or(self.entity);
                let name = args.get(1).map(Value::as_str).unwrap_or_default();
                let w_s = args.get(2).map(Value::as_str).unwrap_or_else(|| "text".to_string());
                let Some(widget) = crate::entity::UiWidget::parse(&w_s) else {
                    self.log.push(format!(
                        "[script] {}: ui_node 未知控件 {w_s:?}（text|image|button|panel）",
                        self.name
                    ));
                    return Value::Num(0.0);
                };
                let widget = if widget == crate::entity::UiWidget::Canvas {
                    crate::entity::UiWidget::Panel
                } else {
                    widget
                };
                let id = self.spawn_ui(parent, &name, widget);
                self.log.push(format!(
                    "[script] {}: ui_node parent=#{} name={name} widget={} id=#{}",
                    self.name,
                    parent.as_u64(),
                    widget.as_str(),
                    id.as_u64()
                ));
                Value::Num(id.as_u64() as f64)
            }
            "ui_find" => {
                let name = args.first().map(Value::as_str).unwrap_or_default();
                let id = self
                    .world
                    .entities
                    .iter()
                    .find(|e| e.name == name.trim() && !e.uis.is_empty())
                    .map(|e| e.id);
                Value::Num(id.map(|i| i.as_u64()).unwrap_or(0) as f64)
            }
            "ui_text" | "ui_set_text" | "hud_set_text" => {
                let Some(id) = self.arg_ui_id(args.first()) else {
                    return Value::Num(0.0);
                };
                let text = args.get(1).map(Value::as_str).unwrap_or_default();
                let before = self
                    .world
                    .get(id)
                    .and_then(|e| e.uis.first().map(|u| u.text.clone()))
                    .unwrap_or_default();
                match self.ui_comp_mut(id) {
                    Some(u) => {
                        u.text = text.clone();
                        crate::runlog::event(
                            "ui_text",
                            &[
                                ("script", self.script.to_string()),
                                ("entity", format!("#{}", id.as_u64())),
                                ("before", before.clone()),
                                ("after", text.clone()),
                            ],
                        );
                        self.log.push(format!(
                            "[script] {}: ui_text #{}: {before:?} -> {text:?}",
                            self.name,
                            id.as_u64()
                        ));
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "ui_color" => {
                let Some(id) = self.arg_ui_id(args.first()) else {
                    return Value::Num(0.0);
                };
                let rgb = Self::arg_f(args, 1) as u32 & 0x00FF_FFFF;
                match self.ui_comp_mut(id) {
                    Some(u) => {
                        u.color = rgb;
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "ui_font" => {
                let Some(id) = self.arg_ui_id(args.first()) else {
                    return Value::Num(0.0);
                };
                let px = Self::arg_f(args, 1).clamp(4.0, 200.0);
                match self.ui_comp_mut(id) {
                    Some(u) => {
                        u.font_size = px;
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "ui_rect" => {
                let Some(id) = self.arg_ui_id(args.first()) else {
                    return Value::Num(0.0);
                };
                let (x, y, w, h) = (
                    Self::arg_f(args, 1),
                    Self::arg_f(args, 2),
                    Self::arg_f(args, 3),
                    Self::arg_f(args, 4),
                );
                match self.ui_comp_mut(id) {
                    Some(u) => {
                        u.pos = [x, y];
                        u.size = [w, h];
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "ui_anchor" => {
                let Some(id) = self.arg_ui_id(args.first()) else {
                    return Value::Num(0.0);
                };
                let mn = [Self::arg_f(args, 1), Self::arg_f(args, 2)];
                let mx = [Self::arg_f(args, 3), Self::arg_f(args, 4)];
                match self.ui_comp_mut(id) {
                    Some(u) => {
                        u.anchor = mn;
                        u.anchor_max = mx;
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "ui_pivot" => {
                let Some(id) = self.arg_ui_id(args.first()) else {
                    return Value::Num(0.0);
                };
                let px = Self::arg_f(args, 1);
                let py = Self::arg_f(args, 2);
                match self.ui_comp_mut(id) {
                    Some(u) => {
                        u.pivot = [px, py];
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "ui_visible" => {
                let Some(id) = self.arg_ui_id(args.first()) else {
                    return Value::Num(0.0);
                };
                let on = args.get(1).map(|v| v.truthy()).unwrap_or(true);
                match self.ui_comp_mut(id) {
                    Some(u) => {
                        u.visible = on;
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "ui_canvas_of" => {
                let Some(id) = self.arg_ui_id(args.first()) else {
                    return Value::Num(0.0);
                };
                let mode_s = args.get(1).map(Value::as_str).unwrap_or_else(|| "overlay".to_string());
                let Some(mode) = crate::entity::CanvasMode::parse(&mode_s) else {
                    return Value::Num(0.0);
                };
                let camera = args.get(2).map(Value::as_str).unwrap_or_default();
                let sort = args.get(3).map(|v| v.num() as i32).unwrap_or(0);
                match self.ui_comp_mut(id) {
                    Some(u) => {
                        u.widget = crate::entity::UiWidget::Canvas;
                        u.render_mode = mode;
                        u.camera = camera;
                        u.sorting_order = sort;
                        Value::Num(1.0)
                    }
                    None => Value::Num(0.0),
                }
            }
            "ui_clicked" | "ui_hover" | "ui_pressed" => {
                let Some(id) = self.arg_ui_id(args.first()) else {
                    return Value::Bool(false);
                };
                let Some(ptr) = self.ptr else {
                    return Value::Bool(false);
                };
                Value::Bool(match name {
                    "ui_clicked" => ptr.is_clicked(id),
                    "ui_hover" => ptr.is_hovered(id),
                    _ => ptr.is_pressed(id),
                })
            }
            "ui_dump" => {
                let mut out = String::new();
                if let Some(f) = self.ui {
                    for c in &f.canvases {
                        out.push_str(&format!(
                            "canvas {} {:?} sort={} visible={} nodes={};",
                            c.name, c.mode, c.sorting_order, c.visible, c.node_count
                        ));
                    }
                }
                Value::Str(out)
            }
            "ui_get_text" | "hud_get_text" => {
                let target = args.first().map(Value::as_str).unwrap_or_default();
                match self.find_ui(target.as_str()) {
                    Some(id) => Value::Str(
                        self.world
                            .get(id)
                            .and_then(|e| e.uis.first().map(|u| u.text.clone()))
                            .unwrap_or_default(),
                    ),
                    None => Value::Nil,
                }
            }
            "ui_count" => Value::Num(
                self.world
                    .entities
                    .iter()
                    .filter(|e| !e.uis.is_empty())
                    .count() as f64,
            ),

            // ── 鼠标输入（左键/右键/中键；空格用 key_pressed("space")） ──
            "mouse_down" => Value::Bool(crate::script_input::mouse_down(
                Self::arg_mouse_button(args, 0),
            )),
            "mouse_pressed" => Value::Bool(crate::script_input::mouse_pressed(
                Self::arg_mouse_button(args, 0),
            )),
            "mouse_clicked" => Value::Bool(crate::script_input::mouse_clicked()),
            "mouse_pos" => {
                let p = crate::script_input::mouse_position();
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Num(p[0]),
                    Value::Num(p[1]),
                ])))
            }
            "mouse_delta" => {
                let d = crate::script_input::mouse_delta();
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Num(d[0]),
                    Value::Num(d[1]),
                ])))
            }
            "mouse_dx" => Value::Num(crate::script_input::mouse_delta()[0]),
            "mouse_dy" => Value::Num(crate::script_input::mouse_delta()[1]),

            // ── 运动学积分（脚本自控重力/速度；不做碰撞解算） ──
            "apply_gravity" => {
                let id = self.arg_entity(args, 0);
                let dt = Self::arg_f(args, 1).max(0.0);
                self.api.physics.apply_gravity(id, dt);
                Value::Num(1.0)
            }
            "integrate" | "move_with_velocity" => {
                let id = self.arg_entity(args, 0);
                let dt = Self::arg_f(args, 1).max(0.0);
                match self.api.physics.integrate(&mut self.world, id, dt) {
                    Some(p) => Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                        Value::Num(p[0] as f64),
                        Value::Num(p[1] as f64),
                        Value::Num(p[2] as f64),
                    ]))),
                    None => Value::Nil,
                }
            }

            // ── AABB / 管道缺口碰撞 ──
            "aabb_overlap" => {
                let a = self.arg_entity(args, 0);
                let b = self.arg_entity(args, 1);
                Value::Bool(crate::physics_runtime::aabb_overlap(
                    &self.world, a, b,
                ))
            }
            "box_overlap" => {
                // 中心 xyz + 全尺寸 w/h/d，两组共 12 个数。
                let g = |i: usize| Self::arg_f(args, i);
                Value::Bool(crate::physics_runtime::box_overlap(
                    g(0), g(1), g(2), g(3), g(4), g(5),
                    g(6), g(7), g(8), g(9), g(10), g(11),
                ))
            }
            "point_in_box" => {
                // px,py,pz, cx,cy,cz, w,h,d
                let g = |i: usize| Self::arg_f(args, i);
                Value::Bool(crate::physics_runtime::point_in_box(
                    g(0), g(1), g(2), g(3), g(4), g(5), g(6), g(7), g(8),
                ))
            }
            "pipe_gap_hit" | "gap_hit" => {
                // bird_id, pipe_x, pipe_z, pipe_w, pipe_d, gap_y, gap_h
                let bird = self.arg_entity(args, 0);
                let g = |i: usize| Self::arg_f(args, i);
                match crate::physics_runtime::entity_aabb(&self.world, bird) {
                    Some(ab) => Value::Bool(crate::physics_runtime::pipe_gap_hit(
                        &ab, g(1), g(2), g(3), g(4), g(5), g(6),
                    )),
                    None => Value::Bool(false),
                }
            }

            // ── 运行期生成 / 回收（模板实例化 + 对象池） ──
            "spawn_template" => {
                let template = self.arg_entity(args, 0);
                let (name, vec_start) = match args.get(1) {
                    Some(Value::Str(s)) => (s.clone(), 2usize),
                    _ => (String::new(), 1usize),
                };
                let pos = Self::arg_vec3(args, vec_start).unwrap_or([0.0, 0.0, 0.0]);
                match crate::runtime_spawn::spawn_template(
                    &mut self.world,
                    &self.name,
                    &mut self.spawns,
                    template,
                    &name,
                    pos,
                ) {
                    Ok(id) => {
                        self.log.push(format!(
                            "[script] {}: spawn_template #{} @ ({:.2},{:.2},{:.2})",
                            self.name,
                            id.as_u64(),
                            pos[0],
                            pos[1],
                            pos[2]
                        ));
                        Value::Num(id.as_u64() as f64)
                    }
                    Err(e) => {
                        self.log.push(format!("[script] {}: spawn_template: {e}", self.name));
                        Value::Num(-1.0)
                    }
                }
            }
            "pool_spawn" => {
                // pool_name, template_id, [name], x,y,z
                let pool = args
                    .first()
                    .map(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "default".to_string());
                let template = self.arg_entity(args, 1);
                let (name, vec_start) = match args.get(2) {
                    Some(Value::Str(s)) => (s.clone(), 3usize),
                    _ => (String::new(), 2usize),
                };
                let pos = Self::arg_vec3(args, vec_start).unwrap_or([0.0, 0.0, 0.0]);
                if let Some(id) = self.api.pool_take(&pool) {
                    if let Some(e) = self.world.get_mut(id) {
                        e.active = true;
                        e.transform.pos = pos;
                        if !name.trim().is_empty() {
                            e.name = name.trim().to_string();
                        }
                    }
                    self.api.physics.set_velocity(id, [0.0, 0.0, 0.0]);
                    self.log.push(format!(
                        "[script] {}: pool_spawn 复用池「{pool}」#{} @ ({:.2},{:.2},{:.2})",
                        self.name,
                        id.as_u64(),
                        pos[0],
                        pos[1],
                        pos[2]
                    ));
                    Value::Num(id.as_u64() as f64)
                } else {
                    match crate::runtime_spawn::spawn_template(
                        &mut self.world,
                        &self.name,
                        &mut self.spawns,
                        template,
                        &name,
                        pos,
                    ) {
                        Ok(id) => {
                            self.log.push(format!(
                                "[script] {}: pool_spawn 新建池「{pool}」#{} @ ({:.2},{:.2},{:.2})",
                                self.name,
                                id.as_u64(),
                                pos[0],
                                pos[1],
                                pos[2]
                            ));
                            Value::Num(id.as_u64() as f64)
                        }
                        Err(e) => {
                            self.log.push(format!("[script] {}: pool_spawn: {e}", self.name));
                            Value::Num(-1.0)
                        }
                    }
                }
            }
            "pool_release" => {
                // pool_name, entity_id
                let pool = args
                    .first()
                    .map(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "default".to_string());
                let id = self.arg_entity(args, 1);
                if let Some(e) = self.world.get_mut(id) {
                    e.active = false;
                }
                self.api.physics.set_velocity(id, [0.0, 0.0, 0.0]);
                self.api.pool_put(&pool, id);
                self.log.push(format!(
                    "[script] {}: pool_release 回收 #{} → 池「{pool}」（可用 {}）",
                    self.name,
                    id.as_u64(),
                    self.api.pool_available(&pool)
                ));
                Value::Num(1.0)
            }
            "pool_count" => {
                let pool = args
                    .first()
                    .map(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "default".to_string());
                Value::Num(self.api.pool_available(&pool) as f64)
            }

            // ── 分数读写（HUD 文本用 hud_set_text / ui_set_text） ──
            "score_get" => Value::Num(self.api.score() as f64),
            "score_set" => Value::Num(self.api.set_score(Self::arg_f(args, 0) as i64) as f64),
            "score_add" => Value::Num(self.api.add_score(Self::arg_f(args, 0) as i64) as f64),

            // ── 重开场景（帧末 stop+play；分数/对象池/运行时实体一并重置） ──
            "restart_scene" | "restart" => {
                self.api.request_restart();
                self.log.push(format!(
                    "[script] {}: 请求重开场景（当前帧结束后执行）",
                    self.name
                ));
                Value::Num(1.0)
            }

            // ── 相机固定 / 跟随 / 看向 ──
            "camera_set_pos" => {
                let id = self.arg_entity(args, 0);
                let pos = Self::arg_vec3(args, 1).unwrap_or([0.0, 0.0, 0.0]);
                if let Some(e) = self.world.get_mut(id) {
                    e.transform.pos = pos;
                }
                Value::Num(1.0)
            }
            "camera_look_at" => {
                let id = self.arg_entity(args, 0);
                let target = Self::arg_vec3(args, 1).unwrap_or([0.0, 0.0, 0.0]);
                let eye = self
                    .world
                    .get(id)
                    .map(|e| e.transform.pos)
                    .unwrap_or([0.0, 0.0, 0.0]);
                // M-B：yaw 与 pitch 一起写。此前只写 yaw，任何抬头/低头目标都被压平。
                let (yaw, pitch) = crate::runtime_spawn::yaw_pitch_from_look(eye, target);
                let pitch = crate::entity::CameraComp::clamp_pitch(pitch);
                if let Some(e) = self.world.get_mut(id) {
                    e.transform.yaw = yaw;
                    for c in e.cameras.iter_mut() {
                        c.pitch = pitch;
                    }
                }
                self.log.push(format!(
                    "[script] {}: camera_look_at #{} yaw={:.3} pitch={:.3}",
                    self.name,
                    id.as_u64(),
                    yaw,
                    pitch
                ));
                Value::Num(yaw as f64)
            }
            "camera_pitch" => {
                // 读俯仰（度，正=抬头）。无相机组件时返回 0。
                let id = self.arg_entity(args, 0);
                let deg = self
                    .world
                    .get(id)
                    .and_then(|e| e.cameras.first())
                    .map(|c| c.pitch.to_degrees())
                    .unwrap_or(0.0);
                Value::Num(deg as f64)
            }
            "camera_set_pitch" => {
                // 写俯仰（度，钳 ±89°）。FPS 的鼠标转向/后坐力都走这里。
                let id = self.arg_entity(args, 0);
                let deg = args.get(1).map(|v| v.num() as f32).unwrap_or(0.0);
                let rad = crate::entity::CameraComp::clamp_pitch(deg.to_radians());
                if let Some(e) = self.world.get_mut(id) {
                    for c in e.cameras.iter_mut() {
                        c.pitch = rad;
                    }
                }
                Value::Num(rad.to_degrees() as f64)
            }
            "mouse_look" | "camera_mouse_look" => {
                // mouse_look(cam, dx, dy, sens?)：**唯一**的鼠标增量→视角换算。
                // yaw -= dx·s、pitch -= dy·s；yaw 归一到 (-π, π]，pitch 钳 ±89°。
                // 返回新 yaw（弧度）；pitch 用 `camera_pitch` 读（度）。
                let id = self.arg_entity(args, 0);
                let dx = args.get(1).map(|v| v.num() as f32).unwrap_or(0.0);
                let dy = args.get(2).map(|v| v.num() as f32).unwrap_or(0.0);
                let sens = args.get(3).map(|v| v.num() as f32).unwrap_or(0.0025);
                match self.api.mouse_look(&mut self.world, id, dx, dy, sens) {
                    Some((yaw, pitch)) => {
                        self.log.push(format!(
                            "[script] {}: mouse_look #{} dx={dx:.2} dy={dy:.2} s={sens:.5} -> yaw={yaw:.4} pitch={:.2}°",
                            self.name,
                            id.as_u64(),
                            pitch.to_degrees()
                        ));
                        Value::Num(yaw as f64)
                    }
                    None => {
                        self.log.push(format!(
                            "[script] {}: mouse_look #{} 无相机组件（忽略）",
                            self.name,
                            id.as_u64()
                        ));
                        Value::Num(0.0)
                    }
                }
            }
            "camera_basis" => {
                // camera_basis(cam) -> (forward, right)：脚本算弹道不用自己推三角。
                let id = self.arg_entity(args, 0);
                let (yaw, pitch) = self
                    .world
                    .get(id)
                    .map(|e| {
                        (
                            e.transform.yaw,
                            e.cameras.first().map(|c| c.pitch).unwrap_or(0.0),
                        )
                    })
                    .unwrap_or((0.0, 0.0));
                let (f, r) = crate::runtime_api::RuntimeApi::camera_basis(yaw, pitch);
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(
                        f.iter().map(|v| Value::Num(*v as f64)).collect(),
                    ))),
                    Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(
                        r.iter().map(|v| Value::Num(*v as f64)).collect(),
                    ))),
                ])))
            }
            "camera_follow" => {
                // camera_follow(cam, target, ox, oy, oz, smooth?)
                let cam = self.arg_entity(args, 0);
                let target = self.arg_entity(args, 1);
                let offset = Self::arg_vec3(args, 2).unwrap_or([0.0, 0.0, 0.0]);
                let smooth = args.get(5).map(|v| v.num() as f32).unwrap_or(0.0);
                self.api.set_camera_follow(crate::runtime_api::CameraFollow {
                    cam,
                    target,
                    offset,
                    smooth,
                });
                Value::Num(1.0)
            }
            "camera_follow_stop" => {
                self.api.clear_camera_follow();
                Value::Num(1.0)
            }
            // ── 枪战最小集（M-E）：程序化后坐力 + 枪口火光，不动骨骼 ──────────
            "camera_recoil" => {
                // camera_recoil(cam, pitch_deg, yaw_deg, rate_deg_per_sec?)
                // 立刻打到相机上（同帧抬头），rate>0 时每帧自动回正。
                let cam = self.arg_entity(args, 0);
                let pitch = args.get(1).map(|v| v.num() as f32).unwrap_or(0.0);
                let yaw = args.get(2).map(|v| v.num() as f32).unwrap_or(0.0);
                let rate = args.get(3).map(|v| v.num() as f32).unwrap_or(0.0);
                let ok = self
                    .api
                    .push_recoil(self.world, cam, pitch, yaw, rate);
                Value::Num(if ok { 1.0 } else { 0.0 })
            }
            "light_flash" => {
                // light_flash(light, add_intensity, dur_sec?, index?)
                let light = self.arg_entity(args, 0);
                let add = args.get(1).map(|v| v.num() as f32).unwrap_or(0.0);
                let dur = args.get(2).map(|v| v.num() as f32).unwrap_or(0.08);
                let idx = args.get(3).map(|v| v.num() as usize).unwrap_or(0);
                let ok = self
                    .api
                    .push_light_flash(self.world, light, idx, add, dur);
                Value::Num(if ok { 1.0 } else { 0.0 })
            }

            // 2D 物理查询的真实实现位于同文件的 `sprite_call`（raycast2d / overlap_*）。
            // 这里必须显式转发：早前没有这三个臂，直接落到 `_ => Nil`，于是出现
            // "known_names 里有名字、实现也在、脚本调用却拿到 nil" 的假象 —— 这正是
            // 验收脚本被迫用 AABB 回退的根因（P0-4 名义完成、实际没通）。
            // 2026-12-15 修复：此前误写成 `EntityHost::call(self, name, args)`，
            // 而当前函数本身就是 `EntityHost::call`，造成无条件自递归、栈溢出
            // （TriggerDoor on start 调 overlap_box2d 时 978 层后 overflow）。
            "raycast2d" | "overlap_box2d" | "overlap_circle2d" => {
                match self.sprite_call(name, args) {
                    Ok(v) => v,
                    Err(e) => {
                        self.log.push(format!("[script] {}: {e}", self.name));
                        Value::Num(-1.0)
                    }
                }
            }

            _ => Value::Nil,
        }
    }
}

/// 组件级条目（Inspector 选择/启停用；对象状态与组件状态分离）。
#[derive(Clone, Debug, PartialEq)]
pub struct ComponentEntry {
    pub kind: crate::component::ComponentKind,
    pub label: String,
    /// `Some` 表示该组件类型可启停（Mesh/Script/Camera/Light/Terrain/VolumeCloud…）。
    pub enabled: Option<bool>,
    pub summary: String,
}

/// 场景运行时（对象模型 + Play 生命周期）。
pub struct SceneRuntime {
    /// 场景数据：与编辑器同一份类型，所有修改走 `EntityCommand`。
    pub model: EditorModel,
    /// 运行期日志（`[script] …` / `[scene-runtime] …`），宿主可打印或落盘。
    pub log: Vec<String>,
    /// 脚本相对路径的解析根（项目根；空 = 相对进程 CWD）。
    script_base: PathBuf,
    playing: bool,
    frame: u64,
    slots: Vec<LiveScript>,
    /// 运行期生成登记簿（P0-E）；**不参与**场景序列化，回写场景时只写实体本身。
    pub spawns: crate::runtime_spawn::SpawnLog,
    /// 进入 Play 时的世界快照（`stop()` 恢复，Unity 语义）。
    snapshot: Option<EditorModel>,
    /// 进入 Play 时的生成记录条数（`stop()` 回退运行期清单）。
    spawns_base: usize,
    /// UI 视口矩形（游戏视图；编辑器/无头都由调用方设，默认 1280×720）。
    pub ui_viewport: becf_core::math::Rect,
    /// 当前渲染 UI 的相机实体（None = 场景主相机）。
    pub ui_camera: Option<EntityId>,
    /// 指针状态（跨帧；`ui_pointer_input` 更新）。
    pub ui_pointer: crate::ui_runtime::UiPointer,
    /// 最近一帧 UI 布局。
    ui_frame: crate::ui_runtime::UiFrame,
    /// 脚本/物理宿主：通用组件 API + 物理运行时（与无头、C# 同一套）。
    pub api: crate::runtime_api::RuntimeApi,
    /// 模型 id → SKN1/ANM1 模板（从当前 `.level` 载入）。
    skin_templates: HashMap<String, SkinRuntime>,
    /// 实体 id → 独立动画播放状态。
    skin_runtimes: HashMap<EntityId, SkinRuntime>,
    /// 2D 精灵帧推进器（纹理缓存 + 逐帧动画状态，与编辑器预览共用实现）。
    sprites: crate::sprite2d::SpriteRenderer2D,
}

impl SceneRuntime {
    /// 只读世界：**编辑器 Play 每帧镜像用**（`Game::scene_world()` 直接返回它）。
    ///
    /// 运行时状态（速度/接地/粒子存活）不在 `EntityWorld` 里，所以镜像读不到运行态，
    /// 也就不会把运行时数据写脏编辑器。
    pub fn world(&self) -> &crate::entity::EntityWorld {
        &self.model.world
    }


    /// 推进一帧物理（Play / `--capture` 与无头 `physics_step` 同一实现）。
    pub fn tick_physics(&mut self, dt: f32) -> crate::physics_runtime::StepStats {
        self.api.step(&mut self.model.world, dt)
    }

    /// 从 `.level` 读取每个模型的 `skin/<id>` 与 `anim/<id>/<clip>`，
    /// 建立可按实体克隆的动画模板。
    pub fn load_level_skins(&mut self, path: &Path) -> Result<usize, String> {
        crate::level::mount(path)?;
        let level = crate::level::active()
            .ok_or_else(|| "LEVEL_NOT_MOUNTED: 挂载后仍无活动关卡".to_string())?;
        let models = level.manifest().models.clone();
        let mut loaded = 0usize;

        for model in models {
            if model.skin_segment.is_none() && model.joints.unwrap_or(0) == 0 {
                continue;
            }
            let rig = level
                .skin(&model.id)
                .ok_or_else(|| format!("LEVEL_SKIN_MISSING: skin/{}", model.id))?;
            let clips = level.clips(&model.id);
            let clip_names = clips.iter().map(|c| c.name.clone()).collect::<Vec<_>>();

            let mut runtime = SkinRuntime::new(rig);
            for clip in clips {
                runtime.add_clip(clip);
            }
            if let Ok(wanted) = std::env::var("BECF_SKIN_CLIP") {
                if !wanted.trim().is_empty() {
                    runtime.select_clip(wanted.trim());
                }
            }
            runtime.set_playing(true);
            self.skin_templates.insert(model.id.clone(), runtime);
            loaded += 1;

            eprintln!(
                "[scene-skin] level={} model={} skin=skin/{} joints={} clips=[{}]",
                path.display(),
                model.id,
                model.id,
                model.joints.unwrap_or(0),
                clip_names.join(",")
            );
        }

        if loaded == 0 {
            eprintln!("[scene-skin] level={} 没有带骨骼的模型", path.display());
        }
        Ok(loaded)
    }

    /// 若全局已挂载 `.level`，读取其 skin/anim 段；未挂载时静默跳过。
    pub fn load_active_level_skins(&mut self) -> usize {
        let Some(level) = crate::level::active() else {
            return 0;
        };
        let path = level.path().to_path_buf();
        match self.load_level_skins(&path) {
            Ok(count) => {
                self.log
                    .push(format!("[scene-skin] 已载入 {count} 个模型的 skin/anim"));
                count
            }
            Err(e) => {
                self.log.push(format!("[scene-skin] 载入失败: {e}"));
                eprintln!("[scene-skin] {e}");
                0
            }
        }
    }

    /// 每帧按实体 MeshRef 的模型 id 推进动画；未匹配 `.level` 骨骼时不影响旧路径。
    fn update_skin_runtimes(&mut self, dt: f32) {
        static UPDATE_LOGGED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        static ENTITY_LOGGED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        let targets: Vec<(EntityId, String)> = self
            .model
            .world
            .entities
            .iter()
            .filter(|e| e.active && e.visible)
            .filter_map(|e| {
                let mesh = e.mesh.as_ref()?;
                let id = crate::level::model_id_for_segment(&mesh.segment)?;
                Some((e.id, id))
            })
            .collect();

        if !UPDATE_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            let mesh_count = self
                .model
                .world
                .entities
                .iter()
                .filter(|e| e.active && e.visible && e.mesh.is_some())
                .count();
            eprintln!(
                "[scene-skin-update] entities={} active_visible_meshes={} targets={} templates={}",
                self.model.world.entities.len(),
                mesh_count,
                targets.len(),
                self.skin_templates.len()
            );
            for e in self.model.world.entities.iter().take(5) {
                eprintln!(
                    "[scene-skin-update] entity={:?} name={} active={} visible={} mesh={:?}",
                    e.id, e.name, e.active, e.visible, e.mesh.as_ref().map(|m| (&m.volume, &m.segment))
                );
            }
        }

        for (entity, model_id) in targets {
            if !self.skin_templates.contains_key(&model_id) {
                continue;
            }
            let template = self.skin_templates[&model_id].clone();
            let runtime = self
                .skin_runtimes
                .entry(entity)
                .or_insert(template);
            if let Ok(fixed_time) = std::env::var("BECF_SKIN_TIME") {
                if let Ok(t) = fixed_time.parse::<f32>() {
                    runtime.set_playing(false);
                    runtime.set_time(t.max(0.0));
                } else {
                    runtime.set_playing(true);
                    runtime.update(dt);
                }
            } else {
                runtime.set_playing(true);
                runtime.update(dt);
            }

            if !ENTITY_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "[scene-skin-update] entity={:?} model={model_id} time={:.3} joints={}",
                    entity,
                    runtime.time(),
                    runtime.pose_matrices().len()
                );
            }
        }
    }

    /// 读取实体当前蒙皮矩阵；未加载骨骼或实体无动画状态时返回 `None`。
    pub fn skin_matrices(&self, entity: EntityId) -> Option<Vec<[f32; 16]>> {
        self.skin_runtimes
            .get(&entity)
            .map(SkinRuntime::pose_matrices)
    }

    /// 用实体当前姿态变形位置与法线，供渲染/截图/测试复用。
    pub fn deform_entity_mesh(
        &self,
        entity: EntityId,
        positions: &[[f32; 3]],
        normals: &[[f32; 3]],
        skins: &[becf_assets::SkinWeight],
    ) -> Option<(Vec<[f32; 3]>, Vec<[f32; 3]>)> {
        let matrices = self.skin_matrices(entity)?;
        Some((
            deform_positions(positions, skins, &matrices),
            deform_normals(normals, skins, &matrices),
        ))
    }

    pub fn new(scene_name: impl Into<String>) -> Self {
        Self {
            model: EditorModel::new(scene_name),
            log: Vec::new(),
            script_base: PathBuf::new(),
            playing: false,
            frame: 0,
            slots: Vec::new(),
            spawns: crate::runtime_spawn::SpawnLog::default(),
            snapshot: None,
            spawns_base: 0,
            ui_viewport: becf_core::math::Rect::new(0.0, 0.0, 1280.0, 720.0),
            ui_camera: None,
            ui_pointer: crate::ui_runtime::UiPointer::default(),
            ui_frame: crate::ui_runtime::UiFrame::default(),
            api: crate::runtime_api::RuntimeApi::new(),
            skin_templates: HashMap::new(),
            skin_runtimes: HashMap::new(),
            sprites: crate::sprite2d::SpriteRenderer2D::new(),
        }
    }

    /// 推进一帧 2D 逐帧动画（Play / `--capture` 每帧调用；独立于物理步长）。
    ///
    /// 只改 `Sprite.frame` 与多文件序列下的 `Sprite.texture`，并把帧事件写成
    /// `[sprite-event] …` 日志行（与脚本日志同一条通道）。
    pub fn tick_sprites(&mut self, dt: f32) -> usize {
        let before = self.log.len();
        let mut out = Vec::new();
        self.sprites.step(&mut self.model.world, dt, &mut out);
        let n = out.len();
        self.log.extend(out);
        let _ = before;
        n
    }

    // ── UI 运行时（Canvas-first，2026-12-13） ───────────────────────────

    /// 设游戏视图矩形（px）。编辑器/无头在每帧布局前调用。
    pub fn set_ui_viewport(&mut self, vp: becf_core::math::Rect) {
        self.ui_viewport = vp;
    }

    /// 设 UI 视口相机（None = 主相机）。
    pub fn set_ui_camera(&mut self, id: Option<EntityId>) {
        self.ui_camera = id;
    }

    /// 当前 UI 布局帧（只读）。
    pub fn ui_frame(&self) -> &crate::ui_runtime::UiFrame {
        &self.ui_frame
    }

    /// 重新布局 UI（脚本 update 之前、无头抓帧之前调用）。返回本帧日志。
    pub fn refresh_ui(&mut self) -> Vec<String> {
        let cam = self
            .ui_camera
            .and_then(|id| crate::scene_meta::entity_camera_views(&self.model.world, id).into_iter().next())
            .or_else(|| crate::scene_meta::active_scene_camera(&self.model.world));
        let vp = self.ui_viewport;
        self.ui_frame = crate::ui_runtime::layout(&self.model.world, vp, cam.as_ref());
        self.ui_frame.pointer = self.ui_pointer;
        self.ui_frame.log.clone()
    }

    /// 指针输入（Play/无头）：`pressed` 表示本帧刚按下。
    pub fn ui_pointer_input(&mut self, mouse: [f32; 2], down: bool, pressed: bool) {
        let hit = crate::ui_runtime::hit_test(
            &self.ui_frame,
            becf_core::math::Vec2::new(mouse[0], mouse[1]),
        );
        crate::ui_runtime::pointer_step(hit, &mut self.ui_pointer, down, pressed);
        self.ui_frame.pointer = self.ui_pointer;
    }

    /// 绘制 UI（CPU 2D，写进帧缓冲；调用方先 refresh_ui）。
    pub fn draw_ui(&self, fb: &mut becf_core::framebuffer::Framebuffer, font: &mut becf_core::text::FontSet) {
        crate::ui_runtime::draw(&self.ui_frame, fb, font);
    }

    /// 视野内可交互按钮名（诊断）。
    pub fn ui_button_names(&self) -> Vec<String> {
        self.ui_frame
            .nodes
            .iter()
            .filter(|n| n.widget == crate::entity::UiWidget::Button)
            .map(|n| n.name.clone())
            .collect()
    }

    /// 运行期清单（EntityId/类型/组件/世界坐标/生成参数）落盘 JSON。
    pub fn dump_runtime_inventory(&self, path: impl AsRef<Path>) -> Result<(), String> {
        crate::runtime_spawn::dump_inventory(path.as_ref(), &self.model.world, &self.spawns)
    }

    /// 显式把运行期世界另存为**新** `.bscene`（含运行时对象；不覆盖初始场景，
    /// 除非调用方自己给同一路径）。
    pub fn save_runtime_scene(&mut self, path: impl AsRef<Path>) -> Result<(), String> {
        crate::scene_io::save_world_to_path_with(
            &self.model.world,
            path.as_ref(),
            crate::scene_io::SaveOptions {
                include_runtime: true,
            },
        )
    }

    pub fn set_script_base(&mut self, base: impl Into<PathBuf>) {
        self.script_base = base.into();
    }

    pub fn script_base(&self) -> &Path {
        &self.script_base
    }

    // ── 场景 IO（`.bscene` 走引擎内建） ──────────────────────────────────

    pub fn load_scene(&mut self, p: impl AsRef<Path>) -> Result<(), String> {
        self.model.load_scene_from(p)?;
        Ok(())
    }

    /// 存盘（**不含**运行时对象，也**不含**运行期新建的组件）。
    ///
    /// 运行期组件账本在 `RuntimeApi::created`；这里必须走 `api.save_scene`，
    /// 它会先剔除这些实例再落盘——否则脚本 `add_component` 出来的 Rigidbody/
    /// Collider 会写回 `.bscene`，下次打开场景就多出组件。要连运行期内容一起
    /// 存走 `save_runtime_scene`（显式）。
    pub fn save_scene(&mut self, p: impl AsRef<Path>) -> Result<(), String> {
        self.api.save_scene(&self.model.world, p.as_ref())
    }

    // ── 对象 ────────────────────────────────────────────────────────────

    /// 新建空对象（Unity GameObject：只有 Transform，没有其它组件）。
    pub fn new_game_object(
        &mut self,
        name: &str,
        parent: Option<EntityId>,
    ) -> Result<EntityId, String> {
        self.model.apply(&EntityCommand::CreateEntity {
            name: name.to_string(),
            parent,
        })?;
        self.model
            .last_created
            .ok_or_else(|| "新建对象后没有记录句柄".to_string())
    }

    pub fn destroy(&mut self, id: EntityId) -> Result<(), String> {
        self.model.apply(&EntityCommand::DeleteEntity { entity: id })
    }

    pub fn set_active(&mut self, id: EntityId, active: bool) -> Result<(), String> {
        self.model.apply(&EntityCommand::SetEntityFlags {
            entity: id,
            visible: None,
            locked: None,
            active: Some(active),
        })
    }

    /// Unity `activeInHierarchy`：自身 + 全部祖先 `active`。
    pub fn active_in_hierarchy(&self, id: EntityId) -> bool {
        self.model
            .world
            .get(id)
            .map(|e| e.active_in_hierarchy(&self.model.world))
            .unwrap_or(false)
    }

    // ── 组件 ────────────────────────────────────────────────────────────

    pub fn add_component(
        &mut self,
        id: EntityId,
        kind: ComponentKind,
    ) -> Result<usize, String> {
        self.model
            .apply(&EntityCommand::AddComponent { entity: id, kind })?;
        let n = self
            .model
            .world
            .get(id)
            .map(|e| component::count(e, kind))
            .unwrap_or(0);
        Ok(n.saturating_sub(1))
    }

    pub fn remove_component(
        &mut self,
        id: EntityId,
        kind: ComponentKind,
        index: usize,
    ) -> Result<(), String> {
        self.model.apply(&EntityCommand::RemoveComponentAt {
            entity: id,
            comp: crate::entity_ui::CompRef::of(kind, index),
        })
    }

    /// 组件启用状态；Transform 是固有组件（无启停），返回 `None`。
    pub fn component_enabled(
        &self,
        id: EntityId,
        kind: ComponentKind,
        index: usize,
    ) -> Option<bool> {
        let e = self.model.world.get(id)?;
        component::get_field(e, kind, index, "enabled")?.as_bool()
    }

    pub fn set_component_enabled(
        &mut self,
        id: EntityId,
        kind: ComponentKind,
        index: usize,
        enabled: bool,
    ) -> Result<(), String> {
        self.set_field(id, kind, index, "enabled", FieldValue::Bool(enabled))
    }

    fn set_field(
        &mut self,
        id: EntityId,
        kind: ComponentKind,
        index: usize,
        field: &str,
        value: FieldValue,
    ) -> Result<(), String> {
        self.model.apply(&EntityCommand::SetComponentProp {
            entity: id,
            kind,
            index,
            field: field.to_string(),
            value,
        })
    }

    // ── 基础组件便捷入口（全部转发命令，不另建状态） ─────────────────────

    /// MeshRenderer：挂 Mesh 组件并指定模型（`volume#segment`）。
    pub fn add_mesh_renderer(
        &mut self,
        id: EntityId,
        volume: &str,
        segment: &str,
    ) -> Result<(), String> {
        let has = self
            .model
            .world
            .get(id)
            .map(|e| e.mesh.is_some())
            .unwrap_or(false);
        if !has {
            self.add_component(id, ComponentKind::Mesh)?;
        }
        self.set_field(
            id,
            ComponentKind::Mesh,
            0,
            "volume",
            FieldValue::Text(volume.to_string()),
        )?;
        self.set_field(
            id,
            ComponentKind::Mesh,
            0,
            "segment",
            FieldValue::Text(segment.to_string()),
        )?;
        Ok(())
    }

    /// BoxCollider（全尺寸）。已有 Collider 则改第 0 个，否则先添加。
    pub fn add_box_collider(&mut self, id: EntityId, size: [f32; 3]) -> Result<(), String> {
        let idx = self.ensure_collider(id)?;
        self.set_field(id, ComponentKind::Collider, idx, "shape", FieldValue::Choice(0))?;
        self.set_field(id, ComponentKind::Collider, idx, "size", FieldValue::Vec3(size))
    }

    /// SphereCollider（半径）。
    pub fn add_sphere_collider(&mut self, id: EntityId, radius: f32) -> Result<(), String> {
        let idx = self.ensure_collider(id)?;
        self.set_field(id, ComponentKind::Collider, idx, "shape", FieldValue::Choice(1))?;
        self.set_field(id, ComponentKind::Collider, idx, "radius", FieldValue::F32(radius))
    }

    /// MeshCollider：形状取 `mesh`，`bounds` 是网格包围盒全尺寸（同 Unity
    /// MeshCollider 由网格自动求包围盒；这里显式写尺寸，渲染/物理侧可直接用）。
    pub fn add_mesh_collider(&mut self, id: EntityId, bounds: [f32; 3]) -> Result<(), String> {
        let idx = self.ensure_collider(id)?;
        self.set_field(id, ComponentKind::Collider, idx, "shape", FieldValue::Choice(3))?;
        self.set_field(id, ComponentKind::Collider, idx, "size", FieldValue::Vec3(bounds))
    }

    fn ensure_collider(&mut self, id: EntityId) -> Result<usize, String> {
        let n = self
            .model
            .world
            .get(id)
            .map(|e| e.colliders.len())
            .unwrap_or(0);
        if n == 0 {
            self.add_component(id, ComponentKind::Collider)?;
            return Ok(0);
        }
        Ok(0)
    }

    pub fn bind_script(&mut self, id: EntityId, path: &str, event: &str) -> Result<(), String> {
        let path = path.trim().replace('\\', "/");
        if path.is_empty() {
            return Err("脚本路径不能为空".into());
        }
        let event = if event.trim().is_empty() { "update" } else { event.trim() };
        self.model.apply(&EntityCommand::BindScript {
            entity: id,
            path,
            event: event.to_string(),
        })
    }

    // ── Play 生命周期 ───────────────────────────────────────────────────

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn frame(&self) -> u64 {
        self.frame
    }

    /// 当前参与 Play 的脚本实例数。
    pub fn live_script_count(&self) -> usize {
        self.slots.len()
    }

    /// 进入 Play：逐个编译 + `run_init` + 派发一次 `start`。
    pub fn play(&mut self) -> Result<PlayReport, String> {
        // P0-E：进入 Play 前快照（stop 时恢复；运行时对象不进初始场景）。
        self.snapshot = Some(self.model.clone());
        self.spawns_base = self.spawns.records.len();
        self.skin_runtimes.clear();
        self.skin_templates.clear();
        self.load_active_level_skins();
        let SceneRuntime {
            model,
            log,
            slots,
            script_base,
            playing,
            frame,
            spawns,
            api,
            snapshot: _,
            spawns_base: _,
            ..
        } = self;
        slots.clear();
        *frame = 0;
        let mut report = PlayReport::default();
        // 本轮成功执行 run_init 的脚本数（供 Play 里程碑 scripts_init_done）。
        let mut init_ok: u32 = 0;

        // 1) 收集候选（只读世界，顺序 = 实体数组顺序 + 组件下标顺序，确定性）。
        struct Pending {
            entity: EntityId,
            comp_index: usize,
            path: String,
            event: String,
            name: String,
        }
        let mut pending: Vec<Pending> = Vec::new();
        {
            let world = &model.world;
            for e in &world.entities {
                for (i, s) in e.scripts.iter().enumerate() {
                    if s.path.trim().is_empty() {
                        continue;
                    }
                    if !s.enabled {
                        report.skipped_disabled += 1;
                        crate::runlog::script_terminal(crate::runlog::ScriptTerminal {
                            entity: &e.name,
                            event: &s.event,
                            path: &s.path,
                            abs: &script_base.join(&s.path).display().to_string(),
                            enabled: false,
                            state: "skipped_disabled",
                            source: None,
                            reason: Some("组件 enabled=false"),
                        });
                        continue;
                    }
                    if !e.active_in_hierarchy(world) {
                        report.skipped_inactive += 1;
                        crate::runlog::script_terminal(crate::runlog::ScriptTerminal {
                            entity: &e.name,
                            event: &s.event,
                            path: &s.path,
                            abs: &script_base.join(&s.path).display().to_string(),
                            enabled: s.enabled,
                            state: "skipped_inactive",
                            source: None,
                            reason: Some("实体在层级中未激活"),
                        });
                        continue;
                    }
                    pending.push(Pending {
                        entity: e.id,
                        comp_index: i,
                        path: s.path.clone(),
                        event: s.event.clone(),
                        name: e.name.clone(),
                    });
                }
            }
        }
        report.scripts = pending.len();

        // 2) 逐个编译并跑 start。
        for p in pending {
            let mut full = if Path::new(&p.path).is_absolute() {
                PathBuf::from(&p.path)
            } else {
                script_base.join(&p.path)
            };
            let mut display = full.display().to_string();
            let ext = Path::new(&p.path)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();

            // 旧打包流程把 C# 场景引用改写成 scripts/x.dll。正式包已无独立 DLL，
            // 内嵌查找会把 x.dll 别名到 x.cs（见 embedded_scripts）。若尾块未命中、
            // 但同目录存在 x.cs 源码（编辑器/开发工程），则回退读源码编译；
            // 绝不直接 Assembly.Load 磁盘上的旧 scripts/*.dll。
            let mut disk_source_rel: Option<String> = None;
            if ext == "dll" {
                let cs_full = full.with_extension("cs");
                if cs_full.is_file() {
                    full = cs_full.clone();
                    display = cs_full.display().to_string();
                    disk_source_rel = Some(
                        Path::new(&p.path)
                            .with_extension("cs")
                            .to_string_lossy()
                            .replace('\\', "/"),
                    );
                }
            }
            // 磁盘分支实际使用的扩展名（dll→cs 回退后为 cs）。
            let disk_ext: &str = disk_source_rel
                .as_deref()
                .map(|_| "cs")
                .unwrap_or(ext.as_str());
            // 磁盘上是否真有可读源文件（dll→cs 回退已体现在 full 上）。
            let disk_exists = full.is_file();

            // 2026-12-13 全局打包规则：优先从 mainstream.dll 尾块 BECFPKG1 取
            // 编译产物（BECF 字节码 / LUABE / PYBE / C# 程序集）。正式包不再带
            // scripts/ 源码或独立脚本 DLL；未命中尾块时回退磁盘源码（编辑器/
            // 开发工程）。旧的 scripts/*.dll 预编译装载路径已绕过。
            let embedded = crate::embedded_scripts::lookup(&p.path);
            let was_embedded = embedded.is_some();
            let (mut body, scripts_lang): (ScriptBody, &str) = if let Some(emb) = embedded {
                match build_embedded_script_body(&emb, &display) {
                    Ok((b, lang)) => {
                        let alias = if emb.requested != emb.key {
                            format!(" requested={}", emb.requested)
                        } else {
                            String::new()
                        };
                        eprintln!(
                            "[scripts] load path={} lang={} bytes={} source=embedded{}",
                            emb.key,
                            lang,
                            emb.bytes.len(),
                            alias
                        );
                        log.push(format!(
                            "[scripts] load path={} lang={} bytes={} source=embedded{}",
                            emb.key,
                            lang,
                            emb.bytes.len(),
                            alias
                        ));
                        (b, lang)
                    }
                    Err(e) => {
                        let msg = format!("内嵌脚本装载失败 {display}：{e}");
                        eprintln!("[scripts] {msg}");
                        log.push(format!("[scene-runtime] {msg}"));
                        report.failed.push(msg);
                        continue;
                    }
                }
            } else if ext == "dll" && disk_source_rel.is_none() {
                // 旧的独立脚本 DLL 预编译路径已禁用：正式包必须用
                // `bfpack embed-scripts` 把 C# 程序集内嵌进 mainstream.dll；
                // 开发工程则应保留 scripts/x.cs 源码（上面的 dll→cs 回退）。
                let msg = format!(
                    "独立脚本 DLL 已禁用且无对应 .cs 源码（{display}）；请用 bfpack embed-scripts 内嵌到 mainstream.dll"
                );
                log.push(format!("[scene-runtime] {msg}"));
                report.failed.push(msg);
                continue;
            } else {
                crate::stall::set_stage("script_load");
                let _load_timer =
                    crate::stall::SlowTimer::new(&p.name, &p.path, "load");
                let source = match std::fs::read_to_string(&full) {
                    Ok(s) => s,
                    Err(e) => {
                        let msg = format!("脚本读取失败 {display}：{e}");
                        log.push(format!("[scene-runtime] {msg}"));
                        // 只有“磁盘没有、内嵌也没有”才是 file_missing（并由
                        // script_terminal 写唯一一条 asset_missing）；文件存在但
                        // 读取失败（权限/占用）不算缺资源，只记失败原因。
                        if disk_exists {
                            crate::runlog::script_failed(&p.name, &p.path, &msg);
                        } else {
                            crate::runlog::script_terminal(
                                crate::runlog::ScriptTerminal {
                                    entity: &p.name,
                                    event: &p.event,
                                    path: &p.path,
                                    abs: &display,
                                    enabled: true,
                                    state: "file_missing",
                                    source: None,
                                    reason: Some(&msg),
                                },
                            );
                        }
                        report.failed.push(msg);
                        continue;
                    }
                };
                // P0-H / 2026-12-13：语言判定。`.cs` 真实后端（csc + CLR 静态事件 + 反向宿主桥）；
                // `.py` 2026-12-13 接入 `becf_script::pyhost::PyScript`（真 pyflow/pyembed），
                // 与 `--play-script` 同一实现——不再返回 Stub。
                if disk_ext == "lua" {
                    match becf_script::lua_exec::LuaScript::compile_named(&source, &display) {
                        Ok(s) => (ScriptBody::Lua(s), "lua"),
                        Err(e) => {
                            let msg = format!("Lua 编译失败 {display}：{e}");
                            log.push(format!("[scene-runtime] {msg}"));
                            report.failed.push(msg);
                            continue;
                        }
                    }
                } else if disk_ext == "cs" {
                    let reg = becf_script::backend::BackendRegistry::new();
                    match reg.compile_named_for("cs", &source, &display) {
                        Ok(s) => (ScriptBody::CSharp(s), "cs"),
                        Err(e) => {
                            let msg = format!("C# 编译失败 {display}：{e}");
                            log.push(format!("[scene-runtime] {msg}"));
                            report.failed.push(msg);
                            continue;
                        }
                    }
                } else if disk_ext == "py" {
                    // 必须用 `pyhost::script::PyScript`（自建 globals，注入组件前置层
                    // `Entity`/`Physics`/`log` + C 桥），与项目里的 Python 脚本 / 编辑器
                    // `--play-script` 是同一实现；`pyhost::PyScript`（DLL 直跑 MAIN_GLOBALS）
                    // 没有这些全局名，脚本里裸 `log(...)` 会 NameError。
                    #[cfg(not(target_os = "android"))]
                    match becf_script::pyhost::script::PyScript::compile_named(&source, &display) {
                        Ok(s) => (ScriptBody::Python(Box::new(s)), "py"),
                        Err(e) => {
                            let msg = format!("Python 编译失败 {display}：{e}");
                            log.push(format!("[scene-runtime] {msg}"));
                            crate::runlog::error("script_backend_unsupported", &msg);
                            report.failed.push(msg);
                            continue;
                        }
                    }
                    #[cfg(target_os = "android")]
                    {
                        // Android 侧 pyhost 为桩；3D 坦克不依赖 Python。
                        let msg = format!("Android 构建暂不支持 Python 脚本 {display}：pyhost 未接入");
                        log.push(format!("[scene-runtime] {msg}"));
                        crate::runlog::error("script_backend_unsupported", &msg);
                        report.failed.push(msg);
                        continue;
                    }
                } else {
                    match becf_script::compile_named(&source, &display) {
                        Ok(program) => {
                            let vm = Vm::new(&program);
                            (ScriptBody::Becf { program, vm }, "becf")
                        }
                        Err(errs) => {
                            let summary = errs
                                .iter()
                                .map(|e| format!("{}:{} {}", display, e.line, e.msg))
                                .collect::<Vec<_>>()
                                .join("; ");
                            let msg = format!("脚本编译失败 {display}：{summary}");
                            log.push(format!("[scene-runtime] {msg}"));
                            report.failed.push(msg);
                            continue;
                        }
                    }
                }
            };

            if !was_embedded {
                let logged_path = disk_source_rel.as_deref().unwrap_or(p.path.as_str());
                eprintln!(
                    "[scripts] load path={} lang={} source=disk",
                    logged_path, scripts_lang
                );
                log.push(format!(
                    "[scripts] load path={} lang={} source=disk",
                    logged_path, scripts_lang
                ));
            }

            // 真实装载成功后的文件存在性终态（后置补写，避免清单阶段尾块未就绪
            // 造成的 file_missing 假信号）。磁盘优先；无盘但内嵌命中记 embedded。
            let terminal_state =
                crate::runlog::classify_script_state(disk_exists, was_embedded);
            crate::runlog::script_terminal(crate::runlog::ScriptTerminal {
                entity: &p.name,
                event: &p.event,
                path: &p.path,
                abs: &display,
                enabled: true,
                state: terminal_state,
                source: Some(if was_embedded { "embedded" } else { "disk" }),
                reason: None,
            });

            let uses_update = body.has_event("update");
            let frame_event_ok = uses_update
                || (p.event != "start" && p.event != "update" && body.has_event(&p.event));
            if !frame_event_ok {
                log.push(format!(
                    "[scene-runtime] {} 未声明 update/{}，只在 start 执行",
                    display, p.event
                ));
            } else if !uses_update {
                log.push(format!(
                    "[scene-runtime] legacy event={} path={} 按 {} 逐帧调度",
                    p.event, p.path, p.event
                ));
            }
            eprintln!(
                "[script-lang] language={scripts_lang} exec=ok entity={} path={}",
                p.name, p.path
            );
            crate::runlog::event(
                "script_lang",
                &[
                    ("entity", p.name.clone()),
                    ("path", p.path.clone()),
                    ("language", scripts_lang.to_string()),
                    ("exec", "ok".to_string()),
                ],
            );

            if let ScriptBody::Becf { program, vm } = &mut body {
                let mut ok = true;
                {
                    let mut host = EntityHost::new(
                        &mut model.world,
                        p.entity,
                        p.name.clone(),
                        log,
                        script_base,
                        &p.path,
                        spawns,
                        api,
                    );
                    crate::stall::set_stage("script_init");
                    let _init_timer =
                        crate::stall::SlowTimer::new(&p.name, &p.path, "run_init");
                    if std::env::var_os("BECF_PLAY_TRACE").is_some() {
                        eprintln!("[play-bracket] script run_init BEGIN entity={} path={}", p.name, p.path);
                    }
                    if let Err(e) = vm.run_init(program, &mut host) {
                        let msg = format!("脚本初始化失败 {display}：{e}");
                        log.push(format!("[scene-runtime] {msg}"));
                        report.failed.push(msg);
                        ok = false;
                    }
                }
                if !ok {
                    continue;
                }
                init_ok += 1;
            }
            if body.has_event("start") {
                let mut host = EntityHost::new(
                    &mut model.world,
                    p.entity,
                    p.name.clone(),
                    log,
                    script_base,
                    &p.path,
                    spawns,
                    api,
                );
                crate::stall::set_stage("script_start");
                let _start_timer =
                    crate::stall::SlowTimer::new(&p.name, &p.path, "start");
                if std::env::var_os("BECF_PLAY_TRACE").is_some() {
                    eprintln!("[play-bracket] script start BEGIN entity={} path={}", p.name, p.path);
                }
                match body.call("start", &[], &mut host) {
                    Ok(_) => {
                        report.started += 1;
                        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
                            eprintln!("[play-bracket] script start OK entity={} path={}", p.name, p.path);
                        }
                    }
                    Err(e) => {
                        let msg = format!("start 失败 {display}：{e}");
                        log.push(format!("[scene-runtime] {msg}"));
                        report.failed.push(msg);
                        continue;
                    }
                }
            }
            slots.push(LiveScript {
                entity: p.entity,
                comp_index: p.comp_index,
                path: p.path,
                event: p.event,
                uses_update,
                name: p.name,
                body,
                language: scripts_lang.to_string(),
            });
        }

        *playing = true;
        log.push(format!(
            "[scene-runtime] play scene={} entities={} scripts={} started={} \
             skipped_disabled={} skipped_inactive={} failed={}",
            model.world.scene_name,
            model.world.entities.len(),
            report.scripts,
            report.started,
            report.skipped_disabled,
            report.skipped_inactive,
            report.failed.len()
        ));
        // 稳定机器可读统计行（`[scripts] play ...`，单行 stderr）。
        // 计数来自上面逐脚本的真实 start 调用 / 跳过 / 失败收集；打包 smoke
        // 只抓这一行，不再依赖默认静默的 BECF_LEVEL_GAME_TRACE。
        PlayStats::from_report(&report).emit();
        // Play 里程碑（默认写 runlog，不依赖 BECF_PLAY_TRACE）。
        crate::stall::milestone(
            "scripts_loaded",
            &[("n", report.scripts.to_string())],
        );
        crate::stall::milestone(
            "scripts_init_done",
            &[("n", init_ok.to_string())],
        );
        crate::stall::milestone(
            "scripts_start_done",
            &[
                ("n", report.started.to_string()),
                ("failed", report.failed.len().to_string()),
            ],
        );
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!(
                "[play-bracket] scene_runtime.play DONE scripts={} started={} failed={}",
                report.scripts,
                report.started,
                report.failed.len()
            );
        }
        Ok(report)
    }

    /// 每帧：对所有仍启用的脚本派发 `update` / 旧事件。返回实际调用次数。
    ///
    /// 每帧重查 `enabled` 与 `activeInHierarchy`：Play 中禁用立即停跑（Unity 语义），
    /// 重新启用后继续，不重发 `start`（GAP-RT-06）。
    /// 推进一帧。若脚本在本帧请求了重开（`restart_scene`），帧末执行
    /// stop+play（恢复快照、重跑 `start`、分数/对象池/运行时实体全部重置）。
    pub fn update(&mut self, dt: f32) -> Result<usize, String> {
        if !self.playing {
            return Ok(0);
        }
        let (calls, restart) = self.update_frame(dt)?;
        if restart {
            self.log
                .push("[scene-runtime] 脚本请求重开：恢复快照并重新播放".to_string());
            self.stop();
            self.play()?;
        }
        Ok(calls)
    }

    /// 单帧调度，返回 `(成功调用数, 是否请求重开)`。
    fn update_frame(&mut self, dt: f32) -> Result<(usize, bool), String> {
        if !self.playing {
            return Ok((0, false));
        }
        self.update_skin_runtimes(dt);
        // 2D 逐帧动画：先推进帧号/纹理，再跑脚本，脚本本帧读到的就是新帧。
        self.tick_sprites(dt);
        let SceneRuntime {
            model,
            log,
            slots,
            script_base,
            spawns,
            api,
            ui_frame,
            ui_pointer,
            ui_viewport,
            ui_camera,
            ..
        } = self;
        // 本帧 UI 布局必须早于脚本 update：脚本查询 ui_clicked/ui_hover 读的是这一帧。
        {
            let cam = ui_camera
                .and_then(|id| crate::scene_meta::entity_camera_views(&model.world, id).into_iter().next())
                .or_else(|| crate::scene_meta::active_scene_camera(&model.world));
            *ui_frame = crate::ui_runtime::layout(&model.world, *ui_viewport, cam.as_ref());
        }
        let mut calls = 0usize;
        let mut failures: Vec<String> = Vec::new();
        let profile = std::env::var_os("BECF_SCRIPT_PROFILE").is_some();
        let mut prof: std::collections::HashMap<String, (f32, usize)> =
            std::collections::HashMap::new();
        for s in slots.iter_mut() {
            let live = match model.world.get(s.entity) {
                Some(e) => {
                    e.active_in_hierarchy(&model.world)
                        && e.scripts
                            .get(s.comp_index)
                            .map(|c| c.enabled && c.path.replace('\\', "/") == s.path)
                            .unwrap_or(false)
                }
                None => false,
            };
            if !live {
                continue;
            }
            let event = if s.uses_update {
                "update".to_string()
            } else {
                s.event.clone()
            };
            let script_path = s.path.clone();
            let mut host = EntityHost::new(
                &mut model.world,
                s.entity,
                s.name.clone(),
                log,
                script_base,
                &script_path,
                spawns,
                api,
            )
            .with_ui(Some(ui_frame), Some(ui_pointer));
            crate::stall::set_stage("script_tick");
            let _tick_timer = crate::stall::SlowTimer::new(&s.name, &s.path, "tick");
            let t_call = std::time::Instant::now();
            let call_result = s.body.call(&event, &[Value::Num(dt as f64)], &mut host);
            let call_ms = t_call.elapsed().as_secs_f32() * 1000.0;
            if profile {
                let e = prof
                    .entry(format!("{}:{}", s.language, s.path))
                    .or_insert((0.0, 0));
                e.0 += call_ms;
                e.1 += 1;
            }
            match call_result {
                Ok(_) => calls += 1,
                Err(e) => failures.push(format!(
                    "{}（{}，{}）update 失败：{e}",
                    s.name, s.path, s.language
                )),
            }
        }
        if profile && self.frame % 30 == 0 {
            let mut rows: Vec<_> = prof.into_iter().collect();
            rows.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0));
            let total: f32 = rows.iter().map(|(_, (ms, _))| *ms).sum();
            let top = rows
                .iter()
                .take(6)
                .map(|(k, (ms, n))| format!("{k}={ms:.1}ms/{n}"))
                .collect::<Vec<_>>()
                .join("; ");
            eprintln!("[script-prof] frame={} total={total:.1}ms top: {top}", self.frame);
        }
        for f in failures {
            log.push(format!("[scene-runtime] {f}"));
        }
        // 所有脚本 update 完成后再应用相机跟随，避免脚本当帧写的位置被覆盖。
        api.camera_follow_update(&mut model.world, dt);
        // M-E：后坐力回正 / 枪口火光衰减，与相机跟随同相位（脚本同帧写的位置优先）。
        api.fx_update(&mut model.world, dt);
        let restart = api.restart_requested();
        api.clear_restart_request();
        self.frame += 1;
        Ok((calls, restart))
    }

    /// 退出 Play：停止调度。场景数据保持不变（Unity 由快照恢复，属编辑器线）。
    pub fn stop(&mut self) {
        let n = self.slots.len();
        let spawned = self.spawns.records.len().saturating_sub(self.spawns_base);
        self.slots.clear();
        self.playing = false;
        // Unity 语义：物理/组件运行时也随 Stop 丢弃（速度、接地、运行期组件记录）。
        self.api = crate::runtime_api::RuntimeApi::new();
        self.spawns.truncate(self.spawns_base);
        // Unity 语义：Play 期间的修改（含脚本生成的对象）全部回滚。
        if let Some(snap) = self.snapshot.take() {
            self.model = snap;
        }
        self.log.push(format!(
            "[scene-runtime] stop frame={} scripts={n} restored=snapshot spawned_discarded={spawned}",
            self.frame
        ));
    }

    /// 停止 Play 但**保留**运行结果（诊断/烘焙用；不覆盖初始场景时需要调用方自己存盘）。
    pub fn stop_keep_changes(&mut self) {
        let n = self.slots.len();
        self.slots.clear();
        self.playing = false;
        self.snapshot = None;
        self.log
            .push(format!("[scene-runtime] stop(keep) frame={} scripts={n}", self.frame));
    }

    // ── 变换便捷入口（无头报告/测试用） ────────────────────────────────

    pub fn entity_position(&self, id: EntityId) -> Option<[f32; 3]> {
        self.model.world.get(id).map(|e| e.transform.pos)
    }

    /// scene_id → EntityId。给 UI 用：`UiComp.camera` 存的是相机 `scene_id` 字符串，
    /// Canvas 绑相机时先在这里解析，再调 `camera_view(id)`。
    pub fn entity_by_scene_id(&self, scene_id: &str) -> Option<EntityId> {
        self.model
            .world
            .entities
            .iter()
            .find(|e| e.scene_id == scene_id)
            .map(|e| e.id)
    }

    /// Canvas → 相机视图：`UiComp.camera` 为空时回退主相机（与 Unity 语义一致）。
    pub fn canvas_camera_view(&self, canvas_scene_id: Option<&str>) -> Option<crate::scene_meta::CameraView> {
        match canvas_scene_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sid) => self.entity_by_scene_id(sid).and_then(|id| self.camera_view(id)),
            None => self.game_camera(),
        }
    }

    /// 双击 Hierarchy/视口聚焦用：自身（模型 AABB ∪ 碰撞体）世界包围盒。
    pub fn node_bounds(&self, id: EntityId) -> Option<crate::scene_bounds::NodeBounds> {
        crate::scene_bounds::node_bounds(&self.model.world, id)
    }

    /// 同上，但含整棵子树（Hierarchy 双击父节点时框住所有子节点）。
    pub fn subtree_bounds(&self, id: EntityId) -> Option<crate::scene_bounds::NodeBounds> {
        crate::scene_bounds::subtree_bounds(&self.model.world, id)
    }

    // ── P0-G：Transform 层级 / 局部-世界变换 / 主相机 ────────────────────

    /// 世界变换（父链合成；与渲染/包围/相机同一口径）。
    pub fn world_transform(&self, id: EntityId) -> Option<([f32; 3], f32, [f32; 3])> {
        self.model.world.world_transform(id)
    }

    /// 局部变换（`Transform` 存的就是局部值）。
    pub fn local_transform(&self, id: EntityId) -> Option<crate::entity::Transform> {
        self.model.world.get(id).map(|e| e.transform)
    }

    /// 写局部变换（gizmo 操作子对象时用；父级变换不重复应用）。
    pub fn set_local_transform(
        &mut self,
        id: EntityId,
        pos: [f32; 3],
        yaw: f32,
        scale: [f32; 3],
    ) -> Result<(), String> {
        self.model.apply(&EntityCommand::SetTransform {
            entity: id,
            pos,
            yaw,
            scale,
        })
    }

    /// 写世界变换（内部换算成局部；父级已有的变换不会被写进子级）。
    pub fn set_world_transform(
        &mut self,
        id: EntityId,
        pos: [f32; 3],
        yaw: f32,
        scale: [f32; 3],
    ) -> Result<(), String> {
        let local = self.world_to_local(id, pos, yaw, scale)?;
        self.set_local_transform(id, local.0, local.1, local.2)
    }

    /// 世界 → 局部（父级链合成逆变换）。
    pub fn world_to_local(
        &self,
        id: EntityId,
        world_pos: [f32; 3],
        world_yaw: f32,
        world_scale: [f32; 3],
    ) -> Result<([f32; 3], f32, [f32; 3]), String> {
        let e = self
            .model
            .world
            .get(id)
            .ok_or_else(|| format!("实体 #{} 不存在", id.as_u64()))?;
        let Some(parent) = e.parent else {
            return Ok((world_pos, world_yaw, world_scale));
        };
        let (pp, py, ps) = self
            .model
            .world
            .world_transform(parent)
            .ok_or_else(|| format!("父实体 #{} 变换解析失败", parent.as_u64()))?;
        let (sy, cy) = py.sin_cos();
        let d = [
            world_pos[0] - pp[0],
            world_pos[1] - pp[1],
            world_pos[2] - pp[2],
        ];
        // 逆旋转（R(-yaw)）再除父级缩放。
        let inv = |k: usize| -> f32 {
            let s = if ps[k].abs() < 1e-6 { 1e-6 } else { ps[k] };
            if k == 1 {
                d[1] / s
            } else if k == 0 {
                (cy * d[0] - sy * d[2]) / s
            } else {
                (sy * d[0] + cy * d[2]) / s
            }
        };
        let local_pos = [inv(0), inv(1), inv(2)];
        Ok((local_pos, world_yaw - py, world_scale))
    }

    /// 重父（Unity `SetParent(parent, worldPositionStays)`）。
    ///
    /// * `keep_world=true`：保持世界位姿，换算局部值后写入；
    /// * 成环（挂到自己/自己的子孙下）直接拒绝，不产生任何修改。
    pub fn reparent(
        &mut self,
        id: EntityId,
        new_parent: Option<EntityId>,
        keep_world: bool,
    ) -> Result<(), String> {
        let world = self
            .model
            .world
            .world_transform(id)
            .ok_or_else(|| format!("实体 #{} 不存在", id.as_u64()))?;
        self.model.apply(&EntityCommand::Reparent {
            entity: id,
            new_parent,
        })?;
        if keep_world {
            self.set_world_transform(id, world.0, world.1, world.2)?;
        }
        Ok(())
    }

    /// 能否把 `id` 挂到 `parent` 下（成环/自挂/不存在都返回可读原因）。
    pub fn can_reparent(&self, id: EntityId, parent: EntityId) -> Result<(), String> {
        if self.model.world.get(id).is_none() {
            return Err(format!("实体 #{} 不存在", id.as_u64()));
        }
        if self.model.world.get(parent).is_none() {
            return Err(format!("父实体 #{} 不存在", parent.as_u64()));
        }
        if id == parent {
            return Err("不能把实体挂到自己下面".into());
        }
        if self.model.would_cycle(id, Some(parent)) {
            return Err(format!(
                "成环：实体 #{} 是 #{} 的祖先，不能反向挂接",
                parent.as_u64(),
                id.as_u64()
            ));
        }
        Ok(())
    }

    pub fn children_of(&self, id: EntityId) -> Vec<EntityId> {
        self.model
            .world
            .get(id)
            .map(|e| e.children.clone())
            .unwrap_or_default()
    }

    /// 设置主相机（全场景唯一；其它相机的 `main` 清零）。
    pub fn set_main_camera(&mut self, id: EntityId, index: usize) -> Result<(), String> {
        let n = self
            .model
            .world
            .get(id)
            .ok_or_else(|| format!("实体 #{} 不存在", id.as_u64()))?
            .cameras
            .len();
        if index >= n {
            return Err(format!(
                "实体 #{} 没有第 {} 个相机（共 {n} 个）",
                id.as_u64(),
                index
            ));
        }
        // 先清主标记（跨实体）。
        let others: Vec<(EntityId, usize)> = self
            .model
            .world
            .entities
            .iter()
            .flat_map(|e| {
                e.cameras
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.main)
                    .map(move |(i, _)| (e.id, i))
            })
            .collect();
        for (eid, i) in others {
            if eid == id && i == index {
                continue;
            }
            self.set_field(
                eid,
                crate::component::ComponentKind::Camera,
                i,
                "main",
                crate::component::FieldValue::Bool(false),
            )?;
        }
        self.set_field(
            id,
            crate::component::ComponentKind::Camera,
            index,
            "main",
            crate::component::FieldValue::Bool(true),
        )
    }

    /// 主相机（`main=true` 中 depth 最小；没有 main 时回落到第一个 enabled）。
    pub fn main_camera(&self) -> Option<crate::scene_meta::CameraView> {
        self.active_scene_camera()
    }

    /// Play 时 Game 视图绑定的相机（= 主相机；`None` 走 Missing 规则）。
    pub fn game_camera(&self) -> Option<crate::scene_meta::CameraView> {
        self.active_scene_camera()
    }

    /// 脚本宿主同款的生成入口（无头/编辑器工具直接调用）。
    pub fn spawn_empty(&mut self, name: &str, pos: [f32; 3]) -> EntityId {
        crate::runtime_spawn::spawn_empty(&mut self.model.world, "<host>", &mut self.spawns, name, pos)
    }

    pub fn spawn_camera(&mut self, name: &str, pos: [f32; 3], yaw: f32, fov_deg: f32) -> EntityId {
        crate::runtime_spawn::spawn_camera(
            &mut self.model.world,
            "<host>",
            &mut self.spawns,
            name,
            pos,
            yaw,
            fov_deg,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_terrain(
        &mut self,
        name: &str,
        pos: [f32; 3],
        size: [f32; 2],
        segments: i32,
        height_scale: f32,
        seed: u32,
    ) -> EntityId {
        crate::runtime_spawn::spawn_terrain(
            &mut self.model.world,
            "<host>",
            &mut self.spawns,
            name,
            pos,
            size,
            segments,
            height_scale,
            seed,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_volume_cloud(
        &mut self,
        name: &str,
        center: [f32; 3],
        size: [f32; 3],
        density: f32,
        color: u32,
        seed: u32,
    ) -> EntityId {
        crate::runtime_spawn::spawn_volume_cloud(
            &mut self.model.world,
            "<host>",
            &mut self.spawns,
            name,
            center,
            size,
            density,
            color,
            crate::entity::VolumeCloudComp::default().wind,
            seed,
        )
    }

    /// 任意实体的场景元数据（图标/包围/拾取/相机）。
    pub fn scene_meta(&self, id: EntityId) -> Option<crate::scene_meta::SceneMeta> {
        crate::scene_meta::entity_meta(&self.model.world, id)
    }

    /// 全场景元数据（大纲图标、包围刷新、拾取都用这一份）。
    pub fn scene_metas(&self) -> Vec<crate::scene_meta::SceneMeta> {
        crate::scene_meta::scene_metas(&self.model.world)
    }

    /// 一行元数据摘要（无头报告/日志）。
    pub fn meta_line(&self, id: EntityId) -> Option<String> {
        self.scene_meta(id).map(|m| crate::scene_meta::meta_line(&m))
    }

    /// 射线拾取（任意实体类型；近者优先）。
    pub fn pick(
        &self,
        origin: [f32; 3],
        dir: [f32; 3],
    ) -> Option<crate::scene_meta::PickHit> {
        crate::scene_meta::pick(&self.model.world, origin, dir)
    }

    /// Camera 实体的视图（Transform 驱动；含视锥 8 角）。
    pub fn camera_view(&self, id: EntityId) -> Option<crate::scene_meta::CameraView> {
        self.scene_meta(id).and_then(|m| m.camera)
    }

    /// 场景主相机（Play 绑定用；`None` 时宿主走 Missing 规则，不改编辑器相机）。
    pub fn active_scene_camera(&self) -> Option<crate::scene_meta::CameraView> {
        crate::scene_meta::active_scene_camera(&self.model.world)
    }

    /// 组件级列表（Inspector：对象/组件状态分离；`enabled=None` 表示不可启停）。
    pub fn components_of(&self, id: EntityId) -> Vec<ComponentEntry> {
        let Some(e) = self.model.world.get(id) else {
            return Vec::new();
        };
        crate::component::list_with_index(e)
            .into_iter()
            .map(|(nth, cd)| {
                // 多实例：每个条目对应自己的下标（旧实现一律读 index 0，两个 Script 显示成同一个）。
                let has_enabled = crate::component::schema(cd.kind)
                    .fields
                    .iter()
                    .any(|f| f.name == "enabled");
                let enabled = has_enabled
                    .then(|| crate::component::get_field(e, cd.kind, nth, "enabled"))
                    .flatten()
                    .and_then(|v| match v {
                        crate::component::FieldValue::Bool(b) => Some(b),
                        _ => None,
                    });
                let summary = crate::component::summary(e, cd.kind, nth);
                ComponentEntry {
                    kind: cd.kind,
                    label: crate::component::schema(cd.kind).label.to_string(),
                    enabled,
                    summary,
                }
            })
            .collect()
    }

    pub fn set_entity_position(&mut self, id: EntityId, pos: [f32; 3]) -> Result<(), String> {
        let e = self
            .model
            .world
            .get(id)
            .ok_or_else(|| format!("实体 #{} 不存在", id.as_u64()))?;
        let yaw = e.transform.yaw;
        let scale = e.transform.scale;
        self.model.apply(&EntityCommand::SetTransform {
            entity: id,
            pos,
            yaw,
            scale,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{ColliderShape, EntityKind};

    /// 2026-12-15：上一轮 `grid_*`/`input_axis*` 只在 BecfHost 里有臂、Play 真正用的
    /// `EntityHost` 缺，脚本一调就是 nil。这条用例钉住新加的 `screen_to_world`
    /// 在 **EntityHost** 上真的有臂、且走的是渲染端发布的同一份视图快照。
    #[test]
    fn entity_host_dispatches_screen_to_world() {
        use becf_core::math::{Mat4, Rect, Vec3};
        let _g = crate::projection::TEST_LOCK.lock().unwrap();

        // 2D 正交快照：相机在 (0,0,-10)，半高 10，视口=整窗 800×600。
        let vp = Rect::new(0.0, 0.0, 800.0, 600.0);
        let proj = Mat4::orthographic(10.0 * (800.0 / 600.0), 10.0, 0.05, 12000.0);
        let view = Mat4::look_at(
            Vec3::new(0.0, 0.0, -10.0),
            Vec3::new(0.0, 0.0, -9.0),
            Vec3::new(0.0, 1.0, 0.0),
        );
        let mut mvp = proj.mul(&view);
        crate::editor_render::viewport_matrix(&mut mvp, vp, 800.0, 600.0);
        crate::projection::publish(mvp, vp, 800.0, 600.0, 2, 0.05, 12000.0);

        let mut world = crate::entity::EntityWorld::new("host_proj");
        let id = world.insert("Player", "Player", EntityKind::Sprite);
        let mut log: Vec<String> = Vec::new();
        let mut spawns = crate::runtime_spawn::SpawnLog::default();
        let mut api = crate::runtime_api::RuntimeApi::new();
        let mut host = EntityHost::new(
            &mut world,
            id,
            "Player".into(),
            &mut log,
            std::path::Path::new("."),
            "t.lua",
            &mut spawns,
            &mut api,
        );
        let arr = |v: Value| -> Vec<f64> {
            match v {
                Value::Arr(a) => a.borrow().iter().map(|x| x.num()).collect(),
                other => panic!("应返回数组，实际 {other:?}"),
            }
        };
        // 视口中心 → 相机中心的世界点 (0,0)。
        let c = arr(host.call(
            "screen_to_world",
            &[Value::Num(400.0), Value::Num(300.0)],
        ));
        assert_eq!(c.len(), 3, "必须返回 [wx, wy, wz]：{c:?}");
        assert!(c[0].abs() < 0.5 && c[1].abs() < 0.5, "中心像素应回到相机中心：{c:?}");
        assert_eq!(c[2], 0.0, "2D 必须 z=0：{c:?}");

        // 视口左边缘 → x 量级 = 半宽（10 * 800/600）。
        let l = arr(host.call(
            "screen_to_world",
            &[Value::Num(0.0), Value::Num(300.0)],
        ));
        assert!(
            (l[0].abs() - 10.0 * 800.0 / 600.0).abs() < 0.5,
            "左边缘应落在 ±半宽：{l:?}"
        );

        // 反向也必须在同一个宿主上成立（成对 API）。
        let s = arr(host.call(
            "world_to_screen",
            &[Value::Num(0.0), Value::Num(0.0), Value::Num(0.0)],
        ));
        assert!((s[0] - 400.0).abs() < 0.5 && (s[1] - 300.0).abs() < 0.5, "{s:?}");
        assert_eq!(s[2], 1.0, "中心点 visible 必须为 1：{s:?}");

        crate::projection::clear();
    }

    #[test]
    fn play_stats_line_roundtrip_success() {
        let report = PlayReport {
            scripts: 3,
            started: 3,
            skipped_disabled: 0,
            skipped_inactive: 0,
            failed: vec![],
        };
        let stats = PlayStats::from_report(&report);
        let line = stats.format_line();
        assert_eq!(
            line,
            "[scripts] play started=3 skipped_disabled=0 skipped_inactive=0 failed=0"
        );
        let parsed = parse_play_stats_line(&line).expect("应解析出统计行");
        assert_eq!(parsed.started, 3);
        assert_eq!(parsed.failed, 0);
        assert_eq!(parsed.skipped_disabled, 0);
        assert_eq!(parsed.skipped_inactive, 0);
        assert!(parsed.failed_reason.is_none());
    }

    #[test]
    fn play_stats_line_carries_failure_reason() {
        let report = PlayReport {
            scripts: 2,
            started: 1,
            skipped_disabled: 0,
            skipped_inactive: 1,
            failed: vec!["脚本读取失败 scripts/x.lua：No such file".to_string()],
        };
        let stats = PlayStats::from_report(&report);
        let line = stats.format_line();
        assert!(line.contains("started=1"), "{line}");
        assert!(line.contains("skipped_inactive=1"), "{line}");
        assert!(line.contains("failed=1"), "{line}");
        assert!(line.contains("failed_reason=\""), "{line}");
        let parsed = parse_play_stats_line(&line).expect("失败行也应可解析");
        assert_eq!(parsed.started, 1);
        assert_eq!(parsed.failed, 1);
        assert_eq!(parsed.skipped_inactive, 1);
        assert!(
            parsed
                .failed_reason
                .as_deref()
                .unwrap_or("")
                .contains("No such file"),
            "原因必须保留：{:?}",
            parsed.failed_reason
        );
    }

    #[test]
    fn parse_play_stats_ignores_script_started_prefix() {
        // 不能把 `script_started=3` 里的 started=3 误当成播放统计（键边界）。
        let bogus = "[pack-json] {\"run_smoke\":{\"script_started\":3,\"script_failed\":0}}";
        assert!(parse_play_stats_line(bogus).is_none());

        // 旧格式（无 skipped 键、reason= 无引号）也能解析。
        let old = "[scripts] play started=2 failed=1 reason=boom";
        let p = parse_play_stats_line(old).expect("旧格式可解析");
        assert_eq!(p.started, 2);
        assert_eq!(p.failed, 1);
        assert_eq!(p.failed_reason.as_deref(), Some("boom"));
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("becf_scene_runtime_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&p).expect("建临时目录");
        p
    }

    fn write_script(dir: &Path, rel: &str, body: &str) -> String {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, body).expect("写脚本");
        rel.to_string()
    }

    #[test]
    fn empty_game_object_roundtrip_has_no_component_lines() {
        let dir = tmp_dir("empty");
        let scene = dir.join("empty.bscene");
        let mut rt = SceneRuntime::new("empty");
        let root = rt.new_game_object("空对象", None).unwrap();
        let child = rt.new_game_object("子空对象", Some(root)).unwrap();
        rt.set_entity_position(child, [1.0, 2.0, 3.0]).unwrap();
        rt.save_scene(&scene).unwrap();

        let text = std::fs::read_to_string(&scene).unwrap();
        assert!(text.starts_with("# becf scene v1"), "场景头:\n{text}");
        assert!(text.contains("node 0 空对象 kind Group parent -"), "{text}");
        assert!(text.contains("component 0 Transform"), "{text}");
        // 空对象除 Transform 外不应写任何组件行。
        assert!(
            !text.contains(" Mesh"),
            "空对象不该有 Mesh:\n{text}"
        );
        assert!(!text.contains("Collider"), "空对象不该有 Collider:\n{text}");
        assert!(!text.contains(" Script"), "空对象不该有 Script:\n{text}");

        let mut back = SceneRuntime::new("x");
        back.load_scene(&scene).unwrap();
        assert_eq!(back.model.world.entities.len(), 2);
        let e = back.model.world.get(child).unwrap();
        assert_eq!(e.name, "子空对象");
        assert_eq!(e.parent, Some(root));
        assert!(e.mesh.is_none() && e.colliders.is_empty() && e.scripts.is_empty());
        assert!((e.transform.pos[2] - 3.0).abs() < 1e-6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn components_add_disable_enable_remove() {
        let mut rt = SceneRuntime::new("t");
        let id = rt.new_game_object("Obj", None).unwrap();

        rt.add_mesh_renderer(id, "obj", "cube").unwrap();
        assert_eq!(rt.component_enabled(id, ComponentKind::Mesh, 0), Some(true));
        rt.set_component_enabled(id, ComponentKind::Mesh, 0, false)
            .unwrap();
        assert_eq!(rt.component_enabled(id, ComponentKind::Mesh, 0), Some(false));
        let v = component::get_field(
            rt.model.world.get(id).unwrap(),
            ComponentKind::Mesh,
            0,
            "visible",
        )
        .and_then(|v| v.as_bool());
        assert_eq!(v, Some(false));

        rt.add_box_collider(id, [2.0, 1.0, 2.0]).unwrap();
        rt.add_sphere_collider(id, 0.75).unwrap();
        rt.add_mesh_collider(id, [3.0, 3.0, 3.0]).unwrap();
        {
            let e = rt.model.world.get(id).unwrap();
            assert_eq!(e.colliders.len(), 1, "Collider 每实体唯一，后者复用第 0 个");
            let c = e.colliders[0];
            assert_eq!(c.shape, ColliderShape::Mesh);
            assert_eq!(c.size, [3.0, 3.0, 3.0]);
        }
        rt.add_sphere_collider(id, 1.25).unwrap();
        {
            let c = rt.model.world.get(id).unwrap().colliders[0];
            assert_eq!(c.shape, ColliderShape::Sphere);
            assert!((c.radius - 1.25).abs() < 1e-6);
        }

        let si = rt.add_component(id, ComponentKind::Script).unwrap();
        assert_eq!(si, 0);
        assert_eq!(
            rt.component_enabled(id, ComponentKind::Script, 0),
            Some(true)
        );
        rt.set_component_enabled(id, ComponentKind::Script, 0, false)
            .unwrap();
        assert_eq!(
            rt.component_enabled(id, ComponentKind::Script, 0),
            Some(false)
        );

        assert!(rt.component_enabled(id, ComponentKind::Transform, 0).is_none());
        assert!(rt
            .set_component_enabled(id, ComponentKind::Transform, 0, false)
            .is_err());

        rt.remove_component(id, ComponentKind::Collider, 0).unwrap();
        assert!(rt.model.world.get(id).unwrap().colliders.is_empty());
        rt.remove_component(id, ComponentKind::Mesh, 0).unwrap();
        assert!(rt.model.world.get(id).unwrap().mesh.is_none());
        rt.remove_component(id, ComponentKind::Script, 0).unwrap();
        assert!(rt.model.world.get(id).unwrap().scripts.is_empty());
    }

    #[test]
    fn collider_shapes_roundtrip_through_bscene() {
        let dir = tmp_dir("col");
        let scene = dir.join("col.bscene");
        let mut rt = SceneRuntime::new("col");
        let a = rt.new_game_object("Box", None).unwrap();
        let b = rt.new_game_object("Sphere", None).unwrap();
        let c = rt.new_game_object("Mesh", None).unwrap();
        rt.add_box_collider(a, [4.0, 0.5, 4.0]).unwrap();
        rt.add_sphere_collider(b, 0.8).unwrap();
        rt.add_mesh_collider(c, [1.5, 2.5, 1.5]).unwrap();
        rt.save_scene(&scene).unwrap();
        let text = std::fs::read_to_string(&scene).unwrap();
        // box 是默认形状（不写盘），sphere/mesh 才写 shape 字段。
        assert!(text.contains("size 4,0.5,4"), "{text}");
        assert!(text.contains("shape sphere"), "{text}");
        assert!(text.contains("shape mesh"), "{text}");

        let mut back = SceneRuntime::new("col");
        back.load_scene(&scene).unwrap();
        let shape_of = |id: EntityId| back.model.world.get(id).unwrap().colliders[0].shape;
        assert_eq!(shape_of(a), ColliderShape::Box);
        assert_eq!(shape_of(b), ColliderShape::Sphere);
        assert_eq!(shape_of(c), ColliderShape::Mesh);
        assert_eq!(back.model.world.get(b).unwrap().colliders[0].radius, 0.8);
        assert_eq!(
            back.model.world.get(c).unwrap().colliders[0].size,
            [1.5, 2.5, 1.5]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn script_start_and_update_lifecycle_on_empty_object() {
        let dir = tmp_dir("life");
        let mut rt = SceneRuntime::new("life");
        rt.set_script_base(&dir);
        let path = write_script(
            &dir,
            "scripts/mover.becf",
            "var ticks = 0;\n\
             on start() { log(\"start\"); set_pos(0, 0, 0); }\n\
             on update(dt) { ticks = ticks + 1; set_pos(ticks * 1.0, 0, 0); log(\"tick\"); }\n",
        );
        let id = rt.new_game_object("Mover", None).unwrap();
        rt.bind_script(id, &path, "update").unwrap();
        assert!(rt.model.world.get(id).unwrap().mesh.is_none());

        let report = rt.play().unwrap();
        assert_eq!(report.scripts, 1);
        assert_eq!(report.started, 1, "start 必须调用一次: {report:?}");
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(rt.is_playing());
        assert_eq!(rt.entity_position(id), Some([0.0, 0.0, 0.0]));

        for _ in 0..3 {
            assert_eq!(rt.update(1.0 / 60.0).unwrap(), 1);
        }
        assert_eq!(rt.frame(), 3);
        assert_eq!(rt.entity_position(id), Some([3.0, 0.0, 0.0]));
        let start_logs = rt.log.iter().filter(|l| l.contains(": start")).count();
        assert_eq!(start_logs, 1, "start 只能有一次: {:?}", rt.log);

        rt.stop();
        assert!(!rt.is_playing());
        assert_eq!(rt.update(1.0 / 60.0).unwrap(), 0, "stop 后不再调度");
        // P0-E：stop 按进入 Play 时的快照恢复（Unity 语义），Play 内的位移被回滚。
        assert_eq!(rt.entity_position(id), Some([0.0, 0.0, 0.0]), "stop 应恢复快照");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_script_and_inactive_parent_are_skipped() {
        let dir = tmp_dir("skip");
        let mut rt = SceneRuntime::new("skip");
        rt.set_script_base(&dir);
        let path = write_script(
            &dir,
            "scripts/once.becf",
            "on start() { log(\"start\"); }\non update(dt) { log(\"up\"); }\n",
        );

        let off = rt.new_game_object("Off", None).unwrap();
        rt.bind_script(off, &path, "update").unwrap();
        rt.set_component_enabled(off, ComponentKind::Script, 0, false)
            .unwrap();

        let parent = rt.new_game_object("Parent", None).unwrap();
        let child = rt.new_game_object("Child", Some(parent)).unwrap();
        rt.bind_script(child, &path, "update").unwrap();
        rt.set_active(parent, false).unwrap();
        assert!(!rt.active_in_hierarchy(child));

        let on = rt.new_game_object("On", None).unwrap();
        rt.bind_script(on, &path, "update").unwrap();

        let report = rt.play().unwrap();
        assert_eq!(report.scripts, 1, "只有 On 参与: {report:?}");
        assert_eq!(report.skipped_disabled, 1);
        assert_eq!(report.skipped_inactive, 1);
        assert_eq!(report.started, 1);
        assert_eq!(rt.update(0.016).unwrap(), 1);
        assert_eq!(rt.live_script_count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_tick_event_drives_frames() {
        let dir = tmp_dir("legacy");
        let mut rt = SceneRuntime::new("legacy");
        rt.set_script_base(&dir);
        let path = write_script(
            &dir,
            "scripts/legacy.becf",
            "var n = 0;\non tick(dt) { n = n + 1; set_pos(0, n, 0); }\n",
        );
        let id = rt.new_game_object("L", None).unwrap();
        rt.bind_script(id, &path, "tick").unwrap();
        let report = rt.play().unwrap();
        assert_eq!(report.scripts, 1);
        assert_eq!(report.started, 0, "没有 start 事件");
        assert_eq!(rt.update(0.1).unwrap(), 1);
        assert_eq!(rt.update(0.1).unwrap(), 1);
        assert_eq!(rt.entity_position(id), Some([0.0, 2.0, 0.0]));
        assert!(rt.log.iter().any(|l| l.contains("legacy event=tick")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn script_component_enabled_roundtrip_in_bscene() {
        let dir = tmp_dir("srt");
        let scene = dir.join("s.bscene");
        write_script(&dir, "scripts/x.becf", "on update(dt) {}\n");
        let mut rt = SceneRuntime::new("s");
        rt.set_script_base(&dir);
        let id = rt.new_game_object("S", None).unwrap();
        rt.bind_script(id, "scripts/x.becf", "update").unwrap();
        rt.set_component_enabled(id, ComponentKind::Script, 0, false)
            .unwrap();
        rt.save_scene(&scene).unwrap();
        let text = std::fs::read_to_string(&scene).unwrap();
        assert!(text.contains("Script"), "{text}");
        assert!(text.contains("enabled false"), "禁用状态必须写盘:\n{text}");

        let mut back = SceneRuntime::new("s");
        back.set_script_base(&dir);
        back.load_scene(&scene).unwrap();
        let e = back.model.world.get(id).unwrap();
        assert_eq!(e.scripts.len(), 1);
        assert_eq!(e.scripts[0].path, "scripts/x.becf");
        assert!(!e.scripts[0].enabled, "enabled=false 必须读回");
        let report = back.play().unwrap();
        assert_eq!(report.scripts, 0);
        assert_eq!(report.skipped_disabled, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compile_error_is_reported_not_panicking() {
        let dir = tmp_dir("bad");
        let mut rt = SceneRuntime::new("bad");
        rt.set_script_base(&dir);
        let path = write_script(&dir, "scripts/bad.becf", "on update(dt) { if ( }\n");
        let id = rt.new_game_object("Bad", None).unwrap();
        rt.bind_script(id, &path, "update").unwrap();
        let report = rt.play().unwrap();
        assert_eq!(report.scripts, 1);
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert_eq!(rt.update(0.016).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entity_kind_group_is_the_empty_object_kind() {
        let mut rt = SceneRuntime::new("k");
        let id = rt.new_game_object("E", None).unwrap();
        assert_eq!(rt.model.world.get(id).unwrap().kind, EntityKind::Group);
    }

    /// 四语言共用契约：脚本 `add_component` 必须走 `RuntimeApi`（记 `created`），
    /// Unity 别名落形状，运行期组件默认不写回 `.bscene`，`stop()` 回滚。
    #[test]
    fn script_add_component_uses_runtime_api_and_stays_off_disk() {
        let dir = tmp_dir("scriptcomp");
        let scene = dir.join("s.bscene");
        let runtime_scene = dir.join("s.runtime.bscene");
        let mut rt = SceneRuntime::new("scriptcomp");
        rt.set_script_base(&dir);
        let path = write_script(
            &dir,
            "scripts/body.becf",
            "on start() {\n\
             \x20 var e = entity_id();\n\
             \x20 add_component(e, \"BoxCollider\");\n\
             \x20 add_component(e, \"Rigidbody\");\n\
             \x20 set_component(e, \"Rigidbody\", 0, \"useGravity\", false);\n\
             \x20 log(\"reflect\");\n\
             }\n\
             on update(dt) {}\n",
        );
        let id = rt.new_game_object("B", None).unwrap();
        rt.bind_script(id, &path, "update").unwrap();

        let report = rt.play().unwrap();
        assert_eq!(report.started, 1, "{report:?}");
        assert!(report.failed.is_empty(), "{:?} / {:?}", report.failed, rt.log);
        {
            let e = rt.model.world.get(id).unwrap();
            assert_eq!(e.colliders.len(), 1, "BoxCollider 要落到 Collider: {:?}", rt.log);
            assert_eq!(e.colliders[0].shape, ColliderShape::Box);
            assert_eq!(e.rigidbodies.len(), 1, "{:?}", rt.log);
            assert!(
                !e.rigidbodies[0].gravity,
                "useGravity=false 必须写到 gravity 字段: {:?}",
                rt.log
            );
        }
        assert!(rt.api.is_runtime_created(id, ComponentKind::Collider, 0));
        assert!(rt.api.is_runtime_created(id, ComponentKind::Rigidbody, 0));

        // 默认存盘：运行期新建的组件不落盘（否则下次打开场景多出组件）。
        rt.save_scene(&scene).unwrap();
        let text = std::fs::read_to_string(&scene).unwrap();
        assert!(!text.contains("Collider"), "运行期 Collider 不该写回 .bscene:\n{text}");
        assert!(!text.contains("Rigidbody"), "运行期 Rigidbody 不该写回 .bscene:\n{text}");

        // 显式 save_runtime 才写运行期内容。
        rt.save_runtime_scene(&runtime_scene).unwrap();
        let text = std::fs::read_to_string(&runtime_scene).unwrap();
        assert!(text.contains("Collider"), "save_runtime 应保留运行期 Collider:\n{text}");
        assert!(text.contains("Rigidbody"), "save_runtime 应保留运行期 Rigidbody:\n{text}");

        // Stop：按快照回滚，运行期组件消失、账本清空。
        rt.stop();
        let e = rt.model.world.get(id).unwrap();
        assert!(e.colliders.is_empty(), "stop 应回滚运行期 Collider");
        assert!(e.rigidbodies.is_empty(), "stop 应回滚运行期 Rigidbody");
        assert!(!rt.api.is_runtime_created(id, ComponentKind::Collider, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `physics_step` / `jump` / `is_grounded` 三个宿主名与无头同一套物理：
    /// 运行期刚体落到地面后 `is_grounded` 为真，`jump(6.0)` 把它弹起来。
    #[test]
    fn script_physics_step_jump_and_grounded_share_headless_physics() {
        let dir = tmp_dir("scriptphys");
        let mut rt = SceneRuntime::new("scriptphys");
        rt.set_script_base(&dir);
        let path = write_script(
            &dir,
            "scripts/player.becf",
            "var me = 0;\n\
             on start() {\n\
             \x20 me = entity_id();\n\
             \x20 add_component(me, \"Rigidbody\");\n\
             \x20 add_component(me, \"BoxCollider\");\n\
             \x20 set_component(me, \"Rigidbody\", 0, \"useGravity\", true);\n\
             }\n\
             on update(dt) {\n\
             \x20 physics_step(dt);\n\
             \x20 if (is_grounded(me)) { jump(me, 6.0); }\n\
             }\n",
        );

        let ground = rt.new_game_object("Ground", None).unwrap();
        rt.add_box_collider(ground, [10.0, 1.0, 10.0]).unwrap();
        rt.set_entity_position(ground, [0.0, -0.5, 0.0]).unwrap();
        let body = rt.new_game_object("Body", None).unwrap();
        rt.set_entity_position(body, [0.0, 3.0, 0.0]).unwrap();
        rt.bind_script(body, &path, "update").unwrap();

        let report = rt.play().unwrap();
        assert_eq!(report.started, 1, "{report:?}");
        assert!(report.failed.is_empty(), "{:?} / {:?}", report.failed, rt.log);

        let mut landed_y = None;
        let mut max_y = f32::MIN;
        for _ in 0..200 {
            rt.update(0.02).unwrap();
            let y = rt.entity_position(body).unwrap()[1];
            max_y = max_y.max(y);
            if landed_y.is_none() && y < 0.6 {
                landed_y = Some(y);
            }
        }
        let landed_y = landed_y.expect("200 帧内应落地");
        assert!(
            (landed_y - 0.5).abs() < 0.1,
            "应落到地面 y≈0.5，实际 {landed_y}"
        );
        assert!(
            max_y > 1.0,
            "落地后 jump(6.0) 应把刚体弹起来，max_y={max_y}"
        );
        assert!(rt.api.is_grounded(body) || max_y > 1.0);
        assert!(
            rt.log.iter().any(|l| l.contains("add_component")
                || l.contains("physics")
                || l.contains("try_jump")),
            "组件/物理调用应有日志: {:?}",
            rt.log
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 内嵌脚本（BECFPKG1 尾块）无源码目录执行证据 ──────────────────────
    //
    // 流程：先把脚本源码编译成产物并打进内存 BECFPKG1（模拟 bfpack embed），
    // 然后**删除整个 scripts/ 目录**（模拟正式包无源码），再让 SceneRuntime
    // 从 embedded_scripts 取产物执行。断言 start 被调用、无失败、日志含标记。

    /// 编译单个脚本 → 注入线程局部包 → 删源码 → Play，返回 (报告, 日志)。
    ///
    /// `source_rel` 是打包清单键（源码相对路径）；`bind_rel` 是场景组件里的
    /// 引用路径（旧打包可能是 `scripts/x.dll`）。二者不同时用于验证别名。
    fn run_embedded_with_bind(
        tag: &str,
        source_rel: &str,
        bind_rel: &str,
        source: &str,
        marker: Option<&str>,
    ) -> (PlayReport, Vec<String>) {
        use becf_script::scriptpkg::{build_package, compile_source_file, parse_package};

        let dir = tmp_dir(tag);
        write_script(&dir, source_rel, source);

        // 打包期：编译为 BECF 字节码 / LUABE / PYBE / C# 程序集。
        let entry = compile_source_file(&dir, source_rel).expect("打包期编译脚本");
        let pkg_bytes = build_package(&[entry]).expect("构建 BECFPKG1");
        let pkg = parse_package(&pkg_bytes).expect("解析 BECFPKG1");

        // 关键：删除源码目录，正式包形态。
        std::fs::remove_dir_all(dir.join("scripts")).ok();
        assert!(
            !dir.join(source_rel).exists(),
            "源码必须已删除：{}",
            dir.join(source_rel).display()
        );

        crate::embedded_scripts::set_override(Some(pkg));

        let mut rt = SceneRuntime::new(tag);
        rt.set_script_base(&dir);
        let id = rt.new_game_object("Embedded", None).unwrap();
        // 用项目相对路径绑定（与正式场景一致），不能用绝对路径（键规范化会拒绝盘符）。
        rt.bind_script(id, bind_rel, "update").unwrap();

        let report = rt.play().expect("play 不应 Err");
        let logs = rt.log.clone();

        crate::embedded_scripts::set_override(None);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(report.scripts, 1, "{tag}: {report:?}");
        assert_eq!(report.started, 1, "{tag}: start 应执行一次: {report:?}");
        assert!(
            report.failed.is_empty(),
            "{tag}: 内嵌脚本执行失败: {:?}",
            report.failed
        );
        assert!(
            logs.iter()
                .any(|l| l.contains("source=embedded") && l.contains(source_rel)),
            "{tag}: 日志缺少内嵌加载行（键 {source_rel}）；实际日志: {logs:?}"
        );
        if let Some(marker) = marker {
            assert!(
                logs.iter().any(|l| l.contains(marker)),
                "{tag}: 日志缺少执行标记 {marker}；实际日志: {logs:?}"
            );
        }
        (report, logs)
    }

    fn run_embedded_without_source(
        tag: &str,
        rel: &str,
        source: &str,
        marker: &str,
    ) -> (PlayReport, Vec<String>) {
        run_embedded_with_bind(tag, rel, rel, source, Some(marker))
    }

    #[test]
    fn embedded_becf_runs_without_source_dir() {
        run_embedded_without_source(
            "emb_becf",
            "scripts/hello.becf",
            "on start() { log(\"EMBED_BECF\"); }\n",
            "EMBED_BECF",
        );
    }

    #[test]
    fn embedded_lua_runs_without_source_dir() {
        run_embedded_without_source(
            "emb_lua",
            "scripts/hello.lua",
            "function on_start() log(\"EMBED_LUA\") end\n",
            "EMBED_LUA",
        );
    }

    /// 旧打包把场景引用改写成 scripts/x.dll；尾块按 scripts/x.cs 索引。
    /// 删源码目录后，运行期必须经 dll→cs 别名从尾块内存加载 C# 程序集并执行 start。
    #[test]
    fn embedded_csharp_dll_reference_aliases_to_cs() {
        if !becf_script::csharp::csc_available() {
            eprintln!("[skip] 无 csc，跳过 embedded_csharp_dll_reference_aliases_to_cs");
            return;
        }
        let (_, logs) = run_embedded_with_bind(
            "emb_cs_alias",
            "scripts/hello.cs",
            "scripts/hello.dll",
            "public static class Hello { public static void on_start(string a) { } }\n",
            None,
        );
        assert!(
            logs.iter().any(|l| l.contains("requested=scripts/hello.dll")),
            "应记录 dll→cs 别名请求；实际: {logs:?}"
        );
    }

    /// 测试期是否能找到 pyflow.dll（正式包固定随包；CI 未 stage 时跳过）。
    fn pyflow_available_for_test() -> bool {
        if let Ok(p) = std::env::var("BECF_PYFLOW_DLL") {
            if !p.trim().is_empty() && Path::new(p.trim()).is_file() {
                return true;
            }
        }
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_path_buf));
        let mut candidates = vec![PathBuf::from("pyflow.dll")];
        if let Some(d) = exe_dir {
            candidates.push(d.join("pyflow.dll"));
        }
        candidates.iter().any(|p| p.is_file())
    }

    #[test]
    fn embedded_python_runs_without_source_dir() {
        // pyflow.dll 未 stage 时跳过（CI 无 Python 运行库）；本机正式包固定带 pyflow。
        if !pyflow_available_for_test() {
            eprintln!("[skip] pyflow.dll 不可用，跳过 embedded_python 真机执行");
            return;
        }
        run_embedded_without_source(
            "emb_py",
            "scripts/hello.py",
            "def on_start():\n    log(\"EMBED_PY\")\n",
            "EMBED_PY",
        );
    }

    // ── 管道小鸟宿主 API：全部走真实 BECF 解析 + VM 执行 ──────────────────

    fn named_id(rt: &SceneRuntime, name: &str) -> Option<EntityId> {
        rt.model
            .world
            .entities
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.id)
    }

    fn bind_update_becf(
        rt: &mut SceneRuntime,
        dir: &Path,
        entity: EntityId,
        rel: &str,
        src: &str,
    ) {
        let path = write_script(dir, rel, src);
        rt.bind_script(entity, &path, "update").unwrap();
    }

    fn logs_contain(rt: &SceneRuntime, needle: &str) -> bool {
        rt.log.iter().any(|l| l.contains(needle))
    }

    #[test]
    fn becf_gravity_mouse_flap_integrate_logs_coordinates() {
        let dir = tmp_dir("flap");
        let mut rt = SceneRuntime::new("flap");
        rt.set_script_base(&dir);
        let bird = rt.new_game_object("Bird", None).unwrap();
        rt.set_entity_position(bird, [0.0, 10.0, 0.0]).unwrap();
        bind_update_becf(
            &mut rt,
            &dir,
            bird,
            "scripts/flap.becf",
            r#"
var me = 0;
on start() {
  me = entity_id();
  set_gravity(0.0, -9.81, 0.0);
  set_velocity(me, 0.0, 0.0, 0.0);
  var p0 = self_pos();
  log("GRAV start y=" + p0[1]);
}
on update(dt) {
  if (mouse_pressed(0) or key_pressed("space")) {
    set_velocity(me, 0.0, 6.0, 0.0);
    log("FLAP");
  }
  apply_gravity(me, dt);
  integrate(me, dt);
  var p = self_pos();
  var v = velocity(me);
  log("GRAV frame y=" + p[1] + " vy=" + v[1]);
}
"#,
        );

        // 第一帧注入左键按下。
        let mut input = crate::input::Input::new();
        input.begin_frame();
        input.mouse_pressed[0] = true;
        input.mouse_down[0] = true;
        crate::script_input::set(&input);

        let report = rt.play().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(logs_contain(&rt, "GRAV start y=10"));

        rt.update(1.0 / 60.0).unwrap();
        let y1 = rt.entity_position(bird).unwrap()[1];
        assert!(y1 > 10.05, "扇翅后应上升，y1={y1}");
        assert!(logs_contain(&rt, "FLAP"), "应记录扇翅日志: {:?}", rt.log);

        // 松开鼠标，跑 3 秒自由落体（无碰撞体，不被地面清零）。
        crate::script_input::clear();
        for _ in 0..180 {
            rt.update(1.0 / 60.0).unwrap();
        }
        let y_end = rt.entity_position(bird).unwrap()[1];
        assert!(y_end < 9.0, "重力应使鸟下落，y_end={y_end}");
        assert!(logs_contain(&rt, "GRAV frame y="));
        crate::script_input::clear();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn camera_look_at_writes_pitch_and_camera_set_pitch_clamps() {
        let dir = tmp_dir("campitch");
        let mut rt = SceneRuntime::new("campitch");
        rt.set_script_base(&dir);
        let host = rt.new_game_object("Host", None).unwrap();
        let path = write_script(
            &dir,
            "scripts/campitch.becf",
            r#"
on start() {
  var c = spawn_camera("Cam", 0.0, 0.0, 0.0, 0.0, 60.0);
  camera_look_at(c, 0.0, 1.0, 1.0);
  log("PITCH1=" + camera_pitch(c));
  camera_set_pitch(c, 120.0);
  log("PITCH2=" + camera_pitch(c));
}
"#,
        );
        rt.bind_script(host, &path, "start").unwrap();
        let report = rt.play().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        // (0,0,0) 看向 (0,1,1)：水平分量 1、垂直 1 → pitch = 45°。
        // (0,0,0) 看向 (0,1,1)：水平分量 1、垂直 +1（朝上）→ pitch = -45°。
        // 口径：pitch 正 = 低头（与编辑器自由相机 / `CameraView::from_entity` 的
        // `-sin(pitch)` 一致），所以"抬头"是负角。此前这里断言 +45 是旧约定。
        assert!(
            logs_contain(&rt, "PITCH1=-45"),
            "camera_look_at 必须写入 pitch（正=低头）：{:?}",
            rt.log
        );
        // 120° 超限 → 钳到 89°。
        assert!(
            logs_contain(&rt, "PITCH2=89"),
            "camera_set_pitch 必须钳 ±89°：{:?}",
            rt.log
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn camera_recoil_kicks_then_recovers_and_light_flash_decays() {
        let dir = tmp_dir("mefx");
        let mut rt = SceneRuntime::new("mefx");
        rt.set_script_base(&dir);
        let host = rt.new_game_object("Host", None).unwrap();
        let path = write_script(
            &dir,
            "scripts/mefx.becf",
            r#"
on start() {
  var c = spawn_camera("Cam", 0.0, 0.0, 0.0, 0.0, 60.0);
  camera_recoil(c, 5.0, 0.0, 90.0);
  log("KICK=" + camera_pitch(c));
}
"#,
        );
        rt.bind_script(host, &path, "start").unwrap();
        let report = rt.play().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        // 同帧生效：脚本里紧跟 camera_recoil 读，必须已经是 5°。
        assert!(
            logs_contain(&rt, "KICK=5"),
            "camera_recoil 必须同帧打到相机上：{:?}",
            rt.log
        );
        let cam = rt
            .model
            .world
            .entities
            .iter()
            .find(|e| e.name == "Cam")
            .map(|e| e.id)
            .expect("spawn_camera 的实体应存在");
        assert_eq!(rt.api.recoil_count(), 1, "应记录一条待回正脉冲");
        // 90°/s 跑 0.1s = 9° > 剩余 5°，一次就回正并清空。
        rt.api.fx_update(&mut rt.model.world, 0.1);
        let pitch = rt.model.world.get(cam).unwrap().cameras[0].pitch.to_degrees();
        assert!(pitch.abs() < 0.01, "后坐力必须回正到 0°，实际 {pitch}");
        assert_eq!(rt.api.recoil_count(), 0, "回正后脉冲应被移除");

        // 枪口火光：强度 1.0 → +2.0 → 在 0.1s 内线性衰减回 1.0。
        let lamp = rt.new_game_object("Muzzle", None).unwrap();
        {
            let e = rt.model.world.get_mut(lamp).unwrap();
            let mut light = crate::entity::LightComp::default();
            light.intensity = 1.0;
            e.lights.push(light);
        }
        assert!(rt.api.push_light_flash(&mut rt.model.world, lamp, 0, 2.0, 0.1));
        let near = rt.model.world.get(lamp).unwrap().lights[0].intensity;
        assert!((near - 3.0).abs() < 1e-4, "闪光应立刻抬到 3.0，实际 {near}");
        rt.api.fx_update(&mut rt.model.world, 0.05);
        let mid = rt.model.world.get(lamp).unwrap().lights[0].intensity;
        assert!((mid - 2.0).abs() < 1e-3, "半程应约 2.0，实际 {mid}");
        rt.api.fx_update(&mut rt.model.world, 0.06);
        let after = rt.model.world.get(lamp).unwrap().lights[0].intensity;
        assert!((after - 1.0).abs() < 1e-4, "衰减结束必须写回原强度，实际 {after}");
        assert_eq!(rt.api.flash_count(), 0, "衰减结束闪光应被移除");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn becf_aabb_box_and_pipe_gap_collision() {        let dir = tmp_dir("collision");
        let mut rt = SceneRuntime::new("collision");
        rt.set_script_base(&dir);
        let bird = rt.new_game_object("Bird", None).unwrap();
        rt.set_entity_position(bird, [0.0, 0.0, 0.0]).unwrap();
        rt.add_box_collider(bird, [1.0, 1.0, 1.0]).unwrap();
        let near = rt.new_game_object("Near", None).unwrap();
        rt.set_entity_position(near, [0.4, 0.0, 0.0]).unwrap();
        rt.add_box_collider(near, [1.0, 1.0, 1.0]).unwrap();
        let far = rt.new_game_object("Far", None).unwrap();
        rt.set_entity_position(far, [5.0, 0.0, 0.0]).unwrap();
        rt.add_box_collider(far, [1.0, 1.0, 1.0]).unwrap();

        bind_update_becf(
            &mut rt,
            &dir,
            bird,
            "scripts/collide.becf",
            r#"
on start() {
  var me = entity_id();
  var n = find_entity("Near");
  var f = find_entity("Far");
  var ov = aabb_overlap(me, n);
  var sep = aabb_overlap(me, f);
  if (ov) { log("AABB near=1"); }
  if (ov == 0) { log("AABB near=0"); }
  if (sep) { log("AABB far=1"); }
  if (sep == 0) { log("AABB far=0"); }

  var bh = box_overlap(0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.4, 0.0, 0.0, 1.0, 1.0, 1.0);
  var bm = box_overlap(0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 5.0, 0.0, 0.0, 1.0, 1.0, 1.0);
  if (bh) { log("BOX hit=1"); }
  if (bh == 0) { log("BOX hit=0"); }
  if (bm) { log("BOX miss=1"); }
  if (bm == 0) { log("BOX miss=0"); }
}
on update(dt) {
  var me = entity_id();
  var g = pipe_gap_hit(me, 0.0, 0.0, 1.0, 1.0, 0.0, 2.0);
  var p = self_pos();
  if (g) { log("GAP y=" + p[1] + " hit=1"); }
  if (g == 0) { log("GAP y=" + p[1] + " hit=0"); }
}
"#,
        );

        let report = rt.play().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(logs_contain(&rt, "AABB near=1"), "{:?}", rt.log);
        assert!(logs_contain(&rt, "AABB far=0"), "{:?}", rt.log);
        assert!(logs_contain(&rt, "BOX hit=1"), "{:?}", rt.log);
        assert!(logs_contain(&rt, "BOX miss=0"), "{:?}", rt.log);

        // 鸟在缺口内（y=0，缺口高 2）→ 不撞。
        rt.update(1.0 / 60.0).unwrap();
        assert!(logs_contain(&rt, "GAP y=0 hit=0"), "{:?}", rt.log);

        // 上移到 y=1.5（AABB 顶到 2.0，超出缺口上沿 1.0）→ 撞上管。
        rt.set_entity_position(bird, [0.0, 1.5, 0.0]).unwrap();
        rt.update(1.0 / 60.0).unwrap();
        assert!(logs_contain(&rt, "GAP y=1.5 hit=1"), "{:?}", rt.log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn becf_pool_spawn_release_reuse_pipes() {
        let dir = tmp_dir("pool");
        let mut rt = SceneRuntime::new("pool");
        rt.set_script_base(&dir);
        let bird = rt.new_game_object("Bird", None).unwrap();
        let tpl = rt.new_game_object("PipeTpl", None).unwrap();
        rt.add_box_collider(tpl, [1.0, 4.0, 1.0]).unwrap();

        bind_update_becf(
            &mut rt,
            &dir,
            bird,
            "scripts/pool.becf",
            r#"
on start() {
  var tpl = find_entity("PipeTpl");
  var a = pool_spawn("pipe", tpl, "PipeA", 3.0, 0.0, 0.0);
  var b = pool_spawn("pipe", tpl, "PipeB", 6.0, 0.0, 0.0);
  log("POOL first=" + a + " second=" + b);
  pool_release("pipe", a);
  var c = pool_spawn("pipe", tpl, "PipeC", 9.0, 0.0, 0.0);
  log("POOL reused=" + c + " avail=" + pool_count("pipe"));
}
"#,
        );

        let report = rt.play().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        // 首次生成的两个管道 id 从脚本日志解析（复用后实体会被改名）。
        let first_line = rt
            .log
            .iter()
            .find(|l| l.contains("POOL first="))
            .expect("应有 POOL first 日志");
        let first_id: u64 = first_line
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("first=")?.parse().ok())
            .expect("解析 first id");
        let second_id: u64 = first_line
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("second=")?.parse().ok())
            .expect("解析 second id");
        assert_ne!(first_id, second_id);

        let b = named_id(&rt, "PipeB").expect("PipeB 已生成");
        let c = named_id(&rt, "PipeC").expect("PipeC 复用生成");
        assert_eq!(c.as_u64(), first_id, "回收后应复用同一实体 id");
        assert_eq!(b.as_u64(), second_id);
        assert_eq!(rt.entity_position(c), Some([9.0, 0.0, 0.0]));
        assert_eq!(rt.entity_position(b), Some([6.0, 0.0, 0.0]));
        // 复用时重新激活并改名。
        assert!(rt.model.world.get(c).unwrap().active);
        assert!(logs_contain(&rt, "pool_release 回收"), "{:?}", rt.log);
        assert!(logs_contain(&rt, "复用池「pipe」#"), "{:?}", rt.log);
        assert!(logs_contain(&rt, "avail=0"), "{:?}", rt.log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn becf_score_hud_and_scene_restart() {
        let dir = tmp_dir("score");
        let mut rt = SceneRuntime::new("score");
        rt.set_script_base(&dir);
        let bird = rt.new_game_object("Bird", None).unwrap();
        let score_ui = rt.new_game_object("Score", None).unwrap();
        rt.model
            .world
            .get_mut(score_ui)
            .unwrap()
            .uis
            .push(crate::entity::UiComp::default());

        bind_update_becf(
            &mut rt,
            &dir,
            bird,
            "scripts/score.becf",
            r#"
var ticks = 0;
on start() {
  ticks = 0;
  score_set(0);
  score_add(1);
  var s = score_get();
  hud_set_text("Score", "SCORE=" + s);
  log("SCORE start=" + s);
  log("RESTART_START");
}
on update(dt) {
  ticks = ticks + 1;
  score_add(5);
  if (ticks == 2) {
    restart_scene();
  }
}
"#,
        );

        let report = rt.play().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(rt.api.score(), 1);
        assert_eq!(
            rt.model.world.get(score_ui).unwrap().uis[0].text,
            "SCORE=1"
        );

        rt.update(1.0 / 60.0).unwrap();
        assert_eq!(rt.api.score(), 6);
        // 第二帧触发重开：帧末 stop+play，分数/HUD/start 全部重置。
        rt.update(1.0 / 60.0).unwrap();
        assert_eq!(rt.api.score(), 1, "重开后分数应回到 start 的 1");
        assert_eq!(
            rt.model.world.get(score_ui).unwrap().uis[0].text,
            "SCORE=1"
        );
        assert_eq!(rt.frame(), 0, "重开后帧计数归零");
        let starts = rt.log.iter().filter(|l| l.contains("RESTART_START")).count();
        assert_eq!(starts, 2, "start 应在首次播放与重开后各跑一次: {:?}", rt.log);
        assert!(logs_contain(&rt, "请求重开场景"), "{:?}", rt.log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn becf_camera_follow_look_at_and_set_pos() {
        let dir = tmp_dir("cam");
        let mut rt = SceneRuntime::new("cam");
        rt.set_script_base(&dir);
        let bird = rt.new_game_object("Bird", None).unwrap();
        let cam = rt.new_game_object("Cam", None).unwrap();
        rt.model
            .world
            .get_mut(cam)
            .unwrap()
            .cameras
            .push(crate::entity::CameraComp::default());
        rt.set_entity_position(cam, [0.0, 2.0, -8.0]).unwrap();

        bind_update_becf(
            &mut rt,
            &dir,
            bird,
            "scripts/cam.becf",
            r#"
on start() {
  var me = entity_id();
  var c = find_entity("Cam");
  camera_set_pos(c, 0.0, 2.0, -8.0);
  camera_look_at(c, 0.0, 0.0, 0.0);
  camera_follow(c, me, 0.0, 1.0, -8.0, 0.0);
  log("CAM ready");
}
on update(dt) {
  set_pos(3.0, 0.0, 0.0);
}
"#,
        );

        let report = rt.play().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        // start 里的 set_pos 立即生效（follow 要等 update 帧末）。
        assert_eq!(rt.entity_position(cam), Some([0.0, 2.0, -8.0]));
        let yaw = rt.model.world.get(cam).unwrap().transform.yaw;
        assert!(yaw.abs() < 1e-5, "看向 +Z 时 yaw 应≈0，实际 {yaw}");

        rt.update(1.0 / 60.0).unwrap();
        // 脚本把鸟移到 x=3，帧末相机瞬时跟随到 (3,1,-8)。
        assert_eq!(rt.entity_position(bird), Some([3.0, 0.0, 0.0]));
        assert_eq!(rt.entity_position(cam), Some([3.0, 1.0, -8.0]));
        assert!(logs_contain(&rt, "CAM ready"), "{:?}", rt.log);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn camera_set_pitch_accepts_entity_zero() {
        // 主相机在真实场景里经常就是 #0。显式 0 必须能写 pitch；
        // 旧 arg_entity 把 0 当缺省，pitch 会落到脚本实体（Player）上，
        // 表现就是“只能左右、不能上下”。
        let dir = tmp_dir("campitch0");
        let mut rt = SceneRuntime::new("campitch0");
        rt.set_script_base(&dir);
        let cam = rt.new_game_object("Main Camera", None).unwrap();
        assert_eq!(cam.as_u64(), 0, "首个场景对象应为主相机 #0");
        rt.model
            .world
            .get_mut(cam)
            .unwrap()
            .cameras
            .push(crate::entity::CameraComp::default());
        let player = rt.new_game_object("Player", None).unwrap();
        bind_update_becf(
            &mut rt,
            &dir,
            player,
            "scripts/pitch0.becf",
            r#"
on start() {
  camera_set_pitch(0, 45.0);
  log("PITCH0=" + camera_pitch(0));
}
"#,
        );
        let report = rt.play().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let deg = rt.model.world.get(cam).unwrap().cameras[0]
            .pitch
            .to_degrees();
        assert!(
            (deg - 45.0).abs() < 0.01,
            "camera_set_pitch(0) 必须写主相机，实际 {deg}°"
        );
        assert!(logs_contain(&rt, "PITCH0=45"), "{:?}", rt.log);
        let _ = std::fs::remove_dir_all(&dir);
    }
}


