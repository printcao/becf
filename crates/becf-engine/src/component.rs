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

use crate::entity::{VolumeCloudComp,
    AnimationComp, Animator2DComp, AnimatorComp, AudioComp, CameraComp, CanvasMode,
    Collider2DComp, Collider2DShape, ColliderComp, ColliderShape, Entity, LightComp, LightKind,
    BodyType2D, MeshRef, ParticleComp, PhysicsComp, Rigidbody2DComp, RigidbodyComp, ScriptComp,
    SpriteMaskComp, SpriteMaskMode, TerrainComp, TilemapComp, UiComp, UiSpace, UiWidget,
};
// P0-FX：Sky/Water/ProceduralMesh 的结构体、FIELDS 与 get/set 都在 scene_fx.rs。
pub use crate::scene_fx::{ProceduralMeshComp, SkyComp, WaterComp};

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
    /// 体积云（P0-E）：范围/密度/颜色/风，GPU 片层体积近似。
    VolumeCloud,
    /// 场景唯一音频监听器（Unity `AudioListener`）。
    AudioListener,
    /// 动画状态机（Unity `Animator`）：控制器/Avatar/速率/更新与裁剪模式。
    Animator,
    /// 旧版单剪辑动画（Unity `Animation`）：默认剪辑/循环/速率/自动播放。
    Animation,
    /// 2D 精灵渲染（Unity `SpriteRenderer`）：纹理/图集/PPU/排序层。
    Sprite,
    /// 2D 逐帧动画：帧序列/fps/loop/帧事件。
    SpriteAnimation,
    /// 2D 碰撞体（AABB；与 3D `Collider` 完全独立）。
    Collider2D,
    /// 2D 刚体（重力/速度/质量/阻尼/接地；与 3D `Rigidbody` 完全独立）。
    Rigidbody2D,
    /// 2D 瓦片地图（纹理/格子/帧表/原点/排序层；逐格 GPU 四边形）。
    Tilemap,
    /// 2D 动画状态机（状态表/转移/trigger/bool；切换改写 SpriteAnimation）。
    Animator2D,
    /// 2D 精灵遮罩（几何级矩形裁剪；inside 裁到矩形内 / outside 裁掉矩形内）。
    SpriteMask,
    /// 天空（P0-FX）：三段渐变 + 太阳盘/日晕，数据见 [`SkyComp`]。
    Sky,
    /// 水面（P0-FX）：解析波 + Fresnel/反射/泡沫/吸收/焦散，数据见 [`WaterComp`]。
    Water,
    /// 程序化网格（P0-FX）：icosphere 岩石 / 程序化棕榈，数据见 [`ProceduralMeshComp`]。
    ProceduralMesh,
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
    ComponentKind::VolumeCloud,
    ComponentKind::AudioListener,
    ComponentKind::Animator,
    ComponentKind::Animation,
    ComponentKind::Sprite,
    ComponentKind::SpriteAnimation,
    ComponentKind::Collider2D,
    ComponentKind::Rigidbody2D,
    ComponentKind::Tilemap,
    ComponentKind::Animator2D,
    ComponentKind::SpriteMask,
    ComponentKind::Sky,
    ComponentKind::Water,
    ComponentKind::ProceduralMesh,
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
    ComponentKind::VolumeCloud,
    ComponentKind::AudioListener,
    ComponentKind::Animator,
    ComponentKind::Animation,
    ComponentKind::Sprite,
    ComponentKind::SpriteAnimation,
    ComponentKind::Collider2D,
    ComponentKind::Rigidbody2D,
    ComponentKind::Tilemap,
    ComponentKind::Animator2D,
    ComponentKind::SpriteMask,
    ComponentKind::Sky,
    ComponentKind::Water,
    ComponentKind::ProceduralMesh,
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
            ComponentKind::VolumeCloud => "VolumeCloud",
            ComponentKind::AudioListener => "AudioListener",
            ComponentKind::Animator => "Animator",
            ComponentKind::Animation => "Animation",
            ComponentKind::Sprite => "Sprite",
            ComponentKind::SpriteAnimation => "SpriteAnimation",
            ComponentKind::Collider2D => "Collider2D",
            ComponentKind::Rigidbody2D => "Rigidbody2D",
            ComponentKind::Tilemap => "Tilemap",
            ComponentKind::Animator2D => "Animator2D",
            ComponentKind::SpriteMask => "SpriteMask",
            ComponentKind::Sky => "Sky",
            ComponentKind::Water => "Water",
            ComponentKind::ProceduralMesh => "ProceduralMesh",
        }
    }

    /// 中文/英文/场景关键字容错解析（大小写不敏感，`_`/`-`/空格归一）。
    ///
    /// Unity 组件名（`BoxCollider`/`AudioSource`/`MeshRenderer` …）也在这里归一，
    /// 让 BECF / Lua / Python / C# 四语言用 Unity 原名即可 AddComponent。
    pub fn parse(s: &str) -> Option<Self> {
        let t = s.trim().to_ascii_lowercase();
        // 归一：去掉下划线/连字符/空格（`Box_Collider`、`audio source` 都能命中）。
        let t: String = t
            .chars()
            .filter(|c| !matches!(c, '_' | '-' | ' ' | '\t'))
            .collect();
        Some(match t.as_str() {
            "transform" | "变换" | "位置" => ComponentKind::Transform,
            "mesh" | "模型" | "网格" | "model" | "meshrenderer" | "skinnedmeshrenderer" => {
                ComponentKind::Mesh
            }
            // Unity `SpriteRenderer` 是 2D 精灵，不是网格：归一到 Sprite。
            "sprite" | "spriterenderer" | "精灵" | "精灵渲染器" => ComponentKind::Sprite,
            "spriteanimation" | "spriteanim" | "2danimator" | "2danimation"
            | "逐帧动画" | "精灵动画" => ComponentKind::SpriteAnimation,
            "camera" | "相机" => ComponentKind::Camera,
            "light" | "灯光" | "光源" | "光" => ComponentKind::Light,
            "script" | "脚本" | "becf" => ComponentKind::Script,
            "ui" | "界面" | "uiwidget" => ComponentKind::Ui,
            // Unity 四个碰撞体 + CharacterController 都落到 Collider（形状见
            // `unity_shape_hint`，由 `RuntimeApi::add_component` 之后的 api_call 补写）。
            "collider" | "碰撞" | "碰撞体" | "boxcollider" | "spherecollider"
            | "capsulecollider" | "meshcollider" | "charactercontroller" => {
                ComponentKind::Collider
            }
            "audio" | "音频" | "声音" | "audiosource" => ComponentKind::Audio,
            "terrain" | "地形" => ComponentKind::Terrain,
            "particle" | "粒子" | "特效" => ComponentKind::Particle,
            "rigidbody" | "刚体" => ComponentKind::Rigidbody,
            "audiolistener" | "listener" | "监听器" => ComponentKind::AudioListener,
            "volumecloud" | "cloud" | "体积云" | "云" => ComponentKind::VolumeCloud,
            // Unity 动画：Animator（状态机）与旧版 Animation（单剪辑）分开注册。
            "animator" | "animatorcontroller" | "动画器" | "状态机" => ComponentKind::Animator,
            "animation" | "animationcomponent" | "动画" | "动画组件" | "legacyanimation" => {
                ComponentKind::Animation
            }
            // D22：老场景里的 `Physics` 一律映射到 `Rigidbody`，只保留一次提示日志。
            "physics" | "物理" => {
                eprintln!("[component] Physics→Rigidbody legacy");
                ComponentKind::Rigidbody
            }
            // 2D 物理最小集：与 3D Collider/Rigidbody 完全独立，别名归一后命中。
            "collider2d" | "boxcollider2d" | "碰撞体2d" | "2d碰撞体" => {
                ComponentKind::Collider2D
            }
            "rigidbody2d" | "刚体2d" | "body2d" => ComponentKind::Rigidbody2D,
            // 2D 瓦片地图与 2D 动画状态机。
            "tilemap" | "tilemap2d" | "瓦片地图" | "瓦片" | "tile" => {
                ComponentKind::Tilemap
            }
            "animator2d" | "animator2dstate" | "2d状态机" | "精灵状态机" | "动画状态机2d" => {
                ComponentKind::Animator2D
            }
            // 2D 精灵矩形遮罩（几何裁剪，非 stencil/CPU 像素）。
            "spritemask" | "mask2d" | "精灵遮罩" | "遮罩" => ComponentKind::SpriteMask,
            // P0-FX：天空 / 水面 / 程序化网格（下划线、空格已在归一化阶段去掉）。
            "sky" | "天空" | "天穹" => ComponentKind::Sky,
            "water" | "水面" | "水体" | "水" => ComponentKind::Water,
            "proceduralmesh" | "procedural_mesh" | "proc_mesh" | "程序化网格"
            | "程序化模型" => ComponentKind::ProceduralMesh,
            _ => return None,
        })
    }

    /// Unity 碰撞体名 → `Collider.shape` 的 choice 名。
    ///
    /// `parse` 只返回 `Collider` 这个 kind（形状是字段），所以脚本写
    /// `AddComponent("SphereCollider")` 时由宿主在这里补写形状，避免“加了球碰撞体
    /// 却拿到 Box”。
    pub fn unity_shape_hint(name: &str) -> Option<&'static str> {
        let t: String = name
            .trim()
            .to_ascii_lowercase()
            .chars()
            .filter(|c| !matches!(c, '_' | '-' | ' ' | '\t'))
            .collect();
        Some(match t.as_str() {
            "boxcollider" => "box",
            "spherecollider" => "sphere",
            "capsulecollider" | "charactercontroller" => "capsule",
            "meshcollider" => "mesh",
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
            | ComponentKind::Terrain
            | ComponentKind::Rigidbody
            | ComponentKind::Physics
            | ComponentKind::AudioListener
            | ComponentKind::Animator
            | ComponentKind::Animation
            | ComponentKind::Sprite
            | ComponentKind::SpriteAnimation
            | ComponentKind::Rigidbody2D
            | ComponentKind::Tilemap
            | ComponentKind::Animator2D
            | ComponentKind::SpriteMask => true,
            ComponentKind::Camera | ComponentKind::Light | ComponentKind::Script | ComponentKind::Collider
            | ComponentKind::Particle | ComponentKind::VolumeCloud | ComponentKind::Audio
            | ComponentKind::Collider2D | ComponentKind::Sky | ComponentKind::Water
            | ComponentKind::ProceduralMesh => false,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 字段类型 / 值 / 定义
// ─────────────────────────────────────────────────────────────────────────────

pub const LIGHT_KINDS: &[&str] = &["directional", "point", "spot", "ambient"];
/// 阴影贴图尺寸选项（Choice 下标 = 数组位置；结构体里存实际像素值）。
pub const SHADOW_SIZES: &[&str] = &["1024", "2048", "4096"];

/// 实际像素尺寸 → Choice 下标（未知值回落到 1024=0）。
fn shadow_size_index(size: i32) -> u8 {
    SHADOW_SIZES
        .iter()
        .position(|s| s.parse::<i32>() == Ok(size))
        .unwrap_or(0) as u8
}

/// Choice 下标 → 实际像素尺寸（越界回落 1024）。
fn shadow_size_value(index: u8) -> i32 {
    SHADOW_SIZES
        .get(index as usize)
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(1024)
}
pub const UI_SPACES: &[&str] = &["screen", "world"];
pub const UI_WIDGETS: &[&str] = &["text", "button", "image", "panel", "canvas"];
/// Canvas 渲染模式（Unity RenderMode）。
pub const CANVAS_MODES: &[&str] = &["overlay", "screen_space_camera", "world_space"];
pub const COLLIDER_SHAPES: &[&str] = &["box", "sphere", "capsule", "mesh"];
/// 2D 碰撞体形状（本批只求解 aabb；circle 仅存值）。
pub const COLLIDER2D_SHAPES: &[&str] = &["aabb", "circle"];
/// 2D 刚体类型（顺序 = `BodyType2D::index`）。
pub const BODY_TYPE2D: &[&str] = &["static", "kinematic", "dynamic"];
/// SpriteMask 裁剪模式：`inside`=只保留遮罩矩形内；`outside`=去掉遮罩矩形内。
pub const SPRITE_MASK_MODES: &[&str] = &["inside", "outside"];
/// 相机投影模式（Unity `Camera.orthographic`）。
pub const CAMERA_PROJECTIONS: &[&str] = &["Perspective", "Orthographic"];
/// Unity `AudioRolloffMode`。
pub const AUDIO_ROLLOFF: &[&str] = &["logarithmic", "linear", "inverse"];
/// Unity `AnimatorUpdateMode`。
pub const ANIMATOR_UPDATE_MODES: &[&str] = &["normal", "animate_physics", "unscaled_time"];
/// Unity `AnimatorCullingMode`。
pub const ANIMATOR_CULLING_MODES: &[&str] =
    &["always_animate", "cull_update_transforms", "cull_completely"];
/// Unity `WrapMode`（旧版 Animation）。
pub const ANIMATION_WRAP_MODES: &[&str] = &["once", "loop", "ping_pong", "clamp_forever"];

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
        ComponentKind::Audio | ComponentKind::AudioListener => "音频",
        ComponentKind::Terrain => "地形",
        ComponentKind::VolumeCloud => "体积云",
        ComponentKind::Animator | ComponentKind::Animation => "动画",
        ComponentKind::Sprite => "渲染",
        ComponentKind::SpriteAnimation => "动画",
        ComponentKind::Collider2D | ComponentKind::Rigidbody2D => "物理",
        ComponentKind::Tilemap => "渲染",
        ComponentKind::Animator2D => "动画",
        ComponentKind::SpriteMask => "渲染",
        // P0-FX：天空/水面/程序化网格都属于渲染表现层（菜单分组由数据驱动）。
        ComponentKind::Sky | ComponentKind::Water | ComponentKind::ProceduralMesh => "渲染",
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

pub(crate) const fn fld(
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

pub(crate) const fn fld_r(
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
    // Unity `Renderer.enabled`：与 `visible` 是同一状态的两个入口（别名），
    // 这里放在 `visible` 之前，保证老场景里显式的 `visible false` 仍然生效。
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("visible", "可见", FieldType::Bool, FieldValueRef::Bool(true)),
    // LOD：按相机距离切换简模段（同 volume）。0 阈值 = 不切换。
    fld("lod1_segment", "LOD1 段", FieldType::Text, FieldValueRef::Text("")),
    fld_r("lod1_distance", "LOD1 距离", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 100000.0, 0.5),
    fld("lod2_segment", "LOD2 段", FieldType::Text, FieldValueRef::Text("")),
    fld_r("lod2_distance", "LOD2 距离", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 100000.0, 0.5),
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
    // 2D：投影模式与正交半高（老场景不写 = Perspective，行为不变）。
    fld(
        "projection",
        "投影",
        FieldType::Choice(CAMERA_PROJECTIONS),
        FieldValueRef::Choice(0),
    ),
    fld_r(
        "ortho_size",
        "正交半高",
        FieldType::F32,
        FieldValueRef::F32(5.0),
        0.01,
        10000.0,
        0.1,
    ),
    // M-B：相机俯仰（度，正=抬头）。默认 0 = 水平，序列化端按"默认值不写"
    // 规则省略该 token，旧 `.bscene` 逐字节不变。
    fld_r(
        "pitch",
        "俯仰(°)",
        FieldType::F32,
        FieldValueRef::F32(0.0),
        -89.0,
        89.0,
        1.0,
    ),
    // 2D 高级相机：跟随/边界/像素对齐（纯位置计算，不改投影）。
    fld("follow", "跟随目标(scene_id)", FieldType::Text, FieldValueRef::Text("")),
    fld_r(
        "follow_smooth",
        "跟随平滑(0=硬跟随)",
        FieldType::F32,
        FieldValueRef::F32(0.0),
        0.0,
        100.0,
        0.1,
    ),
    fld_r("bounds_min_x", "边界最小X", FieldType::F32, FieldValueRef::F32(0.0), -100000.0, 100000.0, 0.5),
    fld_r("bounds_min_y", "边界最小Y", FieldType::F32, FieldValueRef::F32(0.0), -100000.0, 100000.0, 0.5),
    fld_r("bounds_max_x", "边界最大X", FieldType::F32, FieldValueRef::F32(0.0), -100000.0, 100000.0, 0.5),
    fld_r("bounds_max_y", "边界最大Y", FieldType::F32, FieldValueRef::F32(0.0), -100000.0, 100000.0, 0.5),
    fld("pixel_perfect", "像素对齐", FieldType::Bool, FieldValueRef::Bool(false)),
    fld_r(
        "pixels_per_unit",
        "像素对齐PPU",
        FieldType::F32,
        FieldValueRef::F32(32.0),
        0.01,
        4096.0,
        1.0,
    ),
];

static LIGHT_FIELDS: &[FieldDef] = &[
    fld("kind", "类型", FieldType::Choice(LIGHT_KINDS), FieldValueRef::Choice(0)),
    fld("color", "颜色", FieldType::Color, FieldValueRef::Color(0xFFFFFF)),
    fld_r("intensity", "强度", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 64.0, 0.05),
    fld("shadow", "投射阴影", FieldType::Bool, FieldValueRef::Bool(true)),
    fld_r("range", "范围(0=无限)", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 100_000.0, 0.5),
    fld_r("cone", "锥角(°)", FieldType::F32, FieldValueRef::F32(30.0), 1.0, 179.0, 1.0),
    fld_r("pitch", "俯仰(°)", FieldType::F32, FieldValueRef::F32(45.0), -90.0, 90.0, 1.0),
    // 阴影（P0-FX）：贴图尺寸/PCF 采样/深度与斜率偏移/级联数。
    fld(
        "shadow_size",
        "阴影贴图尺寸",
        FieldType::Choice(SHADOW_SIZES),
        FieldValueRef::Choice(0),
    ),
    fld_r("shadow_pcf", "PCF采样", FieldType::I32, FieldValueRef::I32(3), 0.0, 16.0, 1.0),
    fld_r(
        "depth_bias",
        "深度偏移",
        FieldType::F32,
        FieldValueRef::F32(0.0015),
        0.0,
        0.1,
        0.0001,
    ),
    fld_r(
        "slope_bias",
        "斜率偏移",
        FieldType::F32,
        FieldValueRef::F32(1.0),
        0.0,
        10.0,
        0.05,
    ),
    fld_r(
        "shadow_cascades",
        "阴影级联数",
        FieldType::I32,
        FieldValueRef::I32(1),
        1.0,
        4.0,
        1.0,
    ),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

static SCRIPT_FIELDS: &[FieldDef] = &[
    fld("event", "事件", FieldType::Text, FieldValueRef::Text("start")),
    fld("path", "脚本路径", FieldType::Text, FieldValueRef::Text("")),
    // Unity `Behaviour.enabled`：禁用后 Play 不派发 start/update。
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

static UI_FIELDS: &[FieldDef] = &[
    fld("widget", "控件", FieldType::Choice(UI_WIDGETS), FieldValueRef::Choice(0)),
    // ── Canvas（widget=canvas 时生效；Graphic 继承父 Canvas）──
    fld(
        "render_mode",
        "渲染模式",
        FieldType::Choice(CANVAS_MODES),
        FieldValueRef::Choice(0),
    ),
    fld("camera", "绑定相机", FieldType::Text, FieldValueRef::Text("")),
    fld("sorting_order", "排序", FieldType::I32, FieldValueRef::I32(0)),
    // ── RectTransform（UI 坐标原点左下、y 向上，同 Unity）──
    fld("anchor", "锚点左下", FieldType::Vec2, FieldValueRef::Vec2([0.0, 0.0])),
    fld("anchor_max", "锚点右上", FieldType::Vec2, FieldValueRef::Vec2([0.0, 0.0])),
    fld("pivot", "轴心", FieldType::Vec2, FieldValueRef::Vec2([0.0, 1.0])),
    fld("pos", "位置", FieldType::Vec2, FieldValueRef::Vec2([0.0, 0.0])),
    fld("size", "尺寸", FieldType::Vec2, FieldValueRef::Vec2([200.0, 80.0])),
    // ── Graphic ──
    // 旧字段：`space` 是 render_mode 之前的口径，保留读取（GAP-UI-03）。
    fld("space", "空间(旧)", FieldType::Choice(UI_SPACES), FieldValueRef::Choice(0)),
    fld("text", "文本", FieldType::Text, FieldValueRef::Text("")),
    fld("color", "颜色", FieldType::Color, FieldValueRef::Color(0xFFFFFF)),
    fld_r("font_size", "字号", FieldType::F32, FieldValueRef::F32(16.0), 4.0, 200.0, 1.0),
    fld("layer", "层级", FieldType::I32, FieldValueRef::I32(0)),
    fld("visible", "可见", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("interactable", "可交互", FieldType::Bool, FieldValueRef::Bool(true)),
];

static COLLIDER_FIELDS: &[FieldDef] = &[
    fld("shape", "形状", FieldType::Choice(COLLIDER_SHAPES), FieldValueRef::Choice(0)),
    fld("size", "盒尺寸", FieldType::Vec3, FieldValueRef::Vec3([1.0, 1.0, 1.0])),
    fld_r("radius", "半径", FieldType::F32, FieldValueRef::F32(0.5), 0.0, 10_000.0, 0.05),
    fld_r("height", "高度", FieldType::F32, FieldValueRef::F32(2.0), 0.0, 10_000.0, 0.05),
    fld("trigger", "触发器", FieldType::Bool, FieldValueRef::Bool(false)),
    fld("layer", "碰撞层", FieldType::U32, FieldValueRef::U32(1)),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
    fld_r("friction", "摩擦", FieldType::F32, FieldValueRef::F32(0.5), 0.0, 1.0, 0.05),
    fld_r("restitution", "弹性(反弹)", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 1.0, 0.05),
];

static AUDIO_FIELDS: &[FieldDef] = &[
    fld("clip", "音频资源", FieldType::Text, FieldValueRef::Text("")),
    fld("output", "输出混音组", FieldType::Text, FieldValueRef::Text("")),
    fld("mute", "静音", FieldType::Bool, FieldValueRef::Bool(false)),
    fld_r("pitch", "音高", FieldType::F32, FieldValueRef::F32(1.0), 0.01, 3.0, 0.01),
    fld("play_on_awake", "唤醒即播放", FieldType::Bool, FieldValueRef::Bool(false)),
    fld_r("spatial_blend", "2D/3D 混合", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 1.0, 0.01),
    fld_r("doppler_level", "多普勒", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 5.0, 0.05),
    fld("rolloff_mode", "衰减模式", FieldType::Choice(AUDIO_ROLLOFF), FieldValueRef::Choice(0)),
    fld_r("max_dist", "最大距离", FieldType::F32, FieldValueRef::F32(500.0), 0.0, 100000.0, 1.0),
    fld_r("priority", "优先级", FieldType::U32, FieldValueRef::U32(128), 0.0, 255.0, 1.0),
    fld_r("pan_stereo", "立体声平衡", FieldType::F32, FieldValueRef::F32(0.0), -1.0, 1.0, 0.01),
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
    // P0-E：真实高度场参数（网格由 terrain_mesh 生成）。
    fld("height_seed", "高度种子", FieldType::U32, FieldValueRef::U32(1337)),
    fld_r(
        "noise_scale",
        "噪声频率",
        FieldType::F32,
        FieldValueRef::F32(0.08),
        0.001,
        4.0,
        0.005,
    ),
    fld("height_offset", "基准高度", FieldType::F32, FieldValueRef::F32(0.0)),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

static AUDIO_LISTENER_FIELDS: &[FieldDef] = &[
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
    fld_r("volume", "监听器音量", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 4.0, 0.01),
];

/// Animator（Unity `Animator`）字段。
///
/// 阶段一仅数据层：控制器/Avatar 资产引用、速率、根运动、更新与裁剪模式。
/// 运行时状态（当前状态/时间/播放中）不写盘，待 scene_runtime/editor_render
/// 接线时再以运行时字段暴露（与 Particle 的 `emitting` 同口径）。
static ANIMATOR_FIELDS: &[FieldDef] = &[
    fld("controller", "控制器(状态机)", FieldType::Text, FieldValueRef::Text("")),
    fld("avatar", "Avatar/骨架", FieldType::Text, FieldValueRef::Text("")),
    fld_r("speed", "播放速率", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 10.0, 0.05),
    fld("apply_root_motion", "应用根运动", FieldType::Bool, FieldValueRef::Bool(false)),
    fld(
        "update_mode",
        "更新模式",
        FieldType::Choice(ANIMATOR_UPDATE_MODES),
        FieldValueRef::Choice(0),
    ),
    fld(
        "culling_mode",
        "裁剪模式",
        FieldType::Choice(ANIMATOR_CULLING_MODES),
        FieldValueRef::Choice(0),
    ),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

/// 旧版 Animation（Unity `Animation`）字段。
static ANIMATION_FIELDS: &[FieldDef] = &[
    fld("clip", "默认剪辑", FieldType::Text, FieldValueRef::Text("")),
    fld("clips", "剪辑列表(逗号分隔)", FieldType::Text, FieldValueRef::Text("")),
    fld("play_on_awake", "唤醒即播放", FieldType::Bool, FieldValueRef::Bool(true)),
    fld(
        "wrap_mode",
        "循环模式",
        FieldType::Choice(ANIMATION_WRAP_MODES),
        FieldValueRef::Choice(0),
    ),
    fld_r("speed", "播放速率", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 10.0, 0.05),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

/// 2D 精灵（Unity `SpriteRenderer`）。字段口径见 `docs/2d/2D-组件字段与无头op契约.md`。
static SPRITE_FIELDS: &[FieldDef] = &[
    fld("texture", "纹理", FieldType::Text, FieldValueRef::Text("")),
    fld_r("cell_w", "单元格宽(px)", FieldType::I32, FieldValueRef::I32(0), 0.0, 8192.0, 1.0),
    fld_r("cell_h", "单元格高(px)", FieldType::I32, FieldValueRef::I32(0), 0.0, 8192.0, 1.0),
    fld_r("columns", "列数", FieldType::I32, FieldValueRef::I32(0), 0.0, 1024.0, 1.0),
    fld_r("rows", "行数", FieldType::I32, FieldValueRef::I32(0), 0.0, 1024.0, 1.0),
    fld_r("frame", "帧", FieldType::I32, FieldValueRef::I32(0), -1.0, 1_000_000.0, 1.0),
    fld("region", "子矩形x,y,w,h", FieldType::Text, FieldValueRef::Text("")),
    fld("pivot", "轴心", FieldType::Vec2, FieldValueRef::Vec2([0.5, 0.5])),
    fld_r(
        "pixels_per_unit",
        "PPU",
        FieldType::F32,
        FieldValueRef::F32(32.0),
        0.01,
        4096.0,
        1.0,
    ),
    fld("sorting_layer", "排序层", FieldType::Text, FieldValueRef::Text("Default")),
    fld_r("order", "层内顺序", FieldType::I32, FieldValueRef::I32(0), -100000.0, 100000.0, 1.0),
    fld("color", "乘色", FieldType::Color, FieldValueRef::Color(0xFFFFFF)),
    fld("flip_x", "水平翻转", FieldType::Bool, FieldValueRef::Bool(false)),
    fld("flip_y", "垂直翻转", FieldType::Bool, FieldValueRef::Bool(false)),
    fld("visible", "可见", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
    // 九宫格切片 "l,t,r,b"（像素）；全 0/空 = 关闭。
    fld("nine_slice", "九宫格 l,t,r,b", FieldType::Text, FieldValueRef::Text("")),
];

/// 2D 逐帧动画。
static SPRITE_ANIM_FIELDS: &[FieldDef] = &[
    fld("clip", "剪辑", FieldType::Text, FieldValueRef::Text("")),
    fld_r("row", "动作行", FieldType::I32, FieldValueRef::I32(0), -1.0, 1024.0, 1.0),
    fld("frames", "帧列列表", FieldType::Text, FieldValueRef::Text("")),
    fld_r("fps", "帧率", FieldType::F32, FieldValueRef::F32(8.0), 0.0, 240.0, 1.0),
    fld("loop", "循环", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("playing", "播放中", FieldType::Bool, FieldValueRef::Bool(false)),
    fld_r("speed", "倍速", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 16.0, 0.05),
    fld("sequence", "多文件序列", FieldType::Text, FieldValueRef::Text("")),
    fld("autoplay", "自动播放", FieldType::Bool, FieldValueRef::Bool(false)),
    fld("events", "帧事件", FieldType::Text, FieldValueRef::Text("")),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

/// 2D 碰撞体（AABB 最小集）。字段顺序即契约顺序，勿改名。
static COLLIDER2D_FIELDS: &[FieldDef] = &[
    fld(
        "shape",
        "形状",
        FieldType::Choice(COLLIDER2D_SHAPES),
        FieldValueRef::Choice(0),
    ),
    fld_r("size_x", "宽", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 10_000.0, 0.1),
    fld_r("size_y", "高", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 10_000.0, 0.1),
    fld_r("offset_x", "中心偏移X", FieldType::F32, FieldValueRef::F32(0.0), -10_000.0, 10_000.0, 0.1),
    fld_r("offset_y", "中心偏移Y", FieldType::F32, FieldValueRef::F32(0.0), -10_000.0, 10_000.0, 0.1),
    fld("is_trigger", "触发器", FieldType::Bool, FieldValueRef::Bool(false)),
    fld_r("layer", "层(0-7)", FieldType::U32, FieldValueRef::U32(0), 0.0, 7.0, 1.0),
    fld_r("mask", "碰撞掩码", FieldType::U32, FieldValueRef::U32(255), 0.0, 255.0, 1.0),
    fld_r("friction", "摩擦", FieldType::F32, FieldValueRef::F32(0.5), 0.0, 1.0, 0.05),
    fld_r("restitution", "弹性(反弹)", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 1.0, 0.05),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

/// 2D 刚体（最小集）。`grounded` 由求解器写回但仍可随场景存盘。
static RIGIDBODY2D_FIELDS: &[FieldDef] = &[
    fld("body_type", "刚体类型", FieldType::Choice(BODY_TYPE2D), FieldValueRef::Choice(2)),
    fld_r(
        "gravity_scale",
        "重力倍率",
        FieldType::F32,
        FieldValueRef::F32(1.0),
        -100.0,
        100.0,
        0.1,
    ),
    fld_r("velocity_x", "速度X", FieldType::F32, FieldValueRef::F32(0.0), -10000.0, 10000.0, 0.1),
    fld_r("velocity_y", "速度Y", FieldType::F32, FieldValueRef::F32(0.0), -10000.0, 10000.0, 0.1),
    fld_r("mass", "质量", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 10_000.0, 0.1),
    fld_r("drag", "线性阻尼", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 100.0, 0.1),
    // 旋转/角速度（弧度/秒，与 Transform.yaw 同单位）；锁定旋转默认 true 兼容老场景。
    fld_r("angular_velocity", "角速度(rad/s)", FieldType::F32, FieldValueRef::F32(0.0), -100.0, 100.0, 0.1),
    fld("lock_rotation", "锁定旋转", FieldType::Bool, FieldValueRef::Bool(true)),
    // 连续碰撞检测（快子弹）：按上一帧→本帧扫掠，首次接触即停。
    fld("ccd", "连续碰撞(CCD)", FieldType::Bool, FieldValueRef::Bool(false)),
    fld("grounded", "接地(运行期)", FieldType::Bool, FieldValueRef::Bool(false)),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

/// 2D 瓦片地图。字段顺序即契约顺序（与 [`TilemapComp`] 一致）。
/// `tiles` 行方向：`;`/换行分行，第一行=网格最底行；`-1`=空格。
static TILEMAP_FIELDS: &[FieldDef] = &[
    fld("texture", "纹理", FieldType::Text, FieldValueRef::Text("")),
    fld_r("tile_w", "格宽(px)", FieldType::I32, FieldValueRef::I32(16), 1.0, 8192.0, 1.0),
    fld_r("tile_h", "格高(px)", FieldType::I32, FieldValueRef::I32(16), 1.0, 8192.0, 1.0),
    fld_r("columns", "图集列数(0=自动)", FieldType::I32, FieldValueRef::I32(0), 0.0, 1024.0, 1.0),
    fld_r("rows", "图集行数(0=自动)", FieldType::I32, FieldValueRef::I32(0), 0.0, 1024.0, 1.0),
    fld("tiles", "瓦片帧表(;或换行分行,-1空)", FieldType::Text, FieldValueRef::Text("")),
    fld_r(
        "pixels_per_unit",
        "PPU",
        FieldType::F32,
        FieldValueRef::F32(32.0),
        0.01,
        4096.0,
        1.0,
    ),
    fld_r("origin_x", "原点X", FieldType::F32, FieldValueRef::F32(0.0), -100000.0, 100000.0, 0.5),
    fld_r("origin_y", "原点Y", FieldType::F32, FieldValueRef::F32(0.0), -100000.0, 100000.0, 0.5),
    fld("sorting_layer", "排序层", FieldType::Text, FieldValueRef::Text("Background")),
    fld_r("order", "层内顺序", FieldType::I32, FieldValueRef::I32(0), -100000.0, 100000.0, 1.0),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("tile_tints", "逐格染色(-或RRGGBB[AA])", FieldType::Text, FieldValueRef::Text("")),
    fld("autotile", "自动拼接(off/mask4)", FieldType::Text, FieldValueRef::Text("off")),
];

/// 2D 动画状态机。`current` 为运行期写回字段（仍可随场景存盘，缺省取 default_state）。
static ANIMATOR2D_FIELDS: &[FieldDef] = &[
    fld("states", "状态表 name:row:frames;...", FieldType::Text, FieldValueRef::Text("")),
    fld("default_state", "默认状态", FieldType::Text, FieldValueRef::Text("idle")),
    fld("transitions", "转移 from->to:trigger/bool", FieldType::Text, FieldValueRef::Text("")),
    fld("playing", "播放中", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("current", "当前状态(运行期)", FieldType::Text, FieldValueRef::Text("")),
];

/// 2D 精灵矩形遮罩（几何裁剪，非 stencil / 非 CPU 逐像素）。
/// 字段顺序即契约顺序，与 [`crate::entity::SpriteMaskComp`] 一致。
static SPRITE_MASK_FIELDS: &[FieldDef] = &[
    fld_r("size_x", "遮罩宽", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 10_000.0, 0.1),
    fld_r("size_y", "遮罩高", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 10_000.0, 0.1),
    fld_r("offset_x", "中心偏移X", FieldType::F32, FieldValueRef::F32(0.0), -10_000.0, 10_000.0, 0.1),
    fld_r("offset_y", "中心偏移Y", FieldType::F32, FieldValueRef::F32(0.0), -10_000.0, 10_000.0, 0.1),
    fld(
        "mode",
        "裁剪模式",
        FieldType::Choice(SPRITE_MASK_MODES),
        FieldValueRef::Choice(0),
    ),
    fld("sorting_layer", "排序层", FieldType::Text, FieldValueRef::Text("Default")),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

/// 体积云（P0-E）：范围 / 密度 / 颜色 / 风。
static CLOUD_FIELDS: &[FieldDef] = &[
    fld("size", "体积尺寸", FieldType::Vec3, FieldValueRef::Vec3([40.0, 16.0, 40.0])),
    fld_r("density", "密度", FieldType::F32, FieldValueRef::F32(0.55), 0.0, 1.0, 0.01),
    fld("color", "颜色", FieldType::Color, FieldValueRef::Color(0xF2F6FF)),
    fld("wind", "风", FieldType::Vec3, FieldValueRef::Vec3([0.6, 0.0, 0.2])),
    fld("seed", "形状种子", FieldType::U32, FieldValueRef::U32(7)),
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
];

/// Unity 风格粒子系统的扁平字段表（点号分组：main./emission./shape./vel./col./size./rot./noise./render.）。
///
/// 唯一来源是 [`crate::particles::field_table`]；这里落成 `FieldDef` 静态表，
/// 让 `.bscene` 序列化、Inspector、无头 `component`/`set_component`/`get_component`
/// 全走同一张 schema。
static PARTICLE_FIELDS: &[FieldDef] = &[
    fld_r("main.duration", "持续时间", FieldType::F32, FieldValueRef::F32(5.0), 0.0, 3600.0, 0.1),
    fld("main.looping", "循环", FieldType::Bool, FieldValueRef::Bool(true)),
    fld("main.prewarm", "预热", FieldType::Bool, FieldValueRef::Bool(false)),
    fld_r("main.start_delay", "起始延迟(最小,最大)", FieldType::Vec2, FieldValueRef::Vec2([0.0, 0.0]), 0.0, 60.0, 0.05),
    fld_r("main.start_lifetime", "生命(最小,最大)", FieldType::Vec2, FieldValueRef::Vec2([0.8, 1.4]), 0.0, 600.0, 0.05),
    fld_r("main.start_speed", "速度(最小,最大)", FieldType::Vec2, FieldValueRef::Vec2([1.5, 3.0]), 0.0, 1000.0, 0.05),
    fld_r("main.start_size", "尺寸(最小,最大)", FieldType::Vec2, FieldValueRef::Vec2([0.08, 0.22]), 0.0, 100.0, 0.01),
    fld("main.start_color", "起始颜色", FieldType::Color, FieldValueRef::Color(0xFFE0A0)),
    fld_r("main.gravity", "重力系数", FieldType::F32, FieldValueRef::F32(-0.4), -50.0, 50.0, 0.05),
    fld("main.space", "模拟空间", FieldType::Choice(crate::particles::SIM_SPACES), FieldValueRef::Choice(1)),
    fld_r("main.max_particles", "最大粒子数", FieldType::U32, FieldValueRef::U32(1000), 1.0, 200000.0, 1.0),
    fld("main.play_on_awake", "唤醒即播放", FieldType::Bool, FieldValueRef::Bool(true)),
    fld_r("main.simulation_speed", "模拟速度", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 20.0, 0.05),
    fld_r("emission.rate_over_time", "发射率/秒", FieldType::F32, FieldValueRef::F32(20.0), 0.0, 10000.0, 0.5),
    fld_r("emission.burst_count", "爆发条数", FieldType::U32, FieldValueRef::U32(1), 0.0, 32.0, 1.0),
    fld_r("emission.burst_time", "首条爆发时间", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 600.0, 0.05),
    fld_r("emission.burst_size", "首条爆发数量", FieldType::U32, FieldValueRef::U32(12), 0.0, 10000.0, 1.0),
    fld("shape.kind", "发射器形状", FieldType::Choice(crate::particles::SHAPE_KINDS), FieldValueRef::Choice(0)),
    fld_r("shape.radius", "半径", FieldType::F32, FieldValueRef::F32(0.35), 0.0, 500.0, 0.01),
    fld_r("shape.angle", "锥角", FieldType::F32, FieldValueRef::F32(25.0), 0.0, 180.0, 0.5),
    fld("shape.box", "盒尺寸", FieldType::Vec3, FieldValueRef::Vec3([1.0, 1.0, 1.0])),
    fld("shape.emit_from_edge", "仅从边缘发射", FieldType::Bool, FieldValueRef::Bool(false)),
    fld("vel.linear", "恒定速度", FieldType::Vec3, FieldValueRef::Vec3([0.0, 0.0, 0.0])),
    fld("vel.linear_rand", "速度随机", FieldType::Vec3, FieldValueRef::Vec3([0.0, 0.0, 0.0])),
    fld_r("vel.radial", "径向速度", FieldType::F32, FieldValueRef::F32(0.0), -100.0, 100.0, 0.05),
    fld_r("vel.speed_modifier", "速度倍率", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 20.0, 0.05),
    fld("col.mode", "颜色随生命", FieldType::Choice(crate::particles::COLOR_MODES), FieldValueRef::Choice(1)),
    fld("size.mode", "尺寸随生命", FieldType::Choice(crate::particles::SIZE_MODES), FieldValueRef::Choice(0)),
    fld_r("size.scale", "尺寸倍率", FieldType::F32, FieldValueRef::F32(1.0), 0.0, 50.0, 0.05),
    fld_r("rot.initial", "初始旋转(最小,最大)", FieldType::Vec2, FieldValueRef::Vec2([0.0, 0.0]), -360.0, 360.0, 1.0),
    fld_r("rot.angular", "角速度(最小,最大)", FieldType::Vec2, FieldValueRef::Vec2([0.0, 0.0]), -720.0, 720.0, 1.0),
    fld_r("noise.strength", "噪声强度", FieldType::F32, FieldValueRef::F32(0.0), 0.0, 100.0, 0.05),
    fld_r("noise.frequency", "噪声频率", FieldType::F32, FieldValueRef::F32(0.5), 0.0, 20.0, 0.05),
    fld_r("noise.scroll", "噪声滚动", FieldType::F32, FieldValueRef::F32(0.0), -20.0, 20.0, 0.05),
    fld("render.mode", "渲染模式", FieldType::Choice(crate::particles::RENDER_MODES), FieldValueRef::Choice(0)),
    fld("render.material", "材质/贴图(项目相对)", FieldType::Text, FieldValueRef::Text("")),
    fld("render.sort", "排序", FieldType::Choice(crate::particles::SORT_MODES), FieldValueRef::Choice(0)),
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
        unique: false,
        fields: COLLIDER_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Audio,
        label: "Audio 音频",
        unique: false,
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
    ComponentSchema {
        kind: ComponentKind::VolumeCloud,
        label: "VolumeCloud 体积云",
        unique: false,
        fields: CLOUD_FIELDS,
    },
    // 末尾顺序必须与 KIND_ORDER 一致（`registry_order_matches_all`）。
    ComponentSchema {
        kind: ComponentKind::AudioListener,
        label: "AudioListener 监听器",
        unique: true,
        fields: AUDIO_LISTENER_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Animator,
        label: "Animator 动画器",
        unique: true,
        fields: ANIMATOR_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Animation,
        label: "Animation 动画",
        unique: true,
        fields: ANIMATION_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Sprite,
        label: "Sprite 精灵",
        unique: true,
        fields: SPRITE_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::SpriteAnimation,
        label: "SpriteAnimation 逐帧动画",
        unique: true,
        fields: SPRITE_ANIM_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Collider2D,
        label: "Collider2D 2D碰撞体",
        unique: false,
        fields: COLLIDER2D_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Rigidbody2D,
        label: "Rigidbody2D 2D刚体",
        unique: true,
        fields: RIGIDBODY2D_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Tilemap,
        label: "Tilemap 2D瓦片地图",
        unique: true,
        fields: TILEMAP_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Animator2D,
        label: "Animator2D 2D动画状态机",
        unique: true,
        fields: ANIMATOR2D_FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::SpriteMask,
        label: "SpriteMask 2D精灵矩形遮罩",
        unique: true,
        fields: SPRITE_MASK_FIELDS,
    },
    // P0-FX：Sky/Water/ProceduralMesh（多实例，与 VolumeCloud 同口径）。
    ComponentSchema {
        kind: ComponentKind::Sky,
        label: "Sky 渐变天空",
        unique: false,
        fields: SkyComp::FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::Water,
        label: "Water 解析水面",
        unique: false,
        fields: WaterComp::FIELDS,
    },
    ComponentSchema {
        kind: ComponentKind::ProceduralMesh,
        label: "ProceduralMesh 程序化网格",
        unique: false,
        fields: ProceduralMeshComp::FIELDS,
    },
];

/// 全量 schema。
pub fn registry() -> &'static [ComponentSchema] {
    REGISTRY
}

/// 字段名归一：Unity 大小写口语（`useGravity` / `castShadow`）→ 注册表字段名
/// （`gravity` / `cast_shadow`）。
///
/// 四语言脚本、无头 op 都从 Unity 文档抄字段名，所以 `get/set_component` 在
/// 落到 [`get_field`] / [`set_field`] 前统一过这一层；注册表本身保持 snake_case，
/// 不引入第二套字段表。
pub fn canon_field(kind: ComponentKind, raw: &str) -> String {
    let raw = raw.trim();
    let mut snake = String::with_capacity(raw.len() + 4);
    for (i, ch) in raw.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                snake.push('_');
            }
            snake.push(ch.to_ascii_lowercase());
        } else {
            snake.push(ch);
        }
    }
    match (kind, snake.as_str()) {
        // Unity `Rigidbody.useGravity` ↔ 注册表 `gravity`（bool）。
        (ComponentKind::Rigidbody, "use_gravity") => "gravity".to_string(),
        _ => snake,
    }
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
        ComponentKind::VolumeCloud => e.clouds.len(),
        ComponentKind::AudioListener => usize::from(e.listener.is_some()),
        ComponentKind::Animator => e.animators.len(),
        ComponentKind::Animation => e.animations.len(),
        ComponentKind::Sprite => e.sprites.len(),
        ComponentKind::SpriteAnimation => e.sprite_anims.len(),
        ComponentKind::Collider2D => e.colliders2d.len(),
        ComponentKind::Rigidbody2D => e.bodies2d.len(),
        ComponentKind::Tilemap => e.tilemaps.len(),
        ComponentKind::Animator2D => e.animators2d.len(),
        ComponentKind::SpriteMask => e.masks2d.len(),
        ComponentKind::Sky => e.skies.len(),
        ComponentKind::Water => e.waters.len(),
        ComponentKind::ProceduralMesh => e.procedural_meshes.len(),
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
                enabled: true,
            });
            i
        }
        ComponentKind::Ui => {
            e.uis.push(UiComp::default());
            0
        }
        ComponentKind::Collider => {
            // GAP-COL-01 已收口：一个实体可以挂多个碰撞体（Unity 的 Box/Sphere 并列），
            // 返回真实下标，第二个起就是新实例，不再被静默复用第 0 个。
            let i = e.colliders.len();
            e.colliders.push(ColliderComp::default());
            i
        }
        ComponentKind::Audio => {
            let i = e.audios.len();
            e.audios.push(AudioComp::default());
            i
        }
        ComponentKind::AudioListener => {
            e.listener = Some(crate::entity::AudioListenerComp::default());
            0
        }
        ComponentKind::Terrain => {
            e.terrains.push(TerrainComp::default());
            0
        }
        ComponentKind::VolumeCloud => {
            let i = e.clouds.len();
            e.clouds.push(VolumeCloudComp::default());
            i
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
        ComponentKind::Animator => {
            e.animators.push(AnimatorComp::default());
            0
        }
        ComponentKind::Animation => {
            e.animations.push(AnimationComp::default());
            0
        }
        ComponentKind::Sprite => {
            e.sprites.push(crate::entity::SpriteComp::default());
            0
        }
        ComponentKind::SpriteAnimation => {
            e.sprite_anims.push(crate::entity::SpriteAnimComp::default());
            0
        }
        ComponentKind::Collider2D => {
            let i = e.colliders2d.len();
            e.colliders2d.push(Collider2DComp::default());
            i
        }
        ComponentKind::Rigidbody2D => {
            e.bodies2d.push(Rigidbody2DComp::default());
            0
        }
        ComponentKind::Tilemap => {
            e.tilemaps.push(TilemapComp::default());
            0
        }
        ComponentKind::Animator2D => {
            let mut a = Animator2DComp::default();
            // current 初始取 default_state（运行期写回字段）。
            a.current = a.default_state.clone();
            e.animators2d.push(a);
            0
        }
        ComponentKind::SpriteMask => {
            e.masks2d.push(SpriteMaskComp::default());
            0
        }
        ComponentKind::Sky => {
            let i = e.skies.len();
            e.skies.push(SkyComp::default());
            i
        }
        ComponentKind::Water => {
            let i = e.waters.len();
            e.waters.push(WaterComp::default());
            i
        }
        ComponentKind::ProceduralMesh => {
            let i = e.procedural_meshes.len();
            e.procedural_meshes.push(ProceduralMeshComp::default());
            i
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
        ComponentKind::VolumeCloud => {
            e.clouds.remove(index);
        }
        ComponentKind::AudioListener => {
            e.listener = None;
        }
        ComponentKind::Animator => {
            e.animators.remove(index);
        }
        ComponentKind::Animation => {
            e.animations.remove(index);
        }
        ComponentKind::Sprite => {
            e.sprites.remove(index);
        }
        ComponentKind::SpriteAnimation => {
            e.sprite_anims.remove(index);
        }
        ComponentKind::Collider2D => {
            e.colliders2d.remove(index);
        }
        ComponentKind::Rigidbody2D => {
            e.bodies2d.remove(index);
        }
        ComponentKind::Tilemap => {
            e.tilemaps.remove(index);
        }
        ComponentKind::Animator2D => {
            e.animators2d.remove(index);
        }
        ComponentKind::SpriteMask => {
            e.masks2d.remove(index);
        }
        ComponentKind::Sky => {
            e.skies.remove(index);
        }
        ComponentKind::Water => {
            e.waters.remove(index);
        }
        ComponentKind::ProceduralMesh => {
            e.procedural_meshes.remove(index);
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
                // Unity `Renderer.enabled` 别名：唯一真源是 `MeshRef.visible`。
                "enabled" | "visible" => FieldValue::Bool(m.visible),
                "lod1_segment" => FieldValue::Text(m.lod1_segment.clone()),
                "lod1_distance" => FieldValue::F32(m.lod1_distance),
                "lod2_segment" => FieldValue::Text(m.lod2_segment.clone()),
                "lod2_distance" => FieldValue::F32(m.lod2_distance),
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
                "projection" => FieldValue::Choice(c.projection),
                "ortho_size" => FieldValue::F32(c.ortho_size),
                "pitch" => FieldValue::F32(c.pitch.to_degrees()),
                "follow" => FieldValue::Text(c.follow.clone()),
                "follow_smooth" => FieldValue::F32(c.follow_smooth),
                "bounds_min_x" => FieldValue::F32(c.bounds_min_x),
                "bounds_min_y" => FieldValue::F32(c.bounds_min_y),
                "bounds_max_x" => FieldValue::F32(c.bounds_max_x),
                "bounds_max_y" => FieldValue::F32(c.bounds_max_y),
                "pixel_perfect" => FieldValue::Bool(c.pixel_perfect),
                "pixels_per_unit" => FieldValue::F32(c.pixels_per_unit),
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
                "shadow_size" => FieldValue::Choice(shadow_size_index(l.shadow_size)),
                "shadow_pcf" => FieldValue::I32(l.shadow_pcf),
                "depth_bias" => FieldValue::F32(l.depth_bias),
                "slope_bias" => FieldValue::F32(l.slope_bias),
                "shadow_cascades" => FieldValue::I32(l.shadow_cascades),
                "enabled" => FieldValue::Bool(l.enabled),
                _ => return None,
            }
        }
        ComponentKind::Script => {
            let s = e.scripts.get(index)?;
            match field {
                "event" => FieldValue::Text(s.event.clone()),
                "path" => FieldValue::Text(s.path.clone()),
                "enabled" => FieldValue::Bool(s.enabled),
                _ => return None,
            }
        }
        ComponentKind::Ui => {
            let u = e.uis.get(index)?;
            match field {
                "space" => FieldValue::Choice(u.space.index()),
                "widget" => FieldValue::Choice(u.widget.index()),
                "render_mode" => FieldValue::Choice(u.render_mode.index()),
                "camera" => FieldValue::Text(u.camera.clone()),
                "sorting_order" => FieldValue::I32(u.sorting_order),
                "anchor" => FieldValue::Vec2(u.anchor),
                "anchor_max" => FieldValue::Vec2(u.anchor_max),
                "pivot" => FieldValue::Vec2(u.pivot),
                "pos" => FieldValue::Vec2(u.pos),
                "size" => FieldValue::Vec2(u.size),
                "text" => FieldValue::Text(u.text.clone()),
                "color" => FieldValue::Color(u.color),
                "font_size" => FieldValue::F32(u.font_size),
                "layer" => FieldValue::I32(u.layer),
                "visible" => FieldValue::Bool(u.visible),
                "interactable" => FieldValue::Bool(u.interactable),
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
                "friction" => FieldValue::F32(c.friction),
                "restitution" => FieldValue::F32(c.restitution),
                _ => return None,
            }
        }
        ComponentKind::AudioListener => {
            let l = e.listener.as_ref()?;
            match field {
                "enabled" => FieldValue::Bool(l.enabled),
                "volume" => FieldValue::F32(l.volume),
                _ => return None,
            }
        }
        ComponentKind::Audio => {
            let a = e.audios.get(index)?;
            match field {
                "clip" => FieldValue::Text(a.clip.clone()),
                "output" => FieldValue::Text(a.output.clone()),
                "mute" => FieldValue::Bool(a.mute),
                "volume" => FieldValue::F32(a.volume),
                "pitch" => FieldValue::F32(a.pitch),
                "looping" => FieldValue::Bool(a.looping),
                "loop" => FieldValue::Bool(a.looping),
                "play_on_awake" => FieldValue::Bool(a.play_on_awake),
                "spatial" => FieldValue::Bool(a.spatial),
                "spatial_blend" => FieldValue::F32(a.spatial_blend),
                "doppler_level" => FieldValue::F32(a.doppler_level),
                "rolloff_mode" => FieldValue::Choice(a.rolloff_mode),
                "min_dist" => FieldValue::F32(a.min_dist),
                "max_dist" => FieldValue::F32(a.max_dist),
                "priority" => FieldValue::U32(a.priority as u32),
                "pan_stereo" => FieldValue::F32(a.pan_stereo),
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
                "height_seed" => FieldValue::U32(t.height_seed),
                "noise_scale" => FieldValue::F32(t.noise_scale),
                "height_offset" => FieldValue::F32(t.height_offset),
                "enabled" => FieldValue::Bool(t.enabled),
                _ => return None,
            }
        }
        ComponentKind::VolumeCloud => {
            let c = e.clouds.get(index)?;
            match field {
                "size" => FieldValue::Vec3(c.size),
                "density" => FieldValue::F32(c.density),
                "color" => FieldValue::Color(c.color),
                "wind" => FieldValue::Vec3(c.wind),
                "seed" => FieldValue::U32(c.seed),
                "enabled" => FieldValue::Bool(c.enabled),
                _ => return None,
            }
        }
        ComponentKind::Sky => e.skies.get(index)?.get(field)?,
        ComponentKind::Water => e.waters.get(index)?.get(field)?,
        ComponentKind::ProceduralMesh => e.procedural_meshes.get(index)?.get(field)?,
        ComponentKind::Particle => {
            let p = e.particles.get(index)?;
            // `emitting` 是运行时开关（不写盘之外的语义），其余走 Unity 点号字段表。
            if crate::particles::is_runtime_field(field) {
                return Some(FieldValue::Bool(p.rt.playing));
            }
            p.sys.get(crate::particles::legacy_alias(field))?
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
        ComponentKind::Animator => {
            let a = e.animators.get(index)?;
            match field {
                "controller" => FieldValue::Text(a.controller.clone()),
                "avatar" => FieldValue::Text(a.avatar.clone()),
                "speed" => FieldValue::F32(a.speed),
                "apply_root_motion" => FieldValue::Bool(a.apply_root_motion),
                "update_mode" => FieldValue::Choice(a.update_mode),
                "culling_mode" => FieldValue::Choice(a.culling_mode),
                "enabled" => FieldValue::Bool(a.enabled),
                _ => return None,
            }
        }
        ComponentKind::Animation => {
            let a = e.animations.get(index)?;
            match field {
                "clip" => FieldValue::Text(a.clip.clone()),
                "clips" => FieldValue::Text(a.clips.clone()),
                "play_on_awake" => FieldValue::Bool(a.play_on_awake),
                "wrap_mode" => FieldValue::Choice(a.wrap_mode),
                "speed" => FieldValue::F32(a.speed),
                "enabled" => FieldValue::Bool(a.enabled),
                _ => return None,
            }
        }
        ComponentKind::Sprite => {
            let s = e.sprites.get(index)?;
            match field {
                "texture" => FieldValue::Text(s.texture.clone()),
                "cell_w" => FieldValue::I32(s.cell_w),
                "cell_h" => FieldValue::I32(s.cell_h),
                "columns" => FieldValue::I32(s.columns),
                "rows" => FieldValue::I32(s.rows),
                "frame" => FieldValue::I32(s.frame),
                "region" => FieldValue::Text(s.region.clone()),
                "pivot" => FieldValue::Vec2(s.pivot),
                "pixels_per_unit" => FieldValue::F32(s.pixels_per_unit),
                "sorting_layer" => FieldValue::Text(s.sorting_layer.clone()),
                "order" => FieldValue::I32(s.order),
                "color" => FieldValue::Color(s.color),
                "flip_x" => FieldValue::Bool(s.flip_x),
                "flip_y" => FieldValue::Bool(s.flip_y),
                "visible" => FieldValue::Bool(s.visible),
                "enabled" => FieldValue::Bool(s.enabled),
                "nine_slice" => FieldValue::Text(s.nine_slice.clone()),
                _ => return None,
            }
        }
        ComponentKind::SpriteAnimation => {
            let a = e.sprite_anims.get(index)?;
            match field {
                "clip" => FieldValue::Text(a.clip.clone()),
                "row" => FieldValue::I32(a.row),
                "frames" => FieldValue::Text(a.frames.clone()),
                "fps" => FieldValue::F32(a.fps),
                "loop" => FieldValue::Bool(a.r#loop),
                "playing" => FieldValue::Bool(a.playing),
                "speed" => FieldValue::F32(a.speed),
                "sequence" => FieldValue::Text(a.sequence.clone()),
                "autoplay" => FieldValue::Bool(a.autoplay),
                "events" => FieldValue::Text(a.events.clone()),
                "enabled" => FieldValue::Bool(a.enabled),
                _ => return None,
            }
        }
        ComponentKind::Collider2D => {
            let c = e.colliders2d.get(index)?;
            match field {
                "shape" => FieldValue::Choice(c.shape.index()),
                "size_x" => FieldValue::F32(c.size_x),
                "size_y" => FieldValue::F32(c.size_y),
                "offset_x" => FieldValue::F32(c.offset_x),
                "offset_y" => FieldValue::F32(c.offset_y),
                "is_trigger" => FieldValue::Bool(c.is_trigger),
                "layer" => FieldValue::U32(c.layer as u32),
                "mask" => FieldValue::U32(c.mask as u32),
                "friction" => FieldValue::F32(c.friction),
                "restitution" => FieldValue::F32(c.restitution),
                "enabled" => FieldValue::Bool(c.enabled),
                _ => return None,
            }
        }
        ComponentKind::Rigidbody2D => {
            let b = e.bodies2d.get(index)?;
            match field {
                "body_type" => FieldValue::Choice(b.body_type.index()),
                "gravity_scale" => FieldValue::F32(b.gravity_scale),
                "velocity_x" => FieldValue::F32(b.velocity_x),
                "velocity_y" => FieldValue::F32(b.velocity_y),
                "mass" => FieldValue::F32(b.mass),
                "drag" => FieldValue::F32(b.drag),
                "angular_velocity" => FieldValue::F32(b.angular_velocity),
                "lock_rotation" => FieldValue::Bool(b.lock_rotation),
                "ccd" => FieldValue::Bool(b.ccd),
                "grounded" => FieldValue::Bool(b.grounded),
                "enabled" => FieldValue::Bool(b.enabled),
                _ => return None,
            }
        }
        ComponentKind::Tilemap => {
            let t = e.tilemaps.get(index)?;
            match field {
                "texture" => FieldValue::Text(t.texture.clone()),
                "tile_w" => FieldValue::I32(t.tile_w),
                "tile_h" => FieldValue::I32(t.tile_h),
                "columns" => FieldValue::I32(t.columns),
                "rows" => FieldValue::I32(t.rows),
                "tiles" => FieldValue::Text(t.tiles.clone()),
                "pixels_per_unit" => FieldValue::F32(t.pixels_per_unit),
                "origin_x" => FieldValue::F32(t.origin_x),
                "origin_y" => FieldValue::F32(t.origin_y),
                "sorting_layer" => FieldValue::Text(t.sorting_layer.clone()),
                "order" => FieldValue::I32(t.order),
                "enabled" => FieldValue::Bool(t.enabled),
                "tile_tints" => FieldValue::Text(t.tile_tints.clone()),
                "autotile" => FieldValue::Text(t.autotile.clone()),
                _ => return None,
            }
        }
        ComponentKind::Animator2D => {
            let a = e.animators2d.get(index)?;
            match field {
                "states" => FieldValue::Text(a.states.clone()),
                "default_state" => FieldValue::Text(a.default_state.clone()),
                "transitions" => FieldValue::Text(a.transitions.clone()),
                "playing" => FieldValue::Bool(a.playing),
                "current" => FieldValue::Text(a.current.clone()),
                _ => return None,
            }
        }
        ComponentKind::SpriteMask => {
            let m = e.masks2d.get(index)?;
            match field {
                "size_x" => FieldValue::F32(m.size_x),
                "size_y" => FieldValue::F32(m.size_y),
                "offset_x" => FieldValue::F32(m.offset_x),
                "offset_y" => FieldValue::F32(m.offset_y),
                "mode" => FieldValue::Choice(m.mode.index()),
                "sorting_layer" => FieldValue::Text(m.sorting_layer.clone()),
                "enabled" => FieldValue::Bool(m.enabled),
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
    // 粒子：`emitting`（运行时开关）与老字段名先映射到 Unity 点号字段，再做 schema 校验。
    let orig = field;
    let field = if kind == ComponentKind::Particle {
        if crate::particles::is_runtime_field(field) {
            "main.play_on_awake"
        } else {
            crate::particles::legacy_alias(field)
        }
    } else {
        field
    };
    let def = sch.field(field).ok_or_else(|| {
        let mut avail: Vec<&str> = sch.fields.iter().map(|f| f.name).collect();
        if kind == ComponentKind::Particle {
            avail.push("emitting");
        }
        format!(
            "{} 没有字段「{}」（可用：{}）",
            sch.label,
            orig,
            avail.join(", ")
        )
    })?;
    if index >= count(e, kind) {
        return Err(format!(
            "实体「{}」没有第 {index} 个 {} 组件（共 {} 个）",
            e.name,
            sch.label,
            count(e, kind)
        ));
    }
    // 兼容：Choice 字段允许直接传数字下标（无头 CLI / 老脚本走 U32/I32/F32）。
    let value = match (&def.ty, value) {
        (FieldType::Choice(names), FieldValue::U32(i)) if (i as usize) < names.len() => {
            FieldValue::Choice(i as u8)
        }
        (FieldType::Choice(names), FieldValue::I32(i)) if i >= 0 && (i as usize) < names.len() => {
            FieldValue::Choice(i as u8)
        }
        (ty, v) => {
            let _ = ty;
            v
        }
    };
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
                // `enabled` 是 `visible` 的 Unity 别名，写哪一个都落到同一字段。
                ("enabled" | "visible", FieldValue::Bool(x)) => m.visible = x,
                ("lod1_segment", FieldValue::Text(x)) => m.lod1_segment = x,
                ("lod1_distance", FieldValue::F32(x)) => m.lod1_distance = x.max(0.0),
                ("lod2_segment", FieldValue::Text(x)) => m.lod2_segment = x,
                ("lod2_distance", FieldValue::F32(x)) => m.lod2_distance = x.max(0.0),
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
                ("projection", FieldValue::Choice(i)) => c.projection = i,
                ("ortho_size", FieldValue::F32(x)) => c.ortho_size = x,
                // 俯仰一律过钳制函数：schema 的 -89..89 之外的值也不能落库。
                ("pitch", FieldValue::F32(x)) => c.pitch = CameraComp::clamp_pitch(x.to_radians()),
                ("follow", FieldValue::Text(x)) => c.follow = x,
                ("follow_smooth", FieldValue::F32(x)) => c.follow_smooth = x,
                ("bounds_min_x", FieldValue::F32(x)) => c.bounds_min_x = x,
                ("bounds_min_y", FieldValue::F32(x)) => c.bounds_min_y = x,
                ("bounds_max_x", FieldValue::F32(x)) => c.bounds_max_x = x,
                ("bounds_max_y", FieldValue::F32(x)) => c.bounds_max_y = x,
                ("pixel_perfect", FieldValue::Bool(x)) => c.pixel_perfect = x,
                ("pixels_per_unit", FieldValue::F32(x)) => c.pixels_per_unit = x,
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
                ("shadow_size", FieldValue::Choice(i)) => l.shadow_size = shadow_size_value(i),
                ("shadow_pcf", FieldValue::I32(x)) => l.shadow_pcf = x,
                ("depth_bias", FieldValue::F32(x)) => l.depth_bias = x,
                ("slope_bias", FieldValue::F32(x)) => l.slope_bias = x,
                ("shadow_cascades", FieldValue::I32(x)) => l.shadow_cascades = x,
                ("enabled", FieldValue::Bool(x)) => l.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Script => {
            let s = e.scripts.get_mut(index).ok_or("Script 组件不存在")?;
            match (field, v) {
                ("event", FieldValue::Text(x)) => s.event = x,
                ("path", FieldValue::Text(x)) => s.path = x,
                ("enabled", FieldValue::Bool(x)) => s.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Ui => {
            let u = e.uis.get_mut(index).ok_or("Ui 组件不存在")?;
            match (field, v) {
                ("space", FieldValue::Choice(i)) => u.space = UiSpace::from_index(i),
                ("widget", FieldValue::Choice(i)) => u.widget = UiWidget::from_index(i),
                ("render_mode", FieldValue::Choice(i)) => u.render_mode = CanvasMode::from_index(i),
                ("camera", FieldValue::Text(x)) => u.camera = x,
                ("sorting_order", FieldValue::I32(x)) => u.sorting_order = x,
                ("anchor", FieldValue::Vec2(x)) => u.anchor = x,
                ("anchor_max", FieldValue::Vec2(x)) => u.anchor_max = x,
                ("pivot", FieldValue::Vec2(x)) => u.pivot = x,
                ("pos", FieldValue::Vec2(x)) => u.pos = x,
                ("size", FieldValue::Vec2(x)) => u.size = x,
                ("text", FieldValue::Text(x)) => u.text = x,
                ("color", FieldValue::Color(x)) => u.color = x,
                ("font_size", FieldValue::F32(x)) => u.font_size = x,
                ("layer", FieldValue::I32(x)) => u.layer = x,
                ("visible", FieldValue::Bool(x)) => u.visible = x,
                ("interactable", FieldValue::Bool(x)) => u.interactable = x,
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
                ("friction", FieldValue::F32(x)) => c.friction = x,
                ("restitution", FieldValue::F32(x)) => c.restitution = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::AudioListener => {
            let l = e.listener.as_mut().ok_or("AudioListener 组件不存在")?;
            match (field, v) {
                ("enabled", FieldValue::Bool(x)) => l.enabled = x,
                ("volume", FieldValue::F32(x)) => l.volume = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Audio => {
            let a = e.audios.get_mut(index).ok_or("Audio 组件不存在")?;
            match (field, v) {
                ("clip", FieldValue::Text(x)) => a.clip = x,
                ("output", FieldValue::Text(x)) => a.output = x,
                ("mute", FieldValue::Bool(x)) => a.mute = x,
                ("volume", FieldValue::F32(x)) => a.volume = x,
                ("pitch", FieldValue::F32(x)) => a.pitch = x,
                ("looping", FieldValue::Bool(x)) => a.looping = x,
                ("loop", FieldValue::Bool(x)) => a.looping = x,
                ("play_on_awake", FieldValue::Bool(x)) => a.play_on_awake = x,
                ("spatial", FieldValue::Bool(x)) => a.spatial = x,
                ("spatial_blend", FieldValue::F32(x)) => a.spatial_blend = x,
                ("doppler_level", FieldValue::F32(x)) => a.doppler_level = x,
                ("rolloff_mode", FieldValue::Choice(i)) => a.rolloff_mode = i,
                ("min_dist", FieldValue::F32(x)) => a.min_dist = x,
                ("max_dist", FieldValue::F32(x)) => a.max_dist = x,
                ("priority", FieldValue::U32(x)) => a.priority = x.min(255) as u8,
                ("pan_stereo", FieldValue::F32(x)) => a.pan_stereo = x,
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
                ("height_seed", FieldValue::U32(x)) => t.height_seed = x,
                ("noise_scale", FieldValue::F32(x)) => t.noise_scale = x,
                ("height_offset", FieldValue::F32(x)) => t.height_offset = x,
                ("enabled", FieldValue::Bool(x)) => t.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::VolumeCloud => {
            let c = e.clouds.get_mut(index).ok_or("VolumeCloud 组件不存在")?;
            match (field, v) {
                ("size", FieldValue::Vec3(x)) => c.size = x,
                ("density", FieldValue::F32(x)) => c.density = x,
                ("color", FieldValue::Color(x)) => c.color = x,
                ("wind", FieldValue::Vec3(x)) => c.wind = x,
                ("seed", FieldValue::U32(x)) => c.seed = x,
                ("enabled", FieldValue::Bool(x)) => c.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        // P0-FX：字段级夹紧（如 wave_count 1..=5）在 scene_fx 的 set 内完成。
        ComponentKind::Sky => {
            let c = e.skies.get_mut(index).ok_or("Sky 组件不存在")?;
            c.set(field, v)?;
        }
        ComponentKind::Water => {
            let c = e.waters.get_mut(index).ok_or("Water 组件不存在")?;
            c.set(field, v)?;
        }
        ComponentKind::ProceduralMesh => {
            let c = e
                .procedural_meshes
                .get_mut(index)
                .ok_or("ProceduralMesh 组件不存在")?;
            c.set(field, v)?;
        }
        ComponentKind::Particle => {
            let p = e.particles.get_mut(index).ok_or("Particle 组件不存在")?;
            if crate::particles::is_runtime_field(orig) {
                match v {
                    FieldValue::Bool(on) => {
                        if on {
                            p.rt.start();
                        } else {
                            p.rt.stop();
                        }
                    }
                    other => {
                        return Err(format!(
                            "Particle.{field} 需要 bool，收到 {other:?}"
                        ))
                    }
                }
                return Ok(());
            }
            p.sys
                .set(field, &v)
                .map_err(|err| format!("Particle.{orig}：{err}"))?;
            return Ok(());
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
        ComponentKind::Animator => {
            let a = e.animators.get_mut(index).ok_or("Animator 组件不存在")?;
            match (field, v) {
                ("controller", FieldValue::Text(x)) => a.controller = x,
                ("avatar", FieldValue::Text(x)) => a.avatar = x,
                ("speed", FieldValue::F32(x)) => a.speed = x,
                ("apply_root_motion", FieldValue::Bool(x)) => a.apply_root_motion = x,
                ("update_mode", FieldValue::Choice(i)) => a.update_mode = i,
                ("culling_mode", FieldValue::Choice(i)) => a.culling_mode = i,
                ("enabled", FieldValue::Bool(x)) => a.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Animation => {
            let a = e.animations.get_mut(index).ok_or("Animation 组件不存在")?;
            match (field, v) {
                ("clip", FieldValue::Text(x)) => a.clip = x,
                ("clips", FieldValue::Text(x)) => a.clips = x,
                ("play_on_awake", FieldValue::Bool(x)) => a.play_on_awake = x,
                ("wrap_mode", FieldValue::Choice(i)) => a.wrap_mode = i,
                ("speed", FieldValue::F32(x)) => a.speed = x,
                ("enabled", FieldValue::Bool(x)) => a.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Sprite => {
            let s = e.sprites.get_mut(index).ok_or("Sprite 组件不存在")?;
            match (field, v) {
                ("texture", FieldValue::Text(x)) => s.texture = x,
                ("cell_w", FieldValue::I32(x)) => s.cell_w = x,
                ("cell_h", FieldValue::I32(x)) => s.cell_h = x,
                ("columns", FieldValue::I32(x)) => s.columns = x,
                ("rows", FieldValue::I32(x)) => s.rows = x,
                ("frame", FieldValue::I32(x)) => s.frame = x,
                ("region", FieldValue::Text(x)) => s.region = x,
                ("pivot", FieldValue::Vec2(x)) => s.pivot = x,
                ("pixels_per_unit", FieldValue::F32(x)) => s.pixels_per_unit = x,
                ("sorting_layer", FieldValue::Text(x)) => s.sorting_layer = x,
                ("order", FieldValue::I32(x)) => s.order = x,
                ("color", FieldValue::Color(x)) => s.color = x,
                ("flip_x", FieldValue::Bool(x)) => s.flip_x = x,
                ("flip_y", FieldValue::Bool(x)) => s.flip_y = x,
                ("visible", FieldValue::Bool(x)) => s.visible = x,
                ("enabled", FieldValue::Bool(x)) => s.enabled = x,
                ("nine_slice", FieldValue::Text(x)) => s.nine_slice = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::SpriteAnimation => {
            let a = e
                .sprite_anims
                .get_mut(index)
                .ok_or("SpriteAnimation 组件不存在")?;
            match (field, v) {
                ("clip", FieldValue::Text(x)) => a.clip = x,
                ("row", FieldValue::I32(x)) => a.row = x,
                ("frames", FieldValue::Text(x)) => a.frames = x,
                ("fps", FieldValue::F32(x)) => a.fps = x,
                ("loop", FieldValue::Bool(x)) => a.r#loop = x,
                ("playing", FieldValue::Bool(x)) => a.playing = x,
                ("speed", FieldValue::F32(x)) => a.speed = x,
                ("sequence", FieldValue::Text(x)) => a.sequence = x,
                ("autoplay", FieldValue::Bool(x)) => a.autoplay = x,
                ("events", FieldValue::Text(x)) => a.events = x,
                ("enabled", FieldValue::Bool(x)) => a.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Collider2D => {
            let c = e
                .colliders2d
                .get_mut(index)
                .ok_or("Collider2D 组件不存在")?;
            match (field, v) {
                ("shape", FieldValue::Choice(i)) => c.shape = Collider2DShape::from_index(i),
                ("size_x", FieldValue::F32(x)) => c.size_x = x,
                ("size_y", FieldValue::F32(x)) => c.size_y = x,
                ("offset_x", FieldValue::F32(x)) => c.offset_x = x,
                ("offset_y", FieldValue::F32(x)) => c.offset_y = x,
                ("is_trigger", FieldValue::Bool(x)) => c.is_trigger = x,
                ("layer", FieldValue::U32(x)) => c.layer = (x.min(7)) as u8,
                ("mask", FieldValue::U32(x)) => c.mask = (x.min(255)) as u8,
                ("friction", FieldValue::F32(x)) => c.friction = x,
                ("restitution", FieldValue::F32(x)) => c.restitution = x,
                ("enabled", FieldValue::Bool(x)) => c.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Rigidbody2D => {
            let b = e
                .bodies2d
                .get_mut(index)
                .ok_or("Rigidbody2D 组件不存在")?;
            match (field, v) {
                ("body_type", FieldValue::Choice(i)) => b.body_type = BodyType2D::from_index(i),
                ("gravity_scale", FieldValue::F32(x)) => b.gravity_scale = x,
                ("velocity_x", FieldValue::F32(x)) => b.velocity_x = x,
                ("velocity_y", FieldValue::F32(x)) => b.velocity_y = x,
                ("mass", FieldValue::F32(x)) => b.mass = x,
                ("drag", FieldValue::F32(x)) => b.drag = x,
                ("angular_velocity", FieldValue::F32(x)) => b.angular_velocity = x,
                ("lock_rotation", FieldValue::Bool(x)) => b.lock_rotation = x,
                ("ccd", FieldValue::Bool(x)) => b.ccd = x,
                ("grounded", FieldValue::Bool(x)) => b.grounded = x,
                ("enabled", FieldValue::Bool(x)) => b.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Tilemap => {
            let t = e.tilemaps.get_mut(index).ok_or("Tilemap 组件不存在")?;
            match (field, v) {
                ("texture", FieldValue::Text(x)) => t.texture = x,
                ("tile_w", FieldValue::I32(x)) => t.tile_w = x,
                ("tile_h", FieldValue::I32(x)) => t.tile_h = x,
                ("columns", FieldValue::I32(x)) => t.columns = x,
                ("rows", FieldValue::I32(x)) => t.rows = x,
                ("tiles", FieldValue::Text(x)) => t.tiles = x,
                ("pixels_per_unit", FieldValue::F32(x)) => t.pixels_per_unit = x,
                ("origin_x", FieldValue::F32(x)) => t.origin_x = x,
                ("origin_y", FieldValue::F32(x)) => t.origin_y = x,
                ("sorting_layer", FieldValue::Text(x)) => t.sorting_layer = x,
                ("order", FieldValue::I32(x)) => t.order = x,
                ("enabled", FieldValue::Bool(x)) => t.enabled = x,
                ("tile_tints", FieldValue::Text(x)) => t.tile_tints = x,
                ("autotile", FieldValue::Text(x)) => t.autotile = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::Animator2D => {
            let a = e
                .animators2d
                .get_mut(index)
                .ok_or("Animator2D 组件不存在")?;
            match (field, v) {
                ("states", FieldValue::Text(x)) => a.states = x,
                ("default_state", FieldValue::Text(x)) => a.default_state = x,
                ("transitions", FieldValue::Text(x)) => a.transitions = x,
                ("playing", FieldValue::Bool(x)) => a.playing = x,
                ("current", FieldValue::Text(x)) => a.current = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
        ComponentKind::SpriteMask => {
            let m = e
                .masks2d
                .get_mut(index)
                .ok_or("SpriteMask 组件不存在")?;
            match (field, v) {
                ("size_x", FieldValue::F32(x)) => m.size_x = x,
                ("size_y", FieldValue::F32(x)) => m.size_y = x,
                ("offset_x", FieldValue::F32(x)) => m.offset_x = x,
                ("offset_y", FieldValue::F32(x)) => m.offset_y = x,
                ("mode", FieldValue::Choice(i)) => m.mode = SpriteMaskMode::from_index(i),
                ("sorting_layer", FieldValue::Text(x)) => m.sorting_layer = x,
                ("enabled", FieldValue::Bool(x)) => m.enabled = x,
                _ => unreachable!("schema/type 已校验"),
            }
        }
    }
    Ok(())
}

/// 列出实体全部组件实例与字段值（`list` 命令；只读）。
pub fn list(e: &Entity) -> Vec<ComponentData> {
    list_with_index(e).into_iter().map(|(_, d)| d).collect()
}

/// 同 [`list`]，但带**实例下标**（多实例组件的唯一正确来源）。
///
/// 任何“显示/编辑某个实例”的代码都必须用这里的下标，不能用 0 顶替——
/// 否则两个 Script 会显示成同一个（历史缺陷，已修）。
pub fn list_with_index(e: &Entity) -> Vec<(usize, ComponentData)> {
    let mut out = Vec::new();
    for &kind in KIND_ORDER {
        for i in 0..count(e, kind) {
            if let Some(d) = ComponentData::from_entity(e, kind, i) {
                out.push((i, d));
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
        self.apply_to_seq(e, 0)
    }

    /// 多实例还原：`nth` = 本节点里**同 kind 第几个**快照（0 起）。
    ///
    /// - `Transform`：永远写既有 Transform。
    /// - `Mesh` / `Collider` 的第 0 个：复用已存在实例（Mesh 会自动带 Collider，场景文件里再写
    ///   一次 Collider 不该变成两个）；第 1 个起**追加新实例**，从而支持一个实体多个 Collider。
    /// - 其余 kind：每次都追加新实例（多 Script 必须逐条保住）。
    pub fn apply_to_seq(&self, e: &mut Entity, nth: usize) -> Result<usize, String> {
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
        // 但从第 2 个同 kind 快照起必须**追加新实例**（一个实体多个 Collider / 多个 Script）。
        let idx = match self.kind {
            ComponentKind::Collider if nth == 0 && !e.colliders.is_empty() => 0,
            ComponentKind::Mesh if nth == 0 && e.mesh.is_some() => 0,
            _ => add_default(e, self.kind)?,
        };
        for (f, v) in sch.fields.iter().zip(self.values.iter()) {
            set_field(e, self.kind, idx, f.name, v.clone())?;
        }
        Ok(idx)
    }
}

/// 一行摘要（检查器值列/日志）。
fn is_canvas_summary(u: &UiComp) -> bool {
    u.widget == UiWidget::Canvas
}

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
                "fov {:.0}° depth {} mask 0x{:08X}{}{}",
                c.fov_y.to_degrees(),
                c.depth,
                c.layer_mask,
                if c.pitch.abs() > 1e-6 {
                    format!(" pitch {:.0}°", c.pitch.to_degrees())
                } else {
                    String::new()
                },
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
            if is_canvas_summary(u) {
                return format!(
                    "Canvas {} · sort {} · {:.0}×{:.0}{}",
                    u.render_mode.as_str(),
                    u.sorting_order,
                    u.size[0],
                    u.size[1],
                    if u.camera.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" · 相机 {}", u.camera.trim())
                    }
                );
            }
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
        ComponentKind::AudioListener => match e.listener.as_ref() {
            Some(l) => format!("监听器 {} 音量 {:.2}", if l.enabled { "开" } else { "关" }, l.volume),
            None => String::new(),
        },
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
        ComponentKind::VolumeCloud => {
            let c = match e.clouds.get(index) {
                Some(c) => c,
                None => return String::new(),
            };
            format!(
                "{:.0}×{:.0}×{:.0} 密度 {:.2}",
                c.size[0], c.size[1], c.size[2], c.density
            )
        }
        ComponentKind::Sky => {
            let c = match e.skies.get(index) {
                Some(c) => c,
                None => return String::new(),
            };
            format!("强度 {:.2} 太阳盘 {:.0}", c.intensity, c.sun_disc)
        }
        ComponentKind::Water => {
            let c = match e.waters.get(index) {
                Some(c) => c,
                None => return String::new(),
            };
            format!(
                "y={:.1} 波{} 清晰{:.2} 泡沫{:.2}",
                c.level, c.wave_count, c.clarity, c.foam
            )
        }
        ComponentKind::ProceduralMesh => {
            let c = match e.procedural_meshes.get(index) {
                Some(c) => c,
                None => return String::new(),
            };
            format!(
                "{} ×{} 细分{} 种子{}",
                c.preset_name(),
                c.count,
                c.subdiv,
                c.seed
            )
        }
        ComponentKind::Particle => {
            let p = match e.particles.get(index) {
                Some(p) => p,
                None => return String::new(),
            };
            format!(
                "{} 存活 · {:.0}/s · {} · {}",
                p.rt.alive.len(),
                p.sys.emission.rate_over_time,
                p.sys.shape_kind_str(),
                if p.rt.playing { "播放" } else { "停止" }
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
        ComponentKind::Animator => {
            let a = match e.animators.get(index) {
                Some(a) => a,
                None => return String::new(),
            };
            let ctrl = if a.controller.is_empty() {
                "（无控制器）"
            } else {
                a.controller.as_str()
            };
            format!(
                "{} · speed {:.2}{}",
                ctrl,
                a.speed,
                if a.enabled { "" } else { " · 禁用" }
            )
        }
        ComponentKind::Animation => {
            let a = match e.animations.get(index) {
                Some(a) => a,
                None => return String::new(),
            };
            let clip = if a.clip.is_empty() {
                "（未指定剪辑）"
            } else {
                a.clip.as_str()
            };
            format!(
                "{} · speed {:.2}{}",
                clip,
                a.speed,
                if a.enabled { "" } else { " · 禁用" }
            )
        }
        ComponentKind::Sprite => {
            let s = match e.sprites.get(index) {
                Some(s) => s,
                None => return String::new(),
            };
            let tex = if s.texture.is_empty() {
                "（未指定纹理）".to_string()
            } else {
                s.texture.rsplit('/').next().unwrap_or(&s.texture).to_string()
            };
            format!(
                "{} · 帧 {} · {:.0}ppu · {}#{}{}",
                tex,
                s.frame,
                s.pixels_per_unit,
                s.sorting_layer,
                s.order,
                if s.enabled && s.visible { "" } else { " · 隐藏" }
            )
        }
        ComponentKind::SpriteAnimation => {
            let a = match e.sprite_anims.get(index) {
                Some(a) => a,
                None => return String::new(),
            };
            let clip = if a.clip.is_empty() {
                "（未指定剪辑）"
            } else {
                a.clip.as_str()
            };
            format!(
                "{} · {:.1}fps · {}{}",
                clip,
                a.fps,
                if a.r#loop { "循环" } else { "单次" },
                if a.playing { " · 播放中" } else { " · 停止" }
            )
        }
        ComponentKind::Collider2D => {
            let c = match e.colliders2d.get(index) {
                Some(c) => c,
                None => return String::new(),
            };
            format!(
                "{} {:.2}×{:.2} offset({:.2},{:.2}) L{}/{:02x} μ{:.2} e{:.2}{}{}",
                c.shape.as_str(),
                c.size_x,
                c.size_y,
                c.offset_x,
                c.offset_y,
                c.layer,
                c.mask,
                c.friction,
                c.restitution,
                if c.is_trigger { " · 触发" } else { "" },
                if c.enabled { "" } else { " · 禁用" }
            )
        }
        ComponentKind::Rigidbody2D => {
            let b = match e.bodies2d.get(index) {
                Some(b) => b,
                None => return String::new(),
            };
            format!(
                "{} v({:.2},{:.2}) g{:.2} m{:.2} drag{:.2}{}{}",
                b.body_type.as_str(),
                b.velocity_x,
                b.velocity_y,
                b.gravity_scale,
                b.mass,
                b.drag,
                if b.grounded { " · 接地" } else { "" },
                if b.enabled { "" } else { " · 禁用" }
            )
        }
        ComponentKind::Tilemap => {
            let t = match e.tilemaps.get(index) {
                Some(t) => t,
                None => return String::new(),
            };
            let cells = crate::tilemap2d::parse_tiles(&t.tiles).filled_count();
            format!(
                "{} {}×{} 格{} · {}ppu{}{}",
                if t.texture.is_empty() {
                    "(无纹理)"
                } else {
                    &t.texture
                },
                t.tile_w,
                t.tile_h,
                cells,
                t.pixels_per_unit,
                t.sorting_layer,
                if t.enabled { "" } else { " · 禁用" }
            )
        }
        ComponentKind::Animator2D => {
            let a = match e.animators2d.get(index) {
                Some(a) => a,
                None => return String::new(),
            };
            format!(
                "{} → {}{}",
                if a.current.is_empty() {
                    &a.default_state
                } else {
                    &a.current
                },
                a.default_state,
                if a.playing { "" } else { " · 暂停" }
            )
        }
        ComponentKind::SpriteMask => {
            let m = match e.masks2d.get(index) {
                Some(m) => m,
                None => return String::new(),
            };
            format!(
                "{} {:.2}×{:.2} @({:.2},{:.2}){}",
                m.mode.as_str(),
                m.size_x,
                m.size_y,
                m.offset_x,
                m.offset_y,
                if m.enabled { "" } else { " · 禁用" }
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
            // 显式 `0x` 前缀 → 只按十六进制；纯十进制数字 → 只按十进制；
            // 其余（如 `ff`/`b0`）才退回十六进制。
            // 曾经的顺序是"先十六进制、失败再十进制"，导致十进制 `165` 被读成
            // 0x165 再被 clamp 到 255 —— 掩码这类 U32 字段存盘再读回就静默改值。
            let is_dec = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            let v = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                u32::from_str_radix(hex, 16).ok()?
            } else if is_dec {
                s.parse::<u32>().ok()?
            } else {
                u32::from_str_radix(s, 16).or_else(|_| s.parse::<u32>()).ok()?
            };
            FieldValue::U32(v)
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
        // Transform 是固有组件，不可禁用；Ui 只有 visible，没有 enabled。
        assert!(schema(ComponentKind::Transform).enabled_field().is_none());
        assert!(schema(ComponentKind::Ui).enabled_field().is_none());
        // Mesh（Renderer.enabled 别名 visible）与 Script（Behaviour.enabled）本轮起可启停。
        assert!(schema(ComponentKind::Mesh).enabled_field().is_some());
        assert!(schema(ComponentKind::Script).enabled_field().is_some());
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
