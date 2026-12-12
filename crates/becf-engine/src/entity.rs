//! Unity 式「实体-组件」数据模型（D1）。
//!
//! 纯数据层：不依赖渲染后端、不做任何 GPU/窗口调用。渲染层（C 线 GL/VK）与
//! 编辑器（D2）只消费这里的结构与纯函数。
//!
//! ## 身份
//!
//! - [`EntityId`]：本次加载内的运行时句柄（`u64`，按场景节点顺序分配），用于
//!   层级、选择、相机同 depth 决胜；不写进序列化文件。
//! - `scene_id`：`.scene` 文本里的稳定字符串 id（如 `"elaina"`），跨保存/加载
//!   不变，序列化只持久化它（旧 `SceneNode.id` 即此值）。
//!
//! ## 组件
//!
//! 一个实体可同时挂多个脚本（[`ScriptComp`]）与多个相机（[`CameraComp`]）；
//! 相机不是全局单例。Transform / Mesh / Collider / Trigger / Dialogue 引用 /
//! Label / Color / UI 标记 / 自由 props 均为可选组件，可共存。
//!
//! ## 出处与 GAP
//!
//! - FOV 60°、near 0.3、far 4000：`refs/engine-main/src/core/boot.js:210`、
//!   `src/core/game.js:17`、`src/player/camera.js:19`。
//! - 原作只有单全局相机（`boot.js:210-212`、`game.js:46`）；多相机 main/depth/
//!   layer_mask 选择规则是用户本轮新增的引擎能力，源码无出处，见
//!   `组件字段核对` GAP-D1-1/2/7。
//! - 旧顶层 `camera` 指令保留为 [`EntityWorld::fixed_camera`] 兼容 shim
//!   （GAP-D1-5），新格式应把相机挂到具体实体。

use std::collections::HashMap;

use becf_core::math::{Mat4, Vec3};

use crate::game::{HierRow, ItemKind, PropRowDef};

/// 运行时实体句柄（加载期按节点顺序分配；不持久化）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntityId(pub u64);

impl EntityId {
    pub const fn from_u64(v: u64) -> Self {
        EntityId(v)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// 固定机位（旧顶层 `camera` 指令）的保留句柄。
    ///
    /// 加载期分配的实体句柄从 0 递增，永远不会等于 `u64::MAX`；
    /// 因此它可作为「非实体相机来源」在相机计划里的稳定排序键。
    /// 同 depth 下真实实体 id 更小、排序在前；无实体相机时它就是主相机。
    pub const MAX: Self = EntityId(u64::MAX);
}

/// 本地数组→Vec3 转换（孤儿规则：不能为外部类型 `Vec3` 实现外部 `From`）。
fn v3(a: [f32; 3]) -> Vec3 {
    Vec3::new(a[0], a[1], a[2])
}

/// 实体的逻辑类型。引擎中立枚举；engine 的 `SceneKind` 在 scene.rs 双向映射。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EntityKind {
    #[default]
    Group,
    Root,
    Mesh,
    Sprite,
    Light,
    Camera,
    Trigger,
    Dialogue,
    Interact,
    Other,
}

impl EntityKind {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "Root" | "root" => EntityKind::Root,
            "Group" | "group" => EntityKind::Group,
            "Mesh" | "mesh" => EntityKind::Mesh,
            "Sprite" | "sprite" => EntityKind::Sprite,
            "Light" | "light" => EntityKind::Light,
            "Camera" | "camera" => EntityKind::Camera,
            "Trigger" | "trigger" => EntityKind::Trigger,
            "Dialogue" | "dialogue" => EntityKind::Dialogue,
            "Interact" | "interact" => EntityKind::Interact,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            EntityKind::Root => "Root",
            EntityKind::Group => "Group",
            EntityKind::Mesh => "Mesh",
            EntityKind::Sprite => "Sprite",
            EntityKind::Light => "Light",
            EntityKind::Camera => "Camera",
            EntityKind::Trigger => "Trigger",
            EntityKind::Dialogue => "Dialogue",
            EntityKind::Interact => "Interact",
            EntityKind::Other => "Other",
        }
    }

    /// 映射到编辑器大纲图标类型（`becf-engine/src/game.rs:20-36`）。
    pub fn to_item_kind(self) -> ItemKind {
        match self {
            EntityKind::Root => ItemKind::Root,
            EntityKind::Group => ItemKind::Group,
            EntityKind::Mesh => ItemKind::Mesh,
            EntityKind::Sprite => ItemKind::Sprite,
            EntityKind::Light => ItemKind::Light,
            EntityKind::Camera => ItemKind::Camera,
            EntityKind::Trigger => ItemKind::Trigger,
            EntityKind::Dialogue => ItemKind::Dialogue,
            EntityKind::Interact => ItemKind::Interact,
            EntityKind::Other => ItemKind::Other,
        }
    }
}

/// Transform 组件：位置、绕 Y 旋转（弧度）、缩放。
///
/// 注意：旧格式的 `size` 是**全尺寸**（碰撞/触发盒），不是缩放；缩放来自
/// `prop scale`（默认 1.0）。二者不要混写。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform {
    pub pos: [f32; 3],
    pub yaw: f32,
    pub scale: [f32; 3],
}

impl Default for Transform {
    fn default() -> Self {
        Self {
            pos: [0.0; 3],
            yaw: 0.0,
            scale: [1.0; 3],
        }
    }
}

/// 相机组件。可同时挂多个；`main=true` 的相机参与主相机选择。
///
/// 字段语义：
/// - `main`：是否为主相机候选（多个为 true 时按 depth/id 确定性决胜）。
/// - `depth`：多相机 pass 排序，升序；同 depth 按实体 id 升序。
/// - `layer_mask`：层过滤位掩码（Unity culling mask 惯例；原作层位定义见
///   GAP-D1-7，不声称与 `THREE.Layers` 一一对应）。
/// - `fov_y`：垂直视场角（弧度）。默认 60°（`boot.js:210`）。
/// - `near/far`：裁剪面，默认 0.3/4000（`boot.js:210`）。
/// - `eye/target`：显式世界眼位/注视点（旧顶层固定机位即此形态）；为 `None`
///   时由实体 Transform 推导（GAP-D1-2，引擎自定义默认，非原作行为）。
#[derive(Clone, Debug, PartialEq)]
pub struct CameraComp {
    pub main: bool,
    pub depth: i32,
    pub layer_mask: u32,
    pub fov_y: f32,
    pub near: f32,
    pub far: f32,
    pub enabled: bool,
    pub eye: Option<[f32; 3]>,
    pub target: Option<[f32; 3]>,
    pub up: [f32; 3],
}

impl Default for CameraComp {
    fn default() -> Self {
        Self {
            main: false,
            depth: 0,
            layer_mask: 0xFFFF_FFFF,
            fov_y: 60.0_f32.to_radians(),
            near: 0.3,
            far: 4000.0,
            enabled: true,
            eye: None,
            target: None,
            up: [0.0, 1.0, 0.0],
        }
    }
}

impl CameraComp {
    /// 旧顶层 `camera ex ey ez tx ty tz` 的兼容构造：固定机位、主相机。
    pub fn fixed_shot(eye: [f32; 3], target: [f32; 3]) -> Self {
        Self {
            main: true,
            eye: Some(eye),
            target: Some(target),
            ..Default::default()
        }
    }

    /// 解析世界眼位与注视点。
    ///
    /// 显式 `eye/target` 优先；缺省时 eye=实体世界位置，target=位置沿 yaw
    /// 前向偏移 1m。朝向约定 `(sin yaw, 0, cos yaw)` 与原作玩家朝向注释一致
    /// （`refs/engine-main/src/player/camera.js:51`）；但「相机挂在实体上并跟随」
    /// 本身是新增能力（GAP-D1-2），此处仅给确定性默认值。
    pub fn resolve_world(&self, world_pos: [f32; 3], yaw: f32) -> ([f32; 3], [f32; 3]) {
        let eye = self.eye.unwrap_or(world_pos);
        let target = self.target.unwrap_or_else(|| {
            let fwd = [yaw.sin(), 0.0, yaw.cos()];
            [
                world_pos[0] + fwd[0],
                world_pos[1],
                world_pos[2] + fwd[2],
            ]
        });
        (eye, target)
    }
}

/// Mesh 引用组件：逻辑卷名 + 段名（旧 `model <vol>#<seg>`）+ 渲染开关。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeshRef {
    pub volume: String,
    pub segment: String,
    /// `model` 所在 .scene 行号（1 起）；程序化构造为 0。
    pub line: usize,
    /// 材质名（渲染侧解析；空串=默认材质）。
    pub material: String,
    pub cast_shadow: bool,
    pub receive_shadow: bool,
    pub visible: bool,
}

impl Default for MeshRef {
    fn default() -> Self {
        Self {
            volume: String::new(),
            segment: String::new(),
            line: 0,
            material: String::new(),
            cast_shadow: true,
            receive_shadow: true,
            visible: true,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// D21：可「以此类推」添加的通用组件（schema 见 component.rs）
// ─────────────────────────────────────────────────────────────────────────────

/// 光源类型：directional=太阳/主光源，point/spot 为局部光，ambient 为环境光。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LightKind {
    #[default]
    Directional,
    Point,
    Spot,
    Ambient,
}

impl LightKind {
    pub const ALL: [LightKind; 4] = [
        LightKind::Directional,
        LightKind::Point,
        LightKind::Spot,
        LightKind::Ambient,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            LightKind::Directional => "directional",
            LightKind::Point => "point",
            LightKind::Spot => "spot",
            LightKind::Ambient => "ambient",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "directional" | "sun" | "main" | "平行光" | "太阳" | "主光" => {
                LightKind::Directional
            }
            "point" | "点光" | "点光源" => LightKind::Point,
            "spot" | "聚光" | "聚光灯" => LightKind::Spot,
            "ambient" | "环境光" => LightKind::Ambient,
            _ => return None,
        })
    }

    pub const fn index(self) -> u8 {
        match self {
            LightKind::Directional => 0,
            LightKind::Point => 1,
            LightKind::Spot => 2,
            LightKind::Ambient => 3,
        }
    }

    pub const fn from_index(i: u8) -> Self {
        match i {
            1 => LightKind::Point,
            2 => LightKind::Spot,
            3 => LightKind::Ambient,
            _ => LightKind::Directional,
        }
    }
}

/// 光源组件。**挂在实体上即随实体（及父级）变换**：位置取世界坐标，
/// 方向由世界 yaw + `pitch`（俯仰角，度）决定。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightComp {
    pub kind: LightKind,
    /// 0x00RRGGBB。
    pub color: u32,
    pub intensity: f32,
    pub cast_shadow: bool,
    /// 有效半径；0 表示无限（平行光/环境光）。
    pub range: f32,
    /// 聚光灯锥角（度，全角）。
    pub cone_angle: f32,
    /// 俯仰角（度）：0=水平，90=垂直向下。
    pub pitch: f32,
    pub enabled: bool,
}

impl Default for LightComp {
    fn default() -> Self {
        // 默认即「太阳/主光源」：白色、强度 1、投射阴影、45° 斜向下。
        Self {
            kind: LightKind::Directional,
            color: 0xFFFFFF,
            intensity: 1.0,
            cast_shadow: true,
            range: 0.0,
            cone_angle: 30.0,
            pitch: 45.0,
            enabled: true,
        }
    }
}

impl LightComp {
    pub fn sun() -> Self {
        Self::default()
    }

    /// 光的**传播方向**（单位向量，世界空间）：由世界 yaw 与 `pitch` 推导。
    ///
    /// 主控 2026-12-10 口径（接线给主线的公式）：
    /// `dir = (sin yaw · cos pitch, -sin pitch, cos yaw · cos pitch)`。
    /// yaw=0 时朝 +Z、`pitch` 为正向下照；渲染侧直接把它当「从光源射向场景」
    /// 的方向用（平行光的 L 向量取 `-dir`，取决于着色器约定，见接线文档）。
    pub fn travel_dir(&self, world_yaw: f32) -> [f32; 3] {
        let (sy, cy) = world_yaw.sin_cos();
        let p = self.pitch.to_radians();
        let (sp, cp) = p.sin_cos();
        [sy * cp, -sp, cy * cp]
    }
}

/// UI 坐标空间。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiSpace {
    #[default]
    Screen,
    World,
}

impl UiSpace {
    pub const fn as_str(self) -> &'static str {
        match self {
            UiSpace::Screen => "screen",
            UiSpace::World => "world",
        }
    }

    pub const fn index(self) -> u8 {
        match self {
            UiSpace::Screen => 0,
            UiSpace::World => 1,
        }
    }

    pub const fn from_index(i: u8) -> Self {
        match i {
            1 => UiSpace::World,
            _ => UiSpace::Screen,
        }
    }
}

/// UI 控件类型。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiWidget {
    #[default]
    Text,
    Button,
    Image,
    Panel,
}

impl UiWidget {
    pub const fn as_str(self) -> &'static str {
        match self {
            UiWidget::Text => "text",
            UiWidget::Button => "button",
            UiWidget::Image => "image",
            UiWidget::Panel => "panel",
        }
    }

    pub const fn index(self) -> u8 {
        match self {
            UiWidget::Text => 0,
            UiWidget::Button => 1,
            UiWidget::Image => 2,
            UiWidget::Panel => 3,
        }
    }

    pub const fn from_index(i: u8) -> Self {
        match i {
            1 => UiWidget::Button,
            2 => UiWidget::Image,
            3 => UiWidget::Panel,
            _ => UiWidget::Text,
        }
    }
}

/// UI 组件：screen=屏幕空间（HUD），world=世界空间（跟随实体变换）。
///
/// `anchor` 为归一化锚点（0..1，屏幕空间约定左下原点；world 空间为相对实体
/// 的平面偏移比例），`size` 为像素/世界单位尺寸。渲染侧只读取，不做布局推断。
#[derive(Clone, Debug, PartialEq)]
pub struct UiComp {
    pub space: UiSpace,
    pub widget: UiWidget,
    pub anchor: [f32; 2],
    pub size: [f32; 2],
    pub text: String,
    pub color: u32,
    pub font_size: f32,
    pub layer: i32,
    pub visible: bool,
}

impl Default for UiComp {
    fn default() -> Self {
        Self {
            space: UiSpace::Screen,
            widget: UiWidget::Text,
            anchor: [0.0, 0.0],
            size: [200.0, 80.0],
            text: String::new(),
            color: 0xFFFFFF,
            font_size: 16.0,
            layer: 0,
            visible: true,
        }
    }
}

/// 碰撞体形状。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColliderShape {
    #[default]
    Box,
    Sphere,
    Capsule,
    Mesh,
}

impl ColliderShape {
    pub const fn as_str(self) -> &'static str {
        match self {
            ColliderShape::Box => "box",
            ColliderShape::Sphere => "sphere",
            ColliderShape::Capsule => "capsule",
            ColliderShape::Mesh => "mesh",
        }
    }

    pub const fn index(self) -> u8 {
        match self {
            ColliderShape::Box => 0,
            ColliderShape::Sphere => 1,
            ColliderShape::Capsule => 2,
            ColliderShape::Mesh => 3,
        }
    }

    pub const fn from_index(i: u8) -> Self {
        match i {
            1 => ColliderShape::Sphere,
            2 => ColliderShape::Capsule,
            3 => ColliderShape::Mesh,
            _ => ColliderShape::Box,
        }
    }
}

/// 碰撞体组件（box|sphere|capsule|mesh，全尺寸/半径口径同 BoxShape）。
///
/// 与旧 `Entity.collider: bool` + `size` 的 XZ 碰撞并存：旧布尔是历史
/// 简化写法，组件是结构化写法；渲染/物理侧可直接读 `Entity.colliders`
/// （不进本轮的 collect_* 只读接口，接口面按主控要求只开 lights/ui/cameras）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderComp {
    pub shape: ColliderShape,
    /// box 全尺寸 / mesh 包围盒尺寸。
    pub size: [f32; 3],
    pub radius: f32,
    pub height: f32,
    pub is_trigger: bool,
    pub layer: u32,
    pub enabled: bool,
}

impl Default for ColliderComp {
    fn default() -> Self {
        Self {
            shape: ColliderShape::Box,
            size: [1.0, 1.0, 1.0],
            radius: 0.5,
            height: 2.0,
            is_trigger: false,
            layer: 1,
            enabled: true,
        }
    }
}

/// Physics/Rigidbody 组件（B21：编辑器可编辑、可序列化；运行期积分由宿主接线）。
///
/// `gravity` 是标量重力加速度（m/s²）；`is_static=true` 时不参与动力学积分。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhysicsComp {
    pub mass: f32,
    pub gravity: f32,
    pub friction: f32,
    pub restitution: f32,
    pub is_static: bool,
}

impl Default for PhysicsComp {
    fn default() -> Self {
        Self {
            mass: 1.0,
            gravity: 9.81,
            friction: 0.4,
            restitution: 0.2,
            is_static: false,
        }
    }
}

/// 音频源组件（数据层；播放由宿主/渲染线接线）。
#[derive(Clone, Debug, PartialEq)]
pub struct AudioComp {
    pub clip: String,
    pub volume: f32,
    pub looping: bool,
    pub spatial: bool,
    pub min_dist: f32,
    pub enabled: bool,
}

impl Default for AudioComp {
    fn default() -> Self {
        Self {
            clip: String::new(),
            volume: 1.0,
            looping: false,
            spatial: true,
            min_dist: 1.0,
            enabled: true,
        }
    }
}

/// 地形组件（尺寸/分段/纹理；高度场生成由渲染线接线）。
#[derive(Clone, Debug, PartialEq)]
pub struct TerrainComp {
    pub size: [f32; 2],
    pub segments: i32,
    pub height_scale: f32,
    pub texture: String,
    pub enabled: bool,
}

impl Default for TerrainComp {
    fn default() -> Self {
        Self {
            size: [100.0, 100.0],
            segments: 32,
            height_scale: 1.0,
            texture: String::new(),
            enabled: true,
        }
    }
}

/// 粒子发射器组件。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParticleComp {
    pub emitting: bool,
    pub rate: f32,
    pub lifetime: f32,
    pub speed: f32,
    pub size: f32,
    pub color: u32,
}

impl Default for ParticleComp {
    fn default() -> Self {
        Self {
            emitting: true,
            rate: 20.0,
            lifetime: 1.0,
            speed: 2.0,
            size: 0.2,
            color: 0xFFFFFF,
        }
    }
}

/// 刚体组件（数据层；本任务只提供可加/可读/只读采集，不做积分与物理循环）。
///
/// 静/动语义、重力积分、碰撞响应由主线接物理时实现；`kinematic` 表示运动学
/// 刚体（不受力、由脚本/动画驱动），`freeze_rotation` 锁定角运动。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RigidbodyComp {
    /// 质量（kg），0..10000。
    pub mass: f32,
    /// 线阻尼（速度衰减），0..100。
    pub drag: f32,
    /// 角阻尼（角速度衰减），0..100。
    pub angular_drag: f32,
    /// 是否受重力。
    pub gravity: bool,
    /// 运动学刚体（不受动力学积分）。
    pub kinematic: bool,
    /// 冻结旋转（角速度恒为 0）。
    pub freeze_rotation: bool,
    /// 组件是否启用（禁用时物理侧应跳过）。
    pub enabled: bool,
}

impl Default for RigidbodyComp {
    fn default() -> Self {
        Self {
            mass: 1.0,
            drag: 0.0,
            angular_drag: 0.05,
            gravity: true,
            kinematic: false,
            freeze_rotation: false,
            enabled: true,
        }
    }
}

/// 脚本绑定组件：事件名（`start`/`interact`/`tick`/`decide`/`execute`/...）+ 路径。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptComp {
    pub event: String,
    pub path: String,
    /// 绑定所在 .scene 行号（1 起）；config 合并绑定为 0。
    pub line: usize,
}

/// 盒形尺寸组件（全尺寸，不是半边长；渲染/碰撞时 /2）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxShape {
    pub size: [f32; 3],
}

impl Default for BoxShape {
    fn default() -> Self {
        Self {
            size: [1.0, 1.0, 1.0],
        }
    }
}

/// 组件种类（用于稳定的分组显示顺序；D2 面板按此顺序分组）。
///
/// 注意：这是**显示/分组顺序**，不是运行时 ECS 存储枚举。实体的组件仍以
/// `Option`/`Vec` 字段存储；同类型多组件（多相机/多脚本）的顺序就是其 `Vec`
/// 下标顺序，`remove` 后相对顺序保持稳定（D2 的 `RemoveComponentAt`/
/// `SetMainCameraAt` 按下标精确操作）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompKind {
    Transform,
    Camera,
    Mesh,
    Script,
    Collider,
    Trigger,
    Dialogue,
    Label,
    Color,
    Ui,
    Props,
}

impl CompKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CompKind::Transform => "Transform",
            CompKind::Camera => "Camera",
            CompKind::Mesh => "Mesh",
            CompKind::Script => "Script",
            CompKind::Collider => "Collider",
            CompKind::Trigger => "Trigger",
            CompKind::Dialogue => "Dialogue",
            CompKind::Label => "Label",
            CompKind::Color => "Color",
            CompKind::Ui => "Ui",
            CompKind::Props => "Props",
        }
    }
}

/// 一个实体：稳定字符串 id + 运行时句柄 + 父子层级 + 可选组件集合。
///
/// 组件以 `Option`/`Vec` 字段表达，可同时共存（如 Transform + Camera + Script
/// + Mesh）。未知键值走 [`Entity::props`] 自由表，保证前向兼容。
#[derive(Clone, Debug, PartialEq)]
pub struct Entity {
    pub id: EntityId,
    /// .scene 字符串 id（持久化身份，对应旧 `SceneNode.id`）。
    pub scene_id: String,
    pub name: String,
    pub kind: EntityKind,
    pub parent: Option<EntityId>,
    /// 直接子实体句柄（由 [`EntityWorld::rebuild_hierarchy`] 维护）。
    pub children: Vec<EntityId>,
    /// 层级深度（根=0；由 parent 链计算，上限 32，与 engine 大纲一致）。
    pub level: u32,
    pub active: bool,
    /// 编辑器大纲可见性（眼睛开关）；与运行期 `active` 分离。
    pub visible: bool,
    /// 编辑器锁定；锁定后视口 gizmo 不接受拖动。
    pub locked: bool,

    pub transform: Transform,
    /// 节点全尺寸（不是半边长）；旧 `SceneNode.size`，默认 [1,1,1]。
    /// 仅当 `collider=true` 时用于 XZ 碰撞；检查器始终显示。
    pub size: [f32; 3],
    /// 是否启用碰撞（旧 `collider` 布尔，与 size 独立）。
    pub collider: bool,
    /// 触发区全尺寸；None 表示用 `size`（旧 `trigger` 字段）。
    pub trigger: Option<BoxShape>,
    /// 一个实体可挂多个相机；主相机由选择规则决定，不是全局单例。
    pub cameras: Vec<CameraComp>,
    pub mesh: Option<MeshRef>,
    pub scripts: Vec<ScriptComp>,
    /// `talk` 引用的对话块 id。
    pub dialogue: Option<String>,
    pub label: String,
    /// 0x00RRGGBB（与 `becf_core::color::Color` 一致）。
    pub color: u32,
    /// 2D UI 子树标记（`ui` 关键字或 `prop ui=true`/`layer=ui`）。
    pub ui: bool,
    /// 未被结构化字段吸收的原始 prop 键值（顺序保留）。
    pub props: Vec<(String, String)>,
    /// D21 通用组件（顺序即插入顺序；schema 见 `component.rs`）。
    pub lights: Vec<LightComp>,
    pub uis: Vec<UiComp>,
    pub colliders: Vec<ColliderComp>,
    pub physics: Option<PhysicsComp>,
    pub audios: Vec<AudioComp>,
    pub terrains: Vec<TerrainComp>,
    pub particles: Vec<ParticleComp>,
    /// 刚体组件（每实体唯一；schema 见 component.rs）。
    pub rigidbodies: Vec<RigidbodyComp>,
}

impl Entity {
    /// 静态检视行（对应 engine `game.rs:1786-1820` 的非运行态部分）。
    ///
    /// 运行态行（距离玩家、加载错误）依赖 `EngineGame` 运行时状态，不在此推导
    /// （GAP-D1-6），仍由 engine `inspect` 提供。父节点显示字符串 scene_id，
    /// 与旧 `inspect` 的 `format!("{}", parent)` 一致。
    pub fn static_prop_rows(&self, world: &EntityWorld) -> Vec<PropRowDef> {
        let mut rows = Vec::new();
        let push = |g: &str, l: &str, v: String| PropRowDef {
            group: g.to_string(),
            label: l.to_string(),
            value: v,
        };

        rows.push(push("标识", "ID", self.scene_id.clone()));
        rows.push(push("标识", "名称", self.name.clone()));
        rows.push(push("标识", "类型", self.kind.as_str().to_string()));
        if let Some(p) = self.parent {
            let parent_id = world
                .get(p)
                .map(|e| e.scene_id.clone())
                .unwrap_or_else(|| p.as_u64().to_string());
            rows.push(push("层级", "父节点", parent_id));
        }
        rows.push(push(
            "变换",
            "位置",
            format!(
                "{:.2}, {:.2}, {:.2}",
                self.transform.pos[0], self.transform.pos[1], self.transform.pos[2]
            ),
        ));
        rows.push(push(
            "变换",
            "Yaw",
            format!("{:.1}°", self.transform.yaw.to_degrees()),
        ));
        rows.push(push(
            "外观",
            "尺寸",
            format!(
                "{:.2} × {:.2} × {:.2}",
                self.size[0], self.size[1], self.size[2]
            ),
        ));
        rows.push(push("外观", "颜色", format!("0x{:08X}", self.color)));
        rows.push(push(
            "碰撞",
            "碰撞体",
            if self.collider { "是" } else { "否" }.to_string(),
        ));
        if let Some(m) = &self.mesh {
            rows.push(push("模型", "逻辑卷#段", format!("{}#{}", m.volume, m.segment)));
        }
        if let Some(d) = &self.dialogue {
            rows.push(push("对话", "对话 ID", d.clone()));
        }
        if !self.label.is_empty() {
            rows.push(push("交互", "提示标签", self.label.clone()));
        }
        for b in &self.scripts {
            rows.push(push(
                "脚本",
                &format!("{} @行{}", b.event, b.line),
                b.path.clone(),
            ));
        }
        // D21：注册表驱动的组件行（新增组件类型无需改这里）。
        // D22：用 `all()`（不含 legacy Physics），保证列表与 Add Component 菜单同口径。
        for &kind in crate::component::ComponentKind::all() {
            if kind == crate::component::ComponentKind::Transform
                || kind == crate::component::ComponentKind::Script
            {
                continue;
            }
            let n = crate::component::count(self, kind);
            for i in 0..n {
                let label = if n > 1 {
                    format!("{} #{}", kind.as_str(), i + 1)
                } else {
                    kind.as_str().to_string()
                };
                rows.push(push("组件", &label, crate::component::summary(self, kind, i)));
            }
        }
        rows
    }

    /// 该实体当前挂载的组件种类，按 D2 面板固定分组顺序返回：
    /// Transform → Camera → Mesh → Script → Collider/Trigger/Dialogue/Label/
    /// Color/Ui/Props。Transform/Color 是始终存在的值组件。
    ///
    /// 同类型多组件（`cameras`/`scripts`）的内部顺序由 Vec 下标决定，
    /// 不在此枚举里重复展开；需要逐条组件时直接遍历 `cameras`/`scripts`。
    pub fn component_kinds(&self) -> Vec<CompKind> {
        let mut out = Vec::new();
        out.push(CompKind::Transform);
        if !self.cameras.is_empty() {
            out.push(CompKind::Camera);
        }
        if self.mesh.is_some() {
            out.push(CompKind::Mesh);
        }
        if !self.scripts.is_empty() {
            out.push(CompKind::Script);
        }
        if self.collider {
            out.push(CompKind::Collider);
        }
        if self.trigger.is_some() {
            out.push(CompKind::Trigger);
        }
        if self.dialogue.is_some() {
            out.push(CompKind::Dialogue);
        }
        if !self.label.is_empty() {
            out.push(CompKind::Label);
        }
        out.push(CompKind::Color);
        if self.ui {
            out.push(CompKind::Ui);
        }
        if !self.props.is_empty() {
            out.push(CompKind::Props);
        }
        out
    }

    /// 追加相机组件，返回其在 `cameras` 中的下标（顺序稳定）。
    pub fn add_camera(&mut self, cam: CameraComp) -> usize {
        let idx = self.cameras.len();
        self.cameras.push(cam);
        idx
    }

    /// 按下标删除相机；越界返回 None。Vec::remove 保持其余元素相对顺序。
    pub fn remove_camera_at(&mut self, idx: usize) -> Option<CameraComp> {
        if idx < self.cameras.len() {
            Some(self.cameras.remove(idx))
        } else {
            None
        }
    }

    /// 把指定下标相机设为该实体唯一 main（清除同实体其他相机的 main 标志）。
    /// 跨实体的多个 main 仍允许共存，由 [`EntityWorld::camera_plan`] 确定性决胜。
    pub fn set_main_camera_at(&mut self, idx: usize) -> bool {
        if idx >= self.cameras.len() {
            return false;
        }
        for (i, c) in self.cameras.iter_mut().enumerate() {
            c.main = i == idx;
        }
        true
    }

    /// 追加脚本绑定，返回其在 `scripts` 中的下标。
    pub fn add_script(&mut self, script: ScriptComp) -> usize {
        let idx = self.scripts.len();
        self.scripts.push(script);
        idx
    }

    /// 按下标删除脚本绑定；越界返回 None。
    pub fn remove_script_at(&mut self, idx: usize) -> Option<ScriptComp> {
        if idx < self.scripts.len() {
            Some(self.scripts.remove(idx))
        } else {
            None
        }
    }

    /// 软删除墓碑时清空全部组件数据（相机/脚本/网格/各通用组件）。
    ///
    /// `EntityCommand::DeleteEntity` 的级联块目前在 `entity_ui.rs` 内联同一组
    /// `clear`；并行改动落地时可改为调用本方法，或至少补
    /// `e.rigidbodies.clear()`（以及 `e.physics = None`），保证墓碑不保留组件数据。
    pub fn clear_components_for_tombstone(&mut self) {
        self.cameras.clear();
        self.scripts.clear();
        self.mesh = None;
        self.lights.clear();
        self.uis.clear();
        self.colliders.clear();
        self.physics = None;
        self.audios.clear();
        self.terrains.clear();
        self.particles.clear();
        self.rigidbodies.clear();
    }
}

/// 整棵实体树 + 场景级数据（出生点、旧顶层相机、对话块 id 表）。
#[derive(Clone, Debug, Default)]
pub struct EntityWorld {
    pub scene_name: String,
    /// x,y,z,yaw（弧度）。
    pub start: [f32; 4],
    /// 旧顶层 `camera` 指令的兼容落点；新格式应把相机挂到实体。
    pub fixed_camera: Option<CameraComp>,
    /// 对话块 id 集合（对话正文仍由 engine `Dialogue` 结构持有，scene.rs 适配）。
    pub dialogues: Vec<String>,
    pub entities: Vec<Entity>,
    /// scene_id → 首次分配的句柄（重复 id 时指向第一个，与旧 `Scene::node` 一致）。
    by_scene_id: HashMap<String, EntityId>,
    next_id: u64,
}

/// Play 前的完整作者场景快照。Stop 时整体恢复，避免运行期移动/增删/组件改动污染场景。
#[derive(Clone, Debug, Default)]
pub struct WorldSnapshot {
    pub scene_name: String,
    pub start: [f32; 4],
    pub fixed_camera: Option<CameraComp>,
    pub dialogues: Vec<String>,
    pub entities: Vec<Entity>,
    pub next_id: u64,
}

impl WorldSnapshot {
    /// 仅取实体变换，供“停止后恢复 transform”的轻量断言/调用。
    pub fn transforms(&self) -> Vec<(EntityId, Transform)> {
        self.entities
            .iter()
            .map(|e| (e.id, e.transform))
            .collect()
    }
}

impl EntityWorld {
    /// 捕获进入 Play 前的作者世界。
    pub fn snapshot_world(&self) -> WorldSnapshot {
        WorldSnapshot {
            scene_name: self.scene_name.clone(),
            start: self.start,
            fixed_camera: self.fixed_camera.clone(),
            dialogues: self.dialogues.clone(),
            entities: self.entities.clone(),
            next_id: self.next_id,
        }
    }

    /// 用 Play 前快照整体覆盖当前运行期世界；返回恢复后的实体数。
    ///
    /// `by_scene_id` 与 children/level 都在恢复后重建：
    /// - 同一 `scene_id` 重复时仍指向第一个实体（与 [`EntityWorld::insert`] 一致）；
    /// - 快照 id 若有空洞（播放期间删过实体），按 id 升序排好并**保留原 id**，
    ///   同时向 stderr 打印一行警告；此时 `get(id)` 的「id==下标」假设不再成立，
    ///   需调用方知晓（正常编辑流程为墓碑软删除，id 始终连续）。
    pub fn restore_world(&mut self, snapshot: &WorldSnapshot) -> usize {
        self.scene_name = snapshot.scene_name.clone();
        self.start = snapshot.start;
        self.fixed_camera = snapshot.fixed_camera.clone();
        self.dialogues = snapshot.dialogues.clone();
        self.entities = snapshot.entities.clone();
        self.next_id = snapshot.next_id;

        // 空洞检测：id 集合若不是 0..n-1 连续，统计缺失个数并警告（不改 id）。
        if !self.entities.is_empty() {
            let mut max_id = 0u64;
            for e in &self.entities {
                max_id = max_id.max(e.id.as_u64());
            }
            let holes = (max_id + 1) as usize - self.entities.len();
            if holes > 0 {
                eprintln!(
                    "[entity-ui] restore_world: 快照 id 不连续，仍有 {holes} 个空洞"
                );
            }
        }

        // 按 id 升序排列（保留原 id；连续快照下下标即 id）。
        self.entities.sort_by_key(|e| e.id.as_u64());

        self.reindex_scene_ids();
        self.rebuild_hierarchy();
        self.entities.len()
    }

    /// 清空并按当前 `entities` 重建 `scene_id → 首个 EntityId` 索引。
    /// 重复 scene_id 时保留第一个（与 [`EntityWorld::insert`] 的 `or_insert` 语义一致）。
    fn reindex_scene_ids(&mut self) {
        self.by_scene_id.clear();
        for e in &self.entities {
            self.by_scene_id
                .entry(e.scene_id.clone())
                .or_insert(e.id);
        }
    }

    /// 只恢复 transform；实体增删和组件改动仍由 [`EntityWorld::restore_world`] 处理。
    pub fn restore_transforms(&mut self, transforms: &[(EntityId, Transform)]) {
        for (id, transform) in transforms {
            if let Some(e) = self.get_mut(*id) {
                e.transform = *transform;
            }
        }
    }

    pub fn new(scene_name: impl Into<String>) -> Self {
        Self {
            scene_name: scene_name.into(),
            ..Default::default()
        }
    }

    /// 插入一个实体并返回句柄。重复 `scene_id` 时仍追加（旧解析允许重复节点），
    /// 但 id 索引只指向第一个，与 `Scene::node()` 行为一致。
    pub fn insert(&mut self, scene_id: &str, name: &str, kind: EntityKind) -> EntityId {
        let id = EntityId::from_u64(self.next_id);
        self.next_id += 1;
        let entity = Entity {
            id,
            scene_id: scene_id.to_string(),
            name: name.to_string(),
            kind,
            parent: None,
            children: Vec::new(),
            level: 0,
            active: true,
            visible: true,
            locked: false,
            transform: Transform::default(),
            size: [1.0, 1.0, 1.0],
            collider: false,
            trigger: None,
            cameras: Vec::new(),
            mesh: None,
            scripts: Vec::new(),
            dialogue: None,
            label: String::new(),
            color: 0x888888,
            ui: false,
            props: Vec::new(),
            lights: Vec::new(),
            uis: Vec::new(),
            colliders: Vec::new(),
            physics: None,
            audios: Vec::new(),
            terrains: Vec::new(),
            particles: Vec::new(),
            rigidbodies: Vec::new(),
        };
        self.entities.push(entity);
        self.by_scene_id
            .entry(scene_id.to_string())
            .or_insert(id);
        id
    }

    /// 追加一个外部构造好的实体（Duplicate 命令克隆子树专用）。
    ///
    /// 与 [`EntityWorld::insert`] 不同：不填默认 Transform/组件，调用方负责把克隆体的
    /// 字段备好；新 id 由世界分配并单调递增，`scene_id` 登记进反查表（重复 id 指向首个，
    /// 与 `insert` 口径一致）。`parent`/`children` 由调用方在新旧 id 映射建好后回填，
    /// 批量复制结束后统一调用 [`EntityWorld::rebuild_hierarchy`]。
    pub fn append_clone(&mut self, mut entity: Entity) -> EntityId {
        let id = EntityId::from_u64(self.next_id);
        self.next_id += 1;
        entity.id = id;
        let scene_id = entity.scene_id.clone();
        self.entities.push(entity);
        self.by_scene_id.entry(scene_id).or_insert(id);
        id
    }

    pub fn get(&self, id: EntityId) -> Option<&Entity> {
        self.entities.get(id.as_u64() as usize)
    }

    pub fn get_mut(&mut self, id: EntityId) -> Option<&mut Entity> {
        self.entities.get_mut(id.as_u64() as usize)
    }

    pub fn by_scene_id(&self, scene_id: &str) -> Option<EntityId> {
        self.by_scene_id.get(scene_id).copied()
    }

    /// 设置父子关系并重建层级（children/level）。父不存在或成环时忽略。
    pub fn set_parent(&mut self, child: EntityId, parent: Option<EntityId>) {
        if let Some(p) = parent {
            if p == child || self.would_create_cycle(child, p) {
                return;
            }
        }
        if let Some(c) = self.get_mut(child) {
            c.parent = parent;
        }
        self.rebuild_hierarchy();
    }

    fn would_create_cycle(&self, child: EntityId, new_parent: EntityId) -> bool {
        let mut cur = Some(new_parent);
        let mut guard = 0;
        while let Some(id) = cur {
            if id == child {
                return true;
            }
            guard += 1;
            if guard > 64 {
                return true;
            }
            cur = self.get(id).and_then(|e| e.parent);
        }
        false
    }

    /// 依据 parent 链重算 children 与 level（根=0，上限 32，与 engine 大纲一致）。
    pub fn rebuild_hierarchy(&mut self) {
        for e in &mut self.entities {
            e.children.clear();
            e.level = 0;
        }
        let parents: Vec<Option<EntityId>> = self.entities.iter().map(|e| e.parent).collect();
        for (i, p) in parents.into_iter().enumerate() {
            if let Some(pid) = p {
                if let Some(parent) = self.entities.get_mut(pid.as_u64() as usize) {
                    parent.children.push(EntityId::from_u64(i as u64));
                }
            }
        }
        for i in 0..self.entities.len() {
            let mut depth = 0u32;
            let mut cur = self.entities[i].parent;
            while let Some(pid) = cur {
                depth += 1;
                if depth > 32 {
                    break;
                }
                cur = self
                    .entities
                    .get(pid.as_u64() as usize)
                    .and_then(|p| p.parent);
            }
            self.entities[i].level = depth;
        }
    }

    /// 复刻 engine `hierarchy()`（`crates/becf-engine/src/game.rs:1808-1840`）的
    /// 静态部分：显示名、缩进深度、可展开判定、图标类型。
    ///
    /// 只输出 `active=true` 的实体（软删除墓碑不进大纲，D2 P5）。
    /// 注意：过滤后返回行的下标**不再等于** `entities` 下标；需要把选中行映射回
    /// 实体时用 [`EntityWorld::hierarchy_entries`]（返回 `(EntityId, HierRow)`）。
    pub fn hier_rows(&self) -> Vec<HierRow> {
        self.hierarchy_entries()
            .into_iter()
            .map(|(_, row)| row)
            .collect()
    }

    /// 同 [`EntityWorld::hier_rows`]，但每行附带稳定实体句柄，供编辑器选中/
    /// 命令按 id 精确操作（跳过墓碑后仍能映射回 `EntityId`）。
    pub fn hierarchy_entries(&self) -> Vec<(EntityId, HierRow)> {
        self.entities
            .iter()
            .filter(|n| n.active)
            .map(|n| {
                (
                    n.id,
                    HierRow {
                        name: if n.label.is_empty() {
                            format!("{} ({})", n.name, n.scene_id)
                        } else {
                            format!("{} · {}", n.label, n.name)
                        },
                        tint: n.color,
                        depth: n.level as i32,
                        expandable: n.children.iter().any(|c| {
                            self.get(*c).is_some_and(|child| child.active)
                        }),
                        kind: n.kind.to_item_kind(),
                    },
                )
            })
            .collect()
    }

    /// 收集全部相机来源（活跃实体的相机 + 旧顶层固定机位）。
    ///
    /// 软删除实体（`active=false`）的相机不进计划（D2 P5）。
    /// 固定机位使用保留句柄 [`EntityId::MAX`]（不会与加载期分配的 id 冲突）；
    /// 相机优先级见 [`EntityWorld::camera_plan`]。
    pub fn camera_sources(&self) -> Vec<CameraSource<'_>> {
        let mut out = Vec::new();
        for e in &self.entities {
            if !e.active {
                continue;
            }
            for (ci, cam) in e.cameras.iter().enumerate() {
                out.push(CameraSource {
                    entity: e.id,
                    camera_index: ci,
                    camera: cam,
                    world_pos: e.transform.pos,
                    yaw: e.transform.yaw,
                });
            }
        }
        if let Some(cam) = &self.fixed_camera {
            out.push(CameraSource {
                entity: EntityId::MAX,
                camera_index: 0,
                camera: cam,
                world_pos: [0.0; 3],
                yaw: 0.0,
            });
        }
        out
    }

    /// 按视口宽高比生成有序相机 pass 计划（纯函数）。
    ///
    /// # 相机优先级（主控 2026-12-10 决策，从高到低）
    ///
    /// 1. **实体上的主相机组件**（`CameraComp.main=true`，多个时按 depth/id
    ///    确定性决胜）；
    /// 2. **场景 `.scene` 顶层 camera**（`fixed_camera`，旧固定机位）；
    /// 3. **脚本 `camera_set`**（运行时覆盖 `cam_fixed`，engine 侧瞬态状态，
    ///    不在本纯数据模型内）；
    /// 4. **轨道相机**（`cam_yaw/pitch/dist`，engine 侧运行时回退）。
    ///
    /// 本函数只覆盖 1、2（静态/场景层）。3、4 由 engine `draw_world`/`camera_set`
    /// 在运行时实现：当 `camera_plan().main_entity` 为 `Some` 时应优先使用实体
    /// 主相机，否则沿用 `cam_fixed`（它本身已合并顶层 camera 与 `camera_set`），
    /// 再否则轨道相机。`passes` 为逐相机渲染顺序（选中的活动主相机在首位，
    /// 其余按 main/depth/id）；`main_entity` 是选中的活动相机。
    pub fn camera_plan(&self, aspect: f32) -> CameraPlan {
        plan_cameras(&self.camera_sources(), aspect)
    }

    // ─────────────────────────────────────────────────────────────────────────
    // D21：父链世界变换 + 三个只读收集接口（渲染侧接线由主线做）
    // ─────────────────────────────────────────────────────────────────────────

    /// 世界变换：沿 parent 链累加位置/旋转/缩放，返回
    /// `(世界位置, 世界 yaw（弧度）, 世界缩放)`。
    ///
    /// 旋转只绕 Y（与 [`Transform`] 一致）；父级缩放按父空间缩放子偏移。
    /// 链上实体缺失或层级超过 64 时返回 None（防坏数据死循环）。
    pub fn world_transform(&self, id: EntityId) -> Option<([f32; 3], f32, [f32; 3])> {
        let mut chain: Vec<&Entity> = Vec::new();
        let mut cur = Some(id);
        while let Some(cid) = cur {
            let e = self.get(cid)?;
            chain.push(e);
            cur = e.parent;
            if chain.len() > 64 {
                return None;
            }
        }
        let mut pos = [0.0f32; 3];
        let mut yaw = 0.0f32;
        let mut scale = [1.0f32; 3];
        for e in chain.iter().rev() {
            let (sy, cy) = yaw.sin_cos();
            let p = e.transform.pos;
            pos = [
                pos[0] + (cy * p[0] + sy * p[2]) * scale[0],
                pos[1] + p[1] * scale[1],
                pos[2] + (-sy * p[0] + cy * p[2]) * scale[2],
            ];
            yaw += e.transform.yaw;
            scale = [
                scale[0] * e.transform.scale[0],
                scale[1] * e.transform.scale[1],
                scale[2] * e.transform.scale[2],
            ];
        }
        Some((pos, yaw, scale))
    }

    /// 收集全部光源（活跃实体上的每个 Light 实例一条），已按父链求世界变换。
    ///
    /// 只读、纯数据：不剔除 `enabled=false` 的实例（由渲染侧按 `light.enabled`
    /// 决定是否参与光照，便于编辑器预览与诊断逐条对照）。
    pub fn collect_lights(&self) -> Vec<LightInstance> {
        let mut out = Vec::new();
        for e in &self.entities {
            if !e.active || e.lights.is_empty() {
                continue;
            }
            let Some((world_pos, world_yaw, _)) = self.world_transform(e.id) else {
                continue;
            };
            for (index, light) in e.lights.iter().enumerate() {
                out.push(LightInstance {
                    entity: e.id,
                    index,
                    light: *light,
                    world_pos,
                    world_yaw,
                    direction: light.travel_dir(world_yaw),
                });
            }
        }
        out
    }

    /// 收集全部 UI 组件（screen/world 两类都在内，由 `ui.space` 区分）。
    pub fn collect_ui(&self) -> Vec<UiInstance> {
        let mut out = Vec::new();
        for e in &self.entities {
            if !e.active || e.uis.is_empty() {
                continue;
            }
            let Some((world_pos, world_yaw, _)) = self.world_transform(e.id) else {
                continue;
            };
            for (index, ui) in e.uis.iter().enumerate() {
                out.push(UiInstance {
                    entity: e.id,
                    index,
                    ui: ui.clone(),
                    world_pos,
                    world_yaw,
                });
            }
        }
        out
    }

    /// 收集全部实体相机（不含旧顶层固定机位 `fixed_camera`，它是兼容 shim）。
    pub fn collect_cameras(&self) -> Vec<CameraInstance> {
        let mut out = Vec::new();
        for e in &self.entities {
            if !e.active || e.cameras.is_empty() {
                continue;
            }
            let Some((world_pos, world_yaw, _)) = self.world_transform(e.id) else {
                continue;
            };
            for (index, camera) in e.cameras.iter().enumerate() {
                out.push(CameraInstance {
                    entity: e.id,
                    index,
                    camera: camera.clone(),
                    world_pos,
                    world_yaw,
                });
            }
        }
        out
    }

    /// 收集全部刚体实例（活跃实体；父链断裂/超深的实体跳过，规则同
    /// [`EntityWorld::collect_lights`]）。
    ///
    /// 每个实例附带该实体**第一个** ColliderComp 的克隆（没有则 `None`），
    /// 以及父链累加后的世界位置/yaw。只读、纯数据：不剔除 `enabled=false`
    /// 的刚体（由物理侧按 `body.enabled` 决定是否积分）。
    pub fn collect_rigidbodies(&self) -> Vec<RigidbodyInstance> {
        let mut out = Vec::new();
        for e in &self.entities {
            if !e.active || e.rigidbodies.is_empty() {
                continue;
            }
            let Some((world_pos, world_yaw, _)) = self.world_transform(e.id) else {
                continue;
            };
            let collider = e.colliders.first().cloned();
            for (index, body) in e.rigidbodies.iter().enumerate() {
                out.push(RigidbodyInstance {
                    entity: e.id,
                    index,
                    body: *body,
                    collider: collider.clone(),
                    world_pos,
                    world_yaw,
                });
            }
        }
        out
    }

    /// 实体世界轴对齐包围盒（AABB），供编辑器 line-frame 绘制与拾取。
    ///
    /// 以 [`EntityWorld::world_transform`] 的世界位置为中心；半尺寸来源：
    /// 1. 实体挂了 Mesh：取节点全尺寸 [`Entity::size`]（`MeshRef` 本身不携带
    ///    尺寸字段，旧 `.scene` 的 `size` 落在 `Entity.size`）；
    /// 2. 否则取第一个 ColliderComp：球体用 `radius` 作半边长，其余形状用
    ///    `size`（全尺寸）的一半；
    /// 3. 半尺寸再逐轴乘世界缩放。
    ///
    /// 无 mesh 且无 collider，或几何尺寸全为 0 时返回 `None`。
    /// 注意：当前只做轴对齐缩放，不按世界 yaw 旋转包围盒（line-frame 拾取的
    /// 近似口径；需要旋转 OBB 时由主线扩展）。
    pub fn entity_world_aabb(
        &self,
        id: EntityId,
    ) -> Option<([f32; 3], [f32; 3])> {
        let e = self.get(id)?;
        let (center, _world_yaw, scale) = self.world_transform(id)?;

        let full: [f32; 3] = if e.mesh.is_some() {
            e.size
        } else if let Some(c) = e.colliders.first() {
            match c.shape {
                ColliderShape::Sphere => [c.radius * 2.0; 3],
                // Box/Capsule/Mesh 的 size 均为全尺寸（Capsule 的高度另存 height）。
                _ => c.size,
            }
        } else {
            return None;
        };

        let half = [
            full[0] * 0.5 * scale[0],
            full[1] * 0.5 * scale[1],
            full[2] * 0.5 * scale[2],
        ];
        if half.iter().all(|h| *h == 0.0) {
            return None;
        }

        Some((
            [
                center[0] - half[0],
                center[1] - half[1],
                center[2] - half[2],
            ],
            [
                center[0] + half[0],
                center[1] + half[1],
                center[2] + half[2],
            ],
        ))
    }
}

/// 相机来源：相机组件 + 所属实体的世界变换（用于缺省 eye/target 推导）。
pub struct CameraSource<'a> {
    pub entity: EntityId,
    /// 相机在所属实体 `cameras` Vec 中的下标（固定机位为 0）。
    pub camera_index: usize,
    pub camera: &'a CameraComp,
    pub world_pos: [f32; 3],
    pub yaw: f32,
}

/// 一个光源实例（[`EntityWorld::collect_lights`] 的输出）。
#[derive(Clone, Debug, PartialEq)]
pub struct LightInstance {
    pub entity: EntityId,
    /// 在所属实体 `lights` Vec 中的下标。
    pub index: usize,
    pub light: LightComp,
    /// 父链累加后的世界位置。
    pub world_pos: [f32; 3],
    pub world_yaw: f32,
    /// 光的传播方向（单位向量，世界空间；`travel_dir`）。
    pub direction: [f32; 3],
}

/// 一个 UI 组件实例（[`EntityWorld::collect_ui`] 的输出）。
#[derive(Clone, Debug, PartialEq)]
pub struct UiInstance {
    pub entity: EntityId,
    pub index: usize,
    pub ui: UiComp,
    pub world_pos: [f32; 3],
    pub world_yaw: f32,
}

/// 一个实体相机实例（[`EntityWorld::collect_cameras`] 的输出）。
#[derive(Clone, Debug, PartialEq)]
pub struct CameraInstance {
    pub entity: EntityId,
    pub index: usize,
    pub camera: CameraComp,
    pub world_pos: [f32; 3],
    pub world_yaw: f32,
}

/// 一个刚体实例（[`EntityWorld::collect_rigidbodies`] 的输出）。
#[derive(Clone, Debug, PartialEq)]
pub struct RigidbodyInstance {
    pub entity: EntityId,
    /// 刚体在所属实体 `rigidbodies` Vec 中的下标。
    pub index: usize,
    pub body: RigidbodyComp,
    /// 该实体第一个碰撞体的克隆（无碰撞体为 `None`）。
    pub collider: Option<ColliderComp>,
    /// 父链累加后的世界位置。
    pub world_pos: [f32; 3],
    pub world_yaw: f32,
}

/// 单个渲染 pass 的全部数据（供 C 线 GL/VK 消费）。
///
/// `view`/`proj` 已按 `aspect` 计算；`eye/target/up/fov/depth/layer_mask/main`
/// 同时保留，便于渲染层做视锥/层过滤与调试显示。
#[derive(Clone, Debug)]
pub struct CameraPass {
    pub entity: EntityId,
    /// 该相机在所属实体 `cameras` Vec 中的下标（同实体多相机的稳定次序）。
    pub camera_index: usize,
    pub main: bool,
    pub depth: i32,
    pub layer_mask: u32,
    pub fov_y: f32,
    pub near: f32,
    pub far: f32,
    pub eye: [f32; 3],
    pub target: [f32; 3],
    pub up: [f32; 3],
    pub view: Mat4,
    pub proj: Mat4,
}

/// 有序相机计划：`passes` 即逐相机渲染顺序；`main_entity` 为选中的活动相机。
#[derive(Clone, Debug, Default)]
pub struct CameraPlan {
    pub passes: Vec<CameraPass>,
    pub main_entity: Option<EntityId>,
}

/// 确定性相机选择/排序纯函数。
///
/// 选择优先级（主控 2026-12-10 决策）：
/// 1. 实体上的 `main=true` 相机：先按 `depth` 升序、同 depth 按实体 id 升序、
///    再按相机在实体上的 Vec 下标升序，取第一个；
/// 2. 若无实体主相机，回退到旧顶层固定机位（`EntityId::MAX`）；
/// 3. 脚本 `camera_set` 与轨道相机是 engine 运行时层，不在本纯函数内（见
///    [`EntityWorld::camera_plan`] 文档）。
///
/// `passes` 排序：选中的活动 pass 置顶，其余按 `main` 优先、`depth` 升序、
/// 实体 id、相机下标升序。
pub fn plan_cameras(sources: &[CameraSource<'_>], aspect: f32) -> CameraPlan {
    let mut passes: Vec<CameraPass> = sources
        .iter()
        .filter(|s| s.camera.enabled)
        .map(|s| {
            let (eye, target) = s.camera.resolve_world(s.world_pos, s.yaw);
            let view = Mat4::look_at(v3(eye), v3(target), v3(s.camera.up));
            let proj = Mat4::perspective(s.camera.fov_y, aspect, s.camera.near, s.camera.far);
            CameraPass {
                entity: s.entity,
                camera_index: s.camera_index,
                main: s.camera.main,
                depth: s.camera.depth,
                layer_mask: s.camera.layer_mask,
                fov_y: s.camera.fov_y,
                near: s.camera.near,
                far: s.camera.far,
                eye,
                target,
                up: s.camera.up,
                view,
                proj,
            }
        })
        .collect();

    // 选择活动主相机：实体 main 优先（depth/id/相机下标），否则固定机位。
    let mut entity_best: Option<(i32, EntityId, usize)> = None;
    let mut fixed_best: Option<(i32, usize)> = None;
    for p in &passes {
        if !p.main {
            continue;
        }
        if p.entity == EntityId::MAX {
            if fixed_best.is_none() {
                fixed_best = Some((p.depth, p.camera_index));
            }
        } else {
            let key = (p.depth, p.entity, p.camera_index);
            if entity_best.map_or(true, |k| key < k) {
                entity_best = Some(key);
            }
        }
    }
    let selected: Option<(EntityId, usize)> = entity_best
        .map(|(_, e, ci)| (e, ci))
        .or_else(|| fixed_best.map(|(_, ci)| (EntityId::MAX, ci)));
    let main_entity = selected.map(|(e, _)| e);

    passes.sort_by(|a, b| {
        let a_sel = selected.is_some_and(|(e, ci)| a.entity == e && a.camera_index == ci);
        let b_sel = selected.is_some_and(|(e, ci)| b.entity == e && b.camera_index == ci);
        b_sel
            .cmp(&a_sel)
            .then_with(|| b.main.cmp(&a.main))
            .then_with(|| a.depth.cmp(&b.depth))
            .then_with(|| a.entity.cmp(&b.entity))
            .then_with(|| a.camera_index.cmp(&b.camera_index))
    });

    CameraPlan {
        passes,
        main_entity,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cam(main: bool, depth: i32, eye: [f32; 3]) -> CameraComp {
        CameraComp {
            main,
            depth,
            eye: Some(eye),
            target: Some([0.0, 0.0, 0.0]),
            ..Default::default()
        }
    }

    fn src(id: u64, main: bool, depth: i32) -> CameraSource<'static> {
        // 泄漏一个静态 CameraComp 以获得 'static 引用（测试专用）。
        let c: &'static CameraComp = Box::leak(Box::new(cam(main, depth, [0.0, 0.0, 5.0])));
        CameraSource {
            entity: EntityId::from_u64(id),
            camera_index: 0,
            camera: c,
            world_pos: [0.0; 3],
            yaw: 0.0,
        }
    }

    #[test]
    fn main_first_then_depth_then_entity_id() {
        let sources = vec![
            src(10, false, 10),
            src(2, true, 5),
            src(3, true, 0),
            src(4, false, 0),
        ];
        let plan = plan_cameras(&sources, 1.0);
        let order: Vec<u64> = plan.passes.iter().map(|p| p.entity.as_u64()).collect();
        // 主相机组：depth0(id3) 先于 depth5(id2)；非主组：depth0(id4) 先于 depth10(id10)。
        assert_eq!(order, vec![3, 2, 4, 10]);
        assert_eq!(plan.main_entity, Some(EntityId::from_u64(3)));
        assert!(plan.passes[0].main);
        assert!(!plan.passes[2].main);
    }

    #[test]
    fn same_depth_tie_breaks_by_entity_id() {
        let sources = vec![src(9, true, 1), src(3, true, 1), src(7, true, 1)];
        let plan = plan_cameras(&sources, 1.0);
        let order: Vec<u64> = plan.passes.iter().map(|p| p.entity.as_u64()).collect();
        assert_eq!(order, vec![3, 7, 9]);
        assert_eq!(plan.main_entity, Some(EntityId::from_u64(3)));
    }

    #[test]
    fn disabled_camera_is_excluded() {
        let mut c = cam(true, 0, [0.0, 0.0, 5.0]);
        c.enabled = false;
        let sources = vec![CameraSource {
            entity: EntityId::from_u64(1),
            camera_index: 0,
            camera: &c,
            world_pos: [0.0; 3],
            yaw: 0.0,
        }];
        let plan = plan_cameras(&sources, 1.0);
        assert!(plan.passes.is_empty());
        assert_eq!(plan.main_entity, None);
    }

    #[test]
    fn pass_carries_mask_fov_and_matrices() {
        let c = CameraComp {
            main: true,
            depth: 2,
            layer_mask: 0b1010,
            fov_y: std::f32::consts::FRAC_PI_2,
            near: 0.1,
            far: 100.0,
            eye: Some([0.0, 0.0, 5.0]),
            target: Some([0.0, 0.0, 0.0]),
            ..Default::default()
        };
        let sources = vec![CameraSource {
            entity: EntityId::from_u64(42),
            camera_index: 0,
            camera: &c,
            world_pos: [0.0; 3],
            yaw: 0.0,
        }];
        let plan = plan_cameras(&sources, 16.0 / 9.0);
        assert_eq!(plan.passes.len(), 1);
        let p = &plan.passes[0];
        assert_eq!(p.layer_mask, 0b1010);
        assert_eq!(p.depth, 2);
        assert!((p.fov_y - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
        assert_eq!(p.eye, [0.0, 0.0, 5.0]);
        assert_eq!(p.target, [0.0, 0.0, 0.0]);
        // 透视投影第 3 列第 4 行（列主序存储下为 m[2][3]）应为 -1。
        assert!((p.proj.m[2][3] + 1.0).abs() < 1e-6);
        // view 矩阵有限。
        for row in &p.view.m {
            for v in row {
                assert!(v.is_finite());
            }
        }
    }

    #[test]
    fn missing_eye_target_derives_from_yaw_forward() {
        let c = CameraComp::default();
        let (eye, target) = c.resolve_world([1.0, 0.0, 2.0], std::f32::consts::FRAC_PI_2);
        assert_eq!(eye, [1.0, 0.0, 2.0]);
        // yaw=π/2 → forward=(1,0,0)。
        assert!((target[0] - 2.0).abs() < 1e-6);
        assert!((target[2] - 2.0).abs() < 1e-6);
    }

    #[test]
    fn hierarchy_levels_children_and_hier_rows() {
        let mut w = EntityWorld::new("t");
        let root = w.insert("root", "Root", EntityKind::Root);
        let a = w.insert("a", "A", EntityKind::Group);
        let b = w.insert("b", "B", EntityKind::Mesh);
        w.set_parent(a, Some(root));
        w.set_parent(b, Some(a));
        assert_eq!(w.get(root).unwrap().level, 0);
        assert_eq!(w.get(a).unwrap().level, 1);
        assert_eq!(w.get(b).unwrap().level, 2);
        assert_eq!(w.get(root).unwrap().children, vec![a]);
        assert_eq!(w.get(a).unwrap().children, vec![b]);

        let rows = w.hier_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].depth, 0);
        assert!(rows[0].expandable);
        assert_eq!(rows[1].depth, 1);
        assert!(rows[1].expandable);
        assert_eq!(rows[2].depth, 2);
        assert!(!rows[2].expandable);
        assert_eq!(rows[2].kind, ItemKind::Mesh);
        // 无 label 时显示 `name (scene_id)`。
        assert_eq!(rows[2].name, "B (b)");

        // 检视行父节点显示字符串 scene_id（与 engine inspect 一致）。
        let b_rows = w.get(b).unwrap().static_prop_rows(&w);
        assert_eq!(
            b_rows
                .iter()
                .find(|r| r.label == "父节点")
                .map(|r| r.value.as_str()),
            Some("a")
        );
    }

    #[test]
    fn cycle_parent_is_rejected() {
        let mut w = EntityWorld::new("t");
        let a = w.insert("a", "A", EntityKind::Group);
        let b = w.insert("b", "B", EntityKind::Group);
        w.set_parent(a, Some(b));
        // b 的父设为 a 会成环，应被忽略，b 仍无父。
        w.set_parent(b, Some(a));
        assert_eq!(w.get(b).unwrap().parent, None);
    }

    #[test]
    fn static_prop_rows_cover_identity_transform_model_scripts() {
        let mut w = EntityWorld::new("t");
        let id = w.insert("elaina", "伊蕾娜", EntityKind::Mesh);
        let e = w.get_mut(id).unwrap();
        e.transform.pos = [0.0, 0.0, 0.15];
        e.transform.yaw = 3.14159;
        e.mesh = Some(MeshRef {
            volume: "elaina_apprentice".into(),
            segment: "elaina_apprentice".into(),
            line: 52,
            ..MeshRef::default()
        });
        e.scripts.push(ScriptComp {
            event: "start".into(),
            path: "scripts/x.becf".into(),
            line: 44,
        });
        e.label = "伊蕾娜".to_string();
        drop(e);
        let rows = w.get(id).unwrap().static_prop_rows(&w);
        let find = |label: &str| rows.iter().find(|r| r.label == label).map(|r| r.value.clone());
        assert_eq!(find("ID").as_deref(), Some("elaina"));
        assert_eq!(find("名称").as_deref(), Some("伊蕾娜"));
        assert_eq!(find("类型").as_deref(), Some("Mesh"));
        assert!(find("位置").unwrap().contains("0.15"));
        assert_eq!(
            find("逻辑卷#段").as_deref(),
            Some("elaina_apprentice#elaina_apprentice")
        );
        assert_eq!(find("提示标签").as_deref(), Some("伊蕾娜"));
        assert_eq!(
            find("start @行44").as_deref(),
            Some("scripts/x.becf")
        );
    }

    #[test]
    fn entity_kind_roundtrip() {
        for k in [
            EntityKind::Root,
            EntityKind::Group,
            EntityKind::Mesh,
            EntityKind::Sprite,
            EntityKind::Light,
            EntityKind::Camera,
            EntityKind::Trigger,
            EntityKind::Dialogue,
            EntityKind::Interact,
        ] {
            assert_eq!(EntityKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(EntityKind::parse("nope"), None);
    }

    #[test]
    fn fixed_camera_is_main_and_included_in_plan() {
        let mut w = EntityWorld::new("t");
        w.fixed_camera = Some(CameraComp::fixed_shot(
            [0.0, 1.45, -2.2],
            [0.0, 0.95, 0.15],
        ));
        let plan = w.camera_plan(1.6);
        assert_eq!(plan.passes.len(), 1);
        assert!(plan.passes[0].main);
        assert_eq!(plan.main_entity, Some(EntityId::MAX));
        assert_eq!(plan.passes[0].eye, [0.0, 1.45, -2.2]);
    }

    #[test]
    fn tombstone_is_filtered_from_hierarchy_and_cameras() {
        let mut w = EntityWorld::new("t");
        let a = w.insert("a", "A", EntityKind::Group);
        let b = w.insert("b", "B", EntityKind::Mesh);
        w.set_parent(b, Some(a));
        w.get_mut(b).unwrap().cameras.push(CameraComp::default());
        // 软删除 b（D2 墓碑）。
        w.get_mut(b).unwrap().active = false;

        // hier_rows 与 hierarchy_entries 都跳过墓碑。
        assert_eq!(w.hier_rows().len(), 1);
        let entries = w.hierarchy_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, a);
        // 父节点的 expandable 不再因墓碑子节点为 true。
        assert!(!entries[0].1.expandable);

        // 墓碑相机不进计划。
        assert!(w.camera_sources().is_empty());
        assert!(w.camera_plan(1.0).passes.is_empty());

        // 实体本身仍在 entities（软删除不压缩下标，id==vec 下标不变）。
        assert_eq!(w.entities.len(), 2);
        assert!(!w.get(b).unwrap().active);
    }

    #[test]
    fn entity_main_beats_scene_fixed_regardless_of_depth() {
        // 顶层固定机位 depth=0；实体主相机 depth=5。
        // 主控优先级：实体主相机 > 场景顶层 camera。
        let mut w = EntityWorld::new("t");
        w.fixed_camera = Some(CameraComp::fixed_shot(
            [0.0, 1.0, 5.0],
            [0.0, 0.0, 0.0],
        ));
        let cube = w.insert("cube", "Cube", EntityKind::Mesh);
        w.get_mut(cube).unwrap().cameras.push(CameraComp {
            main: true,
            depth: 5,
            eye: Some([0.0, 2.0, 3.0]),
            target: Some([0.0, 1.0, 0.0]),
            ..Default::default()
        });

        let plan = w.camera_plan(1.0);
        assert_eq!(plan.main_entity, Some(cube));
        // 选中的实体主相机置顶，即便 depth 更大。
        assert_eq!(plan.passes[0].entity, cube);
        assert_eq!(plan.passes[0].eye, [0.0, 2.0, 3.0]);
        // 固定机位仍作为非活动 pass 保留在列表中（depth 排序在后）。
        assert_eq!(plan.passes.len(), 2);
        assert_eq!(plan.passes[1].entity, EntityId::MAX);
    }

    #[test]
    fn camera_index_is_stable_and_main_is_unique_per_entity() {
        let mut w = EntityWorld::new("t");
        let e = w.insert("cube", "Cube", EntityKind::Mesh);
        let idx0 = w.get_mut(e).unwrap().add_camera(CameraComp::default());
        let idx1 = w.get_mut(e).unwrap().add_camera(CameraComp::default());
        assert_eq!((idx0, idx1), (0, 1));

        // 设 idx1 为主：同实体其他相机 main 被清除。
        assert!(w.get_mut(e).unwrap().set_main_camera_at(1));
        let cams = &w.get(e).unwrap().cameras;
        assert!(!cams[0].main);
        assert!(cams[1].main);

        // 删除 idx0 后，原 idx1 前移到 0，相对顺序不变。
        let removed = w.get_mut(e).unwrap().remove_camera_at(0);
        assert!(removed.is_some());
        assert_eq!(w.get(e).unwrap().cameras.len(), 1);
        assert!(w.get(e).unwrap().cameras[0].main);
        assert!(!w.get_mut(e).unwrap().set_main_camera_at(99));
    }

    #[test]
    fn script_index_remove_keeps_relative_order() {
        let mut w = EntityWorld::new("t");
        let e = w.insert("n", "N", EntityKind::Group);
        let id0 = w.get_mut(e).unwrap().add_script(ScriptComp {
            event: "start".into(),
            path: "a.becf".into(),
            line: 1,
        });
        let id1 = w.get_mut(e).unwrap().add_script(ScriptComp {
            event: "interact".into(),
            path: "b.becf".into(),
            line: 2,
        });
        assert_eq!((id0, id1), (0, 1));
        w.get_mut(e).unwrap().remove_script_at(0);
        let scripts = &w.get(e).unwrap().scripts;
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts[0].path, "b.becf");
    }

    #[test]
    fn component_kinds_follow_fixed_group_order() {
        let mut w = EntityWorld::new("t");
        let e = w.insert("n", "N", EntityKind::Mesh);
        let ent = w.get_mut(e).unwrap();
        ent.cameras.push(CameraComp::default());
        ent.mesh = Some(MeshRef {
            volume: "v".into(),
            segment: "s".into(),
            line: 0,
            ..MeshRef::default()
        });
        ent.scripts.push(ScriptComp {
            event: "start".into(),
            path: "x".into(),
            line: 0,
        });
        ent.label = "L".into();
        ent.ui = true;
        ent.props.push(("k".into(), "v".into()));

        let kinds = ent.component_kinds();
        let names: Vec<&str> = kinds.iter().map(|k| k.as_str()).collect();
        // Transform 始终在最前；Camera→Mesh→Script；Label/Ui/Props 在后。
        assert_eq!(
            names,
            vec![
                "Transform", "Camera", "Mesh", "Script", "Label", "Color", "Ui", "Props"
            ]
        );
    }

    #[test]
    fn world_transform_accumulates_parent_position_and_yaw() {
        let mut w = EntityWorld::new("t");
        let root = w.insert("r", "R", EntityKind::Group);
        let child = w.insert("c", "C", EntityKind::Mesh);
        {
            let r = w.get_mut(root).unwrap();
            r.transform.pos = [10.0, 0.0, 0.0];
            r.transform.yaw = std::f32::consts::FRAC_PI_2;
        }
        w.get_mut(child).unwrap().transform.pos = [1.0, 2.0, 0.0];
        w.set_parent(child, Some(root));

        let (pos, yaw, scale) = w.world_transform(child).unwrap();
        // yaw=90° 下，子局部 (1,2,0) → 世界偏移 (0,2,-1)。
        assert!((pos[0] - 10.0).abs() < 1e-5, "{pos:?}");
        assert!((pos[1] - 2.0).abs() < 1e-5, "{pos:?}");
        assert!((pos[2] + 1.0).abs() < 1e-5, "{pos:?}");
        assert!((yaw - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        assert_eq!(scale, [1.0, 1.0, 1.0]);
    }

    #[test]
    fn collect_lights_ui_cameras_read_parented_world_state() {
        let mut w = EntityWorld::new("t");
        let root = w.insert("r", "R", EntityKind::Group);
        let lamp = w.insert("lamp", "Lamp", EntityKind::Group);
        w.get_mut(root).unwrap().transform.pos = [5.0, 0.0, 0.0];
        w.get_mut(root).unwrap().transform.yaw = std::f32::consts::FRAC_PI_2;
        w.set_parent(lamp, Some(root));
        {
            let e = w.get_mut(lamp).unwrap();
            e.transform.pos = [1.0, 3.0, 0.0];
            e.lights.push(LightComp::default());
            e.lights.push(LightComp {
                kind: LightKind::Point,
                range: 8.0,
                ..Default::default()
            });
            e.uis.push(UiComp::default());
            e.cameras.push(CameraComp::default());
        }
        let dead = w.insert("dead", "Dead", EntityKind::Group);
        w.get_mut(dead).unwrap().lights.push(LightComp::default());
        w.get_mut(dead).unwrap().active = false;

        let lights = w.collect_lights();
        assert_eq!(lights.len(), 2, "墓碑光源不进收集");
        assert_eq!(lights[0].entity, lamp);
        assert!((lights[0].world_pos[0] - 5.0).abs() < 1e-5);
        // 父 yaw=90° → 子局部 (1,3,0) 世界 (5,3,-1)。
        assert!((lights[0].world_pos[2] + 1.0).abs() < 1e-5);
        // 默认太阳：pitch 45°，yaw 90° → 传播方向 (sin90·cos45, -sin45, cos90·cos45)。
        let c = 45.0_f32.to_radians().cos();
        assert!((lights[0].direction[0] - c).abs() < 1e-5);
        assert!((lights[0].direction[1] + c).abs() < 1e-5);
        assert!(lights[0].direction[2].abs() < 1e-5);

        assert_eq!(w.collect_ui().len(), 1);
        assert_eq!(w.collect_ui()[0].world_pos[1], 3.0);
        let cams = w.collect_cameras();
        assert_eq!(cams.len(), 1);
        assert!((cams[0].world_yaw - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
    }

    #[test]
    fn collect_rigidbodies_skips_inactive_broken_parent_and_copies_first_collider() {
        let mut w = EntityWorld::new("t");
        let root = w.insert("r", "R", EntityKind::Group);
        w.get_mut(root).unwrap().transform.pos = [5.0, 0.0, 0.0];
        w.get_mut(root).unwrap().transform.yaw = std::f32::consts::FRAC_PI_2;

        let live = w.insert("live", "Live", EntityKind::Mesh);
        w.set_parent(live, Some(root));
        w.get_mut(live).unwrap().transform.pos = [1.0, 0.0, 0.0];
        {
            let e = w.get_mut(live).unwrap();
            e.rigidbodies.push(RigidbodyComp::default());
            e.colliders.push(ColliderComp {
                layer: 7,
                ..ColliderComp::default()
            });
        }

        // 墓碑实体跳过。
        let dead = w.insert("dead", "Dead", EntityKind::Mesh);
        w.get_mut(dead).unwrap().rigidbodies.push(RigidbodyComp::default());
        w.get_mut(dead).unwrap().active = false;

        // 父链断裂（父 id 不存在）跳过。
        let orphan = w.insert("orphan", "Orphan", EntityKind::Mesh);
        w.get_mut(orphan).unwrap().parent = Some(EntityId::from_u64(999));
        w.get_mut(orphan).unwrap().rigidbodies.push(RigidbodyComp::default());

        let bodies = w.collect_rigidbodies();
        assert_eq!(bodies.len(), 1, "inactive/断父链刚体都应跳过");
        let b = &bodies[0];
        assert_eq!(b.entity, live);
        assert_eq!(b.index, 0);
        assert_eq!(b.body.mass, 1.0);
        assert!(b.body.gravity);
        // 父 yaw=90°、子局部 (1,0,0) → 世界偏移 (0,0,-1)，中心 (5,0,-1)。
        assert!((b.world_pos[0] - 5.0).abs() < 1e-5);
        assert!((b.world_pos[2] + 1.0).abs() < 1e-5);
        assert!((b.world_yaw - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        // 第一个 collider 被克隆。
        assert_eq!(b.collider.as_ref().map(|c| c.layer), Some(7));
    }

    #[test]
    fn entity_world_aabb_cube_and_parent_translation() {
        let mut w = EntityWorld::new("t");
        let root = w.insert("r", "R", EntityKind::Group);
        w.get_mut(root).unwrap().transform.pos = [10.0, 0.0, 0.0];

        let cube = w.insert("cube", "Cube", EntityKind::Mesh);
        w.set_parent(cube, Some(root));
        {
            let e = w.get_mut(cube).unwrap();
            e.mesh = Some(MeshRef::default());
            e.size = [1.0, 1.0, 1.0];
        }

        // 父平移 10、子局部原点：世界中心 (10,0,0)，半边长 0.5。
        let (min, max) = w.entity_world_aabb(cube).expect("应有 mesh 几何");
        assert!((min[0] - 9.5).abs() < 1e-5, "{min:?}");
        assert!((min[1] + 0.5).abs() < 1e-5);
        assert!((min[2] + 0.5).abs() < 1e-5);
        assert!((max[0] - 10.5).abs() < 1e-5);
        assert!((max[1] - 0.5).abs() < 1e-5);
        assert!((max[2] - 0.5).abs() < 1e-5);

        // 无 mesh 时退回第一个 collider：球体 radius=0.5 → 半边长 0.5。
        let sphere = w.insert("sph", "Sph", EntityKind::Mesh);
        w.get_mut(sphere).unwrap().colliders.push(ColliderComp {
            shape: ColliderShape::Sphere,
            radius: 0.5,
            ..ColliderComp::default()
        });
        let (smin, smax) = w.entity_world_aabb(sphere).expect("应有 collider 几何");
        assert!((smin[0] + 0.5).abs() < 1e-5);
        assert!((smax[0] - 0.5).abs() < 1e-5);

        // 既无 mesh 也无 collider → None。
        let empty = w.insert("empty", "Empty", EntityKind::Group);
        assert!(w.entity_world_aabb(empty).is_none());
    }

    #[test]
    fn visible_and_locked_defaults_are_true_false() {
        let mut w = EntityWorld::new("t");
        let id = w.insert("a", "A", EntityKind::Group);
        let e = w.get(id).unwrap();
        assert!(e.visible);
        assert!(!e.locked);
    }

    #[test]
    fn delete_tombstone_clears_rigidbodies() {
        // 数据层契约：墓碑级联清空列表必须包含 rigidbodies。
        // 注意：entity_ui.rs 的 EntityCommand::DeleteEntity 内联级联块需同步补
        // `e.rigidbodies.clear()`（该文件由并行方维护，本任务未改）。
        let mut w = EntityWorld::new("t");
        let id = w.insert("cube", "Cube", EntityKind::Mesh);
        w.get_mut(id)
            .unwrap()
            .rigidbodies
            .push(RigidbodyComp::default());

        let e = w.get_mut(id).unwrap();
        e.active = false;
        e.clear_components_for_tombstone();
        assert!(e.rigidbodies.is_empty());
    }

    #[test]
    fn snapshot_and_restore_roundtrip_is_field_identical() {
        let mut w = EntityWorld::new("scene");
        let a = w.insert("a", "A", EntityKind::Mesh);

        // 每种非 Transform 组件都加一个默认实例（含 Rigidbody/Physics）。
        for &kind in crate::component::KIND_ORDER {
            if kind == crate::component::ComponentKind::Transform {
                continue;
            }
            let e = w.get_mut(a).unwrap();
            if crate::component::count(e, kind) == 0 {
                crate::component::add_default(e, kind).unwrap();
            }
        }
        w.get_mut(a).unwrap().transform.pos = [1.5, 2.5, 3.5];

        let snap = w.snapshot_world();

        // 快照后再改动/新增，restore 应全部回滚。
        w.insert("b", "B", EntityKind::Group);
        w.get_mut(a).unwrap().transform.pos = [9.0, 9.0, 9.0];
        w.get_mut(a).unwrap().rigidbodies[0].mass = 42.0;

        let n = w.restore_world(&snap);
        assert_eq!(n, 1);
        assert_eq!(w.entities.len(), 1);
        assert_eq!(w.entities[0], snap.entities[0]);
        assert_eq!(w.scene_name, snap.scene_name);
        assert_eq!(w.start, snap.start);
        assert_eq!(w.fixed_camera, snap.fixed_camera);
        assert_eq!(w.dialogues, snap.dialogues);
        assert_eq!(w.next_id, snap.next_id);
        // by_scene_id 已重建。
        assert_eq!(w.by_scene_id.get("a"), Some(&a));
        assert!(w.by_scene_id.get("b").is_none());
    }

    #[test]
    fn restore_rolls_back_entity_added_after_snapshot() {
        let mut w = EntityWorld::new("t");
        let a = w.insert("a", "A", EntityKind::Group);
        let snap = w.snapshot_world();

        let b = w.insert("b", "B", EntityKind::Group);
        assert_eq!(w.entities.len(), 2);

        let n = w.restore_world(&snap);
        assert_eq!(n, 1);
        assert_eq!(w.entities.len(), 1);
        assert_eq!(w.by_scene_id("a"), Some(a));
        assert_eq!(w.by_scene_id("b"), None);
        assert!(w.get(b).is_none());
    }

    #[test]
    fn restore_keeps_next_id_monotonic() {
        let mut w = EntityWorld::new("t");
        let a = w.insert("a", "A", EntityKind::Group);
        assert_eq!(w.next_id, 1);
        let snap = w.snapshot_world();

        let _b = w.insert("b", "B", EntityKind::Group);
        assert_eq!(w.next_id, 2);

        w.restore_world(&snap);
        assert_eq!(w.next_id, 1);

        // 恢复后再 insert：id 从恢复的 next_id 继续，不与仍存在的 id0 冲突。
        let c = w.insert("c", "C", EntityKind::Group);
        assert_eq!(c, EntityId::from_u64(1));
        assert_eq!(w.entities.len(), 2);
        assert_eq!(w.get(a).unwrap().scene_id, "a");
        assert_eq!(w.get(c).unwrap().scene_id, "c");
    }
}
