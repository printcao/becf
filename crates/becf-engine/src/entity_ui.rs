//! D2 线：实体-组件交互命令层 + 层级/组件面板行数据 + 命中测试。
//!
//! # 边界（见 `docs/port/核对/D2-已读清单.md`）
//!
//! - 本模块**不直接绘制**：行结构与命中矩形产出后，由 B 线在 `editor.rs`/`ui.rs`
//!   用 `Ui::tree_row` / `Ui::prop_row` / `Ui::button_named` 画出来。
//! - 命令作用于 D1 的 [`crate::entity::EntityWorld`]（`crates/becf-engine/src/entity.rs`）。
//!   D1 已落地：`Entity{id,scene_id,name,kind,parent,children,level,transform,
//!   cameras:Vec<CameraComp>,mesh:Option<MeshRef>,scripts:Vec<ScriptComp>,...}`、
//!   `set_parent`/`rebuild_hierarchy`/`hier_rows`/`camera_plan`。
//!   D1 **尚未提供**：删除/改名/增删组件/绑脚本/主相机唯一性等编辑变更方法，
//!   本模块在 D2 内通过其 `pub` 字段实现（不改 entity.rs）；需要 D1 补的
//!   正式 API（硬删除、active 过滤、全局组件顺序）见验收文档 §7 patch 清单。
//! - 命令层是**纯逻辑**：[`EntityCommand::apply`] 先做完全部校验再改状态，
//!   任何错误都不产生半改（原子性）；设置类命令重复执行幂等。
//! - Unity 语义（Main Camera 唯一、同实体多组件、脚本挂实体、depth/layerMask）
//!   是第 19 轮分工 §3（`docs/port/第19轮-五路+D线分工与文件所有权.md:39-51`）
//!   要求的**引擎新增能力**，不是 engine 原作行为（原作仅单相机，见已读清单 §3）。
//!
//! 字体测量：文本截断统一走 `crate::ui::ellipsize_text_by_width`（ui.rs:169-193），
//! 实际字宽由调用方注入（实机 `|s| ui.text_w(s, px)`，测试用确定性宽度）。

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use becf_core::math::{Rect, Vec2};

use crate::entity::{EntityId, EntityKind, EntityWorld, ScriptComp};
use crate::ui::ellipsize_text_by_width;

/// Duplicate（Ctrl+D）根节点位置偏移（米，沿 +X）。Unity 副本默认原地重叠，本项目按
/// 任务口径偏移 0.5m 以便直观看到副本。
const DUPLICATE_OFFSET_METERS: f32 = 0.5;

/// 复制体显示名：`<原名> copy`，字符数截断到命令命名上限 128。
fn clone_copy_name(src: &str) -> String {
    let name = format!("{} copy", src.trim_end());
    name.chars().take(128).collect()
}

/// 进程级默认场景存盘/读盘函数（由宿主 engine 在游戏工厂启动时注入）。
///
/// 引擎不依赖 engine（依赖方向 engine→engine），故用函数指针 + `OnceLock`
/// 反转依赖；[`EditorModel::new`] 会自动取用。测试可通过
/// [`EditorModel::set_scene_io`] 做实例级覆盖。
static DEFAULT_SCENE_SAVER: OnceLock<
    fn(&EntityWorld, &std::path::Path) -> Result<(), String>,
> = OnceLock::new();
static DEFAULT_SCENE_LOADER: OnceLock<
    fn(&std::path::Path) -> Result<EntityWorld, String>,
> = OnceLock::new();
/// 宿主注入的默认场景绝对路径（消除相对路径对进程 CWD 的依赖）。
static DEFAULT_SCENE_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();

/// 宿主注入真实场景文件 IO（engine 启动时调用一次；重复调用忽略）。
pub fn install_default_scene_io(
    saver: fn(&EntityWorld, &std::path::Path) -> Result<(), String>,
    loader: fn(&std::path::Path) -> Result<EntityWorld, String>,
) {
    let _ = DEFAULT_SCENE_SAVER.set(saver);
    let _ = DEFAULT_SCENE_LOADER.set(loader);
}

/// 宿主注入默认 `.scene` 绝对路径（engine 用 `CARGO_MANIFEST_DIR` 拼出）。
pub fn install_default_scene_path(path: std::path::PathBuf) {
    let _ = DEFAULT_SCENE_PATH.set(path);
}

/// 默认场景路径：宿主注入的绝对路径优先，否则回退相对常量（相对 CWD）。
pub fn default_scene_path() -> std::path::PathBuf {
    DEFAULT_SCENE_PATH
        .get()
        .cloned()
        .unwrap_or_else(|| std::path::PathBuf::from(EditorModel::DEFAULT_SCENE_REL))
}

// ─────────────────────────────────────────────────────────────────────────────
// 布局常量：与 editor.rs / ui.rs 现有像素口径一致（已读清单 §2.2/§2.3）
// ─────────────────────────────────────────────────────────────────────────────

/// 层级树行高（editor.rs:1088 `let row_h = 22.0`）。
pub const HIER_ROW_H: f32 = 22.0;
/// 层级缩进像素（ui.rs:812 `depth * 14.0`）。
pub const HIER_INDENT_PX: f32 = 14.0;
/// 行矩形相对面板内容区的左右边距（editor.rs:1103 `body.x + 2.0, body.w - 4.0`）。
pub const HIER_X_PAD: f32 = 2.0;
/// 文本相对行左缘的 x：圆点在 `r.x+26+indent`（ui.rs:829），文本再 +9（ui.rs:831）。
pub const HIER_TEXT_LEFT: f32 = 35.0;
/// 层级首行相对内容区顶部的偏移（editor.rs:1089 `body.y + 4.0`）。
pub const HIER_TOP_PAD: f32 = 4.0;

/// 检查器组件行高（editor.rs:1187-1189 属性行 22px）。
pub const COMP_ROW_H: f32 = 22.0;

/// D22：组件字段子行高度（Rigidbody 的 mass/drag/... 每行）。
pub const FIELD_SUBROW_H: f32 = 20.0;
/// 检查器“+ 添加组件”按钮高（editor.rs:1194）。
pub const ADD_BTN_H: f32 = 24.0;
/// 添加组件下拉项高。
pub const ADD_MENU_ITEM_H: f32 = 24.0;
/// 组件行右侧操作按钮宽/高。
pub const ACTION_BTN_W: f32 = 40.0;
pub const ACTION_BTN_H: f32 = 18.0;
/// 相机“设为主相机”按钮宽。
pub const MAIN_BTN_W: f32 = 52.0;
/// 属性标签列宽（ui.rs:846 `r.x + 74.0`）。
pub const LABEL_COL_W: f32 = 74.0;

// ─────────────────────────────────────────────────────────────────────────────
// 组件类型：一律来自注册表（component.rs）；本文件不再自持枚举。
// ─────────────────────────────────────────────────────────────────────────────

pub use crate::component::ComponentKind;

use crate::component::{self, FieldDef, FieldType, FieldValue};

/// 组件在实体上的精确定位：`CompRef::of(kind, index)` 是唯一映射入口。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompRef {
    Transform,
    Mesh,
    Camera(usize),
    Light(usize),
    Script(usize),
    Ui(usize),
    Collider(usize),
    Audio(usize),
    Terrain(usize),
    Particle(usize),
    Physics(usize),
    /// D21 刚体（质量/阻尼/角阻尼/受重力/运动学/冻结旋转）；与 `Physics`
    /// 各自独立存储，`Physics` 是宿主侧的物理体参数，别混用。
    Rigidbody(usize),
    /// P0-E 体积云（范围/密度/颜色/风）；渲染走 GPU 片层积分（L0）。
    VolumeCloud(usize),
    /// Unity `AudioListener`（场景唯一，index 恒 0）。
    AudioListener(usize),
    /// Unity `Animator`（场景唯一，index 恒 0）。
    Animator(usize),
    /// 旧版 Unity `Animation`（场景唯一，index 恒 0）。
    Animation(usize),
    /// 2D 精灵（场景唯一，index 恒 0）。
    Sprite(usize),
    /// 2D 逐帧动画（场景唯一，index 恒 0）。
    SpriteAnimation(usize),
    /// 2D 碰撞体（每实体可多个）。
    Collider2D(usize),
    /// 2D 刚体（场景唯一，index 恒 0）。
    Rigidbody2D(usize),
    /// 2D 瓦片地图（场景唯一，index 恒 0）。
    Tilemap(usize),
    /// 2D 动画状态机（场景唯一，index 恒 0）。
    Animator2D(usize),
    /// 2D 精灵矩形遮罩（场景唯一，index 恒 0）。
    SpriteMask(usize),
    /// P0-FX 天空（每实体可多个）。
    Sky(usize),
    /// P0-FX 水面（每实体可多个）。
    Water(usize),
    /// P0-FX 程序化网格（岩石/棕榈，每实体可多个）。
    ProceduralMesh(usize),
}

impl CompRef {
    /// `(kind, index)` → CompRef（唯一组件固定 index=0）。
    pub const fn of(kind: ComponentKind, index: usize) -> Self {
        match kind {
            ComponentKind::Transform => CompRef::Transform,
            ComponentKind::Mesh => CompRef::Mesh,
            ComponentKind::Camera => CompRef::Camera(index),
            ComponentKind::Light => CompRef::Light(index),
            ComponentKind::Script => CompRef::Script(index),
            ComponentKind::Ui => CompRef::Ui(index),
            ComponentKind::Collider => CompRef::Collider(index),
            ComponentKind::Audio => CompRef::Audio(index),
            ComponentKind::Terrain => CompRef::Terrain(index),
            ComponentKind::Particle => CompRef::Particle(index),
            ComponentKind::Physics => CompRef::Physics(index),
            ComponentKind::Rigidbody => CompRef::Rigidbody(index),
            ComponentKind::VolumeCloud => CompRef::VolumeCloud(index),
            ComponentKind::AudioListener => CompRef::AudioListener(index),
            ComponentKind::Animator => CompRef::Animator(index),
            ComponentKind::Animation => CompRef::Animation(index),
            ComponentKind::Sprite => CompRef::Sprite(index),
            ComponentKind::SpriteAnimation => CompRef::SpriteAnimation(index),
            ComponentKind::Collider2D => CompRef::Collider2D(index),
            ComponentKind::Rigidbody2D => CompRef::Rigidbody2D(index),
            ComponentKind::Tilemap => CompRef::Tilemap(index),
            ComponentKind::Animator2D => CompRef::Animator2D(index),
            ComponentKind::SpriteMask => CompRef::SpriteMask(index),
            ComponentKind::Sky => CompRef::Sky(index),
            ComponentKind::Water => CompRef::Water(index),
            ComponentKind::ProceduralMesh => CompRef::ProceduralMesh(index),
        }
    }

    pub const fn kind(self) -> ComponentKind {
        match self {
            CompRef::Transform => ComponentKind::Transform,
            CompRef::Mesh => ComponentKind::Mesh,
            CompRef::Camera(_) => ComponentKind::Camera,
            CompRef::Light(_) => ComponentKind::Light,
            CompRef::Script(_) => ComponentKind::Script,
            CompRef::Ui(_) => ComponentKind::Ui,
            CompRef::Collider(_) => ComponentKind::Collider,
            CompRef::Audio(_) => ComponentKind::Audio,
            CompRef::Terrain(_) => ComponentKind::Terrain,
            CompRef::Particle(_) => ComponentKind::Particle,
            CompRef::Physics(_) => ComponentKind::Physics,
            CompRef::Rigidbody(_) => ComponentKind::Rigidbody,
            CompRef::VolumeCloud(_) => ComponentKind::VolumeCloud,
            CompRef::AudioListener(_) => ComponentKind::AudioListener,
            CompRef::Animator(_) => ComponentKind::Animator,
            CompRef::Animation(_) => ComponentKind::Animation,
            CompRef::Sprite(_) => ComponentKind::Sprite,
            CompRef::SpriteAnimation(_) => ComponentKind::SpriteAnimation,
            CompRef::Collider2D(_) => ComponentKind::Collider2D,
            CompRef::Rigidbody2D(_) => ComponentKind::Rigidbody2D,
            CompRef::Tilemap(_) => ComponentKind::Tilemap,
            CompRef::Animator2D(_) => ComponentKind::Animator2D,
            CompRef::SpriteMask(_) => ComponentKind::SpriteMask,
            CompRef::Sky(_) => ComponentKind::Sky,
            CompRef::Water(_) => ComponentKind::Water,
            CompRef::ProceduralMesh(_) => ComponentKind::ProceduralMesh,
        }
    }

    pub const fn index(self) -> usize {
        match self {
            CompRef::Camera(i)
            | CompRef::Light(i)
            | CompRef::Script(i)
            | CompRef::Ui(i)
            | CompRef::Collider(i)
            | CompRef::Audio(i)
            | CompRef::Terrain(i)
            | CompRef::Particle(i)
            | CompRef::Physics(i)
            | CompRef::Rigidbody(i) => i,
            CompRef::Transform | CompRef::Mesh => 0,
            CompRef::VolumeCloud(i) => i,
            CompRef::AudioListener(i) => i,
            CompRef::Animator(i) | CompRef::Animation(i) => i,
            CompRef::Sprite(i) | CompRef::SpriteAnimation(i) => i,
            CompRef::Collider2D(i) | CompRef::Rigidbody2D(i) => i,
            CompRef::Tilemap(i) | CompRef::Animator2D(i) => i,
            CompRef::SpriteMask(i) => i,
            CompRef::Sky(i) | CompRef::Water(i) | CompRef::ProceduralMesh(i) => i,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 编辑器模型：D1 世界 + 编辑器侧临时状态（新 id / 宿主校验钩子 / 撤销）
// ─────────────────────────────────────────────────────────────────────────────

/// 编辑器命令作用的模型。
///
/// - [`EditorModel::world`] 是 D1 权威实体世界（序列化/相机计划都走它）；
/// - `last_created` 回传最近创建的实体句柄（命令签名只返回 `()`）；
/// - `script_validator` 对应 `Game::validate_script_binding`（game.rs:123-125），
///   宿主校验失败时 `BindScript` 不做任何修改。
#[derive(Clone, Debug, Default)]
pub struct EditorModel {
    pub world: EntityWorld,
    pub last_created: Option<EntityId>,
    pub script_validator: Option<fn(&str) -> Result<(), String>>,
    /// 编辑器新建实体的 scene_id 序号（D1 `next_id` 私有，scene_id 需自带唯一）。
    editor_seq: u64,
    /// 当前已保存/打开的场景文件路径（Ctrl+S 直接写回；None 时用默认路径）。
    pub scene_path: Option<std::path::PathBuf>,
    /// D20 生产级存盘钩子：由宿主（becf-engine）注入真实文件 IO 与 Scene 转换。
    ///
    /// 引擎不依赖 engine（依赖方向 engine→engine），故用函数指针注入，保持
    /// `EditorModel: Clone`。签名见 `becf_engine::scene::save_entity_world_to_path`。
    pub scene_saver: Option<
        fn(&EntityWorld, &std::path::Path) -> Result<(), String>,
    >,
    /// D20 生产级读盘钩子：见 `becf_engine::scene::load_entity_world_from_path`。
    pub scene_loader: Option<
        fn(&std::path::Path) -> Result<EntityWorld, String>,
    >,
    /// 最近一次批量复制（`DuplicateEntities`）产出的根实体句柄；单实体命令时为空。
    /// 功能组：多选 / Ctrl+D 复制。
    pub last_created_set: Vec<EntityId>,
}

impl EditorModel {
    pub fn new(scene_name: impl Into<String>) -> Self {
        Self {
            world: EntityWorld::new(scene_name),
            last_created: None,
            last_created_set: Vec::new(),
            script_validator: None,
            editor_seq: 0,
            scene_path: None,
            scene_saver: DEFAULT_SCENE_SAVER.get().copied(),
            scene_loader: DEFAULT_SCENE_LOADER.get().copied(),
        }
    }

    /// 注入宿主提供的真实存盘/读盘函数（engine 启动时调用一次）。
    pub fn set_scene_io(
        &mut self,
        saver: fn(&EntityWorld, &std::path::Path) -> Result<(), String>,
        loader: fn(&std::path::Path) -> Result<EntityWorld, String>,
    ) {
        self.scene_saver = Some(saver);
        self.scene_loader = Some(loader);
    }

    /// 编辑器默认保存路径（相对进程 CWD；从仓库根启动时成立）。
    pub const DEFAULT_SCENE_REL: &'static str =
        "crates/becf-engine/assets/scenes/editor.scene";

    /// 保存到指定路径（真实写盘）。成功后记录为当前路径。
    ///
    /// `.bscene` 是引擎自带场景格式（不依赖宿主注入的场景 IO），Unity 里
    /// 对应 `.unity`：引擎本体能独立读写，任何宿主/无头工具都能打开。
    pub fn save_scene_to(
        &mut self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<std::path::PathBuf, String> {
        let p = path.as_ref().to_path_buf();
        if crate::scene_io::is_engine_scene(&p) {
            crate::scene_io::save_world_to_path(&self.world, &p)?;
            self.scene_path = Some(p.clone());
            return Ok(p);
        }
        // 实例级注入优先；否则调用时回退进程全局（消除“EditorModel 先于
        // engine new_game 构造、函数指针拷贝为 None”的启动顺序依赖）。
        let saver = self
            .scene_saver
            .or_else(|| DEFAULT_SCENE_SAVER.get().copied())
            .ok_or_else(|| {
                "场景保存器未注入（宿主未调用 install_entity_scene_io/set_scene_io）"
                    .to_string()
            })?;
        saver(&self.world, &p)?;
        self.scene_path = Some(p.clone());
        Ok(p)
    }

    /// 保存到当前路径；从未指定时用宿主注入的绝对默认路径，否则相对常量。
    pub fn save_scene(&mut self) -> Result<std::path::PathBuf, String> {
        let p = self
            .scene_path
            .clone()
            .unwrap_or_else(default_scene_path);
        self.save_scene_to(p)
    }

    /// 本次保存/打开使用的默认路径（宿主绝对路径优先）。
    pub fn default_path() -> std::path::PathBuf {
        default_scene_path()
    }

    /// 从指定路径打开（真实读盘并重建世界）。成功后清空选中/撤销上下文并
    /// 把新建序号对齐到已加载的 `__editor_<n>`，避免 id 冲突。
    pub fn load_scene_from(
        &mut self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<std::path::PathBuf, String> {
        // 项目内容由项目目录提供，场景引用先经项目根解析。
        let p = crate::games_root::resolve(path.as_ref())
            .unwrap_or_else(|| path.as_ref().to_path_buf());
        let world = if crate::scene_io::is_engine_scene(&p) {
            crate::scene_io::load_world_from_path(&p)?
        } else {
            let loader = self
                .scene_loader
                .or_else(|| DEFAULT_SCENE_LOADER.get().copied())
                .ok_or_else(|| {
                    "场景读取器未注入（宿主未调用 install_entity_scene_io/set_scene_io）"
                        .to_string()
                })?;
            loader(&p)?
        };
        self.world = world;
        self.last_created = None;
        self.last_created_set = Vec::new();
        self.editor_seq = self.max_editor_seq();
        self.scene_path = Some(p.clone());
        Ok(p)
    }

    /// 把 `root` 子树另存为 `.prefab` 模板（真实写盘；格式由引擎自带，
    /// 不走宿主注入的 scene IO，因此 engine/sample 都能用）。
    pub fn save_prefab_to(
        &self,
        path: impl AsRef<std::path::Path>,
        root: EntityId,
    ) -> Result<std::path::PathBuf, String> {
        let prefab = crate::prefab::Prefab::from_world(&self.world, root)?;
        let p = path.as_ref().to_path_buf();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败: {e}"))?;
        }
        std::fs::write(&p, prefab.to_text()).map_err(|e| format!("写模板失败: {e}"))?;
        Ok(p)
    }

    /// 读一份 `.prefab` 模板。
    pub fn prefab_from_file(
        path: impl AsRef<std::path::Path>,
    ) -> Result<crate::prefab::Prefab, String> {
        let text = std::fs::read_to_string(path.as_ref())
            .map_err(|e| format!("读模板失败: {e}"))?;
        crate::prefab::Prefab::from_text(&text)
    }

    /// 在当前场景里实例化模板（等价于发出 `InstantiatePrefab` 命令；
    /// 需要撤销请走 `apply`）。
    pub fn instantiate_prefab(
        &mut self,
        prefab: &crate::prefab::Prefab,
        parent: Option<EntityId>,
    ) -> Result<EntityId, String> {
        let root = prefab.instantiate(&mut self.world, parent)?;
        self.last_created = Some(root);
        Ok(root)
    }

    /// 扫描 `__editor_<n>` 场景 id 的最大序号。
    fn max_editor_seq(&self) -> u64 {
        let mut max = 0u64;
        for e in &self.world.entities {
            if let Some(n) = e
                .scene_id
                .strip_prefix("__editor_")
                .and_then(|s| s.parse::<u64>().ok())
            {
                max = max.max(n);
            }
        }
        max
    }

    pub fn entity(&self, id: EntityId) -> Option<&crate::entity::Entity> {
        self.world.get(id)
    }

    pub fn entity_mut(&mut self, id: EntityId) -> Option<&mut crate::entity::Entity> {
        self.world.get_mut(id)
    }

    /// 生成编辑器新建实体的稳定 scene_id（`__editor_<n>`）。
    fn next_scene_id(&mut self) -> String {
        self.editor_seq += 1;
        format!("__editor_{}", self.editor_seq)
    }

    /// Duplicate 用：基于原 scene_id 生成不冲突的新 scene_id（后缀 `_copy`，冲突时 `_copy2`…）。
    fn unique_scene_id(&self, base: &str) -> String {
        let mut n = 0u64;
        loop {
            let candidate = if n == 0 {
                format!("{base}_copy")
            } else {
                format!("{base}_copy{n}")
            };
            if self.world.by_scene_id(&candidate).is_none() {
                return candidate;
            }
            n += 1;
        }
    }

    /// 便捷入口：`model.apply(&cmd)`，等价于 `cmd.apply(model)`。
    pub fn apply(&mut self, cmd: &EntityCommand) -> Result<(), String> {
        cmd.apply(self)
    }

    /// 实体是否存在且未被删除（软删除墓碑 `active=false`，见 GAP-D2-9）。
    pub fn alive(&self, id: EntityId) -> bool {
        self.world.get(id).is_some_and(|e| e.active)
    }

    /// 收集从 root 起的整棵子树（含 root），按 parent 链/children 均可。
    fn subtree_ids(&self, root: EntityId) -> Vec<EntityId> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if let Some(e) = self.world.get(id) {
                out.push(id);
                for c in e.children.iter().rev() {
                    stack.push(*c);
                }
            }
        }
        out
    }

    /// 从 new_parent 沿父链上溯是否会遇到 id（防环）。
    pub fn would_cycle(&self, id: EntityId, new_parent: Option<EntityId>) -> bool {
        let mut cur = new_parent;
        let mut guard = 0;
        while let Some(p) = cur {
            if p == id {
                return true;
            }
            guard += 1;
            if guard > 64 {
                return true;
            }
            cur = self.world.get(p).and_then(|e| e.parent);
        }
        false
    }

    /// 当前世界的主相机所在实体（Unity 唯一性由命令层保证）。
    pub fn main_camera_entity(&self) -> Option<EntityId> {
        self.world
            .entities
            .iter()
            .filter(|e| e.active)
            .find(|e| e.cameras.iter().any(|c| c.main))
            .map(|e| e.id)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 命令层
// ─────────────────────────────────────────────────────────────────────────────

/// 编辑器输入抽象成的实体操作序列。
///
/// 每个命令都实现 [`EntityCommand::apply`]：先校验、后修改；任一校验失败则
/// 世界保持原样（原子，不半改）。设置类命令重复执行幂等；增删类第二次执行
/// 返回错误且状态不变。配合 [`CommandHistory`] 可撤销。
#[derive(Clone, Debug, PartialEq)]
pub enum EntityCommand {
    /// 创建实体；`parent=None` 表示根级。D1 实体自带 Transform。
    CreateEntity {
        name: String,
        parent: Option<EntityId>,
    },
    /// 添加组件（Camera/Script 可多实例；Transform/Mesh 唯一）。
    AddComponent {
        entity: EntityId,
        kind: ComponentKind,
    },
    /// 移除该类型的**第一个**组件（精确到实例用 [`EntityCommand::RemoveComponentAt`]）。
    RemoveComponent {
        entity: EntityId,
        kind: ComponentKind,
    },
    /// 精确移除某个组件实例（相机/脚本下标；Mesh/Transform 忽略 index）。
    RemoveComponentAt {
        entity: EntityId,
        comp: CompRef,
    },
    /// 通用属性写入（`set_prop`）：字段名/类型/范围按注册表 schema 校验，
    /// 失败不改实体；配合 [`CommandHistory`] 可撤销。新增组件类型无需改这里。
    SetComponentProp {
        entity: EntityId,
        kind: ComponentKind,
        index: usize,
        field: String,
        value: FieldValue,
    },
    /// 实例化一份 Prefab 模板（模板随命令携带，命令自洽、可 undo）。
    InstantiatePrefab {
        prefab: crate::prefab::Prefab,
        parent: Option<EntityId>,
    },
    /// 把实体上的第一个 Camera 设为主相机；旧主自动降级（Unity 唯一）。
    SetMainCamera {
        entity: EntityId,
    },
    /// 把实体第 `index` 个相机设为主相机（多相机精确入口）。
    SetMainCameraAt {
        entity: EntityId,
        index: usize,
    },
    /// 设置实体第一个 Camera 的 depth。
    SetCameraDepth {
        entity: EntityId,
        depth: i32,
    },
    /// 设置实体第一个 Camera 的 layer mask。
    SetCameraLayerMask {
        entity: EntityId,
        mask: u32,
    },
    /// 绑定脚本到实体（挂实体，不是全局；对应节点级 `on <event> "<path>"`）。
    BindScript {
        entity: EntityId,
        path: String,
        event: String,
    },
    /// 解绑第 `index` 个脚本（0 基，即 `Entity.scripts[index]`）。
    UnbindScript {
        entity: EntityId,
        index: usize,
    },
    /// 改父级；禁止挂到自己/后代下（防环）。
    Reparent {
        entity: EntityId,
        new_parent: Option<EntityId>,
    },
    /// 重命名（去空白后非空、≤128 字符）。
    RenameEntity {
        entity: EntityId,
        name: String,
    },
    /// 删除实体及其整棵子树（软删除墓碑 + 清空相机/脚本，见 GAP-D2-9）。
    DeleteEntity {
        entity: EntityId,
    },
    /// 复制（Unity Ctrl+D）：把选中根实体的整棵子树克隆到同一父级下；
    /// 新 scene_id / 名称加 `copy` 后缀，根节点世界位置沿 +X 偏移 0.5m，组件与
    /// 脚本全部保留；命令整体作为一步撤销。`entities` 为选中根（命令内部再去重父子）。
    DuplicateEntities {
        entities: Vec<EntityId>,
    },
    /// 整体写一个实体的变换（gizmo 拖动落点：一次拖动只产生**一条**命令，
    /// 撤销栈不会因为每帧拖动而爆栈）。
    SetTransform {
        entity: EntityId,
        pos: [f32; 3],
        yaw: f32,
        scale: [f32; 3],
    },
    /// Outliner 的可见性/锁定开关；`None` 表示该位不变。
    SetEntityFlags {
        entity: EntityId,
        visible: Option<bool>,
        locked: Option<bool>,
        active: Option<bool>,
    },
}

impl EntityCommand {
    pub fn description(&self) -> String {
        match self {
            EntityCommand::CreateEntity { name, .. } => format!("创建实体「{name}」"),
            EntityCommand::AddComponent { kind, .. } => format!("添加 {} 组件", kind.as_str()),
            EntityCommand::RemoveComponent { kind, .. } => {
                format!("移除 {} 组件", kind.as_str())
            }
            EntityCommand::RemoveComponentAt { comp, .. } => {
                format!("移除组件 {comp:?}")
            }
            EntityCommand::SetComponentProp {
                kind, field, value, ..
            } => format!("设置 {} .{} = {}", kind.as_str(), field, value.display()),
            EntityCommand::InstantiatePrefab { prefab, parent } => {
                format!(
                    "实例化 Prefab {}（{} 个节点，父 {}）",
                    prefab.name,
                    prefab.nodes.len(),
                    parent
                        .map(|p| format!("#{}", p.as_u64()))
                        .unwrap_or_else(|| "场景根".into())
                )
            }
            EntityCommand::SetMainCamera { .. } | EntityCommand::SetMainCameraAt { .. } => {
                "设为主相机".into()
            }
            EntityCommand::SetCameraDepth { depth, .. } => format!("相机 depth={depth}"),
            EntityCommand::SetCameraLayerMask { mask, .. } => {
                format!("相机 mask=0x{mask:08X}")
            }
            EntityCommand::BindScript { path, event, .. } => {
                format!("绑定脚本 {event}: {path}")
            }
            EntityCommand::UnbindScript { index, .. } => format!("解绑脚本槽 {index}"),
            EntityCommand::Reparent { .. } => "调整父级".into(),
            EntityCommand::RenameEntity { name, .. } => format!("重命名为「{name}」"),
            EntityCommand::DeleteEntity { .. } => "删除实体".into(),
            EntityCommand::DuplicateEntities { entities } => {
                format!("复制 {} 个实体", entities.len())
            }
            EntityCommand::SetTransform { pos, yaw, scale, .. } => format!(
                "设置变换 pos=({:.3},{:.3},{:.3}) yaw={:.1}° scale=({:.2},{:.2},{:.2})",
                pos[0],
                pos[1],
                pos[2],
                yaw.to_degrees(),
                scale[0],
                scale[1],
                scale[2]
            ),
            EntityCommand::SetEntityFlags {
                visible,
                locked,
                active,
                ..
            } => {
                let mut parts = Vec::new();
                if let Some(v) = visible {
                    parts.push(format!("可见={v}"));
                }
                if let Some(v) = locked {
                    parts.push(format!("锁定={v}"));
                }
                if let Some(v) = active {
                    parts.push(format!("启用={v}"));
                }
                format!("实体开关 {}", parts.join(" "))
            }
        }
    }

    /// 应用命令。成功 `Ok(())`，失败返回可读原因；失败时模型不发生任何修改。
    pub fn apply(&self, model: &mut EditorModel) -> Result<(), String> {
        match self {
            EntityCommand::CreateEntity { name, parent } => {
                let name = name.trim();
                if name.is_empty() {
                    return Err("实体名不能为空".into());
                }
                if name.chars().count() > 128 {
                    return Err("实体名过长（最多 128 个字符）".into());
                }
                if let Some(p) = parent {
                    if !model.alive(*p) {
                        return Err(format!("父实体 #{:?} 不存在", p.as_u64()));
                    }
                }
                let scene_id = model.next_scene_id();
                let id = model
                    .world
                    .insert(&scene_id, name, EntityKind::Group);
                if let Some(p) = parent {
                    // 新实体无子女，set_parent 的成环检查不会命中；其内部会 rebuild。
                    model.world.set_parent(id, Some(*p));
                }
                model.last_created = Some(id);
                model.last_created_set = Vec::new();
                Ok(())
            }

            EntityCommand::AddComponent { entity, kind } => {
                if !model.alive(*entity) {
                    return Err(format!("实体 #{:?} 不存在", entity.as_u64()));
                }
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| "实体不存在".to_string())?;
                component::add_default(e, *kind)?;
                Ok(())
            }

            EntityCommand::RemoveComponent { entity, kind } => {
                if !model.alive(*entity) {
                    return Err(format!("实体 #{:?} 不存在", entity.as_u64()));
                }
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| "实体不存在".to_string())?;
                component::remove_at(e, *kind, 0)?;
                Ok(())
            }

            EntityCommand::RemoveComponentAt { entity, comp } => {
                if !model.alive(*entity) {
                    return Err(format!("实体 #{:?} 不存在", entity.as_u64()));
                }
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| "实体不存在".to_string())?;
                component::remove_at(e, comp.kind(), comp.index())?;
                Ok(())
            }

            EntityCommand::SetComponentProp {
                entity,
                kind,
                index,
                field,
                value,
            } => {
                if !model.alive(*entity) {
                    return Err(format!("实体 #{:?} 不存在", entity.as_u64()));
                }
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| "实体不存在".to_string())?;
                component::set_field(e, *kind, *index, field, value.clone())?;
                Ok(())
            }

            EntityCommand::InstantiatePrefab { prefab, parent } => {
                if let Some(p) = parent {
                    if !model.alive(*p) {
                        return Err(format!("父实体 #{:?} 不存在", p.as_u64()));
                    }
                }
                // 指令整体成功或整体报错：模板在实例化前先自检。
                prefab.validate()?;
                let root = prefab.instantiate(&mut model.world, *parent)?;
                model.last_created = Some(root);
                Ok(())
            }

            EntityCommand::SetMainCamera { entity } => {
                Self::set_main_at(model, *entity, 0)
            }
            EntityCommand::SetMainCameraAt { entity, index } => {
                Self::set_main_at(model, *entity, *index)
            }

            EntityCommand::SetCameraDepth { entity, depth } => {
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| format!("实体 #{:?} 不存在", entity.as_u64()))?;
                let cam = e
                    .cameras
                    .get_mut(0)
                    .ok_or_else(|| format!("实体「{}」没有 Camera 组件", e.name))?;
                cam.depth = *depth;
                Ok(())
            }

            EntityCommand::SetCameraLayerMask { entity, mask } => {
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| format!("实体 #{:?} 不存在", entity.as_u64()))?;
                let cam = e
                    .cameras
                    .get_mut(0)
                    .ok_or_else(|| format!("实体「{}」没有 Camera 组件", e.name))?;
                cam.layer_mask = *mask;
                Ok(())
            }

            EntityCommand::BindScript {
                entity,
                path,
                event,
            } => {
                let path = path.trim();
                if path.is_empty() {
                    return Err("脚本路径不能为空".into());
                }
                let event = if event.trim().is_empty() {
                    "start"
                } else {
                    event.trim()
                };
                // 宿主校验（如 EngineGame::validate_script_binding）；失败不改动。
                if let Some(validate) = model.script_validator {
                    if let Err(e) = validate(path) {
                        return Err(format!("脚本校验失败：{e}"));
                    }
                }
                if !model.alive(*entity) {
                    return Err(format!("实体 #{:?} 不存在", entity.as_u64()));
                }
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| "实体不存在".to_string())?;
                if e.scripts
                    .iter()
                    .any(|s| s.event == event && s.path == path)
                {
                    return Err(format!("事件 {event} 已绑定相同脚本，避免重复执行"));
                }
                // 优先填充“添加脚本组件”产生的空槽，保持组件顺序。
                if let Some(slot) = e.scripts.iter_mut().find(|s| s.path.is_empty()) {
                    slot.event = event.to_string();
                    slot.path = path.to_string();
                } else {
                    e.scripts.push(ScriptComp {
                        event: event.to_string(),
                        path: path.to_string(),
                        line: 0,
                        enabled: true,
                        
                    });
                }
                Ok(())
            }

            EntityCommand::UnbindScript { entity, index } => {
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| format!("实体 #{:?} 不存在", entity.as_u64()))?;
                if *index >= e.scripts.len() {
                    return Err(format!(
                        "脚本槽 {index} 不存在（该实体共 {} 个脚本绑定）",
                        e.scripts.len()
                    ));
                }
                e.scripts.remove(*index);
                Ok(())
            }

            EntityCommand::Reparent {
                entity,
                new_parent,
            } => {
                if !model.alive(*entity) {
                    return Err(format!("实体 #{:?} 不存在", entity.as_u64()));
                }
                if *new_parent == Some(*entity) {
                    return Err("不能把实体挂到自己下面".into());
                }
                if let Some(p) = new_parent {
                    if !model.alive(*p) {
                        return Err(format!("新父实体 #{:?} 不存在", p.as_u64()));
                    }
                    if model.would_cycle(*entity, *new_parent) {
                        return Err("不能把实体挂到自己的后代下面（会形成环）".into());
                    }
                }
                // set_parent 内部会做同样的成环保护并 rebuild_hierarchy。
                // K（2026-12-14 3D 收口）：改父必须**保持世界变换不变**（Unity 语义），
                // 否则层级拖拽会让实体在屏幕上跳走。这里先记世界位姿，改父后按
                // 「父世界位姿的逆」反解局部 pos/yaw 写回（scale 保持局部不变）。
                let before = model.world.world_transform(*entity);
                model.world.set_parent(*entity, *new_parent);
                if let Some((wpos, wyaw, _wscale)) = before {
                    let (lpos, lyaw) = match new_parent {
                        Some(p) => match model.world.world_transform(*p) {
                            Some((ppos, pyaw, pscale)) => {
                                let dx = wpos[0] - ppos[0];
                                let dy = wpos[1] - ppos[1];
                                let dz = wpos[2] - ppos[2];
                                let (sy, cy) = pyaw.sin_cos();
                                let sx = if pscale[0].abs() < 1e-6 { 1.0 } else { pscale[0] };
                                let sy_ = if pscale[1].abs() < 1e-6 { 1.0 } else { pscale[1] };
                                let sz = if pscale[2].abs() < 1e-6 { 1.0 } else { pscale[2] };
                                // 正变换：世界 = 父pos + R(pyaw)·(局部pos * 父scale)，
                                // 先把位移按父 scale 反缩放，再乘 R(-pyaw) 才是局部值。
                                let a = dx / sx;
                                let b = dz / sz;
                                (
                                    [cy * a - sy * b, dy / sy_, sy * a + cy * b],
                                    wyaw - pyaw,
                                )
                            }
                            // 父世界位姿取不到（父链断开）：保留原局部值不硬写。
                            None => return Ok(()),
                        },
                        // 挂回根：世界 = 局部，直接写世界位姿。
                        None => (wpos, wyaw),
                    };
                    if let Some(e) = model.entity_mut(*entity) {
                        e.transform.pos = lpos;
                        e.transform.yaw = lyaw;
                    }
                }
                Ok(())
            }

            EntityCommand::RenameEntity { entity, name } => {
                let name = name.trim();
                if name.is_empty() {
                    return Err("实体名不能为空".into());
                }
                if name.chars().count() > 128 {
                    return Err("实体名过长（最多 128 个字符）".into());
                }
                // 重命名冲突校验：同一世界内活动实体不允许重名（与层级树可按名定位一致）。
                let dup = model.world.entities.iter().any(|o| {
                    o.active && o.id != *entity && o.name == name
                });
                if dup {
                    return Err(format!("已存在同名实体「{name}」"));
                }
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| format!("实体 #{:?} 不存在", entity.as_u64()))?;
                e.name = name.to_string();
                Ok(())
            }

            EntityCommand::DeleteEntity { entity } => {
                if !model.alive(*entity) {
                    return Err(format!("实体 #{:?} 不存在", entity.as_u64()));
                }
                // 级联：子树全部软删除并清空相机/脚本（“连带组件”）。
                // 硬删除会让 id==vec 下标 与 by_scene_id 失效（GAP-D2-9），
                // 正式 remove_entity 由 D1 补；此处用墓碑保证命令原子且可撤销。
                let subtree = model.subtree_ids(*entity);
                for id in subtree {
                    if let Some(e) = model.world.get_mut(id) {
                        e.active = false;
                        e.cameras.clear();
                        e.scripts.clear();
                        e.mesh = None;
                        // D21：通用组件一并清空（墓碑不保留组件数据）。
                        e.lights.clear();
                        e.uis.clear();
                        e.colliders.clear();
                        e.physics = None;
                        e.audios.clear();
                        e.terrains.clear();
                        e.particles.clear();
                        // D22：Unity 语义刚体也要清（含 mass/drag 等 7 字段）。
                        e.rigidbodies.clear();
                    }
                }
                model.world.rebuild_hierarchy();
                if model.last_created == Some(*entity) {
                    model.last_created = None;
                }
                let alive: Vec<EntityId> = model
                    .last_created_set
                    .iter()
                    .copied()
                    .filter(|id| model.alive(*id))
                    .collect();
                model.last_created_set = alive;
                Ok(())
            }

            EntityCommand::DuplicateEntities { entities } => {
                if entities.is_empty() {
                    return Err("没有可复制的实体".into());
                }
                // 先整体校验：全部存活；任一失败则世界保持原样（命令原子）。
                for &id in entities {
                    if !model.alive(id) {
                        return Err(format!("实体 #{:?} 不存在", id.as_u64()));
                    }
                }
                // 选中集同时含父子时只复制根（父的子树已含子），与 Unity Ctrl+D 分组复制一致。
                let selected: HashSet<EntityId> = entities.iter().copied().collect();
                let mut roots: Vec<EntityId> = Vec::new();
                for &id in entities {
                    let mut ancestor = model.world.get(id).and_then(|e| e.parent);
                    let mut inside = false;
                    while let Some(p) = ancestor {
                        if selected.contains(&p) {
                            inside = true;
                            break;
                        }
                        ancestor = model.world.get(p).and_then(|e| e.parent);
                    }
                    if !inside {
                        roots.push(id);
                    }
                }
                roots.dedup();

                let mut new_roots: Vec<EntityId> = Vec::new();
                for &src_id in &roots {
                    let subtree = model.subtree_ids(src_id);
                    let mut map: HashMap<EntityId, EntityId> = HashMap::new();
                    // 第一遍：克隆并分配新 id（parent/children 先清空，第二遍按映射回填）。
                    for &old in &subtree {
                        let Some(src) = model.world.get(old) else {
                            continue;
                        };
                        let mut clone = src.clone();
                        clone.scene_id = model.unique_scene_id(&src.scene_id);
                        clone.name = clone_copy_name(&src.name);
                        clone.parent = None;
                        clone.children = Vec::new();
                        // 复制出的相机不得抢占主相机唯一性（Unity：副本默认不是主相机）。
                        for c in &mut clone.cameras {
                            c.main = false;
                        }
                        if old == src_id {
                            clone.transform.pos[0] += DUPLICATE_OFFSET_METERS;
                        }
                        let new = model.world.append_clone(clone);
                        map.insert(old, new);
                    }
                    // 第二遍：父子句柄按新旧 id 映射回填；局部变换随克隆体保留。
                    for &old in &subtree {
                        let Some(src) = model.world.get(old) else {
                            continue;
                        };
                        let Some(new) = map.get(&old).copied() else {
                            continue;
                        };
                        let parent_new = match src.parent {
                            Some(p) => Some(map.get(&p).copied().unwrap_or(p)),
                            None => None,
                        };
                        let children_new: Vec<EntityId> = src
                            .children
                            .iter()
                            .filter_map(|c| map.get(c).copied())
                            .collect();
                        if let Some(n) = model.world.get_mut(new) {
                            n.parent = parent_new;
                            n.children = children_new;
                        }
                    }
                    new_roots.push(map[&src_id]);
                }
                model.world.rebuild_hierarchy();
                model.last_created = new_roots.first().copied();
                model.last_created_set = new_roots;
                Ok(())
            }

            EntityCommand::SetTransform {
                entity,
                pos,
                yaw,
                scale,
            } => {
                if !model.alive(*entity) {
                    return Err(format!("实体 #{:?} 不存在", entity.as_u64()));
                }
                if !pos.iter().all(|v| v.is_finite()) || !yaw.is_finite() {
                    return Err("变换含非法数值（NaN/Inf）".into());
                }
                if !scale.iter().all(|v| v.is_finite() && *v > 1e-4) {
                    return Err("缩放的每个分量必须 > 0".into());
                }
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| "实体不存在".to_string())?;
                e.transform.pos = *pos;
                e.transform.yaw = *yaw;
                e.transform.scale = *scale;
                Ok(())
            }

            EntityCommand::SetEntityFlags {
                entity,
                visible,
                locked,
                active,
            } => {
                if !model.alive(*entity) && active != &Some(true) {
                    return Err(format!("实体 #{:?} 不存在", entity.as_u64()));
                }
                let e = model
                    .entity_mut(*entity)
                    .ok_or_else(|| "实体不存在".to_string())?;
                if let Some(v) = visible {
                    e.visible = *v;
                }
                if let Some(v) = locked {
                    e.locked = *v;
                }
                if let Some(v) = active {
                    e.active = *v;
                }
                Ok(())
            }
        }
    }

    /// 主相机唯一性：先把所有实体的所有相机 `main=false`，再置目标相机。
    fn set_main_at(
        model: &mut EditorModel,
        entity: EntityId,
        index: usize,
    ) -> Result<(), String> {
        if !model.alive(entity) {
            return Err(format!("实体 #{:?} 不存在", entity.as_u64()));
        }
        let cam_count = model
            .entity(entity)
            .map(|e| e.cameras.len())
            .unwrap_or(0);
        if index >= cam_count {
            return Err(format!(
                "实体 #{:?} 没有第 {index} 个 Camera（共 {cam_count} 个）",
                entity.as_u64()
            ));
        }
        for e in &mut model.world.entities {
            for c in &mut e.cameras {
                c.main = false;
            }
        }
        if let Some(e) = model.world.get_mut(entity) {
            if let Some(c) = e.cameras.get_mut(index) {
                c.main = true;
            }
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 撤销栈（快照式；GAP-D2-8：不做跨会话持久化）
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct CommandHistory {
    past: Vec<EditorModel>,
    future: Vec<EditorModel>,
}

impl CommandHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// 执行命令；失败时模型不变（apply 原子），也不进撤销栈。
    pub fn execute(
        &mut self,
        model: &mut EditorModel,
        cmd: EntityCommand,
    ) -> Result<(), String> {
        let before = model.clone();
        match cmd.apply(model) {
            Ok(()) => {
                self.past.push(before);
                self.future.clear();
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.past.is_empty()
    }

    /// 复合编辑的"打点"：把**改动前**的模型压进撤销栈（不执行命令）。
    ///
    /// 用于 gizmo 拖拽这类"每帧都在改内存、松手才算一次编辑"的场景：
    /// 按下时 `checkpoint(model.clone())`，拖动期间直接改模型，
    /// 松手时 `commit`(=再压一次并清空 future) 即可让整次拖动只占一步撤销。
    pub fn checkpoint(&mut self, before: EditorModel) {
        self.past.push(before);
        self.future.clear();
    }

    /// 复合编辑收尾：拖动期间模型已被直接改到终态，这里只需要清空 redo 栈，
    /// 让"拖动前"的快照成为唯一的撤销点（不再压入终态，否则撤销会变成空操作）。
    pub fn commit(&mut self) {
        self.future.clear();
    }

    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }

    pub fn undo(&mut self, model: &mut EditorModel) -> bool {
        if let Some(before) = self.past.pop() {
            self.future.push(model.clone());
            *model = before;
            true
        } else {
            false
        }
    }

    pub fn redo(&mut self, model: &mut EditorModel) -> bool {
        if let Some(after) = self.future.pop() {
            self.past.push(model.clone());
            *model = after;
            true
        } else {
            false
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 层级树行数据 + 命中测试
// ─────────────────────────────────────────────────────────────────────────────

/// 层级图标（P0-ICON：与 [`crate::icon_registry::IconKind`] 一一对应）。
///
/// 历史问题：`Light` 不在枚举里，平行光/点光在 Hierarchy 只剩一个灰点，
/// 与「任何组件都必须能看出是什么」冲突。现在树行图标直接复用组件图标注册表。
pub type HierIcon = crate::icon_registry::IconKind;

/// 一行层级数据（矩形为窗口逻辑像素，y 向下，与 `Rect::contains` 一致）。
#[derive(Clone, Debug, PartialEq)]
pub struct HierRowView {
    pub entity: EntityId,
    pub depth: i32,
    /// 已按可用宽度省略的显示名（可直接绘制）。
    pub name: String,
    pub icon: HierIcon,
    pub expandable: bool,
    pub expanded: bool,
    pub selected: bool,
    pub row: Rect,
    pub arrow: Option<Rect>,
    pub text_x: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HierLayout {
    pub rows: Vec<HierRowView>,
    /// 内容总高（供滚动条；含折叠/越界行）。
    pub content_h: f32,
    /// Hierarchy 面板矩形（命中判定/右键作用域用）。
    pub panel: Rect,
}

/// 层级显示名规则（复刻 entity.rs:485-488）。
fn hier_display_name(e: &crate::entity::Entity) -> String {
    if e.label.is_empty() {
        format!("{} ({})", e.name, e.scene_id)
    } else {
        format!("{} · {}", e.label, e.name)
    }
}

/// 按 DFS 先序生成可见层级行（跳过软删除墓碑 `active=false`）。
///
/// - `body`：`ui.panel` 返回的内容区（ui.rs:311-320）；
/// - `selected`：多选集合（Unity 语义；空切片表示未选中）；
/// - `expanded`：展开集合；
/// - `measure`：文本宽度（实机 `|s| ui.text_w(s, 13.0)`）。
pub fn layout_hierarchy<F>(
    model: &EditorModel,
    body: Rect,
    selected: &[EntityId],
    expanded: &HashSet<EntityId>,
    scroll: f32,
    mut measure: F,
) -> HierLayout
where
    F: FnMut(&str) -> f32,
{
    let world = &model.world;
    // 先收集可见 (id, depth) 与完整计数。
    let mut visible: Vec<(EntityId, i32)> = Vec::new();
    let mut total = 0usize;
    fn walk(
        world: &EntityWorld,
        parent: Option<EntityId>,
        depth: i32,
        expanded: &HashSet<EntityId>,
        visible: &mut Vec<(EntityId, i32)>,
        total: &mut usize,
    ) {
        for e in world.entities.iter().filter(|e| e.active && e.parent == parent) {
            *total += 1;
            visible.push((e.id, depth));
            let has_kids = e.children.iter().any(|c| {
                world
                    .get(*c)
                    .is_some_and(|c| c.active)
            });
            if has_kids && expanded.contains(&e.id) {
                walk(world, Some(e.id), depth + 1, expanded, visible, total);
            }
        }
    }
    walk(world, None, 0, expanded, &mut visible, &mut total);

    let mut rows = Vec::with_capacity(visible.len());
    // H（2026-12-14）：按 scroll 偏移生成行；完全滚出面板上方的行跳过不建，
    // 越过面板底部的行 break（与旧的裁切一致，但现在可以从中间开始）。
    let mut y = body.y + HIER_TOP_PAD - scroll.max(0.0);
    for (id, depth) in visible {
        if y + HIER_ROW_H > body.bottom() {
            break;
        }
        if y + HIER_ROW_H < body.y {
            y += HIER_ROW_H;
            continue;
        }
        let e = match world.get(id) {
            Some(e) if e.active => e,
            _ => continue,
        };
        let has_kids = e
            .children
            .iter()
            .any(|c| world.get(*c).is_some_and(|c| c.active));
        let row = Rect::new(
            body.x + HIER_X_PAD,
            y,
            body.w - HIER_X_PAD * 2.0,
            HIER_ROW_H,
        );
        let indent = depth.max(0) as f32 * HIER_INDENT_PX;
        let arrow = if has_kids {
            Some(Rect::new(row.x + 10.0 + indent, row.y, 14.0, row.h))
        } else {
            None
        };
        let text_x = row.x + HIER_TEXT_LEFT + indent;
        let max_w = (row.right() - text_x - 8.0).max(10.0);
        let name = ellipsize_text_by_width(&hier_display_name(e), max_w, &mut measure);
        rows.push(HierRowView {
            entity: id,
            depth,
            name,
            icon: crate::icon_registry::main_icon(e),
            expandable: has_kids,
            expanded: expanded.contains(&id),
            selected: selected.contains(&id),
            row,
            arrow,
            text_x,
        });
        y += HIER_ROW_H;
    }

    HierLayout {
        rows,
        content_h: HIER_TOP_PAD + total as f32 * HIER_ROW_H,
        // 面板矩形（含标题栏）。右键菜单要先判断「鼠标是否真的在 Hierarchy 面板里」，
        // 否则面板外的右键会被 hit_hierarchy 当成 Blank 抢走（Project 面板右键失灵）。
        panel: Rect::new(body.x, body.y - HIER_TOP_PAD, body.w, body.h + HIER_TOP_PAD),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HierHit {
    Select(EntityId),
    ToggleExpand(EntityId),
    Miss,
}

/// 纯几何命中：先箭头后整行（与 ui.rs:840 同序）。
pub fn hit_hierarchy(layout: &HierLayout, point: Vec2) -> HierHit {
    // H：面板外不命中。滚动后行矩形可能还在面板外的坐标上，
    // 不加这道门会把面板下面的点误判成某一行。
    if !layout.panel.contains(point) {
        return HierHit::Miss;
    }
    for r in &layout.rows {
        if let Some(a) = r.arrow {
            if a.contains(point) {
                return HierHit::ToggleExpand(r.entity);
            }
        }
        if r.row.contains(point) {
            return HierHit::Select(r.entity);
        }
    }
    HierHit::Miss
}

// ─────────────────────────────────────────────────────────────────────────────
// 组件列表行 + 操作命中
// ─────────────────────────────────────────────────────────────────────────────

/// 一行组件的可绘制数据。
#[derive(Clone, Debug, PartialEq)]
pub struct ComponentRowView {
    pub entity: EntityId,
    pub comp: CompRef,
    pub kind: ComponentKind,
    pub title: String,
    pub detail: String,
    pub main: bool,
    pub row: Rect,
    pub remove: Rect,
    /// 相机“设为主相机”按钮（仅 Camera）。
    pub main_toggle: Option<Rect>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComponentAction {
    /// 删除/解绑该组件（精确到 CompRef）。
    Remove(CompRef),
    /// 把第 i 个相机设为主相机。
    SetMainCamera(usize),
}

/// 组件摘要（值列文本）：走注册表 `component::summary`，新增组件无需改这里。
fn component_summary(e: &crate::entity::Entity, comp: CompRef) -> String {
    component::summary(e, comp.kind(), comp.index())
}

/// 布局某实体的组件列表。
///
/// 显示顺序 = 注册表 [`component::KIND_ORDER`]（Transform → Mesh → Camera →
/// Light → Script → Ui → Collider → Audio → Terrain → Particle），组内按插入
/// 顺序。**新增组件类型不需要改本函数**。
pub fn layout_component_rows<F>(
    model: &EditorModel,
    entity: EntityId,
    x: f32,
    y: f32,
    width: f32,
    mut measure: F,
) -> Option<(Vec<ComponentRowView>, f32)>
where
    F: FnMut(&str) -> f32,
{
    let e = model.world.get(entity)?;
    if !e.active {
        return None;
    }

    // 按注册表顺序展开 (CompRef, kind, title)。
    let mut items: Vec<(CompRef, ComponentKind, String)> = Vec::new();
    for &kind in ComponentKind::all() {
        let n = component::count(e, kind);
        for i in 0..n {
            let title = if n > 1 {
                format!("{} #{}", kind.as_str(), i + 1)
            } else {
                kind.as_str().to_string()
            };
            items.push((CompRef::of(kind, i), kind, title));
        }
    }

    let mut rows = Vec::with_capacity(items.len());
    let mut cy = y;
    for (comp, kind, title) in items {
        let row = Rect::new(x, cy, width, COMP_ROW_H);
        let removable = !matches!(comp, CompRef::Transform);
        let remove = if removable {
            Rect::new(
                row.right() - ACTION_BTN_W,
                cy + (COMP_ROW_H - ACTION_BTN_H) * 0.5,
                ACTION_BTN_W,
                ACTION_BTN_H,
            )
        } else {
            Rect::new(0.0, 0.0, 0.0, 0.0)
        };
        let main_toggle = if matches!(comp, CompRef::Camera(_)) {
            Some(Rect::new(
                remove.x - 4.0 - MAIN_BTN_W,
                remove.y,
                MAIN_BTN_W,
                ACTION_BTN_H,
            ))
        } else {
            None
        };
        let detail_right = main_toggle
            .map(|r| r.x - 6.0)
            .unwrap_or_else(|| if removable { remove.x - 6.0 } else { row.right() - 8.0 });
        let detail_x = row.x + LABEL_COL_W;
        let max_w = (detail_right - detail_x).max(20.0);
        let raw = component_summary(e, comp);
        let detail = ellipsize_text_by_width(&raw, max_w, &mut measure);
        let main = matches!(comp, CompRef::Camera(i) if e.cameras[i].main);
        rows.push(ComponentRowView {
            entity,
            comp,
            kind,
            title,
            detail,
            main,
            row,
            remove,
            main_toggle,
        });
        cy += COMP_ROW_H;

        // D22：Rigidbody 下面展开它的 7 个字段子行（mass/drag/angular_drag/
        // gravity/kinematic/freeze_rotation/enabled）。只读展示真实字段值，
        // 编辑入口留到下一档；子行没有「移除」按钮，避免误点删组件。
        if kind == ComponentKind::Rigidbody {
            let idx = comp.index();
            for f in kind.schema().fields.iter() {
                let sub = Rect::new(x + 12.0, cy, width - 12.0, FIELD_SUBROW_H);
                let val = component::get_field(e, kind, idx, f.name)
                    .map(|v| v.display())
                    .unwrap_or_default();
                rows.push(ComponentRowView {
                    entity,
                    comp,
                    kind,
                    title: f.label.to_string(),
                    detail: val,
                    main: false,
                    row: sub,
                    remove: Rect::new(0.0, 0.0, 0.0, 0.0),
                    main_toggle: None,
                });
                cy += FIELD_SUBROW_H;
            }
        }
    }
    Some((rows, cy))
}

/// 命中组件行按钮。返回 `(行下标, 动作)`；点空白处返回 None。
pub fn hit_component_action(
    rows: &[ComponentRowView],
    point: Vec2,
) -> Option<(usize, ComponentAction)> {
    for (ri, r) in rows.iter().enumerate() {
        if let Some(mt) = r.main_toggle {
            if mt.contains(point) {
                if let CompRef::Camera(i) = r.comp {
                    return Some((ri, ComponentAction::SetMainCamera(i)));
                }
            }
        }
        if r.remove.w > 0.0 && r.remove.contains(point) {
            return Some((ri, ComponentAction::Remove(r.comp)));
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Inspector 组件卡片 + 字段行（schema 驱动；控件命中与草稿提交在本层，绘制在 editor.rs）
// ─────────────────────────────────────────────────────────────────────────────

/// 字段行控件种类（与 schema `FieldType` 对齐；绘制与命中按这个分流）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldRowControl {
    Bool,
    Choice,
    Number,
    Vec3,
    Vec2,
    Color,
    Text,
}

impl FieldRowControl {
    pub fn from_type(ty: FieldType) -> Self {
        match ty {
            FieldType::F32 | FieldType::I32 | FieldType::U32 => FieldRowControl::Number,
            FieldType::Bool => FieldRowControl::Bool,
            FieldType::Color => FieldRowControl::Color,
            FieldType::Vec3 => FieldRowControl::Vec3,
            FieldType::Vec2 => FieldRowControl::Vec2,
            FieldType::Text => FieldRowControl::Text,
            FieldType::Choice(_) => FieldRowControl::Choice,
        }
    }
}

/// 一个可编辑字段行的数据（标签、当前值、控件命中矩形）。
#[derive(Clone, Debug, PartialEq)]
pub struct InspectorFieldRow {
    pub entity: EntityId,
    pub comp: CompRef,
    pub field: &'static str,
    pub label: String,
    pub value: FieldValue,
    pub control: FieldRowControl,
    pub row: Rect,
    /// 控件区（标签列右侧到行尾）。
    pub area: Rect,
    /// 命中矩形：Bool=勾选框；Choice=下拉按钮；Number=值框/减/加；Vec=分量框；
    /// Color=色块/十六进制框；Text=输入框。未使用的矩形为零矩形。
    pub boxes: [Rect; 3],
    pub step: f32,
    pub min: f32,
    pub max: f32,
}

/// 一个组件卡片：标题行（启用勾选 / 移除 / 设主）+ 字段行。
#[derive(Clone, Debug, PartialEq)]
pub struct InspectorCard {
    pub entity: EntityId,
    pub comp: CompRef,
    pub kind: ComponentKind,
    pub title: String,
    pub row: Rect,
    pub remove: Rect,
    pub main_toggle: Option<Rect>,
    /// 相机组件是否为主相机（按钮文案口径同旧 Inspector）。
    pub main: bool,
    /// schema 声明了 `enabled` 布尔字段时为 Some(当前值)；Transform 等为 None。
    pub enabled: Option<bool>,
    pub enabled_rect: Option<Rect>,
    /// 该组件只有数据、运行时未实现（标题行显示「数据组件（未运行）」）。
    pub data_only: bool,
    /// 卡片内的模块小标题（空 = 平铺，不画分组）。
    pub modules: Vec<InspectorModuleHeader>,
    pub fields: Vec<InspectorFieldRow>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InspectorLayout {
    pub cards: Vec<InspectorCard>,
    pub next_y: f32,
}

/// Inspector 命中动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectorHit {
    Remove(CompRef),
    SetMainCamera(usize),
    /// 切换组件头部启用勾选（写回 `enabled` 字段）。
    ToggleEnabled(CompRef),
    /// 切换布尔字段（勾选框直接提交一条 `SetComponentProp`）。
    ToggleFieldBool(CompRef, &'static str),
    /// 展开/收起枚举下拉。
    ChoicePopup(CompRef, &'static str),
    /// 聚焦数值/文本/颜色/向量分量编辑框；第三个值为向量分量下标。
    FocusField(CompRef, &'static str, usize),
    /// 数值步进（减/加）。
    StepField(CompRef, &'static str, StepperDir),
}

/// 布局某实体的 Inspector 卡片与字段行（顺序同注册表；新增组件类型无需改本函数）。
pub fn layout_inspector<F>(
    model: &EditorModel,
    entity: EntityId,
    x: f32,
    y: f32,
    width: f32,
    mut measure: F,
) -> Option<InspectorLayout>
where
    F: FnMut(&str) -> f32,
{
    let e = model.world.get(entity)?;
    if !e.active {
        return None;
    }

    let mut items: Vec<(CompRef, ComponentKind, String)> = Vec::new();
    for &kind in ComponentKind::all() {
        let n = component::count(e, kind);
        for i in 0..n {
            let title = if n > 1 {
                format!("{} #{}", kind.as_str(), i + 1)
            } else {
                kind.as_str().to_string()
            };
            items.push((CompRef::of(kind, i), kind, title));
        }
    }

    let mut cards = Vec::with_capacity(items.len());
    let mut cy = y;
    for (comp, kind, title) in items {
        let sch = component::schema(kind);
        let index = comp.index();
        let header = Rect::new(x, cy, width, COMP_ROW_H);
        let removable = !matches!(comp, CompRef::Transform);
        let remove = if removable {
            Rect::new(
                header.right() - ACTION_BTN_W,
                cy + (COMP_ROW_H - ACTION_BTN_H) * 0.5,
                ACTION_BTN_W,
                ACTION_BTN_H,
            )
        } else {
            Rect::new(0.0, 0.0, 0.0, 0.0)
        };
        let main_toggle = if matches!(comp, CompRef::Camera(_)) {
            Some(Rect::new(
                remove.x - 4.0 - MAIN_BTN_W,
                remove.y,
                MAIN_BTN_W,
                ACTION_BTN_H,
            ))
        } else {
            None
        };
        let enabled_field = sch.enabled_field();
        let enabled = enabled_field
            .and_then(|f| component::get_field(e, kind, index, f.name))
            .and_then(|v| match v {
                FieldValue::Bool(b) => Some(b),
                _ => None,
            });
        let main = matches!(comp, CompRef::Camera(_))
            && component::get_field(e, kind, index, "main") == Some(FieldValue::Bool(true));
        let enabled_rect = if enabled.is_some() {
            Some(Rect::new(
                header.x + 8.0,
                cy + (COMP_ROW_H - 14.0) * 0.5,
                14.0,
                14.0,
            ))
        } else {
            None
        };

        let mut fields = Vec::new();
        let mut modules: Vec<InspectorModuleHeader> = Vec::new();
        let modular = schema_is_modular(kind);
        let mut cur_module: Option<&'static str> = None;
        cy += COMP_ROW_H;
        for f in sch.fields.iter() {
            // `enabled` 由卡片头部勾选框编辑，不重复出现在字段体里。
            if enabled_field.map(|ef| ef.name == f.name).unwrap_or(false) {
                continue;
            }
            let Some(value) = component::get_field(e, kind, index, f.name) else {
                continue;
            };
            if modular {
                let m = field_module(f);
                if cur_module != Some(m) {
                    modules.push(InspectorModuleHeader {
                        label: m.to_string(),
                        rect: Rect::new(x + 8.0, cy, width - 16.0, MODULE_HEADER_H),
                    });
                    cy += MODULE_HEADER_H;
                    cur_module = Some(m);
                }
            }
            let row = Rect::new(x + 12.0, cy, width - 12.0, FIELD_SUBROW_H);
            let area = Rect::new(
                row.x + LABEL_COL_W,
                row.y,
                (row.right() - 8.0) - (row.x + LABEL_COL_W),
                row.h,
            );
            let control = FieldRowControl::from_type(f.ty);
            let mut boxes = [Rect::new(0.0, 0.0, 0.0, 0.0); 3];
            match control {
                FieldRowControl::Bool => {
                    boxes[0] = Rect::new(
                        area.right() - 16.0,
                        area.y + (area.h - 14.0) * 0.5,
                        14.0,
                        14.0,
                    );
                }
                FieldRowControl::Choice => {
                    boxes[0] = area;
                }
                FieldRowControl::Number => {
                    let st = StepperLayout::new(area.x, area.y, area.w, 46.0);
                    boxes[0] = st.value;
                    boxes[1] = st.minus;
                    boxes[2] = st.plus;
                }
                FieldRowControl::Vec3 => {
                    let gap = 4.0;
                    let bw = (area.w - gap * 2.0) / 3.0;
                    for i in 0..3 {
                        boxes[i] = Rect::new(area.x + i as f32 * (bw + gap), area.y, bw, area.h);
                    }
                }
                FieldRowControl::Vec2 => {
                    let gap = 4.0;
                    let bw = (area.w - gap) / 2.0;
                    boxes[0] = Rect::new(area.x, area.y, bw, area.h);
                    boxes[1] = Rect::new(area.x + bw + gap, area.y, bw, area.h);
                }
                FieldRowControl::Color => {
                    boxes[0] = Rect::new(area.x, area.y, 18.0, area.h);
                    boxes[1] = Rect::new(area.x + 24.0, area.y, (area.w - 24.0).max(20.0), area.h);
                }
                FieldRowControl::Text => {
                    boxes[0] = area;
                }
            }
            // 标签宽度测量占位（保持与层级行同一套文本测量口径）。
            let _ = measure(f.label);
            fields.push(InspectorFieldRow {
                entity,
                comp,
                field: f.name,
                label: f.label.to_string(),
                value,
                control,
                row,
                area,
                boxes,
                step: f.step,
                min: f.min,
                max: f.max,
            });
            cy += FIELD_SUBROW_H;
        }

        cards.push(InspectorCard {
            entity,
            comp,
            kind,
            title,
            row: header,
            remove,
            main_toggle,
            main,
            enabled,
            enabled_rect,
            data_only: is_data_only(kind),
            modules,
            fields,
        });
    }

    Some(InspectorLayout { cards, next_y: cy })
}

/// 命中 Inspector 卡片标题行与字段控件；空白处返回 None。
pub fn hit_inspector(layout: &InspectorLayout, point: Vec2) -> Option<InspectorHit> {
    for card in &layout.cards {
        if let Some(r) = card.enabled_rect {
            if r.contains(point) {
                return Some(InspectorHit::ToggleEnabled(card.comp));
            }
        }
        if let Some(mt) = card.main_toggle {
            if mt.contains(point) {
                if let CompRef::Camera(i) = card.comp {
                    return Some(InspectorHit::SetMainCamera(i));
                }
            }
        }
        if card.remove.w > 0.0 && card.remove.contains(point) {
            return Some(InspectorHit::Remove(card.comp));
        }
        for f in &card.fields {
            match f.control {
                FieldRowControl::Bool => {
                    if f.boxes[0].contains(point) {
                        return Some(InspectorHit::ToggleFieldBool(f.comp, f.field));
                    }
                }
                FieldRowControl::Choice => {
                    if f.boxes[0].contains(point) {
                        return Some(InspectorHit::ChoicePopup(f.comp, f.field));
                    }
                }
                FieldRowControl::Number => {
                    if f.boxes[1].contains(point) {
                        return Some(InspectorHit::StepField(f.comp, f.field, StepperDir::Minus));
                    }
                    if f.boxes[2].contains(point) {
                        return Some(InspectorHit::StepField(f.comp, f.field, StepperDir::Plus));
                    }
                    if f.boxes[0].contains(point) {
                        return Some(InspectorHit::FocusField(f.comp, f.field, 0));
                    }
                }
                FieldRowControl::Vec3 => {
                    for i in 0..3 {
                        if f.boxes[i].contains(point) {
                            return Some(InspectorHit::FocusField(f.comp, f.field, i));
                        }
                    }
                }
                FieldRowControl::Vec2 => {
                    for i in 0..2 {
                        if f.boxes[i].contains(point) {
                            return Some(InspectorHit::FocusField(f.comp, f.field, i));
                        }
                    }
                }
                FieldRowControl::Color => {
                    if f.boxes[0].contains(point) || f.boxes[1].contains(point) {
                        return Some(InspectorHit::FocusField(f.comp, f.field, 0));
                    }
                }
                FieldRowControl::Text => {
                    if f.boxes[0].contains(point) {
                        return Some(InspectorHit::FocusField(f.comp, f.field, 0));
                    }
                }
            }
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Inspector 就地编辑草稿：Enter/失焦提交命令（可撤销），Esc 丢弃不写实体
// ─────────────────────────────────────────────────────────────────────────────

/// 字段编辑草稿。提交时按 schema 解析 + 校验；失败返回原因且不产生命令。
#[derive(Clone, Debug, PartialEq)]
pub struct FieldDraft {
    pub entity: EntityId,
    pub comp: CompRef,
    pub field: &'static str,
    /// 向量字段正在编辑的分量下标（标量字段恒为 0）。
    pub vec_index: usize,
    pub draft: String,
}

impl FieldDraft {
    pub fn new(
        entity: EntityId,
        comp: CompRef,
        field: &'static str,
        vec_index: usize,
        draft: String,
    ) -> Self {
        Self {
            entity,
            comp,
            field,
            vec_index,
            draft,
        }
    }

    /// 生成待提交的 `SetComponentProp` 命令。
    ///
    /// 向量/二维向量字段只编辑一个分量：`current` 传实体上当前的完整向量，其余分量
    /// 原样保留；标量字段忽略 `current`。解析或校验失败返回原因，调用方不应执行命令。
    pub fn commit_command(&self, current: Option<&FieldValue>) -> Result<EntityCommand, String> {
        let def = component::schema(self.comp.kind())
            .field(self.field)
            .ok_or_else(|| format!("组件没有字段「{}」", self.field))?;
        let value = match def.ty {
            FieldType::Vec3 => {
                let cur = current.and_then(|v| match v {
                    FieldValue::Vec3(a) => Some(*a),
                    _ => None,
                });
                let mut arr = cur.unwrap_or([0.0; 3]);
                arr[self.vec_index] = self.draft.trim().parse().map_err(|_| {
                    format!("字段「{}」分量 {} 不是合法数值", def.label, self.vec_index + 1)
                })?;
                FieldValue::Vec3(arr)
            }
            FieldType::Vec2 => {
                let cur = current.and_then(|v| match v {
                    FieldValue::Vec2(a) => Some(*a),
                    _ => None,
                });
                let mut arr = cur.unwrap_or([0.0; 2]);
                arr[self.vec_index] = self.draft.trim().parse().map_err(|_| {
                    format!("字段「{}」分量 {} 不是合法数值", def.label, self.vec_index + 1)
                })?;
                FieldValue::Vec2(arr)
            }
            _ => component::parse_and_sanitize(def, &self.draft)?,
        };
        Ok(EntityCommand::SetComponentProp {
            entity: self.entity,
            kind: self.comp.kind(),
            index: self.comp.index(),
            field: self.field.to_string(),
            value,
        })
    }
}

/// 名称就地编辑草稿：Enter/失焦提交 `RenameEntity`（可撤销），Esc 直接丢弃。
#[derive(Clone, Debug, PartialEq)]
pub struct RenameDraft {
    pub entity: EntityId,
    pub draft: String,
}

impl RenameDraft {
    pub fn begin(entity: EntityId, current: &str) -> Self {
        Self {
            entity,
            draft: current.to_string(),
        }
    }

    /// 提交：生成重命名命令；空名/超长返回原因（命令层 `apply` 还会再校验一次）。
    pub fn into_command(self) -> Result<EntityCommand, String> {
        let name = self.draft.trim().to_string();
        if name.is_empty() {
            return Err("实体名不能为空".into());
        }
        if name.chars().count() > 128 {
            return Err("实体名过长（最多 128 个字符）".into());
        }
        Ok(EntityCommand::RenameEntity {
            entity: self.entity,
            name,
        })
    }

    /// Esc 取消：丢弃草稿，不产生命令、不写实体。
    pub fn cancel(self) {}
}

// ─────────────────────────────────────────────────────────────────────────────
// “添加组件”下拉
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct AddMenuItem {
    pub kind: ComponentKind,
    pub label: String,
    pub rect: Rect,
    pub enabled: bool,
    pub disabled_reason: Option<String>,
}

/// Add Component 菜单分组标题行（非交互）。
#[derive(Clone, Debug, PartialEq)]
pub struct AddMenuHeader {
    pub label: String,
    pub rect: Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AddMenuLayout {
    pub anchor: Rect,
    pub open: bool,
    pub panel: Rect,
    /// 顶部搜索框矩形。
    pub search: Rect,
    pub headers: Vec<AddMenuHeader>,
    pub items: Vec<AddMenuItem>,
    /// G（2026-12-14）：内容总高（搜索框 + 标题 + 全部项，未裁切）。
    /// 面板高度 clamp 到 `min(content_h, 窗口底 − anchor.bottom − 8)`。
    pub content_h: f32,
    /// 当前滚动偏移（px，向下为正）。行矩形的 y 已经减过它。
    pub scroll: f32,
}

const ADD_MENU_SEARCH_H: f32 = 22.0;
const ADD_MENU_HEADER_H: f32 = 18.0;

/// Inspector 卡片内「模块小标题」行高（Unity Particle 的 Main/Emission/… 口径）。
pub const MODULE_HEADER_H: f32 = 16.0;

/// 运行时**没有**实现消费点的组件：Inspector 标题行标「数据组件（未运行）」，
/// 不冒充已支持。
///
/// 依据（`crates/becf-engine/src`，2026-12-13 实测）：`scene_runtime.rs` 只推进
/// `Transform/Mesh/Camera/Script/Collider`，`ui_runtime.rs` 只消费 `Ui`；Particle 在
/// `headless_edit.rs:1473` 明确「无粒子推进与绘制」，Rigidbody/Physics/Audio 全仓无
/// 运行时消费点。
///
/// **API 需求（已回报 Main）**：应由 `ComponentSchema` 提供 `runtime: bool`，编辑器改为
/// 直接读 schema；这里只是编辑器侧清单，不碰组件数据层。
pub const DATA_ONLY_KINDS: &[ComponentKind] = &[
    ComponentKind::Particle,
    ComponentKind::Rigidbody,
    ComponentKind::Physics,
    ComponentKind::Audio,
    // 阶段一：Animator/Animation 仅完成数据注册与 .bscene 往返；姿态采样内核
    // （crate::skinning）已就绪，但 scene_runtime/editor_render 的播放与绘制接线
    // 在下一阶段，故 Inspector 如实标注「数据组件（未运行）」。
    ComponentKind::Animator,
    ComponentKind::Animation,
];

/// 该组件是否「只有数据、运行时未实现」。
pub fn is_data_only(kind: ComponentKind) -> bool {
    DATA_ONLY_KINDS.contains(&kind)
}

/// Unity Particle 模块化口径的模块名：Main / Emission / Shape / Velocity / Color /
/// Size / Rotation / Noise / Renderer。
///
/// 分组来自**字段名前缀**（`emission_rate` → Emission），无前缀字段归 Main。粒子模块化
/// 升级后只要字段按 `<模块>_<字段>` 命名，检查器就会自动出现对应模块小标题，不需要改
/// 编辑器代码。
///
/// **API 需求（已回报 Main）**：`component::FieldDef` 目前没有 `group` 字段，等引擎补上
/// 后本函数改成直接返回 `def.group`，前缀表即可删除。
pub fn field_module(def: &FieldDef) -> &'static str {
    let name = def.name;
    // 只有「<模块>.<字段>」/「<模块>_<字段>」这种带分隔符的名字才算模块前缀；
    // 老扁平字段（`rate`/`size`/`color` 裸名）一律归 Main，避免误判。
    let Some(sep) = name.find(['.', '_']) else {
        return "Main";
    };
    match &name[..sep] {
        "main" => "Main",
        "emission" => "Emission",
        "shape" => "Shape",
        "vel" | "velocity" => "Velocity over Lifetime",
        "col" | "color" => "Color over Lifetime",
        "size" => "Size over Lifetime",
        "rot" | "rotation" => "Rotation over Lifetime",
        "noise" => "Noise",
        "render" | "renderer" => "Renderer",
        _ => "Main",
    }
}

/// 字段表是否跨多个模块（只有单模块时保持平铺，避免每张卡片都多一行小标题）。
pub fn schema_is_modular(kind: ComponentKind) -> bool {
    let mut first: Option<&'static str> = None;
    for f in component::schema(kind).fields.iter() {
        let m = field_module(f);
        match first {
            None => first = Some(m),
            Some(f0) if f0 != m => return true,
            _ => {}
        }
    }
    false
}

/// 卡片内的一条模块小标题行。
#[derive(Clone, Debug, PartialEq)]
pub struct InspectorModuleHeader {
    pub label: String,
    pub rect: Rect,
}

/// 计算添加组件下拉（anchor=“+ 添加组件”按钮）。
///
/// `query` 为搜索框文本：按组件名/标签模糊过滤；分组标题来自
/// [`component::component_group`]，顺序固定（Unity Add Component 分类口径）。
pub fn layout_add_menu(
    model: &EditorModel,
    anchor: Rect,
    open: bool,
    entity: Option<EntityId>,
    query: &str,
    scroll: f32,
    screen_bottom: f32,
) -> AddMenuLayout {
    let mut items = Vec::new();
    let mut headers = Vec::new();
    let panel_x = anchor.x;
    let panel_y = anchor.bottom() + 2.0;
    let panel_top = if open { panel_y } else { anchor.y };
    let panel = Rect::new(panel_x, panel_top, anchor.w, 10.0);
    let search = Rect::new(panel.x + 2.0, panel.y + 2.0, panel.w - 4.0, ADD_MENU_SEARCH_H);

    if open {
        let e = entity.and_then(|id| model.world.get(id));
        let q = query.trim().to_ascii_lowercase();
        // (kind, enabled, reason) 先按搜索词过滤，再按固定分组排列。
        let mut visible: Vec<(ComponentKind, bool, Option<String>)> = Vec::new();
        for &kind in ComponentKind::all() {
            let label = component::schema(kind).label;
            let hay = format!("{} {}", kind.as_str(), label).to_ascii_lowercase();
            if !q.is_empty() && !hay.contains(&q) {
                continue;
            }
            let (enabled, reason) = match e {
                None => (false, Some("未选中实体".to_string())),
                Some(e) if !e.active => (false, Some("实体已删除".to_string())),
                Some(e) => {
                    let unique = kind.unique_per_entity();
                    if unique && component::count(e, kind) > 0 {
                        (
                            false,
                            Some(format!("{} 组件每实体仅一个", kind.as_str())),
                        )
                    } else {
                        (true, None)
                    }
                }
            };
            visible.push((kind, enabled, reason));
        }

        // 分组标题按注册表顺序（`ComponentKind::all()` = `MENU_ORDER`）**动态收集**：
        // 引擎新增组件或新分组会自动出现在菜单里，这里不再硬编码组件项或组名。
        let mut groups: Vec<&'static str> = Vec::new();
        for (kind, _, _) in &visible {
            let g = component::component_group(*kind);
            if !groups.contains(&g) {
                groups.push(g);
            }
        }
        // G：滚动偏移只作用于**行**（搜索框固定在面板顶），
        // 行矩形 y 已是"屏幕上的位置"，超出面板的部分由绘制侧裁剪。
        let scroll = scroll.max(0.0);
        let mut y = panel.y + ADD_MENU_SEARCH_H + 4.0 - scroll;
        for &g in &groups {
            let group_items: Vec<(ComponentKind, bool, Option<String>)> = visible
                .iter()
                .filter(|(k, _, _)| component::component_group(*k) == g)
                .cloned()
                .collect();
            if group_items.is_empty() {
                continue;
            }
            headers.push(AddMenuHeader {
                label: g.to_string(),
                rect: Rect::new(panel.x + 2.0, y, panel.w - 4.0, ADD_MENU_HEADER_H),
            });
            y += ADD_MENU_HEADER_H;
            for (kind, enabled, reason) in group_items {
                let rect = Rect::new(panel.x + 2.0, y, panel.w - 4.0, ADD_MENU_ITEM_H);
                items.push(AddMenuItem {
                    kind,
                    label: kind.as_str().to_string(),
                    rect,
                    enabled,
                    disabled_reason: reason,
                });
                y += ADD_MENU_ITEM_H;
            }
        }
        let content_h = (y + scroll - panel.y + 2.0).max(ADD_MENU_SEARCH_H + 6.0);
        // G：面板高度 = min(内容高, 可用高度)。可用高度 = 窗口底 − 面板顶 − 8。
        // 旧实现直接按内容撑高，组件一多就顶出屏幕，屏幕外的项永远点不到。
        let avail_h = (screen_bottom - panel.y - 8.0).max(ADD_MENU_SEARCH_H + 6.0);
        let panel = Rect::new(
            panel.x,
            panel.y,
            panel.w,
            content_h.min(avail_h).max(ADD_MENU_SEARCH_H + 6.0),
        );
        return AddMenuLayout {
            anchor,
            open,
            panel,
            search,
            headers,
            items,
            content_h,
            scroll,
        };
    }

    AddMenuLayout {
        anchor,
        open,
        panel,
        search,
        headers,
        items,
        content_h: 0.0,
        scroll: 0.0,
    }
}

pub fn hit_add_menu(menu: &AddMenuLayout, point: Vec2) -> Option<ComponentKind> {
    if !menu.open {
        return None;
    }
    // G：先要求命中点在面板内 —— 滚动后行矩形可能在面板外（被裁掉不画），
    // 那些行绝不能被点到（用户看到的是"点了没反应/点到了面板下面的东西"）。
    if !menu.panel.contains(point) {
        return None;
    }
    for it in &menu.items {
        if it.enabled && it.rect.contains(point) && menu.panel.contains(it.rect.center()) {
            return Some(it.kind);
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// 相机数值步进（文本输入待 Input.text 接线，GAP-D2-6）
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StepperLayout {
    pub minus: Rect,
    pub value: Rect,
    pub plus: Rect,
}

impl StepperLayout {
    pub fn new(x: f32, y: f32, width: f32, value_w: f32) -> Self {
        let btn = 20.0;
        let plus = Rect::new(x + width - btn, y, btn, ACTION_BTN_H);
        let minus = Rect::new(
            x + width - btn * 2.0 - 4.0 - value_w,
            y,
            btn,
            ACTION_BTN_H,
        );
        let value = Rect::new(minus.right() + 4.0, y, value_w, ACTION_BTN_H);
        Self { minus, value, plus }
    }

    pub fn hit(&self, p: Vec2) -> Option<StepperDir> {
        if self.minus.contains(p) {
            Some(StepperDir::Minus)
        } else if self.plus.contains(p) {
            Some(StepperDir::Plus)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepperDir {
    Minus,
    Plus,
}

pub fn step_depth(cur: i32, dir: StepperDir) -> i32 {
    match dir {
        StepperDir::Plus => cur.saturating_add(1),
        StepperDir::Minus => cur.saturating_sub(1),
    }
}

pub fn toggle_mask_bit(cur: u32, bit: u32) -> u32 {
    if bit >= 32 {
        return cur;
    }
    cur ^ (1u32 << bit)
}

// ─────────────────────────────────────────────────────────────────────────────
// 测试
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn cube_model() -> EditorModel {
        let mut m = EditorModel::new("test_scene");
        m.apply(&EntityCommand::CreateEntity {
            name: "立方体".into(),
            parent: None,
        })
        .unwrap();
        let cube = m.last_created.unwrap();
        m.apply(&EntityCommand::AddComponent {
            entity: cube,
            kind: ComponentKind::Mesh,
        })
        .unwrap();
        m
    }

    #[test]
    fn add_camera_component_to_cube_entity() {
        let mut m = cube_model();
        let cube = m.last_created.unwrap();

        m.apply(&EntityCommand::AddComponent {
            entity: cube,
            kind: ComponentKind::Camera,
        })
        .unwrap();

        let e = m.entity(cube).unwrap();
        assert_eq!(e.cameras.len(), 1);
        assert!(e.mesh.is_some());
        assert!(!e.cameras[0].main, "新相机默认不是主相机");
        assert_eq!(e.cameras[0].depth, 0);
        assert_eq!(e.cameras[0].layer_mask, u32::MAX);
        assert!((e.cameras[0].fov_y.to_degrees() - 60.0).abs() < 1e-4);
    }

    #[test]
    fn main_camera_switch_demotes_previous() {
        let mut m = EditorModel::new("s");
        let mut ids = Vec::new();
        for name in ["A", "B"] {
            m.apply(&EntityCommand::CreateEntity {
                name: name.into(),
                parent: None,
            })
            .unwrap();
            let id = m.last_created.unwrap();
            ids.push(id);
            m.apply(&EntityCommand::AddComponent {
                entity: id,
                kind: ComponentKind::Camera,
            })
            .unwrap();
        }
        let (a, b) = (ids[0], ids[1]);

        m.apply(&EntityCommand::SetMainCamera { entity: a })
            .unwrap();
        assert_eq!(m.main_camera_entity(), Some(a));

        m.apply(&EntityCommand::SetMainCamera { entity: b })
            .unwrap();
        assert_eq!(m.main_camera_entity(), Some(b));
        assert!(!m.entity(a).unwrap().cameras[0].main);
        assert!(m.entity(b).unwrap().cameras[0].main);

        // 无相机实体设主：报错且不改变现有主相机。
        m.apply(&EntityCommand::CreateEntity {
            name: "无相机".into(),
            parent: None,
        })
        .unwrap();
        let c = m.last_created.unwrap();
        let err = m
            .apply(&EntityCommand::SetMainCamera { entity: c })
            .unwrap_err();
        assert!(err.contains("Camera"), "实际：{err}");
        assert_eq!(m.main_camera_entity(), Some(b));

        // 多相机同实体：SetMainCameraAt 精确切换，旧相机降级。
        m.apply(&EntityCommand::AddComponent {
            entity: b,
            kind: ComponentKind::Camera,
        })
        .unwrap();
        m.apply(&EntityCommand::SetMainCameraAt {
            entity: b,
            index: 1,
        })
        .unwrap();
        assert!(!m.entity(b).unwrap().cameras[0].main);
        assert!(m.entity(b).unwrap().cameras[1].main);
    }

    #[test]
    fn bind_script_attaches_to_entity_and_rejects_duplicate() {
        let mut m = cube_model();
        let cube = m.last_created.unwrap();

        m.apply(&EntityCommand::BindScript {
            entity: cube,
            path: "scripts/home_quest.becf".into(),
            event: "interact".into(),
        })
        .unwrap();
        let e = m.entity(cube).unwrap();
        assert_eq!(e.scripts.len(), 1);
        assert_eq!(e.scripts[0].event, "interact");
        assert_eq!(e.scripts[0].path, "scripts/home_quest.becf");

        // 空事件归一 start。
        m.apply(&EntityCommand::BindScript {
            entity: cube,
            path: "scripts/room.becf".into(),
            event: "  ".into(),
        })
        .unwrap();
        assert_eq!(m.entity(cube).unwrap().scripts[1].event, "start");

        // 重复绑定被拒且不新增。
        let before = m.entity(cube).unwrap().scripts.len();
        let err = m
            .apply(&EntityCommand::BindScript {
                entity: cube,
                path: "scripts/home_quest.becf".into(),
                event: "interact".into(),
            })
            .unwrap_err();
        assert!(err.contains("重复"), "实际：{err}");
        assert_eq!(m.entity(cube).unwrap().scripts.len(), before);

        // 宿主校验失败不半改。
        m.script_validator = Some(|_p| Err("Lua 不能绑 3D 实体".into()));
        let before = m.entity(cube).unwrap().scripts.len();
        let err = m
            .apply(&EntityCommand::BindScript {
                entity: cube,
                path: "x.lua".into(),
                event: "start".into(),
            })
            .unwrap_err();
        assert!(err.contains("脚本校验失败"), "实际：{err}");
        assert_eq!(m.entity(cube).unwrap().scripts.len(), before);

        // UnbindScript 按脚本下标精确删除。
        m.script_validator = None;
        m.apply(&EntityCommand::UnbindScript {
            entity: cube,
            index: 0,
        })
        .unwrap();
        assert_eq!(m.entity(cube).unwrap().scripts.len(), 1);
        assert_eq!(
            m.entity(cube).unwrap().scripts[0].path,
            "scripts/room.becf"
        );
    }

    #[test]
    fn delete_entity_cascades_components_and_children() {
        let mut m = EditorModel::new("s");
        m.apply(&EntityCommand::CreateEntity {
            name: "父".into(),
            parent: None,
        })
        .unwrap();
        let parent = m.last_created.unwrap();
        m.apply(&EntityCommand::AddComponent {
            entity: parent,
            kind: ComponentKind::Camera,
        })
        .unwrap();
        m.apply(&EntityCommand::BindScript {
            entity: parent,
            path: "scripts/p.becf".into(),
            event: "start".into(),
        })
        .unwrap();
        m.apply(&EntityCommand::CreateEntity {
            name: "子".into(),
            parent: Some(parent),
        })
        .unwrap();
        let child = m.last_created.unwrap();
        m.apply(&EntityCommand::AddComponent {
            entity: child,
            kind: ComponentKind::Mesh,
        })
        .unwrap();

        assert_eq!(m.world.entities.len(), 2);
        m.apply(&EntityCommand::DeleteEntity { entity: parent })
            .unwrap();

        // 墓碑：实体仍在 vec（id==下标，不能硬删，GAP-D2-9），但 inactive 且组件清空。
        let p = m.entity(parent).unwrap();
        assert!(!p.active);
        assert!(p.cameras.is_empty());
        assert!(p.scripts.is_empty());
        assert!(p.mesh.is_none());
        let c = m.entity(child).unwrap();
        assert!(!c.active, "子树应级联软删除");
        assert!(c.mesh.is_none());
        assert_eq!(m.main_camera_entity(), None);

        // 层级布局不再出现已删除实体。
        let body = Rect::new(0.0, 0.0, 200.0, 400.0);
        let layout = layout_hierarchy(&m, body, &[], &HashSet::new(), 0.0, |s| s.len() as f32);
        assert!(layout.rows.is_empty());

        // 重复删除报错。
        assert!(m
            .apply(&EntityCommand::DeleteEntity { entity: parent })
            .is_err());
    }

    #[test]
    fn invalid_commands_do_not_partially_mutate() {
        let mut m = cube_model();
        let cube = m.last_created.unwrap();
        let before = m.entity(cube).unwrap().clone();

        // Transform 不可重复添加/移除。
        assert!(m
            .apply(&EntityCommand::AddComponent {
                entity: cube,
                kind: ComponentKind::Transform,
            })
            .is_err());
        assert!(m
            .apply(&EntityCommand::RemoveComponent {
                entity: cube,
                kind: ComponentKind::Transform,
            })
            .is_err());
        assert_eq!(m.entity(cube).unwrap(), &before);

        // 不存在实体：各命令失败且不改其它状态。
        let ghost = EntityId::from_u64(999);
        for cmd in [
            EntityCommand::RemoveComponent {
                entity: ghost,
                kind: ComponentKind::Camera,
            },
            EntityCommand::SetMainCamera { entity: ghost },
            EntityCommand::SetCameraDepth {
                entity: ghost,
                depth: 1,
            },
            EntityCommand::SetCameraLayerMask {
                entity: ghost,
                mask: 1,
            },
            EntityCommand::BindScript {
                entity: ghost,
                path: "a.becf".into(),
                event: "start".into(),
            },
            EntityCommand::UnbindScript {
                entity: ghost,
                index: 0,
            },
            EntityCommand::Reparent {
                entity: ghost,
                new_parent: None,
            },
            EntityCommand::RenameEntity {
                entity: ghost,
                name: "x".into(),
            },
            EntityCommand::DeleteEntity { entity: ghost },
        ] {
            assert!(cmd.apply(&mut m).is_err(), "应失败：{cmd:?}");
        }
        assert_eq!(m.entity(cube).unwrap(), &before);

        // 空名。
        assert!(m
            .apply(&EntityCommand::RenameEntity {
                entity: cube,
                name: "   ".into(),
            })
            .is_err());
        assert!(m
            .apply(&EntityCommand::CreateEntity {
                name: String::new(),
                parent: None,
            })
            .is_err());

        // 环：把父挂到子下。
        m.apply(&EntityCommand::CreateEntity {
            name: "子".into(),
            parent: Some(cube),
        })
        .unwrap();
        let child = m.last_created.unwrap();
        let err = m
            .apply(&EntityCommand::Reparent {
                entity: cube,
                new_parent: Some(child),
            })
            .unwrap_err();
        assert!(err.contains("环"), "实际：{err}");
        assert_eq!(m.entity(cube).unwrap().parent, None);

        // 解绑越界。
        let err = m
            .apply(&EntityCommand::UnbindScript {
                entity: cube,
                index: 7,
            })
            .unwrap_err();
        assert!(err.contains("脚本槽"), "实际：{err}");
    }

    /// K（3D 收口）：层级拖拽改父必须保持**世界变换不变** —— 把子实体拖进
    /// 一个带位移/旋转/缩放的父实体下，改父前后世界位置与朝向一致；再拖回根也一致。
    #[test]
    fn reparent_preserves_world_transform() {
        let mut m = EditorModel::new("s");
        m.apply(&EntityCommand::CreateEntity {
            name: "玩家".into(),
            parent: None,
        })
        .unwrap();
        let player = m.last_created.unwrap();
        m.apply(&EntityCommand::SetTransform {
            entity: player,
            pos: [3.0, 2.0, -1.5],
            yaw: 0.7,
            scale: [2.0, 1.0, 0.5],
        })
        .unwrap();
        m.apply(&EntityCommand::CreateEntity {
            name: "EnemyAI_1".into(),
            parent: None,
        })
        .unwrap();
        let enemy = m.last_created.unwrap();
        m.apply(&EntityCommand::SetTransform {
            entity: enemy,
            pos: [-4.0, 1.25, 6.5],
            yaw: -0.3,
            scale: [1.0, 1.0, 1.0],
        })
        .unwrap();

        let world_before = m.world.world_transform(enemy).unwrap();

        // 拖到 Player 下：世界位姿不变，局部位姿被反解。
        m.apply(&EntityCommand::Reparent {
            entity: enemy,
            new_parent: Some(player),
        })
        .unwrap();
        assert_eq!(m.entity(enemy).unwrap().parent, Some(player));
        let world_after = m.world.world_transform(enemy).unwrap();
        for i in 0..3 {
            assert!(
                (world_before.0[i] - world_after.0[i]).abs() < 1e-4,
                "世界位置必须不变：{:?} vs {:?}",
                world_before.0,
                world_after.0
            );
        }
        assert!(
            (world_before.1 - world_after.1).abs() < 1e-4,
            "世界朝向必须不变：{} vs {}",
            world_before.1,
            world_after.1
        );
        // 局部值确实被改了（不是"没生效"的假通过）。
        assert_ne!(m.entity(enemy).unwrap().transform.pos, [-4.0, 1.25, 6.5]);

        // 再拖回根：世界位姿仍不变。
        m.apply(&EntityCommand::Reparent {
            entity: enemy,
            new_parent: None,
        })
        .unwrap();
        assert_eq!(m.entity(enemy).unwrap().parent, None);
        let world_root = m.world.world_transform(enemy).unwrap();
        for i in 0..3 {
            assert!(
                (world_before.0[i] - world_root.0[i]).abs() < 1e-4,
                "拖回根后世界位置必须不变：{:?} vs {:?}",
                world_before.0,
                world_root.0
            );
        }
        assert!((world_before.1 - world_root.1).abs() < 1e-4);
    }

    /// K：禁止把实体拖到自己或自己的后代下（成环），且失败时不得留下半改状态。
    #[test]
    fn reparent_rejects_cycle_without_mutating() {
        let mut m = EditorModel::new("s");
        m.apply(&EntityCommand::CreateEntity {
            name: "A".into(),
            parent: None,
        })
        .unwrap();
        let a = m.last_created.unwrap();
        m.apply(&EntityCommand::CreateEntity {
            name: "B".into(),
            parent: Some(a),
        })
        .unwrap();
        let b = m.last_created.unwrap();
        m.apply(&EntityCommand::CreateEntity {
            name: "C".into(),
            parent: Some(b),
        })
        .unwrap();
        let c = m.last_created.unwrap();

        let ca = m.entity(c).unwrap().transform.clone();
        let err = m
            .apply(&EntityCommand::Reparent {
                entity: a,
                new_parent: Some(c),
            })
            .unwrap_err();
        assert!(err.contains("后代") || err.contains("环"), "实际：{err}");
        assert_eq!(m.entity(a).unwrap().parent, None);
        assert_eq!(m.entity(c).unwrap().transform.pos, ca.pos);

        // 自己挂自己：明确报错。
        let err = m
            .apply(&EntityCommand::Reparent {
                entity: b,
                new_parent: Some(b),
            })
            .unwrap_err();
        assert!(err.contains("自己"), "实际：{err}");
        assert_eq!(m.entity(b).unwrap().parent, Some(a));
    }

    #[test]
    fn hierarchy_layout_and_hit_test() {
        let mut m = EditorModel::new("s");
        m.apply(&EntityCommand::CreateEntity {
            name: "根".into(),
            parent: None,
        })
        .unwrap();
        let root = m.last_created.unwrap();
        m.apply(&EntityCommand::CreateEntity {
            name: "子".into(),
            parent: Some(root),
        })
        .unwrap();
        let child = m.last_created.unwrap();

        let body = Rect::new(0.0, 0.0, 200.0, 400.0);
        let expanded = HashSet::from([root]);
        let layout = layout_hierarchy(&m, body, &[child], &expanded, 0.0, |s| {
            s.chars().count() as f32 * 7.0
        });
        assert_eq!(layout.rows.len(), 2);
        assert_eq!(layout.rows[0].entity, root);
        assert_eq!(layout.rows[0].depth, 0);
        assert!(layout.rows[0].expandable);
        assert!(layout.rows[0].expanded);
        assert_eq!(layout.rows[1].depth, 1);
        assert!(layout.rows[1].selected);
        // row.x=body.x+2=2；depth1 文本 x = 2 + 35 + 14 = 51。
        assert!((layout.rows[1].text_x - 51.0).abs() < 1e-6);

        let arrow = layout.rows[0].arrow.unwrap();
        assert_eq!(
            hit_hierarchy(&layout, arrow.center()),
            HierHit::ToggleExpand(root)
        );
        let row = layout.rows[1].row;
        assert_eq!(
            hit_hierarchy(&layout, Vec2::new(row.x + 60.0, row.center().y)),
            HierHit::Select(child)
        );

        let collapsed = HashSet::new();
        let layout2 = layout_hierarchy(&m, body, &[], &collapsed, 0.0, |s| {
            s.chars().count() as f32 * 7.0
        });
        assert_eq!(layout2.rows.len(), 1);
        assert!(!layout2.rows[0].expanded);

        assert_eq!(
            hit_hierarchy(&layout, Vec2::new(9999.0, 9999.0)),
            HierHit::Miss
        );
    }

    #[test]
    fn add_menu_disables_unique_components() {
        let mut m = cube_model();
        let cube = m.last_created.unwrap();
        let anchor = Rect::new(10.0, 300.0, 180.0, 24.0);

        let menu = layout_add_menu(&m, anchor, true, None, "", 0.0, 900.0);
        assert_eq!(menu.items.len(), ComponentKind::all().len());
        assert!(menu.items.iter().all(|i| !i.enabled));

        let menu = layout_add_menu(&m, anchor, true, Some(cube), "", 0.0, 900.0);
        let by = |k| menu.items.iter().find(|i| i.kind == k).unwrap();
        assert!(!by(ComponentKind::Transform).enabled);
        assert!(!by(ComponentKind::Mesh).enabled);
        assert!(by(ComponentKind::Camera).enabled);
        assert!(by(ComponentKind::Script).enabled);
        assert!(by(ComponentKind::Transform)
            .disabled_reason
            .as_ref()
            .unwrap()
            .contains("仅一个"));

        let cam_rect = by(ComponentKind::Camera).rect;
        assert_eq!(
            hit_add_menu(&menu, cam_rect.center()),
            Some(ComponentKind::Camera)
        );
        let tr_rect = by(ComponentKind::Transform).rect;
        assert_eq!(hit_add_menu(&menu, tr_rect.center()), None);

        let closed = layout_add_menu(&m, anchor, false, Some(cube), "", 0.0, 900.0);
        assert_eq!(hit_add_menu(&closed, anchor.center()), None);
    }

    #[test]
    fn prefab_save_instantiate_undo_and_reload() {
        let mut m = cube_model();
        let cube = m.last_created.unwrap();
        m.apply(&EntityCommand::AddComponent {
            entity: cube,
            kind: ComponentKind::Light,
        })
        .unwrap();
        m.apply(&EntityCommand::SetComponentProp {
            entity: cube,
            kind: ComponentKind::Light,
            index: 0,
            field: "intensity".into(),
            value: FieldValue::F32(2.25),
        })
        .unwrap();
        m.apply(&EntityCommand::AddComponent {
            entity: cube,
            kind: ComponentKind::Ui,
        })
        .unwrap();

        let dir = std::env::temp_dir().join(format!(
            "becf-prefab-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let prefab_path = dir.join("cube.prefab");
        m.save_prefab_to(&prefab_path, cube).unwrap();

        let prefab = EditorModel::prefab_from_file(&prefab_path).unwrap();
        assert_eq!(prefab.nodes.len(), 1);
        assert_eq!(prefab.nodes[0].components.len(), 4); // Transform/Mesh/Light/Ui

        // 命令层实例化 → undo → redo。
        let mut hist = CommandHistory::new();
        hist.execute(
            &mut m,
            EntityCommand::InstantiatePrefab {
                prefab: prefab.clone(),
                parent: Some(cube),
            },
        )
        .unwrap();
        assert_eq!(m.world.entities.len(), 2, "{:?}", m.world.entities.len());
        let inst = m.last_created.unwrap();
        assert_eq!(m.entity(inst).unwrap().parent, Some(cube));
        assert_eq!(m.entity(inst).unwrap().lights[0].intensity, 2.25);
        assert!(hist.undo(&mut m));
        assert_eq!(m.world.entities.len(), 1);
        assert!(hist.redo(&mut m));
        assert_eq!(m.world.entities.len(), 2);

        // 模板文件重读后仍可实例化（同一进程；跨进程往返见 becf-engine
        // 的 `prefab_roundtrip` 与 scene::d1_tests）。
        let again = EditorModel::prefab_from_file(&prefab_path).unwrap();
        assert_eq!(again, prefab);
        let new_root = m.instantiate_prefab(&again, None).unwrap();
        assert_eq!(m.world.entities.len(), 3);
        assert_eq!(m.entity(new_root).unwrap().lights[0].intensity, 2.25);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_menu_and_inspector_are_registry_driven_for_new_kinds() {
        let mut m = cube_model();
        let cube = m.last_created.unwrap();
        let anchor = Rect::new(10.0, 300.0, 180.0, 24.0);

        // 六种新组件都能从同一个下拉里加（菜单项来自注册表）。
        let menu = layout_add_menu(&m, anchor, true, Some(cube), "", 0.0, 900.0);
        for k in [
            ComponentKind::Light,
            ComponentKind::Ui,
            ComponentKind::Collider,
            ComponentKind::Audio,
            ComponentKind::Terrain,
            ComponentKind::Particle,
        ] {
            assert!(
                menu.items.iter().any(|i| i.kind == k && i.enabled),
                "{k:?} 应可选"
            );
        }

        m.apply(&EntityCommand::AddComponent {
            entity: cube,
            kind: ComponentKind::Ui,
        })
        .unwrap();
        m.apply(&EntityCommand::AddComponent {
            entity: cube,
            kind: ComponentKind::Light,
        })
        .unwrap();
        m.apply(&EntityCommand::AddComponent {
            entity: cube,
            kind: ComponentKind::Light,
        })
        .unwrap();

        // 唯一组件加过就禁用；多实例组件仍可用。
        let menu = layout_add_menu(&m, anchor, true, Some(cube), "", 0.0, 900.0);
        let by = |k| menu.items.iter().find(|i| i.kind == k).unwrap();
        assert!(!by(ComponentKind::Ui).enabled);
        assert!(by(ComponentKind::Light).enabled);
        assert!(by(ComponentKind::Light)
            .disabled_reason
            .is_none());

        // 检查器行 = 注册表顺序（Transform → Mesh → Light ×2 → Ui）。
        let (rows, _) =
            layout_component_rows(&m, cube, 8.0, 100.0, 200.0, |s| s.len() as f32 * 6.0)
                .unwrap();
        let kinds: Vec<ComponentKind> = rows.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ComponentKind::Transform,
                ComponentKind::Mesh,
                ComponentKind::Light,
                ComponentKind::Light,
                ComponentKind::Ui,
            ]
        );
        assert_eq!(rows[3].comp, CompRef::Light(1));
        assert_eq!(rows[4].comp, CompRef::Ui(0));

        // 通用 set_prop 可撤销：改光强 → undo 还原。
        let mut hist = CommandHistory::new();
        hist.execute(
            &mut m,
            EntityCommand::SetComponentProp {
                entity: cube,
                kind: ComponentKind::Light,
                index: 1,
                field: "intensity".into(),
                value: FieldValue::F32(3.5),
            },
        )
        .unwrap();
        assert_eq!(m.entity(cube).unwrap().lights[1].intensity, 3.5);
        assert!(hist.undo(&mut m));
        assert_eq!(m.entity(cube).unwrap().lights[1].intensity, 1.0);

        // 越界/类型错误原子失败，不改任何字段。
        let before = m.entity(cube).unwrap().clone();
        assert!(m
            .apply(&EntityCommand::SetComponentProp {
                entity: cube,
                kind: ComponentKind::Light,
                index: 9,
                field: "intensity".into(),
                value: FieldValue::F32(1.0),
            })
            .is_err());
        assert!(m
            .apply(&EntityCommand::SetComponentProp {
                entity: cube,
                kind: ComponentKind::Light,
                index: 0,
                field: "intensity".into(),
                value: FieldValue::Text("亮".into()),
            })
            .is_err());
        assert_eq!(m.entity(cube).unwrap(), &before);
    }

    #[test]
    fn component_actions_and_script_unbind_index() {
        let mut m = cube_model();
        let cube = m.last_created.unwrap();
        m.apply(&EntityCommand::BindScript {
            entity: cube,
            path: "a.becf".into(),
            event: "start".into(),
        })
        .unwrap();
        m.apply(&EntityCommand::AddComponent {
            entity: cube,
            kind: ComponentKind::Camera,
        })
        .unwrap();

        let (rows, _next) =
            layout_component_rows(&m, cube, 8.0, 100.0, 200.0, |s| s.len() as f32 * 6.0)
                .unwrap();
        // Transform / Camera / Mesh / Script 共 4 行（分组顺序）。
        assert_eq!(rows.len(), 4);
        let script_row = rows
            .iter()
            .find(|r| r.kind == ComponentKind::Script)
            .unwrap();
        assert_eq!(script_row.comp, CompRef::Script(0));
        let (ri, action) = hit_component_action(&rows, script_row.remove.center()).unwrap();
        assert_eq!(ri, rows.len() - 1);
        assert_eq!(action, ComponentAction::Remove(CompRef::Script(0)));

        let cam_row = rows
            .iter()
            .find(|r| r.kind == ComponentKind::Camera)
            .unwrap();
        let (_, action) =
            hit_component_action(&rows, cam_row.main_toggle.unwrap().center()).unwrap();
        assert_eq!(action, ComponentAction::SetMainCamera(0));

        m.apply(&EntityCommand::UnbindScript {
            entity: cube,
            index: 0,
        })
        .unwrap();
        assert_eq!(m.entity(cube).unwrap().scripts.len(), 0);
        assert_eq!(m.entity(cube).unwrap().cameras.len(), 1);
    }

    #[test]
    fn undo_restores_before_command() {
        let mut m = EditorModel::new("s");
        let mut hist = CommandHistory::new();
        assert!(!hist.can_undo());

        hist.execute(
            &mut m,
            EntityCommand::CreateEntity {
                name: "A".into(),
                parent: None,
            },
        )
        .unwrap();
        let a = m.last_created.unwrap();
        assert_eq!(m.world.entities.len(), 1);

        hist.execute(
            &mut m,
            EntityCommand::AddComponent {
                entity: a,
                kind: ComponentKind::Camera,
            },
        )
        .unwrap();
        assert_eq!(m.entity(a).unwrap().cameras.len(), 1);

        // 失败命令不进历史、不改状态。
        assert!(hist
            .execute(
                &mut m,
                EntityCommand::AddComponent {
                    entity: a,
                    kind: ComponentKind::Transform,
                }
            )
            .is_err());
        assert!(hist.can_undo());

        assert!(hist.undo(&mut m));
        assert_eq!(m.entity(a).unwrap().cameras.len(), 0);
        assert!(hist.undo(&mut m));
        // 撤销 Create：快照恢复为创建前的空世界。
        assert_eq!(m.world.entities.len(), 0);

        assert!(hist.redo(&mut m));
        assert_eq!(m.world.entities.len(), 1);
        assert_eq!(m.entity(a).unwrap().cameras.len(), 0);
    }

    #[test]
    fn camera_depth_and_mask_steppers() {
        assert_eq!(step_depth(0, StepperDir::Plus), 1);
        assert_eq!(step_depth(-5, StepperDir::Minus), -6);
        assert_eq!(step_depth(i32::MAX, StepperDir::Plus), i32::MAX);
        assert_eq!(toggle_mask_bit(0, 0), 1);
        assert_eq!(toggle_mask_bit(1, 0), 0);
        assert_eq!(toggle_mask_bit(u32::MAX, 31), u32::MAX ^ (1 << 31));
        assert_eq!(toggle_mask_bit(0, 32), 0);

        let s = StepperLayout::new(10.0, 20.0, 160.0, 60.0);
        assert_eq!(s.hit(s.plus.center()), Some(StepperDir::Plus));
        assert_eq!(s.hit(s.minus.center()), Some(StepperDir::Minus));
        assert_eq!(s.hit(Vec2::new(100.0, 100.0)), None);
    }

    fn stub_save(_w: &EntityWorld, _p: &std::path::Path) -> Result<(), String> {
        Ok(())
    }

    fn stub_load(_p: &std::path::Path) -> Result<EntityWorld, String> {
        let mut w = EntityWorld::new("loaded");
        w.insert("__editor_3", "X", EntityKind::Group);
        Ok(w)
    }

    #[test]
    fn save_load_hooks_record_path_and_sync_editor_seq() {
        let mut m = EditorModel::new("e");
        // 未注入宿主 IO 时明确报错，而不是静默成功。
        assert!(m.save_scene().is_err());
        assert!(m.load_scene_from("x.scene").is_err());

        m.set_scene_io(stub_save, stub_load);
        let p = m.save_scene_to("C:/tmp/x.scene").unwrap();
        assert_eq!(p, std::path::PathBuf::from("C:/tmp/x.scene"));
        assert_eq!(
            m.scene_path.as_deref(),
            Some(std::path::Path::new("C:/tmp/x.scene"))
        );

        // 无显式路径时用默认相对路径（stub 不触盘）。
        let mut m2 = EditorModel::new("e");
        m2.set_scene_io(stub_save, stub_load);
        let default = m2.save_scene().unwrap();
        assert!(default.to_string_lossy().replace('\\', "/").ends_with(
            "crates/becf-engine/assets/scenes/editor.scene"
        ));

        // 读盘重建世界，并把新建序号对齐到已加载的 __editor_3。
        m.load_scene_from("C:/tmp/x.scene").unwrap();
        assert_eq!(m.world.scene_name, "loaded");
        assert_eq!(m.editor_seq, 3);
        assert!(m.last_created.is_none());
    }

    #[test]
    fn inspector_layout_enabled_checkbox_and_field_rows() {
        let mut m = cube_model();
        let cube = m.last_created.unwrap();
        m.apply(&EntityCommand::AddComponent {
            entity: cube,
            kind: ComponentKind::Camera,
        })
        .unwrap();

        let lay = layout_inspector(&m, cube, 8.0, 100.0, 200.0, |s| s.len() as f32 * 6.0).unwrap();
        let cam = lay
            .cards
            .iter()
            .find(|c| c.kind == ComponentKind::Camera)
            .unwrap();
        // schema 声明 enabled：卡片头有勾选框，字段体不重复 enabled 行。
        assert!(cam.enabled.is_some());
        assert!(cam.enabled_rect.is_some());
        assert!(cam.fields.iter().all(|f| f.field != "enabled"));

        let tr = lay
            .cards
            .iter()
            .find(|c| c.kind == ComponentKind::Transform)
            .unwrap();
        // Transform 固有组件，不可禁用（Unity 同义）。
        assert!(tr.enabled.is_none());
        assert!(tr.enabled_rect.is_none());

        let hit = hit_inspector(&lay, cam.enabled_rect.unwrap().center());
        assert_eq!(
            hit,
            Some(InspectorHit::ToggleEnabled(CompRef::Camera(0)))
        );

        // 字段行命中分流：布尔勾选 / 枚举下拉 / 数值框 / 向量分量。
        let f = |kind: ComponentKind, field: &'static str| {
            lay.cards
                .iter()
                .find(|c| c.kind == kind)
                .and_then(|c| c.fields.iter().find(|f| f.field == field))
                .unwrap()
        };
        let enabled_like = f(ComponentKind::Camera, "main");
        assert_eq!(
            hit_inspector(&lay, enabled_like.boxes[0].center()),
            Some(InspectorHit::ToggleFieldBool(CompRef::Camera(0), "main"))
        );
    }

    #[test]
    fn inspector_field_draft_valid_invalid_undo_and_enabled_writeback() {
        let mut m = cube_model();
        let cube = m.last_created.unwrap();
        m.apply(&EntityCommand::AddComponent {
            entity: cube,
            kind: ComponentKind::Camera,
        })
        .unwrap();

        let e = m.entity(cube).unwrap();
        let before_fov = component::get_field(e, ComponentKind::Camera, 0, "fov").unwrap();
        let before_enabled = component::get_field(e, ComponentKind::Camera, 0, "enabled").unwrap();

        // enabled 写回：命令经 schema 校验，撤销可还原。
        let mut hist = CommandHistory::new();
        hist.execute(
            &mut m,
            EntityCommand::SetComponentProp {
                entity: cube,
                kind: ComponentKind::Camera,
                index: 0,
                field: "enabled".into(),
                value: FieldValue::Bool(false),
            },
        )
        .unwrap();
        assert_eq!(
            component::get_field(m.entity(cube).unwrap(), ComponentKind::Camera, 0, "enabled"),
            Some(FieldValue::Bool(false))
        );
        assert!(hist.undo(&mut m));
        assert_eq!(
            component::get_field(m.entity(cube).unwrap(), ComponentKind::Camera, 0, "enabled"),
            Some(before_enabled.clone())
        );

        // 字段草稿：非法解析不产生命令、不写实体。
        let bad = FieldDraft::new(
            cube,
            CompRef::Camera(0),
            "fov",
            0,
            "not-a-number".into(),
        );
        assert!(bad.commit_command(None).is_err());

        // 类型错误命令原子失败，世界保持原状。
        let before = m.entity(cube).unwrap().clone();
        assert!(m
            .apply(&EntityCommand::SetComponentProp {
                entity: cube,
                kind: ComponentKind::Camera,
                index: 0,
                field: "fov".into(),
                value: FieldValue::Text("x".into()),
            })
            .is_err());
        assert_eq!(m.entity(cube).unwrap(), &before);

        // 合法草稿 → 命令 → 撤销还原。
        let good = FieldDraft::new(cube, CompRef::Camera(0), "fov", 0, "60".into());
        let cmd = good.commit_command(None).unwrap();
        hist.execute(&mut m, cmd).unwrap();
        match component::get_field(m.entity(cube).unwrap(), ComponentKind::Camera, 0, "fov") {
            Some(FieldValue::F32(v)) => assert!((v - 60.0).abs() < 1e-3, "实际 {v}"),
            other => panic!("fov 应为 F32，实际 {other:?}"),
        }
        assert!(hist.undo(&mut m));
        assert_eq!(
            component::get_field(m.entity(cube).unwrap(), ComponentKind::Camera, 0, "fov"),
            Some(before_fov.clone())
        );

        // 向量分量草稿只改目标分量，其余分量原样保留。
        let cur =
            component::get_field(m.entity(cube).unwrap(), ComponentKind::Transform, 0, "pos");
        let vd = FieldDraft::new(cube, CompRef::Transform, "pos", 1, "2.5".into());
        let cmd = vd.commit_command(cur.as_ref()).unwrap();
        m.apply(&cmd).unwrap();
        match component::get_field(
            m.entity(cube).unwrap(),
            ComponentKind::Transform,
            0,
            "pos",
        ) {
            Some(FieldValue::Vec3(a)) => {
                assert!((a[1] - 2.5).abs() < 1e-6);
                assert!(a[0].is_finite());
                assert!(a[2].is_finite());
            }
            other => panic!("position 不是 Vec3: {other:?}"),
        }
    }

    #[test]
    fn rename_conflict_rejected_and_esc_cancel_does_not_write() {
        let mut m = EditorModel::new("s");
        m.apply(&EntityCommand::CreateEntity {
            name: "甲".into(),
            parent: None,
        })
        .unwrap();
        let a = m.last_created.unwrap();
        m.apply(&EntityCommand::CreateEntity {
            name: "乙".into(),
            parent: None,
        })
        .unwrap();
        let b = m.last_created.unwrap();

        // Esc 取消：草稿直接丢弃，不产生命令、不写实体。
        let draft = RenameDraft::begin(b, "乙");
        let canceled = RenameDraft {
            draft: "改名中".into(),
            ..draft
        };
        canceled.cancel();
        assert_eq!(m.entity(b).unwrap().name, "乙");

        // 空名命令层校验拒绝。
        let empty = RenameDraft {
            draft: "   ".into(),
            entity: b,
        };
        assert!(empty.into_command().is_err());

        // 重名冲突：命令校验拒绝，两个实体名都不变。
        let conflict = RenameDraft {
            draft: "甲".into(),
            entity: b,
        }
        .into_command()
        .unwrap();
        let err = m.apply(&conflict).unwrap_err();
        assert!(err.contains("同名"), "{err}");
        assert_eq!(m.entity(b).unwrap().name, "乙");
        assert_eq!(m.entity(a).unwrap().name, "甲");

        // 合法重命名进撤销历史，undo 还原原名。
        let mut hist = CommandHistory::new();
        let ok = RenameDraft {
            draft: "丙".into(),
            entity: b,
        }
        .into_command()
        .unwrap();
        hist.execute(&mut m, ok).unwrap();
        assert_eq!(m.entity(b).unwrap().name, "丙");
        assert!(hist.undo(&mut m));
        assert_eq!(m.entity(b).unwrap().name, "乙");
    }

    #[test]
    fn add_menu_search_filter_and_group_headers() {
        let m = cube_model();
        let cube = m.last_created.unwrap();
        let anchor = Rect::new(10.0, 300.0, 180.0, 24.0);

        let all = layout_add_menu(&m, anchor, true, Some(cube), "", 0.0, 900.0);
        assert!(!all.headers.is_empty());
        assert_eq!(all.items.len(), ComponentKind::all().len());

        let searched = layout_add_menu(&m, anchor, true, Some(cube), "camera", 0.0, 900.0);
        assert_eq!(searched.items.len(), 1);
        assert_eq!(searched.items[0].kind, ComponentKind::Camera);
        assert!(searched
            .headers
            .iter()
            .any(|h| h.label == component::component_group(ComponentKind::Camera)));

        // 无匹配时菜单为空，但搜索框矩形仍在。
        let empty = layout_add_menu(&m, anchor, true, Some(cube), "没有这种组件", 0.0, 900.0);
        assert!(empty.items.is_empty());
        assert!(empty.search.w > 0.0);
    }

    #[test]
    fn hierarchy_scroll_reaches_last_row_of_100() {
        let mut m = EditorModel::new("big_scene");
        for i in 0..100 {
            m.apply(&EntityCommand::CreateEntity {
                name: format!("E{i:02}"),
                parent: None,
            })
            .unwrap();
        }
        let body = Rect::new(0.0, 0.0, 260.0, 200.0);
        let empty = HashSet::new();
        let top = layout_hierarchy(&m, body, &[], &empty, 0.0, |s| s.len() as f32);
        assert!(
            top.content_h > body.h,
            "100 行({}) 应高于可视区({})",
            top.content_h,
            body.h
        );
        assert!(!top.rows.is_empty());

        // 滚到底：最后一行落在可视区内且能选中。
        let max_scroll = (top.content_h - body.h).max(0.0);
        let bottom = layout_hierarchy(&m, body, &[], &empty, max_scroll, |s| s.len() as f32);
        let last = bottom.rows.last().cloned().expect("底端应有行");
        assert!(
            body.contains(last.row.center()),
            "滚到底后最后一行在可视区外: {:?}",
            last.row
        );
        assert_eq!(
            hit_hierarchy(&bottom, last.row.center()),
            HierHit::Select(last.entity)
        );
        // 第 100 行（末行）确实出现在底端视图里（显示名带 scene_id 后缀）。
        assert!(last.name.starts_with("E99"), "末行应是 E99，实为 {}", last.name);

        // 面板外一律不命中（滚动后的行矩形不许被点到）。
        assert_eq!(
            hit_hierarchy(&bottom, Vec2::new(120.0, -40.0)),
            HierHit::Miss
        );
    }

    #[test]
    fn add_menu_scroll_reaches_last_group_and_clamps_height() {
        let m = cube_model();
        let cube = m.last_created.unwrap();
        // 锚点放在贴近窗口底部的位置：可用高度很小，必须 clamp 面板高度。
        let anchor = Rect::new(10.0, 700.0, 200.0, 24.0);
        let top = layout_add_menu(&m, anchor, true, Some(cube), "", 0.0, 900.0);
        let avail = 900.0 - top.panel.y - 8.0;
        assert!(
            top.panel.h <= avail + 0.01,
            "面板高度未 clamp: h={} avail={avail}",
            top.panel.h
        );
        assert!(
            top.content_h > top.panel.h,
            "内容({}) 应高于可视({})，否则测不出滚动",
            top.content_h,
            top.panel.h
        );

        // 滚到底：最后一项必须落在面板内且能被 hit_add_menu 命中。
        let max_scroll = (top.content_h - top.panel.h).max(0.0);
        let bottom = layout_add_menu(&m, anchor, true, Some(cube), "", max_scroll, 900.0);
        assert_eq!(bottom.scroll, max_scroll, "滚动应夹紧到 content_h − view_h");
        // 取最后一条**可用**项（Transform 之类每实体唯一、已存在则 disabled，不算可点目标）。
        let last = bottom
            .items
            .iter()
            .filter(|i| i.enabled)
            .next_back()
            .cloned()
            .expect("至少一个可用组件项");
        assert!(
            bottom.panel.contains(last.rect.center()),
            "滚到底后最后一项仍在面板外: {:?} panel={:?}",
            last.rect,
            bottom.panel
        );
        assert_eq!(hit_add_menu(&bottom, last.rect.center()), Some(last.kind));

        // 顶部时第一条可用项也在面板内（回归：旧实现顶出屏幕外点不到）。
        let first = top
            .items
            .iter()
            .find(|i| i.enabled)
            .cloned()
            .expect("至少一个可用组件项");
        assert!(top.panel.contains(first.rect.center()));
        assert_eq!(hit_add_menu(&top, first.rect.center()), Some(first.kind));

        // 面板外的坐标绝不能命中任何项（裁剪后的行不许被点）。
        let outside = Vec2::new(last.rect.center().x, bottom.panel.bottom() + 40.0);
        assert_eq!(hit_add_menu(&bottom, outside), None);
    }
}


