//! 能力注册表：编辑器 UI、配置持久化、运行时状态与自动体检的唯一真相源。
//!
//! 设计约束：
//! - 新增能力只允许在 [`CapabilityRegistry::default_registry`] 增加一条声明，
//!   面板控件由 schema 自动生成，不允许再手写一份平行 UI 清单。
//! - `available=false` 表示当前引擎/宿主还不能真正生效；UI 仍展示并持久化，
//!   但必须写明阻塞原因，不能为了好看谎报可用。
//! - `config_key` 使用点分路径映射到 `config/engine.becfcfg`；例如
//!   `render.ao.strength` 对应 JSON `render.ao.strength`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use becf_json::Json;

/// 稳定能力 ID，例如 `render.ao`。
pub type CapabilityId = String;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityCategory {
    Render,
    Light,
    Shadow,
    Texture,
    Audio,
    Ui,
    Script,
    Other,
}

impl CapabilityCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            CapabilityCategory::Render => "render",
            CapabilityCategory::Light => "light",
            CapabilityCategory::Shadow => "shadow",
            CapabilityCategory::Texture => "texture",
            CapabilityCategory::Audio => "audio",
            CapabilityCategory::Ui => "ui",
            CapabilityCategory::Script => "script",
            CapabilityCategory::Other => "other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyMode {
    /// 改完即可在当前帧/下一帧生效。
    Immediate,
    /// 必须重启进程或重新加载场景/后端。
    NeedsReload,
}

impl ApplyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ApplyMode::Immediate => "即时",
            ApplyMode::NeedsReload => "需重载",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ParamKind {
    Bool,
    Enum(Vec<String>),
    F32 { min: f32, max: f32, step: f32 },
    Int { min: i64, max: i64, step: i64 },
    Color,
}

impl ParamKind {
    pub fn validate(&self, value: &ParamValue) -> Result<(), String> {
        match (self, value) {
            (ParamKind::Bool, ParamValue::Bool(_)) => Ok(()),
            (ParamKind::Enum(options), ParamValue::Str(s)) => {
                if options.iter().any(|o| o == s) {
                    Ok(())
                } else {
                    Err(format!("枚举值 {s:?} 不在 {options:?} 中"))
                }
            }
            (ParamKind::F32 { min, max, step }, ParamValue::F32(v)) => {
                if !v.is_finite() {
                    Err("数值必须有限".into())
                } else if v < min || v > max {
                    Err(format!("数值 {v} 超出 [{min}, {max}]"))
                } else if *step <= 0.0 {
                    Err("F32 step 必须为正数".into())
                } else {
                    Ok(())
                }
            }
            (ParamKind::Int { min, max, step }, ParamValue::Int(v)) => {
                if v < min || v > max {
                    Err(format!("整数 {v} 超出 [{min}, {max}]"))
                } else if *step <= 0 {
                    Err("Int step 必须为正数".into())
                } else {
                    Ok(())
                }
            }
            (ParamKind::Color, ParamValue::Color(_)) => Ok(()),
            _ => Err(format!("参数类型不匹配：期望 {self:?}，实际 {value:?}")),
        }
    }

    pub fn matches_value(&self, value: &ParamValue) -> bool {
        self.validate(value).is_ok()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ParamValue {
    Bool(bool),
    F32(f32),
    Int(i64),
    Str(String),
    Color(u32),
}

impl ParamValue {
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            ParamValue::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_f32(&self) -> Option<f32> {
        match self {
            ParamValue::F32(v) => Some(*v),
            ParamValue::Int(v) => Some(*v as f32),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            ParamValue::Int(v) => Some(*v),
            ParamValue::F32(v) if v.fract() == 0.0 => Some(*v as i64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            ParamValue::Str(v) => Some(v),
            _ => None,
        }
    }

    pub fn to_json(&self) -> Json {
        match self {
            ParamValue::Bool(v) => Json::Bool(*v),
            ParamValue::F32(v) => Json::Num(*v as f64),
            ParamValue::Int(v) => Json::Num(*v as f64),
            ParamValue::Str(v) => Json::Str(v.clone()),
            ParamValue::Color(c) => Json::Str(format!("#{c:06X}")),
        }
    }

    pub fn from_json(json: &Json) -> Option<Self> {
        match json {
            Json::Bool(v) => Some(ParamValue::Bool(*v)),
            Json::Num(v) => {
                if v.fract() == 0.0 && *v >= i64::MIN as f64 && *v <= i64::MAX as f64 {
                    Some(ParamValue::Int(*v as i64))
                } else {
                    Some(ParamValue::F32(*v as f32))
                }
            }
            Json::Str(s) => {
                if let Some(c) = parse_hex_color(s) {
                    Some(ParamValue::Color(c))
                } else {
                    Some(ParamValue::Str(s.clone()))
                }
            }
            _ => None,
        }
    }

    pub fn display(&self) -> String {
        match self {
            ParamValue::Bool(v) => if *v { "开" } else { "关" }.to_string(),
            ParamValue::F32(v) => format!("{v:.2}"),
            ParamValue::Int(v) => v.to_string(),
            ParamValue::Str(v) => v.clone(),
            ParamValue::Color(c) => format!("#{c:06X}"),
        }
    }
}

fn parse_hex_color(s: &str) -> Option<u32> {
    let s = s.strip_prefix('#').unwrap_or(s);
    if s.len() != 6 {
        return None;
    }
    u32::from_str_radix(s, 16).ok()
}

#[derive(Clone, Debug)]
pub struct ParamSchema {
    pub key: String,
    pub label: String,
    pub kind: ParamKind,
    pub default: ParamValue,
    /// 点分配置路径，例如 `render.ao.strength`。
    pub config_key: Option<String>,
    /// 场景行式格式中的 `option` 键；当前初始条目均走 config。
    pub scene_key: Option<String>,
    pub description: Option<String>,
}

impl ParamSchema {
    pub fn new(
        key: impl Into<String>,
        label: impl Into<String>,
        kind: ParamKind,
        default: ParamValue,
        config_key: Option<&str>,
    ) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            kind,
            default,
            config_key: config_key.map(str::to_string),
            scene_key: None,
            description: None,
        }
    }

    pub fn with_scene_key(mut self, key: &str) -> Self {
        self.scene_key = Some(key.to_string());
        self
    }

    pub fn with_description(mut self, desc: &str) -> Self {
        self.description = Some(desc.to_string());
        self
    }
}

#[derive(Clone, Debug)]
pub struct Capability {
    pub id: CapabilityId,
    pub name: String,
    pub category: CapabilityCategory,
    pub params: Vec<ParamSchema>,
    /// 当前引擎/宿主是否已真正接线。false 时 UI 禁用并显示 note。
    pub available: bool,
    pub availability_note: String,
    /// 依赖的模块、后端或游戏侧注入点。
    pub deps: Vec<String>,
    pub apply: ApplyMode,
}

impl Capability {
    pub fn new(
        id: &str,
        name: &str,
        category: CapabilityCategory,
        apply: ApplyMode,
        available: bool,
        availability_note: &str,
        deps: &[&str],
        params: Vec<ParamSchema>,
    ) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            category,
            params,
            available,
            availability_note: availability_note.to_string(),
            deps: deps.iter().map(|s| s.to_string()).collect(),
            apply,
        }
    }

    pub fn param(&self, key: &str) -> Option<&ParamSchema> {
        self.params.iter().find(|p| p.key == key)
    }
}

#[derive(Clone, Debug, Default)]
pub struct CapabilityRegistry {
    pub caps: Vec<Capability>,
}

impl CapabilityRegistry {
    pub fn new(caps: Vec<Capability>) -> Self {
        Self { caps }
    }

    pub fn get(&self, id: &str) -> Option<&Capability> {
        self.caps.iter().find(|c| c.id == id)
    }

    /// 初始注册表。
    ///
    /// 真实性原则：
    /// - `render.backend` 已由 `becf-core::raster_ext` 与 App 启动流程接线；
    /// - AO/toon/纹理过滤在 `becf-engine::dynworld` 有算法，但引擎尚未通过
    ///   `Game` trait/配置注入运行时，因此这里不把“有算法”谎报成“面板已生效”；
    /// - 阴影/曝光/泛光/FXAA/后处理/统计覆盖层当前没有完整运行时链路。
    pub fn default_registry() -> Self {
        let render = CapabilityCategory::Render;
        let unavailable_gpu_pipeline = "需 GPU 场景管线（网格/后处理）接入；当前 becf 软件光栅仅承担 2D/HUD/无 GPU 回退";

        let caps = vec![
            Capability::new(
                "render.backend",
                "渲染后端",
                render,
                ApplyMode::NeedsReload,
                true,
                &format!(
                    "gl 为当前默认后端（稳定兼容）；vk 为实验后端，已可显式选择，gl_probe 六项断言全过且角色帧与 GL 对齐前不作默认；\
                     rust/cpp 为无 GPU 兜底。切换后需重启进程生效（NeedsReload）；环境变量 BECF_RENDER_BACKEND 可临时覆盖（优先级高于配置文件）。\
                     选 vk 失败会自动回退并在状态区显示原因（回退原因原样展示）。"
                ),
                &[
                    "becf-core::raster_ext",
                    "becf-gpu",
                    "renderflow.dll",
                    "mainstream",
                    "config/engine.becfcfg:render.render_backend",
                ],
                vec![ParamSchema::new(
                    "backend",
                    "后端",
                    ParamKind::Enum(vec![
                        "vk".into(),
                        "gl".into(),
                        "rust".into(),
                        "cpp".into(),
                    ]),
                    ParamValue::Str("gl".into()),
                    Some("render.render_backend"),
                )
                .with_description(&format!(
                    "gl 为当前默认（稳定兼容）；vk 为实验后端，已可显式选择，gl_probe 六项断言全过且角色帧与 GL 对齐前不作默认；\
                     rust/cpp 为无 GPU 兜底；切换后需重启（NeedsReload），环境变量 BECF_RENDER_BACKEND 可临时覆盖。\
                     选 vk 失败会自动回退并在状态区显示原因。"
                ))],
            ),
            // 第四轮收口（2026-12-16 深夜）：render.ao 已落地真实实现（不再 available=false）。
// 实现在 becf-gpu::scene_ocean（Ocean 后端 AO 后处理）+ becf-gpu::scene_gl（网格通道 AO 后处理），
// 参数经 OceanParams::ao / SceneGl::set_ao 每帧从 render.ao.enabled/strength 同步。
Capability::new(
                "render.ao",
                "环境光遮蔽",
                render,
                ApplyMode::Immediate,
                true,
                "已接线（GPU 场景通道 AO 后处理，屏幕空间半球采样）：\
                 Ocean 后端（scene_ocean.rs，海岸场景 / 挂 Sky·Water·ProceduralMesh 组件的场景）从主帧深度纹理重建\
                 视图空间位置与法线，16 tap 黄金角螺旋半球采样（半径 4.0 m、遮蔽增益 2.8，半分辨率 AO + 全分辨率合成，\
                 线性空间 color×mix(1, ao, strength)）；scene_gl 网格通道（其他 3D 模型场景）在主帧 resolve 后做同一套\
                 深度重建 AO（半分辨率 raw + 全分辨率合成）。面板值 render.ao.enabled / render.ao.strength 每帧经\
                 becf_gpu::set_ao_cap 同步（即时生效）；环境变量 BECF_AO=0/off 可临时关（BECF_AO=0.5 临时指定强度）。\
                 默认开、strength=1.0。证据：docs/3d/evidence/render-ao-surface-20261216.md。",
                &[
                    "becf-gpu::scene_ocean::AoParams / ao_fs / ao_comp_fs",
                    "becf-gpu::scene_gl::set_ao",
                    "becf-gpu::set_ao_cap",
                    "becf-engine::scene_gpu::ocean_params (effective_ao_cfg)",
                    "becf-engine::caps::apply_runtime_overrides",
                    "config/engine.becfcfg:render.ao.enabled / render.ao.strength",
                ],
                vec![
                    ParamSchema::new(
                        "enabled",
                        "启用 AO",
                        ParamKind::Bool,
                        ParamValue::Bool(true),
                        Some("render.ao.enabled"),
                    ),
                    ParamSchema::new(
                        "strength",
                        "AO 强度",
                        ParamKind::F32 { min: 0.0, max: 1.0, step: 0.05 },
                        ParamValue::F32(1.0),
                        Some("render.ao.strength"),
                    ),
                ],
            ),
            Capability::new(
                "render.toon_bands",
                "Toon 色阶",
                render,
                ApplyMode::Immediate,
                false,
                "becf-engine::dynworld 已有 4 阶 ramp，但尚未由引擎配置/面板驱动；F 线接线后即时生效。",
                &["becf-engine::dynworld::shade", "Game 渲染参数注入"],
                vec![ParamSchema::new(
                    "bands",
                    "色阶数",
                    ParamKind::Int { min: 2, max: 8, step: 1 },
                    ParamValue::Int(4),
                    Some("render.toon_bands"),
                )],
            ),
            // 第四轮收口（2026-12-16 深夜）：render.surface 已落地真实实现（不再 available=false）。
            // 实现在 becf-engine::surfaces（程序化调制表）+ becf-gpu::scene_gl 片元着色器（世界空间三平面程序化纹理）。
            Capability::new(
                "render.surface",
                "程序化表面（木纹/墙面/布绒）",
                render,
                ApplyMode::Immediate,
                true,
                "已接线（scene_gl 网格通道片元着色器程序化反照率调制）：按网格资源名（MeshRef.volume/segment，如 wood_crate / plaster_wall / cloth_cushion）归类 surface_kind\
                 （wood：木纹 年轮+条纹；plaster：墙面 低频斑驳+细孔；cloth：布绒 经纬编织+绒点），\
                 在片元着色器里按世界坐标三平面采样程序化花纹并乘到 albedo（约 0.72–1.15 倍，不依赖 UV、无贴图也生效；\
                 有 albedo 贴图的部件同样叠加）。面板值 render.surface.enabled 每帧经 becf_gpu::set_surface_cap 同步（即时生效）；\
                 环境变量 BECF_SURFACE=0/off 可临时关。未能归类的模型（不含木/墙/布词根）不做调制。\
                 仅 scene_gl 网格通道生效；Ocean 后端（沙滩/礁石/棕榈）不适用。\
                 证据：docs/3d/evidence/render-ao-surface-20261216.md。",
                &[
                    "becf-engine::surfaces::surface_kind_of_mesh / surface_kind_of",
                    "becf-gpu::scene_gl (FS_SRC surface_mod / u_surface_kind)",
                    "becf-gpu::set_surface_cap",
                    "becf-engine::caps::apply_runtime_overrides",
                    "config/engine.becfcfg:render.surface.enabled",
                ],
                vec![ParamSchema::new(
                    "enabled",
                    "启用程序化表面",
                    ParamKind::Bool,
                    ParamValue::Bool(true),
                    Some("render.surface.enabled"),
                )],
            ),
            Capability::new(
                "render.shadow",
                "阴影质量",
                CapabilityCategory::Shadow,
                ApplyMode::NeedsReload,
                true,
                "3D 视图（Scene/Game/Play 的 GPU 场景通道）走方向光阴影贴图（scene_gl::render_shadow_maps，每帧一次；low=1024 / mid=2048 / high=4096，PCF 软边），太阳方向取场景里第一盏 cast_shadow 的方向光，实体 Mesh/Light 的 cast_shadow 决定是否投射。第三轮复验：Scene 视图也已走 GPU 场景通道（有阴影）；运行 A/B（m_d_tex：默认 vs BECF_SHADOW_QUALITY=off）`[frame-gl] passes=2→1`、视口像素差 17.6%。优先级：环境变量 BECF_SHADOW_QUALITY > 本项配置 > 默认 mid；本项配置每帧同步到渲染器（idempotent），改完即生效。",
                &[
                    "becf-gpu::scene_gl::set_shadow_quality",
                    "becf-gpu::scene_gl::render_shadow_maps",
                    "becf-engine::scene_gpu::GpuSceneRenderer",
                    "becf-engine::editor_render::EditorSceneRenderer::try_gpu_scene",
                    "becf-engine::config::EngineConfig::shadow_enabled",
                ],
                vec![ParamSchema::new(
                    "quality",
                    "质量",
                    ParamKind::Enum(vec![
                        "off".into(),
                        "low".into(),
                        "mid".into(),
                        "high".into(),
                    ]),
                    ParamValue::Str("low".into()),
                    Some("render.shadow"),
                )],
            ),
            Capability::new(
                "render.tex_filter",
                "纹理过滤",
                CapabilityCategory::Texture,
                ApplyMode::Immediate,
                true,
                "能力面板值写 render.tex_filter 并即时同步 GPU 采样器（nearest/linear）：gl_fixed（2D/HUD 贴图）走全局覆盖、scene_gl（GPU 场景 albedo）按覆盖重设 min/mag filter；未配置跟随纹理自身 filter。",
                &[
                    "becf_gpu::set_tex_filter_override",
                    "becf_gpu::gl_fixed::FixedGl::sync_tex_filter_override",
                    "becf_gpu::scene_gl::SceneGl::sync_tex_filter_override",
                ],
                vec![ParamSchema::new(
                    "filter",
                    "过滤方式",
                    ParamKind::Enum(vec!["nearest".into(), "linear".into()]),
                    // 默认 linear = 放行前引擎的实际行为（改前默认 nearest 但无消费方）。
                    ParamValue::Str("linear".into()),
                    Some("render.tex_filter"),
                )],
            ),
            Capability::new(
                "render.exposure",
                "曝光",
                render,
                ApplyMode::Immediate,
                false,
                unavailable_gpu_pipeline,
                &["GPU 场景管线"],
                vec![ParamSchema::new(
                    "value",
                    "曝光",
                    ParamKind::F32 { min: 0.2, max: 3.0, step: 0.05 },
                    ParamValue::F32(1.0),
                    Some("render.exposure"),
                )],
            ),
            Capability::new(
                "render.bloom",
                "泛光",
                render,
                ApplyMode::Immediate,
                false,
                unavailable_gpu_pipeline,
                &["GPU 场景管线"],
                vec![
                    ParamSchema::new(
                        "enabled",
                        "启用泛光",
                        ParamKind::Bool,
                        ParamValue::Bool(false),
                        Some("render.bloom.enabled"),
                    ),
                    ParamSchema::new(
                        "strength",
                        "泛光强度",
                        ParamKind::F32 { min: 0.0, max: 2.0, step: 0.05 },
                        ParamValue::F32(0.6),
                        Some("render.bloom.strength"),
                    ),
                ],
            ),
            Capability::new(
                "render.fxaa",
                "FXAA 抗锯齿",
                render,
                ApplyMode::Immediate,
                false,
                unavailable_gpu_pipeline,
                &["GPU 场景管线"],
                vec![ParamSchema::new(
                    "enabled",
                    "启用 FXAA",
                    ParamKind::Bool,
                    ParamValue::Bool(false),
                    Some("render.fxaa"),
                )],
            ),
            Capability::new(
                "render.post",
                "后处理总开关",
                render,
                ApplyMode::Immediate,
                false,
                "当前没有统一后处理管线；FXAA/泛光/色调映射等能力接线后由此总开关控制。",
                &["GPU 场景管线"],
                vec![ParamSchema::new(
                    "enabled",
                    "启用后处理",
                    ParamKind::Bool,
                    ParamValue::Bool(true),
                    Some("render.post.enabled"),
                )],
            ),
            Capability::new(
                "render.stats_overlay",
                "渲染统计覆盖层",
                render,
                ApplyMode::Immediate,
                true,
                "编辑器视口左上角实时统计覆盖层（fps / 后端 / draw calls / tris / gpu µs）；面板勾选写 render.stats_overlay.enabled，BECF_RENDER_STATS=1 仍可强制开启。",
                &[
                    "editor.rs::stats_overlay_enabled_for",
                    "editor.rs::stats_overlay_lines",
                    "App::report_render_stats",
                ],
                vec![ParamSchema::new(
                    "enabled",
                    "显示统计",
                    ParamKind::Bool,
                    ParamValue::Bool(false),
                    Some("render.stats_overlay"),
                )],
            ),
            // 既有 config 键也登记，避免“配置里有、注册表不知道”。
            Capability::new(
                "render.scale",
                "渲染缩放",
                render,
                ApplyMode::NeedsReload,
                false,
                "engine 配置可读取 scale，但引擎窗口/帧缓冲当前按 DPI 与窗口尺寸处理，尚未应用该渲染分辨率缩放。",
                &["becf-engine::config::EngineConfig::render_scale"],
                vec![ParamSchema::new(
                    "scale",
                    "缩放",
                    ParamKind::F32 { min: 0.5, max: 2.0, step: 0.05 },
                    ParamValue::F32(1.0),
                    Some("render.scale"),
                )],
            ),
            Capability::new(
                "render.fps_cap",
                "帧率上限",
                render,
                ApplyMode::NeedsReload,
                false,
                "engine 配置可读取 fps_cap，但 App 主循环当前使用固定等待，尚未按该值限帧。",
                &["becf-engine::config::EngineConfig::fps_cap"],
                vec![ParamSchema::new(
                    "fps",
                    "FPS",
                    ParamKind::Int { min: 15, max: 240, step: 1 },
                    ParamValue::Int(60),
                    Some("render.fps_cap"),
                )],
            ),
            Capability::new(
                "render.legacy_shadows",
                "旧版阴影开关",
                CapabilityCategory::Shadow,
                ApplyMode::Immediate,
                false,
                "旧 render.shadows 布尔键已被 engine 配置读取，但没有真实 CSM/阴影渲染；新质量档见 render.shadow。",
                &["becf-engine::config::EngineConfig::shadows"],
                vec![ParamSchema::new(
                    "enabled",
                    "shadows",
                    ParamKind::Bool,
                    ParamValue::Bool(false),
                    Some("render.shadows"),
                )],
            ),
            Capability::new(
                "render.aa",
                "旧版抗锯齿开关",
                render,
                ApplyMode::Immediate,
                false,
                "旧 render.aa 布尔键已被 engine 配置读取，但软件光栅没有 MSAA/FXAA 实现。",
                &["becf-engine::config::EngineConfig::aa"],
                vec![ParamSchema::new(
                    "enabled",
                    "aa",
                    ParamKind::Bool,
                    ParamValue::Bool(false),
                    Some("render.aa"),
                )],
            ),
            // 运行时模型绘制（2026-12-09 第 5.7 轮）：draw_world 已接 MFP1 静态网格，
            // 几何/贴图全部来自 .bf 段，与 BECF 图元共用深度缓冲。仅绑定姿态（T-pose），
            // 不做蒙皮/动画；光照为固定方向平面漫反射，无阴影/AO/PBR。
            Capability::new(
                "model.draw",
                "场景模型绘制（MFP 网格+贴图）",
                render,
                ApplyMode::NeedsReload,
                true,
                "becf-engine draw_world 经 becf-assets::runtime_model 读取场景 model 卷#段：节点 pos/yaw/scale（含父级链）变换、透视投影、逐三角深度测试与 UV 采样；缺贴图用品红占位并记错误日志。状态栏显示三角数/贴图数/帧耗时。仅 T-pose，未蒙皮、idle 未播；无阴影/AO/PBR。",
                &[
                    "becf-assets::runtime_model",
                    "becf-engine::model_runtime",
                    "becf-core::framebuffer::tri_world_uv",
                ],
                vec![ParamSchema::new(
                    "enabled",
                    "显示模型",
                    ParamKind::Bool,
                    ParamValue::Bool(true),
                    Some("model.draw.enabled"),
                )
                .with_description("关闭后 draw_world 不绘制场景 MFP 模型（状态栏三角数归零）；NeedsReload，重新进入场景/重启生效。")],
            ),
            // 2026-12-09 第 5 轮：CPU 蒙皮与动画播放成为真能力。
            // char_akari 本体 0 animations（119 关节），idle 来自同 VRoid 骨架的共享
            // 动画库 anim_ual.glb（Idle_Loop 等，骨名 52/52 命中），经 bakerig 烘焙为
            // SKN1/ANM1 段；becf-engine::skinning 做层级矩阵→姿态采样→4 权重变形。
            // 无 SKN 段或关闭开关时回退绑定姿态，绝不伪造动作。
            Capability::new(
                "model.skinning",
                "骨骼蒙皮（CPU 4 权重）",
                render,
                ApplyMode::NeedsReload,
                true,
                "becf-assets 解析 GLB skin/joints/inverseBindMatrices 与节点 TRS 为 SKN1 段；becf-engine::skinning 每帧求关节全局矩阵、M=G·IBM 并对顶点做 4 权重线性混合。char_akari 119 关节；[蒙皮] 日志输出 joints/skin_ms/t。无骨架段时自动回退绑定姿态（T-pose），不谎报。",
                &[
                    "becf-assets::rig (SKN1)",
                    "becf-assets::import::glb parse_glb_rig",
                    "becf-engine::skinning::pose_globals/skin_matrices/deform_positions",
                    "char_akari.glb skin=1 joints=119 IBM=119",
                ],
                vec![ParamSchema::new(
                    "enabled",
                    "启用蒙皮",
                    ParamKind::Bool,
                    ParamValue::Bool(true),
                    Some("model.skinning.enabled"),
                )
                .with_description("关闭或卷内无 SKN1 段时，角色以绑定姿态静态渲染；开启且有骨架时逐帧 CPU 蒙皮。NeedsReload。")],
            ),
            Capability::new(
                "model.animation",
                "骨骼动画播放（clip 循环）",
                render,
                ApplyMode::NeedsReload,
                true,
                "ANM1 段承载关键帧（LINEAR/STEP，T/R/S）；播放状态机按 clip 时长循环、支持暂停/速度/选 clip。char_akari 本体无动画片段，Idle_Loop/Walk_Loop 来自同骨架 anim_ual.glb（按骨名重映射，非程序化假动作）。剪辑缺失时回退绑定姿态并在加载日志列出可用剪辑。",
                &[
                    "becf-assets::rig (ANM1)",
                    "becf-assets::import::glb parse_glb_clips_mapped",
                    "becf-engine::model_runtime 播放时钟/[蒙皮] 日志",
                    "anim_ual.glb Idle_Loop@2.5s / Walk_Loop@1.333s",
                ],
                vec![
                    ParamSchema::new(
                        "enabled",
                        "启用动画",
                        ParamKind::Bool,
                        ParamValue::Bool(true),
                        Some("model.animation.enabled"),
                    )
                    .with_description("关闭后停在绑定姿态；开启后按所选 clip 循环播放。NeedsReload。"),
                    ParamSchema::new(
                        "playing",
                        "播放/暂停",
                        ParamKind::Bool,
                        ParamValue::Bool(true),
                        Some("model.animation.playing"),
                    )
                    .with_description("false=暂停在当前时间 t；true=继续推进。"),
                    ParamSchema::new(
                        "clip",
                        "剪辑",
                        ParamKind::Enum(vec![
                            "Idle_Loop".to_string(),
                            "Walk_Loop".to_string(),
                        ]),
                        ParamValue::Str("Idle_Loop".to_string()),
                        Some("model.animation.clip"),
                    )
                    .with_description("选择已烘焙进卷的剪辑；切换后时间归零。"),
                    ParamSchema::new(
                        "speed",
                        "播放速度",
                        ParamKind::F32 { min: 0.0, max: 3.0, step: 0.1 },
                        ParamValue::F32(1.0),
                        Some("model.animation.speed"),
                    )
                    .with_description("0=静止，1=原速，最大 3x。"),
                ],
            ),
        ];

        Self { caps }
    }
}

/// 运行时实际状态。注意：这里来自 App/帧缓冲，而不是配置意图。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderRuntimeStatus {
    pub requested_backend: String,
    pub active_backend: String,
    pub fallback: bool,
    pub fallback_reason: Option<String>,
    pub csm_active: bool,
    pub csm_note: String,
    pub stats_overlay: bool,
}

impl RenderRuntimeStatus {
    pub fn backend_summary(&self) -> String {
        if self.fallback {
            format!(
                "{}（请求 {}，已回退）",
                self.active_backend, self.requested_backend
            )
        } else {
            format!("{}（请求 {}）", self.active_backend, self.requested_backend)
        }
    }
}

/// 点分 JSON 配置读写。只修改指定路径，保留其它键与数组结构。
#[derive(Clone, Debug)]
pub struct ConfigStore {
    path: Option<PathBuf>,
    root: Json,
    exists: bool,
    pub load_error: Option<String>,
}

impl ConfigStore {
    pub fn in_memory() -> Self {
        Self {
            path: None,
            root: Json::Obj(Vec::new()),
            exists: false,
            load_error: None,
        }
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("读取配置 {} 失败：{e}", path.display()))?;
        let root = becf_json::parse(&text)
            .map_err(|e| format!("解析配置 {} 失败：{e}", path.display()))?;
        if !matches!(root, Json::Obj(_)) {
            return Err(format!("配置 {} 根节点必须是对象", path.display()));
        }
        Ok(Self {
            path: Some(path),
            root,
            exists: true,
            load_error: None,
        })
    }

    pub fn load_or_empty(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        match Self::load(&path) {
            Ok(mut store) => {
                store.exists = true;
                store
            }
            Err(e) => Self {
                path: Some(path),
                root: Json::Obj(Vec::new()),
                exists: false,
                load_error: Some(e),
            },
        }
    }

    /// 按环境变量、cwd、exe 目录发现 `config/engine.becfcfg`。
    pub fn discover() -> Self {
        if let Ok(env_path) = std::env::var("BECF_CONFIG_PATH") {
            if !env_path.trim().is_empty() {
                return Self::load_or_empty(PathBuf::from(env_path));
            }
        }

        let mut candidates = Vec::new();
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd.join("config").join("engine.becfcfg"));
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("config").join("engine.becfcfg"));
            }
        }

        for path in candidates {
            if path.is_file() {
                return Self::load_or_empty(path);
            }
        }

        let fallback = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("config")
            .join("engine.becfcfg");
        Self {
            path: Some(fallback),
            root: Json::Obj(Vec::new()),
            exists: false,
            load_error: None,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn exists(&self) -> bool {
        self.exists
    }

    pub fn get_dotted(&self, key: &str) -> Option<&Json> {
        let mut current = &self.root;
        for part in key.split('.') {
            current = current.get(part)?;
        }
        Some(current)
    }

    pub fn set_dotted(&mut self, key: &str, value: Json) -> Result<(), String> {
        let parts: Vec<&str> = key.split('.').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            return Err("配置键不能为空".into());
        }
        set_json_path(&mut self.root, &parts, value)
    }

    pub fn remove_dotted(&mut self, key: &str) -> Result<(), String> {
        let parts: Vec<&str> = key.split('.').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            return Err("配置键不能为空".into());
        }
        remove_json_path(&mut self.root, &parts)
    }

    pub fn save(&mut self) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Err("未配置持久化路径（内存模式）".into());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建配置目录 {} 失败：{e}", parent.display()))?;
        }
        std::fs::write(path, self.root.dump_pretty())
            .map_err(|e| format!("写入配置 {} 失败：{e}", path.display()))?;
        self.exists = true;
        Ok(())
    }
}

fn set_json_path(root: &mut Json, parts: &[&str], value: Json) -> Result<(), String> {
    if parts.len() == 1 {
        if let Json::Obj(kv) = root {
            if let Some(slot) = kv.iter_mut().find(|(k, _)| k == parts[0]) {
                slot.1 = value;
            } else {
                kv.push((parts[0].to_string(), value));
            }
            return Ok(());
        }
        return Err("配置中间节点不是对象".into());
    }

    if !matches!(root, Json::Obj(_)) {
        *root = Json::Obj(Vec::new());
    }
    let Json::Obj(kv) = root else {
        unreachable!()
    };
    let key = parts[0];
    let next = if let Some(pos) = kv.iter().position(|(k, _)| k == key) {
        &mut kv[pos].1
    } else {
        kv.push((key.to_string(), Json::Obj(Vec::new())));
        let pos = kv.len() - 1;
        &mut kv[pos].1
    };
    set_json_path(next, &parts[1..], value)
}

fn remove_json_path(root: &mut Json, parts: &[&str]) -> Result<(), String> {
    if parts.is_empty() {
        return Ok(());
    }
    let Json::Obj(kv) = root else {
        return Ok(());
    };
    let Some(pos) = kv.iter().position(|(k, _)| k == parts[0]) else {
        return Ok(());
    };
    if parts.len() == 1 {
        kv.remove(pos);
        return Ok(());
    }
    remove_json_path(&mut kv[pos].1, &parts[1..])
}

/// 能力参数当前值。键格式为 `<capability_id>.<param_key>`。
#[derive(Clone, Debug)]
pub struct CapabilityState {
    values: BTreeMap<String, ParamValue>,
    config: ConfigStore,
    pub warnings: Vec<String>,
}

/// 第三轮收口：`render.shadow` 面板值（配置文件里显式写的 `render.shadow` 字符串）→
/// 阴影档位字符串。未显式配置时返回 `None`（由引擎默认：env `BECF_SHADOW_QUALITY` 或 mid）。
pub fn render_shadow_quality_config(state: &CapabilityState) -> Option<String> {
    state
        .config
        .get_dotted("render.shadow")
        .and_then(|j| j.as_str())
        .map(|s| s.to_string())
}

/// 第四轮收口：`render.ao` 面板值 → `(enabled, strength)`（缺省 = 注册表默认 true / 1.0）。
pub fn render_ao_runtime(state: &CapabilityState) -> (bool, f32) {
    let enabled = state
        .get("render.ao", "enabled")
        .map(|v| matches!(v, ParamValue::Bool(true)))
        .unwrap_or(true);
    let strength = state
        .get("render.ao", "strength")
        .and_then(|v| match v {
            ParamValue::F32(x) => Some(*x),
            _ => None,
        })
        .unwrap_or(1.0);
    (enabled, if strength.is_nan() { 0.0 } else { strength.clamp(0.0, 1.0) })
}

/// 第四轮收口：`render.surface.enabled` 面板值 → bool（缺省 true）。
pub fn render_surface_runtime(state: &CapabilityState) -> bool {
    state
        .get("render.surface", "enabled")
        .map(|v| matches!(v, ParamValue::Bool(true)))
        .unwrap_or(true)
}

/// 把「可即时生效」的渲染能力配置应用到 GPU 运行时。
///
/// 目前覆盖：
/// * `render.tex_filter` → `becf_gpu::set_tex_filter_override`
/// * `render.ao.enabled / render.ao.strength` → `becf_gpu::set_ao_cap`（Ocean/scene_gl 的 AO 后处理每帧读）
/// * `render.surface.enabled` → `becf_gpu::set_surface_cap`（scene_gl 片元着色器程序化表面开关）
/// 编辑器每帧 UI 与启动时调用（幂等，纯比较）。
pub fn apply_runtime_overrides(state: &CapabilityState) {
    let tf = state.get("render.tex_filter", "filter").and_then(|v| match v {
        ParamValue::Str(s) => Some(s.as_str()),
        _ => None,
    });
    becf_gpu::set_tex_filter_override(becf_gpu::tex_filter_override_from_cap_str(tf));
    let (ao_en, ao_strength) = render_ao_runtime(state);
    becf_gpu::set_ao_cap(ao_en, ao_strength);
    becf_gpu::set_surface_cap(render_surface_runtime(state));
}

impl CapabilityState {
    pub fn in_memory(registry: &CapabilityRegistry) -> Self {
        Self::new(registry, ConfigStore::in_memory())
    }

    pub fn discover(registry: &CapabilityRegistry) -> Self {
        Self::new(registry, ConfigStore::discover())
    }

    pub fn new(registry: &CapabilityRegistry, config: ConfigStore) -> Self {
        let mut values = BTreeMap::new();
        let mut warnings = Vec::new();

        for cap in &registry.caps {
            for param in &cap.params {
                let id = param_control_id(&cap.id, &param.key);
                let mut value = param.default.clone();

                if let Some(config_key) = &param.config_key {
                    match config.get_dotted(config_key) {
                        Some(json) => match ParamValue::from_json(json) {
                            Some(parsed) if param.kind.matches_value(&parsed) => {
                                value = parsed;
                            }
                            Some(parsed) => {
                                warnings.push(format!(
                                    "配置 {config_key} 类型不匹配（{parsed:?}），使用默认值"
                                ));
                            }
                            None => {
                                warnings.push(format!(
                                    "配置 {config_key} 无法解析，使用默认值"
                                ));
                            }
                        },
                        None => {}
                    }
                }

                values.insert(id, value);
            }
        }

        if let Some(err) = &config.load_error {
            warnings.push(err.clone());
        }

        Self {
            values,
            config,
            warnings,
        }
    }

    pub fn get(&self, cap_id: &str, param_key: &str) -> Option<&ParamValue> {
        self.values.get(&param_control_id(cap_id, param_key))
    }

    pub fn set(
        &mut self,
        cap: &Capability,
        param: &ParamSchema,
        value: ParamValue,
    ) -> Result<(), String> {
        param.kind.validate(&value)?;
        let id = param_control_id(&cap.id, &param.key);

        if let Some(config_key) = &param.config_key {
            let previous = self.config.get_dotted(config_key).cloned();
            self.config.set_dotted(config_key, value.to_json())?;
            if let Err(e) = self.config.save() {
                // 保存失败时回滚 JSON 树，避免内存配置与磁盘不一致。
                if let Some(old) = previous {
                    let _ = self.config.set_dotted(config_key, old);
                } else {
                    let _ = self.config.remove_dotted(config_key);
                }
                return Err(e);
            }
        }

        self.values.insert(id, value);
        Ok(())
    }

    pub fn config_path(&self) -> Option<&Path> {
        self.config.path()
    }

    pub fn config_exists(&self) -> bool {
        self.config.exists()
    }

    pub fn save(&mut self) -> Result<(), String> {
        self.config.save()
    }
}

/// 稳定控件 ID：由能力 ID 与参数 key 派生。
pub fn param_control_id(cap_id: &str, param_key: &str) -> String {
    format!("{cap_id}.{param_key}")
}

/// 面板徽标：即时/需重载/未接线。
pub fn status_badge(cap: &Capability) -> &'static str {
    if !cap.available {
        "未接线"
    } else if cap.apply == ApplyMode::NeedsReload {
        "需重载"
    } else {
        "即时"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_json_roundtrip_preserves_other_keys() {
        let mut store = ConfigStore::in_memory();
        store.root = becf_json::parse(r#"{"render":{"scale":1.0},"keep":true}"#).unwrap();
        store
            .set_dotted("render.ao.strength", Json::Num(0.42))
            .unwrap();
        assert_eq!(
            store.get_dotted("render.ao.strength").and_then(Json::as_f64),
            Some(0.42)
        );
        assert_eq!(
            store.get_dotted("render.scale").and_then(Json::as_f64),
            Some(1.0)
        );
        assert_eq!(store.get_dotted("keep").and_then(Json::as_bool), Some(true));
    }

    #[test]
    fn enum_validation_rejects_unknown_option() {
        let kind = ParamKind::Enum(vec!["rust".into(), "cpp".into()]);
        assert!(kind.validate(&ParamValue::Str("rust".into())).is_ok());
        assert!(kind.validate(&ParamValue::Str("vulkan".into())).is_err());
    }
}
