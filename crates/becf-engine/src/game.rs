//! 游戏与引擎之间的接口约定。mainstream.dll 负责实现，编辑器只认这套抽象。

use becf_core::color::Color;
use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Mat4, Rect, Vec2, Vec3};
use becf_core::text::FontSet;

use crate::input::Input;

/// 编辑器大纲里的一行
#[derive(Clone, Debug)]
pub struct HierRow {
    pub name: String,
    pub tint: Color,
    pub depth: i32,
    pub expandable: bool,
    pub kind: ItemKind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ItemKind {
    Root,
    Group,
    Mesh,
    Sprite,
    Light,
    Camera,
    Trigger,
    Dialogue,
    Interact,
    Sample,
    Wall,
    Base,
    Script,
    Other,
}

/// 检查器里的一行属性
#[derive(Clone, Debug)]
pub struct PropRowDef {
    pub group: String,
    pub label: String,
    pub value: String,
}

/// 这一帧"世界由谁画"的**显式枚举**（2026-12-14 P0，Unity 语义收口）。
///
/// 旧实现让宿主靠 `FrameCtx::editor_view.is_some()` 猜这一帧属于 Scene 还是 Game，
/// 于是"Play + Scene → 游戏后台继续跑又看不见"、"Edit + Game 无世界可画"、
/// "HUD 画到 Scene 上"三件事全缠在一起。现在由引擎在帧首判定一次并显式下发：
///
/// * [`WorldSource::Scene`]   —— 编辑器相机画编辑世界（Edit / Play 都可停在 Scene），
///   **不画 HUD**、不吃游戏输入；
/// * [`WorldSource::Game`]    —— Play 中的游戏画面：运行时世界 + 场景主相机 + HUD，
///   游戏输入归游戏；
/// * [`WorldSource::Preview`] —— Edit 态的 Game 视图：编辑世界 + 场景主相机 + HUD，
///   脚本不 tick、物理不步进（Unity 的预览语义）；
/// * [`WorldSource::Host`]    —— 非编辑器（独立游戏 / release-only 包）由宿主播主画面。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorldSource {
    Scene,
    Game,
    Preview,
    Host,
}

impl WorldSource {
    /// 本帧是否由**游戏**画面占屏（Play+Game 或 Edit 预览）。
    pub fn is_game(&self) -> bool {
        matches!(self, Self::Game | Self::Preview)
    }

    /// 本帧是否画世界 UI（Canvas/HUD）。Unity：只有 Game 视图有 HUD。
    pub fn draws_world_ui(&self) -> bool {
        self.is_game()
    }

    /// 本帧是否推进模拟（只有真 Play 才跑脚本/物理）。
    pub fn steps_simulation(&self) -> bool {
        matches!(self, Self::Game)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Scene => "scene",
            Self::Game => "game",
            Self::Preview => "preview",
            Self::Host => "host",
        }
    }
}

/// 编辑器视口的真实 3D 相机描述（由宿主填充；引擎据此做屏幕射线反投影与 AABB 投影）。
///
/// 坐标系与 `becf_core::math` 一致（右手、Y 上、深度 [-1,1]）。`aspect` 由视口矩形
/// 宽高比在引擎侧计算，宿主只需给眼点/目标/上方向/垂直视场角。
#[derive(Clone, Copy, Debug)]
pub struct EditorCamera {
    pub eye: Vec3,
    pub target: Vec3,
    pub up: Vec3,
    /// 垂直视场角（弧度）。
    pub fov_y: f32,
    /// 正交半高（世界单位）。`Some(h)` = 2D 正交视图，此时 `fov_y` 不参与投影。
    ///
    /// 2D 项目的 Scene 视图只有正交相机：投影、拾取射线、AABB 投影必须共用这一个
    /// 字段，避免"画是正交、点是透视"的错位。
    pub ortho_half_h: Option<f32>,
}

impl EditorCamera {
    /// 透视相机（3D 自由视图，编辑器默认）。
    pub fn perspective(eye: Vec3, target: Vec3, up: Vec3, fov_y: f32) -> Self {
        Self {
            eye,
            target,
            up,
            fov_y,
            ortho_half_h: None,
        }
    }

    /// 正交相机（2D 视图）：宽由视口宽高比推导。
    pub fn orthographic(eye: Vec3, target: Vec3, up: Vec3, ortho_half_h: f32) -> Self {
        Self {
            eye,
            target,
            up,
            fov_y: 60.0_f32.to_radians(),
            ortho_half_h: Some(ortho_half_h.max(1e-3)),
        }
    }

    pub fn is_ortho(&self) -> bool {
        matches!(self.ortho_half_h, Some(h) if h > 0.0)
    }

    /// 视口宽高比对应的正交半宽。
    pub fn ortho_half_w(&self, aspect: f32) -> f32 {
        self.ortho_half_h.unwrap_or(0.0) * aspect.max(1e-4)
    }

    /// 转成抓帧报告 `camera` 字段口径：`[eye.x, eye.y, eye.z, target.x, target.y, target.z]`，
    /// 与 `capture::parse_camera`（CLI/env）顺序一致。2D 视图下 eye 在 +Z 侧、target 为原点。
    pub fn to_capture_array(&self) -> [f32; 6] {
        [
            self.eye.x,
            self.eye.y,
            self.eye.z,
            self.target.x,
            self.target.y,
            self.target.z,
        ]
    }
}

/// 视口相机语义（Unity Scene 视图）：两台相机、两套状态，互不混用。
///
/// - [`ViewportCamera::Editor`]：Edit 态场景视图唯一相机，由引擎
///   `EditorCamController` 驱动，按场景路径各存一份位姿；Play 期间冻结。
/// - [`ViewportCamera::Game`]：场景 Camera 实体 / 玩家 rig；只有 Play 时视口绑定它。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewportCamera {
    Editor,
    Game,
}

/// Editor 相机持久化位姿（四字段；速度/聚焦请求等瞬态不入库）。
///
/// 字段语义：`pos` 眼点；`yaw/pitch` 朝向（弧度，pitch 钳 ±89°）；
/// `pivot` 轨道/聚焦中心（Alt 旋转与滚轮 dolly 的参考点）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EditorPose {
    pub pos: [f32; 3],
    pub yaw: f32,
    pub pitch: f32,
    pub pivot: [f32; 3],
}

impl EditorPose {
    pub fn new(pos: [f32; 3], yaw: f32, pitch: f32, pivot: [f32; 3]) -> Self {
        Self {
            pos,
            yaw,
            pitch,
            pivot,
        }
    }

    /// 逐字段最大绝对差（验收 JSON diff 用）。
    pub fn max_abs_diff(&self, other: &EditorPose) -> f32 {
        let mut m = 0.0f32;
        for i in 0..3 {
            m = m.max((self.pos[i] - other.pos[i]).abs());
            m = m.max((self.pivot[i] - other.pivot[i]).abs());
        }
        m = m.max((self.yaw - other.yaw).abs());
        m = m.max((self.pitch - other.pitch).abs());
        m
    }

    pub fn to_json(&self) -> String {
        format!(
            r#"{{"pos":[{:.6},{:.6},{:.6}],"yaw":{:.6},"pitch":{:.6},"pivot":[{:.6},{:.6},{:.6}]}}"#,
            self.pos[0],
            self.pos[1],
            self.pos[2],
            self.yaw,
            self.pitch,
            self.pivot[0],
            self.pivot[1],
            self.pivot[2],
        )
    }
}

pub struct FrameCtx<'a> {
    pub dt: f32,
    pub time: f32,
    pub frame: u64,
    pub input: &'a Input,
    pub fb: &'a mut Framebuffer,
    pub font: &'a mut FontSet,
    /// 游戏可视区域（编辑器里是场景视图，游戏模式下是全屏）
    pub rect: Rect,
    pub playing: bool,
    pub paused: bool,
    /// 编辑器 Edit 态：不推进模拟，角色停在 bind pose（t=0）。
    /// 与 `paused` 分开——暂停要冻结在当前帧，Edit 态要回到 t=0。
    pub editor: bool,
    /// B21：编辑器正在拖 gizmo；宿主相机不得把同一左键手势当成环绕拖拽。
    pub editor_gizmo_drag: bool,
    /// 本帧世界由谁画（显式枚举，取代 `editor_view.is_some()` 推断）。
    pub world_source: WorldSource,
    /// 本帧编辑器视口相机覆盖。
    ///
    /// 由引擎 `EditorCamController` 计算后注入：Edit 态恒为 `Some`；Play 态只有
    /// 停在 Scene 标签时才为 `Some`（Scene 用编辑器相机看编辑世界）。Play + Game
    /// 标签恒为 `None`，视口走 Game 相机，禁止拿 Editor 相机顶替。
    pub editor_view: Option<EditorCamera>,
    /// 编辑器相机 near/far（宿主可按场景覆盖；默认 0.1/1000）。
    pub editor_near_far: (f32, f32),
    /// 游戏请求退出运行模式（回到编辑器）。由 App 在 update 之后读取。
    pub request_exit: bool,
    /// 游戏请求解除暂停（暂停卡片里的"继续游戏"）。由 App 读取。
    pub request_resume: bool,
    /// 游戏请求进入结算覆盖层。由 App 读取；结算数据仍由游戏侧提供。
    pub request_settlement: bool,
}

impl<'a> FrameCtx<'a> {
    pub fn view_center(&self) -> Vec2 {
        self.rect.center()
    }
}

/// 引擎自带的**空白游戏**：仓库不内置任何玩法内容时，宿主用它占位。
///
/// 引擎仓库只交付本体，项目内容由用户项目目录提供。
/// 没有项目内容时，项目中心与编辑器仍要能启动，因此由引擎提供一个零逻辑占位实现；
/// 视口保持引擎清屏色，编辑器 chrome 照常绘制。
#[derive(Default)]
pub struct EmptyGame;

impl EmptyGame {
    pub fn new() -> Self {
        Self
    }
}

impl Game for EmptyGame {
    fn title(&self) -> &str {
        "becf 引擎"
    }

    fn scene_name(&self) -> String {
        "Empty".into()
    }

    fn update(&mut self, _ctx: &mut FrameCtx) {}
}

pub trait Game {
    fn title(&self) -> &str {
        "becf"
    }

    fn scene_name(&self) -> String {
        "Scene".into()
    }

    /// 逻辑与绘制（小游戏逻辑量小，合并更直接）
    fn update(&mut self, ctx: &mut FrameCtx);

    /// 正式版（`game-only`）的 **3D 世界绘制接缝**（2026-12-13 新增）。
    ///
    /// 调用时机：sky pass 之后、HUD overlay 之前，直接画进主帧缓冲（GPU 三角
    /// 走已挂载的 raster，CPU 诊断后端写软光栅）。在此之前 game-only 只有
    /// `update` 一个口，而 `update` 跑在 HUD overlay 层里——3D 三角画进去不会
    /// 参与合成（实测：正式包里 HUD/天空正常、模型全消失）。
    ///
    /// 编辑器（`app.rs`）路径不调用本钩子：那边宿主在 `update` 里自己画。
    fn draw_world_3d(
        &mut self,
        _fb: &mut becf_core::framebuffer::Framebuffer,
        _rect: becf_core::math::Rect,
        _camera: Option<&EditorCamera>,
    ) {
    }

    /// 正式版宿主帧首预测：本帧世界是否走 **GPU 场景通道**（`try_gpu_scene`：
    /// 有 Mesh 的世界 / 挂了 Sky·Water·ProceduralMesh 的 FX 场景）。
    /// `play.rs` 据此跳过自己的天空 pass（GPU 通道自带天空）、关掉 framebuffer 直显
    /// 契约（否则世界回读后的 CPU 像素写入会被丢弃），并改走整帧纹理 swap 上屏。
    /// 默认 `false` = 维持原有软光栅/天空行为。
    fn host_gpu_scene_frame(&self) -> bool {
        false
    }

    /// 上一帧 `draw_world_3d` 是否真的由 GPU 场景通道接管出图（`EditorSceneRenderer::gpu_active`）。
    fn gpu_scene_active(&self) -> bool {
        false
    }

    fn reset(&mut self) {}

    /// 编辑器大纲数据
    fn hierarchy(&self) -> Vec<HierRow> {
        Vec::new()
    }

    /// 编辑器检查器数据（选中对象）
    fn inspect(&self, sel: usize) -> Vec<PropRowDef> {
        let _ = sel;
        Vec::new()
    }

    /// 状态栏文案
    fn status(&self) -> String {
        String::new()
    }

    /// 是否支持 3D 视图
    fn supports_3d(&self) -> bool {
        false
    }

    fn set_3d(&mut self, _on: bool) {}

    /// 编辑器写入“脚本槽”前的能力校验。Err(消息) 表示拒绝写入（如 Lua 绑 3D）。
    /// 默认放行；游戏实现应复用加载期同一套规则（docs/port/00 第 10 节）。
    fn validate_script_binding(&self, _sel: usize, _path: &str) -> Result<(), String> {
        Ok(())
    }

    /// 编辑器模式下的阻塞性错误（如脚本绑定校验失败、配置解析失败）。
    /// 编辑器在“进入运行”前读取；非空时弹错误面板并阻止进入播放。
    /// 默认无错误。engine 侧接入点：`EngineGame::load_errors`（game.rs:1334-1350 已在游戏内绘制）。
    fn editor_errors(&self) -> Vec<String> {
        Vec::new()
    }

    /// 视口左键拾取：返回命中的大纲节点下标；未实现/未命中返回 None。
    /// 注意：默认 None 表示“宿主未提供 3D 拾取”，编辑器不得伪造包围盒。
    fn editor_pick(&self, _viewport: Rect, _point: Vec2) -> Option<usize> {
        None
    }

    /// 选中节点在视口中的屏幕包围盒（用于高亮框）；未实现返回 None。
    /// 若宿主未实现，编辑器会在提供 [`Game::editor_camera`] 与
    /// [`Game::node_world_aabb`] 时用 AABB 八角投影兜底。
    fn selection_screen_rect(&self, _sel: usize, _viewport: Rect) -> Option<Rect> {
        None
    }

    /// 选中实体的**模型剪影/描边** GPU 回调（主线渲染器提供，2026-12-12 新增接缝）。
    ///
    /// 编辑器只负责在“选中且开关打开（`BECF_EDITOR_SILHOUETTE=1`）且处于 Edit 态”时，
    /// 把实体 id、视口矩形与当前编辑器相机交给宿主；真正的轮廓必须由宿主走 GPU pass
    /// （模板/背面描边/后处理等）绘制。**编辑器禁止用 CPU 逐像素扫描来冒充模型轮廓**。
    ///
    /// 返回 `true` 表示宿主已完成剪影绘制；返回 `false`（默认）表示宿主尚未提供该 API，
    /// 编辑器不做任何 CPU 兜底，只在首次调用时记录一次 GAP。
    ///
    /// 注意：`_entity_id` 是编辑器实体世界（`EditorModel.world`）的 id，与
    /// [`Game::hierarchy`]/[`Game::node_world_aabb`] 的运行时节点下标不是同一空间；
    /// 宿主需自行做实体 id → 可渲染节点的映射。
    fn editor_draw_selection_silhouette(
        &mut self,
        _entity_id: crate::entity::EntityId,
        _viewport: Rect,
        _camera: &EditorCamera,
    ) -> bool {
        false
    }

    /// 编辑器 gizmo 拖动 → 宿主的**运行时真源**回灌（2026-12-12 新增接缝）。
    ///
    /// 背景：`EditorModel.world`（编辑器自己的实体表）与宿主的场景数据是两份拷贝；
    /// gizmo 拖动只改前者时，宿主仍然按旧 `SceneNode.pos` 绘制，于是"箭头能拖、模型不动"。
    ///
    /// 编辑器在 `draw_gizmo_overlay` 每帧把被拖实体交出来：`entity_id` 是编辑器实体 id，
    /// `scene_id` 是 `.scene` 里的字符串 id（两者宿主都要能用），`pos/yaw/scale` 是本帧结果。
    /// 宿主必须把值写进**真正用于渲染与存盘的那份数据**，而不是只改编辑器侧副本。
    ///
    /// 默认空实现 = 宿主无运行时同步需求（行为不变）。
    fn editor_sync_entity_transform(
        &mut self,
        _entity_id: crate::entity::EntityId,
        _scene_id: &str,
        _pos: [f32; 3],
        _yaw: f32,
        _scale: [f32; 3],
    ) {
    }

    /// 编辑器**权威实体世界** → 宿主渲染真源（2026-12-12 新增接缝）。
    ///
    /// 背景：Edit 态编辑器自己用 `EditorModel.world` 打开 `.scene`，而宿主 `Game`
    /// 是另一份数据（进程启动时按默认场景/CLI 建的）。两份不一致时出现：
    /// ① 编辑器打开的场景在宿主里根本不存在 → `[模型绘制] 场景节点=0`、画面空；
    /// ② 两边恰巧都有节点但 id 空间不同 → gizmo 拖动改的是编辑器世界，画面纹丝不动。
    ///
    /// 编辑器每帧（Edit 态）把权威世界交出来；宿主必须把它**转换**成自己的渲染数据
    /// （engine：`Scene::from_entity_world` 重建 `scene.nodes`），**禁止**伪造节点、
    /// 也禁止用大纲预选位代替真实世界。
    ///
    /// 默认空实现 = 宿主不需要该桥接。
    fn editor_sync_entity_world(&mut self, _world: &crate::entity::EntityWorld) {}

    /// 宿主运行时场景节点的**回读**（松手/每帧校验用）：返回 `(pos, yaw)`。
    ///
    /// 编辑器用它把"我写的值"和"宿主渲染真源当前的值"直接比一次，而不是靠截图估读。
    /// 默认 `None` = 宿主未提供回读，编辑器**不得**据此声称一致（只能记 GAP）。
    fn editor_scene_node_transform(&self, _scene_id: &str) -> Option<([f32; 3], f32)> {
        None
    }

    /// 编辑器视口真实相机（用于屏幕射线反投影与 AABB 投影）。默认 None=宿主未提供。
    /// engine 侧由几何/宿主线用 `cam_yaw/cam_pitch/cam_dist/cam_target` 与投影 FOV 填充。
    fn editor_camera(&self) -> Option<EditorCamera> {
        None
    }

    /// Play 态 **Game 相机**只读描述符（场景 Camera 实体 > `cam_fixed` > 玩家 rig > None）。
    ///
    /// 与 [`Game::editor_camera`] 的区别：后者在 Edit 态可能返回 Editor 覆盖相机
    /// （引擎自由相机接管时），拿它当"Play 的 Game 相机证据"会采到 Editor 机位。
    /// 本方法只给 Play 绑定的 Game 相机，用于 Play/Stop 边沿证据。
    /// 默认 None（宿主未实现 = 无 Game 相机）。
    fn game_camera(&mut self) -> Option<EditorCamera> {
        None
    }

    /// [`Game::game_camera`] 的来源标签（`scene_camera` / `player_rig` / `missing`）。
    fn game_camera_source(&self) -> &'static str {
        "unknown"
    }

    /// 编辑器视口相机覆盖：`Some` = 本帧视口用编辑器自由相机绘制；`None` = 宿主
    /// 用自己的相机。默认 `None`（宿主不实现 = 行为不变）。
    ///
    /// 与 [`Game::editor_camera`] 的区别：后者是只读描述符（拾取/gizmo 投影用），
    /// 本方法是"本帧渲染是否采用覆盖机位"的渲染接缝。engine 在 Edit 态把
    /// `FrameCtx.editor_view` 落到内部覆盖字段后由本方法返回。
    fn editor_viewpoint(&self) -> Option<EditorCamera> {
        None
    }

    /// 编辑器相机近/远裁剪面。默认 `(0.1, 1000.0)`；engine 编辑器覆盖返回
    /// `(0.05, 12000.0)`（近 0.05、远 ≥12000，保证 4km 环的远山不被裁掉）。
    fn editor_viewpoint_near_far(&self) -> (f32, f32) {
        (0.1, 1000.0)
    }

    /// 当前场景的稳定路径/标识（per-scene Editor 位姿的 key）。默认用
    /// [`Game::scene_name`]；宿主若持有真实场景文件路径应覆盖本方法。
    fn scene_path_key(&self) -> Option<String> {
        None
    }

    /// 运行时相机查询（供编辑器/UI 线验收，2026-12-12 两台相机口径）：
    /// Edit 返回 `active=editor ...`（并标明 Game 相机冻结）；Play 返回
    /// `active=game source=scene_camera|player_rig|missing ...`。
    /// 默认实现返回 None（2D 或无相机宿主）。
    fn active_camera_info(&self) -> Option<String> {
        None
    }

    /// 节点世界轴对齐包围盒 `(min, max)`；`idx` 与 [`Game::hierarchy`]、
    /// [`Game::editor_pick`]、[`Game::selection_screen_rect`] 是同一索引空间。
    /// 默认 None=宿主未提供世界 AABB。编辑器**不得**用"最近中心点"冒充射线命中。
    fn node_world_aabb(&self, _idx: usize) -> Option<([f32; 3], [f32; 3])> {
        None
    }

    /// 编辑器“新建对象”：返回新节点下标。默认拒绝并给出可读原因（GAP）。
    fn create_object(&self, _parent: usize) -> Result<usize, String> {
        Err("当前游戏宿主未实现编辑器新建对象（GAP：需 game.rs 串行窗口接入场景节点创建）".into())
    }

    /// 编辑器“添加组件”：默认拒绝并给出可读原因（GAP）。
    fn add_component(&self, _sel: usize, _component: &str) -> Result<(), String> {
        Err(format!(
            "当前游戏宿主未实现组件添加（{_component}；GAP：需 game.rs 串行窗口接入）"
        ))
    }

    /// G 线（诊断抓帧）：返回抓帧/场景/脚本诊断数据源；默认 None，不影响既有游戏。
    fn capture_source(&mut self) -> Option<&mut dyn crate::capture::CaptureSource> {
        None
    }

    /// P0-SKY：Play/抓帧阶段的场景天空。默认 procedural；宿主（mainstream/项目）可覆盖为
    /// 场景里的 `EntityWorld.sky`，**不要每个游戏自己写天空绘制**——统一走
    /// [`crate::skybox::draw_skybox`]。
    /// 场景世界：宿主返回自己加载的 `EntityWorld`，Play / `--capture` 就会直接用场景里的
    /// `world.sky`（而不是只停在底层 hook 的默认值）。不实现 = 回落到 `skybox()`。
    fn scene_world(&self) -> Option<&crate::entity::EntityWorld> {
        None
    }

    /// Play / `--capture` 实际使用的天空：**场景优先**，其次宿主覆盖的 `skybox()`。
    /// 两个入口都调这一个函数，场景里改过的天空才能在运行期生效。
    fn effective_sky(&self) -> crate::skybox::SkyboxSettings {
        sky_for(self.scene_world(), self.skybox())
    }

    fn skybox(&self) -> crate::skybox::SkyboxSettings {
        crate::skybox::SkyboxSettings::default()
    }
}

/// 场景天空的**唯一**优先级规则：有场景就用 `world.sky`，否则用宿主给的回落值。
///
/// Play 与 `--capture` 都经 [`Game::effective_sky`] 调这里，避免两条路径各判一次。
pub fn sky_for(
    world: Option<&crate::entity::EntityWorld>,
    fallback: crate::skybox::SkyboxSettings,
) -> crate::skybox::SkyboxSettings {
    match world {
        Some(w) => w.sky.clone(),
        None => fallback,
    }
}

/// 屏幕点（与视口 `Rect` 同一坐标系，y 向下）→ 世界射线 `(origin, dir)`，dir 已归一化。
///
/// 反投影只依赖相机描述符，不需要矩阵逆：由 forward/right/up 与 NDC 直接构造。
pub fn screen_ray(vp: Rect, point: Vec2, cam: EditorCamera) -> (Vec3, Vec3) {
    let forward = (cam.target - cam.eye).normalized();
    let right = forward.cross(cam.up).normalized();
    let up = right.cross(forward);
    let aspect = if vp.h > 1e-6 { vp.w / vp.h } else { 1.0 };
    let ndc_x = ((point.x - vp.x) / vp.w) * 2.0 - 1.0;
    // 屏幕 y 向下，NDC y 向上，故取反。
    let ndc_y = 1.0 - ((point.y - vp.y) / vp.h) * 2.0;
    // 正交：所有像素射线同向，起点平移到该像素对应的世界位置（半宽/半高来自相机）。
    if let Some(hh) = cam.ortho_half_h.filter(|h| *h > 0.0) {
        let hw = hh * aspect;
        let origin = cam.eye + right * (ndc_x * hw) + up * (ndc_y * hh);
        return (origin, forward);
    }
    let tan_half = (cam.fov_y * 0.5).tan();
    let dir = (forward
        + right * (ndc_x * tan_half * aspect)
        + up * (ndc_y * tan_half))
    .normalized();
    (cam.eye, dir)
}

/// 射线与世界 AABB 的 slab 求交，返回最近的非负参数 t；不相交（含平行且在盒外）返回 None。
pub fn ray_aabb_t(origin: Vec3, dir: Vec3, mn: [f32; 3], mx: [f32; 3]) -> Option<f32> {
    let o = [origin.x, origin.y, origin.z];
    let d = [dir.x, dir.y, dir.z];
    let mut t_min = 0.0f32;
    let mut t_max = f32::INFINITY;
    for i in 0..3 {
        if d[i].abs() < 1e-9 {
            if o[i] < mn[i] || o[i] > mx[i] {
                return None;
            }
        } else {
            let mut t1 = (mn[i] - o[i]) / d[i];
            let mut t2 = (mx[i] - o[i]) / d[i];
            if t1 > t2 {
                std::mem::swap(&mut t1, &mut t2);
            }
            t_min = t_min.max(t1);
            t_max = t_max.min(t2);
            if t_min > t_max {
                return None;
            }
        }
    }
    if t_max < 0.0 {
        None
    } else {
        Some(t_min.max(0.0))
    }
}

/// 把世界 AABB 的 8 个角投影到视口屏幕矩形（用于选中高亮框）。
/// 任一角在相机后方（clip w<=0）时返回 None，避免背面翻转出错误矩形。
pub fn project_aabb_screen(
    vp: Rect,
    cam: EditorCamera,
    mn: [f32; 3],
    mx: [f32; 3],
) -> Option<Rect> {
    let view = Mat4::look_at(cam.eye, cam.target, cam.up);
    let aspect = if vp.h > 1e-6 { vp.w / vp.h } else { 1.0 };
    let proj = Mat4::perspective(cam.fov_y, aspect, 0.1, 1000.0);
    let vp_mat = proj.mul(&view);

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for ix in 0..2 {
        for iy in 0..2 {
            for iz in 0..2 {
                let p = Vec3::new(
                    if ix == 0 { mn[0] } else { mx[0] },
                    if iy == 0 { mn[1] } else { mx[1] },
                    if iz == 0 { mn[2] } else { mx[2] },
                );
                let x = vp_mat.m[0][0] * p.x + vp_mat.m[1][0] * p.y + vp_mat.m[2][0] * p.z
                    + vp_mat.m[3][0];
                let y = vp_mat.m[0][1] * p.x + vp_mat.m[1][1] * p.y + vp_mat.m[2][1] * p.z
                    + vp_mat.m[3][1];
                let w = vp_mat.m[0][3] * p.x + vp_mat.m[1][3] * p.y + vp_mat.m[2][3] * p.z
                    + vp_mat.m[3][3];
                if w <= 1e-6 {
                    return None;
                }
                let ndc_x = x / w;
                let ndc_y = y / w;
                let sx = vp.x + (ndc_x * 0.5 + 0.5) * vp.w;
                let sy = vp.y + (1.0 - (ndc_y * 0.5 + 0.5)) * vp.h;
                min_x = min_x.min(sx);
                min_y = min_y.min(sy);
                max_x = max_x.max(sx);
                max_y = max_y.max(sy);
            }
        }
    }
    Some(Rect::new(min_x, min_y, max_x - min_x, max_y - min_y))
}

/// 通用射线-AABB 拾取结果。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AabbPick {
    /// 命中节点（idx 为 hierarchy 行下标）与最近交点参数 t。
    Hit { idx: usize, t: f32 },
    /// 宿主未提供编辑器相机。
    NoCamera,
    /// 相机可用，但没有任何节点提供世界 AABB。
    NoAabb,
    /// 有 AABB，但射线未命中任何一个。
    Miss,
}

/// 遍历大纲节点，用屏幕射线与各节点世界 AABB 求交，返回最近命中。
///
/// 这是**真射线-AABB**：不使用"最近中心点"等近似；宿主未提供相机/AABB 时返回对应
/// 未接线状态，由编辑器给出可读提示，绝不伪造命中。
pub fn pick_node_aabb(game: &dyn Game, vp: Rect, point: Vec2) -> AabbPick {
    let Some(cam) = game.editor_camera() else {
        return AabbPick::NoCamera;
    };
    let (origin, dir) = screen_ray(vp, point, cam);
    let count = game.hierarchy().len();
    let mut any_aabb = false;
    let mut best: Option<(usize, f32)> = None;
    for idx in 0..count {
        let Some((mn, mx)) = game.node_world_aabb(idx) else {
            continue;
        };
        any_aabb = true;
        if let Some(t) = ray_aabb_t(origin, dir, mn, mx) {
            if best.map(|(_, bt)| t < bt).unwrap_or(true) {
                best = Some((idx, t));
            }
        }
    }
    match best {
        Some((idx, t)) => AabbPick::Hit { idx, t },
        None if any_aabb => AabbPick::Miss,
        None => AabbPick::NoAabb,
    }
}

#[cfg(test)]
mod pick_tests {
    use super::*;

    #[test]
    fn ray_through_box_center_hits() {
        let o = Vec3::new(0.0, 0.0, 5.0);
        let d = Vec3::new(0.0, 0.0, -1.0);
        let t = ray_aabb_t(o, d, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0]);
        assert!(t.is_some(), "中心射线应命中");
        assert!((t.unwrap() - 4.0).abs() < 1e-4, "近面 t=4，实际 {}", t.unwrap());
    }

    #[test]
    fn ray_missing_box_returns_none() {
        let o = Vec3::new(0.0, 5.0, 5.0);
        let d = Vec3::new(0.0, 0.0, -1.0);
        assert_eq!(
            ray_aabb_t(o, d, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0]),
            None
        );
    }

    #[test]
    fn ray_origin_inside_box_t_is_zero() {
        let o = Vec3::new(0.0, 0.0, 0.0);
        let d = Vec3::new(1.0, 0.0, 0.0);
        let t = ray_aabb_t(o, d, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0]);
        assert_eq!(t, Some(0.0));
    }

    #[test]
    fn parallel_ray_outside_slab_misses() {
        let o = Vec3::new(2.0, 0.0, 5.0);
        let d = Vec3::new(0.0, 0.0, -1.0);
        assert_eq!(
            ray_aabb_t(o, d, [-1.0, -1.0, -1.0], [1.0, 1.0, 1.0]),
            None
        );
    }

    #[test]
    fn screen_center_ray_points_forward() {
        let vp = Rect::new(0.0, 0.0, 100.0, 100.0);
        let cam = EditorCamera::perspective(Vec3::new(0.0, 0.0, 5.0), Vec3::new(0.0, 0.0, 0.0), Vec3::UP, std::f32::consts::FRAC_PI_2);
        let (o, d) = screen_ray(vp, Vec2::new(50.0, 50.0), cam);
        assert!((o.z - 5.0).abs() < 1e-6);
        assert!((d.z + 1.0).abs() < 1e-5, "中心射线应朝 -z，实际 {:?}", d);
        assert!(d.x.abs() < 1e-5 && d.y.abs() < 1e-5);
    }

    #[test]
    fn aabb_projects_to_center_screen_rect() {
        let vp = Rect::new(0.0, 0.0, 100.0, 100.0);
        let cam = EditorCamera::perspective(Vec3::new(0.0, 0.0, 5.0), Vec3::new(0.0, 0.0, 0.0), Vec3::UP, std::f32::consts::FRAC_PI_2);
        // 薄盒（z≈0）使各角深度近似恒定 5；若用有深度的盒，前表面会更大（透视近大远小）。
        let r = project_aabb_screen(vp, cam, [-1.0, -1.0, -0.01], [1.0, 1.0, 0.01])
            .expect("盒在相机前方应可投影");
        // fov90、距离 5、半高 1 → 屏幕半高约 10px；中心 (50,50)。
        assert!((r.center().x - 50.0).abs() < 0.5, "x 中心 {}", r.center().x);
        assert!((r.center().y - 50.0).abs() < 0.5, "y 中心 {}", r.center().y);
        assert!((r.w - 20.0).abs() < 0.5, "宽 {}", r.w);
        assert!((r.h - 20.0).abs() < 0.5, "高 {}", r.h);
    }

    /// 正交相机：所有像素射线同向（平行），起点按半宽/半高平移。
    ///
    /// 2D 项目的点击拾取靠这条：投影是正交、射线也必须正交，否则点选的实体和
    /// 画面上看到的位置对不上。
    #[test]
    fn ortho_screen_ray_is_parallel_and_offset() {
        let vp = Rect::new(0.0, 0.0, 100.0, 100.0);
        let cam = EditorCamera::orthographic(
            Vec3::new(0.0, 0.0, 10.0),
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::UP,
            2.0,
        );
        assert!(cam.is_ortho());
        let (o_c, d_c) = screen_ray(vp, Vec2::new(50.0, 50.0), cam);
        assert!((o_c.x).abs() < 1e-6 && (o_c.y).abs() < 1e-6, "中心 origin={o_c:?}");
        assert!((d_c.z + 1.0).abs() < 1e-5);
        // 右上角：origin 偏移 (+half_w, +half_h)，方向不变。
        let (o_r, d_r) = screen_ray(vp, Vec2::new(100.0, 0.0), cam);
        assert!((o_r.x - 2.0).abs() < 1e-4, "半宽应为 2，实际 {}", o_r.x);
        assert!((o_r.y - 2.0).abs() < 1e-4, "半高应为 2，实际 {}", o_r.y);
        assert!(
            (d_r - d_c).len() < 1e-6,
            "正交射线必须平行：{d_c:?} vs {d_r:?}"
        );
    }
}
