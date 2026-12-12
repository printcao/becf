//! 组件注册表 + 字段 schema（D21「以此类推」）。
//!
//! 目标：场景里任何实体的组件都「可加、可删、可改、可序列化」，并且
//! **新增一种组件不需要改编辑器代码**——菜单项、检查器行、属性读写、文本
//! 序列化全部由本文件的注册表 + schema 驱动。
//!
//! ## 三层
//!
//! 1. [`ComponentKind`]：稳定枚举，顺序即检查器/菜单显示顺序；
//! 2. [`ComponentSchema`]：每种组件的字段表（名字、标签、类型、默认值、
//!    数值范围、步进、是否唯一）；
//! 3. 通用读写：[`count`] / [`add_default`] / [`remove_at`] / [`get_field`] /
//!    [`set_field`] / [`list`] / [`summary`]。
//!
//! ## 三步加一种新组件
//!
//! 1. 在 `entity.rs` 加数据结构和 `Entity` 上的 `Vec<T>` 字段（唯一组件用
//!    `Option<T>` 或 `bool`）；
//! 2. 在本文件 `REGISTRY` 加一条 [`ComponentSchema`]，并在 [`count`] /
//!    [`add_default`] / [`remove_at`] / [`get_field`] / [`set_field`] /
//!    [`summary`] 各加一个 match 分支（都在本文件内）；
//! 3. `cargo build`。编辑器菜单/检查器、`.scene` 的 `component <Kind> ...`
//!    行、undo、存盘往返全部自动生效，**不用动 editor.rs / entity_ui.rs**。
//!
//! 详见 `docs/entity/三步加组件.md`。

use crate::entity::{
    AudioComp, CameraComp, ColliderComp, ColliderShape, Entity, LightComp, LightKind, MeshRef,
    ParticleComp, PhysicsComp, RigidbodyComp, ScriptComp, TerrainComp, UiComp, UiSpace, UiWidget,
};

// ─────────────────────────────────────────────────────────────────────────────
// 组件种类
// ─────────────────────────────────────────────────────────────────────────────

/// 组件种类。顺序 = 检查器/“添加组件”菜单的稳定显示顺序。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ComponentKind {
    Transform,
    Mesh,
    Camera,
    Light,
    Script,
    Ui,
    Collider,
    Audio,
    Terrain,
    Particle,
    /// 刚体（质量/阻尼/角阻尼/受重力/运动学/冻结旋转/启用）。
    Rigidbody,
    /// B21 刚体/物理体（mass/gravity/friction/restitution/is_static）。
    Physics,
}

/// 注册表显示顺序（`ComponentKind::all()` 的唯一来源）。
pub const KIND_ORDER: &[ComponentKind] = &[
    ComponentKind::Transform,
    ComponentKind::Mesh,
    ComponentKind::Camera,
    ComponentKind::Light,
    ComponentKind::Script,
    ComponentKind::Ui,
    ComponentKind::Collider,
    ComponentKind::Audio,
    ComponentKind::Terrain,
    ComponentKind::Particle,
    ComponentKind::Rigidbody,
    ComponentKind::Physics,
];

/// 菜单与 `.scene` 写出使用的顺序：**不含 legacy 的 [`ComponentKind::Physics`]**。
///
/// D22 定案：物理组件只留 `Rigidbody`（7 字段）。`Physics` 变体仅作为老数据的
/// 读入通道保留在 [`KIND_ORDER`]/[`registry`] 里，不进 Add Component 菜单、
/// 不再写盘；老场景写 `component Physics …` 时由 [`ComponentKind::parse`] 映射到
/// `Rigidbody` 并打一条 `[component] Physics→Rigidbody legacy`。
pub const MENU_ORDER: &[ComponentKind] = &[
    ComponentKind::Transform,
    ComponentKind::Mesh,
    ComponentKind::Camera,
    ComponentKind::Light,
    ComponentKind::Script,
    ComponentKind::Ui,
    ComponentKind::Collider,
    ComponentKind::Audio,
    ComponentKind::Terrain,
    ComponentKind::Particle,
    ComponentKind::Rigidbody,
];

impl ComponentKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            ComponentKind::Transform => "Transform",
            ComponentKind::Mesh => "Mesh",
            ComponentKind::Camera => "Camera",
            ComponentKind::Light => "Light",
            ComponentKind::Script => "Script",
            ComponentKind::Ui => "Ui",
            ComponentKind::Collider => "Collider",
            ComponentKind::Audio => "Audio",
            ComponentKind::Terrain => "Terrain",
            ComponentKind::Particle => "Particle",
            ComponentKind::Rigidbody => "Rigidbody",
            ComponentKind::Physics => "Physics",
        }
    }

    /// 中文/英文/场景关键字容错解析（大小写不敏感）。
    pub fn parse(s: &str) -> Option<Self> {
        let t = s.trim().to_ascii_lowercase();
        Some(match t.as_str() {
            "transform" | "变换" | "位置" => ComponentKind::Transform,
            "mesh" | "模型" | "网格" | "model" => ComponentKind::Mesh,
            "camera" | "相机" => ComponentKind::Camera,
            "light" | "灯光" | "光源" | "光" => ComponentKind::Light,
            "script" | "脚本" | "becf" => ComponentKind::Script,
            "ui" | "界面" | "uiwidget" => ComponentKind::Ui,
            "collider" | "碰撞" | "碰撞体" => ComponentKind::Collider,
            "audio" | "音频" | "声音" => ComponentKind::Audio,
            "terrain" | "地形" => ComponentKind::Terrain,
            "particle" | "粒子" | "特效" => ComponentKind::Particle,
            "rigidbody" | "rigid_body" | "刚体" => ComponentKind::Rigidbody,
            // D22：老场景里的 `Physics` 一律映射到 `Rigidbody`，只保留一次提示日志。
            "physics" | "物理" => {
                eprintln!("[component] Physics→Rigidbody legacy");
                ComponentKind::Rigidbody
            }
            _ => return None,
        })
    }

    /// 菜单/写盘用的组件列表（不含 legacy 的 `Physics`）。
    pub const fn all() -> &'static [ComponentKind] {
        MENU_ORDER
    }

    /// 是否出现在 Add Component 菜单与 `.scene` 写出里。
    pub const fn in_menu(self) -> bool {
        !matches!(self, ComponentKind::Physics)
    }

    pub fn schema(self) -> &'static ComponentSchema {
        schema(self)
    }

    /// 该组件是否在 `.scene` 里有**专属行**（`pos/yaw`、`model`、`camera`、
    /// `script/on`）。有专属行的组件不写 `component` 行，避免同一数据两份。
    pub const fn has_dedicated_scene_line(self) -> bool {
        matches!(
            self,
            ComponentKind::Transform | ComponentKind::Mesh | ComponentKind::Camera
                | ComponentKind::Script
        )
    }

    /// Transform 是实体固有组件；其余按 schema 的 `unique` 判定。
    pub const fn unique_per_entity(self) -> bool {
        match self {
            ComponentKind::Transform
            | ComponentKind::Mesh
            | ComponentKind::Ui
            | ComponentKind::Collider
            | ComponentKind::Audio
            | ComponentKind::Terrain
            | ComponentKind::Rigidbody
            | ComponentKind::Physics => true,
            ComponentKind::Camera | ComponentKind::Light | ComponentKind::Script
            | ComponentKind::Particle => false,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 字段类型 / 值 / 定义
// ─────────────────────────────────────────────────────────────────────────────

pub const LIGHT_KINDS: &[&str] = &["directional", "point", "spot", "ambient"];
pub const UI_SPACES: &[&str] = &["screen", "world"];
pub const UI_WIDGETS: &[&str] = &["text", "button", "image", "panel"];
pub const COLLIDER_SHAPES: &[&str] = &["box", "sphere", "capsule", "mesh"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    F32,
    I32,
    U32,
    Bool,
    /// 0xRRGGBB。
    Color,
    Vec3,
    Vec2,
    Text,
    /// 枚举：变体名表，值存下标（[`FieldValue::Choice`]）。
    Choice(&'static [&'static str]),
}

impl FieldType {
    pub const fn type_name(self) -> &'static str {
        match self {
            FieldType::F32 => "f32",
            FieldType::I32 => "i32",
            FieldType::U32 => "u32",
            FieldType::Bool => "bool",
            FieldType::Color => "color",
            FieldType::Vec3 => "vec3",
            FieldType::Vec2 => "vec2",
            FieldType::Text => "text",
            FieldType::Choice(_) => "choice",
        }
    }

    pub fn accepts(self, v: &FieldValue) -> bool {
        matches!(
            (self, v),
            (FieldType::F32, FieldValue::F32(_))
                | (FieldType::I32, FieldValue::I32(_))
                | (FieldType::U32, FieldValue::U32(_))
                | (FieldType::Bool, FieldValue::Bool(_))
                | (FieldType::Color, FieldValue::Color(_))
                | (FieldType::Vec3, FieldValue::Vec3(_))
                | (FieldType::Vec2, FieldValue::Vec2(_))
                | (FieldType::Text, FieldValue::Text(_))
                | (FieldType::Choice(_), FieldValue::Choice(_))
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum FieldValue {
    F32(f32),
    I32(i32),
    U32(u32),
    Bool(bool),
    Color(u32),
    Vec3([f32; 3]),
    Vec2([f32; 2]),
    Text(String),
    /// 枚举下标（对应 [`FieldType::Choice`] 的名字表）。
    Choice(u8),
}

impl FieldValue {
    pub fn as_f32(&self) -> Option<f32> {
        match self {
            FieldValue::F32(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            FieldValue::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            FieldValue::Text(v) => Some(v.as_str()),
            _ => None,
        }
    }

    pub fn as_choice(&self) -> Option<u8> {
        match self {
            FieldValue::Choice(v) => Some(*v),
            _ => None,
        }
    }

    /// 供检查器/日志显示的短文本（浮点保留 2 位，颜色 0xRRGGBB）。
    pub fn display(&self) -> String {
        match self {
            FieldValue::F32(v) => format!("{v:.2}"),
            FieldValue::I32(v) => v.to_string(),
            FieldValue::U32(v) => v.to_string(),
            FieldValue::Bool(v) => (if *v { "true" } else { "false" }).to_string(),
            FieldValue::Color(v) => format!("0x{:06X}", v & 0x00FF_FFFF),
            FieldValue::Vec3(v) => format!("{:.2},{:.2},{:.2}", v[0], v[1], v[2]),
            FieldValue::Vec2(v) => format!("{:.2},{:.2}", v[0], v[1]),
            FieldValue::Text(v) => {
                if v.is_empty() {
                    "—".to_string()
                } else {
                    v.clone()
                }
            }
            FieldValue::Choice(i) => format!("#{i}"),
        }
    }
}

/// 一个字段的定义。`min/max/step` 只对数值字段有意义。
#[derive(Clone, Copy, Debug)]
pub struct FieldDef {
    pub name: &'static str,
    pub label: &'static str,
    pub ty: FieldType,
    pub default: FieldValueRef,
    pub min: f32,
    pub max: f32,
    pub step: f32,
}

/// `FieldDef` 里的默认值。`const` 不能直接放 `String`，因此文本默认值用
/// `&'static str`，取值时经 [`FieldDef::default_value`] 转成 [`FieldValue`]。
#[derive(Clone, Copy, Debug)]
pub enum FieldValueRef {
    F32(f32),
    I32(i32),
    U32(u32),
    Bool(bool),
    Color(u32),
    Vec3([f32; 3]),
    Vec2([f32; 2]),
    Text(&'static str),
    Choice(u8),
}

impl FieldDef {
    pub fn default_value(&self) -> FieldValue {
        match self.default {
            FieldValueRef::F32(v) => FieldValue::F32(v),
            FieldValueRef::I32(v) => FieldValue::I32(v),
            FieldValueRef::U32(v) => FieldValue::U32(v),
            FieldValueRef::Bool(v) => FieldValue::Bool(v),
            FieldValueRef::Color(v) => FieldValue::Color(v),
            FieldValueRef::Vec3(v) => FieldValue::Vec3(v),
            FieldValueRef::Vec2(v) => FieldValue::Vec2(v),
            FieldValueRef::Text(v) => FieldValue::Text(v.to_string()),
            FieldValueRef::Choice(v) => FieldValue::Choice(v),
        }
    }

    /// 枚举字段的变体名。
    pub fn choice_names(&self) -> Option<&'static [&'static str]> {
        match self.ty {
            FieldType::Choice(names) => Some(names),
            _ => None,
        }
    }

    /// 把值按 min/max 夹紧（仅数值字段），并做类型校验。
    pub fn sanitize(&self, v: FieldValue) -> Result<FieldValue, String> {
        if !self.ty.accepts(&v) {
            return Err(format!(
                "字段「{}」需要 {}，收到 {:?}",
                self.name,
                self.ty.type_name(),
                v
            ));
        }
        let clamp = |x: f32| x.clamp(self.min, self.max);
        Ok(match v {
            FieldValue::F32(x) => FieldValue::F32(clamp(x)),
            FieldValue::Choice(i) => {
                let n = self.choice_names().map(|c| c.len()).unwrap_or(0) as u8;
                if i >= n {
                    return Err(format!(
                        "字段「{}」枚举下标 {i} 越界（共 {n} 项）",
                        self.name
                    ));
                }
                FieldValue::Choice(i)
            }
            other => other,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ComponentSchema {
    pub kind: ComponentKind,
    /// 检查器/菜单显示名。
    pub label: &'static str,
    /// 每实体是否至多一个实例。
    pub unique: bool,
    /// 字段表（顺序即检查器行顺序与文本序列化顺序）。
    pub fields: &'static [FieldDef],
}

impl ComponentSchema {
    pub fn field(&self, name: &str) -> Option<&'static FieldDef> {
        self.fields.iter().find(|f| f.name == name)
    }

    pub fn field_index(&self, name: &str) -> Option<usize> {
        self.fields.iter().position(|f| f.name == name)
    }

    /// Unity 口径：组件卡片头部的启用勾选只对 schema 声明了 `enabled` 布尔字段的
    /// 组件出现；Transform 是固有组件（schema 无 `enabled` 字段），不可禁用。
    pub fn enabled_field(&self) -> Option<&'static FieldDef> {
        self.fields
            .iter()
            .find(|f| f.name == "enabled" && matches!(f.ty, FieldType::Bool))
    }
}

/// Add Component 菜单的分组标题（Unity Inspector "Add Component" 按渲染/物理/脚本
/// 等分类列出；分组只影响菜单展示，不改变组件注册表顺序）。
pub fn component_group(kind: ComponentKind) -> &'static str {
    match kind {
        ComponentKind::Transform => "变换",
        ComponentKind::Mesh | ComponentKind::Light | ComponentKind::Particle => "渲染",
        ComponentKind::Camera => "相机",
        ComponentKind::Script => "脚本",
        ComponentKind::Ui => "界面",
        ComponentKind::Collider | ComponentKind::Rigidbody | ComponentKind::Physics => "物理",
        ComponentKind::Audio => "音频",
        ComponentKind::Terrain => "地形",
    }
}

/// Inspector 字段草稿文本 → 已校验（类型/范围/枚举下标）的字段值。
///
/// 与 [`set_field`] 同一套 schema 校验：解析失败或越界返回可读原因，且不产生任何
/// 实体修改（提交命令时 `set_field` 还会再校验一次，命令层保持原子性）。
pub fn parse_and_sanitize(def: &FieldDef, draft: &str) -> Result<FieldValue, String> {
    let draft = draft.trim();
    let v = parse_field_value(def.ty, draft).ok_or_else(|| {
        format!(
            "字段「{}」输入「{draft}」不是合法的 {} 值",
            def.label,
            def.ty.type_name()
        )
    })?;
    def.sanitize(v)
}

/// 供 Inspector 就地编辑框使用的初始文本（枚举显示变体名而不是 `#下标`）。
pub fn edit_text(def: &FieldDef, v: &FieldValue) -> String {
    match (def.choice_names(), v) {
        (Some(names), FieldValue::Choice(i)) => names
            .get(*i as usize)
            .map(|n| n.to_string())
            .unwrap_or_else(|| i.to_string()),
        _ => v.display(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 注册表
// ─────────────────────────────────────────────────────────────────────────────

const fn fld(
    name: &'static str,
    label: &'static str,
    ty: FieldType,
    default: FieldValueRef,
) -> FieldDef {
    FieldDef {
        name,
        label,
        ty,
        default,
        min: f32::NEG_INFINITY,
        max: f32::INFINITY,
        step: 0.1,
    }
}

const fn fld_r(
    name: &'static str,
    label: &'static str,
    ty: FieldType,
    default: FieldValueRef,
    min: f32,
    max: f32,
    step: f32,
) -> FieldDef {
    FieldDef {
        name,
        label,
        ty,
        default,
        min,
        max,
        step,
    }
}

static TRANSFORM_FIELDS: &[FieldDef] = &[
    fld("pos", "位置", FieldType::Vec3, FieldValueRef::Vec3([0.0, 0.0, 0.0])),
    fld("yaw", "Yaw", FieldType::F32, FieldValueRef::F32(0.0)),
    fld("scale", "缩放", FieldType::Vec3, FieldValueRef::Vec3([1.0, 1.0, 1.0])),
];

static MESH_FIELDS: &[FieldDef] = &[
    fld("volume", "逻辑卷", FieldType::Text, FieldValueRef::Text("")),
    fld("segment", "段名", FieldType::Text, FieldValueRef::Text("")),
    fld("material", "材质", FieldType::Text, FieldValueRef::Text("")),
    fld("cast_shadow", "投射阴影", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("receive_shadow", "接收阴影", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("visible", "可见", FieldType::Bool, FieldValueRef::Bool(true)),
];

static CAMERA_FIELDS: &[FieldDef] = &[
    fld("main", "主相机", FieldType::Bool, FieldValueRef::Bool(false)),
    fld("depth", "Depth", FieldType::I32, FieldValueRef::I32(0)),
    fld("layer", "层掩码", FieldType::U32, FieldValueRef::U32(0xFFFF_FFFF)),
    fld_r("fov", "FOV(°)", FieldType::F32, FieldValueRef::F32(60.0), 1.0, 179.0, 1.0),
    fld_r("near", "近裁面", FieldType::F32, FieldValueRef::F32(0.3), 0.001, 100.0, 0.05),
    fld_r("far", "远裁面", FieldType::F32, FieldValueRef::F32(4000.0), 1.0, 100_000.0, 10.0),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("up", "Up", FieldType::Vec3, FieldValueRef::Vec3([0.0, 1.0, 0.0])),
];

static LIGHT_FIELDS: &[FieldDef] = &[
    fld("kind", "类型", FieldType::Choice(LIGHT_KINDS), FieldValueRef::Choice(0)),
    fld("color", "颜色", FieldType::Color, FieldValueRef::Color(0xFFFFFF)),
    fld_r("intensity", "强度", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 64.0, 0.05),
    fld("shadow", "投射阴影", FieldType::Bool, FieldValueRef::Bool(true)),
    fld_r("range", "范围(0=无限)", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 100_000.0, 0.5),
    fld_r("cone", "锥角(°)", FieldType::F32, FieldValueRef::F32(30.0), 1.0, 179.0, 1.0),
    fld_r("pitch", "俯仰(°)", FieldType::F32, FieldValueRef::F32(45.0), -90.0, 90.0, 1.0),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

static SCRIPT_FIELDS: &[FieldDef] = &[
    fld("event", "事件", FieldType::Text, FieldValueRef::Text("start")),
    fld("path", "脚本路径", FieldType::Text, FieldValueRef::Text("")),
];

static UI_FIELDS: &[FieldDef] = &[
    fld("space", "空间", FieldType::Choice(UI_SPACES), FieldValueRef::Choice(0)),
    fld("widget", "控件", FieldType::Choice(UI_WIDGETS), FieldValueRef::Choice(0)),
    fld("anchor", "锚点", FieldType::Vec2, FieldValueRef::Vec2([0.0, 0.0])),
    fld("size", "尺寸", FieldType::Vec2, FieldValueRef::Vec2([200.0, 80.0])),
    fld("text", "文本", FieldType::Text, FieldValueRef::Text("")),
    fld("color", "颜色", FieldType::Color, FieldValueRef::Color(0xFFFFFF)),
    fld_r("font_size", "字号", FieldType::F32, FieldValueRef::F32(16.0), 4.0, 200.0, 1.0),
    fld("layer", "层级", FieldType::I32, FieldValueRef::I32(0)),
    fld("visible", "可见", FieldType::Bool, FieldValueRef::Bool(true)),
];

static COLLIDER_FIELDS: &[FieldDef] = &[
    fld("shape", "形状", FieldType::Choice(COLLIDER_SHAPES), FieldValueRef::Choice(0)),
    fld("size", "盒尺寸", FieldType::Vec3, FieldValueRef::Vec3([1.0, 1.0, 1.0])),
    fld_r("radius", "半径", FieldType::F32, FieldValueRef::F32(0.5), 0.0, 10_000.0, 0.05),
    fld_r("height", "高度", FieldType::F32, FieldValueRef::F32(2.0), 0.0, 10_000.0, 0.05),
    fld("trigger", "触发器", FieldType::Bool, FieldValueRef::Bool(false)),
    fld("layer", "碰撞层", FieldType::U32, FieldValueRef::U32(1)),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

static AUDIO_FIELDS: &[FieldDef] = &[
    fld("clip", "音频资源", FieldType::Text, FieldValueRef::Text("")),
    fld_r("volume", "音量", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 1.0, 0.05),
    fld("looping", "循环", FieldType::Bool, FieldValueRef::Bool(false)),
    fld("spatial", "3D 空间", FieldType::Bool, FieldValueRef::Bool(true)),
    fld_r("min_dist", "最小距离", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 10_000.0, 0.5),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

static TERRAIN_FIELDS: &[FieldDef] = &[
    fld("size", "尺寸", FieldType::Vec2, FieldValueRef::Vec2([100.0, 100.0])),
    fld("segments", "分段", FieldType::I32, FieldValueRef::I32(32)),
    fld_r("height_scale", "高度倍率", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 1000.0, 0.1),
    fld("texture", "纹理", FieldType::Text, FieldValueRef::Text("")),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

static PARTICLE_FIELDS: &[FieldDef] = &[
    fld("emitting", "发射中", FieldType::Bool, FieldValueRef::Bool(true)),
    fld_r("rate", "发射率", FieldType::F32, FieldValueRef::F32(20.0), 0.0, 10_000.0, 1.0),
    fld_r("lifetime", "生命周期", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 600.0, 0.1),
    fld_r("speed", "速度", FieldType::F32, FieldValueRef::F32(2.0), 0.0, 1000.0, 0.1),
    fld_r("size", "粒径", FieldType::F32, FieldValueRef::F32(0.2), 0.0, 100.0, 0.01),
    fld("color", "颜色", FieldType::Color, FieldValueRef::Color(0xFFFFFF)),
];

static RIGIDBODY_FIELDS: &[FieldDef] = &[
    fld_r("mass", "质量", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 10_000.0, 0.1),
    fld_r("drag", "阻尼", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 100.0, 0.1),
    fld_r(
        "angular_drag",
        "角阻尼",
        FieldType::F32,
        FieldValueRef::F32(0.05),
        0.0,
        100.0,
        0.1,
    ),
    fld("gravity", "受重力", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("kinematic", "运动学", FieldType::Bool, FieldValueRef::Bool(false)),
    fld(
        "freeze_rotation",
        "冻结旋转",
        FieldType::Bool,
        FieldValueRef::Bool(false),
    ),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

static PHYSICS_FIELDS: &[FieldDef] = &[
    fld_r("mass", "质量", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 10_000.0, 0.1),
    fld_r(
        "gravity",
        "重力加速度",
        FieldType::F32,
        FieldValueRef::F32(9.81),
        0.0,
        100.0,
        0.1,
    ),
    fld_r(
        "friction",
        "摩擦",
        FieldType::F32,
        FieldValueRef::F32(0.4),
        0.0,
        10.0,
        0.05,
    ),
    fld_r(
        "restitution",
        "弹性",
        FieldType::F32,
        FieldValueRef::F32(0.2),
        0.0,
        1.0,
        0.05,
    ),
    fld("is_static", "静态刚体", FieldType::Bool, FieldValueRef::Bool(false)),
];

/// 全量注册表（顺序与 [`KIND_ORDER`] 一致；`ui_tests` 会校验）。
static REGISTRY: &[ComponentSchema] = &[
    ComponentSchema {
        kind: ComponentKind::Transform,
        label: "Transform 变换",
        unique: true,
        fields: TRANSFORM_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Mesh,
        label: "Mesh 模型",
        unique: true,
        fields: MESH_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Camera,
        label: "Camera 相机",
        unique: false,
        fields: CAMERA_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Light,
        label: "Light 光源",
        unique: false,
        fields: LIGHT_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Script,
        label: "Script 脚本",
        unique: false,
        fields: SCRIPT_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Ui,
        label: "Ui 界面",
        unique: true,
        fields: UI_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Collider,
        label: "Collider 碰撞",
        unique: true,
        fields: COLLIDER_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Audio,
        label: "Audio 音频",
        unique: true,
        fields: AUDIO_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Terrain,
        label: "Terrain 地形",
        unique: true,
        fields: TERRAIN_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Particle,
        label: "Particle 粒子",
        unique: false,
        fields: PARTICLE_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Rigidbody,
        label: "Rigidbody 刚体",
        unique: true,
        fields: RIGIDBODY_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Physics,
        label: "Physics 物理体",
        unique: true,
        fields: PHYSICS_FIELDS,
    },
];

/// 全量 schema。
pub fn registry() -> &'static [ComponentSchema] {
    REGISTRY
}

pub fn schema(kind: ComponentKind) -> &'static ComponentSchema {
    REGISTRY
        .iter()
        .find(|s| s.kind == kind)
        .expect("注册表缺组件（KIND_ORDER 与 REGISTRY 不一致）")
}

// ─────────────────────────────────────────────────────────────────────────────
// 通用读写
// ─────────────────────────────────────────────────────────────────────────────

/// 该实体上某类组件的实例数（Transform 恒为 1）。
pub fn count(e: &Entity, kind: ComponentKind) -> usize {
    match kind {
        ComponentKind::Transform => 1,
        ComponentKind::Mesh => usize::from(e.mesh.is_some()),
        ComponentKind::Camera => e.cameras.len(),
        ComponentKind::Light => e.lights.len(),
        ComponentKind::Script => e.scripts.len(),
        ComponentKind::Ui => e.uis.len(),
        ComponentKind::Collider => e.colliders.len(),
        ComponentKind::Audio => e.audios.len(),
        ComponentKind::Terrain => e.terrains.len(),
        ComponentKind::Particle => e.particles.len(),
        ComponentKind::Rigidbody => e.rigidbodies.len(),
        ComponentKind::Physics => usize::from(e.physics.is_some()),
    }
}

/// 加一个默认值实例，返回其组内下标。唯一组件已存在时报错且不改动。
pub fn add_default(e: &mut Entity, kind: ComponentKind) -> Result<usize, String> {
    let sch = schema(kind);
    if sch.unique && count(e, kind) > 0 {
        return Err(format!(
            "实体「{}」已存在 {} 组件（每实体仅一个）",
            e.name,
            sch.label
        ));
    }
    Ok(match kind {
        ComponentKind::Transform => {
            return Err(format!(
                "实体「{}」的 Transform 是固有组件，不能重复添加",
                e.name
            ))
        }
        ComponentKind::Mesh => {
            if e.mesh.is_some() {
                return Err(format!("实体「{}」已存在 Mesh 组件（每实体仅一个）", e.name));
            }
            e.mesh = Some(MeshRef::default());
            0
        }
        ComponentKind::Camera => {
            let i = e.cameras.len();
            e.cameras.push(CameraComp::default());
            i
        }
        ComponentKind::Light => {
            let i = e.lights.len();
            e.lights.push(LightComp::default());
            i
        }
        ComponentKind::Script => {
            let i = e.scripts.len();
            e.scripts.push(ScriptComp {
                event: "start".to_string(),
                path: String::new(),
                line: 0,
            });
            i
        }
        ComponentKind::Ui => {
            e.uis.push(UiComp::default());
            0
        }
        ComponentKind::Collider => {
            e.colliders.push(ColliderComp::default());
            0
        }
        ComponentKind::Audio => {
            e.audios.push(AudioComp::default());
            0
        }
        ComponentKind::Terrain => {
            e.terrains.push(TerrainComp::default());
            0
        }
        ComponentKind::Particle => {
            let i = e.particles.len();
            e.particles.push(ParticleComp::default());
            i
        }
        ComponentKind::Rigidbody => {
            e.rigidbodies.push(RigidbodyComp::default());
            0
        }
        ComponentKind::Physics => {
            e.physics = Some(PhysicsComp::default());
            0
        }
    })
}

/// 删掉组内第 `index` 个实例。越界/固有组件报错且不改动。
pub fn remove_at(e: &mut Entity, kind: ComponentKind, index: usize) -> Result<(), String> {
    let sch = schema(kind);
    if index >= count(e, kind) {
        return Err(format!(
            "实体「{}」没有第 {index} 个 {} 组件（共 {} 个）",
            e.name,
            sch.label,
            count(e, kind)
        ));
    }
    match kind {
        ComponentKind::Transform => {
            return Err("Transform 是固有组件，不能移除".into());
        }
        ComponentKind::Mesh => {
            e.mesh = None;
        }
        ComponentKind::Camera => {
            e.cameras.remove(index);
        }
        ComponentKind::Light => {
            e.lights.remove(index);
        }
        ComponentKind::Script => {
            e.scripts.remove(index);
        }
        ComponentKind::Ui => {
            e.uis.remove(index);
        }
        ComponentKind::Collider => {
            e.colliders.remove(index);
        }
        ComponentKind::Audio => {
            e.audios.remove(index);
        }
        ComponentKind::Terrain => {
            e.terrains.remove(index);
        }
        ComponentKind::Particle => {
            e.particles.remove(index);
        }
        ComponentKind::Rigidbody => {
            e.rigidbodies.remove(index);
        }
        ComponentKind::Physics => {
            e.physics = None;
        }
    }
    Ok(())
}

/// 读一个字段。组件不存在 / 字段不存在返回 None。
pub fn get_field(
    e: &Entity,
    kind: ComponentKind,
    index: usize,
    field: &str,
) -> Option<FieldValue> {
    Some(match kind {
        ComponentKind::Transform => {
            let t = &e.transform;
            match field {
                "pos" => FieldValue::Vec3(t.pos),
                "yaw" => FieldValue::F32(t.yaw),
                "scale" => FieldValue::Vec3(t.scale),
                _ => return None,
            }
        }
        ComponentKind::Mesh => {
            let m = e.mesh.as_ref()?;
            match field {
                "volume" => FieldValue::Text(m.volume.clone()),
                "segment" => FieldValue::Text(m.segment.clone()),
                "material" => FieldValue::Text(m.material.clone()),
                "cast_shadow" => FieldValue::Bool(m.cast_shadow),
                "receive_shadow" => FieldValue::Bool(m.receive_shadow),
                "visible" => FieldValue::Bool(m.visible),
                _ => return None,
            }
        }
        ComponentKind::Camera => {
            let c = e.cameras.get(index)?;
            match field {
                "main" => FieldValue::Bool(c.main),
                "depth" => FieldValue::I32(c.depth),
                "layer" => FieldValue::U32(c.layer_mask),
                "fov" => FieldValue::F32(c.fov_y.to_degrees()),
                "near" => FieldValue::F32(c.near),
                "far" => FieldValue::F32(c.far),
                "enabled" => FieldValue::Bool(c.enabled),
                "up" => FieldValue::Vec3(c.up),
                _ => return None,
            }
        }
        ComponentKind::Light => {
            let l = e.lights.get(index)?;
            match field {
                "kind" => FieldValue::Choice(l.kind.index()),
                "color" => FieldValue::Color(l.color),
                "intensity" => FieldValue::F32(l.intensity),
                "shadow" => FieldValue::Bool(l.cast_shadow),
                "range" => FieldValue::F32(l.range),
                "cone" => FieldValue::F32(l.cone_angle),
                "pitch" => FieldValue::F32(l.pitch),
                "enabled" => FieldValue::Bool(l.enabled),
                _ => return None,
            }
        }
        ComponentKind::Script => {
            let s = e.scripts.get(index)?;
            match field {
                "event" => FieldValue::Text(s.event.clone()),
                "path" => FieldValue::Text(s.path.clone()),
                _ => return None,
            }
        }
        ComponentKind::Ui => {
            let u = e.uis.get(index)?;
            match field {
                "space" => FieldValue::Choice(u.space.index()),
                "widget" => FieldValue::Choice(u.widget.index()),
                "anchor" => FieldValue::Vec2(u.anchor),
                "size" => FieldValue::Vec2(u.size),
                "text" => FieldValue::Text(u.text.clone()),
                "color" => FieldValue::Color(u.color),
                "font_size" => FieldValue::F32(u.font_size),
                "layer" => FieldValue::I32(u.layer),
                "visible" => FieldValue::Bool(u.visible),
                _ => return None,
            }
        }
        ComponentKind::Collider => {
            let c = e.colliders.get(index)?;
            match field {
                "shape" => FieldValue::Choice(c.shape.index()),
                "size" => FieldValue::Vec3(c.size),
                "radius" => FieldValue::F32(c.radius),
                "height" => FieldValue::F32(c.height),
                "trigger" => FieldValue::Bool(c.is_trigger),
                "layer" => FieldValue::U32(c.layer),
                "enabled" => FieldValue::Bool(c.enabled),
                _ => return None,
            }
        }
        ComponentKind::Audio => {
            let a = e.audios.get(index)?;
            match field {
                "clip" => FieldValue::Text(a.clip.clone()),
                "volume" => FieldValue::F32(a.volume),
                "looping" => FieldValue::Bool(a.looping),
                "spatial" => FieldValue::Bool(a.spatial),
                "min_dist" => FieldValue::F32(a.min_dist),
                "enabled" => FieldValue::Bool(a.enabled),
                _ => return None,
            }
        }
        ComponentKind::Terrain => {
            let t = e.terrains.get(index)?;
            match field {
                "size" => FieldValue::Vec2(t.size),
                "segments" => FieldValue::I32(t.segments),
                "height_scale" => FieldValue::F32(t.height_scale),
                "texture" => FieldValue::Text(t.texture.clone()),
                "enabled" => FieldValue::Bool(t.enabled),
                _ => return None,
            }
        }
        ComponentKind::Particle => {
            let p = e.particles.get(index)?;
            match field {
                "emitting" => FieldValue::Bool(p.emitting),
                "rate" => FieldValue::F32(p.rate),
                "lifetime" => FieldValue::F32(p.lifetime),
                "speed" => FieldValue::F32(p.speed),
                "size" => FieldValue::F32(p.size),
                "color" => FieldValue::Color(p.color),
                _ => return None,
            }
        }
        ComponentKind::Rigidbody => {
            let r = e.rigidbodies.get(index)?;
            match field {
                "mass" => FieldValue::F32(r.mass),
                "drag" => FieldValue::F32(r.drag),
                "angular_drag" => FieldValue::F32(r.angular_drag),
                "gravity" => FieldValue::Bool(r.gravity),
                "kinematic" => FieldValue::Bool(r.kinematic),
                "freeze_rotation" => FieldValue::Bool(r.freeze_rotation),
                "enabled" => FieldValue::Bool(r.enabled),
                _ => return None,
            }
        }
        ComponentKind::Physics => {
            let p = e.physics.as_ref()?;
            match field {
                "mass" => FieldValue::F32(p.mass),
                "gravity" => FieldValue::F32(p.gravity),
                "friction" => FieldValue::F32(p.friction),
                "restitution" => FieldValue::F32(p.restitution),
                "is_static" => FieldValue::Bool(p.is_static),
                _ => return None,
            }
        }
    })
}

/// 写一个字段：先按 schema 校验类型与范围，再落值。失败时不改实体。
pub fn set_field(
    e: &mut Entity,
    kind: ComponentKind,
    index: usize,
    field: &str,
    value: FieldValue,
) -> Result<(), String> {
    let sch = schema(kind);
    let def = sch
        .field(field)
        .ok_or_else(|| format!("{} 没有字段「{field}」", sch.label))?;
    if index >= count(e, kind) {
        return Err(format!(
            "实体「{}」没有第 {index} 个 {} 组件（共 {} 个）",
            e.name,
            sch.label,
            count(e, kind)
        ));
    }
    let v = def.sanitize(value)?;
    match kind {
        ComponentKind::Transform => {
            let t = &mut e.transform;
            match (field, v) {
                ("pos", FieldValue::Vec3(x)) => t.pos = x,
                ("yaw", FieldValue::F32(x)) => t.yaw = x,
                ("scale", FieldValue::Vec3(x)) => t.scale = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Mesh => {
            let m = e.mesh.as_mut().ok_or("Mesh 组件不存在")?;
            match (field, v) {
                ("volume", FieldValue::Text(x)) => m.volume = x,
                ("segment", FieldValue::Text(x)) => m.segment = x,
                ("material", FieldValue::Text(x)) => m.material = x,
                ("cast_shadow", FieldValue::Bool(x)) => m.cast_shadow = x,
                ("receive_shadow", FieldValue::Bool(x)) => m.receive_shadow = x,
                ("visible", FieldValue::Bool(x)) => m.visible = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Camera => {
            let c = e.cameras.get_mut(index).ok_or("Camera 组件不存在")?;
            match (field, v) {
                ("main", FieldValue::Bool(x)) => c.main = x,
                ("depth", FieldValue::I32(x)) => c.depth = x,
                ("layer", FieldValue::U32(x)) => c.layer_mask = x,
                ("fov", FieldValue::F32(x)) => c.fov_y = x.to_radians(),
                ("near", FieldValue::F32(x)) => c.near = x,
                ("far", FieldValue::F32(x)) => c.far = x,
                ("enabled", FieldValue::Bool(x)) => c.enabled = x,
                ("up", FieldValue::Vec3(x)) => c.up = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Light => {
            let l = e.lights.get_mut(index).ok_or("Light 组件不存在")?;
            match (field, v) {
                ("kind", FieldValue::Choice(i)) => l.kind = LightKind::from_index(i),
                ("color", FieldValue::Color(x)) => l.color = x,
                ("intensity", FieldValue::F32(x)) => l.intensity = x,
                ("shadow", FieldValue::Bool(x)) => l.cast_shadow = x,
                ("range", FieldValue::F32(x)) => l.range = x,
                ("cone", FieldValue::F32(x)) => l.cone_angle = x,
                ("pitch", FieldValue::F32(x)) => l.pitch = x,
                ("enabled", FieldValue::Bool(x)) => l.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Script => {
            let s = e.scripts.get_mut(index).ok_or("Script 组件不存在")?;
            match (field, v) {
                ("event", FieldValue::Text(x)) => s.event = x,
                ("path", FieldValue::Text(x)) => s.path = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Ui => {
            let u = e.uis.get_mut(index).ok_or("Ui 组件不存在")?;
            match (field, v) {
                ("space", FieldValue::Choice(i)) => u.space = UiSpace::from_index(i),
                ("widget", FieldValue::Choice(i)) => u.widget = UiWidget::from_index(i),
                ("anchor", FieldValue::Vec2(x)) => u.anchor = x,
                ("size", FieldValue::Vec2(x)) => u.size = x,
                ("text", FieldValue::Text(x)) => u.text = x,
                ("color", FieldValue::Color(x)) => u.color = x,
                ("font_size", FieldValue::F32(x)) => u.font_size = x,
                ("layer", FieldValue::I32(x)) => u.layer = x,
                ("visible", FieldValue::Bool(x)) => u.visible = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Collider => {
            let c = e.colliders.get_mut(index).ok_or("Collider 组件不存在")?;
            match (field, v) {
                ("shape", FieldValue::Choice(i)) => c.shape = ColliderShape::from_index(i),
                ("size", FieldValue::Vec3(x)) => c.size = x,
                ("radius", FieldValue::F32(x)) => c.radius = x,
                ("height", FieldValue::F32(x)) => c.height = x,
                ("trigger", FieldValue::Bool(x)) => c.is_trigger = x,
                ("layer", FieldValue::U32(x)) => c.layer = x,
                ("enabled", FieldValue::Bool(x)) => c.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Audio => {
            let a = e.audios.get_mut(index).ok_or("Audio 组件不存在")?;
            match (field, v) {
                ("clip", FieldValue::Text(x)) => a.clip = x,
                ("volume", FieldValue::F32(x)) => a.volume = x,
                ("looping", FieldValue::Bool(x)) => a.looping = x,
                ("spatial", FieldValue::Bool(x)) => a.spatial = x,
                ("min_dist", FieldValue::F32(x)) => a.min_dist = x,
                ("enabled", FieldValue::Bool(x)) => a.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Terrain => {
            let t = e.terrains.get_mut(index).ok_or("Terrain 组件不存在")?;
            match (field, v) {
                ("size", FieldValue::Vec2(x)) => t.size = x,
                ("segments", FieldValue::I32(x)) => t.segments = x,
                ("height_scale", FieldValue::F32(x)) => t.height_scale = x,
                ("texture", FieldValue::Text(x)) => t.texture = x,
                ("enabled", FieldValue::Bool(x)) => t.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Particle => {
            let p = e.particles.get_mut(index).ok_or("Particle 组件不存在")?;
            match (field, v) {
                ("emitting", FieldValue::Bool(x)) => p.emitting = x,
                ("rate", FieldValue::F32(x)) => p.rate = x,
                ("lifetime", FieldValue::F32(x)) => p.lifetime = x,
                ("speed", FieldValue::F32(x)) => p.speed = x,
                ("size", FieldValue::F32(x)) => p.size = x,
                ("color", FieldValue::Color(x)) => p.color = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Rigidbody => {
            let r = e
                .rigidbodies
                .get_mut(index)
                .ok_or("Rigidbody 组件不存在")?;
            match (field, v) {
                ("mass", FieldValue::F32(x)) => r.mass = x,
                ("drag", FieldValue::F32(x)) => r.drag = x,
                ("angular_drag", FieldValue::F32(x)) => r.angular_drag = x,
                ("gravity", FieldValue::Bool(x)) => r.gravity = x,
                ("kinematic", FieldValue::Bool(x)) => r.kinematic = x,
                ("freeze_rotation", FieldValue::Bool(x)) => r.freeze_rotation = x,
                ("enabled", FieldValue::Bool(x)) => r.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Physics => {
            let p = e.physics.as_mut().ok_or("Physics 组件不存在")?;
            match (field, v) {
                ("mass", FieldValue::F32(x)) => p.mass = x,
                ("gravity", FieldValue::F32(x)) => p.gravity = x,
                ("friction", FieldValue::F32(x)) => p.friction = x,
                ("restitution", FieldValue::F32(x)) => p.restitution = x,
                ("is_static", FieldValue::Bool(x)) => p.is_static = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
    }
    Ok(())
}

/// 列出实体全部组件实例与字段值（`list` 命令；只读）。
pub fn list(e: &Entity) -> Vec<ComponentData> {
    let mut out = Vec::new();
    for &kind in KIND_ORDER {
        for i in 0..count(e, kind) {
            if let Some(d) = ComponentData::from_entity(e, kind, i) {
                out.push(d);
            }
        }
    }
    out
}

/// 一个组件实例的「schema 序」值快照；文本层与跨进程往返都用它。
#[derive(Clone, Debug, PartialEq)]
pub struct ComponentData {
    pub kind: ComponentKind,
    /// 与 `schema(kind).fields` 一一对应的值。
    pub values: Vec<FieldValue>,
}

impl ComponentData {
    pub fn from_entity(e: &Entity, kind: ComponentKind, index: usize) -> Option<Self> {
        let sch = schema(kind);
        let mut values = Vec::with_capacity(sch.fields.len());
        for f in sch.fields {
            values.push(get_field(e, kind, index, f.name)?);
        }
        Some(Self { kind, values })
    }

    /// 把快照写回实体（先加默认实例，再逐字段赋值）。返回实例下标。
    ///
    /// Transform 是固有组件：不加实例，直接写既有 Transform 的字段（index 0）。
    pub fn apply_to(&self, e: &mut Entity) -> Result<usize, String> {
        let sch = schema(self.kind);
        if self.values.len() != sch.fields.len() {
            return Err(format!(
                "{} 字段数不符：schema {} 个，数据 {} 个",
                sch.label,
                sch.fields.len(),
                self.values.len()
            ));
        }
        if self.kind == ComponentKind::Transform {
            for (f, v) in sch.fields.iter().zip(self.values.iter()) {
                set_field(e, self.kind, 0, f.name, v.clone())?;
            }
            return Ok(0);
        }
        // 场景/模板还原是幂等的：Mesh 自动带 Collider 之后，文件里再写一遍 Collider
        // 不应该报「已存在」，直接复用第 0 个实例填字段（与 Unity 反序列化语义一致）。
        let idx = match self.kind {
            ComponentKind::Collider if !e.colliders.is_empty() => 0,
            ComponentKind::Mesh if e.mesh.is_some() => 0,
            _ => add_default(e, self.kind)?,
        };
        for (f, v) in sch.fields.iter().zip(self.values.iter()) {
            set_field(e, self.kind, idx, f.name, v.clone())?;
        }
        Ok(idx)
    }
}

/// 一行摘要（检查器值列/日志）。
pub fn summary(e: &Entity, kind: ComponentKind, index: usize) -> String {
    let g = |name: &str| {
        get_field(e, kind, index, name)
            .map(|v| v.display())
            .unwrap_or_default()
    };
    match kind {
        ComponentKind::Transform => format!(
            "({:.2}, {:.2}, {:.2}) yaw {:.0}°",
            e.transform.pos[0],
            e.transform.pos[1],
            e.transform.pos[2],
            e.transform.yaw.to_degrees()
        ),
        ComponentKind::Mesh => match &e.mesh {
            Some(m) if !m.volume.is_empty() || !m.segment.is_empty() => {
                let extra = if m.material.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", m.material)
                };
                format!("{}#{}{extra}", m.volume, m.segment)
            }
            _ => "（未指定模型）".to_string(),
        },
        ComponentKind::Camera => {
            let c = match e.cameras.get(index) {
                Some(c) => c,
                None => return String::new(),
            };
            format!(
                "fov {:.0}° depth {} mask 0x{:08X}{}",
                c.fov_y.to_degrees(),
                c.depth,
                c.layer_mask,
                if c.main { " · 主相机" } else { "" }
            )
        }
        ComponentKind::Light => {
            let l = match e.lights.get(index) {
                Some(l) => l,
                None => return String::new(),
            };
            format!(
                "{} {} 强度 {:.2}{}",
                l.kind.as_str(),
                g("color"),
                l.intensity,
                if l.cast_shadow { " · 阴影" } else { "" }
            )
        }
        ComponentKind::Script => {
            let s = match e.scripts.get(index) {
                Some(s) => s,
                None => return String::new(),
            };
            format!("{}: {}", s.event, s.path)
        }
        ComponentKind::Ui => {
            let u = match e.uis.get(index) {
                Some(u) => u,
                None => return String::new(),
            };
            let text = if u.text.is_empty() {
                String::new()
            } else {
                format!(" · {}", u.text)
            };
            format!(
                "{} / {} {:.0}×{:.0}{}",
                u.space.as_str(),
                u.widget.as_str(),
                u.size[0],
                u.size[1],
                text
            )
        }
        ComponentKind::Collider => {
            let c = match e.colliders.get(index) {
                Some(c) => c,
                None => return String::new(),
            };
            format!(
                "{} layer {}{}",
                c.shape.as_str(),
                c.layer,
                if c.is_trigger { " · 触发" } else { "" }
            )
        }
        ComponentKind::Audio => {
            let a = match e.audios.get(index) {
                Some(a) => a,
                None => return String::new(),
            };
            format!(
                "{} 音量 {:.2}{}",
                if a.clip.is_empty() { "（未指定）" } else { a.clip.as_str() },
                a.volume,
                if a.looping { " · 循环" } else { "" }
            )
        }
        ComponentKind::Terrain => {
            let t = match e.terrains.get(index) {
                Some(t) => t,
                None => return String::new(),
            };
            format!(
                "{:.0}×{:.0} 分段 {}",
                t.size[0], t.size[1], t.segments
            )
        }
        ComponentKind::Particle => {
            let p = match e.particles.get(index) {
                Some(p) => p,
                None => return String::new(),
            };
            format!(
                "{}{} 匀速 {:.1}",
                p.rate,
                if p.emitting { " 发射" } else { " 停止" },
                p.speed
            )
        }
        ComponentKind::Rigidbody => {
            let r = match e.rigidbodies.get(index) {
                Some(r) => r,
                None => return String::new(),
            };
            let mut s = format!(
                "mass={:.2} {}",
                r.mass,
                if r.gravity { "gravity 受重力" } else { "gravity 不受重力" }
            );
            if r.kinematic {
                s.push_str(" · 运动学");
            }
            if r.freeze_rotation {
                s.push_str(" · 冻结旋转");
            }
            if !r.enabled {
                s.push_str(" · 禁用");
            }
            s
        }
        ComponentKind::Physics => {
            let p = match e.physics.as_ref() {
                Some(p) => p,
                None => return String::new(),
            };
            format!(
                "m={:.2} g={:.2} μ={:.2} e={:.2}{}",
                p.mass,
                p.gravity,
                p.friction,
                p.restitution,
                if p.is_static { " 静态" } else { " 动态" }
            )
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 文本 ↔ 字段值（`.scene` 的 component 行与 `.prefab` 共用同一套规则）
// ─────────────────────────────────────────────────────────────────────────────

/// 含空白/引号或为空时加双引号。
pub fn quote_if_needed(s: &str) -> String {
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c == '"') {
        format!("\"{}\"", s.replace('"', "'"))
    } else {
        s.to_string()
    }
}

/// 字段值 → 单 token 文本。向量写 `x,y,z`；枚举写变体名；色彩写 `0xRRGGBB`。
pub fn field_value_text(ty: FieldType, v: &FieldValue) -> String {
    match v {
        FieldValue::F32(x) => {
            if x.is_finite() {
                format!("{x}")
            } else {
                "0".to_string()
            }
        }
        FieldValue::I32(x) => x.to_string(),
        FieldValue::U32(x) => x.to_string(),
        FieldValue::Bool(b) => b.to_string(),
        FieldValue::Color(c) => format!("0x{:06X}", c & 0x00FF_FFFF),
        FieldValue::Vec3(a) => format!(
            "{},{},{}",
            field_value_text(FieldType::F32, &FieldValue::F32(a[0])),
            field_value_text(FieldType::F32, &FieldValue::F32(a[1])),
            field_value_text(FieldType::F32, &FieldValue::F32(a[2])),
        ),
        FieldValue::Vec2(a) => format!(
            "{},{}",
            field_value_text(FieldType::F32, &FieldValue::F32(a[0])),
            field_value_text(FieldType::F32, &FieldValue::F32(a[1])),
        ),
        FieldValue::Text(s) => quote_if_needed(s),
        FieldValue::Choice(i) => match ty {
            FieldType::Choice(names) => names
                .get(*i as usize)
                .map(|n| n.to_string())
                .unwrap_or_else(|| (*i).to_string()),
            _ => i.to_string(),
        },
    }
}

/// 单 token 文本 → 字段值（按 schema 类型解析；非法返回 None）。
pub fn parse_field_value(ty: FieldType, s: &str) -> Option<FieldValue> {
    let s = s.trim();
    Some(match ty {
        FieldType::F32 => FieldValue::F32(s.parse().ok()?),
        FieldType::I32 => FieldValue::I32(s.parse().ok()?),
        FieldType::U32 => {
            let hex = s
                .strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .unwrap_or(s);
            FieldValue::U32(
                u32::from_str_radix(hex, 16)
                    .or_else(|_| s.parse::<u32>())
                    .ok()?,
            )
        }
        FieldType::Bool => FieldValue::Bool(match s.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => return None,
        }),
        FieldType::Color => {
            let hex = s
                .strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .unwrap_or(s);
            FieldValue::Color(
                u32::from_str_radix(hex, 16)
                    .or_else(|_| s.parse::<u32>())
                    .ok()?
                    & 0x00FF_FFFF,
            )
        }
        FieldType::Vec3 => FieldValue::Vec3(parse_f32_list::<3>(s)?),
        FieldType::Vec2 => FieldValue::Vec2(parse_f32_list::<2>(s)?),
        FieldType::Text => FieldValue::Text(s.to_string()),
        FieldType::Choice(names) => {
            let idx = names
                .iter()
                .position(|n| n.eq_ignore_ascii_case(s))
                .or_else(|| s.parse::<u8>().ok().map(|v| v as usize))?;
            if idx >= names.len() {
                return None;
            }
            FieldValue::Choice(idx as u8)
        }
    })
}

fn parse_f32_list<const N: usize>(s: &str) -> Option<[f32; N]> {
    let parts: Vec<&str> = s.split(',').map(|p| p.trim()).collect();
    if parts.len() != N {
        return None;
    }
    let mut out = [0.0f32; N];
    for (i, p) in parts.iter().enumerate() {
        out[i] = p.parse().ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{EntityKind, EntityWorld};

    fn world_with_cube() -> (EntityWorld, crate::entity::EntityId) {
        let mut w = EntityWorld::new("t");
        let id = w.insert("cube", "Cube", EntityKind::Mesh);
        (w, id)
    }

    #[test]
    fn registry_order_matches_all() {
        assert_eq!(registry().len(), KIND_ORDER.len());
        for (i, sch) in registry().iter().enumerate() {
            assert_eq!(sch.kind, KIND_ORDER[i]);
            assert_eq!(sch.unique, sch.kind.unique_per_entity());
            assert!(!sch.fields.is_empty());
            for f in sch.fields {
                assert!(
                    f.ty.accepts(&f.default_value()),
                    "{} 默认值类型不符",
                    f.name
                );
            }
        }
    }

    #[test]
    fn roundtrip_every_component_through_data() {
        let (mut w, id) = world_with_cube();
        let e = w.get_mut(id).unwrap();
        for &kind in KIND_ORDER {
            if kind == ComponentKind::Transform {
                continue;
            }
            let idx = add_default(e, kind).unwrap();
            // 改一个字段，确保不是“全默认也能过”。
            let first = schema(kind).fields[0];
            let v = match first.ty {
                FieldType::Text => FieldValue::Text("x".into()),
                FieldType::F32 => FieldValue::F32(2.5),
                FieldType::I32 => FieldValue::I32(7),
                FieldType::U32 => FieldValue::U32(9),
                FieldType::Bool => FieldValue::Bool(true),
                FieldType::Color => FieldValue::Color(0x123456),
                FieldType::Vec3 => FieldValue::Vec3([1.0, 2.0, 3.0]),
                FieldType::Vec2 => FieldValue::Vec2([4.0, 5.0]),
                FieldType::Choice(_) => FieldValue::Choice(1),
            };
            let v = first.sanitize(v).unwrap();
            set_field(e, kind, idx, first.name, v).unwrap();
            let data = ComponentData::from_entity(e, kind, idx).unwrap();
            let before = e.clone();
            let mut clone = e.clone();
            // 清掉同类组件后按快照重建，应逐字段相同。
            for i in (0..count(&clone, kind)).rev() {
                remove_at(&mut clone, kind, i).unwrap();
            }
            data.apply_to(&mut clone).unwrap();
            assert_eq!(clone, before, "{kind:?} 快照往返不等");
        }
    }

    #[test]
    fn unique_component_is_rejected_twice() {
        let (mut w, id) = world_with_cube();
        let e = w.get_mut(id).unwrap();
        assert!(add_default(e, ComponentKind::Ui).is_ok());
        let err = add_default(e, ComponentKind::Ui).unwrap_err();
        assert!(err.contains("仅一个"), "{err}");
        // Camera 可多实例。
        assert!(add_default(e, ComponentKind::Camera).is_ok());
        assert!(add_default(e, ComponentKind::Camera).is_ok());
        assert_eq!(count(e, ComponentKind::Camera), 2);
    }

    #[test]
    fn set_field_clamps_and_rejects_wrong_type() {
        let (mut w, id) = world_with_cube();
        let e = w.get_mut(id).unwrap();
        add_default(e, ComponentKind::Light).unwrap();
        set_field(
            e,
            ComponentKind::Light,
            0,
            "intensity",
            FieldValue::F32(1e9),
        )
        .unwrap();
        assert_eq!(e.lights[0].intensity, 64.0);
        let err = set_field(e, ComponentKind::Light, 0, "intensity", FieldValue::Bool(true))
            .unwrap_err();
        assert!(err.contains("需要 f32"), "{err}");
        // 失败不改值。
        assert_eq!(e.lights[0].intensity, 64.0);
    }

    #[test]
    fn transform_is_inherent() {
        let (mut w, id) = world_with_cube();
        let e = w.get_mut(id).unwrap();
        assert_eq!(count(e, ComponentKind::Transform), 1);
        assert!(add_default(e, ComponentKind::Transform).is_err());
        assert!(remove_at(e, ComponentKind::Transform, 0).is_err());
    }

    #[test]
    fn physics_is_hidden_from_menu_and_parses_as_rigidbody() {
        // D22 定案：菜单/写盘只留 Rigidbody，Physics 仅作老数据读入别名。
        assert!(!ComponentKind::all().contains(&ComponentKind::Physics));
        assert!(ComponentKind::all().contains(&ComponentKind::Rigidbody));
        assert_eq!(ComponentKind::all().len(), KIND_ORDER.len() - 1);
        assert!(!ComponentKind::Physics.in_menu());
        assert!(ComponentKind::Rigidbody.in_menu());
        // 老场景写 Physics / 物理 → 映射到 Rigidbody（并打一条 legacy 日志）。
        assert_eq!(
            ComponentKind::parse("Physics"),
            Some(ComponentKind::Rigidbody)
        );
        assert_eq!(
            ComponentKind::parse("physics"),
            Some(ComponentKind::Rigidbody)
        );
        assert_eq!(ComponentKind::parse("物理"), Some(ComponentKind::Rigidbody));
    }

    #[test]
    fn rigidbody_is_eleventh_after_particle_and_parses() {
        // 规格：菜单顺序 Transform…Particle，Rigidbody 紧跟 Particle（第 11 位）。
        assert_eq!(KIND_ORDER[9], ComponentKind::Particle);
        assert_eq!(KIND_ORDER[10], ComponentKind::Rigidbody);
        assert_eq!(ComponentKind::Rigidbody.as_str(), "Rigidbody");
        assert_eq!(
            ComponentKind::parse("rigidbody"),
            Some(ComponentKind::Rigidbody)
        );
        assert_eq!(
            ComponentKind::parse("刚体"),
            Some(ComponentKind::Rigidbody)
        );
        assert!(ComponentKind::Rigidbody.unique_per_entity());

        let sch = ComponentKind::Rigidbody.schema();
        assert_eq!(sch.fields.len(), 7);
        assert_eq!(sch.fields[0].name, "mass");
        assert_eq!(sch.fields[1].name, "drag");
        assert_eq!(sch.fields[2].name, "angular_drag");
        assert_eq!(sch.fields[3].name, "gravity");
        assert_eq!(sch.fields[4].name, "kinematic");
        assert_eq!(sch.fields[5].name, "freeze_rotation");
        assert_eq!(sch.fields[6].name, "enabled");
    }

    #[test]
    fn rigidbody_default_add_and_duplicate_rejected() {
        let (mut w, id) = world_with_cube();
        let e = w.get_mut(id).unwrap();

        let idx = add_default(e, ComponentKind::Rigidbody).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(count(e, ComponentKind::Rigidbody), 1);

        let r = &e.rigidbodies[0];
        assert_eq!(r.mass, 1.0);
        assert_eq!(r.drag, 0.0);
        assert_eq!(r.angular_drag, 0.05);
        assert!(r.gravity);
        assert!(!r.kinematic);
        assert!(!r.freeze_rotation);
        assert!(r.enabled);

        // 每实体唯一：第二次 add 报错且不改动。
        let err = add_default(e, ComponentKind::Rigidbody).unwrap_err();
        assert!(err.contains("仅一个"), "{err}");
        assert_eq!(count(e, ComponentKind::Rigidbody), 1);
    }

    #[test]
    fn rigidbody_set_field_clamps_and_rejects_wrong_type() {
        let (mut w, id) = world_with_cube();
        let e = w.get_mut(id).unwrap();
        add_default(e, ComponentKind::Rigidbody).unwrap();

        set_field(
            e,
            ComponentKind::Rigidbody,
            0,
            "mass",
            FieldValue::F32(99_999.0),
        )
        .unwrap();
        assert_eq!(e.rigidbodies[0].mass, 10_000.0);

        set_field(
            e,
            ComponentKind::Rigidbody,
            0,
            "drag",
            FieldValue::F32(500.0),
        )
        .unwrap();
        assert_eq!(e.rigidbodies[0].drag, 100.0);

        // 布尔字段可写。
        set_field(
            e,
            ComponentKind::Rigidbody,
            0,
            "kinematic",
            FieldValue::Bool(true),
        )
        .unwrap();
        assert!(e.rigidbodies[0].kinematic);

        // 类型错误：f32 字段收到 bool，报错且不改值。
        let err = set_field(
            e,
            ComponentKind::Rigidbody,
            0,
            "mass",
            FieldValue::Bool(true),
        )
        .unwrap_err();
        assert!(err.contains("需要 f32"), "{err}");
        assert_eq!(e.rigidbodies[0].mass, 10_000.0);
    }

    #[test]
    fn b21_physics_add_set_remove_and_component_data_roundtrip() {
        let mut world = crate::entity::EntityWorld::new("b21");
        let id = world.insert(
            "body",
            "物理体",
            crate::entity::EntityKind::Mesh,
        );
        let mut e = world.get_mut(id).unwrap();
        let idx = add_default(&mut e, ComponentKind::Physics).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(count(&e, ComponentKind::Physics), 1);
        assert!(e.physics.is_some());

        set_field(
            &mut e,
            ComponentKind::Physics,
            0,
            "mass",
            FieldValue::F32(7.5),
        )
        .unwrap();
        set_field(
            &mut e,
            ComponentKind::Physics,
            0,
            "gravity",
            FieldValue::F32(12.0),
        )
        .unwrap();
        set_field(
            &mut e,
            ComponentKind::Physics,
            0,
            "friction",
            FieldValue::F32(0.35),
        )
        .unwrap();
        set_field(
            &mut e,
            ComponentKind::Physics,
            0,
            "restitution",
            FieldValue::F32(0.6),
        )
        .unwrap();
        set_field(
            &mut e,
            ComponentKind::Physics,
            0,
            "is_static",
            FieldValue::Bool(true),
        )
        .unwrap();

        let p = e.physics.unwrap();
        assert_eq!(p.mass, 7.5);
        assert_eq!(p.gravity, 12.0);
        assert_eq!(p.friction, 0.35);
        assert_eq!(p.restitution, 0.6);
        assert!(p.is_static);

        // 通用 ComponentData 快照/恢复（场景序列化走同一通道）。
        let cd = ComponentData::from_entity(e, ComponentKind::Physics, 0).unwrap();
        let mut restored_world = crate::entity::EntityWorld::new("restore");
        let rid = restored_world.insert(
            "body",
            "物理体",
            crate::entity::EntityKind::Mesh,
        );
        let restored = restored_world.get_mut(rid).unwrap();
        cd.apply_to(restored).unwrap();
        assert_eq!(restored.physics, Some(p));

        remove_at(&mut e, ComponentKind::Physics, 0).unwrap();
        assert!(e.physics.is_none());
        assert_eq!(count(&e, ComponentKind::Physics), 0);

        // 唯一组件不能重复添加。
        add_default(&mut e, ComponentKind::Physics).unwrap();
        assert!(add_default(&mut e, ComponentKind::Physics).is_err());
    }

    #[test]
    fn inspector_enabled_field_only_on_disableable_components() {
        // Transform 是固有组件，不可禁用；Mesh/Script/Ui 等 schema 也没有 enabled 字段。
        assert!(schema(ComponentKind::Transform).enabled_field().is_none());
        assert!(schema(ComponentKind::Mesh).enabled_field().is_none());
        assert!(schema(ComponentKind::Script).enabled_field().is_none());
        // Camera/Light/Collider/Audio/Terrain/Rigidbody 头部启用勾选有 schema 字段支撑。
        for k in [
            ComponentKind::Camera,
            ComponentKind::Light,
            ComponentKind::Collider,
            ComponentKind::Audio,
            ComponentKind::Terrain,
            ComponentKind::Rigidbody,
        ] {
            assert!(
                schema(k).enabled_field().is_some(),
                "{k:?} 应有 enabled 字段"
            );
        }
    }

    #[test]
    fn parse_and_sanitize_accepts_valid_and_rejects_invalid() {
        let def = schema(ComponentKind::Light).field("intensity").unwrap();
        match parse_and_sanitize(def, "2.5") {
            Ok(FieldValue::F32(v)) => assert!((v - 2.5).abs() < 1e-6),
            other => panic!("合法数值应解析为 F32，实际 {other:?}"),
        }
        assert!(parse_and_sanitize(def, "not-a-number").is_err());
        let choice_def = schema(ComponentKind::Light).field("kind").unwrap();
        match parse_and_sanitize(choice_def, "0") {
            Ok(FieldValue::Choice(0)) => {}
            other => panic!("合法枚举下标应通过，实际 {other:?}"),
        }
        assert!(parse_and_sanitize(choice_def, "99").is_err());
    }

    #[test]
    fn every_component_kind_has_a_menu_group() {
        for k in ComponentKind::all() {
            assert!(!component_group(*k).is_empty(), "{k:?} 缺分组");
        }
    }
}
