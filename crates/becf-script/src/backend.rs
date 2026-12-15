//! 多语言脚本后端注册表。
//!
//! 统一入口：按扩展名选择后端（`.becf` / `.cs` / `.lua` / `.py`），
//! 所有后端共用 [`crate::Host`] 宿主抽象与 [`crate::host::HOST_CATALOG`]。
//!
//! ## 维度约束（代码级强制，非文档口号）
//!
//! * 每个后端描述带 [`Dimension`]：becf/csharp/python = 2D+3D，lua = 仅 2D；
//! * 场景/config 绑定校验 [`BackendRegistry::validate_bindings`]：
//!   仅 2D 后端绑定到三维节点（[`DIM3_NODE_KINDS`]）时拒绝加载；
//! * Lua 源码静态检查 [`check_lua_source`]：出现 [`DIM3_HOST_FNS`] 调用即拒绝，
//!   行号来自真实词法扫描（跳过注释与字符串）。
//!
//! D 线（mainstream / `becf.exe --validate-config`）在引擎侧复用
//! [`DIM3_HOST_FNS`]、[`DIM3_NODE_KINDS`] 与本模块的错误文本，保证两边一致。

use crate::compiler::compile_named;
use crate::vm::{Host, Value, Vm};
use crate::Program;

// ───────────────────────── 维度 / 成熟度 ─────────────────────────

/// 后端支持的渲染维度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dimension {
    /// 仅 2D（Lua 定位：HUD/对话/机关/关卡轻量逻辑）。
    Dim2,
    /// 仅 3D（保留）。
    Dim3,
    /// 2D + 3D（BECF / C# / Python）。
    Dim2And3,
}

impl Dimension {
    /// `self`（后端能力）是否覆盖 `required`（节点所需维度）。
    pub fn supports(self, required: Dimension) -> bool {
        match (self, required) {
            (Dimension::Dim2And3, _) => true,
            (Dimension::Dim2, Dimension::Dim2) => true,
            (Dimension::Dim3, Dimension::Dim3) => true,
            _ => false,
        }
    }
}

// ───────────────────────── 语言 × 能力位 ─────────────────────────

/// 能力位。后端描述用它声明"能做什么"，加载校验与文档表格都从这里生成，
/// 不再只凭 `dimension` 一个枚举判断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities(pub u32);

impl Capabilities {
    pub const NONE: Capabilities = Capabilities(0);
    /// 2D 渲染（精灵/UI 绘制等）。
    pub const RENDER_2D: u32 = 1 << 0;
    /// 2D 物理/碰撞/移动。
    pub const PHYSICS_2D: u32 = 1 << 1;
    /// HUD/对话框/菜单等 UI 层。
    pub const UI: u32 = 1 << 2;
    /// 网络（HTTP/DNS，受白名单与超时约束）。
    pub const NET: u32 = 1 << 3;
    /// 配置读写（用户配置）。
    pub const CONFIG: u32 = 1 << 4;
    /// 存档/用户数据写盘（仅限 userdata）。
    pub const SAVE: u32 = 1 << 5;
    /// AI 决策（读 ai.* 投影、写意图队列）。
    pub const AI_DECIDE: u32 = 1 << 6;
    /// 三维节点/宿主 API（Camera3D/Mesh/Model/... 与 set_position3 等）。
    pub const NODE_3D_API: u32 = 1 << 7;

    /// Lua/Python 的 2D 轻量能力全集（无 3D）。
    pub const LIGHT_2D: Capabilities = Capabilities(
        Self::RENDER_2D
            | Self::PHYSICS_2D
            | Self::UI
            | Self::NET
            | Self::CONFIG
            | Self::SAVE
            | Self::AI_DECIDE,
    );

    /// BECF/C# 的全能力（2D+3D）。
    pub const ALL: Capabilities = Capabilities(Self::LIGHT_2D.0 | Self::NODE_3D_API);

    pub const fn from_bits(bits: u32) -> Self {
        Capabilities(bits)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn has(self, bit: u32) -> bool {
        self.0 & bit != 0
    }

    /// 是否允许绑定/调用三维节点 API。
    pub const fn supports_3d(self) -> bool {
        self.has(Self::NODE_3D_API)
    }

    /// 能力位 → 稳定的小写名称（文档表格与日志用）。
    pub fn names(self) -> Vec<&'static str> {
        const ALL_BITS: [(u32, &str); 8] = [
            (Capabilities::RENDER_2D, "2d_render"),
            (Capabilities::PHYSICS_2D, "2d_physics"),
            (Capabilities::UI, "ui"),
            (Capabilities::NET, "net"),
            (Capabilities::CONFIG, "config"),
            (Capabilities::SAVE, "save"),
            (Capabilities::AI_DECIDE, "ai_decide"),
            (Capabilities::NODE_3D_API, "3d_node_api"),
        ];
        ALL_BITS
            .iter()
            .filter(|(b, _)| self.has(*b))
            .map(|(_, n)| *n)
            .collect()
    }
}

/// 后端成熟度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Maturity {
    /// 可用于正式玩法。
    Stable,
    /// 可用但有已知限制，允许在受控范围试用。
    Experimental,
    /// 仅注册/接口占位，调用返回明确的 Unsupported，不会 panic。
    Stub,
}

/// 后端静态描述。
#[derive(Clone, Debug)]
pub struct BackendInfo {
    /// 稳定标识，如 `"becf"` / `"lua"`。
    pub id: &'static str,
    /// 展示名，如 `"BECF"` / `"Lua"` / `"Python"`。
    pub language: &'static str,
    /// 扩展名（不含点、小写），如 `["becf"]`。
    pub extensions: &'static [&'static str],
    /// 支持维度（展示/兼容用；加载校验以 [`Self::caps`] 的 `3d_node_api` 为准）。
    pub dimension: Dimension,
    /// 能力位集合（语言 × 能力矩阵的唯一代码来源）。
    pub caps: Capabilities,
    /// 成熟度。
    pub maturity: Maturity,
    /// 是否可真正执行（false 时 compile 返回明确 Unsupported，不允许假跑）。
    pub executable: bool,
}

// ───────────────────────── 3D 禁入清单（D 线共享） ─────────────────────────

/// Lua 脚本中禁止调用的三维宿主函数（集中维护，引擎侧 `pub` 复用）。
///
/// 新增三维 API 时必须同时登记到这里与 `docs/port/B-多语言脚本后端.md`。
pub const DIM3_HOST_FNS: &[&str] = &[
    "set_position3",
    "get_position3",
    "set_rotation3",
    "get_rotation3",
    "set_scale3",
    "model_load",
    "view3d",
    "camera3d_set",
    "light3d_set",
    "terrain3d_set",
    "physics3d_apply_force",
    "node3d_set_position",
    "node3d_get_position",
    "audio3d_play",
];

/// 三维节点类型名（精确匹配，或类型名以 `3D` 结尾）。
pub const DIM3_NODE_KINDS: &[&str] = &[
    "Camera3D",
    "Mesh",
    "Model",
    "Light3D",
    "Terrain3D",
    "Node3D",
    "RigidBody3D",
    "CollisionShape3D",
    "AudioListener3D",
    "Sprite3D",
];

/// 判断节点类型是否为三维节点。
pub fn is_3d_node_kind(kind: &str) -> bool {
    DIM3_NODE_KINDS.contains(&kind) || kind.ends_with("3D")
}

// ───────────────────────── 错误 ─────────────────────────

#[derive(Debug)]
pub enum BackendError {
    /// 未知扩展名 / 未注册后端。
    UnknownExtension(String),
    /// 编译/解析错误（带行列）。
    Compile {
        backend: String,
        line: u32,
        col: u32,
        msg: String,
    },
    /// 后端未实现（C#/Python Stub、Lua 执行器未链接等）。
    Unsupported(String),
    /// 运行时错误。
    Runtime(String),
    /// 场景/config 绑定校验失败（如 Lua 绑 3D 节点）。
    Binding(String),
    /// 仅 2D 后端（Lua/Python）源码命中三维 API。
    Dim3Call {
        language: String,
        line: u32,
        fn_name: String,
    },
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendError::UnknownExtension(e) => {
                write!(f, "未知脚本扩展名/后端: {e}")
            }
            BackendError::Compile {
                backend,
                line,
                col,
                msg,
            } => write!(f, "[{backend}] 第 {line} 行第 {col} 列: {msg}"),
            BackendError::Unsupported(m) => write!(f, "后端暂不支持: {m}"),
            BackendError::Runtime(m) => write!(f, "脚本运行错误: {m}"),
            BackendError::Binding(m) => write!(f, "{m}"),
            BackendError::Dim3Call {
                language,
                line,
                fn_name,
            } => write!(
                f,
                "{language} 后端不支持 3D（第 {line} 行，{fn_name}）"
            ),
        }
    }
}

impl std::error::Error for BackendError {}

// ───────────────────────── 后端 trait ─────────────────────────

/// 已编译脚本：事件入口。所有后端共用 [`Host`]。
pub trait CompiledScript {
    fn has_event(&self, name: &str) -> bool;

    fn call_event(
        &mut self,
        name: &str,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, BackendError>;
}

/// 脚本后端：编译源码 → 可执行脚本。
pub trait ScriptBackend {
    fn info(&self) -> BackendInfo;

    fn compile(&self, source: &str) -> Result<Box<dyn CompiledScript>, BackendError>;

    /// 带真实文件名的编译入口（GAP-3，2026-12-09）。
    ///
    /// 默认转发到 [`Self::compile`]，因此 Stub/C#/Python 等未覆盖的后端
    /// 一行都不用改；BECF/Lua 覆盖后把 `path` 透传给编译器/块名，
    /// 运行期错误的双坐标前半截即可显示真实文件名而非 `<unnamed>`。
    /// `path` 仅用于报错展示，不影响语义。
    fn compile_named(
        &self,
        source: &str,
        _path: &str,
    ) -> Result<Box<dyn CompiledScript>, BackendError> {
        self.compile(source)
    }
}

// ───────────────────────── BECF（Stable） ─────────────────────────

struct BecfScript {
    prog: Program,
    vm: Vm,
}

impl CompiledScript for BecfScript {
    fn has_event(&self, name: &str) -> bool {
        self.prog.has_event(name)
    }

    fn call_event(
        &mut self,
        name: &str,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Value>, BackendError> {
        self.vm
            .call_event(&self.prog, name, args, host)
            .map_err(|e| BackendError::Runtime(e.to_string()))
    }
}

/// BECF 后端：现有字节码 VM，Stable，2D+3D。
pub struct BecfBackend;

impl ScriptBackend for BecfBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            id: "becf",
            language: "BECF",
            extensions: &["becf"],
            dimension: Dimension::Dim2And3,
            caps: Capabilities::ALL,
            maturity: Maturity::Stable,
            executable: true,
        }
    }

    fn compile(&self, source: &str) -> Result<Box<dyn CompiledScript>, BackendError> {
        // 无文件名的旧入口：source_name 为空，错误坐标显示 `<unnamed>`。
        self.compile_named(source, "")
    }

    fn compile_named(
        &self,
        source: &str,
        path: &str,
    ) -> Result<Box<dyn CompiledScript>, BackendError> {
        let prog = compile_named(source, path).map_err(|errs| {
            let e = errs.into_iter().next().unwrap_or_else(|| {
                crate::ScriptError {
                    line: 0,
                    col: 0,
                    msg: "编译失败".into(),
                }
            });
            BackendError::Compile {
                backend: "becf".into(),
                line: e.line,
                col: e.col,
                msg: e.msg,
            }
        })?;
        let vm = Vm::new(&prog);
        Ok(Box::new(BecfScript { prog, vm }))
    }
}

// ───────────────────────── C# / Python（Stub） ─────────────────────────

/// 未落地后端：编译期返回明确的 [`BackendError::Unsupported`]，绝不 panic。
pub struct StubBackend {
    info: BackendInfo,
    reason: &'static str,
}

impl StubBackend {
    /// 旧 C# 占位构造（第 12 轮前的骨架）。
    ///
    /// 注册表自第 12 轮起改用 [`crate::csharp::backend`]：csc 编译 + CLR 字符串事件
    /// 调用已打通（`Experimental`/`executable=true`），但 C#→Rust 宿主反向调用、
    /// 多参/复杂返回、热重载尚未接通，故 `caps` 保守为 `NONE`。
    ///
    /// 本构造仅为兼容保留，**不再被 `BackendRegistry::new` 使用**；其
    /// `Stub`/`executable=false` 描述的是“旧占位”，不代表当前 C# 后端状态。
    pub fn csharp() -> Self {
        StubBackend {
            info: BackendInfo {
                id: "csharp",
                language: "C#",
                extensions: &["cs"],
                dimension: Dimension::Dim2And3,
                caps: Capabilities::ALL,
                maturity: Maturity::Stub,
                executable: false,
            },
            reason: "旧 C# 占位：真实实现见 crate::csharp::backend()（Experimental；编译+字符串事件已通，宿主反向桥未接）",
        }
    }

    pub fn python() -> Self {
        StubBackend {
            info: BackendInfo {
                id: "python",
                language: "Python",
                extensions: &["py"],
                // 2026-12 口径：Python 仅 2D（UI/网络/配置/更新检查）。
                dimension: Dimension::Dim2,
                caps: Capabilities::LIGHT_2D,
                maturity: Maturity::Stub,
                executable: false,
            },
            reason: "Python 执行器尚未接入（规划：嵌入 CPython 3.x DLL + marshal 字节码，或最小子集解释器）；3D 静态校验已生效",
        }
    }
}

impl ScriptBackend for StubBackend {
    fn info(&self) -> BackendInfo {
        self.info.clone()
    }

    fn compile(&self, _source: &str) -> Result<Box<dyn CompiledScript>, BackendError> {
        Err(BackendError::Unsupported(self.reason.to_string()))
    }
}

// ───────────────────────── Lua（仅 2D；静态校验已落地） ─────────────────────────

/// Lua 后端。
///
/// 本轮：维度/3D 静态校验与绑定校验已实现；实际 Lua 执行器（mlua/vendored lua54）
/// 未在默认构建中链接，编译在静态检查通过后返回 [`BackendError::Unsupported`]。
/// 接入执行器后把 `maturity` 改为 `Experimental` 并在 `compile` 中返回 Lua 脚本对象。
pub struct LuaBackend;

impl ScriptBackend for LuaBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            id: "lua",
            language: "Lua",
            extensions: &["lua"],
            dimension: Dimension::Dim2,
            caps: Capabilities::LIGHT_2D,
            maturity: Maturity::Experimental,
            executable: true,
        }
    }

    fn compile(&self, source: &str) -> Result<Box<dyn CompiledScript>, BackendError> {
        self.compile_named(source, "lua-source")
    }

    fn compile_named(
        &self,
        source: &str,
        path: &str,
    ) -> Result<Box<dyn CompiledScript>, BackendError> {
        // 先做 3D 静态拦截（行号来自词法扫描），再交给真实 Lua 5.4 执行器。
        check_dim3_calls("Lua", source)?;
        // path 作为 Lua chunk 名，运行期错误回溯会带真实文件名（不伪造）。
        let script = crate::lua_exec::LuaScript::compile_named(source, path)?;
        Ok(Box::new(script))
    }
}

/// 仅 2D 后端（Lua/Python）源码静态检查：命中三维宿主函数调用即拒绝。
/// 行号来自词法扫描（跳过注释与字符串）。
pub fn check_dim3_calls(language: &str, source: &str) -> Result<(), BackendError> {
    for (line, name) in scan_script_calls(source) {
        if DIM3_HOST_FNS.contains(&name.as_str()) {
            return Err(BackendError::Dim3Call {
                language: language.to_string(),
                line,
                fn_name: name,
            });
        }
    }
    Ok(())
}

/// Lua 源码检查的兼容包装。
pub fn check_lua_source(source: &str) -> Result<(), BackendError> {
    check_dim3_calls("Lua", source)
}

/// 扫描脚本源码中的"标识符后紧跟 `(`"的调用，返回 (行号, 函数名)。
/// 同时兼容 Lua（`--` 注释、`[[ ]]` 长字符串）与 Python（`#` 注释、三引号字符串）。
fn scan_script_calls(src: &str) -> Vec<(u32, String)> {
    let chars: Vec<char> = src.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut line = 1u32;
    let mut out = Vec::new();

    /// 若 `p` 位于 `[=*[` 的开括号处，返回等号数量。
    fn long_bracket_level(chars: &[char], p: usize) -> Option<usize> {
        if chars.get(p) != Some(&'[') {
            return None;
        }
        let mut k = p + 1;
        let mut eq = 0;
        while k < chars.len() && chars[k] == '=' {
            eq += 1;
            k += 1;
        }
        if chars.get(k) == Some(&'[') {
            Some(eq)
        } else {
            None
        }
    }

    while i < n {
        let c = chars[i];

        if c == '\n' {
            line += 1;
            i += 1;
            continue;
        }

        // Python 行注释
        if c == '#' {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        // 注释：-- 行注释 / --[[ 块注释
        if c == '-' && i + 1 < n && chars[i + 1] == '-' {
            if let Some(eq) = long_bracket_level(&chars, i + 2) {
                // 跳过 --[=[ ... ]=]
                i += 2;
                if let Some(lvl) = long_bracket_level(&chars, i) {
                    let open_len = 2 + lvl + 2; // [ =* [
                    i += open_len;
                    while i < n {
                        if chars[i] == '\n' {
                            line += 1;
                        }
                        if chars[i] == ']' {
                            let mut j = i + 1;
                            let mut e = 0;
                            while j < n && chars[j] == '=' {
                                e += 1;
                                j += 1;
                            }
                            if e == eq && chars.get(j) == Some(&']') {
                                i = j + 1;
                                break;
                            }
                        }
                        i += 1;
                    }
                }
                continue;
            } else {
                while i < n && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
        }

        // 字符串："..." / '...'（处理转义与换行）
        if c == '"' || c == '\'' {
            let q = c;
            i += 1;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == '\n' {
                    line += 1;
                }
                if chars[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }

        // 长字符串 [[...]] / [=[...]=]
        if c == '[' {
            if let Some(eq) = long_bracket_level(&chars, i) {
                let open_len = 2 + eq;
                i += open_len;
                while i < n {
                    if chars[i] == '\n' {
                        line += 1;
                    }
                    if chars[i] == ']' {
                        let mut j = i + 1;
                        let mut e = 0;
                        while j < n && chars[j] == '=' {
                            e += 1;
                            j += 1;
                        }
                        if e == eq && chars.get(j) == Some(&']') {
                            i = j + 1;
                            break;
                        }
                    }
                    i += 1;
                }
                continue;
            }
        }

        // 标识符
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < n && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let mut j = i;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            if j < n && chars[j] == '(' {
                out.push((line, word));
            }
            continue;
        }

        i += 1;
    }
    out
}

// ───────────────────────── 场景/配置绑定校验 ─────────────────────────

/// 场景或配置中的一个脚本绑定节点。
#[derive(Clone, Debug)]
pub struct NodeBinding {
    /// 节点类型，如 `"Camera3D"` / `"Mesh"` / `"Player2D"`。
    pub kind: String,
    /// 节点名（错误文本用）。
    pub name: String,
    /// 绑定声明所在行（配置/场景文件）。
    pub line: u32,
}

impl NodeBinding {
    pub fn new(kind: impl Into<String>, name: impl Into<String>, line: u32) -> Self {
        NodeBinding {
            kind: kind.into(),
            name: name.into(),
            line,
        }
    }
}

// ───────────────────────── 注册表 ─────────────────────────

/// 后端注册表：按扩展名选择后端。
pub struct BackendRegistry {
    backends: Vec<Box<dyn ScriptBackend>>,
}

impl Default for BackendRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl BackendRegistry {
    pub fn new() -> Self {
        let mut r = BackendRegistry {
            backends: Vec::new(),
        };
        r.register(Box::new(BecfBackend));
        r.register(Box::new(LuaBackend));
        // 2026-12-09 第 12 轮：C# / Python 的注册改走各自模块的构造入口
        // （`csharp::backend()` / `pyhost::backend()`），实现落地时只改模块内部，
        // 不再动本文件；骨架阶段两个模块仍转发 StubBackend。
        r.register(crate::csharp::backend());
        r.register(crate::pyhost::backend());
        r
    }

    pub fn register(&mut self, backend: Box<dyn ScriptBackend>) {
        self.backends.push(backend);
    }

    /// 所有已注册扩展名（小写、无点）。
    pub fn extensions(&self) -> Vec<&'static str> {
        self.backends
            .iter()
            .flat_map(|b| b.info().extensions.iter().copied())
            .collect()
    }

    /// 按扩展名（可带前导点、大小写不敏感）取后端。
    pub fn for_extension(&self, ext: &str) -> Result<&dyn ScriptBackend, BackendError> {
        let ext = ext.trim_start_matches('.').to_ascii_lowercase();
        for b in &self.backends {
            if b.info().extensions.iter().any(|e| *e == ext) {
                return Ok(b.as_ref());
            }
        }
        Err(BackendError::UnknownExtension(ext))
    }

    /// 按扩展名编译源码。
    pub fn compile_for(
        &self,
        ext: &str,
        source: &str,
    ) -> Result<Box<dyn CompiledScript>, BackendError> {
        self.for_extension(ext)?.compile(source)
    }

    /// 按扩展名与真实文件路径编译源码（GAP-3）。
    ///
    /// 内部走 [`ScriptBackend::compile_named`]：未覆盖该方法的后端默认转发
    /// 到 [`ScriptBackend::compile`]，因此 `compile_for` 签名与既有行为不变。
    /// `path` 仅用于错误坐标/块名展示，不影响脚本语义。
    pub fn compile_named_for(
        &self,
        ext: &str,
        source: &str,
        path: &str,
    ) -> Result<Box<dyn CompiledScript>, BackendError> {
        self.for_extension(ext)?.compile_named(source, path)
    }

    /// 绑定校验：把场景/配置里的节点绑定与后端维度对照。
    ///
    /// 仅 2D 后端（当前为 Lua）绑定三维节点时返回 [`BackendError::Binding`]，
    /// 错误文本形如：
    /// `Lua 后端不支持 3D（room.scene:Camera3D_主相机 第 12 行）`。
    pub fn validate_bindings(
        &self,
        ext: &str,
        scene_or_file: &str,
        nodes: &[NodeBinding],
    ) -> Result<(), BackendError> {
        let backend = self.for_extension(ext)?;
        let info = backend.info();
        for node in nodes {
            let is_3d = is_3d_node_kind(&node.kind);
            // 以能力位 3d_node_api 为准（dimension 仅用于展示/兼容）。
            if is_3d && !info.caps.supports_3d() {
                return Err(BackendError::Binding(format!(
                    "{} 后端不支持 3D（{}:{} 第 {} 行）",
                    info.language, scene_or_file, node.name, node.line
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lua_binds_2d_node_ok() {
        let reg = BackendRegistry::new();
        let nodes = vec![NodeBinding::new("Player2D", "玩家", 3)];
        assert!(reg.validate_bindings("lua", "room.scene", &nodes).is_ok());
    }

    #[test]
    fn lua_binds_3d_node_rejected_with_name() {
        let reg = BackendRegistry::new();
        let nodes = vec![NodeBinding::new("Camera3D", "主相机", 12)];
        let err = reg
            .validate_bindings("lua", "room.scene", &nodes)
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Lua 后端不支持 3D"), "实际: {msg}");
        assert!(msg.contains("room.scene"), "应含场景名: {msg}");
        assert!(msg.contains("主相机"), "应含节点名: {msg}");
        assert!(msg.contains("12"), "应含行号: {msg}");
    }

    #[test]
    fn lua_source_3d_call_rejected_with_real_line() {
        let src = "-- 注释\nnode_move(1, 2)\nset_position3(1, 0, 0)\n";
        let err = check_lua_source(src).unwrap_err();
        let msg = err.to_string();
        match err {
            BackendError::Dim3Call {
                language,
                line,
                fn_name,
            } => {
                assert_eq!(language, "Lua");
                assert_eq!(line, 3, "行号应来自词法扫描，实际 {line}");
                assert_eq!(fn_name, "set_position3");
            }
            other => panic!("期望 Dim3Call，得到 {other}"),
        }
        assert!(msg.contains("第 3 行"));
    }

    #[test]
    fn python_binds_3d_rejected_and_2d_ok() {
        let reg = BackendRegistry::new();
        let bad = vec![NodeBinding::new("Mesh", "墙体", 5)];
        let err = reg
            .validate_bindings("py", "level.pybe", &bad)
            .unwrap_err();
        assert!(err.to_string().contains("Python 后端不支持 3D"));
        assert!(err.to_string().contains("墙体"));

        let ok = vec![NodeBinding::new("Player2D", "玩家", 1)];
        assert!(reg.validate_bindings("py", "hud.py", &ok).is_ok());
    }

    #[test]
    fn python_source_3d_call_rejected() {
        let src = "# 注释\nhealth = 10\nmodel_load(\"x\")\n";
        let err = check_dim3_calls("Python", src).unwrap_err();
        assert!(err.to_string().contains("Python 后端不支持 3D"));
        assert!(err.to_string().contains("第 3 行"));
        assert!(err.to_string().contains("model_load"));
    }

    #[test]
    fn capability_matrix_matches_requirements() {
        let reg = BackendRegistry::new();
        for ext in ["becf"] {
            let info = reg.for_extension(ext).unwrap().info();
            assert!(info.caps.supports_3d(), "{ext} 应有 3d_node_api");
            assert!(info.caps.has(Capabilities::AI_DECIDE));
            assert!(info.caps.has(Capabilities::NET));
        }
        // 2026-12-13：C# 反向宿主桥接通，两条通道：
        //  (a) P/Invoke 快路径：`csharp/bridge.rs` + mainstream.dll 导出
        //      `becf_cs_host_call`，SceneRuntime 的 EntityHost 函数可从 C# 事件调用；
        //  (b) 文件信箱同步桥：`csharp/hostcall.rs` + C# `BecfHost.Call`，
        //      单线程、每次 Dispatch 一个服务线程（Dispatch 返回前 join），
        //      不依赖 cdylib 导出，becf-script 单测可直接驱动。
        // 故 cs 恢复 3D 节点 API 与 UI 两个能力位；网络/配置/存档/AI 仍未接通。
        // 成熟度仍为 Experimental：信箱仅标量/JSON 数组参数、白名单函数，
        // 且 P/Invoke 快路径在未导出符号的进程里会明确返回错误而非崩溃。
        {
            let info = reg.for_extension("cs").unwrap().info();
            assert_eq!(info.maturity, Maturity::Experimental);
            assert!(info.executable);
            assert!(info.caps.supports_3d(), "反向桥已通，应声明 3d_node_api");
            assert!(info.caps.has(Capabilities::UI), "ui_* 宿主函数已可调用");
            assert!(!info.caps.has(Capabilities::NET), "网络未接通，不许谎报");
            assert!(!info.caps.has(Capabilities::SAVE), "存档未接通，不许谎报");
            assert!(!info.caps.has(Capabilities::AI_DECIDE), "AI 决策未接通，不许谎报");
            assert_eq!(info.dimension, Dimension::Dim3);
        }
        for ext in ["lua", "py"] {
            let info = reg.for_extension(ext).unwrap().info();
            assert!(!info.caps.supports_3d(), "{ext} 不应有 3d_node_api");
            for bit in [
                Capabilities::RENDER_2D,
                Capabilities::PHYSICS_2D,
                Capabilities::UI,
                Capabilities::NET,
                Capabilities::CONFIG,
                Capabilities::SAVE,
                Capabilities::AI_DECIDE,
            ] {
                assert!(info.caps.has(bit), "{ext} 缺能力位 {bit}");
            }
            assert_eq!(info.dimension, Dimension::Dim2);
        }
    }

    #[test]
    fn lua_3d_call_in_comment_and_string_ignored() {
        let src = "-- set_position3(1)\nlocal s = \"model_load(x)\"\nnode_move(1,2)\n";
        assert!(check_lua_source(src).is_ok());
    }

    #[test]
    fn becf_binds_3d_node_ok() {
        let reg = BackendRegistry::new();
        let nodes = vec![
            NodeBinding::new("Camera3D", "cam", 1),
            NodeBinding::new("Mesh", "m", 2),
        ];
        assert!(reg.validate_bindings("becf", "room.scene", &nodes).is_ok());
    }

    #[test]
    fn registry_extension_dispatch_and_unknown() {
        let reg = BackendRegistry::new();
        assert_eq!(reg.for_extension(".BECF").unwrap().info().id, "becf");
        assert_eq!(reg.for_extension("lua").unwrap().info().dimension, Dimension::Dim2);
        assert!(reg.for_extension("rs").is_err());
        assert!(reg.extensions().contains(&"py"));
    }

    #[test]
    fn python_backend_real_runtime_reports_line_and_never_panics() {
        // 真实 pyflow.dll 在位时，compile_for 会编译并执行顶层源码；
        // 未定义名字必须按 Python 语义返回带 `<python>:<行>` 的 Runtime。
        // 缺失 DLL 的 Unsupported 契约由 tests/e_py_missing.rs 用显式空路径覆盖。
        if let Err(error) = crate::pyhost::runtime_status() {
            panic!(
                "pyflow.dll 未 stage，请先跑 tools\\stage-pyflow.ps1；原始错误: {error}"
            );
        }

        let reg = BackendRegistry::new();
        match reg.compile_for("py", "anything") {
            Ok(_) => panic!("未定义名字 anything 不应编译执行成功"),
            Err(BackendError::Runtime(msg)) => {
                assert!(
                    msg.contains("<python>:1"),
                    "Python 运行期错误必须带真实脚本行号，实际：{msg}"
                );
            }
            Err(e) => panic!("Python 后端只允许带行号的 Runtime，实际返回 {e:?}"),
        }
    }

    #[test]
    fn becf_backend_event_call_works() {
        let reg = BackendRegistry::new();
        let mut script = reg
            .compile_for(
                "becf",
                "var score = 0;\non kill(n) { score = score + n; }\n",
            )
            .unwrap();
        assert!(script.has_event("kill"));
        struct NoHost;
        impl Host for NoHost {
            fn call(&mut self, _: &str, _: &[Value]) -> Value {
                Value::Nil
            }
        }
        let mut host = NoHost;
        script
            .call_event("kill", &[Value::Num(10.0)], &mut host)
            .unwrap();
        // 再调一次确认状态保留（VM 实例复用）。
        script
            .call_event("kill", &[Value::Num(5.0)], &mut host)
            .unwrap();
    }
}
