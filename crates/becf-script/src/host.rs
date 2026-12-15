//! 统一宿主抽象：所有脚本后端（BECF / Lua / C# / Python）共用同一套宿主函数。
//!
//! 设计：
//! * [`Host`] trait 是唯一的 Rust 侧分派入口（`call` 括号调用、`statement` 无括号语句）；
//! * [`HOST_CATALOG`] 是宿主函数的**权威目录**（名字 / 分类 / 说明），
//!   引擎 D 线与各语言后端都按它实现，禁止每个后端各写一套；
//! * [`LogHost`] 提供最基础的 `print`/`log` 捕获；
//! * [`CompositeHost`] 把多个宿主组合成一条分派链（如 JSON + 日志 + 游戏/节点宿主）。
//!
//! 节点 / 媒体 / 纹理 / 物理 / 输入 / 对话等能力由 D 线（mainstream + Secondaryflow）
//! 实现并注册，B 线只定义契约与目录，不实现具体引擎行为。

use crate::vm::{Host, Value};

/// 宿主函数分类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostCategory {
    /// 节点 / 场景图操作（Secondaryflow）。
    Node,
    /// 媒体播放（音频 / 视频）。
    Media,
    /// 纹理 / 资源。
    Texture,
    /// 物理。
    Physics,
    /// 输入。
    Input,
    /// 对话 / UI 文本。
    Dialogue,
    /// JSON 配置 / 清单（[`crate::StdHost`]）。
    Json,
    /// 日志。
    Log,
    /// 跨语言混用：黑板 / 事件 / 意图 / 3D→2D 投影。
    Mixed,
    /// 其它游戏逻辑（计分、事件等）。
    Game,
}

impl HostCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            HostCategory::Node => "node",
            HostCategory::Media => "media",
            HostCategory::Texture => "texture",
            HostCategory::Physics => "physics",
            HostCategory::Input => "input",
            HostCategory::Dialogue => "dialogue",
            HostCategory::Json => "json",
            HostCategory::Log => "log",
            HostCategory::Mixed => "mixed",
            HostCategory::Game => "game",
        }
    }
}

/// 一条宿主函数的元数据（仅用于文档 / 注册校验 / 编辑器提示，不参与运行时分派）。
#[derive(Clone, Debug)]
pub struct HostFnInfo {
    pub name: &'static str,
    pub category: HostCategory,
    pub signature: &'static str,
    pub description: &'static str,
}

/// 权威宿主函数目录。D 线实现时按名字匹配；新增函数必须先登记到这里。
pub const HOST_CATALOG: &[HostFnInfo] = &[
    // ── 节点（Secondaryflow 私有语句）──
    HostFnInfo {
        name: "node_move",
        category: HostCategory::Node,
        signature: "node_move(id, x, y)",
        description: "移动节点到二维坐标（世界坐标）",
    },
    HostFnInfo {
        name: "node_show",
        category: HostCategory::Node,
        signature: "node_show(id)",
        description: "显示节点",
    },
    HostFnInfo {
        name: "node_hide",
        category: HostCategory::Node,
        signature: "node_hide(id)",
        description: "隐藏节点",
    },
    HostFnInfo {
        name: "node_set_visible",
        category: HostCategory::Node,
        signature: "node_set_visible(id, visible)",
        description: "设置节点可见性",
    },
    HostFnInfo {
        name: "node_get_pos",
        category: HostCategory::Node,
        signature: "node_get_pos(id) -> [x, y]",
        description: "读取节点二维坐标",
    },
    // ── 对话 / UI ──
    HostFnInfo {
        name: "dialogue_open",
        category: HostCategory::Dialogue,
        signature: "dialogue_open(name, text)",
        description: "打开对话气泡/对话框",
    },
    HostFnInfo {
        name: "dialogue_close",
        category: HostCategory::Dialogue,
        signature: "dialogue_close()",
        description: "关闭当前对话",
    },
    HostFnInfo {
        name: "dialogue_next",
        category: HostCategory::Dialogue,
        signature: "dialogue_next()",
        description: "推进到下一句对话",
    },
    // ── 输入 ──
    HostFnInfo {
        name: "input_down",
        category: HostCategory::Input,
        signature: "input_down(code) -> bool",
        description: "按键当前是否按下",
    },
    HostFnInfo {
        name: "input_pressed",
        category: HostCategory::Input,
        signature: "input_pressed(code) -> bool",
        description: "按键本帧是否刚按下",
    },
    // ── 媒体 / 纹理 / 物理（D 线实现，脚本不直接出现文件路径）──
    HostFnInfo {
        name: "media_play",
        category: HostCategory::Media,
        signature: "media_play(name)",
        description: "按资源名播放音频（资源来自 .bf 容器）",
    },
    HostFnInfo {
        name: "media_stop",
        category: HostCategory::Media,
        signature: "media_stop()",
        description: "停止当前音频",
    },
    HostFnInfo {
        name: "texture_bind",
        category: HostCategory::Texture,
        signature: "texture_bind(node_id, name)",
        description: "把 .bf 内纹理绑定到节点",
    },
    HostFnInfo {
        name: "physics_apply_force",
        category: HostCategory::Physics,
        signature: "physics_apply_force(id, fx, fy)",
        description: "对二维刚体施加力",
    },
    // ── 通用组件反射（P0-SCRIPT-COMP，三语言共用；引擎签名见
    //    `becf-engine/src/runtime_api.rs`，脚本侧语义见 `component_api.rs`）──
    HostFnInfo {
        name: "add_component",
        category: HostCategory::Physics,
        signature: "add_component(entity, kind) -> index",
        description: "运行期 AddComponent，写进 EntityWorld 并参与物理/渲染；唯一组件重复加返回已有下标，-1=未知类型",
    },
    HostFnInfo {
        name: "get_component",
        category: HostCategory::Physics,
        signature: "get_component(entity, kind, index, field) -> value",
        description: "读组件字段（字段名同 Inspector / .bscene）",
    },
    HostFnInfo {
        name: "set_component",
        category: HostCategory::Physics,
        signature: "set_component(entity, kind, index, field, value) -> 1/0",
        description: "写组件字段；value 支持 num/str/bool/[x,y,z]",
    },
    HostFnInfo {
        name: "remove_component",
        category: HostCategory::Physics,
        signature: "remove_component(entity, kind, index) -> 1/0",
        description: "Destroy 组件实例（Unity Destroy(component) 语义）",
    },
    HostFnInfo {
        name: "component_get",
        category: HostCategory::Physics,
        signature: "component_get(entity, kind, field) -> value",
        description: "get_component 的 index=0 简写（脚本别名）",
    },
    HostFnInfo {
        name: "component_set",
        category: HostCategory::Physics,
        signature: "component_set(entity, kind, field, value) -> 1/0",
        description: "set_component 的 index=0 简写（脚本别名）",
    },
    HostFnInfo {
        name: "component_field",
        category: HostCategory::Physics,
        signature: "component_field(entity, kind, field) -> value",
        description: "同 component_get（Unity 口语别名）",
    },
    HostFnInfo {
        name: "set_gravity",
        category: HostCategory::Physics,
        signature: "set_gravity(x, y, z) -> 1/0",
        description: "全局重力（Lua/Python 侧写作 Physics.gravity = [x,y,z]）",
    },
    HostFnInfo {
        name: "get_gravity",
        category: HostCategory::Physics,
        signature: "get_gravity() -> [x, y, z]",
        description: "读全局重力（Lua/Python 侧写作 Physics.gravity）",
    },
    HostFnInfo {
        name: "rigidbody_velocity",
        category: HostCategory::Physics,
        signature: "rigidbody_velocity(entity) -> [x, y, z]",
        description: "读刚体线速度",
    },
    HostFnInfo {
        name: "set_rigidbody_velocity",
        category: HostCategory::Physics,
        signature: "set_rigidbody_velocity(entity, x, y, z) -> 1/0",
        description: "写刚体线速度（跳跃键常用）",
    },
    HostFnInfo {
        name: "try_jump",
        category: HostCategory::Physics,
        signature: "try_jump(entity, speed) -> 1/0",
        description: "接地则给竖直速度并返回 1",
    },
    HostFnInfo {
        name: "is_grounded",
        category: HostCategory::Physics,
        signature: "is_grounded(entity) -> 1/0",
        description: "是否接地",
    },
    HostFnInfo {
        name: "physics_step",
        category: HostCategory::Physics,
        signature: "physics_step(dt) -> 步数",
        description: "推进一帧物理（固定 50Hz 子步）；运行期新建刚体/碰撞体本帧即生效",
    },
    // ── 2D 精灵（契约 docs/2d/2D-组件字段与无头op契约.md 第 5 节；entity 均可省略）──
    HostFnInfo {
        name: "sprite_set_texture",
        category: HostCategory::Texture,
        signature: "sprite_set_texture([entity,] path) -> 1/0",
        description: "换纹理；不传 entity = 当前脚本实体",
    },
    HostFnInfo {
        name: "sprite_set_atlas",
        category: HostCategory::Texture,
        signature: "sprite_set_atlas([entity,] cell_w, cell_h, columns, rows) -> 1/0",
        description: "设图集网格（单元格宽高与行列数）",
    },
    HostFnInfo {
        name: "sprite_set_region",
        category: HostCategory::Texture,
        signature: "sprite_set_region([entity,] x, y, w, h) -> 1/0",
        description: "显式子矩形（像素，左上原点）；非空时覆盖 cell 推导",
    },
    HostFnInfo {
        name: "sprite_set_frame",
        category: HostCategory::Texture,
        signature: "sprite_set_frame([entity,] frame) -> 1/0",
        description: "直接定位帧（行优先 row*columns+col）",
    },
    HostFnInfo {
        name: "sprite_frame",
        category: HostCategory::Texture,
        signature: "sprite_frame([entity,]) -> frame",
        description: "读当前帧号",
    },
    HostFnInfo {
        name: "sprite_direction",
        category: HostCategory::Texture,
        signature: "sprite_direction([entity,] dir) -> 1/0",
        description: "设方向行：0=down 1=up 2=left 3=right",
    },
    HostFnInfo {
        name: "sprite_play",
        category: HostCategory::Texture,
        signature: "sprite_play([entity,] clip[, loop, speed]) -> 1/0",
        description: "播放剪辑；clip 名与 row 由调用方先用 set_component 配好",
    },
    HostFnInfo {
        name: "sprite_pause",
        category: HostCategory::Texture,
        signature: "sprite_pause([entity,]) -> 1/0",
        description: "暂停播放",
    },
    HostFnInfo {
        name: "sprite_resume",
        category: HostCategory::Texture,
        signature: "sprite_resume([entity,]) -> 1/0",
        description: "继续播放",
    },
    HostFnInfo {
        name: "sprite_stop",
        category: HostCategory::Texture,
        signature: "sprite_stop([entity,]) -> 1/0",
        description: "停止并回到第 0 帧",
    },
    HostFnInfo {
        name: "sprite_is_playing",
        category: HostCategory::Texture,
        signature: "sprite_is_playing([entity,]) -> 0/1",
        description: "播放状态",
    },
    HostFnInfo {
        name: "sprite_animation_frame",
        category: HostCategory::Texture,
        signature: "sprite_animation_frame([entity,]) -> n",
        description: "当前帧在序列中的下标（帧号证据用）",
    },
    HostFnInfo {
        name: "sprite_sorting",
        category: HostCategory::Texture,
        signature: "sprite_sorting([entity,] layer, order) -> 1/0",
        description: "设排序层名（Background/Default/Foreground/UI）与同层顺序",
    },
    HostFnInfo {
        name: "sprite_flip",
        category: HostCategory::Texture,
        signature: "sprite_flip([entity,] flip_x, flip_y) -> 1/0",
        description: "水平/垂直翻转",
    },
    // ── JSON（StdHost 已实现）──
    HostFnInfo {
        name: "json_load",
        category: HostCategory::Json,
        signature: "json_load(text_or_path) -> handle",
        description: "解析 JSON 文本或读取配置文件，返回句柄（0=失败）",
    },
    HostFnInfo {
        name: "json_free",
        category: HostCategory::Json,
        signature: "json_free(h) -> 1/0",
        description: "释放 JSON 文档句柄",
    },
    HostFnInfo {
        name: "json_get",
        category: HostCategory::Json,
        signature: "json_get(h, \"a.b[0].c\") -> value",
        description: "按点路径取值",
    },
    HostFnInfo {
        name: "json_set",
        category: HostCategory::Json,
        signature: "json_set(h, \"a.b\", value) -> 1/0",
        description: "按点路径写值（中间对象自动创建）",
    },
    HostFnInfo {
        name: "json_dump",
        category: HostCategory::Json,
        signature: "json_dump(h) -> text",
        description: "紧凑序列化",
    },
    // ── 日志 ──
    HostFnInfo {
        name: "print",
        category: HostCategory::Log,
        signature: "print(...)",
        description: "输出一行日志（多参数空格连接）",
    },
    HostFnInfo {
        name: "log",
        category: HostCategory::Log,
        signature: "log(...)",
        description: "同 print",
    },
    // ── 跨语言混用：3D→2D 投影与只读游戏状态（引擎实现，B 线只登记契约）──
    HostFnInfo {
        name: "world_to_screen",
        category: HostCategory::Mixed,
        signature: "world_to_screen(x, y, z) -> [sx, sy, visible]",
        description: "把三维世界坐标投影到屏幕；visible=0/1 表示是否在视锥内。结果由引擎镜像到 world.* 供 Lua 读取",
    },
    HostFnInfo {
        name: "screen_to_world",
        category: HostCategory::Mixed,
        signature: "screen_to_world(sx, sy[, depth]) -> [wx, wy, wz]",
        description: "world_to_screen 的反函数。2D 正交：返回该像素对应的地平面点 [x,y,0]（depth 忽略）；3D 透视：沿该像素视线取 depth 处（缺省=相机近平面）。无相机/未布景时返回 [0,0,0]，与 world_to_screen 的 visible=0 对称",
    },
    HostFnInfo {
        name: "health",
        category: HostCategory::Mixed,
        signature: "health() -> num",
        description: "当前玩家生命值（引擎实现，等价于读 world.health）",
    },
    HostFnInfo {
        name: "score",
        category: HostCategory::Mixed,
        signature: "score() -> num",
        description: "当前分数（引擎实现，等价于读 world.score）",
    },
    HostFnInfo {
        name: "prompt",
        category: HostCategory::Mixed,
        signature: "prompt() -> str",
        description: "当前可交互提示文本（引擎实现，如“按 E 开门”）",
    },
    // ── 共享黑板（BlackboardHost 已实现）──
    HostFnInfo {
        name: "bb_set",
        category: HostCategory::Mixed,
        signature: "bb_set(\"ns.key\", value) -> 1/0",
        description: "写黑板；越权返回 0 并记录 blackboard_denied。仅 num/str/bool",
    },
    HostFnInfo {
        name: "bb_get",
        category: HostCategory::Mixed,
        signature: "bb_get(\"ns.key\") -> value",
        description: "读黑板；不存在返回 nil",
    },
    HostFnInfo {
        name: "bb_has",
        category: HostCategory::Mixed,
        signature: "bb_has(\"ns.key\") -> 1/0",
        description: "键是否存在",
    },
    HostFnInfo {
        name: "bb_dump",
        category: HostCategory::Mixed,
        signature: "bb_dump() -> str",
        description: "调试转储全部键值（排序）",
    },
    // ── 事件总线（EventHost 已实现）──
    HostFnInfo {
        name: "emit",
        category: HostCategory::Mixed,
        signature: "emit(\"name\", args...)",
        description: "跨语言发事件；接收方下一帧处理，当帧不重入；每帧上限 64 条",
    },
    HostFnInfo {
        name: "on_event",
        category: HostCategory::Mixed,
        signature: "on_event(\"name\")",
        description: "声明订阅事件（实际投递由运行时按事件名调用对应事件入口）",
    },
    // ── AI 意图队列（IntentHost 已实现）──
    HostFnInfo {
        name: "intent_push",
        category: HostCategory::Mixed,
        signature: "intent_push(\"name\", args...) -> 1/0",
        description: "决策端（Lua/Python）产出意图；执行端下一帧 intent_next 消费",
    },
    HostFnInfo {
        name: "intent_next",
        category: HostCategory::Mixed,
        signature: "intent_next() -> {name, args, source} | nil",
        description: "执行端（BECF/C#）取下一条意图（FIFO）",
    },
    HostFnInfo {
        name: "intent_clear",
        category: HostCategory::Mixed,
        signature: "intent_clear()",
        description: "执行端清空当前待消费意图",
    },
    HostFnInfo {
        name: "intent_count",
        category: HostCategory::Mixed,
        signature: "intent_count() -> num",
        description: "当前帧待消费意图数",
    },
];

/// 日志宿主：把 `print`/`log` 的参数拼成字符串存入 [`LogHost::lines`]。
#[derive(Default)]
pub struct LogHost {
    pub lines: Vec<String>,
}

impl LogHost {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Host for LogHost {
    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        if matches!(name, "print" | "log") {
            let line = args
                .iter()
                .map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            self.lines.push(line);
        }
        Value::Nil
    }

    fn known_names(&self) -> &[&str] {
        &["print", "log"]
    }
}

/// 空宿主：所有调用返回 [`Value::Nil`]、不记录、不报错。
///
/// 用于没有真实游戏宿主的旧调用路径（例如 C# 事件经
/// `dispatch_in_dll` 老签名调用、或单元测试里只验证事件字符串往返）。
/// C# 文件信箱桥在这种宿主上会把未实现/无返回值的调用编码成 `N`/`E`，
/// 不会 panic 穿过 FFI 边界。
#[derive(Default, Debug, Clone, Copy)]
pub struct NullGameHost;

impl Host for NullGameHost {
    fn call(&mut self, _name: &str, _args: &[Value]) -> Value {
        Value::Nil
    }

    fn known_names(&self) -> &[&str] {
        // 空名单表示“兜底宿主”：接受任意名字（与引擎 EntityHost 的显式名单不同，
        // 这里不做名字校验；C# 信箱白名单在 hostcall 层单独把关）。
        &[]
    }
}

/// 组合宿主：按 `known_names` 把调用分派给对应宿主；
/// `known_names` 为空的宿主视为兜底（接受任意名字，如游戏 ScoreHost）。
pub struct CompositeHost {
    hosts: Vec<Box<dyn Host>>,
}

impl CompositeHost {
    pub fn new() -> Self {
        CompositeHost { hosts: Vec::new() }
    }

    pub fn push(mut self, host: Box<dyn Host>) -> Self {
        self.hosts.push(host);
        self
    }

    /// 直接追加（非 builder 风格）。
    pub fn add(&mut self, host: Box<dyn Host>) {
        self.hosts.push(host);
    }
}

impl Default for CompositeHost {
    fn default() -> Self {
        Self::new()
    }
}

impl Host for CompositeHost {
    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        let mut fallback: Option<usize> = None;
        for (i, h) in self.hosts.iter().enumerate() {
            let names = h.known_names();
            if names.is_empty() {
                if fallback.is_none() {
                    fallback = Some(i);
                }
                continue;
            }
            if names.contains(&name) {
                return self.hosts[i].call(name, args);
            }
        }
        if let Some(i) = fallback {
            self.hosts[i].call(name, args)
        } else {
            Value::Nil
        }
    }

    fn statement(&mut self, name: &str, args: &[Value]) -> Value {
        let mut fallback: Option<usize> = None;
        for (i, h) in self.hosts.iter().enumerate() {
            let names = h.known_names();
            if names.is_empty() {
                if fallback.is_none() {
                    fallback = Some(i);
                }
                continue;
            }
            if names.contains(&name) {
                return self.hosts[i].statement(name, args);
            }
        }
        if let Some(i) = fallback {
            self.hosts[i].statement(name, args)
        } else {
            Value::Nil
        }
    }
}
