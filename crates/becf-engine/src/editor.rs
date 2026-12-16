//! 编辑器外壳：顶栏 / 工具栏 / 大纲 / 场景叠加层 / 检查器 / 控制台 / 状态栏。
//! 布局与配色参照 docs/ui-design.md，面板之间留 4px 间隙形成卡片感。

use becf_core::color::Color;
use becf_core::math::{Rect, Vec2, Vec3};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::caps::{CapabilityRegistry, CapabilityState, RenderRuntimeStatus};
use crate::entity::EntityId;
use crate::component::{self, FieldValue};
use crate::entity_ui::{
    hit_add_menu, hit_hierarchy, hit_inspector, layout_add_menu, layout_hierarchy,
    layout_inspector, AddMenuLayout, CompRef, ComponentKind, CommandHistory, EditorModel,
    EntityCommand, FieldDraft, FieldRowControl, HierLayout, InspectorCard,
    InspectorFieldRow, InspectorHit, InspectorLayout, RenameDraft, StepperDir,
};
use crate::editor_gizmo::{
    arrow_shape, drag_rotate_yaw, drag_scale, drag_translate, hit_test as gizmo_hit_test,
    project_point as gizmo_project_point, rotate_about_pivot, rotate_yaw_vec, scale_about_pivot,
    transform_basis, CoordMode, GizmoAxis, GizmoGeometry, GizmoMode, PivotMode,
};
use crate::game::{
    pick_node_aabb, project_aabb_screen, ray_aabb_t, screen_ray, AabbPick, EditorCamera, EditorPose,
    Game, ItemKind,
};
use crate::input::{Input, Key};
use crate::panel::CapabilityPanel;
use crate::theme::*;
use crate::ui::{ellipsize_text_by_width, Btn, Icon, Ui};

#[derive(Clone, Copy, PartialEq)]
pub enum LogLevel {
    Info,
    Ok,
    Warn,
    Error,
    Debug,
}

/// 项目维度（Unity 的 2D / 3D 模板语义）：**项目属性，不是视图开关**。
///
/// 由 `project.json` 的 `template` 决定，编辑器内不可修改：
/// - [`ProjectDimension::TwoD`]：Scene 视图恒为正交 2D 相机，禁自由视角/gizmo；
/// - [`ProjectDimension::ThreeD`]：3D 自由相机为主，允许切 2D 俯视辅助视图；
/// - [`ProjectDimension::Empty`]：空白项目，两种视图都允许（默认 3D）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectDimension {
    Empty,
    TwoD,
    ThreeD,
}

impl ProjectDimension {
    /// 从 `project.json` 的 `template` 解析（大小写与首尾空白都不敏感）。
    pub fn from_template(template: &str) -> Self {
        match template.trim().to_ascii_lowercase().as_str() {
            "2d" | "2" => Self::TwoD,
            "3d" | "3" => Self::ThreeD,
            _ => Self::Empty,
        }
    }

    /// 是否把 Scene 视图锁死为 2D（2D 项目不允许出现 3D 自由视角）。
    pub fn locks_to_2d(self) -> bool {
        self == Self::TwoD
    }

    /// 启动时的视图模式（2D 项目强制正交，其余默认 3D）。
    pub fn default_mode_3d(self) -> bool {
        !self.locks_to_2d()
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Empty => "空项目",
            Self::TwoD => "2D 游戏",
            Self::ThreeD => "3D 游戏",
        }
    }

    /// `project.json` 里写回的 template 值。
    pub fn template(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::TwoD => "2d",
            Self::ThreeD => "3d",
        }
    }

    /// 读项目目录的 `project.json` 取维度；缺失/无 template 视为空项目。
    pub fn load(dir: &std::path::Path) -> Self {
        let Ok(text) = std::fs::read_to_string(dir.join("project.json")) else {
            return Self::Empty;
        };
        let Ok(root) = becf_json::parse(&text) else {
            return Self::Empty;
        };
        Self::from_template(root.get("template").and_then(|v| v.as_str()).unwrap_or(""))
    }
}

/// `becf_core::color::Color` 是 `u32` 别名，这里补一个 `Color::rgb(r,g,b)` 的
/// 关联函数写法（叠加层/线框着色用），语义等价 `0x00RRGGBB`。
pub trait ColorRgb {
    fn rgb(r: u32, g: u32, b: u32) -> Self;
}

impl ColorRgb for u32 {
    fn rgb(r: u32, g: u32, b: u32) -> Self {
        ((r & 0xFF) << 16) | ((g & 0xFF) << 8) | (b & 0xFF)
    }
}

pub struct LogLine {
    pub stamp: String,
    pub level: LogLevel,
    pub text: String,
}

pub struct Layout {
    pub top: Rect,
    pub toolbar: Rect,
    pub left: Rect,
    pub right: Rect,
    pub center: Rect,
    pub bottom: Rect,
    pub status: Rect,
}

/// 编辑器视口相机状态（引擎自有交互模型）。
///
/// 3D 轨道灵敏度/俯仰钳制沿用 engine 玩家相机口径
/// （`becf-engine/src/game.rs:773-775`：yaw-=dx*0.005、pitch+=dy*0.004 并钳 0.12..1.25）。
/// 2D 网格缩放范围 0.25..4.0、滚轮系数 0.12、拖拽点击阈值 4px 是编辑器自有默认值，
/// 原作无对应参数（GAP-EDIT-VIEW：待设计文档确认）。
///
/// 注意：3D 模式下本状态目前只驱动编辑器叠加层读数；真实世界相机/拾取投影需
/// `becf-engine/src/game.rs` 串行窗口接入（见 docs/port/进度/B-界面.md 报备 1）。
#[derive(Clone, Copy, Debug)]
pub struct ViewportCam {
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub yaw: f32,
    pub pitch: f32,
    pub drag_button: Option<u8>,
    pub last: Vec2,
    pub moved: f32,
}

impl Default for ViewportCam {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            yaw: 0.0,
            pitch: 0.6,
            drag_button: None,
            last: Vec2::ZERO,
            moved: 0.0,
        }
    }
}

impl ViewportCam {
    pub fn wheel(&mut self, dy: f32) {
        // app.rs:675-679 把 LineDelta/PixelDelta 归一到约 ±1/格。
        self.zoom = (self.zoom * (1.0 - dy * 0.12)).clamp(0.25, 4.0);
    }

    pub fn begin_drag(&mut self, button: u8, pos: Vec2) {
        self.drag_button = Some(button);
        self.last = pos;
        self.moved = 0.0;
    }

    /// 拖拽增量。`is_3d` 决定右键是环绕（3D）还是平移（2D）；中键始终平移。
    pub fn drag(&mut self, pos: Vec2, dx: f32, dy: f32, is_3d: bool) {
        self.moved += dx.abs() + dy.abs();
        let right_or_mid = matches!(self.drag_button, Some(1) | Some(2));
        if !right_or_mid {
            self.last = pos;
            return;
        }
        if is_3d && self.drag_button == Some(1) {
            // game.rs:773-775 同口径。
            self.yaw -= dx * 0.005;
            self.pitch = (self.pitch + dy * 0.004).clamp(0.12, 1.25);
        } else {
            self.pan_x += dx;
            self.pan_y += dy;
        }
        self.last = pos;
    }

    /// 结束拖拽；返回 true 表示位移小于点击阈值（视为单击而非拖拽）。
    pub fn end_drag(&mut self) -> bool {
        let is_click = self.moved < 4.0;
        self.drag_button = None;
        is_click
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

// ── Unity Scene 视图自由相机（2026-12-12 定稿，docs/port/编辑器场景导航-设计-20261212.md）──
//
// 这是 Edit 态视口的**唯一**相机状态：pos/yaw/pitch/pivot 四字段 + 瞬态 vel。
// Play 期间整体冻结（enter_play 快照、update 早退），Stop 后按快照逐字段还原。
// 与宿主玩法相机（engine px/py/pz/yaw/cam_*）完全分离，不共用 transform 结构。

/// 移动速度（m/s）。编辑器自有默认值（Unity Scene 视图参考 10 m/s），原作无对应参数。
pub const EDIT_CAM_SPEED: f32 = 10.0;
/// Shift 加速倍率（Unity 参考 ×4）。
pub const EDIT_CAM_SHIFT_MUL: f32 = 4.0;
/// Ctrl 减速倍率（Unity 参考 ×0.25）。
pub const EDIT_CAM_CTRL_MUL: f32 = 0.25;
/// 速度阻尼系数 k（1/s）：`v += (target-v)*(1-exp(-k*dt))`，Unity 参考 k=8。
pub const EDIT_CAM_DAMP_K: f32 = 8.0;
/// 鼠标视角灵敏度（rad/px）。沿用 engine 轨道口径 `orbit_input`
/// （becf-engine/src/game.rs:1112，源 camera.js:216-218 的 0.0024）。
pub const EDIT_CAM_LOOK_SENS: f32 = 0.0024;
/// pitch 钳制 ±89°（Unity Scene 视图口径；避免极点翻转）。
pub const EDIT_CAM_PITCH_LIMIT: f32 = 89.0_f32.to_radians();
/// 滚轮 dolly：每格推进"光标射线深度"的比例（编辑器自有默认值；非改 FOV）。
pub const EDIT_CAM_DOLLY_RATIO: f32 = 0.1;
/// Alt+中键平移 pivot 的像素→世界系数（按当前轨道距离缩放；编辑器自有默认值）。
pub const EDIT_CAM_PAN_RATIO: f32 = 0.002;
/// F 聚焦：距离 = 包围球半径 × 该余量 / tan(fov/2)（编辑器自有默认值）。
pub const EDIT_CAM_FOCUS_MARGIN: f32 = 1.6;
/// 无选中且视口中心未命中任何 AABB 时，聚焦点沿射线的默认距离（m）。
pub const EDIT_CAM_DEFAULT_FOCUS_DIST: f32 = 10.0;
/// 编辑器视口垂直 FOV（弧度）。沿用 engine 实际渲染值 60°（camera.js:21 `persp(60)`）。
pub const EDIT_CAM_FOV_Y: f32 = 60.0_f32.to_radians();
/// 2D 项目 Scene 视图的正交基准半高（世界单位，zoom=1 时）。
pub const EDIT_2D_ORTHO_H: f32 = 4.0;
/// 2D 项目 Scene 相机到画面的距离（只用于 near/far 落点，正交下不改变缩放）。
pub const EDIT_2D_CAM_DIST: f32 = 10.0;
/// 速度低于该阈值且无输入时直接归零（保证"松键滑停"在有限帧内精确为 0）。
pub const EDIT_CAM_VEL_EPS: f32 = 1e-3;
/// 轨道角速度低于该阈值（rad/s）且无拖拽时直接归零（拖拽惯性滑停用）。
pub const EDIT_CAM_ANG_VEL_EPS: f32 = 1e-3;

/// Editor 自由相机控制器（Edit 态）。
#[derive(Clone, Copy, Debug)]
pub struct EditorCamController {
    /// 眼点（世界坐标）。
    pub pos: Vec3,
    /// 朝向偏航（弧度，绕 Y）。
    pub yaw: f32,
    /// 朝向俯仰（弧度，钳 ±89°）。
    pub pitch: f32,
    /// 轨道/聚焦中心；Alt 旋转与滚轮 dolly 的参考点。
    pub pivot: Vec3,
    /// 当前平移速度（m/s，阻尼积分用；不持久化）。
    pub vel: Vec3,
    /// Alt 轨道松手后的角速度（rad/s；x=yaw，y=pitch），拖拽惯性滑停用；不持久化。
    orbit_vel: Vec2,
    /// Alt+中键平移松手后的世界速度（m/s），拖拽惯性滑停用；不持久化。
    pan_vel: Vec3,
    /// 右键按住的视角模式（隐藏光标/锁鼠标）。
    look_active: bool,
    /// 首帧是否已从宿主 `editor_camera()` 初始化（避免默认机位跳变）。
    initialized: bool,
    /// 本帧请求 app 切换光标捕获：Some(true)=锁定隐藏，Some(false)=恢复。
    cursor_grab_request: Option<bool>,
    /// 最近一次滚轮 dolly 的有符号位移（m，证据用）。
    pub last_dolly: f32,
    /// 累计滚轮 dolly 位移（m，证据用）。
    pub dolly_total: f32,
    /// 最近一帧实际平移位移（m，证据用）。
    pub last_move: Vec3,
}

impl Default for EditorCamController {
    fn default() -> Self {
        // 默认机位：眼点 (0,3,8) 看向 (0,1,0)。
        let mut c = Self {
            pos: Vec3::new(0.0, 3.0, 8.0),
            yaw: 0.0,
            pitch: 0.0,
            pivot: Vec3::new(0.0, 1.0, 0.0),
            vel: Vec3::ZERO,
            orbit_vel: Vec2::ZERO,
            pan_vel: Vec3::ZERO,
            look_active: false,
            initialized: false,
            cursor_grab_request: None,
            last_dolly: 0.0,
            dolly_total: 0.0,
            last_move: Vec3::ZERO,
        };
        c.sync_angles_from_offset();
        c
    }
}

impl EditorCamController {
    /// 从眼点/目标反解 yaw/pitch（与 engine `adopt_fixed_as_orbit` 同公式）。
    fn sync_angles_from_offset(&mut self) {
        let d = self.pos - self.pivot;
        let len = d.len().max(1e-6);
        self.yaw = d.x.atan2(d.z);
        self.pitch = (d.y / len).clamp(-EDIT_CAM_PITCH_LIMIT, EDIT_CAM_PITCH_LIMIT).asin();
    }

    /// 用宿主只读相机描述符初始化（仅首帧；之后完全由本控制器驱动）。
    pub fn init_from_host(&mut self, cam: EditorCamera) {
        if self.initialized {
            return;
        }
        self.pos = cam.eye;
        self.pivot = cam.target;
        self.sync_angles_from_offset();
        self.initialized = true;
    }

    /// 直接写入位姿（切场景恢复 / Stop 还原 / 自动化初始机位用）。
    ///
    /// 显式写入即视为“已初始化”：首帧不得再用宿主相机 `init_from_host` 覆盖，
    /// 否则切场景恢复与 Stop 还原会被默认机位冲掉。
    pub fn set_pose(&mut self, pose: EditorPose) {
        self.pos = Vec3::new(pose.pos[0], pose.pos[1], pose.pos[2]);
        self.yaw = pose.yaw;
        self.pitch = pose.pitch;
        self.pivot = Vec3::new(pose.pivot[0], pose.pivot[1], pose.pivot[2]);
        self.vel = Vec3::ZERO;
        self.orbit_vel = Vec2::ZERO;
        self.pan_vel = Vec3::ZERO;
        self.last_move = Vec3::ZERO;
        self.last_dolly = 0.0;
        self.initialized = true;
        self.normalize_pivot();
    }

    /// pivot 与 yaw/pitch 不自洽时按朝向重建 pivot（保持到 pivot 的半径）。
    ///
    /// 2026-12-12：修复前 `look` 只改角度不同步 pivot，落盘的位姿四字段因此可能
    /// "角度变了、pivot 没变"；恢复这种历史 JSON 会让画面朝向与 yaw/pitch 不符。
    /// 自洽（偏差 ≤1e-4·max(半径,1)）时**不动 pivot**，保证 Play→Stop 逐字段
    /// 还原 diff 精确为 0。
    fn normalize_pivot(&mut self) {
        let d = self.pos - self.pivot;
        let radius = d.len();
        if radius < 1e-6 {
            return;
        }
        let want = self.forward() * (-radius);
        if (d - want).len() > 1e-4 * radius.max(1.0) {
            self.pivot = self.pos + self.forward() * radius;
        }
    }

    /// 导出持久化四字段（不含 vel/瞬态）。
    pub fn pose(&self) -> EditorPose {
        EditorPose::new(
            [self.pos.x, self.pos.y, self.pos.z],
            self.yaw,
            self.pitch,
            [self.pivot.x, self.pivot.y, self.pivot.z],
        )
    }

    /// 渲染/拾取描述符（FOV 固定 60°，up=Y）。
    pub fn descriptor(&self) -> EditorCamera {
        EditorCamera::perspective(self.pos, self.pivot, Vec3::UP, EDIT_CAM_FOV_Y)
    }

    pub fn is_look_active(&self) -> bool {
        self.look_active
    }

    pub fn initialized(&self) -> bool {
        self.initialized
    }

    /// app 每帧取走光标锁定请求（取走后清空）。
    pub fn take_cursor_grab(&mut self) -> Option<bool> {
        self.cursor_grab_request.take()
    }

    /// 立刻退出视角模式：速度归零、请求恢复光标（松右键/失焦/切窗口共用）。
    pub fn release_look(&mut self) {
        if self.look_active {
            self.look_active = false;
            self.cursor_grab_request = Some(false);
        }
        self.vel = Vec3::ZERO;
        self.orbit_vel = Vec2::ZERO;
        self.pan_vel = Vec3::ZERO;
        self.last_move = Vec3::ZERO;
    }

    /// 失焦/切窗口：清键由 app 调 `Input::clear_all`，这里只做相机侧复位。
    pub fn on_focus_lost(&mut self) {
        self.release_look();
    }

    /// 相机前向（含俯仰，W 沿此方向）。
    fn forward(&self) -> Vec3 {
        let cp = self.pitch.cos();
        Vec3::new(
            -self.yaw.sin() * cp,
            -self.pitch.sin(),
            -self.yaw.cos() * cp,
        )
    }

    /// 相机右向（A/D 与 Alt+中键平移用）。
    fn right(&self) -> Vec3 {
        // forward × up（与 game::screen_ray 同一叉积顺序）。
        self.forward().cross(Vec3::UP).normalized()
    }

    /// 本帧更新。`playing=true` 时整体冻结（vel 也清零），不读输入。
    ///
    /// `text_editing`：输入框有焦点时不消费 WASD/QE（由编辑器侧维护）。
    /// `alt_held`：Alt 修饰键（app 从 winit ModifiersChanged 跟踪，避免改 input.rs）。
    /// `selected_aabb`：当前选中实体的世界 AABB（F 聚焦用）；None 时走视口中心射线。
    /// `center_hit`：视口中心射线命中的世界距离（无命中 None）。
    pub fn update(
        &mut self,
        dt: f32,
        input: &Input,
        vp: Rect,
        text_editing: bool,
        alt_held: bool,
        selected_aabb: Option<([f32; 3], [f32; 3])>,
        center_hit: Option<f32>,
        cursor_ray: Option<(Vec3, Vec3, Option<f32>)>,
        playing: bool,
    ) {
        self.last_dolly = 0.0;
        self.last_move = Vec3::ZERO;

        // Play 期间 Editor 相机四字段冻结；只确保视角模式退出、速度归零。
        if playing {
            self.release_look();
            return;
        }

        let mouse_in_vp = vp.contains(input.mouse);

        // ---- 右键按住：视角模式（隐藏光标/锁鼠标，yaw/pitch）----
        if !self.look_active && input.mouse_pressed[1] && mouse_in_vp {
            self.look_active = true;
            self.cursor_grab_request = Some(true);
        }
        if self.look_active {
            if !input.mouse_down[1] {
                // 松开右键：退出视角模式、恢复光标、速度归零（松键滑停由阻尼完成，
                // 这里立即清掉"仍按住"的键位速度目标，见下方移动段）。
                self.release_look();
            } else {
                let d = input.mouse_delta;
                if d.x.abs() > 0.0 || d.y.abs() > 0.0 {
                    self.yaw -= d.x * EDIT_CAM_LOOK_SENS;
                    self.pitch = (self.pitch + d.y * EDIT_CAM_LOOK_SENS)
                        .clamp(-EDIT_CAM_PITCH_LIMIT, EDIT_CAM_PITCH_LIMIT);
                    // 2026-12-12 修（验收取证发现）：右键 fly 语义＝位置不动、朝向变。
                    // `descriptor()` 的朝向来自 eye→target（pos→pivot），只改 yaw/pitch
                    // 而不同步 pivot 会让画面原地不转（WASD 却按新朝向走）。这里按新朝向
                    // 重算 pivot、保持到 pivot 的半径不变（与 Alt 轨道互逆）。
                    let radius = (self.pos - self.pivot).len().max(1e-4);
                    self.pivot = self.pos + self.forward() * radius;
                }
            }
        }

        // ---- Alt+左键：绕 pivot 轨道；Alt+中键：平移 pivot ----
        // 松手后轨道角速度 / 平移速度保留，按与键盘平移同一阻尼模型滑停（GAP 2.7）。
        let orbit_drag = alt_held && mouse_in_vp && input.mouse_down[0];
        let pan_drag = alt_held && mouse_in_vp && input.mouse_down[2];
        let drag_dt = dt.max(1e-4);
        if orbit_drag {
            let d = input.mouse_delta;
            if d.x.abs() > 0.0 || d.y.abs() > 0.0 {
                self.yaw -= d.x * EDIT_CAM_LOOK_SENS;
                self.pitch = (self.pitch + d.y * EDIT_CAM_LOOK_SENS)
                    .clamp(-EDIT_CAM_PITCH_LIMIT, EDIT_CAM_PITCH_LIMIT);
                // 轨道旋转后由 yaw/pitch 重算 pos（保持到 pivot 的距离）。
                let radius = (self.pos - self.pivot).len().max(0.01);
                let cp = self.pitch.cos();
                self.pos = self.pivot
                    + Vec3::new(
                        self.yaw.sin() * cp,
                        self.pitch.sin(),
                        self.yaw.cos() * cp,
                    ) * radius;
                // 记录松手惯性角速度（rad/s）。
                self.orbit_vel = Vec2::new(
                    -d.x * EDIT_CAM_LOOK_SENS / drag_dt,
                    d.y * EDIT_CAM_LOOK_SENS / drag_dt,
                );
            } else {
                self.orbit_vel = Vec2::ZERO;
            }
            self.pan_vel = Vec3::ZERO;
        } else if pan_drag {
            let d = input.mouse_delta;
            if d.x.abs() > 0.0 || d.y.abs() > 0.0 {
                let radius = (self.pos - self.pivot).len().max(0.01);
                let scale = radius * EDIT_CAM_PAN_RATIO;
                let right = self.right();
                let up = Vec3::UP;
                let delta = right * (-d.x * scale) + up * (d.y * scale);
                self.pivot = self.pivot + delta;
                self.pos = self.pos + delta;
                self.pan_vel = delta * (1.0 / drag_dt);
            } else {
                self.pan_vel = Vec3::ZERO;
            }
            self.orbit_vel = Vec2::ZERO;
        } else {
            // 松手惯性：轨道角速度 / 平移速度按阻尼衰减并继续积分。
            let k = 1.0 - (-EDIT_CAM_DAMP_K * dt).exp();
            if self.orbit_vel.len() > EDIT_CAM_ANG_VEL_EPS {
                self.yaw += self.orbit_vel.x * dt;
                self.pitch = (self.pitch + self.orbit_vel.y * dt)
                    .clamp(-EDIT_CAM_PITCH_LIMIT, EDIT_CAM_PITCH_LIMIT);
                let radius = (self.pos - self.pivot).len().max(0.01);
                let cp = self.pitch.cos();
                self.pos = self.pivot
                    + Vec3::new(
                        self.yaw.sin() * cp,
                        self.pitch.sin(),
                        self.yaw.cos() * cp,
                    ) * radius;
                self.orbit_vel = self.orbit_vel * (1.0 - k);
                if self.orbit_vel.len() < EDIT_CAM_ANG_VEL_EPS {
                    self.orbit_vel = Vec2::ZERO;
                }
            }
            if self.pan_vel.len() > EDIT_CAM_VEL_EPS {
                let delta = self.pan_vel * dt;
                self.pivot = self.pivot + delta;
                self.pos = self.pos + delta;
                self.pan_vel = self.pan_vel * (1.0 - k);
                if self.pan_vel.len() < EDIT_CAM_VEL_EPS {
                    self.pan_vel = Vec3::ZERO;
                }
            }
        }

        // ---- 滚轮：朝光标方向 dolly（不改 FOV）----
        if input.wheel.abs() > 0.0 && mouse_in_vp && !text_editing {
            // cursor_ray = (origin, dir, hit_t)；无命中时用 pivot 距离。
            let (origin, dir, hit_t) = cursor_ray.unwrap_or((
                self.pos,
                self.forward(),
                Some((self.pivot - self.pos).len()),
            ));
            let depth = hit_t.unwrap_or_else(|| (self.pivot - origin).len().max(1.0));
            let step = input.wheel * EDIT_CAM_DOLLY_RATIO * depth;
            self.pos = self.pos + dir * step;
            // GAP 2.3（Unity 口径）：命中时把 pivot 迁到光标射线命中世界点，后续轨道绕
            // 该点、命中点保持在射线原位；未命中才回退当前 pivot（随机位同步平移保朝向）。
            match hit_t {
                Some(t) => self.pivot = origin + dir * t,
                None => self.pivot = self.pivot + dir * step,
            }
            self.last_dolly = step;
            self.dolly_total += step;
        }

        // ---- F：聚焦选中；无选中聚焦视口中心命中点/原点 ----
        if input.just_pressed(Key::F) && !text_editing {
            self.focus(selected_aabb, center_hit);
        }

        // ---- WASD/QE 平移（仅右键视角模式；输入框聚焦时不吃键）----
        // Unity 口径：WASD 在按住右键时驱动相机；松右键后速度阻尼滑停。
        let mut target_v = Vec3::ZERO;
        if self.look_active && !text_editing {
            let fwd = self.forward();
            let right = self.right();
            let mut wish = Vec3::ZERO;
            if input.is_down(Key::W) {
                wish += fwd;
            }
            if input.is_down(Key::S) {
                wish -= fwd;
            }
            if input.is_down(Key::D) {
                wish += right;
            }
            if input.is_down(Key::A) {
                wish -= right;
            }
            // Q 下降、E 上升（Unity Scene 视图惯例）。
            if input.is_down(Key::E) {
                wish += Vec3::UP;
            }
            if input.is_down(Key::Q) {
                wish -= Vec3::UP;
            }
            if wish.dot(wish) > 1e-8 {
                let mut speed = EDIT_CAM_SPEED;
                if input.is_down(Key::Shift) {
                    speed *= EDIT_CAM_SHIFT_MUL;
                }
                if input.is_down(Key::Ctrl) {
                    speed *= EDIT_CAM_CTRL_MUL;
                }
                target_v = wish.normalized() * speed;
            }
        }

        // 加速度/阻尼：v += (target-v)*(1-exp(-k*dt))；松键 target=0 即滑停。
        let k = 1.0 - (-EDIT_CAM_DAMP_K * dt).exp();
        self.vel += (target_v - self.vel) * k;
        if target_v.dot(target_v) == 0.0 && self.vel.len() < EDIT_CAM_VEL_EPS {
            self.vel = Vec3::ZERO;
        }
        let move_delta = self.vel * dt;
        self.pos += move_delta;
        // 2026-12-12 修：平移必须 pos/pivot 一起走，否则 eye→target 朝向随位移改变
        // （飞出去 18m 后画面会一直盯着旧 pivot）。
        self.pivot += move_delta;
        self.last_move = move_delta;
    }

    /// F 聚焦：有选中 AABB → 移到合适取景距离；否则把 pivot 放到视口中心命中点
    /// （未命中则沿射线默认距离）。
    fn focus(
        &mut self,
        selected_aabb: Option<([f32; 3], [f32; 3])>,
        center_hit: Option<f32>,
    ) {
        if let Some((mn, mx)) = selected_aabb {
            let center = Vec3::new(
                (mn[0] + mx[0]) * 0.5,
                (mn[1] + mx[1]) * 0.5,
                (mn[2] + mx[2]) * 0.5,
            );
            let radius = [
                (mx[0] - mn[0]) * 0.5,
                (mx[1] - mn[1]) * 0.5,
                (mx[2] - mn[2]) * 0.5,
            ]
            .into_iter()
            .fold(0.0f32, f32::max)
            .max(0.5);
            let dist = radius * EDIT_CAM_FOCUS_MARGIN / (EDIT_CAM_FOV_Y * 0.5).tan();
            let dir = (self.pos - self.pivot).normalized();
            let dir = if dir.dot(dir) < 1e-8 {
                Vec3::new(0.0, 0.2, 1.0).normalized()
            } else {
                dir
            };
            self.pivot = center;
            self.pos = center + dir * dist;
            self.vel = Vec3::ZERO;
            self.sync_angles_from_offset();
            return;
        }
        // 无选中：视口中心命中点；未命中则沿当前前向取默认距离。
        let t = center_hit.unwrap_or(EDIT_CAM_DEFAULT_FOCUS_DIST);
        self.pivot = self.pos + self.forward() * t;
        self.vel = Vec3::ZERO;
    }
}

/// 局部包围盒经 `pos/yaw/scale` 变换后的世界 AABB（8 角取包络）。
///
/// 用于 `Frame Selected`：模型顶点 AABB 是局部空间的，必须按实体世界变换包络，
/// 否则旋转 90° 后会拿错中心与半径。
pub(crate) fn world_aabb_of_local_bounds(
    mn: [f32; 3],
    mx: [f32; 3],
    pos: [f32; 3],
    yaw: f32,
    scale: [f32; 3],
) -> ([f32; 3], [f32; 3]) {
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for ix in 0..2 {
        for iy in 0..2 {
            for iz in 0..2 {
                let p = [
                    if ix == 0 { mn[0] } else { mx[0] },
                    if iy == 0 { mn[1] } else { mx[1] },
                    if iz == 0 { mn[2] } else { mx[2] },
                ];
                let w = crate::editor_render::world_point(pos, yaw, scale, p);
                for (i, v) in [w.x, w.y, w.z].into_iter().enumerate() {
                    if v < lo[i] {
                        lo[i] = v;
                    }
                    if v > hi[i] {
                        hi[i] = v;
                    }
                }
            }
        }
    }
    (lo, hi)
}

/// 左侧大纲面板最小/最大宽度。数值提取自原 `layout()` 的 clamp。
pub const LEFT_PANEL_MIN_W: f32 = 200.0;
pub const LEFT_PANEL_MAX_W: f32 = 280.0;
/// 右侧检查器面板最小/最大宽度。数值提取自原 `layout()` 的 clamp。
pub const RIGHT_PANEL_MIN_W: f32 = 220.0;
pub const RIGHT_PANEL_MAX_W: f32 = 320.0;
/// 底部面板最小/最大高度。数值提取自原 `layout()` 的 clamp。
pub const BOTTOM_PANEL_MIN_H: f32 = 120.0;
pub const BOTTOM_PANEL_MAX_H: f32 = 210.0;
/// 中央视口在面板拖拽时保留的最小宽度。
pub const CENTER_VIEWPORT_MIN_W: f32 = 100.0;
/// 左右侧栏与底部面板之间至少保留的视口高度（原 `side_h.max(80.0)`）。
pub const SIDE_VIEWPORT_MIN_H: f32 = 80.0;
/// 窄窗口状态栏改为两行的宽度阈值。新增响应式布局阈值，不是 engine 源码视觉值。
pub const STATUS_TWO_ROW_WIDTH: f32 = 1100.0;
/// 两行状态栏高度；新增响应式布局值，不是 engine 源码视觉值。
pub const STATUS_TWO_ROW_H: f32 = 36.0;
pub const STATUS_FONT_PX: f32 = 11.0;
pub const STATUS_PAD_X: f32 = 12.0;
pub const STATUS_GAP: f32 = 12.0;
pub const STATUS_LEFT_X: f32 = 20.0;
pub const STATUS_GAME_MIN_W: f32 = 100.0;

/// 状态栏中的一段文本；`y` 是相对状态栏顶部的基线偏移。
#[derive(Clone, Debug, PartialEq)]
pub struct StatusSegment {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub text: String,
    pub faint: bool,
}

/// 状态栏几何布局。
#[derive(Clone, Debug, PartialEq)]
pub struct StatusLayout {
    pub height: f32,
    pub segments: Vec<StatusSegment>,
}

pub fn status_bar_height(window_w: f32) -> f32 {
    if window_w < STATUS_TWO_ROW_WIDTH {
        STATUS_TWO_ROW_H
    } else {
        STATUSBAR_H
    }
}

fn push_status_segment<F>(
    segments: &mut Vec<StatusSegment>,
    x: f32,
    y: f32,
    text: &str,
    max_width: f32,
    faint: bool,
    measure: &mut F,
) -> f32
where
    F: FnMut(&str) -> f32,
{
    let fitted = ellipsize_text_by_width(text, max_width.max(0.0), &mut *measure);
    let width = measure(&fitted);
    segments.push(StatusSegment {
        x,
        y,
        width,
        text: fitted,
        faint,
    });
    x + width
}

fn push_right_status_segment<F>(
    segments: &mut Vec<StatusSegment>,
    right_edge: f32,
    y: f32,
    text: &str,
    max_width: f32,
    faint: bool,
    measure: &mut F,
) -> f32
where
    F: FnMut(&str) -> f32,
{
    let fitted = ellipsize_text_by_width(text, max_width.max(0.0), &mut *measure);
    let width = measure(&fitted);
    let x = right_edge - width;
    segments.push(StatusSegment {
        x,
        y,
        width,
        text: fitted,
        faint,
    });
    x
}

/// 计算状态栏分列/换行/省略几何。
///
/// 宽窗保持单行；窄窗把相机说明和模块标签放到第二行。所有省略都按字符边界，
/// 不按 UTF-8 字节截断中文。
pub fn layout_status_bar<F>(
    window_w: f32,
    game_status: &str,
    main_dll: &str,
    secondary_dll: &str,
    viewport_text: &str,
    resolution: &str,
    mut measure: F,
) -> StatusLayout
where
    F: FnMut(&str) -> f32,
{
    let height = status_bar_height(window_w);
    let mut segments = Vec::new();
    let right_edge = window_w - STATUS_PAD_X;

    if height > STATUSBAR_H {
        let resolution_w = measure(resolution);
        let resolution_x = right_edge - resolution_w;
        push_status_segment(
            &mut segments,
            resolution_x,
            5.0,
            resolution,
            resolution_w,
            true,
            &mut measure,
        );

        let game_max = (resolution_x - STATUS_GAP - STATUS_LEFT_X).max(40.0);
        push_status_segment(
            &mut segments,
            STATUS_LEFT_X,
            5.0,
            game_status,
            game_max,
            false,
            &mut measure,
        );

        let viewport_max = (window_w * 0.45).max(120.0);
        let viewport_x = push_right_status_segment(
            &mut segments,
            right_edge,
            18.0,
            viewport_text,
            viewport_max,
            true,
            &mut measure,
        );

        let main_w = measure(main_dll);
        let secondary_w = measure(secondary_dll);
        let available = (viewport_x - STATUS_GAP - STATUS_LEFT_X).max(0.0);
        let (show_main, show_secondary) = if available
            >= main_w + STATUS_GAP + secondary_w + STATUS_GAP + STATUS_GAME_MIN_W
        {
            (true, true)
        } else if available >= main_w + STATUS_GAP + STATUS_GAME_MIN_W {
            (true, false)
        } else {
            (false, false)
        };

        let mut x = STATUS_LEFT_X;
        if show_main {
            x = push_status_segment(
                &mut segments,
                x,
                18.0,
                main_dll,
                available,
                true,
                &mut measure,
            ) + STATUS_GAP;
        }
        if show_secondary {
            push_status_segment(
                &mut segments,
                x,
                18.0,
                secondary_dll,
                (available - (x - STATUS_LEFT_X)).max(0.0),
                true,
                &mut measure,
            );
        }
    } else {
        let resolution_w = measure(resolution);
        let resolution_x = right_edge - resolution_w;
        push_status_segment(
            &mut segments,
            resolution_x,
            5.0,
            resolution,
            resolution_w,
            true,
            &mut measure,
        );

        let viewport_max = (window_w * 0.34).clamp(80.0, 260.0);
        let viewport_x = push_right_status_segment(
            &mut segments,
            resolution_x - STATUS_GAP,
            5.0,
            viewport_text,
            viewport_max,
            true,
            &mut measure,
        );

        let main_w = measure(main_dll);
        let secondary_w = measure(secondary_dll);
        let left_available =
            (viewport_x - STATUS_GAP - STATUS_LEFT_X).max(STATUS_GAME_MIN_W);
        let (show_main, show_secondary) = if left_available
            >= STATUS_GAME_MIN_W + STATUS_GAP + main_w + STATUS_GAP + secondary_w
        {
            (true, true)
        } else if left_available >= STATUS_GAME_MIN_W + STATUS_GAP + main_w {
            (true, false)
        } else {
            (false, false)
        };

        let module_w = if show_secondary {
            main_w + STATUS_GAP + secondary_w
        } else if show_main {
            main_w
        } else {
            0.0
        };
        let game_max = (left_available - module_w - STATUS_GAP).max(40.0);
        let game_right = push_status_segment(
            &mut segments,
            STATUS_LEFT_X,
            5.0,
            game_status,
            game_max,
            false,
            &mut measure,
        );

        if show_main {
            let main_x = game_right + STATUS_GAP;
            let main_right = push_status_segment(
                &mut segments,
                main_x,
                5.0,
                main_dll,
                main_w,
                true,
                &mut measure,
            );
            if show_secondary {
                push_status_segment(
                    &mut segments,
                    main_right + STATUS_GAP,
                    5.0,
                    secondary_dll,
                    secondary_w,
                    true,
                    &mut measure,
                );
            }
        }
    }

    StatusLayout { height, segments }
}

/// 用户拖拽后的面板尺寸；`None` 表示继续使用窗口比例默认值。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PanelSizes {
    pub left_w: Option<f32>,
    pub right_w: Option<f32>,
    pub bottom_h: Option<f32>,
}

/// 当前正在拖拽的面板分隔条。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanelDragState {
    pub active: Option<PanelDrag>,
}

impl PanelDragState {
    pub fn begin(&mut self, drag: PanelDrag) {
        self.active = Some(drag);
    }

    pub fn end(&mut self) {
        self.active = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelDrag {
    Left,
    Right,
    Bottom,
}

/// 按鼠标位置计算拖拽后的面板尺寸；所有边界均为纯函数，便于回归测试。
pub fn dragged_panel_size(
    drag: PanelDrag,
    mouse: Vec2,
    w: f32,
    h: f32,
    left_w: f32,
    right_w: f32,
) -> f32 {
    match drag {
        PanelDrag::Left => {
            // 左侧面板从 x=GAP 开始；既有最大宽度与中央最小宽度共同限制拖拽上限。
            let center_max_w = w - GAP * 4.0 - right_w - CENTER_VIEWPORT_MIN_W;
            let max_w = LEFT_PANEL_MAX_W.min(center_max_w.max(LEFT_PANEL_MIN_W));
            (mouse.x - GAP).clamp(LEFT_PANEL_MIN_W, max_w)
        }
        PanelDrag::Right => {
            // 右侧面板贴右边缘，宽度 = 右边界 - 鼠标 x。
            let center_max_w = w - GAP * 4.0 - left_w - CENTER_VIEWPORT_MIN_W;
            let max_w = RIGHT_PANEL_MAX_W.min(center_max_w.max(RIGHT_PANEL_MIN_W));
            (w - GAP - mouse.x).clamp(RIGHT_PANEL_MIN_W, max_w)
        }
        PanelDrag::Bottom => {
            // 底部面板从状态栏上方开始；既有最大高度与侧栏最小高度共同限制上限。
            let status_h = status_bar_height(w);
            let side_max_h = h
                - TOPBAR_H
                - TOOLBAR_H
                - status_h
                - GAP * 4.0
                - SIDE_VIEWPORT_MIN_H;
            let max_h = BOTTOM_PANEL_MAX_H.min(side_max_h.max(BOTTOM_PANEL_MIN_H));
            (h - status_h - GAP - mouse.y).clamp(BOTTOM_PANEL_MIN_H, max_h)
        }
    }
}

pub fn layout(w: f32, h: f32) -> Layout {
    layout_with_sizes(w, h, PanelSizes::default())
}

pub fn layout_with_sizes(w: f32, h: f32, sizes: PanelSizes) -> Layout {
    let top = Rect::new(0.0, 0.0, w, TOPBAR_H);
    let toolbar = Rect::new(0.0, TOPBAR_H, w, TOOLBAR_H);
    let status_h = status_bar_height(w);
    let status = Rect::new(0.0, h - status_h, w, status_h);

    let default_bottom_h = (h * 0.26).clamp(BOTTOM_PANEL_MIN_H, BOTTOM_PANEL_MAX_H);
    let bottom_h = sizes
        .bottom_h
        .unwrap_or(default_bottom_h)
        .clamp(BOTTOM_PANEL_MIN_H, BOTTOM_PANEL_MAX_H);
    let bottom = Rect::new(GAP, status.y - GAP - bottom_h, w - GAP * 2.0, bottom_h);

    let default_left_w = (w * 0.21).clamp(LEFT_PANEL_MIN_W, LEFT_PANEL_MAX_W);
    let default_right_w = (w * 0.24).clamp(RIGHT_PANEL_MIN_W, RIGHT_PANEL_MAX_W);
    let mut left_w = sizes
        .left_w
        .unwrap_or(default_left_w)
        .clamp(LEFT_PANEL_MIN_W, LEFT_PANEL_MAX_W);
    let mut right_w = sizes
        .right_w
        .unwrap_or(default_right_w)
        .clamp(RIGHT_PANEL_MIN_W, RIGHT_PANEL_MAX_W);

    // 窗口过窄时优先保证两侧最小尺寸；正常 880×560 最小窗口下不会触发重叠。
    let max_left_w =
        (w - GAP * 4.0 - right_w - CENTER_VIEWPORT_MIN_W).max(LEFT_PANEL_MIN_W);
    left_w = left_w.min(max_left_w);
    let max_right_w =
        (w - GAP * 4.0 - left_w - CENTER_VIEWPORT_MIN_W).max(RIGHT_PANEL_MIN_W);
    right_w = right_w.min(max_right_w);

    let side_top = toolbar.bottom() + GAP;
    let side_bottom = bottom.y - GAP;
    let side_h = (side_bottom - side_top).max(SIDE_VIEWPORT_MIN_H);

    let left = Rect::new(GAP, side_top, left_w, side_h);
    let right = Rect::new(w - GAP - right_w, side_top, right_w, side_h);
    let center = Rect::new(
        left.right() + GAP,
        side_top,
        (right.x - left.right() - GAP * 2.0).max(CENTER_VIEWPORT_MIN_W),
        side_h,
    );

    Layout {
        top,
        toolbar,
        left,
        right,
        center,
        bottom,
        status,
    }
}

/// B21 视口轴拖拽的运行期状态。拖拽期间只改内存 transform；松手才写场景文件。
#[derive(Clone, Copy, Debug)]
struct GizmoDragState {
    entity: EntityId,
    mode: GizmoMode,
    axis: GizmoAxis,
    /// 拖拽起始的世界位置 / 世界 yaw / 世界缩放（含父链累加）。
    start_world_pos: [f32; 3],
    start_world_yaw: f32,
    start_world_scale: [f32; 3],
    /// 缩放拖拽的起始局部缩放（`Transform.scale` 是局部量）。
    start_scale: [f32; 3],
    /// 本次拖拽保持不动的世界枢轴（Pivot＝实体枢轴世界位置；Center＝包围盒中心）。
    pivot_world: [f32; 3],
    /// 父实体世界变换；根实体为 None。世界结果写回前反解为局部 transform。
    parent: Option<([f32; 3], f32, [f32; 3])>,
    /// 拖拽开始时的坐标系（拖拽期间不随工具栏切换 snap）。
    coord: CoordMode,
    start_mouse: [f32; 2],
    axis_screen: [f32; 2],
    /// 平移/缩放：世界单位/像素；旋转：弧度/像素。
    world_per_px: f32,
    committed: bool,
    /// P0-6：Collider2D 手柄拖拽载荷。`Some` 时 update/end 走碰撞体分支，
    /// 上面的 transform 字段闲置（仅为复用同一套按下/移动/松手状态机）。
    collider: Option<crate::collider_gizmo::ColliderDragPayload>,
}

/// 世界变换反解为局部 transform：与 `EntityWorld::world_transform` 的累加互逆。
fn world_to_local(
    parent: Option<([f32; 3], f32, [f32; 3])>,
    world_pos: [f32; 3],
    world_yaw: f32,
    world_scale: [f32; 3],
) -> ([f32; 3], f32, [f32; 3]) {
    match parent {
        None => (world_pos, world_yaw, world_scale),
        Some((parent_pos, parent_yaw, parent_scale)) => {
            let off = [
                world_pos[0] - parent_pos[0],
                world_pos[1] - parent_pos[1],
                world_pos[2] - parent_pos[2],
            ];
            let local_off = rotate_yaw_vec(-parent_yaw, off);
            let local_pos = [
                local_off[0] / parent_scale[0],
                local_off[1] / parent_scale[1],
                local_off[2] / parent_scale[2],
            ];
            let local_scale = [
                world_scale[0] / parent_scale[0],
                world_scale[1] / parent_scale[1],
                world_scale[2] / parent_scale[2],
            ];
            (local_pos, world_yaw - parent_yaw, local_scale)
        }
    }
}

/// Project 面板文件类型角标（字母 + 颜色），与 Unity 的类型图标同义。
fn project_file_badge(name: &str) -> (&'static str, u32) {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "becf" => ("B", ACCENT),
        "lua" => ("L", OK),
        "py" => ("Py", INFO),
        "cs" => ("C#", WARN),
        "bscene" => ("S", TEXT_MUTED),
        "png" | "jpg" | "jpeg" | "bmp" | "tga" => ("T", OK),
        "obj" | "gltf" | "glb" => ("M", WARN),
        "ogg" | "wav" | "opus" => ("A", INFO),
        "json" | "toml" => ("{}", TEXT_FAINT),
        _ => ("·", TEXT_FAINT),
    }
}

/// 相机视锥 8 个世界角点：先近平面 4 点（左上/右上/右下/左下），再远平面 4 点。
///
/// 朝向沿用引擎实体约定：前向 `(sin yaw, 0, cos yaw)`，右向 `(cos yaw, 0, -sin yaw)`，
/// 上向 `+Y`（实体 Transform 只有 yaw，没有 roll/pitch；与 [`CameraComp::resolve_world`] 一致）。
/// `aspect` 由视口宽高比给出；退化值（<=0）时按 16:9 处理。
fn camera_frustum_corners(
    fov_y: f32,
    near: f32,
    far: f32,
    aspect: f32,
    pos: [f32; 3],
    yaw: f32,
) -> [[f32; 3]; 8] {
    let fwd = [yaw.sin(), 0.0, yaw.cos()];
    let right = [yaw.cos(), 0.0, -yaw.sin()];
    let aspect = if aspect > 1e-4 { aspect } else { 16.0 / 9.0 };
    let tan_half = (fov_y * 0.5).tan().abs().max(1e-4);
    let near = near.max(0.01);
    let far = far.max(near + 0.01);
    let mut out = [[0.0f32; 3]; 8];
    for (i, d) in [near, far].iter().enumerate() {
        let half_h = tan_half * *d;
        let half_w = half_h * aspect;
        let cx = pos[0] + fwd[0] * *d;
        let cy = pos[1] + fwd[1] * *d;
        let cz = pos[2] + fwd[2] * *d;
        // 角点顺序：左上、右上、右下、左下（屏幕语义，便于连线）。
        let corners = [(-1.0f32, 1.0f32), (1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)];
        for (j, (sx, sy)) in corners.iter().enumerate() {
            out[i * 4 + j] = [
                cx + right[0] * half_w * sx,
                cy + half_h * sy,
                cz + right[2] * half_w * sx,
            ];
        }
    }
    out
}

/// 内置脚本编辑器的会话状态（Unity 之外的增强：写盘格式不变，外部 IDE 仍可打开）。
pub struct ScriptEditorState {
    pub buf: crate::editor_script::CodeBuffer,
    pub hl: crate::editor_script::HighlightState,
    /// C# 保存后的预检查结果：`(ok, 每行 文件:行:列 消息)`。
    pub precheck: Option<(bool, Vec<String>)>,
    /// 光标闪烁计时（秒）。
    pub caret_t: f32,
    /// E（2026-12-14）：滚轮小数余量（触控板像素级 wheel 累计，避免小增量被丢）。
    pub scroll_accum: f32,
}

/// Project 面板的一行（目录或文件；由 [`crate::asset_db::AssetDb`] 的条目派生，
/// 不另建一套扫描）。
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectRow {
    /// 项目相对路径（含扩展名；目录不带尾斜杠）。
    pub rel: String,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
}

/// Hierarchy 拖拽改父会话（K：把实体 A 拖到 B 上 → `Reparent(A, B)`）。
#[derive(Clone, Debug)]
pub struct HierDrag {
    /// 被拖动的实体。
    pub entity: EntityId,
    /// 按下时的鼠标位置；移动超过阈值后才判定为拖拽。
    pub start: Vec2,
    /// 是否已越过拖拽阈值。
    pub active: bool,
    /// 当前鼠标下的目标父实体（`None` = 根级 / 面板外）。
    pub target: Option<EntityId>,
    /// 本帧落点是否合法（成环/挂自己 = false，松开时拒绝）。
    pub valid: bool,
    /// 落点提示文案（"松开挂到 X 下" / "禁止：…"）。
    pub hint: String,
}

/// Project 面板资产拖拽会话（把模型从 Project 拖到 Hierarchy/Scene 实例化）。
#[derive(Clone, Debug)]
pub struct ProjectDragState {
    /// 项目相对路径（含扩展名，`/` 分隔）。
    pub rel: String,
    /// 按下时的鼠标位置；移动超过阈值后才判定为拖拽，避免与单击/双击冲突。
    pub start: Vec2,
    /// 是否已越过拖拽阈值（true=正在拖拽，松开即按落点投放）。
    pub active: bool,
}

/// Mesh 检查器“选择模型”弹出列表的临时 UI 状态（不进撤销/序列化）。
#[derive(Clone, Debug)]
pub struct MeshPickerState {
    /// 正在编辑的实体。
    pub entity: EntityId,
    /// 触发按钮/字段锚点（屏幕坐标）。
    pub anchor: Rect,
    /// 弹出面板矩形（点击外部关闭用）。
    pub panel: Rect,
    /// 可选项：(项目相对路径, 行矩形)。
    pub rows: Vec<(String, Rect)>,
    /// H（2026-12-14）：模型列表滚动偏移（px）。此前列表超过 260px 面板的部分
    /// 既画到面板外（糊在下面的检查器上）又点不到。
    pub scroll: f32,
    /// 内容总高（含标题栏 24px），用于滚轮夹紧。
    pub content_h: f32,
    /// 全部可选模型（滚动时按偏移重算 `rows`）。
    pub models: Vec<String>,
}

/// Project 面板「新建脚本」的四种语言（Unity 的 Create > C# Script 对应本引擎的四种后端）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptKind {
    CSharp,
    Becf,
    Lua,
    Python,
}

impl ScriptKind {
    fn ext(self) -> &'static str {
        match self {
            ScriptKind::CSharp => "cs",
            ScriptKind::Becf => "becf",
            ScriptKind::Lua => "lua",
            ScriptKind::Python => "py",
        }
    }

    fn label(self) -> &'static str {
        match self {
            ScriptKind::CSharp => "C# Script",
            ScriptKind::Becf => "BECF Script",
            ScriptKind::Lua => "Lua Script",
            ScriptKind::Python => "Python Script",
        }
    }

    /// 新建脚本的模板（保证新文件能被对应后端直接解析：类名/BECF 顶层函数/Lua/Python 都合法）。
    fn template(self, stem: &str) -> String {
        match self {
            ScriptKind::CSharp => format!(
                "// {stem}.cs —— 新建 C# 脚本\nusing System;\n\npublic static class {cls}\n{{\n    public static void Run()\n    {{\n    }}\n}}\n",
                cls = cs_ident(stem)
            ),
            ScriptKind::Becf => {
                format!("// {stem}.becf —— 新建 BECF 脚本\n\nfn {fn_name}() {{\n}}\n", fn_name = becf_ident(stem))
            }
            ScriptKind::Lua => format!("-- {stem}.lua —— 新建 Lua 脚本\n\nlocal M = {{}}\n\nfunction M.run()\nend\n\nreturn M\n"),
            ScriptKind::Python => format!("# {stem}.py —— 新建 Python 脚本\n\n\ndef run():\n    pass\n"),
        }
    }
}

/// 把文件名转成合法 C# 标识符（非法字符折成 `_`，数字开头加前缀）。
fn cs_ident(stem: &str) -> String {
    let mut out = String::new();
    for (i, c) in stem.chars().enumerate() {
        if c.is_alphanumeric() || c == '_' {
            if i == 0 && c.is_ascii_digit() {
                out.push('_');
            }
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "NewScript".to_string()
    } else {
        out
    }
}

/// BECF 顶层函数名（与 C# 同规则即可，BECF 标识符允许中文）。
fn becf_ident(stem: &str) -> String {
    let cleaned: String = stem
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '_' { c } else { '_' })
        .collect();
    if cleaned.is_empty() {
        "new_script".to_string()
    } else {
        cleaned
    }
}

/// Project 面板的模态对话框（新建文件夹 / 新建脚本 / 重命名 / 删除确认）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectDialogKind {
    NewFolder,
    NewScript(ScriptKind),
    Rename,
    Delete,
    /// J（3D 收口）：把实体子树另存为预制体（落 `prefabs/<name>.bscene`）。
    NewPrefab(EntityId),
    /// 2D 收口（2026-12-14）：新建场景（落 `scenes/<name>.bscene` + 写 `project.json` 场景列表）。
    NewScene,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectDialog {
    pub kind: ProjectDialogKind,
    /// 目标目录（项目相对，空串 = 项目根）。
    pub dir: String,
    /// 输入框草稿（新建时的名字 / 重命名后的名字）。
    pub name: String,
    /// 重命名/删除的目标（项目相对路径）。
    pub target: String,
    pub error: Option<String>,
}

/// 右键菜单作用域（Unity 语义：空白处 = Create，实体上 = 实体操作）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtxScope {
    /// Hierarchy 空白：`Create` 子菜单。
    HierarchyBlank,
    /// Hierarchy 某个实体行：Create Empty Child / Rename / Duplicate / Delete。
    HierarchyEntity(EntityId),
    /// Project 空白：Create（Folder / Script…）/ Import / Reveal。
    ProjectBlank,
    /// Project 某个条目（相对路径）：Rename / Delete / Reimport / Reveal。
    ProjectEntry(usize),
}

/// 右键菜单一项。`action == ""` 视为分隔线（不可点）。
#[derive(Clone, Debug, PartialEq)]
pub struct CtxItem {
    pub label: String,
    pub action: &'static str,
    pub enabled: bool,
    pub children: Vec<CtxItem>,
}

impl CtxItem {
    fn new(label: &str, action: &'static str) -> Self {
        Self {
            label: label.to_string(),
            action,
            enabled: true,
            children: Vec::new(),
        }
    }

    fn off(label: &str, action: &'static str) -> Self {
        Self {
            label: label.to_string(),
            action,
            enabled: false,
            children: Vec::new(),
        }
    }

    fn sub(label: &str, action: &'static str, children: Vec<CtxItem>) -> Self {
        Self {
            label: label.to_string(),
            action,
            enabled: true,
            children,
        }
    }

    fn sep() -> Self {
        Self {
            label: String::new(),
            action: "",
            enabled: false,
            children: Vec::new(),
        }
    }

    fn is_sep(&self) -> bool {
        // 分隔线：无标签、无动作、无子项；带子项的父项 action 为空，不能算分隔线。
        self.action.is_empty() && self.label.is_empty() && self.children.is_empty()
    }
}

/// 右键菜单状态（Hierarchy / Project 共用；子菜单一级）。
#[derive(Clone, Debug, PartialEq)]
pub struct CtxMenu {
    pub scope: CtxScope,
    pub anchor: Vec2,
    pub items: Vec<CtxItem>,
    pub panel: Rect,
    pub open_sub: Option<usize>,
    pub sub_panel: Rect,
    /// 打开当帧的帧号：同一帧的右键不得立刻把菜单关掉。
    pub opened_frame: u64,
}

/// Unity 语义中心视口标签。
///
/// - [`ViewportTab::Scene`]：编辑器相机 + 编辑叠加层（gizmo/选框/网格）。
/// - [`ViewportTab::Game`]：运行画面（game camera + HUD），不画 Scene gizmo/工具条。
///
/// 进入 Play **不自动切换**标签（Unity 默认保留当前标签）；只有用户点 Game 才显示
/// 运行场景。Edit 态恒为 Scene。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewportTab {
    #[default]
    Scene,
    Game,
}

/// chrome 绘制阶段（CPU 软渲染路径两阶段；GPU 路径用 [`ChromePhase::Full`]）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChromePhase {
    /// 清屏/背景 + 输入 + 全部面板（GPU 路径；中心背景透明）。
    #[default]
    Full,
    /// 仅清屏/画背景后返回（世界渲染前调用）。
    BackgroundOnly,
    /// 跳过清屏/背景，只做输入与面板（视口叠加层之后调用，保证面板最后覆盖）。
    PanelsOnly,
}

/// 2D 收口（2026-12-14）：Project 面板的 PNG 贴图预览弹窗状态。
///
/// 像素已解码成 `0xAARRGGBB`（与 `Framebuffer::blit` 同口径），alpha<8 记为洋红透明键，
/// 于是预览里的透明区和精灵实际渲染的透明区一致。
pub struct TexPreview {
    pub rel: String,
    pub w: u32,
    pub h: u32,
    pub px: Vec<u32>,
    /// 解码失败时的红字（弹窗里显示，不静默吞掉）。
    pub err: Option<String>,
    /// 「已武装」门控：打开弹窗的那一帧**不能**按「点窗外」关闭。
    ///
    /// `draw()` 的绘制顺序是「底部面板先画、覆盖层后画」：项目面板里双击 png
    /// 会在同一帧把 `tex_preview = Some(..)`，紧接着末尾的 `draw_tex_preview`
    /// 立刻跑到，此时 `ui.input.mouse_pressed[0]` 仍是那次双击的按下、鼠标也还
    /// 停在项目面板上 → `click_out` 恒真 → 弹窗当帧被丢弃（用户看到的「闪一下」）。
    /// 所以创建时为 `false`，`draw_tex_preview` 见到 `false` 就跳过「点窗外」判定，
    /// 并在该帧末尾置 `true`（等价于吃掉开窗那一次按下）。「关闭」按钮与 Esc
    /// 不受此门控影响，否则按钮第一帧点不动。
    pub armed: bool,
}

/// 教程（2026-12-14）：编辑器「帮助 → 教程」模态面板状态。
///
/// 正文**只**来自 [`crate::guides`]（编译期内嵌 `docs/**/*.md`），面板自己不做任何
/// 文档存储；左列表走现成的 `list_wheel` 滚动/命中，右侧正文按行级 Markdown 渲染。
pub struct GuidePanel {
    /// 当前选中教程在 `guides::GUIDES` 里的下标。
    sel: usize,
    /// 正文纵向滚动（像素）。
    scroll: f32,
    /// 左列表滚动（像素）。
    list_scroll: f32,
    /// 搜索框文本（按 id / 标题过滤；走 `Input::text` 那套输入通道）。
    query: String,
    /// 已经画过的帧数：用来吃掉"打开它那一下的鼠标按下"（否则点菜单的
    /// `mouse_pressed` 会在同一帧被当成"点窗外"把面板立刻关掉）。
    age: u32,
    /// 折行缓存键：`(选中下标, 正文可用宽度取整)`；变化时重建 `lines`。
    cache_key: (usize, i32),
    /// 折行后的渲染行（已去掉 `#`/`**`，带样式与缩进）。
    lines: Vec<GuideLine>,
}

/// 一行渲染结果的样式。行级处理，够用且不引外部 Markdown 库。
#[derive(Clone, Copy, PartialEq)]
enum GuideStyle {
    /// 空行/分隔（只占高度）。
    Gap,
    /// `# ` 一级标题。
    H1,
    /// `## ` 二级标题。
    H2,
    /// `### ` 及更深标题。
    H3,
    /// 普通段落。
    Body,
    /// `- `/`* `/`1. ` 列表项。
    List,
    /// ``` 代码块内的一行。
    Code,
    /// `> ` 引用 / 表格行。
    Quote,
    /// `---` 分隔线。
    Rule,
}

/// 折行后的一行：样式 + 缩进 + 该行字号（高度由样式推导）。
struct GuideLine {
    text: String,
    style: GuideStyle,
    /// 左缩进（像素）。
    indent: f32,
    /// 列表项标记（`•` / `1.`），正文行为空。
    marker: String,
}

pub struct Editor {
    pub open: bool,
    /// 旧版扁平场景节点行号（仅 `entity_model=None` 的 legacy 层级/Inspector 使用）。
    /// 新 EntityId 层级（`entity_model=Some`）的唯一选择真相是
    /// `entity_selection_set` + `entity_selection`；model 模式下不得再用 runtime
    /// world 位置或视口 node 下标回写本字段（node 序号与 EntityId 不同空间）。
    pub sel_hier: usize,
    pub sel_tab: usize,
    pub tool: usize,
    /// 项目维度（`project.json` 的 template）：由项目决定，2D 项目不可切到 3D。
    pub dimension: ProjectDimension,
    pub mode_3d: bool,
    pub snap: bool,
    pub show_grid: bool,
    /// P0-6：2D Collider2D 线框叠加开关（默认开；环境变量
    /// `BECF_EDITOR_COLLIDER_GIZMO=0` 可强制关闭，优先级高于此 UI 开关）。
    pub show_collider_gizmo: bool,
    pub logs: Vec<LogLine>,
    pub sel_asset: usize,
    pub hover_scene: bool,
    pub caps: CapabilityRegistry,
    pub cap_state: CapabilityState,
    /// 第三轮收口：Scene 视图 GPU 场景通道本帧统计 `(draw_calls, tris, gpu_us)`。
    /// 由宿主在 `edit_render.draw(...)` 之后每帧注入；`None` 表示本帧不是 GPU 场景通道
    /// （CPU/旧路径），stats_overlay 回退读 `fb.gpu_draw_calls()`。
    pub scene_gpu_stats: Option<(u64, u64, u64)>,
    pub cap_panel: CapabilityPanel,
    pub runtime: RenderRuntimeStatus,
    /// 编辑器进程内时钟，用于给面板投递的日志打 mm:ss 时间戳。
    pub started_at: std::time::Instant,
    /// 视口相机（缩放/平移/环绕状态）。
    pub viewport: ViewportCam,
    /// 左键拾取后由宿主返回的选中包围盒（屏幕坐标），在场景叠加层绘制。
    pub pick_rect: Option<Rect>,
    /// 视口拾取/相机的可读提示（GAP 或最近一次操作结果）。
    pub pick_hint: Option<String>,
    /// 进入运行前的阻塞错误面板（来自 game.editor_errors）。
    pub error_modal: Option<Vec<String>>,
    /// 用户已确认关闭当前错误集合；错误集合变化时自动复位。
    pub error_ack: bool,
    /// 错误模态长文本滚动偏移（像素）。
    pub error_scroll: f32,
    /// 顶部菜单展开下标。
    pub menu_open: Option<usize>,
    /// “关于”模态。
    pub about_open: bool,
    /// 搜索框文本（当前 app.rs 未把键盘字符喂给 Input.text，仅展示禁用态）。
    pub search: String,
    /// 当前打开的项目名（由宿主在进入项目时通过 [`Editor::set_project`] 注入）。
    pub project_name: String,
    /// 当前渲染后端短标识（gl/vk/cpp/rust），标题栏显示“项目名 · 后端”。
    pub project_backend: String,
    /// 用户拖拽后的面板尺寸；未拖拽的方向继续按窗口比例计算。
    pub panel_sizes: PanelSizes,
    /// 面板分隔条拖拽状态。
    pub panel_drag: PanelDragState,
    /// 最近一次写入启动日志的面板尺寸，避免每帧重复输出。
    logged_panel: Option<(f32, f32, f32)>,
    /// B20 实体编辑器模型。默认 `None`：未设置 `BECF_EDITOR_ENTITY_MODEL=1`
    /// 时完全走旧 `game.hierarchy()/inspect()` 路径。
    entity_model: Option<EditorModel>,
    /// 实体命令撤销/重做历史。
    entity_history: CommandHistory,
    /// 当前实体选中项（实体 id，不是旧层级行下标）。
    entity_selection: Option<EntityId>,
    /// 最近一次“单击选中的目标”（作用域 0=Hierarchy / 1=视口, 实体, 时刻），
    /// 只用于判定双击（Unity `Frame Selected` 入口）。不参与选择语义。
    last_click_target: Option<(u8, EntityId, std::time::Instant)>,
    /// P0-E 场景图标：是否显示（`BECF_EDITOR_ICONS=0` 初始关，`I` 键切换）。
    icon_visible: bool,
    /// P0-E 图标名称标签（`BECF_EDITOR_ICON_LABELS=0` 初始关，`L` 键切换）。
    icon_labels: bool,
    /// 上一帧图标的屏幕位置回执 `(实体, x, y)`：拾取时图标优先级最高。
    icon_screens: Vec<(u64, f32, f32)>,
    /// 场景是否有未保存改动（Unity 语义：拖拽/编辑只标脏，`Ctrl+S` 才写 `.bscene`）。
    scene_dirty: bool,
    /// 检查器内容滚动偏移（像素）：粒子模块化后字段多，必须能翻到最后一个模块。
    inspector_scroll: f32,
    /// 层级树展开集合。
    entity_expanded: HashSet<EntityId>,
    /// “添加组件”下拉是否展开。
    entity_add_open: bool,
    /// 最近一帧的添加组件下拉布局（供覆盖层绘制/命中）。
    entity_add_menu: Option<AddMenuLayout>,
    /// 最近一帧场景对象列表布局（B21 证据 JSON/自动化点击用）。
    last_hierarchy: Option<HierLayout>,
    /// 最近一帧“＋添加组件”按钮矩形。
    last_add_component_button: Option<Rect>,
    /// Physics 滑条拖拽会话：首次改动压撤销点，松手统一落盘。
    physics_drag: Option<(EntityId, String)>,
    /// 各面板最近一次输出的命中矩形签名，避免不同阶段互相覆盖导致每帧刷日志。
    entity_hierarchy_sig: String,
    entity_inspector_sig: String,
    entity_menu_sig: String,
    /// 右键上下文菜单（Hierarchy / Project 共用；None=关闭）。
    ctx_menu: Option<CtxMenu>,
    /// 相机 3D 视锥本帧是否画出（证据 JSON：camera_frustum_drawn）。
    camera_frustum_drawn: bool,
    /// 视锥未画出的原因（证据 JSON：camera_frustum_skipped_reason）。
    camera_frustum_reason: String,
    /// Project 面板：当前项目根（`BECF_PROJECT_ROOT` > 场景路径上溯 `project.json`）。
    project_root: Option<PathBuf>,
    /// 项目资产库（`asset_db` 扫描结果的缓存；root 变化才重建）。
    project_db: Option<crate::asset_db::AssetDb>,
    /// 缓存对应的项目根，用于判断是否需要重新扫描。
    project_db_root: Option<PathBuf>,
    /// Project 面板展开的目录集合（项目相对路径）。
    project_expanded: HashSet<String>,
    /// Project 面板选中条目（项目相对路径）。
    project_sel: Option<String>,
    /// Project 面板滚动行数。
    project_scroll: usize,
    /// Project 面板模态对话框（新建文件夹/脚本、重命名、删除确认）。
    project_dialog: Option<ProjectDialog>,
    /// Project 面板双击判定（路径 + 时刻）。
    project_last_click: Option<(String, std::time::Instant)>,
    /// Project 面板最近一帧可见文件行矩形（供拖拽按下命中；虚拟滚动只含可见行）。
    project_row_rects: Vec<(String, Rect)>,
    /// 正在进行的 Project 资产拖拽（None=无）。
    project_drag: Option<ProjectDragState>,
    /// K：Hierarchy 拖拽改父会话（`None` = 没在拖）。
    hier_drag: Option<HierDrag>,
    /// Mesh 检查器“选择模型”弹窗（None=关闭）。
    mesh_picker: Option<MeshPickerState>,
    /// 最近一帧 Mesh `segment` 字段右侧“…”按钮：(实体, 按钮矩形)。
    mesh_browse_rect: Option<(EntityId, Rect)>,
    /// 双击脚本产生的打开请求（`draw_script_editor` 消费）。
    script_open_request: Option<PathBuf>,
    /// E（2026-12-14）取证钩子：`BECF_EDITOR_SCRIPT_WHEEL=<tick>` 打开脚本后
    /// 每帧自动注入一格滚轮（正=向上，负=向下），用于窗口 dump 出「滚到底/到顶」两张图。
    script_wheel_pending: f32,
    /// B（2026-12-14）：本轮 Play 已记过的脚本错误原文（去重，避免两条通道刷重复行）。
    script_error_dedup: std::collections::HashSet<String>,
    /// 内置脚本编辑器会话（None=未打开）。
    script_edit: Option<ScriptEditorState>,
    /// 当前运行态（Edit / Play）。Play 由宿主 `playing` 标志同步。
    pub mode: EditorMode,
    /// 中心视口标签（Scene/Game）。Unity 语义：Edit / Play 都能切。
    pub viewport_tab: ViewportTab,
    /// 进入 Play 前的标签；Stop 后还原（Unity 语义：Play 强制切 Game，Stop 回 Scene）。
    pre_play_viewport_tab: Option<ViewportTab>,
    /// Play 期间用户是否手动点过 Scene/Game 标签；手动切过则 Stop 时尊重当前标签。
    play_tab_manual_switch: bool,
    /// P0（2026-12-14）：视口顶部标签条矩形（Scene/Game 底板），视口拾取前短路用。
    viewport_tab_strip: Option<Rect>,
    /// Game 视图本帧找不到主相机（Unity: "No cameras rendering"）。
    game_view_no_camera: bool,
    /// P0：本帧世界由谁画（`scene`=编辑器相机 / `game`=Play 场景主相机 /
    /// `preview`=Edit 态 Game 预览（脚本不跑）/ `none`）。显式枚举取代
    /// 旧代码用 `editor_view.is_some()` 猜"这一帧该谁负责"。
    last_world_source: &'static str,
    /// Play 中用户按过 Esc：只释放鼠标捕获，`playing` 不动；Game 视图内点击重新捕获。
    play_cursor_released: bool,
    /// 2D 收口（2026-12-14）：Project 面板双击 png 的贴图预览弹窗。
    tex_preview: Option<TexPreview>,
    /// 教程（2026-12-14）：帮助 → 教程 模态面板（正文来自 `crate::guides`）。
    guide_panel: Option<GuidePanel>,
    /// 菜单矩形诊断只打一次（`BECF_EDITOR_MENU_DEBUG=1`）。
    menu_debug_logged: bool,
    /// 进 Play 前的整场景快照；Stop 时据此精确还原。
    play_snapshot: Option<crate::entity::WorldSnapshot>,
    /// Play 的真实运行时（脚本/UI/精灵帧宿主）；Stop 时丢弃，不进快照。
    play_rt: Option<crate::scene_runtime::SceneRuntime>,
    /// 3D Animator → GPU 接缝（2026-12-16）：Play 期间推进 Animator/Animation
    /// 组件；算出的骨骼矩阵经 `animator_runtime::publish_poses` 发布给渲染器。
    play_anim: crate::animator_runtime::AnimatorDirector,
    /// Play 暂停（冻结模拟；Step 前进一帧）。
    play_paused: bool,
    /// 暂停态下的"前进一帧"请求（消费即清）。
    play_step_pending: bool,
    /// 已搬进编辑器日志面板的 `rt.log` 行数（增量搬运）。
    play_log_cursor: usize,
    /// 脚本错误日志文件路径（`logs/editor-script-errors.log`，懒计算）。
    script_error_log: Option<PathBuf>,
    /// Play 期间 2D 物理跨帧状态（触发边沿差分）。
    phys_state2d: crate::physics2d::Physics2DState,
    /// B21 最小刚体积分器的运行期速度；不序列化，Stop 时清空。
    physics_velocities: HashMap<EntityId, [f32; 3]>,
    /// 本次 Play 已累计的模拟时间（秒），供验收 JSON 对齐 t≈0/t≈1s。
    play_elapsed: f32,
    /// 自动化验收：启动后自动进入 Play 的延迟（秒）；不设置则不自动触发。
    auto_play_after: Option<f32>,
    /// 自动化验收：进入 Play 后自动 Stop 的模拟时间（秒）；不设置则不自动触发。
    auto_stop_after_play: Option<f32>,
    /// 自动化验收：Play 中自动按 Pause 的模拟时间（秒，`BECF_EDITOR_AUTO_PAUSE_AFTER_PLAY_MS`）。
    auto_pause_after_play: Option<f32>,
    /// 自动化验收：暂停后自动单步的帧数（`BECF_EDITOR_AUTO_STEP_FRAMES`）。
    auto_step_frames: u32,
    /// 尚未消费的自动单步帧数。
    auto_step_remaining: u32,
    /// 下一次自动单步的最早墙钟时刻（每步间隔 400ms，保证每步都被 dump 拍到）。
    auto_step_next: Option<std::time::Instant>,
    auto_play_requested: bool,
    auto_stop_requested: bool,
    auto_pause_requested: bool,
    /// Play 期间实际消费的单步次数（证据 JSON 用）。
    play_step_count: u64,
    /// 本帧脚本输入来源（`game`/`scene`/`edit`），证据 JSON 用。
    play_input_src: &'static str,
    /// 本帧 Play 画面实际使用的机位来源与位姿（`app.rs` 兜底渲染处回执）。
    ///
    /// 用来硬证「3D Play 用的是场景主相机（游戏相机），不是编辑器自由相机」：
    /// `src="game"` 来自 [`Editor::play_camera_descriptor`]（场景 Camera 组件 +
    /// 脚本每帧写回的位姿），`src="editor"` 才是 `EditorCamController` 的自由机位。
    last_play_render_cam: Option<(&'static str, EditorCamera)>,
    /// 已上报/落盘的脚本错误条数（证据 JSON 用）。
    script_error_count: usize,
    /// C（2026-12-14）：渲染诊断复选框状态（`BECF_RENDER_LOG=1` 时初始为勾上）。
    render_log_checkbox: bool,
    /// 播放期改动是否保留（Unity 的 "Keep changes"）；默认 false=丢弃。
    keep_play_changes: bool,
    /// Play 期间累计的实体改动次数（仅用于 Stop 日志）。
    play_edit_count: u32,
    /// B21 视口三轴 gizmo 拖拽状态；None 表示未拖拽。
    gizmo_drag: Option<GizmoDragState>,
    /// 最近一次视口矩形，供证据 JSON 与自动化读取。
    last_viewport: Option<Rect>,
    /// 编辑器帧计数（draw_chrome 每帧 +1）。
    frame_count: u64,
    /// 可选证据状态 JSON 输出路径（BECF_EDITOR_STATE_JSON）。
    evidence_path: Option<std::path::PathBuf>,
    /// 最近一帧宿主编辑器相机（证据 JSON 用）。
    last_camera: Option<EditorCamera>,
    /// 上一帧证据 JSON 里的选中 id，仅用于 BECF_GIZMO_DIAG 翻转日志。
    last_evidence_selection: Option<EntityId>,
    /// Unity 语义 Editor 自由相机控制器（Edit 态唯一视口相机；Play 冻结）。
    pub editor_cam: EditorCamController,
    /// 每个场景路径一份 Editor 位姿（key=场景路径/标识）。
    editor_poses: HashMap<String, EditorPose>,
    /// 当前场景 key（切场景时据此存旧取新）。
    editor_pose_key: Option<String>,
    /// 位姿表落盘路径（默认 `<cwd|exe>/state/editor_cameras.json`；
    /// 若 engine 侧已有同名/同结构落盘则与其对齐，不造第二个状态文件）。
    editor_pose_path: PathBuf,
    /// 位姿表是否有未落盘改动（松右键/切场景/Play/Stop 时写）。
    editor_pose_dirty: bool,
    /// 启动后是否已从磁盘加载过位姿表（只加载一次）。
    editor_poses_loaded: bool,
    /// 输入框是否有焦点（由 app 维护；true 时 WASD/QE 不驱动相机）。
    editor_text_focused: bool,
    /// Alt 修饰键是否按住（app 从 winit ModifiersChanged 跟踪）。
    editor_alt_held: bool,
    /// 进 Play 前的 Editor 位姿快照（Stop 逐字段还原 + 验收 diff）。
    play_editor_pose: Option<EditorPose>,
    /// Play + Scene 期间用户是否真正导航过 Scene。为 true 时 Stop 不再把
    /// 编辑器相机拉回进入 Play 前的快照（Scene 是独立编辑器视角）。
    play_scene_nav: bool,
    /// 导航证据 JSONL 输出（BECF_EDITOR_NAV_TRACE；None=不写）。
    nav_trace: Option<std::io::BufWriter<std::fs::File>>,
    /// 最近一次 Play 进入时的 Game 相机描述符（只读通道，证据用）。
    play_game_cam_before: Option<EditorCamera>,
    /// GAP 3.3 功能组：gizmo 坐标系（Unity Scene 视图 Local/Global；默认 Global）。
    coord_mode: CoordMode,
    /// GAP 3.4 功能组：gizmo 枢轴参考点（Unity Pivot/Center；默认 Pivot）。
    pivot_mode: PivotMode,
    // ── 功能组：多选 / Scene 框选（Unity Editor 语义；字段追加在结构体末尾，不重排既有字段）──
    /// 多选集合（点击顺序；层级高亮、gizmo 线框都读它）。
    ///
    /// `entity_selection` 是 Unity 语义的「活动对象」：单选时等于集合唯一元素；
    /// Shift/Ctrl 加选后是最后点击的那个（`add_to_selection`/`toggle_selection`），
    /// 而不是集合首元素。Inspector、碰撞手柄、F 聚焦读 `entity_selection`。
    /// 两份字段必须同时更新（见 `set_selection`/`add_to_selection`/`toggle_selection`），
    /// 且主选必须仍在集合内；`[select-sync]` 日志会在每次变更时校验这一点。
    ///
    /// GAP（未实现，不伪装）：gizmo 与 Inspector 仍只作用主选；多选整体移动/旋转/
    /// 缩放（Unity 多选包围盒 gizmo）未做，本次仅实现选择、框选、删除与复制。
    entity_selection_set: Vec<EntityId>,
    /// 框选拖拽起点（屏幕像素）；`Some` 表示左键处于潜在框选按下态。
    marquee_anchor: Option<Vec2>,
    /// 当前框选矩形（未超过拖拽阈值前为 `None`）。
    marquee_rect: Option<Rect>,
    /// 多选附加实体的屏幕选中框（每帧由世界 AABB 投影刷新；叠加层绘制用）。
    selection_rects: Vec<Rect>,
    // ── Inspector 就地编辑会话（UI 临时状态，不进撤销快照；撤销只覆盖已提交命令）──
    /// 名称就地重命名草稿；None 表示未在改名。
    inspector_rename: Option<RenameDraft>,
    /// 当前聚焦编辑的字段草稿（数值/文本/颜色/向量分量）。
    inspector_field: Option<FieldDraft>,
    /// 最近一帧聚焦字段控件矩形（失焦提交判定用）。
    inspector_focus_rect: Rect,
    /// 展开枚举下拉的字段：(实体, 组件, 字段名)。
    inspector_choice: Option<(EntityId, CompRef, &'static str)>,
    /// Add Component 菜单搜索词。
    add_menu_query: String,
    /// G（2026-12-14）：添加组件下拉的滚动偏移（px）；搜索词变化/重新打开时归零。
    add_menu_scroll: f32,
    /// H（2026-12-14）：层级树滚动偏移（px）。此前没有任何滚动字段：
    /// 长场景超出面板的部分被静默裁掉，既看不到也点不到。
    hierarchy_scroll: f32,
}

impl Default for Editor {
    fn default() -> Self {
        let caps = CapabilityRegistry::default_registry();
        let cap_state = CapabilityState::in_memory(&caps);
        let parse_ms = |name: &str| -> Option<f32> {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .map(|ms| ms / 1000.0)
        };
        Editor {
            open: true,
            sel_hier: 0,
            sel_tab: 1,
            tool: 1,
            dimension: ProjectDimension::Empty,
            mode_3d: true,
            snap: true,
            show_grid: true,
            show_collider_gizmo: true,
            logs: Vec::new(),
            sel_asset: 0,
            hover_scene: false,
            caps,
            cap_state,
            scene_gpu_stats: None,
            cap_panel: CapabilityPanel::new(),
            runtime: RenderRuntimeStatus::default(),
            started_at: std::time::Instant::now(),
            viewport: ViewportCam::default(),
            pick_rect: None,
            pick_hint: None,
            error_modal: None,
            error_ack: false,
            error_scroll: 0.0,
            menu_open: None,
            about_open: false,
            search: String::new(),
            project_name: "未命名项目".to_string(),
            project_backend: "gl".to_string(),
            panel_sizes: PanelSizes::default(),
            panel_drag: PanelDragState::default(),
            logged_panel: None,
            entity_model: None,
            entity_history: CommandHistory::new(),
            entity_selection: None,
            last_click_target: None,
            icon_visible: !matches!(std::env::var("BECF_EDITOR_ICONS"), Ok(v) if v == "0"),
            icon_labels: !matches!(
                std::env::var("BECF_EDITOR_ICON_LABELS"),
                Ok(v) if v == "0"
            ),
            icon_screens: Vec::new(),
            scene_dirty: false,
            inspector_scroll: 0.0,
            entity_expanded: HashSet::new(),
            entity_add_open: false,
            entity_add_menu: None,
            last_hierarchy: None,
            last_add_component_button: None,
            physics_drag: None,
            entity_hierarchy_sig: String::new(),
            entity_inspector_sig: String::new(),
            entity_menu_sig: String::new(),
            ctx_menu: None,
            camera_frustum_drawn: false,
            camera_frustum_reason: "no-selection".to_string(),
            project_root: None,
            project_db: None,
            project_db_root: None,
            project_expanded: HashSet::new(),
            project_sel: None,
            project_scroll: 0,
            project_dialog: None,
            project_last_click: None,
            project_row_rects: Vec::new(),
            project_drag: None,
            hier_drag: None,
            mesh_picker: None,
            mesh_browse_rect: None,
            script_open_request: std::env::var("BECF_EDITOR_OPEN_SCRIPT")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from),
            script_wheel_pending: std::env::var("BECF_EDITOR_SCRIPT_WHEEL")
                .ok()
                .and_then(|v| v.trim().parse::<f32>().ok())
                .unwrap_or(0.0),
            script_error_dedup: std::collections::HashSet::new(),
            script_edit: None,
            mode: EditorMode::Edit,
            viewport_tab: ViewportTab::Scene,
            pre_play_viewport_tab: None,
            play_tab_manual_switch: false,
            viewport_tab_strip: None,
            game_view_no_camera: false,
            last_world_source: "none",
            play_cursor_released: false,
            tex_preview: None,
            guide_panel: None,
            menu_debug_logged: false,
            play_snapshot: None,
            play_rt: None,
        play_anim: crate::animator_runtime::AnimatorDirector::new(),
            play_paused: false,
            play_step_pending: false,
            play_log_cursor: 0,
            script_error_log: None,
            phys_state2d: crate::physics2d::Physics2DState::default(),
            physics_velocities: HashMap::new(),
            play_elapsed: 0.0,
            auto_play_after: parse_ms("BECF_EDITOR_AUTO_PLAY_AFTER_MS"),
            auto_stop_after_play: parse_ms("BECF_EDITOR_AUTO_STOP_AFTER_MS"),
            auto_pause_after_play: parse_ms("BECF_EDITOR_AUTO_PAUSE_AFTER_PLAY_MS"),
            auto_step_frames: std::env::var("BECF_EDITOR_AUTO_STEP_FRAMES")
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(0),
            auto_step_remaining: 0,
            auto_step_next: None,
            auto_play_requested: false,
            auto_stop_requested: false,
            auto_pause_requested: false,
            play_step_count: 0,
            play_input_src: "edit",
            last_play_render_cam: None,
            script_error_count: 0,
            render_log_checkbox: std::env::var_os("BECF_RENDER_LOG")
                .is_some_and(|v| {
                    let s = v.to_string_lossy().to_ascii_lowercase();
                    !(s == "0" || s == "off" || s == "false")
                }),
            keep_play_changes: false,
            play_edit_count: 0,
            gizmo_drag: None,
            last_viewport: None,
            frame_count: 0,
            evidence_path: std::env::var("BECF_EDITOR_STATE_JSON")
                .ok()
                .map(std::path::PathBuf::from),
            last_camera: None,
            last_evidence_selection: None,
            editor_cam: EditorCamController::default(),
            editor_poses: HashMap::new(),
            editor_pose_key: None,
            editor_pose_path: std::env::var("BECF_EDITOR_CAM_JSON")
                .ok()
                .filter(|s| !s.is_empty())
                .map_or_else(|| becf_core::dev_dir(None, "state/editor_cameras.json"), PathBuf::from),
            editor_pose_dirty: false,
            editor_poses_loaded: false,
            editor_text_focused: false,
            editor_alt_held: false,
            play_editor_pose: None,
            play_scene_nav: false,
            nav_trace: std::env::var("BECF_EDITOR_NAV_TRACE")
                .ok()
                .and_then(|p| {
                    std::fs::File::create(&p)
                        .ok()
                        .map(std::io::BufWriter::new)
                }),
            play_game_cam_before: None,
            coord_mode: CoordMode::Global,
            pivot_mode: PivotMode::Pivot,
            entity_selection_set: Vec::new(),
            marquee_anchor: None,
            marquee_rect: None,
            selection_rects: Vec::new(),
            inspector_rename: None,
            inspector_field: None,
            inspector_focus_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
            inspector_choice: None,
            add_menu_query: String::new(),
            add_menu_scroll: 0.0,
            hierarchy_scroll: 0.0,
        }
    }
}

impl Editor {
    /// 从项目配置发现并加载能力参数；App 启动时使用。
    pub fn with_project_config() -> Self {
        let mut editor = Self::default();
        editor.cap_state = CapabilityState::discover(&editor.caps);
        // 启动即把能力配置里可即时生效的渲染项应用到运行时（tex_filter → GPU 采样器）。
        crate::caps::apply_runtime_overrides(&editor.cap_state);
        // B20 实体编辑器模型：默认启用（Unity 式 Hierarchy/Inspector/Scene）。
        // 需要回退旧 `game.hierarchy()/inspect()` 路径时显式设 `BECF_EDITOR_ENTITY_MODEL=0`。
        let entity_model_on = std::env::var("BECF_EDITOR_ENTITY_MODEL")
            .map(|v| !(v == "0" || v.eq_ignore_ascii_case("false")))
            .unwrap_or(true);
        if entity_model_on {
            editor.entity_model = Some(EditorModel::new("editor"));
            editor.log(
                "00:00",
                LogLevel::Info,
                "实体编辑器模型已启用（默认；BECF_EDITOR_ENTITY_MODEL=0 可回退旧层级）",
            );
            // 验收/自动化：启动即打开指定实体场景（`BECF_EDITOR_OPEN_SCENE=<path>`）。
            // 未设置时保持空白场景，行为与之前完全一致。
            if let Ok(p) = std::env::var("BECF_EDITOR_OPEN_SCENE") {
                let loaded = editor
                    .entity_model
                    .as_mut()
                    .map(|m| m.load_scene_from(&p))
                    .unwrap_or_else(|| Err("实体模型未启用".to_string()));
                match loaded {
                    Ok(path) => {
                        eprintln!("[entity-ui] 启动即打开实体场景 {}", path.display());
                        editor.log(
                            "00:00",
                            LogLevel::Ok,
                            &format!("已打开实体场景: {}", path.display()),
                        );
                        // 自动化验收钩子：BECF_EDITOR_AUTOSELECT=1 时选中第一个活动实体，
                        // 避免依赖层级行点击时序。不设置时行为不变。
                        // BECF_EDITOR_AUTOSELECT_ID=<u64> 时改为选中指定 id（gizmo 验收用）。
                        if std::env::var_os("BECF_EDITOR_AUTOSELECT").is_some()
                            || std::env::var_os("BECF_EDITOR_AUTOSELECT_ID").is_some()
                            || std::env::var_os("BECF_EDITOR_AUTOSELECT_NAME").is_some()
                        {
                            let want_id = std::env::var("BECF_EDITOR_AUTOSELECT_ID")
                                .ok()
                                .and_then(|s| s.trim().parse::<u64>().ok())
                                .map(crate::entity::EntityId);
                            // 按实体名自动选中（窗口 dump 脚本 -Select <名字> 用）。
                            // 注意：场景 node 序号不等于运行时 EntityId（prefab/插入顺序
                            // 会重排），因此不能在脚本侧用 node 下标反推 id。
                            let want_name = std::env::var("BECF_EDITOR_AUTOSELECT_NAME")
                                .ok()
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty());
                            let picked = editor.entity_model.as_ref().and_then(|m| {
                                m.world
                                    .entities
                                    .iter()
                                    .find(|e| {
                                        if !e.active || !e.visible {
                                            return false;
                                        }
                                        if let Some(want) = want_id {
                                            e.id == want
                                        } else if let Some(name) = &want_name {
                                            e.name == *name
                                        } else {
                                            true
                                        }
                                    })
                                    .map(|e| e.id)
                            });
                            if let Some(id) = picked {
                                editor.select_entity_id(id);
                                eprintln!(
                                    "[gizmo-diag] autoselect id={id:?} name={want_name:?}"
                                );
                            } else if want_id.is_some() || want_name.is_some() {
                                eprintln!(
                                    "[gizmo-diag] autoselect 指定 id/name 未找到或不可见: \
                                     id={want_id:?} name={want_name:?}"
                                );
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("[entity-ui] 启动打开场景失败: {e}");
                        editor.log("00:00", LogLevel::Error, &format!("场景打开失败: {e}"));
                    }
                }
            }
        }
        // 自动化验收钩子：BECF_EDITOR_INIT_POSE="x,y,z,yaw,pitch,pivotx,pivoty,pivotz"
        // 启动即把自由相机放到指定机位（在场景 key 恢复之前；若该 key 有存档仍会被覆盖）。
        if let Ok(s) = std::env::var("BECF_EDITOR_INIT_POSE") {
            let nums: Vec<f32> = s
                .split(',')
                .filter_map(|tok| tok.trim().parse::<f32>().ok())
                .collect();
            if nums.len() == 8 {
                editor.editor_cam.set_pose(EditorPose::new(
                    [nums[0], nums[1], nums[2]],
                    nums[3],
                    nums[4],
                    [nums[5], nums[6], nums[7]],
                ));
                eprintln!(
                    "[editor-cam] INIT_POSE 已应用 pos=[{:.3},{:.3},{:.3}] yaw={:.4} pitch={:.4}",
                    nums[0], nums[1], nums[2], nums[3], nums[4]
                );
            } else {
                eprintln!("[editor-cam] INIT_POSE 格式错误（需 8 个逗号分隔数）: {s}");
            }
        }
        // 项目维度：按 `project.json` 的 template 落定视图模式（2D 项目启动即 2D 正交，
        // 且不受上次状态/环境变量影响）。
        editor.reload_project_dimension();
        // 自动化钩子（只改视图模式，不改项目维度）：BECF_EDITOR_VIEW=2d 让 3D/空项目
        // 直接进 2D 平面正交视图；2D 项目仍然拒绝切 3D。
        if let Ok(v) = std::env::var("BECF_EDITOR_VIEW") {
            let want2d = matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "2d" | "2" | "mode2d" | "ortho"
            );
            if !want2d || editor.mode_3d {
                let _ = editor.set_mode_3d(!want2d);
            }
        }
        if let Some(cam) = editor.editor_camera_descriptor() {
            eprintln!(
                "[editor-view] dimension={} mode_3d={} projection={} ortho_half_h={:?} eye=({:.3},{:.3},{:.3}) target=({:.3},{:.3},{:.3})",
                editor.dimension.template(),
                editor.mode_3d,
                if cam.is_ortho() { "ortho" } else { "persp" },
                cam.ortho_half_h,
                cam.eye.x,
                cam.eye.y,
                cam.eye.z,
                cam.target.x,
                cam.target.y,
                cam.target.z
            );
        }
        editor
    }

    /// 宿主在打开项目后注入标题栏信息（项目名 + 实际渲染后端）。
    /// 运行期打开场景（项目中心打开项目后由宿主调用）。
    ///
    /// 与启动期的 `BECF_EDITOR_OPEN_SCENE` 等价，但可在任意时刻切场景。
    pub fn open_scene_path(&mut self, path: impl AsRef<std::path::Path>) -> Result<std::path::PathBuf, String> {
        let m = self
            .entity_model
            .as_mut()
            .ok_or_else(|| "实体编辑器模型未启用（BECF_EDITOR_ENTITY_MODEL=1）".to_string())?;
        let p = m.load_scene_from(path)?;
        self.log("00:00", LogLevel::Ok, &format!("已打开场景: {}", p.display()));
        Ok(p)
    }

    pub fn set_project(&mut self, name: impl Into<String>, backend: impl Into<String>) {
        self.project_name = name.into();
        self.project_backend = backend.into();
    }

    /// 注入项目根目录（Project 面板据此扫描资产树；Unity 的 Project 窗口同义）。
    ///
    /// 由宿主在打开项目时调用（`App::open_hub_project`）。传入无效路径时清空缓存，
    /// 不假装有项目。
    pub fn set_project_root(&mut self, root: impl Into<PathBuf>) {
        let root = root.into();
        if root.join("project.json").is_file() {
            self.project_root = Some(root.clone());
            self.reload_project_dimension();
            self.project_db_root = None; // 下一帧强制重扫
            self.project_db = None;
            self.project_sel = None;
            self.project_scroll = 0;
            // Unity 的 Project 窗口默认展开一级目录，这里同样展开 scripts/scenes/assets。
            for dir in crate::asset_db::SCAN_DIRS {
                self.project_expanded.insert(dir.to_string());
            }
        } else {
            self.project_root = None;
            self.project_db = None;
            self.project_db_root = None;
        }
    }

    // ---- Edit / Play 两态（Unity 语义）----

    /// 当前是否处于播放态。**这是给主线的开关**：`app.rs` 用它在编辑器分支里
    /// 决定是否 tick（`is_playing()` 为 false 时必须完全不推进模拟）。
    pub fn is_playing(&self) -> bool {
        self.mode.is_playing()
    }

    // ---- 编辑器内 Play 的真实运行时（2026-12-14）----
    //
    // 之前编辑器 Play 只是个空壳：宿主是 `EmptyGame`，世界由编辑器自己画，
    // 脚本/2D 物理/相机全都不动，于是「点 Play 什么也没发生」。现在 Play 会把
    // **当前编辑世界**落一份临时 `.bscene`，交给与游戏/无头完全同一套
    // `SceneRuntime`（脚本四语言宿主 + UI + 精灵帧推进）加载并 `play()`，
    // 每帧再补 2D 物理与相机跟随（与 `LevelGame`/无头回放同一顺序）。
    // Stop 仍然按编辑器快照还原，临时运行时直接丢弃 —— 未保存的编辑不会丢。

    /// Play 是否处于暂停（暂停时冻结模拟；Step 只前进一帧）。
    pub fn play_paused(&self) -> bool {
        self.play_paused
    }

    /// 本轮 Play 已单步的帧数（验收：暂停帧 vs 单步后帧的像素差）。
    pub fn play_step_count(&self) -> u64 {
        self.play_step_count
    }

    /// 暂停/继续 Play。继续时清掉未消费的单步请求。
    pub fn set_play_paused(&mut self, paused: bool) {
        self.play_paused = paused;
        if !paused {
            self.play_step_pending = false;
        }
    }

    /// 切换暂停态，返回新状态。
    pub fn toggle_play_paused(&mut self) -> bool {
        let p = !self.play_paused;
        self.set_play_paused(p);
        p
    }

    /// 请求在暂停态下前进恰好一帧（`1/60 s`）。Play 中进行态下无效。
    pub fn request_play_step(&mut self) -> bool {
        if !self.mode.is_playing() || !self.play_paused {
            return false;
        }
        self.play_step_pending = true;
        true
    }

    /// Play 期间给渲染用的世界（运行时世界；Edit 态返回 None）。
    pub fn play_world(&self) -> Option<&crate::entity::EntityWorld> {
        self.play_rt.as_ref().map(|rt| rt.world())
    }

    /// Play 期间的游戏相机（场景主相机，含 2D 跟随/边界已写回的位姿）。
    ///
    /// 没有主相机时返回 None（调用方退回编辑器机位），与 `LevelGame` 的
    /// `default_camera` 语义一致，只是不做 3D 兜底机位。
    pub fn play_camera_descriptor(&self) -> Option<EditorCamera> {
        let rt = self.play_rt.as_ref()?;
        let w = rt.world();
        let v = crate::scene_meta::active_scene_camera(w)?;
        let ortho = w
            .get(v.entity)
            .and_then(|e| e.cameras.get(v.index))
            .filter(|c| c.projection == 1)
            .map(|c| c.ortho_size.max(0.01));
        let eye = Vec3::new(v.eye[0], v.eye[1], v.eye[2]);
        let target = Vec3::new(v.target[0], v.target[1], v.target[2]);
        match ortho {
            Some(h) => Some(EditorCamera::orthographic(eye, target, Vec3::new(0.0, 1.0, 0.0), h)),
            None => Some(EditorCamera::perspective(
                eye,
                target,
                Vec3::new(0.0, 1.0, 0.0),
                v.fov_y,
            )),
        }
    }

    /// 本次 Play 已累计的模拟时间（秒）；未 Play 时保持上次值。
    pub fn play_elapsed_secs(&self) -> f32 {
        self.play_elapsed
    }

    /// P0：Edit 态 Game 标签的画面机位（Unity「Editor 里也能看 Game 视图」）。
    ///
    /// 用**编辑态实体世界**的场景主相机出图：脚本不 tick、物理不步进，就是 Unity
    /// Edit 态预览（不是"跑一遍再暂停"）。没有主相机返回 None → 视口画
    /// "No cameras rendering"。
    pub fn preview_camera_descriptor(&self) -> Option<EditorCamera> {
        let w = self.editor_entity_world()?;
        let v = crate::scene_meta::active_scene_camera(w)?;
        Some(Self::camera_from_scene_view(w, &v))
    }

    /// 由场景主相机视图构造渲染机位（Play / Edit 预览共用同一口径）。
    fn camera_from_scene_view(
        w: &crate::entity::EntityWorld,
        v: &crate::scene_meta::CameraView,
    ) -> EditorCamera {
        let ortho = w
            .get(v.entity)
            .and_then(|e| e.cameras.get(v.index))
            .filter(|c| c.projection == 1)
            .map(|c| c.ortho_size.max(0.01));
        let eye = Vec3::new(v.eye[0], v.eye[1], v.eye[2]);
        let target = Vec3::new(v.target[0], v.target[1], v.target[2]);
        match ortho {
            Some(h) => EditorCamera::orthographic(eye, target, Vec3::new(0.0, 1.0, 0.0), h),
            None => EditorCamera::perspective(eye, target, Vec3::new(0.0, 1.0, 0.0), v.fov_y),
        }
    }

    /// P0：本帧 Game 视图是否该显示 "No cameras rendering"。
    pub fn game_view_no_camera(&self) -> bool {
        self.game_view_no_camera
    }

    /// P0：`app.rs` 每帧回执 Game 视图有没有机位（供 state JSON 与提示文案）。
    pub fn set_game_view_no_camera(&mut self, v: bool) {
        self.game_view_no_camera = v;
    }

    /// P0：`app.rs` 每帧回执"这帧由谁画世界"，进 state JSON 的 `render_gate`。
    pub fn set_world_source(&mut self, src: &'static str) {
        self.last_world_source = src;
    }

    /// P0：视口顶部标签条矩形（拾取前短路用）。
    pub fn viewport_tab_strip(&self) -> Option<Rect> {
        self.viewport_tab_strip
    }

    /// P0：Play 中 Esc 只释放鼠标捕获 —— 光标记可见、`playing` 不动、不切视图。
    ///
    /// 返回本次是否真的改变了状态（已释放则返回 false，避免重复刷日志）。
    pub fn release_play_cursor(&mut self, stamp: &str) -> bool {
        if self.play_cursor_released {
            return false;
        }
        self.play_cursor_released = true;
        self.log(
            stamp,
            LogLevel::Info,
            "esc released cursor (still playing)",
        );
        eprintln!("[editor-play] esc released cursor (still playing)");
        true
    }

    /// P0：Game 视图内点击 → 重新捕获鼠标（Unity 同义）。
    pub fn regrab_play_cursor(&mut self) -> bool {
        if !self.play_cursor_released {
            return false;
        }
        self.play_cursor_released = false;
        eprintln!("[editor-play] cursor re-grabbed (click in game view)");
        true
    }

    /// P0：鼠标当前是否处于"被用户 Esc 释放"的状态。
    pub fn play_cursor_released(&self) -> bool {
        self.play_cursor_released
    }

    /// 本帧 Play 画面实际机位回执（`src`：`game`=场景主相机 / `editor`=自由相机）。
    pub fn note_play_render_cam(&mut self, src: &'static str, cam: EditorCamera) {
        self.last_play_render_cam = Some((src, cam));
    }

    /// 运行时日志游标（已上屏行数），供证据 JSON 引用。
    pub fn play_log_len(&self) -> usize {
        self.play_rt.as_ref().map(|rt| rt.log.len()).unwrap_or(0)
    }

    /// C（2026-12-14）：渲染诊断复选框当前状态（`app.rs` 每帧读它决定采样）。
    pub fn render_log_checkbox(&self) -> bool {
        self.render_log_checkbox
    }

    /// C（2026-12-14）：渲染诊断每秒汇总行上屏（`app.rs` 的 `RenderDiag` 到点调用）。
    ///
    /// 只写编辑器日志面板（Info 级）+ stderr；真正落盘由 `render_diag` 自己做。
    pub fn push_render_diag_line(&mut self, line: &str) {
        let elapsed = self.started_at.elapsed().as_secs();
        let stamp = format!("{:02}:{:02}", elapsed / 60, elapsed % 60);
        self.log(&stamp, LogLevel::Info, line);
    }

    /// 日志/错误落盘基目录：项目根 > 场景目录 > 引擎临时目录（E 盘优先）。
    fn play_logs_dir(&self) -> PathBuf {
        if let Some(env) = std::env::var_os("BECF_PROJECT_ROOT") {
            let p = PathBuf::from(env);
            if p.is_dir() {
                return p.join("logs");
            }
        }
        if let Some(root) = &self.project_root {
            return root.join("logs");
        }
        if let Some(sp) = self.entity_model.as_ref().and_then(|m| m.scene_path.clone()) {
            if let Some(parent) = sp.parent().and_then(|p| p.parent()) {
                return parent.join("logs");
            }
        }
        PathBuf::from("E:\\becf\\tmp\\editor-logs")
    }

    /// 脚本错误落盘（追加）：`logs/editor-script-errors.log`。
    ///
    /// GUI 里看不到 stderr，所以编译期/运行期脚本错误必须同时进日志面板（红字）
    /// 与这个文件，格式 `时间 级别 消息（含 文件:行号）`。
    fn note_script_error(&mut self, stamp: &str, msg: &str) {
        // B（2026-12-14）：同一条错误会经两条通道到达（`rt.log` drain 一次、
        // `PlayReport.failed` 再一次，其中一路还带 `[scene-runtime] ` 前缀），
        // 旧实现把它记两遍刷屏。这里去掉前缀后按原文去重，一轮 Play 内只记一次。
        let norm = {
            let t = msg.trim();
            match t.strip_prefix('[').and_then(|r| r.split_once(']')) {
                Some((_, rest)) => rest.trim().to_string(),
                None => t.to_string(),
            }
        };
        if !self.script_error_dedup.insert(norm) {
            return;
        }
        self.log(stamp, LogLevel::Error, msg);
        self.script_error_count += 1;
        eprintln!("[script-error] {msg}");
        let path = if let Some(p) = self.script_error_log.clone() {
            p
        } else {
            let p = self.play_logs_dir().join("editor-script-errors.log");
            self.script_error_log = Some(p.clone());
            p
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let line = format!("[{stamp}] ERROR {msg}\n");
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// 是否是"脚本错误"行的判据（编译失败 / 运行期异常 / traceback / panic）。
    fn is_script_error_line(line: &str) -> bool {
        const NEEDLES: [&str; 12] = [
            "编译失败",
            "编译错误",
            "Traceback",
            "traceback",
            "panic",
            "运行期错误",
            "脚本失败",
            "script_error",
            "update 失败",
            "start 失败",
            "装载失败",
            "超过",
        ];
        NEEDLES.iter().any(|n| line.contains(n))
    }

    /// 启动 Play 的真实运行时（幂等；失败只记错误、不阻断进入 Play）。
    fn start_play_runtime(&mut self, stamp: &str) {
        self.stop_play_runtime();
        // 新一轮 Play 的计数从零开始（证据 JSON 里 step_count/script_errors 即本轮）。
        self.play_step_count = 0;
        self.script_error_count = 0;
        self.script_error_dedup.clear();
        if let Ok(mut f) = auto_keys_fired().lock() {
            f.clear();
        }
        let Some(model) = self.entity_model.as_ref() else {
            self.note_script_error(stamp, "Play 启动失败：实体编辑器模型未启用");
            return;
        };
        let tmp = self.play_logs_dir().join("editor-play").join("play.bscene");
        if let Some(dir) = tmp.parent() {
            if let Err(e) = std::fs::create_dir_all(dir) {
                self.note_script_error(stamp, &format!("Play 临时场景目录创建失败：{e}"));
                return;
            }
        }
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!("[play-bracket] start_rt before save_world -> {}", tmp.display());
        }
        if let Err(e) = crate::scene_io::save_world_to_path(&model.world, &tmp) {
            self.note_script_error(stamp, &format!("Play 临时场景写入失败 {}：{e}", tmp.display()));
            return;
        }
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!("[play-bracket] start_rt after save_world");
        }
        let name = model.world.scene_name.clone();
        let mut rt = crate::scene_runtime::SceneRuntime::new(name);
        // 脚本相对路径按**项目根**解析：临时场景在 logs/editor-play 下，
        // 拿它当根会让 `scripts/xxx.becf` 解析成 logs/editor-play/scripts/…。
        let script_root = self
            .project_root
            .clone()
            .or_else(|| model.scene_path.as_ref().and_then(|p| p.parent()).and_then(|p| p.parent()).map(|p| p.to_path_buf()));
        if let Some(root) = script_root {
            rt.set_script_base(root);
        }
        crate::stall::set_stage("level_load");
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!("[play-bracket] start_rt before load_scene");
        }
        if let Err(e) = rt.load_scene(&tmp) {
            self.note_script_error(stamp, &format!("Play 场景装载失败 {}：{e}", tmp.display()));
            return;
        }
        // Play 里程碑 2/6：临时 Play 场景装载完成。
        crate::stall::milestone(
            "level_load_done",
            &[("scene", tmp.display().to_string())],
        );
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!("[play-bracket] start_rt after load_scene, before rt.play()");
        }
        match rt.play() {
            Ok(report) => {
                if std::env::var_os("BECF_PLAY_TRACE").is_some() {
                    eprintln!("[play-bracket] start_rt rt.play() OK scripts={} started={}", report.scripts, report.started);
                }
                self.play_log_cursor = 0;
                self.log(
                    stamp,
                    LogLevel::Ok,
                    &format!(
                        "Play：运行时已启动（脚本 {} 个，started={} skipped_disabled={} skipped_inactive={} failed={}）",
                        report.scripts,
                        report.started,
                        report.skipped_disabled,
                        report.skipped_inactive,
                        report.failed.len()
                    ),
                );
                self.play_rt = Some(rt);
                let failed = report.failed.clone();
                self.drain_play_log(stamp);
                for msg in failed {
                    self.note_script_error(stamp, &msg);
                }
            }
            Err(e) => {
                if std::env::var_os("BECF_PLAY_TRACE").is_some() {
                    eprintln!("[play-bracket] start_rt rt.play() ERR {e}");
                }
                self.note_script_error(stamp, &format!("Play 启动失败：{e}"));
            }
        }
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!("[play-bracket] start_play_runtime END");
        }
    }

    /// 丢弃 Play 运行时（Stop / 重进 Play）。
    fn stop_play_runtime(&mut self) {
        self.play_rt = None;
        // 清空 Animator 播放状态 + 发布的姿态表（Stop 后不再蒙皮驱动）。
        self.play_anim.clear_states();
        self.play_log_cursor = 0;
        self.play_paused = false;
        self.play_step_pending = false;
        self.auto_step_remaining = 0;
        self.auto_step_next = None;
    }

    /// 把运行时新增日志搬到编辑器日志面板；错误行走红字并落盘。
    fn drain_play_log(&mut self, stamp: &str) {
        let Some(rt) = self.play_rt.as_ref() else {
            self.play_log_cursor = 0;
            return;
        };
        let lines: Vec<String> = rt.log.iter().skip(self.play_log_cursor).cloned().collect();
        self.play_log_cursor = rt.log.len();
        for line in lines {
            if Self::is_script_error_line(&line) {
                self.note_script_error(stamp, &line);
            } else {
                self.log(stamp, LogLevel::Info, &line);
            }
        }
    }

    /// Play 每帧推进：运行时脚本帧 → 2D 物理 → 2D 相机（顺序与 `LevelGame` 一致）。
    ///
    /// 返回本帧是否真的推进了模拟（暂停/单步语义由这里统一裁决）。
    fn step_play_runtime(&mut self, dt: f32, stamp: &str) -> bool {
        if !self.mode.is_playing() {
            return false;
        }
        let stepped = if self.play_paused {
            if self.play_step_pending {
                self.play_step_pending = false;
                true
            } else {
                false
            }
        } else {
            true
        };
        if !stepped {
            return false;
        }
        let dt_eff = if self.play_paused { 1.0 / 60.0 } else { dt };
        if self.play_paused {
            // 暂停态下的每个"前进"都是用户/自动化请求的单步。
            self.play_step_count += 1;
        }
        let mut run_err: Option<String> = None;
        // 3D 渲染线（2026-12-16）：Animator/Animation 组件推进 → 发布骨骼矩阵
        // （编辑器 Scene 视图与 Game 视图两个渲染器都经 published_pose 消费）。
        // 项目根在借用 play_rt 之前解析（project_root_path 借整个 self）。
        let anim_root = self
            .project_root_path()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        if let Some(rt) = self.play_rt.as_mut() {
            if let Err(e) = rt.update(dt_eff) {
                run_err = Some(format!("脚本运行期错误：{e}"));
            }
            let (_stats, events) = crate::physics2d::step_world_logged_tracked(
                &mut rt.model.world,
                dt_eff,
                &mut self.phys_state2d,
            );
            // 触发区进入/离开与碰撞边沿事件必须送进脚本收件箱；
            // 与 level_game.rs 同序：脚本帧 → 物理 → 推送事件 → 相机。
            rt.api.push_trigger_events(&rt.model.world, &events);
            // 相机边界 clamp 的横向半宽 = ortho_size * aspect（camera2d.rs），
            // 写死 1.0 会让 16:9 视口下相机可飘出边界；取真实视口宽高比。
            let aspect = self
                .last_viewport
                .map(|r| if r.h > 0.0 && r.w > 0.0 { r.w / r.h } else { 1.0 })
                .unwrap_or(1.0);
            crate::camera2d::update_camera_2d_aspect(&mut rt.model.world, dt_eff, aspect);
            self.play_anim.update_world(&rt.model.world, dt_eff, &anim_root);
        }
        if let Some(msg) = run_err {
            self.note_script_error(stamp, &msg);
        }
        self.play_elapsed += dt_eff;
        self.drain_play_log(stamp);
        // I（3D 收口）诊断：`BECF_EDITOR_PLAY_TRACE=1` 时每次真正推进模拟（含暂停态
        // 单步）打一行实体位姿指纹，用来硬证「Step 让鸟位置变一次」。
        if std::env::var_os("BECF_EDITOR_PLAY_TRACE").is_some() {
            let mut sig = String::new();
            if let Some(rt) = self.play_rt.as_ref() {
                let w = rt.world();
                let mut rows: Vec<(u64, [f32; 3])> = w
                    .iter()
                    .map(|(_, e)| (e.id.as_u64(), e.transform.pos))
                    .collect();
                rows.sort_unstable_by_key(|r| r.0);
                for (id, p) in rows.into_iter().take(8) {
                    sig.push_str(&format!(
                        "#{id}=[{:.3},{:.3},{:.3}] ",
                        p[0], p[1], p[2]
                    ));
                }
            }
            eprintln!(
                "[play-trace] paused={} step_count={} elapsed={:.4} {sig}",
                self.play_paused, self.play_step_count, self.play_elapsed
            );
        }
        true
    }

    /// 当前中心视口标签。
    pub fn viewport_tab(&self) -> ViewportTab {
        self.viewport_tab
    }

    /// 切换中心视口标签（Edit / Play 都可切；Unity 语义，不再强制 Edit=Scene）。
    pub fn set_viewport_tab(&mut self, tab: ViewportTab) {
        if tab == ViewportTab::Game && self.viewport_tab != ViewportTab::Game {
            // 切回 Game 视图 = 重新把鼠标交给游戏（Esc 释放标记清掉）。
            self.play_cursor_released = false;
        }
        self.viewport_tab = tab;
    }

    /// 是否处于 Game 标签（Unity 语义：Edit / Play 都能停在 Game 视图）。
    ///
    /// 2026-12-14（P0）：原先要求 `is_playing()`，于是 Edit 态点 Game 被 `tabs_named`
    /// 的 enabled 参数吞掉，点击穿透到视口拾取 → 状态栏报「未命中场景实体」。
    /// 现在标签只表达"当前视图是谁"，与是否在跑模拟无关。
    pub fn is_game_tab(&self) -> bool {
        self.viewport_tab == ViewportTab::Game
    }

    /// 是否处于 Scene 标签（= 非 Game 标签）。两种视图互斥，Unity 同义。
    pub fn scene_view_active(&self) -> bool {
        !self.is_game_tab()
    }

    /// 标签条返回的索引是否来自一次真实用户切换（鼠标点击 / 方向键）。
    ///
    /// `ui::tabs_named` 在没有输入时原样返回传入的 `sel`（ui.rs 中 `result = sel`，
    /// 仅点击或聚焦时的左右键才改写）。因此**不能**把 `picked == 当前索引` 当成一次
    /// 点击：否则 Play 中 Game 处于选中态时，每帧都会误判成“用户手动切到 Game”，
    /// 把 `play_tab_manual_switch` 持续置位，Stop 时便不再还原 Play 前标签。
    fn tab_pick_is_user_change(prev_sel: usize, picked: usize) -> bool {
        prev_sel != picked
    }

    /// 视口内编辑叠加层（gizmo/选框/视锥/碰撞体）是否应被浮层/模态遮挡而整体跳过。
    ///
    /// 停靠面板（Hierarchy/Inspector/Project/Console）由 `set_clip(center)` 裁剪，
    /// 不会进入中心矩形；这里处理的是会伸进中心视口的浮动弹窗/右键菜单/模态
    /// （Mesh 选择器、能力面板、错误/关于、脚本编辑器、项目对话框、主菜单）。
    /// CPU 软件 chrome 路径下这些浮层先于 overlay 绘制，跳过 gizmo 可避免箭头压在
    /// 弹窗像素上；GPU chrome 路径则由“overlay 先画、chrome 后画”的 z-order 覆盖。
    fn viewport_overlay_blocked(&self) -> bool {
        self.viewport_overlay_block_reason().is_some()
    }

    /// 浮层阻断原因（`None` = 未被阻断）。供 `BECF_GIZMO_DEBUG` 日志定位
    /// 「线框整体没画」是不是被某个模态/菜单挡住；布尔口径与
    /// [`Self::viewport_overlay_blocked`] 完全一致。
    fn viewport_overlay_block_reason(&self) -> Option<&'static str> {
        if self.cap_panel.open {
            Some("cap_panel")
        } else if self.error_modal.is_some() {
            Some("error_modal")
        } else if self.about_open {
            Some("about")
        } else if self.guide_panel.is_some() {
            Some("guide_panel")
        } else if self.ctx_menu.is_some() {
            Some("ctx_menu")
        } else if self.project_dialog.is_some() {
            Some("project_dialog")
        } else if self.script_edit.is_some() {
            Some("script_edit")
        } else if self.mesh_picker.is_some() {
            Some("mesh_picker")
        } else if self.menu_open.is_some() {
            Some("menu_open")
        } else {
            None
        }
    }

    /// B21：当前是否正在拖视口 gizmo（供宿主相机输入互斥）。
    pub fn is_gizmo_dragging(&self) -> bool {
        self.gizmo_drag.is_some()
    }

    pub fn mode_label(&self) -> &'static str {
        self.mode.as_str()
    }

    /// 播放期改动是否保留（默认 false：Stop 时丢弃，与 Unity 一致）。
    pub fn set_keep_play_changes(&mut self, keep: bool) {
        self.keep_play_changes = keep;
    }

    pub fn keep_play_changes(&self) -> bool {
        self.keep_play_changes
    }

    /// 进 Play：先快照**整个实体世界**（所有实体 transform + 全部组件），再切态。
    /// 幂等：已在 Play 时直接返回。
    pub fn enter_play(&mut self, stamp: &str) {
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!("[play-bracket] editor.enter_play begin");
        }
        if self.mode.is_playing() {
            return;
        }
        // Play 里程碑 1/6：进入 Play（看门狗阶段切到 play_enter）。
        crate::stall::play_enter();
        let snapshot = self.entity_model.as_ref().map(|m| m.world.snapshot_world());
        let count = snapshot.as_ref().map(|s| s.entities.len()).unwrap_or(0);
        self.play_snapshot = snapshot;
        self.play_edit_count = 0;
        self.physics_velocities.clear();
        self.play_elapsed = 0.0;
        self.auto_stop_requested = false;
        self.mode = EditorMode::Play;
        // 记住 Play 前的标签：enter_play 默认强制切 Game，Stop 时据此还原。
        // 用户在 Play 中手动切标签会置 play_tab_manual_switch，Stop 时不强制跳回。
        self.pre_play_viewport_tab = Some(self.viewport_tab);
        self.play_tab_manual_switch = false;
        // 自动化钩子（只影响进 Play 时停在哪个标签，不改语义）：
        // `BECF_EDITOR_PLAY_TAB=game|scene` 让无头抓帧能直接拍到 Play+Game 画面，
        // 不必靠点击坐标去点标签；真实用户点击标签的路径仍然照旧。
        // 2026-12-14（P0）：默认仍是 Game（becf 的选择：点 Play 直接看到内嵌视口），
        // 但 `scene` 不再被后面的强制赋值覆盖。
        let mut play_tab: Option<ViewportTab> = Some(ViewportTab::Game);
        if let Ok(v) = std::env::var("BECF_EDITOR_PLAY_TAB") {
            match v.trim().to_ascii_lowercase().as_str() {
                "game" => {
                    play_tab = Some(ViewportTab::Game);
                    eprintln!("[editor-mode] play_tab=game (BECF_EDITOR_PLAY_TAB)");
                }
                "scene" => {
                    play_tab = Some(ViewportTab::Scene);
                    eprintln!("[editor-mode] play_tab=scene (BECF_EDITOR_PLAY_TAB)");
                }
                _ => {}
            }
        }
        // Unity 语义：Play 期间 Editor 相机冻结并快照；Stop 时逐字段还原。
        self.editor_play_enter();
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!("[play-bracket] enter_play after editor_play_enter");
        }
        // 2026-12-14：拉起真实运行时（脚本/UI/2D 物理的世界壳），并默认切到
        // Game 标签 —— 点 Play 就会看到"内嵌游戏视口"，不是停在 Scene 视图看静止世界。
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!("[play-bracket] enter_play before start_play_runtime");
        }
        self.start_play_runtime(stamp);
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!("[play-bracket] enter_play after start_play_runtime");
        }
        if let Some(t) = play_tab {
            self.viewport_tab = t;
        }
        self.play_cursor_released = false;
        self.log(stamp, LogLevel::Ok, &format!("Play：已快照 {count} 个实体"));
        eprintln!("[editor-mode] enter_play snapshot_entities={count}");
        if std::env::var_os("BECF_PLAY_TRACE").is_some() {
            eprintln!("[play-bracket] editor.enter_play END");
        }
    }

    /// Stop：按快照精确还原（除非 `set_keep_play_changes(true)`）。
    /// 返回是否真的发生了还原。
    pub fn stop_play(&mut self, stamp: &str) -> bool {
        if !self.mode.is_playing() {
            return false;
        }
        self.mode = EditorMode::Edit;
        // P0：退出 Play 后鼠标立刻恢复可见（Esc 释放过的标记一并清掉）。
        self.play_cursor_released = false;
        // Stop 后回到 Play 前的标签（默认 Scene）；若用户在 Play 中手动切过
        // Scene/Game，则尊重其当前选择，不强制跳回。
        if !self.play_tab_manual_switch {
            if let Some(tab) = self.pre_play_viewport_tab.take() {
                self.viewport_tab = tab;
            }
        } else {
            self.pre_play_viewport_tab = None;
        }
        self.play_tab_manual_switch = false;
        // 运行时整份丢弃：Play 期的脚本/物理状态不写回编辑世界（Unity 语义）。
        self.stop_play_runtime();
        // 无论是否 Keep changes，Editor 相机都按 Play 前快照还原（冻结期间未变，双保险）。
        self.editor_play_stop();
        let Some(snapshot) = self.play_snapshot.take() else {
            self.log(stamp, LogLevel::Warn, "Stop：没有快照可还原");
            return false;
        };
        if self.keep_play_changes {
            self.keep_play_changes = false;
            self.log(stamp, LogLevel::Warn, "Stop：已保留播放期改动（Keep changes）");
            eprintln!("[editor-mode] stop_play kept=true");
            return false;
        }
        // Unity 语义：Stop 只回滚世界状态，不强制清空当前选择；若实体已不存在才剔除。
        // 逐字段对比：把「播放前 / 播放中」的 transform 都打出来，供验收日志引用。
        let mut diffs = 0usize;
        if let Some(model) = self.entity_model.as_mut() {
            for before in &snapshot.entities {
                let Some(after) = model.world.get(before.id) else {
                    continue;
                };
                if after.transform != before.transform {
                    diffs += 1;
                    eprintln!(
                        "[play-restore] entity={} pos 前=({:.4},{:.4},{:.4}) 后=({:.4},{:.4},{:.4}) yaw 前={:.4} 后={:.4} scale 前=({:.3},{:.3},{:.3}) 后=({:.3},{:.3},{:.3})",
                        before.scene_id,
                        before.transform.pos[0], before.transform.pos[1], before.transform.pos[2],
                        after.transform.pos[0], after.transform.pos[1], after.transform.pos[2],
                        before.transform.yaw, after.transform.yaw,
                        before.transform.scale[0], before.transform.scale[1], before.transform.scale[2],
                        after.transform.scale[0], after.transform.scale[1], after.transform.scale[2],
                    );
                }
            }
            let restored = model.world.restore_world(&snapshot);
            self.entity_history = CommandHistory::new();
            // 还原后按世界现状裁剪多选集（失效实体自动剔除，主选回退集合首元素）。
            self.prune_selection();
            let msg = format!(
                "Stop：已还原 {restored} 个实体（播放期 transform 改动 {diffs} 处已回滚）"
            );
            eprintln!("[editor-mode] stop_play restored={restored} transform_diffs={diffs}");
            self.log(stamp, LogLevel::Ok, &msg);
        }
        self.physics_velocities.clear();
        self.play_elapsed = 0.0;
        true
    }

    // ── Unity 语义 Editor 自由相机：场景 key / per-scene 位姿 / 帧更新 / 证据 ──

    /// 当前 Editor 相机描述符（Edit 态注入 FrameCtx；Play 态 app 不注入）。
    ///
    /// 由**视图模式**决定（`mode_3d`）：2D 视图恒为正交 2D 相机（固定正视、只允许
    /// 平移/缩放），3D 视图走自由相机。项目维度只决定 `mode_3d` 是否被锁死：
    /// 2D 项目锁 `false`，3D/空项目可在两种视图间切换。
    pub fn editor_camera_descriptor(&self) -> Option<EditorCamera> {
        if !self.mode_3d {
            return Some(self.editor_2d_camera());
        }
        Some(self.editor_cam.descriptor())
    }

    /// 2D Scene 相机：正视 XY 平面、正交投影，由 `ViewportCam` 的平移/缩放驱动。
    ///
    /// 位姿固定：眼点在视图中心正前方 10 单位、朝 +Z 看、up=+Y —— 与精灵四边形
    /// 的正面朝向一致，所以 2D 里永远不会有"转到侧面看不见"的情况。
    fn editor_2d_camera(&self) -> EditorCamera {
        let half_h = self.editor_2d_ortho_half_h();
        // 屏幕像素 → 世界单位：整幅视口高 = 2·half_h。
        let vp_h = self.last_viewport.map(|r| r.h).unwrap_or(600.0).max(1.0);
        let upp = 2.0 * half_h / vp_h;
        let cx = -self.viewport.pan_x * upp;
        let cy = self.viewport.pan_y * upp;
        EditorCamera::orthographic(
            Vec3::new(cx, cy, EDIT_2D_CAM_DIST),
            Vec3::new(cx, cy, 0.0),
            Vec3::UP,
            half_h,
        )
    }

    /// 2D 正交半高（世界单位）：基准 [`EDIT_2D_ORTHO_H`] 按 `ViewportCam.zoom` 缩放。
    pub fn editor_2d_ortho_half_h(&self) -> f32 {
        let z = if self.viewport.zoom.is_finite() && self.viewport.zoom > 1e-3 {
            self.viewport.zoom
        } else {
            1.0
        };
        (EDIT_2D_ORTHO_H / z).clamp(0.05, 500.0)
    }

    /// 正交半高（供 `EditorSceneRenderer` 之外的宿主/抓帧复用）；3D 视图返回 `None`。
    pub fn editor_ortho_half_h(&self) -> Option<f32> {
        if !self.mode_3d {
            Some(self.editor_2d_ortho_half_h())
        } else {
            None
        }
    }

    pub fn dimension(&self) -> ProjectDimension {
        self.dimension
    }

    pub fn is_2d_project(&self) -> bool {
        self.dimension.locks_to_2d()
    }

    /// 切换视图模式。2D 项目硬拒绝（返回 `false`，状态不变），3D/空项目放行。
    pub fn set_mode_3d(&mut self, want_3d: bool) -> bool {
        if self.dimension.locks_to_2d() {
            if want_3d {
                eprintln!(
                    "[editor-dim] 拒绝切到 3D：项目维度={}（template={}），Scene 视图锁定 2D",
                    self.dimension.label(),
                    self.dimension.template()
                );
            }
            self.mode_3d = false;
            return false;
        }
        self.mode_3d = want_3d;
        true
    }

    /// 按项目维度落定视图模式（切项目/打开项目时调用，**不读环境变量、不沿用上次状态**）。
    pub fn apply_project_dimension(&mut self, dim: ProjectDimension, source: &str) {
        let changed = self.dimension != dim;
        self.dimension = dim;
        self.mode_3d = dim.default_mode_3d();
        if dim.locks_to_2d() {
            // 2D：固定正视正交，清掉 3D 自由相机的残留状态与 gizmo 状态。
            self.tool = 0;
            self.gizmo_drag = None;
            self.editor_cam.release_look();
        }
        if changed {
            eprintln!(
                "[editor-dim] project={} template={} mode_3d={} source={}",
                dim.label(),
                dim.template(),
                self.mode_3d,
                source
            );
            let elapsed = self.started_at.elapsed().as_secs_f32();
            let stamp = format!("{:02}:{:02}", elapsed as u32 / 60, elapsed as u32 % 60);
            self.log(
                &stamp,
                LogLevel::Info,
                &format!(
                    "项目维度：{}（template={}），Scene 视图={}{}",
                    dim.label(),
                    dim.template(),
                    if self.mode_3d { "3D 自由" } else { "2D 正交（锁定）" },
                    if dim.locks_to_2d() { "，不可切 3D" } else { "" }
                ),
            );
        }
    }

    /// 从项目根重读 `project.json` 落定维度（打开/新建项目后调用）。
    pub fn reload_project_dimension(&mut self) {
        match self.project_root_path() {
            Some(root) => {
                let dim = ProjectDimension::load(&root);
                self.apply_project_dimension(dim, &root.display().to_string());
            }
            None => self.apply_project_dimension(ProjectDimension::Empty, "no-project"),
        }
    }

    pub fn editor_look_active(&self) -> bool {
        self.editor_cam.is_look_active()
    }

    /// app 每帧取走光标锁定请求（true=隐藏+锁定，false=恢复）。
    pub fn take_editor_cursor_grab(&mut self) -> Option<bool> {
        self.editor_cam.take_cursor_grab()
    }

    pub fn set_editor_text_focused(&mut self, focused: bool) {
        self.editor_text_focused = focused;
    }

    pub fn set_editor_alt_held(&mut self, alt: bool) {
        self.editor_alt_held = alt;
    }

    /// 失焦/切窗口：清键由 app 调 `Input::clear_all`，相机侧退出视角模式并落盘。
    pub fn on_editor_focus_lost(&mut self) {
        self.editor_cam.on_focus_lost();
        self.editor_pose_dirty = true;
        self.save_editor_poses();
    }

    /// 解析当前场景稳定 key：宿主真实路径 > `BECF_SCENE` > 实体模型场景路径 > 场景名。
    pub fn resolve_scene_key(&self, game: &dyn Game) -> String {
        if let Some(p) = game.scene_path_key() {
            if !p.is_empty() {
                return p;
            }
        }
        if let Ok(s) = std::env::var("BECF_SCENE") {
            if !s.is_empty() {
                return s;
            }
        }
        if let Some(model) = self.entity_model.as_ref() {
            if let Some(p) = &model.scene_path {
                if !p.as_os_str().is_empty() {
                    return p.to_string_lossy().into_owned();
                }
            }
        }
        game.scene_name()
    }

    /// Edit 态权威实体世界只读访问：供 app 帧循环每帧推送给宿主渲染真源
    /// （`Game::editor_sync_entity_world`）。无实体模型（未打开场景）时为 None。
    pub(crate) fn editor_entity_world(&self) -> Option<&crate::entity::EntityWorld> {
        self.entity_model.as_ref().map(|m| &m.world)
    }

    /// 编辑器权威实体世界的可变借用（供 `BECF_EDITOR_PHYS2D=1` 的可选物理步进使用）。
    pub(crate) fn editor_entity_world_mut(
        &mut self,
    ) -> Option<&mut crate::entity::EntityWorld> {
        self.entity_model.as_mut().map(|m| &mut m.world)
    }

    /// 切场景：旧 key 位姿存盘，新 key 恢复（无记录则保持当前机位，等首次移动后落盘）。
    pub fn sync_scene_key(&mut self, key: String) {
        if self.editor_pose_key.as_deref() == Some(key.as_str()) {
            return;
        }
        if !self.editor_poses_loaded {
            self.load_editor_poses();
            self.editor_poses_loaded = true;
        }
        if let Some(old) = self.editor_pose_key.take() {
            self.editor_poses.insert(old, self.editor_cam.pose());
        }
        if let Some(pose) = self.editor_poses.get(&key).copied() {
            self.editor_cam.set_pose(pose);
            eprintln!(
                "[editor-cam] 恢复场景位姿 key={key} pos=[{:.3},{:.3},{:.3}] yaw={:.4} pitch={:.4}",
                pose.pos[0], pose.pos[1], pose.pos[2], pose.yaw, pose.pitch
            );
        } else {
            eprintln!("[editor-cam] 新场景 key={key} 无存档，沿用当前机位");
        }
        self.editor_pose_key = Some(key);
        self.editor_pose_dirty = true;
        self.save_editor_poses();
    }

    /// 从 `editor_pose_path` 读取 `{"version":1,"poses":{key:{...}}}`。
    fn load_editor_poses(&mut self) {
        let Ok(text) = std::fs::read_to_string(&self.editor_pose_path) else {
            return;
        };
        let Ok(json) = becf_json::parse(&text) else {
            eprintln!("[editor-cam] 位姿文件解析失败，忽略：{}", self.editor_pose_path.display());
            return;
        };
        let Some(poses) = json.get("poses").and_then(|p| p.as_obj()) else {
            return;
        };
        for (key, val) in poses {
            let Some(pos) = val.get("pos").and_then(|v| v.as_arr()) else {
                continue;
            };
            let Some(pivot) = val.get("pivot").and_then(|v| v.as_arr()) else {
                continue;
            };
            let num = |a: &[becf_json::Json], i: usize| a.get(i).and_then(|x| x.as_f64()).map(|v| v as f32);
            let (Some(px), Some(py), Some(pz)) = (num(pos, 0), num(pos, 1), num(pos, 2)) else {
                continue;
            };
            let (Some(qx), Some(qy), Some(qz)) = (num(pivot, 0), num(pivot, 1), num(pivot, 2)) else {
                continue;
            };
            let yaw = val.get("yaw").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
            let pitch = val.get("pitch").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
            self.editor_poses.insert(
                key.clone(),
                EditorPose::new([px, py, pz], yaw, pitch, [qx, qy, qz]),
            );
        }
        eprintln!(
            "[editor-cam] 已加载 {} 个场景位姿：{}",
            self.editor_poses.len(),
            self.editor_pose_path.display()
        );
    }

    /// 原子写位姿表（临时文件 + rename）。
    fn save_editor_poses(&mut self) {
        if !self.editor_pose_dirty {
            return;
        }
        let mut out = String::from("{\"version\":1,\"poses\":{");
        let mut first = true;
        for (key, pose) in &self.editor_poses {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str(&format!("\"{}\":{}", json_escape(key), pose.to_json()));
        }
        out.push_str("}}");
        if let Some(parent) = self.editor_pose_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = self.editor_pose_path.with_extension("json.tmp");
        if std::fs::write(&tmp, out).is_ok() {
            let _ = std::fs::rename(&tmp, &self.editor_pose_path);
            self.editor_pose_dirty = false;
        }
    }

    /// 每帧驱动 Editor 相机（app 在 game.update 前调用）。
    ///
    /// 计算选中 AABB、视口中心/光标射线命中，交给控制器。
    /// Play + Game 标签冻结编辑器相机；Play + Scene 仍可导航 Scene。
    pub fn update_editor_camera(
        &mut self,
        dt: f32,
        input: &Input,
        vp: Rect,
        game: &dyn Game,
    ) {
        let pose_before = self.editor_cam.pose();
        // Play 期间只在 **Game 标签**冻结 Editor 相机；Play + Scene 仍允许
        // 右键/滚轮/Alt 轨道导航 Scene（Unity 同义）。Scene 导航只改编辑器相机，
        // 不能把输入传给游戏脚本，也不能改实体 transform。
        let playing = self.mode.is_playing() && self.viewport_tab == ViewportTab::Game;

        // Play 期间 Editor 相机冻结：只做每帧采样，不做拾取/射线/输入。
        if playing {
            let p = self.editor_cam.pose();
            self.nav_trace_event(
                "play_frame",
                &format!(
                    r#""editor_pose":{},"vel":[{:.6},{:.6},{:.6}]"#,
                    p.to_json(),
                    self.editor_cam.vel.x,
                    self.editor_cam.vel.y,
                    self.editor_cam.vel.z
                ),
            );
            return;
        }

        // 2D 视图（2D 项目恒在 2D；3D/空项目切到 2D 时也是）：Scene 只有正交相机，
        // orbit/右键视角/WASD 一律不进入（控制器不 update → 位姿不会漂；平移/缩放由
        // `ViewportCam` 在视口交互段处理）。
        if !self.mode_3d {
            self.editor_cam.release_look();
            self.editor_pose_dirty = false;
            return;
        }

        // 首帧用宿主只读相机初始化（避免默认机位跳变）。
        if !self.editor_cam.initialized() {
            if let Some(cam) = game.editor_camera() {
                self.editor_cam.init_from_host(cam);
                let p = self.editor_cam.pose();
                self.nav_trace_event("edit_init", &format!(r#""pose":{}"#, p.to_json()));
            }
        }

        // 选中 AABB（F 聚焦 / 滚轮命中口径）：实体优先用**模型真实包围盒**
        // （`focus_bounds`：mesh 顶点 AABB → 实体尺寸 → Transform 原点）；
        // 无实体模型时退回旧层级下标（engine node_world_aabb）。
        let selected_aabb = if self.entity_model.is_some() {
            self.entity_selection.and_then(|id| self.focus_bounds(id))
        } else {
            game.node_world_aabb(self.sel_hier)
        };

        let cam = self.editor_camera_descriptor().unwrap_or_else(|| self.editor_cam.descriptor());
        let center = vp.center();
        let center_hit = match pick_node_aabb(game, vp, center) {
            AabbPick::Hit { t, .. } => Some(t),
            _ => None,
        };
        let cursor_ray = if vp.contains(input.mouse) {
            let (o, d) = screen_ray(vp, input.mouse, cam);
            let t = match pick_node_aabb(game, vp, input.mouse) {
                AabbPick::Hit { t, .. } => Some(t),
                _ => None,
            };
            Some((o, d, t))
        } else {
            None
        };

        let was_look = self.editor_cam.is_look_active();
        // F 键（Unity `Frame Selected`）：控制器内部先按 `selected_aabb` 聚焦，
        // 这里记一份同格式证据（`trigger=f`），与双击共用 `[editor-focus]` 口径。
        let f_before = if input.just_pressed(Key::F)
            && !self.editor_text_focused
            && self.entity_model.is_some()
            && self.entity_selection.is_some()
        {
            Some(self.editor_cam.pose())
        } else {
            None
        };
        self.editor_cam.update(
            dt,
            input,
            vp,
            self.editor_text_focused,
            self.editor_alt_held,
            selected_aabb,
            center_hit,
            cursor_ray,
            playing,
        );
        let now_look = self.editor_cam.is_look_active();
        if let (Some(before), Some(id)) = (f_before, self.entity_selection) {
            self.log_focus(id, before, "f");
        }

        // 松右键：落盘当前场景位姿（移动过程中不每帧写盘）。
        if was_look && !now_look {
            if let Some(key) = self.editor_pose_key.clone() {
                self.editor_poses.insert(key, self.editor_cam.pose());
            }
            self.editor_pose_dirty = true;
            self.save_editor_poses();
        }
        if self.editor_cam.last_move.dot(self.editor_cam.last_move) > 1e-10 {
            self.editor_pose_dirty = true;
        }

        // 验收证据：视角/移动/滑停期间逐帧记录（仅 BECF_EDITOR_NAV_TRACE 开启时）。
        // 用于 W 2s 位移、松右键滑停归零等运行期量化；静止时不写，避免刷屏。
        if self.nav_trace.is_some()
            && (self.editor_cam.is_look_active()
                || self.editor_cam.vel.len() > 1e-4
                || self.editor_cam.last_move.len() > 1e-7)
        {
            let p = self.editor_cam.pose();
            let t_ms = self.started_at.elapsed().as_millis();
            let w_down = input.is_down(Key::W);
            self.nav_trace_event(
                "edit_motion",
                &format!(
                    r#""t_ms":{},"pose":{},"vel":[{:.6},{:.6},{:.6}],"move":[{:.6},{:.6},{:.6}],"look":{},"w":{}"#,
                    t_ms,
                    p.to_json(),
                    self.editor_cam.vel.x,
                    self.editor_cam.vel.y,
                    self.editor_cam.vel.z,
                    self.editor_cam.last_move.x,
                    self.editor_cam.last_move.y,
                    self.editor_cam.last_move.z,
                    self.editor_cam.is_look_active(),
                    w_down
                ),
            );
        }
        if self.mode.is_playing()
            && pose_before.max_abs_diff(&self.editor_cam.pose()) > 1e-6
        {
            self.play_scene_nav = true;
        }
    }

    /// 写一条导航证据 JSONL（BECF_EDITOR_NAV_TRACE）。
    pub fn nav_trace_event(&mut self, event: &str, fields_json: &str) {
        use std::io::Write;
        // 先算好 mode 串再借 nav_trace：writeln! 里再调 self.mode_label() 会与可变借用冲突。
        let mode = self.mode_label();
        let frame = self.frame_count;
        if let Some(w) = self.nav_trace.as_mut() {
            let _ = writeln!(
                w,
                r#"{{"event":"{}","frame":{},"mode":"{}",{}}}"#,
                event, frame, mode, fields_json
            );
            let _ = w.flush();
        }
    }

    /// Play 进入：冻结 Editor 相机、快照四字段、退出视角模式。
    pub fn editor_play_enter(&mut self) {
        let pose = self.editor_cam.pose();
        self.play_editor_pose = Some(pose);
        self.play_scene_nav = false;
        self.editor_cam.release_look();
        if let Some(key) = self.editor_pose_key.clone() {
            self.editor_poses.insert(key, pose);
        }
        self.editor_pose_dirty = true;
        self.save_editor_poses();
        self.nav_trace_event("play_enter", &format!(r#""editor_pose":{}"#, pose.to_json()));
        eprintln!(
            "[editor-cam] Play 进入：Editor 相机冻结 pos=[{:.3},{:.3},{:.3}] yaw={:.4} pitch={:.4} pivot=[{:.3},{:.3},{:.3}]",
            pose.pos[0], pose.pos[1], pose.pos[2], pose.yaw, pose.pitch,
            pose.pivot[0], pose.pivot[1], pose.pivot[2]
        );
    }

    /// Stop：Play + Scene 导航过则保留当前位姿；否则按 Play 前快照逐字段还原，
    /// 返回最大字段差。Play + Game 冻结期间本就不变，还原是双保险。
    pub fn editor_play_stop(&mut self) -> f32 {
        let before = self.play_editor_pose.take();
        let after = self.editor_cam.pose();
        let diff = before.map(|b| b.max_abs_diff(&after)).unwrap_or(0.0);
        let keep_scene_nav = self.play_scene_nav;
        self.play_scene_nav = false;
        if keep_scene_nav {
            // Play + Scene 期间用户导航过 Scene：Scene 是独立编辑器视角，
            // Stop 不把相机拉回进入 Play 前的快照，而是把当前位姿写回场景位姿表。
            if let Some(key) = self.editor_pose_key.clone() {
                self.editor_poses.insert(key, after);
            }
            self.editor_pose_dirty = true;
            self.save_editor_poses();
        } else if let Some(b) = before {
            self.editor_cam.set_pose(b);
            if let Some(key) = self.editor_pose_key.clone() {
                self.editor_poses.insert(key, b);
            }
            self.editor_pose_dirty = true;
            self.save_editor_poses();
        }
        self.nav_trace_event(
            "play_stop",
            &format!(
                r#""before":{},"after":{},"max_abs_diff":{:.8},"kept_scene_nav":{}"#,
                before.map(|b| b.to_json()).unwrap_or_else(|| "null".into()),
                after.to_json(),
                diff,
                keep_scene_nav
            ),
        );
        eprintln!("[editor-cam] Stop：Editor 相机{}，max_abs_diff={diff:.8}", if keep_scene_nav { "保留 Play+Scene 导航位姿" } else { "还原" });
        diff
    }

    /// 记录 Play 进入时的 Game 相机只读描述符（app 在切态后调用）。
    pub fn record_game_cam_before(&mut self, cam: Option<EditorCamera>) {
        self.play_game_cam_before = cam;
    }

    /// Stop 后对比 Game 相机描述符（app 在 reset 后调用），返回 **JSONL 字段片段**
    /// （不含外层 `{}`；`nav_trace_event` 自己包一层）。
    ///
    /// 2026-12-12 修：此前返回带外层 `{}` 的整对象，落到 JSONL 里成了
    /// `"mode":"Edit",{"before":…}` —— 非法 JSON，解析器整行报错。
    pub fn game_cam_play_stop_json(&self, after: Option<EditorCamera>) -> String {
        let j = |c: Option<EditorCamera>| match c {
            Some(c) => format!(
                r#"{{"eye":[{:.6},{:.6},{:.6}],"target":[{:.6},{:.6},{:.6}],"fov_y":{:.6}}}"#,
                c.eye.x, c.eye.y, c.eye.z, c.target.x, c.target.y, c.target.z, c.fov_y
            ),
            None => "null".to_string(),
        };
        format!(
            r#""before":{},"after":{}"#,
            j(self.play_game_cam_before),
            j(after)
        )
    }
}

/// `BECF_EDITOR_AUTO_KEYS` 已注入过的条目（每条只按一次；每次 Play 清空）。
static AUTO_KEYS_FIRED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

/// 访问上面那个表（`OnceLock` 初始化不是 const，`HashSet::new` 不能在 static 里直接调）。
fn auto_keys_fired() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    AUTO_KEYS_FIRED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

impl Editor {
    /// Play + Game 标签：把本帧键鼠快照喂给脚本运行时（`script_input` 全局快照）。
    ///
    /// 2026-12-14（3D 收口批 I）：编辑器此前**从不**调用 `script_input::set`，
    /// 于是 `key_pressed("space")` 恒为 false —— 3D「管道小鸟」Play 里小鸟永远停在
    /// READY、分数永远 0。这里改成与 `LevelGame` / `headless_play` 完全同一入口：
    /// 只在 Play + Game 标签喂输入，Scene 标签与 Edit 态一律 `clear()`，避免编辑器
    /// 导航的鼠标/键盘带动玩家角色（Unity Scene/Game 分离语义）。
    ///
    /// `vp` 是 Game 视口矩形（窗口坐标）。指针在视口外时只传 `(-1,-1)`，
    /// 防止点左侧层级/右侧检视器里的按钮误触 HUD。
    pub fn feed_play_input(
        &mut self,
        input: &crate::input::Input,
        vp: Rect,
        game_view: bool,
    ) {
        if !self.mode.is_playing() {
            self.play_input_src = "edit";
            crate::script_input::clear();
            return;
        }
        if !game_view {
            self.play_input_src = "scene";
            crate::script_input::clear();
            if let Some(rt) = self.play_rt.as_mut() {
                rt.ui_pointer_input([-1.0, -1.0], false, false);
            }
            return;
        }
        self.play_input_src = "game";
        let inside = vp.w > 1.0
            && vp.h > 1.0
            && input.mouse.x >= vp.x
            && input.mouse.x <= vp.x + vp.w
            && input.mouse.y >= vp.y
            && input.mouse.y <= vp.y + vp.h;
        let mut local = input.clone();
        let (ptr, down, pressed) = if inside {
            (
                [local.mouse.x, local.mouse.y],
                local.mouse_down[0],
                local.mouse_pressed[0],
            )
        } else {
            local.mouse = Vec2::new(-1.0, -1.0);
            local.mouse_down = [false; 3];
            local.mouse_pressed = [false; 3];
            ([-1.0, -1.0], false, false)
        };
        self.inject_auto_keys(&mut local);
        crate::script_input::set(&local);
        if let Some(rt) = self.play_rt.as_mut() {
            rt.set_ui_viewport(vp);
            rt.ui_pointer_input(ptr, down, pressed);
        }
    }

    /// 自动化钩子：`BECF_EDITOR_AUTO_KEYS="space@1.2,space@1.6"`（键名@秒）。
    ///
    /// 语义 = 「真按下一次」：每个条目只在 `play_elapsed` **首次跨过** 该时刻的那
    /// 一帧注入一次按下（`just_pressed` 只为真一帧），完成后条目作废（`PLAY_KEYS_FIRED`，
    /// `start_play_runtime` 会清空）。早先按固定时间窗实现时，60fps 下同一窗口会
    /// 命中两帧 → 一帧内连按两次「扇翅」（vy 被重置两次）→ 测试轨迹被带飞。
    /// 暂停后 `play_elapsed` 冻结，所以自动化脚本里的按键点必须排在暂停之前。
    fn inject_auto_keys(&self, input: &mut crate::input::Input) {
        let Ok(spec) = std::env::var("BECF_EDITOR_AUTO_KEYS") else {
            return;
        };
        let Ok(mut fired) = auto_keys_fired().lock() else {
            return;
        };
        for item in spec.split(',') {
            let item = item.trim();
            if item.is_empty() || fired.contains(item) {
                continue;
            }
            let (name, at) = match item.split_once('@') {
                Some((n, t)) => (n.trim(), t.trim()),
                None => (item, "0.5"),
            };
            let Ok(at) = at.parse::<f32>() else { continue };
            if self.play_elapsed >= at {
                if let Some(k) = crate::script_input::key_from_name(name) {
                    input.press(k);
                    eprintln!(
                        "[auto-key] press={name} at={at:.2} elapsed={:.4}",
                        self.play_elapsed
                    );
                    fired.insert(item.to_string());
                }
            }
        }
    }

    /// B21：仅在 Play 态推进最小刚体积分器。Edit/Stop 后不调用，世界由快照恢复。
    pub fn step_play_physics(&mut self, dt: f32) {
        if !self.mode.is_playing() {
            return;
        }
        // 2026-12-14：先跑真实运行时（脚本帧 → 2D 物理 → 2D 相机，顺序同 LevelGame），
        // 暂停/单步在这个函数内部裁决；再跑既有的 3D 刚体积分器（Edit 世界）。
        let stamp = "00:00".to_string();
        let stepped = self.step_play_runtime(dt, &stamp);
        if !stepped {
            return;
        }
        let Some(model) = self.entity_model.as_mut() else {
            return;
        };
        let dt = dt.clamp(0.0, 1.0 / 30.0);
        // 模拟时间由 `step_play_runtime` 统一累计（暂停/单步口径一致），这里不再加。
        let steps = crate::physics_integrator::integrate_world(
            &mut model.world,
            dt,
            0.0,
            &mut self.physics_velocities,
        );
        for step in steps {
            if step.grounded && step.bounced {
                eprintln!(
                    "[physics] id={} grounded y={:.4} vy={:.4} bounce",
                    step.id.0, step.pos_y, step.velocity_y
                );
            }
        }
    }

    // ---- B21 视口选择 / 三轴 gizmo / 拖拽落盘 ----

    /// 多选集合只读视图（Unity 语义：主选 `entity_selection` 是集合首元素）。
    pub fn selection_ids(&self) -> &[EntityId] {
        &self.entity_selection_set
    }

    /// 按实体 id 单选（替换当前选择），并同步旧层级行下标与展开祖先。
    pub fn select_entity_id(&mut self, id: EntityId) {
        if std::env::var_os("BECF_GIZMO_DIAG").is_some() {
            eprintln!(
                "[gizmo-diag] select_entity_id {:?} -> {:?} (frame={})",
                self.entity_selection, id, self.frame_count
            );
        }
        self.set_selection(vec![id]);
    }

    /// 追加选中（Shift 加选语义）；已在集合中则只提升为主选。
    fn add_to_selection(&mut self, id: EntityId) {
        if !self.entity_selection_set.contains(&id) {
            self.entity_selection_set.push(id);
        }
        self.entity_selection = Some(id);
        self.sync_hier_index();
        self.expand_ancestors(id);
        self.log_selection_change("add");
    }

    /// Unity 式 Shift 区间连选：在可见层级行序中取 anchor→target 的连续行。
    /// 纯函数；anchor/target 任一不在可见行序（折叠/滚动/失效）时返回 None，
    /// 调用方回退到逐个追加。
    fn contiguous_range_ids(
        order: &[EntityId],
        anchor: EntityId,
        target: EntityId,
    ) -> Option<Vec<EntityId>> {
        let a = order.iter().position(|x| *x == anchor)?;
        let b = order.iter().position(|x| *x == target)?;
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        Some(order[lo..=hi].to_vec())
    }

    /// Hierarchy Shift 点击：以当前主选为锚点，选中两者之间的连续可见行；
    /// 锚点不可见（折叠/滚动）时退化为追加单个，避免 Shift 点击无反应。
    fn select_hierarchy_range(
        &mut self,
        target: EntityId,
        rows: &[crate::entity_ui::HierRowView],
    ) {
        let order: Vec<EntityId> = rows.iter().map(|r| r.entity).collect();
        let Some(anchor) = self.entity_selection else {
            self.add_to_selection(target);
            return;
        };
        match Self::contiguous_range_ids(&order, anchor, target) {
            Some(ids) if !ids.is_empty() => {
                self.entity_selection_set = ids;
                self.entity_selection = Some(target);
                self.sync_hier_index();
                self.expand_ancestors(target);
                self.log_selection_change("range");
            }
            _ => self.add_to_selection(target),
        }
    }

    /// 切换选中（Ctrl 点选语义）：已在集合则移除，主选回退到剩余集合首元素；
    /// 不在集合则加入并把主选提升为该实体（Unity 活动对象语义）。
    fn toggle_selection(&mut self, id: EntityId) {
        if let Some(pos) = self.entity_selection_set.iter().position(|x| *x == id) {
            self.entity_selection_set.remove(pos);
            self.entity_selection = self.entity_selection_set.first().copied();
        } else {
            self.entity_selection_set.push(id);
            self.entity_selection = Some(id);
            self.expand_ancestors(id);
        }
        self.sync_hier_index();
        self.log_selection_change("toggle");
    }

    /// 清空选择（点击空白，无修饰键）。
    fn clear_selection(&mut self) {
        self.entity_selection = None;
        self.entity_selection_set = Vec::new();
        self.log_selection_change("clear");
    }

    /// 按世界现状裁剪选择集：只保留仍存在的实体；主选失效时回退到集合首元素。
    /// 撤销 / 重做 / Stop 还原后调用，保证选择集与世界一致（Unity 语义：失效对象自动取消选中）。
    fn prune_selection(&mut self) {
        let Some(model) = self.entity_model.as_ref() else {
            return;
        };
        let retained: Vec<EntityId> = self
            .entity_selection_set
            .iter()
            .copied()
            .filter(|id| model.world.get(*id).is_some())
            .collect();
        self.entity_selection = self
            .entity_selection
            .filter(|id| retained.contains(id))
            .or_else(|| retained.first().copied());
        self.entity_selection_set = retained;
        self.sync_hier_index();
        self.log_selection_change("prune");
    }

    /// 整体替换选择集（去重保序），主选 = 首元素（单选/框选/层级单击/自动选中都走这里）。
    fn set_selection(&mut self, ids: Vec<EntityId>) {
        let mut dedup: Vec<EntityId> = Vec::new();
        for id in ids {
            if !dedup.contains(&id) {
                dedup.push(id);
            }
        }
        self.entity_selection = dedup.first().copied();
        self.entity_selection_set = dedup;
        self.sync_hier_index();
        if let Some(id) = self.entity_selection {
            self.expand_ancestors(id);
        }
        self.log_selection_change("set");
    }

    /// 实体显示名（`name#id`）；model 缺失或无名时退化为 `#id`。
    fn selection_name(&self, id: EntityId) -> String {
        let name = self
            .entity_model
            .as_ref()
            .and_then(|m| m.world.get(id))
            .map(|e| e.name.clone());
        let num = id.as_u64();
        match name {
            Some(n) if !n.is_empty() => format!("{n}#{num}"),
            _ => format!("#{num}"),
        }
    }

    /// 选择状态变更时输出唯一真相快照（`BECF_GIZMO_DEBUG=1`）。
    ///
    /// 一行同时给出：`primary`（Inspector / 碰撞手柄 / F 聚焦读取）、
    /// `set`（层级高亮 / gizmo 线框读取）、`set_first`、legacy `hier`，以及
    /// `primary_in_set` 不变量。运行时可用它与同帧 `[gizmo-debug] selected=` 对照，
    /// 确认「gizmo 选中 / Inspector 名 / 层级高亮名」三者一致。
    fn log_selection_change(&self, reason: &str) {
        if !crate::collider_gizmo::debug_enabled() {
            return;
        }
        let set_names = self
            .entity_selection_set
            .iter()
            .map(|id| self.selection_name(*id))
            .collect::<Vec<_>>()
            .join(",");
        let primary = self
            .entity_selection
            .map(|id| self.selection_name(id))
            .unwrap_or_else(|| "None".to_string());
        let set_first = self
            .entity_selection_set
            .first()
            .map(|id| self.selection_name(*id))
            .unwrap_or_else(|| "None".to_string());
        let primary_in_set = self
            .entity_selection
            .map(|p| self.entity_selection_set.contains(&p))
            .unwrap_or(true);
        eprintln!(
            "[select-sync] reason={reason} primary={primary} set=[{set_names}] \
             set_first={set_first} hier={} primary_in_set={primary_in_set}",
            self.sel_hier
        );
    }

    /// 旧层级行索引 `sel_hier` 的同步钩子（保留签名以兼容各选择写入口）。
    ///
    /// 历史实现曾在 `entity_model=Some` 时用 `model.world.entities.position(id)`
    /// 回写 `sel_hier`，但该位置是 **runtime EntityWorld 数组下标**，与旧扁平场景
    /// 节点行号（以及新树状层级的可见行号）不是同一空间：prefab 实例化、插入/删除、
    /// 重排都会让二者错位。新 EntityId 层级/Inspector/gizmo 全部只读
    /// `entity_selection_set`/`entity_selection`；model 模式下 `sel_hier` 没有任何
    /// 活跃读取方（仅 `entity_model=None` 的 legacy 分支使用，且由行点击直接写）。
    /// 因此这里在 model 模式下**不再回写**，避免错位的 node 下标经
    /// `node_world_aabb(sel_hier)` 等回退路径污染聚焦/拾取。
    fn sync_hier_index(&mut self) {
        // no-op：legacy 模式的 sel_hier 由旧层级点击（draw_editor 的 else 分支）维护。
    }

    fn expand_ancestors(&mut self, id: EntityId) {
        let Some(model) = self.entity_model.as_ref() else {
            return;
        };
        if let Some(e) = model.world.get(id) {
            let mut parent = e.parent;
            while let Some(pid) = parent {
                self.entity_expanded.insert(pid);
                parent = model.world.get(pid).and_then(|p| p.parent);
            }
        }
    }

    /// 框选拖拽阈值（像素）：位移小于该值视为点击，不触发矩形框选。
    const MARQUEE_THRESHOLD_PX: f32 = 3.0;

    /// 框选手状态推进：按住中记录矩形；松手时按阈值分流为点击拾取或矩形框选。
    fn update_marquee_selection(&mut self, game: &dyn Game, vp: Rect, input: &Input) {
        let Some(anchor) = self.marquee_anchor else {
            return;
        };
        if self.entity_model.is_none() || self.is_playing() {
            self.marquee_anchor = None;
            self.marquee_rect = None;
            return;
        }
        if input.mouse_down[0] && self.gizmo_drag.is_none() {
            let cur = input.mouse;
            let rect = Rect::new(
                anchor.x.min(cur.x),
                anchor.y.min(cur.y),
                (cur.x - anchor.x).abs(),
                (cur.y - anchor.y).abs(),
            );
            if rect.w >= Self::MARQUEE_THRESHOLD_PX || rect.h >= Self::MARQUEE_THRESHOLD_PX {
                self.marquee_rect = Some(rect);
            } else {
                self.marquee_rect = None;
            }
            return;
        }
        // 松手：结束手势并落选择结果。
        let shift = input.is_down(Key::Shift);
        let ctrl = input.is_down(Key::Ctrl);
        if let Some(rect) = self.marquee_rect.take() {
            let picked = self.pick_in_rect(game, vp, rect);
            let count = picked.len();
            self.apply_rect_selection(picked, shift, ctrl);
            self.pick_rect = None;
            self.pick_hint = Some(format!("框选 {} 个实体", self.entity_selection_set.len()));
            eprintln!("[editor-pick] marquee picked={count} set={:?}", self.entity_selection_set);
        } else {
            let picked = self.pick_at_cursor(game, vp, input.mouse);
            self.apply_click_selection(picked, shift, ctrl);
            // 双击已在按下时判定并聚焦（见视口按下分支），松手不再重复判定。
        }
        self.marquee_anchor = None;
    }

    /// 光标射线拾取（与旧单击路径同一 `pick_entity_world` 最近 AABB 命中）。
    ///
    /// 相机口径：Edit 态一律用**编辑器自己的相机**（`editor_cam.descriptor()`）。
    /// 拆库后 Edit 态宿主可能不提供相机（`EmptyGame::editor_camera()=None`），
    /// 继续只问宿主会导致“视口里点不动模型”。
    fn pick_at_cursor(&self, _game: &dyn Game, vp: Rect, point: Vec2) -> Option<EntityId> {
        let model = self.entity_model.as_ref()?;
        let cam = self.editor_camera_descriptor().unwrap_or_else(|| self.editor_cam.descriptor());
        // 真实射线拾取：逐实体取“模型顶点 AABB → 实体尺寸”的真实包围盒，
        // 做 slab 求交取最近命中（先前的 `pick_entity_world` 只看 `entity.size`，
        // OBJ 导入的网格 size 常为 0/占位，导致视口里点不到模型）。
        let (origin, dir) = screen_ray(vp, point, cam);
        // P0-E/F：图标命中优先（图标画在世界之上，点图标即选中该对象；
        // 空对象/相机/灯光/地形没有可拾取几何，只能靠图标命中）。
        if self.icon_visible {
            let mut best: Option<(f32, EntityId)> = None;
            for (id, x, y) in &self.icon_screens {
                let d = ((point.x - x).powi(2) + (point.y - y).powi(2)).sqrt();
                if d <= Self::ICON_HIT_PX && best.map_or(true, |(bd, _)| d < bd) {
                    best = Some((d, EntityId(*id)));
                }
            }
            if let Some((_, id)) = best {
                return Some(id);
            }
        }
        let mut best: Option<(f32, EntityId)> = None;
        for e in &model.world.entities {
            if !e.active || !e.visible || e.locked {
                continue;
            }
            if matches!(
                e.kind,
                crate::entity::EntityKind::Camera | crate::entity::EntityKind::Light
            ) {
                continue;
            }
            let Some((mn, mx)) = self.focus_bounds(e.id) else {
                continue;
            };
            if mn == mx {
                continue; // 空对象/无几何：不给射线体积，避免“点到看不见的东西”
            }
            if let Some(t) = ray_aabb_t(origin, dir, mn, mx) {
                if best.map_or(true, |(bt, _)| t < bt) {
                    best = Some((t, e.id));
                }
            }
        }
        best.map(|(_, id)| id)
    }

    /// 矩形框选：实体世界 AABB 投影到屏幕后与框选矩形相交即命中（复用
    /// `project_aabb_screen`；相机/灯光为编辑器辅助对象，不参与框选，与单击口径一致）。
    fn pick_in_rect(&self, game: &dyn Game, vp: Rect, rect: Rect) -> Vec<EntityId> {
        let Some(model) = self.entity_model.as_ref() else {
            return Vec::new();
        };
        // 与单击同口径：Edit 态用编辑器自己的相机，不依赖宿主是否提供相机。
        let cam = self.editor_camera_descriptor().unwrap_or_else(|| self.editor_cam.descriptor());
        let mut out = Vec::new();
        for e in &model.world.entities {
            if !e.active || !e.visible {
                continue;
            }
            if matches!(
                e.kind,
                crate::entity::EntityKind::Camera | crate::entity::EntityKind::Light
            ) {
                continue;
            }
            // AABB 优先取实体世界包围盒（mesh/collider）；无几何实体回退到
            // Transform 世界位置 × Entity.size 的半尺寸，与单击 pick_entity_world 口径一致。
            let aabb = model.world.entity_world_aabb(e.id).or_else(|| {
                let (pos, _, scale) = model.world.world_transform(e.id)?;
                let half = [
                    e.size[0] * scale[0] * 0.5,
                    e.size[1] * scale[1] * 0.5,
                    e.size[2] * scale[2] * 0.5,
                ];
                if half.iter().all(|h| *h == 0.0) {
                    return None;
                }
                Some((
                    [pos[0] - half[0], pos[1] - half[1], pos[2] - half[2]],
                    [pos[0] + half[0], pos[1] + half[1], pos[2] + half[2]],
                ))
            });
            let Some((mn, mx)) = aabb else {
                continue;
            };
            let Some(proj) = project_aabb_screen(vp, cam.clone(), mn, mx) else {
                continue;
            };
            if rect.overlaps(&proj) {
                out.push(e.id);
            }
        }
        out
    }

    /// 点击拾取结果按修饰键落选择：Ctrl 切换、Shift 追加、无修饰替换；未命中时空修饰键才清空。
    fn apply_click_selection(&mut self, picked: Option<EntityId>, shift: bool, ctrl: bool) {
        match picked {
            Some(id) => {
                if ctrl {
                    self.toggle_selection(id);
                } else if shift {
                    self.add_to_selection(id);
                } else {
                    self.select_entity_id(id);
                }
                self.pick_rect = None;
                self.pick_hint = Some("已从场景对象列表/视口选中实体".to_string());
                eprintln!("[editor-pick] entity={id:?}");
            }
            None => {
                if std::env::var_os("BECF_GIZMO_DIAG").is_some() {
                    eprintln!(
                        "[gizmo-diag] viewport miss at clears selection set={:?}",
                        self.entity_selection_set
                    );
                }
                if !shift && !ctrl {
                    self.clear_selection();
                }
                self.pick_rect = None;
                self.pick_hint = Some("未命中场景实体".to_string());
            }
        }
    }

    /// P0-E/P0-ICON：本帧要画的场景图标（按实体组件推导，非 Mesh 对象也有图标）。
    ///
    /// 口径：主图标由 [`crate::icon_registry::main_icon`] 统一给出（`Cloud > Terrain >
    /// Camera > Light > Mesh > Sprite > Ui > Collider > Rigidbody > Audio > Particle >
    /// Animator > Listener > Dialogue > Trigger > Empty`），**任何实体都必然进列表**，
    /// 不再出现「有组件但视口没有图标」的空节点。
    ///
    /// 有真实几何的 Mesh 由渲染器自己判断后跳过（几何即标识）；有 Mesh 组件但资产
    /// 缺失的实体由渲染器画告警色 Mesh 图标；带 Script 的打角标。
    pub fn icon_instances(&self) -> Vec<crate::editor_render::IconInstance> {
        let Some(model) = self.entity_model.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for e in &model.world.entities {
            if !e.active || !e.visible {
                continue;
            }
            let kind = crate::icon_registry::main_icon(e);
            out.push(crate::editor_render::IconInstance {
                id: e.id.0,
                pos: e.transform.pos,
                kind,
                selected: self.entity_selection_set.contains(&e.id),
                script: !e.scripts.is_empty(),
            });
        }
        out
    }

    /// 渲染器回执的图标屏幕位置（拾取/标签用）。
    pub fn set_icon_screens(&mut self, v: Vec<(u64, f32, f32)>) {
        self.icon_screens = v;
    }

    pub fn icon_visible(&self) -> bool {
        self.icon_visible
    }

    /// 双击判定（Unity `Frame Selected` 入口）：同一作用域、同一实体、间隔 ≤
    ///
    /// 作用域取值：0=Hierarchy 行，1=视口。分开记，避免“先点行再点视口”误判双击。
    fn is_double_click(&mut self, scope: u8, id: EntityId) -> bool {
        let now = std::time::Instant::now();
        let hit = matches!(
            self.last_click_target,
            Some((s, prev, at))
                if s == scope
                    && prev == id
                    && now.duration_since(at).as_millis() as u64 <= Self::DOUBLE_CLICK_MS
        );
        self.last_click_target = if hit { None } else { Some((scope, id, now)) };
        hit
    }

    /// 双击间隔阈值（毫秒）。取 Windows 默认双击速度上限附近，避免“慢点点两下”也聚焦。
    const DOUBLE_CLICK_MS: u64 = 350;

    /// 图标命中半径（像素）。图标屏幕尺寸恒定，命中区略大于图形本身。
    const ICON_HIT_PX: f32 = 11.0;

    /// 聚焦用的世界 AABB。
    ///
    /// 口径（Unity `Frame Selected`）：优先**模型真实包围盒**（OBJ/.bf 顶点 AABB
    /// 经世界变换），其次实体声明尺寸（`entity_world_aabb`），最后退回 Transform
    /// 原点（空对象没有 renderer）。**不使用 OBB 调试盒**。
    fn focus_bounds(&self, id: EntityId) -> Option<([f32; 3], [f32; 3])> {
        let model = self.entity_model.as_ref()?;
        let e = model.entity(id)?;
        let (pos, yaw, scale) = model.world.world_transform(id)?;
        if let Some(mesh) = e.mesh.as_ref() {
            if let Some((mn, mx)) = crate::editor_render::mesh_bounds(&mesh.volume, &mesh.segment)
            {
                return Some(world_aabb_of_local_bounds(mn, mx, pos, yaw, scale));
            }
        }
        if let Some(aabb) = model.world.entity_world_aabb(id) {
            return Some(aabb);
        }
        // 非 Mesh 对象（P0-F）：Camera 用图标/机身包围盒，Light 用图标包围盒，
        // 其余空对象退回 Transform 原点（零尺寸，`focus` 用最小半径兜底）。
        let bounds = {
            let e = self.entity_model.as_ref().and_then(|m| m.entity(id));
            let has_cam = e.map(|e| !e.cameras.is_empty()).unwrap_or(false);
            let has_light = e.map(|e| !e.lights.is_empty()).unwrap_or(false);
            if has_cam {
                let h = 0.45f32;
                let mut mn = [pos[0] - h, pos[1] - h * 0.6, pos[2] - h * 1.6];
                let mut mx = [pos[0] + h, pos[1] + h * 0.6, pos[2] + h * 1.6];
                // Unity Frame Selected：相机把可视视锥并入包围盒。far=4000 时整段并入
                // 会把视图拉到天上，故聚焦口径按 8m 截断；视锥绘制本身仍用真实 far。
                if let Some(cam) = e.and_then(|e| e.cameras.iter().find(|c| c.enabled).or(e.cameras.first()))
                {
                    let pts = camera_frustum_corners(
                        cam.fov_y,
                        cam.near,
                        cam.far.min(8.0),
                        16.0 / 9.0,
                        pos,
                        yaw,
                    );
                    for p in pts {
                        for k in 0..3 {
                            mn[k] = mn[k].min(p[k]);
                            mx[k] = mx[k].max(p[k]);
                        }
                    }
                }
                Some((mn, mx))
            } else if has_light {
                let h = 0.35f32;
                Some((
                    [pos[0] - h, pos[1] - h, pos[2] - h],
                    [pos[0] + h, pos[1] + h, pos[2] + h],
                ))
            } else {
                None
            }
        };
        if let Some(b) = bounds {
            return Some(b);
        }
        // 空对象 / 无几何：Transform 原点（零尺寸，`focus` 会用最小半径兜底）。
        Some((pos, pos))
    }

    /// 聚焦 AABB 的来源口径（写进证据：`mesh` 顶点 AABB / `size` 实体尺寸 / `origin` 原点）。
    fn focus_bounds_src(&self, id: EntityId) -> &'static str {
        let mesh_hit = self
            .entity_model
            .as_ref()
            .and_then(|m| m.entity(id))
            .and_then(|e| e.mesh.as_ref())
            .and_then(|mesh| crate::editor_render::mesh_bounds(&mesh.volume, &mesh.segment))
            .is_some();
        if mesh_hit {
            "mesh"
        } else if self
            .entity_model
            .as_ref()
            .and_then(|m| m.world.entity_world_aabb(id))
            .is_some()
        {
            "size"
        } else {
            "origin"
        }
    }

    /// 聚焦证据（双击 / F 共用）：`[editor-focus]` 行 + 日志面板一行。
    fn log_focus(&mut self, id: EntityId, before: EditorPose, trigger: &str) {
        let after = self.editor_cam.pose();
        let after_dist = (self.editor_cam.pos - self.editor_cam.pivot).len();
        let d = [
            before.pos[0] - before.pivot[0],
            before.pos[1] - before.pivot[1],
            before.pos[2] - before.pivot[2],
        ];
        let before_dist = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        let src = self.focus_bounds_src(id);
        let name = self
            .entity_model
            .as_ref()
            .and_then(|m| m.entity(id))
            .map(|e| e.name.clone())
            .unwrap_or_default();
        eprintln!(
            "[editor-focus] entity={} name={name} src={src} trigger={trigger} \
             target_before=[{:.4},{:.4},{:.4}] dist_before={before_dist:.4} \
             target_after=[{:.4},{:.4},{:.4}] dist_after={after_dist:.4}",
            id.as_u64(),
            before.pivot[0],
            before.pivot[1],
            before.pivot[2],
            after.pivot[0],
            after.pivot[1],
            after.pivot[2]
        );
        self.log(
            "00:00",
            LogLevel::Info,
            &format!("聚焦 {name}（dist {after_dist:.2}m，src={src}）"),
        );
        self.editor_pose_dirty = true;
    }

    /// 聚焦到实体（双击 / F）：只改 Editor 相机 `pivot/target` 与 `dist`，
    /// 不写场景、不动 Game 相机；Play 态禁用。
    fn frame_entity(&mut self, id: EntityId) {
        if self.mode.is_playing() {
            return;
        }
        let Some(aabb) = self.focus_bounds(id) else {
            return;
        };
        let before = self.editor_cam.pose();
        self.editor_cam.focus(Some(aabb), None);
        self.log_focus(id, before, "dblclick");
    }

    /// 框选结果按修饰键落选择：Ctrl 与现有集合对称差、Shift 并集、无修饰替换。
    fn apply_rect_selection(&mut self, picked: Vec<EntityId>, shift: bool, ctrl: bool) {
        if ctrl {
            let mut next = self.entity_selection_set.clone();
            for id in picked {
                if let Some(pos) = next.iter().position(|x| *x == id) {
                    next.remove(pos);
                } else {
                    next.push(id);
                }
            }
            self.set_selection(next);
        } else if shift {
            let mut next = self.entity_selection_set.clone();
            for id in picked {
                if !next.contains(&id) {
                    next.push(id);
                }
            }
            self.set_selection(next);
        } else {
            self.set_selection(picked);
        }
    }

    /// Delete / Backspace：删除全部选中实体（级联软删除，可 Undo）。
    /// 选中集同时含父子时只删根（父的子树随父删除），避免对子命令报“不存在”。
    fn delete_selection(&mut self, stamp: &str) {
        if self.is_playing() {
            return;
        }
        let ids = self.entity_selection_set.clone();
        if ids.is_empty() {
            return;
        }
        let selected: HashSet<EntityId> = ids.iter().copied().collect();
        let roots: Vec<EntityId> = ids
            .iter()
            .copied()
            .filter(|id| {
                let Some(model) = self.entity_model.as_ref() else {
                    return true;
                };
                let mut ancestor = model.world.get(*id).and_then(|e| e.parent);
                let mut inside = false;
                while let Some(p) = ancestor {
                    if selected.contains(&p) {
                        inside = true;
                        break;
                    }
                    ancestor = model.world.get(p).and_then(|e| e.parent);
                }
                !inside
            })
            .collect();
        for id in roots {
            self.entity_execute(stamp, EntityCommand::DeleteEntity { entity: id });
        }
        // Unity：删除后清空选择（被删实体已在世界失效，剩余选择不保留）。
        self.clear_selection();
    }

    /// Ctrl+D：复制选中根实体；副本由 `DuplicateEntities` 命令一次性作为一步撤销，
    /// 复制完成后选中全部副本。
    fn duplicate_selection(&mut self, stamp: &str) {
        if self.is_playing() {
            return;
        }
        let mut ids = self.entity_selection_set.clone();
        if ids.is_empty() {
            if let Some(id) = self.entity_selection {
                ids.push(id);
            } else {
                return;
            }
        }
        self.entity_execute(stamp, EntityCommand::DuplicateEntities { entities: ids });
    }

    /// 工具栏/快捷键对应的 gizmo 模式：工具 1=平移、2=旋转、3=缩放；0=选择（不拖轴）。
    fn gizmo_mode(&self) -> Option<GizmoMode> {
        match self.tool {
            1 => Some(GizmoMode::Translate),
            2 => Some(GizmoMode::Rotate),
            3 => Some(GizmoMode::Scale),
            _ => None,
        }
    }

    fn gizmo_camera_parts(&self, game: &dyn Game, vp: Rect) -> Option<(EditorCamera, [f32; 4])> {
        // 命中/深度计算优先用宿主相机（与渲染同源）；宿主不提供时回退编辑器内部相机。
        let cam = game
            .editor_camera()
            .unwrap_or_else(|| self.editor_cam.descriptor());
        Some((
            cam,
            [vp.x, vp.y, vp.w, vp.h],
        ))
    }

    fn gizmo_geometry(&self, game: &dyn Game, vp: Rect) -> Option<GizmoGeometry> {
        let model = self.entity_model.as_ref()?;
        let id = self.entity_selection?;
        let cam = game
            .editor_camera()
            .unwrap_or_else(|| self.editor_cam.descriptor());
        Self::gizmo_geometry_build(model, id, &cam, vp, self.coord_mode, self.pivot_mode)
            .ok()
    }

    /// 几何构建的统一实现；`Err(&'static str)` 供证据 JSON 定位“为什么 gizmo 为空”。
    fn gizmo_geometry_build(
        model: &EditorModel,
        id: EntityId,
        cam: &EditorCamera,
        vp: Rect,
        coord: CoordMode,
        pivot: PivotMode,
    ) -> Result<GizmoGeometry, &'static str> {
        let e = model.world.get(id).ok_or("entity_missing")?;
        if e.locked {
            return Err("entity_locked");
        }
        if !e.visible {
            return Err("entity_hidden");
        }
        // GAP 3.4：Pivot＝实体枢轴世界位置；Center＝选中世界包围盒中心（取不到回退枢轴）。
        // GAP 3.3/父链：位置与 yaw 一律取 `world_transform`（父链位置/旋转累加），
        // 不用实体局部 transform，保证父级旋转后子物体轴方向跟随。
        let (world_pos, world_yaw, _world_scale) =
            model.world.world_transform(id).ok_or("world_transform_missing")?;
        let origin_world: [f32; 3] = match pivot {
            PivotMode::Pivot => world_pos,
            PivotMode::Center => model
                .world
                .entity_world_aabb(id)
                .map(|(mn, mx)| {
                    [
                        (mn[0] + mx[0]) * 0.5,
                        (mn[1] + mx[1]) * 0.5,
                        (mn[2] + mx[2]) * 0.5,
                    ]
                })
                .unwrap_or(world_pos),
        };
        // GAP 3.3：Local 下三轴按世界 yaw 变换；Global 用世界轴。
        let basis = transform_basis(coord, world_yaw);
        let eye = [cam.eye.x, cam.eye.y, cam.eye.z];
        let target = [cam.target.x, cam.target.y, cam.target.z];
        let up = [cam.up.x, cam.up.y, cam.up.z];
        let vp4 = [vp.x, vp.y, vp.w, vp.h];
        let origin = gizmo_project_point(eye, target, up, cam.fov_y, vp4, origin_world)
            .ok_or("origin_behind_camera")?;
        // GizmoGeometry 契约：轴端点是“原点 + 该轴 1m”的屏幕投影，故倍率为 1.0。
        let axis = |d: [f32; 3]| -> Option<[f32; 2]> {
            gizmo_project_point(
                eye,
                target,
                up,
                cam.fov_y,
                vp4,
                [
                    origin_world[0] + d[0],
                    origin_world[1] + d[1],
                    origin_world[2] + d[2],
                ],
            )
        };
        Ok(GizmoGeometry {
            origin,
            axis_x: axis(basis[0]).ok_or("axis_x_behind_camera")?,
            axis_y: axis(basis[1]).ok_or("axis_y_behind_camera")?,
            axis_z: axis(basis[2]).ok_or("axis_z_behind_camera")?,
            center_size: 7.0,
        })
    }

    /// 左键按下时优先命中 gizmo 轴；命中则开始拖拽并返回 true。
    fn begin_gizmo_drag(&mut self, game: &dyn Game, vp: Rect, mouse: Vec2) -> bool {
        // 双相机语义：Play 态不显示也不允许拖编辑器 gizmo（in_edit 为假）。
        if self.is_playing() {
            return false;
        }
        // 2D 视图没有 gizmo：左键只做选择/框选。
        if !self.mode_3d {
            return false;
        }
        if self.gizmo_drag.is_some() {
            return false;
        }
        let Some(mode) = self.gizmo_mode() else {
            // 选择工具（0）不拖轴，交给普通点选。
            return false;
        };
        let Some(geom) = self.gizmo_geometry(game, vp) else {
            if std::env::var_os("BECF_GIZMO_DIAG").is_some() {
                let reason = match (
                    self.entity_model.as_ref(),
                    self.entity_selection,
                    Some(self.editor_cam.descriptor()),
                ) {
                    (Some(m), Some(id), Some(cam)) => {
                        Self::gizmo_geometry_build(
                            m,
                            id,
                            &cam,
                            vp,
                            self.coord_mode,
                            self.pivot_mode,
                        )
                        .err()
                        .unwrap_or("ok")
                    }
                    (None, _, _) => "no_model",
                    (_, None, _) => "no_selection",
                    (_, _, None) => "no_camera",
                };
                eprintln!("[gizmo-diag] begin drag geometry None: {reason}");
            }
            return false;
        };
        let Some(axis) = gizmo_hit_test(&geom, [mouse.x, mouse.y], mode) else {
            return false;
        };
        let Some(model) = self.entity_model.as_ref() else {
            return false;
        };
        let Some(id) = self.entity_selection else {
            return false;
        };
        let Some(e) = model.world.get(id) else {
            return false;
        };
        let Some((world_pos, world_yaw, world_scale)) = model.world.world_transform(id) else {
            return false;
        };
        let pivot_world = match self.pivot_mode {
            PivotMode::Pivot => world_pos,
            PivotMode::Center => model
                .world
                .entity_world_aabb(id)
                .map(|(mn, mx)| {
                    [
                        (mn[0] + mx[0]) * 0.5,
                        (mn[1] + mx[1]) * 0.5,
                        (mn[2] + mx[2]) * 0.5,
                    ]
                })
                .unwrap_or(world_pos),
        };
        let parent = e.parent.and_then(|p| model.world.world_transform(p));
        let (cam, _vp4) = match self.gizmo_camera_parts(game, vp) {
            Some(x) => x,
            None => return false,
        };
        let depth = {
            let forward = (cam.target - cam.eye).normalized();
            let p = Vec3::new(world_pos[0], world_pos[1], world_pos[2]);
            (p - cam.eye).dot(forward)
        };
        // 平移/缩放：世界单位/像素；旋转：弧度/像素（垂直视场角均摊到视口高度）。
        let world_per_px = match mode {
            GizmoMode::Rotate => cam.fov_y / vp.h.max(1.0),
            _ => 2.0 * depth.max(0.1) * (cam.fov_y * 0.5).tan() / vp.h.max(1.0),
        };
        let axis_screen = match axis {
            GizmoAxis::X => [geom.axis_x[0] - geom.origin[0], geom.axis_x[1] - geom.origin[1]],
            GizmoAxis::Y => [geom.axis_y[0] - geom.origin[0], geom.axis_y[1] - geom.origin[1]],
            GizmoAxis::Z => [geom.axis_z[0] - geom.origin[0], geom.axis_z[1] - geom.origin[1]],
            // Center 走屏幕 x/y 直改，不使用轴方向。
            GizmoAxis::Center => [0.0, 0.0],
        };
        self.gizmo_drag = Some(GizmoDragState {
            entity: id,
            mode,
            axis,
            start_world_pos: world_pos,
            start_world_yaw: world_yaw,
            start_world_scale: world_scale,
            start_scale: e.transform.scale,
            pivot_world,
            parent,
            coord: self.coord_mode,
            start_mouse: [mouse.x, mouse.y],
            axis_screen,
            world_per_px,
            committed: false,
            collider: None,
        });
        if std::env::var_os("BECF_GIZMO_DIAG").is_some() {
            eprintln!(
                "[gizmo-diag] begin drag mode={mode:?} axis={axis:?} mouse=({:.1},{:.1}) origin=({:.1},{:.1}) wpp={:.4}",
                mouse.x, mouse.y, geom.origin[0], geom.origin[1], world_per_px
            );
        }
        true
    }

    /// 鼠标移动时沿固定轴更新 transform；首次实际移动写入撤销检查点。
    ///
    /// `snap` 为 Ctrl 吸附步长（平移世界单位 / 旋转角度 / 缩放比例）；`None` 不吸附。
    fn update_gizmo_drag(
        &mut self,
        game: &mut dyn Game,
        mouse: Vec2,
        snap: Option<f32>,
    ) {
        // P0-6：Collider2D 手柄拖拽复用同一 gizmo_drag 状态机，写回组件字段。
        let collider_payload = self.gizmo_drag.as_ref().and_then(|d| d.collider);
        if let Some(payload) = collider_payload {
            self.update_collider_drag(payload, mouse, snap);
            return;
        }
        let Some(drag) = self.gizmo_drag else {
            return;
        };
        let Some(model) = self.entity_model.as_mut() else {
            return;
        };
        // 先读当前值（只读实体），再决定是否打撤销点，最后写回——避免
        // `world.get_mut` 的可变借用跨过 `self.entity_history` 的写操作。
        let Some((cur_pos, cur_yaw, cur_scale, scene_id)) = model.world.get(drag.entity).map(
            |e| {
                (
                    e.transform.pos,
                    e.transform.yaw,
                    e.transform.scale,
                    e.scene_id.clone(),
                )
            },
        ) else {
            self.gizmo_drag = None;
            return;
        };
        let screen_delta = [mouse.x - drag.start_mouse[0], mouse.y - drag.start_mouse[1]];

        let target_world: ([f32; 3], f32, [f32; 3]) = match drag.mode {
            GizmoMode::Translate => {
                // GAP 3.3：Local 模式沿实体局部基向量分解世界位移；Global 沿世界轴。
                let basis = transform_basis(drag.coord, drag.start_world_yaw);
                let world_pos = drag_translate(
                    drag.start_world_pos,
                    basis,
                    drag.axis,
                    screen_delta,
                    drag.axis_screen,
                    drag.world_per_px,
                    snap,
                );
                (world_pos, drag.start_world_yaw, drag.start_world_scale)
            }
            GizmoMode::Rotate => {
                let snap_deg = snap.map(|_| 15.0);
                let new_world_yaw = drag_rotate_yaw(
                    drag.start_world_yaw,
                    screen_delta[0],
                    drag.world_per_px,
                    snap_deg,
                );
                // GAP 3.4：绕选中枢轴（枢轴＝自身枢轴或包围盒中心）旋转，位置随枢轴一起绕转。
                let new_world_pos = rotate_about_pivot(
                    drag.start_world_pos,
                    drag.start_world_yaw,
                    new_world_yaw,
                    drag.pivot_world,
                );
                (new_world_pos, new_world_yaw, drag.start_world_scale)
            }
            GizmoMode::Scale => {
                let parent_scale = drag.parent.map(|(_, _, s)| s).unwrap_or([1.0; 3]);
                let new_local_scale = drag_scale(
                    drag.start_scale,
                    drag.axis,
                    screen_delta,
                    drag.axis_screen,
                    drag.world_per_px,
                    snap,
                );
                let new_world_scale = [
                    parent_scale[0] * new_local_scale[0],
                    parent_scale[1] * new_local_scale[1],
                    parent_scale[2] * new_local_scale[2],
                ];
                // GAP 3.4：缩放同样绕枢轴，偏移量逐轴按缩放比变化。
                let new_world_pos = scale_about_pivot(
                    drag.start_world_pos,
                    drag.start_world_scale,
                    new_world_scale,
                    drag.pivot_world,
                );
                (new_world_pos, drag.start_world_yaw, new_world_scale)
            }
        };
        // 世界结果反解为局部 transform 再写回（父链场景下保持父级贡献不变）。
        let (new_pos, new_yaw, new_scale) =
            world_to_local(drag.parent, target_world.0, target_world.1, target_world.2);
        let moved = (new_pos[0] - cur_pos[0]).abs() > 1e-5
            || (new_pos[1] - cur_pos[1]).abs() > 1e-5
            || (new_pos[2] - cur_pos[2]).abs() > 1e-5
            || (new_yaw - cur_yaw).abs() > 1e-5
            || (new_scale[0] - cur_scale[0]).abs() > 1e-5
            || (new_scale[1] - cur_scale[1]).abs() > 1e-5
            || (new_scale[2] - cur_scale[2]).abs() > 1e-5;

        if moved && !drag.committed {
            self.entity_history.checkpoint(model.clone());
            if let Some(d) = self.gizmo_drag.as_mut() {
                d.committed = true;
            }
        }
        // 顺序：先回灌宿主运行时真源（EngineGame.scene 节点 + entity_world），再写编辑器
        // EntityWorld。若反序，检查器/state.json 已变而本帧渲染仍读旧 scene，画面与读数分裂。
        if moved {
            game.editor_sync_entity_transform(
                drag.entity,
                &scene_id,
                new_pos,
                new_yaw,
                new_scale,
            );
        }
        if let Some(e) = model.world.get_mut(drag.entity) {
            e.transform.pos = new_pos;
            e.transform.yaw = new_yaw;
            e.transform.scale = new_scale;
        }
    }

    /// 松手：若发生过移动，把 transform 写回当前场景文件，并回读宿主场景节点做一致性校验。
    fn end_gizmo_drag(&mut self, game: &mut dyn Game, stamp: &str) {
        let Some(drag) = self.gizmo_drag.take() else {
            return;
        };
        // P0-6：碰撞体手柄松手收尾（撤销步在首次移动时已压入）。
        if let Some(payload) = drag.collider {
            self.end_collider_drag(payload, drag.committed, stamp);
            return;
        }
        if !drag.committed {
            // 按下但未发生实际移动：清掉 begin 时的“正在拖拽”提示。
            self.pick_hint = None;
            return;
        }
        // Unity 语义：拖拽只改内存并标脏，**不落盘**；`Ctrl+S`/保存命令才写 `.bscene`。
        // 旧实现每次松手都 `save_scene()` 全量重写，既与 Unity 不一致，又会在
        // 序列化口径不稳时把组件写丢（历史事故：第二个 Script 被抹掉）。
        let (pos, yaw, scale, scene_id) = {
            let Some(model) = self.entity_model.as_mut() else {
                return;
            };
            model
                .world
                .get(drag.entity)
                .map(|e| {
                    (
                        e.transform.pos,
                        e.transform.yaw,
                        e.transform.scale,
                        e.scene_id.clone(),
                    )
                })
                .unwrap_or_default()
        };
        self.scene_dirty = true;
        self.pick_hint = Some(format!(
            "已修改（未保存）：pos=({:.2},{:.2},{:.2}) yaw={:.1}° scale=({:.2},{:.2},{:.2}) — Ctrl+S 保存",
            pos[0], pos[1], pos[2], yaw, scale[0], scale[1], scale[2]
        ));
        self.log(
            stamp,
            LogLevel::Info,
            &format!(
                "gizmo 拖拽已改内存（未写盘，Ctrl+S 保存）：pos=({:.3},{:.3},{:.3}) yaw={:.3} scale=({:.3},{:.3},{:.3})",
                pos[0], pos[1], pos[2], yaw, scale[0], scale[1], scale[2]
            ),
        );
        eprintln!(
            "[editor-gizmo] dirty scene_id={scene_id:?} pos={pos:?} yaw={yaw:.4} scale={scale:?} saved=false"
        );
        {
            // 松手宿主回读校验：读渲染真源 EngineGame.scene 对应节点（engine 实现
            // editor_scene_node_transform；engine trait 默认 None）。容差 pos 1e-3m /
            // yaw 1e-3rad；数值不一致打 `[editor-sync][error]` 并打印两边值。
            let host_node = game.editor_scene_node_transform(&scene_id);
            match validate_drag_against_scene_node(&scene_id, (pos, yaw), host_node) {
                Ok(()) => {
                    eprintln!(
                        "[editor-sync][readback-ok] scene_id={scene_id:?} \
                         pos={pos:?} yaw={yaw:.5} 与宿主场景节点一致"
                    );
                }
                Err(e) => {
                    if host_node.is_none() {
                        // None = 节点缺失（scene_id 未命中，engine 另有 [WARN]）或宿主未实现回读；
                        // 不是“数值分裂”，记 Warn，不伪造一致。
                        eprintln!("[editor-sync][warn] {e}");
                        self.log(stamp, LogLevel::Warn, &e);
                    } else {
                        eprintln!("[editor-sync][error] {e}");
                        self.log(stamp, LogLevel::Error, &e);
                    }
                }
            }
            // 缩放 GAP：SceneNode 无 scale 字段，文件/实体有 scale，运行时模型不跟随。
            if scale != [1.0, 1.0, 1.0] {
                eprintln!(
                    "[editor-sync] GAP: SceneNode 缺 scale 字段；scene_id={scene_id:?} \
                     scale={scale:?} 仅落实体与文件，EngineGame.scene 运行时渲染不跟随。"
                );
            }
        }
    }

    // ── P0-6：Collider2D 手柄拖拽（复用 gizmo_drag 状态机 / projection / 撤销）──

    /// 2D 视图左键按下时命中 Collider2D 手柄并开始拖拽。
    ///
    /// 命中判定：把每个碰撞体的世界手柄用 `projection::current()` 投影到屏幕，
    /// 取 8px 内最近者（与 transform gizmo 端点容差同量级）。不另写像素反投影。
    /// 命中则占用本次按下（返回 true），调用方不再走框选/拾取。
    fn begin_collider_drag(&mut self, mouse: Vec2) -> bool {
        // 与 transform gizmo 同一套门控：Play 态不拖、仅 2D 视图、无进行中的拖拽。
        if self.is_playing() || self.mode_3d || self.gizmo_drag.is_some() {
            return false;
        }
        let Some(model) = self.entity_model.as_ref() else {
            return false;
        };
        let Some(id) = self.entity_selection else {
            return false;
        };
        let Some(e) = model.world.get(id) else {
            return false;
        };
        if e.colliders2d.is_empty() {
            return false;
        }
        let Some(snap) = crate::projection::current() else {
            return false;
        };

        let pos = [e.transform.pos[0], e.transform.pos[1]];
        let mut best: Option<(usize, crate::collider_gizmo::ColliderHandleKind, f32)> = None;
        for (ci, c) in e.colliders2d.iter().enumerate() {
            let geom = crate::collider_gizmo::ColliderGeom::from_comp(e, c);
            for h in crate::collider_gizmo::handles_from_geom(&geom) {
                let s = crate::projection::world_to_screen(&snap, [h.world[0], h.world[1], 0.0]);
                let sp = [s[0] as f32, s[1] as f32];
                let d = ((sp[0] - mouse.x).powi(2) + (sp[1] - mouse.y).powi(2)).sqrt();
                if d <= crate::collider_gizmo::HANDLE_HIT_PX
                    && best.map_or(true, |(_, _, bd)| d < bd)
                {
                    best = Some((ci, h.kind, d));
                }
            }
        }
        let Some((comp_index, kind, _)) = best else {
            return false;
        };
        let c = &e.colliders2d[comp_index];

        // 按下点反投影到世界（2D 正交 z 不敏感，depth=None）。
        let w = crate::projection::screen_to_world(&snap, mouse.x, mouse.y, None);
        let start_mouse_world = [w[0] as f32, w[1] as f32];
        let start =
            crate::collider_gizmo::ColliderDragStart::from_comp(pos, c, start_mouse_world);
        let payload = crate::collider_gizmo::ColliderDragPayload {
            entity: id,
            comp_index,
            kind,
            start,
        };

        // 复用 GizmoDragState 的按下/移动/松手分发与 committed 撤销门控；
        // transform 相关字段在 collider 分支不会被读取，填默认值即可。
        self.gizmo_drag = Some(GizmoDragState {
            entity: id,
            mode: GizmoMode::Translate,
            axis: GizmoAxis::Center,
            start_world_pos: [0.0; 3],
            start_world_yaw: 0.0,
            start_world_scale: [1.0; 3],
            start_scale: [1.0; 3],
            pivot_world: [0.0; 3],
            parent: None,
            coord: self.coord_mode,
            start_mouse: [mouse.x, mouse.y],
            axis_screen: [0.0, 0.0],
            world_per_px: 1.0,
            committed: false,
            collider: Some(payload),
        });
        true
    }

    /// 拖拽移动：屏幕鼠标 → 世界，跑纯函数求新 size/offset，首次实际变化压撤销点。
    fn update_collider_drag(
        &mut self,
        payload: crate::collider_gizmo::ColliderDragPayload,
        mouse: Vec2,
        snap: Option<f32>,
    ) {
        let Some(snap_proj) = crate::projection::current() else {
            return;
        };
        let w = crate::projection::screen_to_world(&snap_proj, mouse.x, mouse.y, None);
        let current_world = [w[0] as f32, w[1] as f32];
        let result = crate::collider_gizmo::apply_handle_drag(
            payload.kind,
            &payload.start,
            current_world,
            snap,
        );

        // 先只读比较，避免可变借用跨过 history 写。
        let changed = {
            let Some(model) = self.entity_model.as_ref() else {
                return;
            };
            model
                .world
                .get(payload.entity)
                .and_then(|e| e.colliders2d.get(payload.comp_index))
                .map(|c| result.differs_from(c))
                .unwrap_or(false)
        };
        if !changed {
            return;
        }

        // 首次实际移动：把拖动前模型压入撤销栈（与 transform gizmo 同一门控）。
        if let Some(drag) = self.gizmo_drag.as_mut() {
            if !drag.committed {
                if let Some(model) = self.entity_model.as_ref() {
                    self.entity_history.checkpoint(model.clone());
                }
                drag.committed = true;
            }
        }

        // 直接写编辑器权威世界；Inspector 每帧从同一 world 读值，松手即刷新，
        // 不维护第二份字段草稿。
        if let Some(model) = self.entity_model.as_mut() {
            if let Some(e) = model.world.get_mut(payload.entity) {
                if let Some(c) = e.colliders2d.get_mut(payload.comp_index) {
                    c.size_x = result.size_x;
                    c.size_y = result.size_y;
                    c.offset_x = result.offset_x;
                    c.offset_y = result.offset_y;
                }
            }
        }
        self.scene_dirty = true;
    }

    /// 松手：一次拖拽只占一步撤销（checkpoint 已在首次移动时压入，这里清 redo）。
    fn end_collider_drag(
        &mut self,
        payload: crate::collider_gizmo::ColliderDragPayload,
        committed: bool,
        stamp: &str,
    ) {
        if !committed {
            // 按下未移动：不压撤销点，清提示。
            self.pick_hint = None;
            return;
        }
        self.entity_history.commit();
        self.scene_dirty = true;

        let (size_x, size_y, offset_x, offset_y) = {
            let Some(model) = self.entity_model.as_ref() else {
                return;
            };
            model
                .world
                .get(payload.entity)
                .and_then(|e| e.colliders2d.get(payload.comp_index))
                .map(|c| (c.size_x, c.size_y, c.offset_x, c.offset_y))
                .unwrap_or_default()
        };
        self.pick_hint = Some(format!(
            "已修改 Collider2D（未保存，Ctrl+S 保存）：size=({size_x:.2},{size_y:.2}) \
             offset=({offset_x:.2},{offset_y:.2})"
        ));
        self.log(
            stamp,
            LogLevel::Info,
            &format!(
                "[collider-drag] entity={:?} comp={} kind={:?} size=({size_x:.3},{size_y:.3}) \
                 offset=({offset_x:.3},{offset_y:.3})",
                payload.entity, payload.comp_index, payload.kind
            ),
        );
    }

    /// 视口叠加层：三轴 gizmo（线+端点方块/旋转圆环/中心平面手柄）与选中 OBB。
    ///
    /// 必须在游戏 3D 渲染之后调用（见 app.rs 的 `draw_overlay`），否则会被世界像素覆盖。
    /// 相机由宿主每帧注入并缓存在 `last_camera`，这里不依赖 `Game`。
    fn draw_gizmo_overlay(
        &mut self,
        ui: &mut Ui,
        game: &mut dyn Game,
        cam: &EditorCamera,
        vp: Rect,
    ) {
        // 双相机语义：Play 态不显示任何编辑器 gizmo / 选中框 / 剪影（in_edit 为假即不画）。
        if self.is_playing() {
            return;
        }
        // 2D 视图：gizmo 是 3D 位移/旋转/缩放语义，2D 视图不画（只保留选择与拾取）。
        if !self.mode_3d {
            self.selection_rects.clear();
            return;
        }
        let Some(model) = self.entity_model.as_ref() else {
            return;
        };
        let Some(id) = self.entity_selection else {
            self.selection_rects = Vec::new();
            return;
        };

        // 多选附加实体：世界 AABB 投影屏幕选中框（主选走剪影 + gizmo，不重复画框）。
        self.selection_rects = self
            .entity_selection_set
            .iter()
            .filter(|sid| Some(**sid) != self.entity_selection)
            .filter_map(|sid| {
                let (mn, mx) = model.world.entity_world_aabb(*sid)?;
                project_aabb_screen(vp, cam.clone(), mn, mx)
            })
            .collect();

        // 每帧把“选中实体 + 正在拖拽的实体”的最新 transform 回灌宿主运行时真源
        // （engine 侧写 EngineGame.scene 节点 pos/yaw 与 entity_world）。scene_id 取
        // Entity.scene_id（.scene 字符串 id），不是 hierarchy 下标、也不是节点显示名。
        let mut sync_ids: Vec<crate::entity::EntityId> = vec![id];
        if let Some(drag) = self.gizmo_drag.as_ref() {
            if drag.entity != id {
                sync_ids.push(drag.entity);
            }
        }
        for sync_id in sync_ids {
            let Some(e) = model.world.get(sync_id) else { continue };
            let pos = e.transform.pos;
            let yaw = e.transform.yaw;
            let scale = e.transform.scale;
            let scene_id = e.scene_id.clone();
            // 先写宿主（game），再由 update_gizmo_drag 写 EditorModel.world；
            // 这里是每帧兜底（含未移动的选中帧），保证检查器/画面同源。
            game.editor_sync_entity_transform(sync_id, &scene_id, pos, yaw, scale);

            // 引擎侧节流 debug：首帧/每 30 帧一条，标注是否变化（拖动时不刷屏）。
            static SYNC_FRAMES: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            static SYNC_LAST: std::sync::Mutex<
                Option<(crate::entity::EntityId, [f32; 3], f32)>,
            > = std::sync::Mutex::new(None);
            let n = SYNC_FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let changed = {
                let mut last = SYNC_LAST.lock().unwrap();
                let ch = last.as_ref().map_or(true, |(lid, lp, ly)| {
                    *lid != sync_id
                        || (lp[0] - pos[0]).abs() > 1e-5
                        || (lp[1] - pos[1]).abs() > 1e-5
                        || (lp[2] - pos[2]).abs() > 1e-5
                        || (*ly - yaw).abs() > 1e-5
                });
                if ch {
                    *last = Some((sync_id, pos, yaw));
                }
                ch
            };
            if n == 1 || n % 30 == 0 {
                eprintln!(
                    "[editor-sync][engine] frame={n} id={sync_id:?} scene_id={scene_id:?} \
                     pos=[{:.3},{:.3},{:.3}] yaw={:.3} scale=[{:.2},{:.2},{:.2}] changed={changed}",
                    pos[0], pos[1], pos[2], yaw, scale[0], scale[1], scale[2]
                );
            }

            // 缩放 GAP：SceneNode 无 scale 字段，scale 只进实体世界与保存文件，
            // 运行时模型渲染不跟随（engine 单测已断言不得把 size 当 scale）。
            if scale != [1.0, 1.0, 1.0] {
                static SCALE_GAP_WARNED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !SCALE_GAP_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!(
                        "[editor-sync] GAP: SceneNode 缺 scale 字段；scene_id={scene_id:?} \
                         scale={scale:?} 仅写入 EntityWorld 与场景文件，运行时模型渲染不跟随。"
                    );
                }
            }
        }

        // 模型剪影：GPU 渲染回调（第 33 轮主线已在 engine 实现：EntityId→scene_id→反向壳）。
        // 默认开启；BECF_EDITOR_SILHOUETTE=0 可关闭。绝不在编辑器侧用 CPU 逐像素画轮廓。
        // 宿主未实现（默认 trait 返回 false）时只记录一次 GAP，不做任何 CPU 兜底。
        let sil_enabled = std::env::var("BECF_EDITOR_SILHOUETTE")
            .map(|v| v != "0")
            .unwrap_or(true);
        if sil_enabled {
            let drew = game.editor_draw_selection_silhouette(id, vp, cam);
            if !drew {
                static SIL_GAP_WARNED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !SIL_GAP_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!(
                        "[editor-gizmo] GAP: 宿主未实现模型剪影 GPU 回调 \
                         （Game::editor_draw_selection_silhouette 默认 false；调用点 editor.rs draw_gizmo_overlay）。"
                    );
                }
            }
        }

        let Ok(geom) =
            Self::gizmo_geometry_build(model, id, cam, vp, self.coord_mode, self.pivot_mode)
        else {
            return;
        };
        let mode = self.gizmo_mode().unwrap_or(GizmoMode::Translate);
        // Unity 参考色（任务指定 hex）：+X #e05a4e / +Y #6bbf4a / +Z #4a86e0。
        let axes = [
            (GizmoAxis::X, geom.axis_x, [224, 90, 78]),
            (GizmoAxis::Y, geom.axis_y, [107, 191, 74]),
            (GizmoAxis::Z, geom.axis_z, [74, 134, 224]),
        ];
        // hover 亮黄（拖拽中不重复判定）；拖拽轴变白。
        let hover_axis = if self.gizmo_drag.is_none() {
            gizmo_hit_test(
                &geom,
                [ui.input.mouse.x, ui.input.mouse.y],
                mode,
            )
        } else {
            None
        };
        for (axis, end, color) in axes {
            let active = self
                .gizmo_drag
                .as_ref()
                .is_some_and(|d| d.axis == axis && d.mode == mode);
            let hovered = hover_axis == Some(axis);
            let c = if active {
                Color::rgb(255, 255, 255)
            } else if hovered {
                Color::rgb(255, 236, 120)
            } else {
                Color::rgb(color[0], color[1], color[2])
            };
            if mode == GizmoMode::Rotate {
                // 旋转模式：以原点为圆心、轴端点屏幕距离为半径画圆环（±5px 命中带的可视化）。
                let radius =
                    ((end[0] - geom.origin[0]).powi(2) + (end[1] - geom.origin[1]).powi(2)).sqrt();
                ui.fb.circle_outline(
                    Vec2::new(geom.origin[0], geom.origin[1]),
                    radius,
                    1.5,
                    c,
                );
            } else if mode == GizmoMode::Translate {
                // 平移：杆 + 锥头箭头（锥头填充走 UI 批处理，非 CPU 逐像素）。
                let shape = arrow_shape(geom.origin, end);
                ui.fb.line(
                    Vec2::new(geom.origin[0], geom.origin[1]),
                    Vec2::new(shape.shaft_end[0], shape.shaft_end[1]),
                    c,
                );
                ui.fill_tri(
                    [
                        Vec2::new(shape.base_a[0], shape.base_a[1]),
                        Vec2::new(shape.base_b[0], shape.base_b[1]),
                        Vec2::new(shape.tip[0], shape.tip[1]),
                    ],
                    c,
                );
                // 锥头描边，保证小尺寸下边缘清晰。
                ui.fb.line(
                    Vec2::new(shape.base_a[0], shape.base_a[1]),
                    Vec2::new(shape.tip[0], shape.tip[1]),
                    c,
                );
                ui.fb.line(
                    Vec2::new(shape.base_b[0], shape.base_b[1]),
                    Vec2::new(shape.tip[0], shape.tip[1]),
                    c,
                );
                ui.fb.line(
                    Vec2::new(shape.base_a[0], shape.base_a[1]),
                    Vec2::new(shape.base_b[0], shape.base_b[1]),
                    c,
                );
            } else {
                // 缩放：轴线段 + 端点 8px 方块（半边长 4px）。
                ui.fb.line(
                    Vec2::new(geom.origin[0], geom.origin[1]),
                    Vec2::new(end[0], end[1]),
                    c,
                );
                let s = if active { 5.0 } else { 4.0 };
                ui.fb.rect(Rect::new(end[0] - s, end[1] - s, s * 2.0, s * 2.0), c);
            }
        }

        // 中心平面手柄：平移/缩放都有，旋转没有。半边长 center_size（建议 7px）。
        if mode != GizmoMode::Rotate {
            let cs = geom.center_size;
            let o = Vec2::new(geom.origin[0], geom.origin[1]);
            let center_active = self
                .gizmo_drag
                .as_ref()
                .is_some_and(|d| d.axis == GizmoAxis::Center);
            let cc = if center_active {
                Color::rgb(255, 255, 255)
            } else {
                Color::rgb(225, 225, 225)
            };
            ui.fb.rect_a(
                Rect::new(o.x - cs, o.y - cs, cs * 2.0, cs * 2.0),
                cc,
                45,
            );
            let (x0, y0, x1, y1) = (o.x - cs, o.y - cs, o.x + cs, o.y + cs);
            ui.fb.line(Vec2::new(x0, y0), Vec2::new(x1, y0), cc);
            ui.fb.line(Vec2::new(x1, y0), Vec2::new(x1, y1), cc);
            ui.fb.line(Vec2::new(x1, y1), Vec2::new(x0, y1), cc);
            ui.fb.line(Vec2::new(x0, y1), Vec2::new(x0, y0), cc);
        }

        // 选中实体的屏幕包围盒（按 yaw 旋转的 OBB 八角投影）。
        // 默认隐藏：OBB 不是模型真实轮廓（模型剪影走 GPU 回调，见函数开头）。
        // 仅在 BECF_EDITOR_OBB=1 时绘制，保留取证能力。
        if std::env::var_os("BECF_EDITOR_OBB").is_some() {
        let Some(e) = model.world.get(id) else {
            return;
        };
        let eye = [cam.eye.x, cam.eye.y, cam.eye.z];
        let target = [cam.target.x, cam.target.y, cam.target.z];
        let up = [cam.up.x, cam.up.y, cam.up.z];
        let vp4 = [vp.x, vp.y, vp.w, vp.h];
        let c = e.transform.yaw.cos();
        let s = e.transform.yaw.sin();
        let hx = e.size[0] * 0.5;
        let hy = e.size[1] * 0.5;
        let hz = e.size[2] * 0.5;
        let mut corners = Vec::new();
        for ix in [-1.0f32, 1.0] {
            for iy in [-1.0f32, 1.0] {
                for iz in [-1.0f32, 1.0] {
                    let lx = ix * hx;
                    let ly = iy * hy;
                    let lz = iz * hz;
                    let p = [
                        e.transform.pos[0] + c * lx + s * lz,
                        e.transform.pos[1] + ly,
                        e.transform.pos[2] - s * lx + c * lz,
                    ];
                    if let Some(q) = gizmo_project_point(eye, target, up, cam.fov_y, vp4, p) {
                        corners.push(q);
                    }
                }
            }
        }
        if corners.len() == 8 {
            // 立方体 12 条边：索引按 ix/iy/iz 顺序生成。
            let edges = [
                (0, 1), (0, 2), (0, 4), (1, 3), (1, 5), (2, 3), (2, 6), (3, 7),
                (4, 5), (4, 6), (5, 7), (6, 7),
            ];
            for (a, b) in edges {
                ui.fb.line(
                    Vec2::new(corners[a][0], corners[a][1]),
                    Vec2::new(corners[b][0], corners[b][1]),
                    Color::rgb(255, 214, 92),
                );
            }
        }
        } // BECF_EDITOR_OBB
    }

    /// 写 B21 验收状态 JSON：帧号、实体数、选中 transform、场景路径与 gizmo 屏幕坐标。
    fn write_evidence_state(&mut self, l: &Layout) {
        let vp = l.center;
        let Some(path) = self.evidence_path.clone() else {
            return;
        };
        self.frame_count = self.frame_count.wrapping_add(1);
        if std::env::var_os("BECF_GIZMO_DIAG").is_some()
            && self.last_evidence_selection != self.entity_selection
        {
            eprintln!(
                "[gizmo-diag] frame={} selection {:?} -> {:?}",
                self.frame_count, self.last_evidence_selection, self.entity_selection
            );
            self.last_evidence_selection = self.entity_selection;
        }
        let model = self.entity_model.as_ref();
        let (entity_count, scene_path, selected_json, entities_json) = match model {
            Some(m) => {
                let count = m.world.entities.iter().filter(|e| e.active).count();
                let scene = m
                    .scene_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                let selected = self
                    .entity_selection
                    .and_then(|id| m.world.get(id))
                    .map(|e| {
                        let physics = e
                            .physics
                            .as_ref()
                            .map(|p| {
                                format!(
                                    r#"{{"mass":{:.4},"gravity":{:.4},"friction":{:.4},"restitution":{:.4},"is_static":{}}}"#,
                                    p.mass, p.gravity, p.friction, p.restitution, p.is_static
                                )
                            })
                            .unwrap_or_else(|| "null".to_string());
                        let velocity = self
                            .physics_velocities
                            .get(&e.id)
                            .copied()
                            .unwrap_or([0.0, 0.0, 0.0]);
                        format!(
                            r#"{{"id":{},"scene_id":"{}","name":"{}","kind":"{}","visible":{},"locked":{},"transform":{{"pos":[{:.6},{:.6},{:.6}],"yaw":{:.6},"scale":[{:.6},{:.6},{:.6}]}},"physics":{},"velocity":[{:.6},{:.6},{:.6}]}}"#,
                            e.id.0,
                            json_escape(&e.scene_id),
                            json_escape(&e.name),
                            e.kind.as_str(),
                            e.visible,
                            e.locked,
                            e.transform.pos[0],
                            e.transform.pos[1],
                            e.transform.pos[2],
                            e.transform.yaw,
                            e.transform.scale[0],
                            e.transform.scale[1],
                            e.transform.scale[2],
                            physics,
                            velocity[0],
                            velocity[1],
                            velocity[2],
                        )
                    })
                    .unwrap_or_else(|| "null".to_string());
                let mut list = String::from("[");
                let ev_cam = self.editor_cam.descriptor();
                for (i, e) in m.world.entities.iter().enumerate() {
                    if i > 0 {
                        list.push(',');
                    }
                    let tags = object_type_tags(e);
                    // 证据补 bbox：世界 AABB（与聚焦同口径：模型顶点 AABB → 尺寸 → 原点）
                    // + 该 AABB 在本帧视口里的屏幕矩形，便于验收“聚焦前后对象屏幕 bbox”。
                    let bbox = self
                        .focus_bounds(e.id)
                        .map(|(mn, mx)| {
                            let screen = project_aabb_screen(vp, ev_cam, mn, mx)
                                .map(|r| {
                                    format!(
                                        r#"[{:.1},{:.1},{:.1},{:.1}]"#,
                                        r.x, r.y, r.w, r.h
                                    )
                                })
                                .unwrap_or_else(|| "null".to_string());
                            format!(
                                r#","bbox":{{"min":[{:.4},{:.4},{:.4}],"max":[{:.4},{:.4},{:.4}],"screen":{}}}"#,
                                mn[0], mn[1], mn[2], mx[0], mx[1], mx[2], screen
                            )
                        })
                        .unwrap_or_default();
                    list.push_str(&format!(
                        r#"{{"id":{},"scene_id":"{}","name":"{}","kind":"{}","tags":{:?},"visible":{},"active":{},"pos":[{:.3},{:.3},{:.3}],"yaw":{:.6},"scale":[{:.3},{:.3},{:.3}]{}}}"#,
                        e.id.0,
                        json_escape(&e.scene_id),
                        json_escape(&e.name),
                        e.kind.as_str(),
                        tags,
                        e.visible,
                        e.active,
                        e.transform.pos[0],
                        e.transform.pos[1],
                        e.transform.pos[2],
                        e.transform.yaw,
                        e.transform.scale[0],
                        e.transform.scale[1],
                        e.transform.scale[2],
                        bbox
                    ));
                }
                list.push(']');
                (count, scene, selected, list)
            }
            None => (0, String::new(), "null".to_string(), "[]".to_string()),
        };
        let (gizmo, gizmo_reason) = self.gizmo_evidence(vp);
        let gizmo_json = gizmo
            .map(|g| {
                format!(
                    r#"{{"origin":[{:.2},{:.2}],"x":[{:.2},{:.2}],"y":[{:.2},{:.2}],"z":[{:.2},{:.2}]}}"#,
                    g.origin[0], g.origin[1], g.axis_x[0], g.axis_x[1], g.axis_y[0],
                    g.axis_y[1], g.axis_z[0], g.axis_z[1]
                )
            })
            .unwrap_or_else(|| "null".to_string());
        // 渲染门控/裁剪/越界证据：与 draw_overlay 顶部真实判定保持一致。
        // world_overlay_on = Scene 标签且无浮层遮挡；实体 gizmo 还要求非 Play
        // （draw_gizmo_overlay 在 playing 时直接 return）。
        let gate_playing = self.is_playing();
        let gate_scene = self.scene_view_active();
        let gate_game = self.is_game_tab();
        let gate_blocked = self.viewport_overlay_blocked();
        let gate_world_on = gate_scene && !gate_blocked;
        let gate_gizmo_drawn = !gate_playing && gate_world_on;
        let (gx_end, gy_end, x_beyond_right, y_beyond_bottom) = match &gizmo {
            Some(g) => (
                Some(g.axis_x[0]),
                Some(g.axis_y[1]),
                g.axis_x[0] > l.right.x,
                g.axis_y[1] > l.bottom.y,
            ),
            None => (None, None, false, false),
        };
        let gx_end_json = gx_end
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "null".to_string());
        let gy_end_json = gy_end
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "null".to_string());
        let camera_json = match &self.last_camera {
            Some(c) => format!(
                r#"{{"eye":[{:.3},{:.3},{:.3}],"target":[{:.3},{:.3},{:.3}],"fov_y":{:.4}}}"#,
                c.eye.x, c.eye.y, c.eye.z, c.target.x, c.target.y, c.target.z, c.fov_y
            ),
            None => "null".to_string(),
        };
        let editor_pose_json = self.editor_cam.pose().to_json();
        let viewport_camera = if self.mode.is_playing() {
            "game"
        } else {
            "editor"
        };
        let hierarchy_json = match &self.last_hierarchy {
            Some(h) => {
                let mut rows = String::from("[");
                for (i, r) in h.rows.iter().enumerate() {
                    if i > 0 {
                        rows.push(',');
                    }
                    rows.push_str(&format!(
                        r#"{{"id":{},"name":"{}","x":{:.2},"y":{:.2},"w":{:.2},"h":{:.2},"selected":{}}}"#,
                        r.entity.0,
                        json_escape(&r.name),
                        r.row.x,
                        r.row.y,
                        r.row.w,
                        r.row.h,
                        r.selected
                    ));
                }
                rows.push(']');
                rows
            }
            None => "[]".to_string(),
        };
        let add_button_json = self
            .last_add_component_button
            .map(|r| {
                format!(
                    r#"{{"x":{:.2},"y":{:.2},"w":{:.2},"h":{:.2}}}"#,
                    r.x, r.y, r.w, r.h
                )
            })
            .unwrap_or_else(|| "null".to_string());
        let add_menu_json = match &self.entity_add_menu {
            Some(m) if m.open => {
                let mut items = String::from("[");
                for (i, item) in m.items.iter().enumerate() {
                    if i > 0 {
                        items.push(',');
                    }
                    items.push_str(&format!(
                        r#"{{"kind":"{}","label":"{}","x":{:.2},"y":{:.2},"w":{:.2},"h":{:.2},"enabled":{}}}"#,
                        item.kind.as_str(),
                        json_escape(&item.label),
                        item.rect.x,
                        item.rect.y,
                        item.rect.w,
                        item.rect.h,
                        item.enabled
                    ));
                }
                items.push(']');
                items
            }
            _ => "[]".to_string(),
        };
        // Project 面板可见文件行（拖放/双击自动化坐标 + 审计）。
        let project_rows_json = {
            let mut s = String::from("[");
            for (i, (rel, r)) in self.project_row_rects.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                s.push_str(&format!(
                    r#"{{"rel":"{}","x":{:.2},"y":{:.2},"w":{:.2},"h":{:.2}}}"#,
                    json_escape(rel),
                    r.x,
                    r.y,
                    r.w,
                    r.h
                ));
            }
            s.push(']');
            s
        };
        let mesh_browse_json = match self.mesh_browse_rect {
            Some((e, r)) => format!(
                r#"{{"entity":{},"x":{:.2},"y":{:.2},"w":{:.2},"h":{:.2}}}"#,
                e.0, r.x, r.y, r.w, r.h
            ),
            None => "null".to_string(),
        };
        let mesh_picker_json = match &self.mesh_picker {
            Some(st) => {
                let mut rows = String::from("[");
                for (i, (rel, r)) in st.rows.iter().enumerate() {
                    if i > 0 {
                        rows.push(',');
                    }
                    rows.push_str(&format!(
                        r#"{{"rel":"{}","x":{:.2},"y":{:.2},"w":{:.2},"h":{:.2}}}"#,
                        json_escape(rel),
                        r.x,
                        r.y,
                        r.w,
                        r.h
                    ));
                }
                rows.push(']');
                format!(
                    r#"{{"entity":{},"panel":{{"x":{:.2},"y":{:.2},"w":{:.2},"h":{:.2}}},"rows":{}}}"#,
                    st.entity.0, st.panel.x, st.panel.y, st.panel.w, st.panel.h, rows
                )
            }
            None => "null".to_string(),
        };
        // 教程面板证据（2026-12-14）：是否打开 / 当前条目 / 正文滚动 / 搜索词。
        // 用于自动验收断言"切了 3 个条目""滚动了""Esc 关掉了"。
        let guide_json = match &self.guide_panel {
            Some(p) => {
                let gid = crate::guides::GUIDES.get(p.sel).map(|g| g.id).unwrap_or("");
                let filtered = Self::guide_filtered(&p.query);
                format!(
                    r#"{{"open":true,"sel":{},"id":"{}","scroll":{:.2},"query":"{}","lines":{},"filtered":{}}}"#,
                    p.sel,
                    gid,
                    p.scroll,
                    json_escape(&p.query),
                    p.lines.len(),
                    filtered.len()
                )
            }
            None => r#"{"open":false}"#.to_string(),
        };
        let panels_json = format!(
            r#"{{"top":[{:.1},{:.1},{:.1},{:.1}],"left":[{:.1},{:.1},{:.1},{:.1}],"right":[{:.1},{:.1},{:.1},{:.1}],"bottom":[{:.1},{:.1},{:.1},{:.1}],"center":[{:.1},{:.1},{:.1},{:.1}]}}"#,
            l.top.x, l.top.y, l.top.w, l.top.h,
            l.left.x, l.left.y, l.left.w, l.left.h,
            l.right.x, l.right.y, l.right.w, l.right.h,
            l.bottom.x, l.bottom.y, l.bottom.w, l.bottom.h,
            l.center.x, l.center.y, l.center.w, l.center.h,
        );
        let camera_icon_visible = self.icon_visible
            && self
                .entity_model
                .as_ref()
                .and_then(|m| self.entity_selection.and_then(|id| m.world.get(id)))
                .map(|e| !e.cameras.is_empty() && e.visible && e.active)
                .unwrap_or(false);
        // I（3D 收口）：Play 机位证据 —— 本帧真实用于出图的相机来源与位姿，
        // 与编辑器自由相机（`editor_eye`）并列输出，便于断言"用的是游戏相机"。
        let (pc_src, pc_eye, pc_tgt, pc_fov) = match self.last_play_render_cam {
            Some((src, c)) => (src, c.eye, c.target, c.fov_y),
            None => ("none", Vec3::ZERO, Vec3::ZERO, 0.0),
        };
        let json = format!(
            r#"{{"schema":"becf-b21-editor-state/1","frame":{},"mode":"{}","play_elapsed":{:.4},"entity_count":{},"scene_path":"{}","viewport":{{"x":{:.2},"y":{:.2},"w":{:.2},"h":{:.2}}},"panels":{},"selected":{},"gizmo":{},"gizmo_reason":"{}","tool":{},"viewport_camera":"{}","editor_pose":{},"editor_dist":{:.4},"dirty":{},"camera":{},"hierarchy":{},"add_component_button":{},"add_menu":{},"project_rows":{},"mesh_browse":{},"mesh_picker":{},"entities":{},"camera_icon_visible":{},"camera_frustum_drawn":{},"camera_frustum_reason":"{}","play":{{"paused":{},"runtime":{},"step_count":{},"script_errors":{},"log_len":{},"input_src":"{}","cam_src":"{}","cam_eye":[{:.3},{:.3},{:.3}],"cam_target":[{:.3},{:.3},{:.3}],"cam_fov":{:.4},"editor_eye":[{:.3},{:.3},{:.3}]}},"render_gate":{{"tab":"{}","playing":{},"scene_view_active":{},"game_view_active":{},"viewport_overlay_blocked":{},"world_overlay_on":{},"gizmo_drawn":{},"world_clip":[{:.1},{:.1},{:.1},{:.1}],"gizmo_x_end":{},"gizmo_y_end":{},"x_end_beyond_right_panel":{},"y_end_beyond_bottom_panel":{},"world_source":"{}","world_ui_visible":{},"no_camera":{},"cursor_released":{}}},"guide":{}}}"#,
            self.frame_count,
            self.mode_label(),
            self.play_elapsed,
            entity_count,
            json_escape(&scene_path),
            vp.x,
            vp.y,
            vp.w,
            vp.h,
            panels_json,
            selected_json,
            gizmo_json,
            gizmo_reason,
            self.tool,
            viewport_camera,
            editor_pose_json,
            (self.editor_cam.pos - self.editor_cam.pivot).len(),
            self.scene_dirty,
            camera_json,
            hierarchy_json,
            add_button_json,
            add_menu_json,
            project_rows_json,
            mesh_browse_json,
            mesh_picker_json,
            entities_json,
            camera_icon_visible,
            self.camera_frustum_drawn,
            json_escape(&self.camera_frustum_reason),
            self.play_paused,
            self.play_rt.is_some(),
            self.play_step_count,
            self.script_error_count,
            self.play_log_len(),
            self.play_input_src,
            pc_src,
            pc_eye.x,
            pc_eye.y,
            pc_eye.z,
            pc_tgt.x,
            pc_tgt.y,
            pc_tgt.z,
            pc_fov,
            self.editor_cam.pos.x,
            self.editor_cam.pos.y,
            self.editor_cam.pos.z,
            if gate_game { "game" } else { "scene" },
            gate_playing,
            gate_scene,
            gate_game,
            gate_blocked,
            gate_world_on,
            gate_gizmo_drawn,
            vp.x,
            vp.y,
            vp.w,
            vp.h,
            gx_end_json,
            gy_end_json,
            x_beyond_right,
            y_beyond_bottom,
            self.last_world_source,
            !gate_scene,
            self.game_view_no_camera,
            self.play_cursor_released,
            guide_json,
        );
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, json);
    }

    /// 证据 JSON 用：返回几何与失败原因（`ok` 表示成功）。
    fn gizmo_evidence(&self, vp: Rect) -> (Option<GizmoGeometry>, &'static str) {
        let Some(model) = self.entity_model.as_ref() else {
            return (None, "no_model");
        };
        let Some(id) = self.entity_selection else {
            return (None, "no_selection");
        };
        let Some(cam) = self.last_camera.as_ref() else {
            return (None, "no_camera");
        };
        match Self::gizmo_geometry_build(
            model,
            id,
            cam,
            vp,
            self.coord_mode,
            self.pivot_mode,
        ) {
            Ok(g) => (Some(g), "ok"),
            Err(reason) => (None, reason),
        }
    }
}

/// Inspector 数值步进：按 schema 步长调整并钳制到字段范围；非数值字段返回 None。
fn step_number(
    v: &FieldValue,
    dir: StepperDir,
    step: f32,
    min: f32,
    max: f32,
) -> Option<FieldValue> {
    let d = match dir {
        StepperDir::Plus => step,
        StepperDir::Minus => -step,
    };
    Some(match v {
        FieldValue::F32(x) => FieldValue::F32((*x + d).clamp(min, max)),
        FieldValue::I32(x) => {
            FieldValue::I32(((*x as f32 + d).round().clamp(min, max)) as i32)
        }
        FieldValue::U32(x) => FieldValue::U32(
            ((*x as f32 + d).round().clamp(min, max).max(0.0)) as u32,
        ),
        _ => return None,
    })
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// `render.stats_overlay` 覆盖层开关的纯判定（便于单测，避免进程级 env 竞争）。
///
/// - `BECF_RENDER_STATS=1` 强制开启（与 `app.rs:946` 的 `RenderRuntimeStatus.stats_overlay`
///   口径一致：该 env 原本只驱动 `App::report_render_stats` 的 eprintln 日志）；
/// - 否则读能力面板写入的 `render.stats_overlay.enabled`。
fn stats_overlay_enabled_for(env_on: bool, config_on: Option<bool>) -> bool {
    env_on || config_on == Some(true)
}

/// 统计覆盖层的数据源选择（纯函数，便于单测）。
///
/// - `scene` = 宿主注入的 GPU 场景通道本帧统计 `(draw_calls, tris, gpu_us)`；
///   Scene 视图走 `GpuSceneRenderer`（SceneGl/Ocean）时整帧由它自己的 GL 上下文提交，
///   `fb`（gl_fixed 批次）只有叠加层，`fb.gpu_draw_calls()` 恒为 0 → 必须优先读 `scene`。
/// - `scene=None`（CPU / 旧通道 / Game 视图宿主自绘）时回退到 fb 计数与 `RfStats`。
fn stats_overlay_pick(
    scene: Option<(u64, u64, u64)>,
    fb_draws: u64,
    fb_stats: Option<(u64, u64)>,
) -> (u64, Option<u64>, Option<u64>) {
    match scene {
        Some((dc, t, us)) => (dc, Some(t), if us > 0 { Some(us) } else { None }),
        None => (fb_draws, fb_stats.map(|s| s.0), fb_stats.map(|s| s.1)),
    }
}

/// 编辑器视口左上角统计覆盖层的文本行（纯函数，便于单测）。
/// `tris/gpu_us` 为 None 时（CPU 后端或本帧无 GPU 统计）省略对应行。
fn stats_overlay_lines(
    fps: f32,
    backend: &str,
    draw_calls: u64,
    tris: Option<u64>,
    gpu_us: Option<u64>,
) -> Vec<String> {
    let mut lines = vec![format!("{fps:.0} fps · {backend}")];
    lines.push(format!("draw calls {draw_calls}"));
    if let Some(t) = tris {
        lines.push(format!("triangles {t}"));
    }
    if let Some(us) = gpu_us {
        lines.push(format!("gpu {:.2} ms", us as f32 / 1000.0));
    }
    lines
}

/// 2D 收口（2026-12-14；2026-12-16 扩格式）：这个资产能不能直接做 Sprite 贴图。
///
/// 白名单：png/jpg/jpeg/bmp/tga（小写比较，扩展名大小写不敏感）。
/// 解码失败不在此静默吞掉：`sprite2d` 解码侧照旧计入 `[sprite] missing=` 计数。
fn sprite_texture_ok(rel: &str) -> bool {
    std::path::Path::new(&rel.replace('\\', "/"))
        .extension()
        .map(|e| {
            matches!(
                e.to_string_lossy().to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "bmp" | "tga"
            )
        })
        .unwrap_or(false)
}

/// 2D 收口（2026-12-14）：把新建场景写进 `project.json` 的 `scenes` 列表。
///
/// **只 append `scenes` 数组**（去重、保持既有顺序），不动 `main_scene` 与其它键 ——
/// `main_scene` 是打包/启动入口，新建一个空场景不该悄悄改掉出包口径。
/// 手写文本级插入而不是全量反序列化：项目清单可能被用户手改过（含未知键），
/// 反序列化再序列化会把未知字段丢掉。
fn register_scene_in_manifest(root: &std::path::Path, rel: &str) -> std::io::Result<()> {
    let path = root.join("project.json");
    let text = std::fs::read_to_string(&path)?;
    let rel_norm = rel.replace('\\', "/");
    let quoted = format!("\"{}\"", json_escape(&rel_norm));
    if let Some(start) = text.find("\"scenes\"") {
        let after = &text[start..];
        let Some(open) = after.find('[') else {
            return Ok(());
        };
        let Some(close_rel) = after[open..].find(']') else {
            return Ok(());
        };
        let arr = &after[open..open + close_rel];
        if arr.contains(&quoted) {
            return Ok(());
        }
        let insert_at = if arr.trim() == "[" {
            format!("{}\n    {quoted}", &arr[..1])
        } else {
            format!("{},{quoted}", arr.trim_end())
        };
        let mut out = String::with_capacity(text.len() + 32);
        out.push_str(&text[..start + open]);
        out.push_str(&insert_at);
        out.push_str(&after[open + close_rel..]);
        std::fs::write(&path, out)?;
        return Ok(());
    }
    let Some(close) = text.rfind('}') else {
        return Ok(());
    };
    let mut head = text[..close].trim_end().to_string();
    if !head.ends_with('{') && !head.ends_with(',') {
        head.push(',');
    }
    let out = format!("{head}\n  \"scenes\": [{quoted}]\n}}\n");
    std::fs::write(&path, out)?;
    Ok(())
}

/// 实体实际拥有的组件名（与 `editor_assets::BADGE_ORDER` 同名），供 Outliner 徽标使用。
///
/// 返回值仍是组件名字符串（`Mesh`/`Camera`/`Light`/`Ui`/`Collider`/`Rigidbody`/
/// `Script`/`Audio`/`Terrain`/`Particle`/`Sprite`/`VolumeCloud`/`Animator`/
/// `AudioListener`/`Dialogue`/`Trigger`），供 `editor_assets::badges` 排定顺序。
fn entity_component_badges(e: &crate::entity::Entity) -> Vec<String> {
    crate::icon_registry::component_icons(e)
        .into_iter()
        .map(|k| k.as_str().to_string())
        .collect()
}

/// 组件徽标的紧凑字面（`Mesh→M`、`Collider→Col`、`Rigidbody→Rb`…），9px 下最多放 3 个。
fn badge_letter(name: &str) -> &'static str {
    for k in crate::icon_registry::IconKind::ALL {
        if k.as_str() == name {
            return k.badge();
        }
    }
    "?"
}

fn badge_color(name: &str) -> u32 {
    for k in crate::icon_registry::IconKind::ALL {
        if k.as_str() == name {
            return k.color();
        }
    }
    TEXT_FAINT
}

/// D22：Edit 态的 `Rigidbody` collider 线框 + 质量读数。
///
/// 只对 `rigidbodies` 非空的实体画：世界 AABB 八角投影成 12 条边（青蓝），
/// 左上角标 `质量 xx kg` 与关键开关（运动学/冻结旋转/无重力）。
/// **只读**，不改任何状态；Play 态的积分由主线物理负责。
fn draw_rigidbody_overlay(ui: &mut Ui, model: &EditorModel, cam: &EditorCamera, vp: Rect) {
    let eye = [cam.eye.x, cam.eye.y, cam.eye.z];
    let target = [cam.target.x, cam.target.y, cam.target.z];
    let up = [cam.up.x, cam.up.y, cam.up.z];
    let vp4 = [vp.x, vp.y, vp.w, vp.h];
    let wire = Color::rgb(120, 205, 255);
    for e in &model.world.entities {
        if !e.active || !e.visible {
            continue;
        }
        let Some(body) = e.rigidbodies.first() else {
            continue;
        };
        let Some((mn, mx)) = model.world.entity_world_aabb(e.id) else {
            continue;
        };
        let Some(pts) = project_box_wire(eye, target, up, cam.fov_y, vp4, mn, mx) else {
            continue;
        };
        // 角点下标按 bit0=x / bit1=y / bit2=z：0,1,3,2 才是底面周长顺序，
        // 直接按 0,1,2,3 连会把两个对角连成"X"，看起来像线框穿模。
        const EDGES: [(usize, usize); 12] = [
            (0, 1),
            (1, 3),
            (3, 2),
            (2, 0),
            (4, 5),
            (5, 7),
            (7, 6),
            (6, 4),
            (0, 4),
            (1, 5),
            (2, 6),
            (3, 7),
        ];
        for (a, b) in EDGES {
            ui.fb.line(
                Vec2::new(pts[a][0], pts[a][1]),
                Vec2::new(pts[b][0], pts[b][1]),
                wire,
            );
        }
        let (mut lx, mut ty) = (f32::MAX, f32::MAX);
        for p in &pts {
            lx = lx.min(p[0]);
            ty = ty.min(p[1]);
        }
        let mut flags = String::new();
        if body.kinematic {
            flags.push_str(" ·运动学");
        }
        if body.freeze_rotation {
            flags.push_str(" ·冻结旋转");
        }
        if !body.gravity {
            flags.push_str(" ·无重力");
        }
        if !body.enabled {
            flags.push_str(" ·禁用");
        }
        let label = format!("Rigidbody  m = {:.2} kg{}", body.mass, flags);
        let tw = ui.text_w(&label, 10.0).min(vp.w - 16.0);
        let bx = lx.max(vp.x + 4.0).min(vp.right() - tw - 10.0);
        let by = (ty - 16.0).max(vp.y + 4.0);
        ui.fb.rounded_rect(Rect::new(bx - 4.0, by - 2.0, tw + 8.0, 15.0), 3.0, 0x0C1220);
        ui.text_ellipsis(bx, by, tw, &label, 10.0, wire);
    }
}

/// 世界 AABB 八角投影；任一角在相机后方就返回 `None`（不画半截线框）。
fn project_box_wire(
    eye: [f32; 3],
    target: [f32; 3],
    up: [f32; 3],
    fov_y: f32,
    vp4: [f32; 4],
    mn: [f32; 3],
    mx: [f32; 3],
) -> Option<Vec<[f32; 2]>> {
    let pick = |i: usize, axis: usize| if i & (1 << axis) != 0 { mx[axis] } else { mn[axis] };
    let mut out = Vec::with_capacity(8);
    for i in 0..8 {
        let p = [pick(i, 0), pick(i, 1), pick(i, 2)];
        out.push(gizmo_project_point(eye, target, up, fov_y, vp4, p)?);
    }
    Some(out)
}

fn object_type_tags(e: &crate::entity::Entity) -> Vec<&'static str> {
    let mut tags = Vec::new();
    if e.mesh.is_some() {
        tags.push("模型");
    }
    if !e.cameras.is_empty() {
        tags.push("相机");
    }
    if !e.lights.is_empty() {
        tags.push("灯光");
    }
    if !e.scripts.is_empty() {
        tags.push("脚本");
    }
    if e.physics.is_some() {
        tags.push("物理");
    }
    if !e.colliders.is_empty() {
        tags.push("碰撞");
    }
    if tags.is_empty() {
        tags.push("对象");
    }
    tags
}

pub struct Actions {
    pub toggle_play: bool,
    /// 请求离开播放态（Unity 语义的 Stop；App 侧收到后回到编辑器模式，
    /// 编辑器在下一帧按 `playing=false` 自动 `stop_play()` 还原快照）。
    pub stop_play: bool,
    pub step: bool,
    pub reset: bool,
    pub changed_3d: Option<bool>,
}

impl Default for Actions {
    fn default() -> Self {
        Actions {
            toggle_play: false,
            stop_play: false,
            step: false,
            reset: false,
            changed_3d: None,
        }
    }
}

/// 编辑器运行态：Unity 语义的 Edit / Play 两态。
///
/// - `Edit`：场景**死的**——不推进游戏 tick、不跑脚本、物理不积分、动画冻结在
///   bind pose（t=0）。宿主在 `Edit` 态必须以 `ctx.playing=false` 调 `Game::update`，
///   并以「冻结时间」绘制动画（见 `docs/entity/运行态-给主线.md`）。
/// - `Play`：进入运行，宿主按 `playing=true` tick；进 Play 前的整个场景已快照，
///   Stop 时逐字段还原（Unity 默认丢弃播放期改动）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EditorMode {
    #[default]
    Edit,
    Play,
}

impl EditorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            EditorMode::Edit => "Edit",
            EditorMode::Play => "Play",
        }
    }

    pub fn is_playing(self) -> bool {
        matches!(self, EditorMode::Play)
    }
}

/// 禁用/未接线控件的悬停说明（G-UI：不画“点了没反应”的死按钮）。
/// 仅当鼠标悬停在锚点上时绘制；调用方应在所有面板/下拉之后调用，保证提示在最上层。
fn draw_hover_tip(ui: &mut Ui, anchor: Rect, text: &str) {
    if !anchor.contains(ui.input.mouse) {
        return;
    }
    let tw = ui.text_w(text, FS_SM) + 16.0;
    let th = 22.0;
    let mut x = anchor.x;
    let y = anchor.bottom() + 4.0;
    let max_x = ui.fb.width as f32 - tw - 8.0;
    if x > max_x {
        x = max_x;
    }
    let r = Rect::new(x, y, tw, th);
    ui.fb.rounded_rect(r, RADIUS_SM, BG_DEEP);
    ui.fb.round_outline(r, RADIUS_SM, 1.0, BORDER_STRONG);
    ui.text(x + 8.0, y + (th - FS_SM) * 0.5 - 1.0, text, FS_SM, TEXT_DIM);
}

/// P0-3：编辑器 chrome 是否进入 GPU HUD 层。
///
/// 环境变量与默认值只由 app.rs 决策；编辑器层只确认当前帧确实处于直显且
/// HUD overlay 已激活，避免在旧帧序或非 overlay 路径中跳过主帧清屏。
fn editor_gpu_chrome_enabled(ui: &Ui) -> bool {
    ui.fb.direct_present() && ui.fb.hud_overlay_active()
}

/// GPU chrome 模式下只画中心视口之外的不透明底色，中心保留 alpha=0，
/// 让 3D resolve 结果从 HUD 层下方透出。几何完全来自现有 [`Layout`]。
fn draw_chrome_background(ui: &mut Ui, l: &Layout, w: f32, h: f32) {
    let c = l.center;
    // Framebuffer 裁剪按整数像素 x/y 与半开区间 [x,right) 判定。这里先把
    // center 转成实际拥有的像素盒 [ceil(x), ceil(right))，四块底色只画盒外，
    // 避免小数布局时右侧/底部 ceil 出 1px 重叠。
    let cx0 = c.x.ceil().max(0.0) as i32;
    let cy0 = c.y.ceil().max(0.0) as i32;
    let cx1 = c.right().ceil().max(0.0) as i32;
    let cy1 = c.bottom().ceil().max(0.0) as i32;
    let ch = (cy1 - cy0).max(0);
    let w_i = w.ceil().max(0.0) as i32;
    let h_i = h.ceil().max(0.0) as i32;

    ui.fb.rect(Rect::new(0.0, 0.0, w, cy0 as f32), BG_DEEP);
    ui.fb.rect(
        Rect::new(0.0, cy0 as f32, cx0 as f32, ch as f32),
        BG_DEEP,
    );
    ui.fb.rect(
        Rect::new(
            cx1 as f32,
            cy0 as f32,
            (w_i - cx1).max(0) as f32,
            ch as f32,
        ),
        BG_DEEP,
    );
    ui.fb.rect(
        Rect::new(0.0, cy1 as f32, w, (h_i - cy1).max(0) as f32),
        BG_DEEP,
    );
}

/// 顶部菜单中禁用项的悬停原因（与 `draw_menu_dropdown` 的 action 标识对应）。
fn disabled_menu_reason(action: &str) -> Option<&'static str> {
    Some(match action {
        "exit" => "请使用窗口右上角关闭按钮退出，避免误触",
        "undo" => "撤销尚未接入",
        "redo" => "重做尚未接入",
        "new_scene" => "新建场景需要先打开项目（项目中心选「2D 游戏」/「3D 游戏」模板）",
        "save_scene" | "open_scene" => {
            "实体编辑器未启用：启动前设置 BECF_EDITOR_ENTITY_MODEL=1"
        }
        "stop" => "当前不在运行中（F5 进入运行后此项才可用）",
        _ => return None,
    })
}

impl Editor {
    pub fn log(&mut self, stamp: &str, level: LogLevel, text: &str) {
        // 验收取证（2026-12-14）：`BECF_EDITOR_CONSOLE_LOG=<path>` 把控制台每一行
        // 追加落盘。脚本 `log()`（如 BIRD_SCORE）只进内存控制台，没有这条钩子就
        // 只能靠肉眼读像素，无法断言"分数在涨"。
        if let Ok(path) = std::env::var("BECF_EDITOR_CONSOLE_LOG") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                let tag = match level {
                    LogLevel::Debug => "debug",
                    LogLevel::Info => "info",
                    LogLevel::Ok => "ok",
                    LogLevel::Warn => "warn",
                    LogLevel::Error => "error",
                };
                let _ = writeln!(f, "[{stamp}] {tag} {text}");
            }
        }
        self.logs.push(LogLine {
            stamp: stamp.to_string(),
            level,
            text: text.to_string(),
        });
        if self.logs.len() > 400 {
            self.logs.remove(0);
        }
    }

    fn item_color(kind: ItemKind) -> Color {
        match kind {
            ItemKind::Root => TEXT_FAINT,
            ItemKind::Group => TEXT_MUTED,
            ItemKind::Mesh => WARN,
            ItemKind::Sprite => INFO,
            ItemKind::Light => WARN,
            ItemKind::Camera => INFO,
            ItemKind::Trigger => OK,
            ItemKind::Dialogue => ACCENT,
            ItemKind::Interact => OK,
            ItemKind::Sample => OK,
            ItemKind::Wall => TEXT_FAINT,
            ItemKind::Base => ERR,
            ItemKind::Script => ACCENT,
            ItemKind::Other => TEXT_MUTED,
        }
    }

    /// 脚本绑定的唯一来源。当前没有键盘文本输入通道，因此返回确定性示例绑定；
    /// 未来 app 把字符输入接入 `Input.text` 后，只改这里（或由宿主注入草稿）。
    fn entity_script_draft(_entity: EntityId) -> (String, String) {
        ("scripts/home_quest.becf".to_string(), "start".to_string())
    }

    /// 执行一条实体命令；失败时命令层保证世界不变，错误同时进控制台和 pick_hint。
    fn entity_execute(&mut self, stamp: &str, cmd: EntityCommand) {
        let desc = cmd.description();
        // Play 期一律拒绝编辑命令（Unity：Play 中编辑被限制在运行期对象上，
        // 且不写回场景）。这里直接拒绝，避免 Play 里改实体与 Stop 快照还原打架。
        if self.mode.is_playing() {
            let msg = format!("Play 进行中，已忽略编辑操作：{desc}（停止后可编辑）");
            eprintln!("[entity-ui] {msg}");
            self.log(stamp, LogLevel::Info, &msg);
            return;
        }
        let deleted = match &cmd {
            EntityCommand::DeleteEntity { entity } => Some(*entity),
            _ => None,
        };
        let result = self
            .entity_model
            .as_mut()
            .map(|model| self.entity_history.execute(model, cmd));

        match result {
            Some(Ok(())) => {
                let message = format!("[entity-ui] command ok: {desc}");
                eprintln!("{message}");
                self.log(stamp, LogLevel::Ok, &message);
                if let Some(model) = self.entity_model.as_ref() {
                    if !model.last_created_set.is_empty() {
                        // DuplicateEntities：选中全部副本（Unity 复制后选中副本）。
                        self.set_selection(model.last_created_set.clone());
                    } else if let Some(id) = model.last_created {
                        self.set_selection(vec![id]);
                    }
                }
                if deleted.is_some() {
                    // 删除后按世界现状裁剪选择集（被删实体及其子树自动剔除）。
                    self.prune_selection();
                }
            }
            Some(Err(e)) => {
                let message = format!("[entity-ui] command failed: {desc}: {e}");
                eprintln!("{message}");
                self.log(stamp, LogLevel::Error, &message);
                self.pick_hint = Some(e);
            }
            None => {}
        }
    }

    /// 新建立方体：创建实体并补 Mesh 组件，随后选中它。
    fn create_cube(&mut self, stamp: &str) {
        let create = EntityCommand::CreateEntity {
            name: "立方体".to_string(),
            parent: None,
        };
        let create_desc = create.description();
        let first = self
            .entity_model
            .as_mut()
            .map(|model| self.entity_history.execute(model, create));

        let Some(Ok(())) = first else {
            if let Some(Err(e)) = first {
                let message = format!("[entity-ui] command failed: {create_desc}: {e}");
                eprintln!("{message}");
                self.log(stamp, LogLevel::Error, &message);
                self.pick_hint = Some(e);
            }
            return;
        };

        let id = self.entity_model.as_ref().and_then(|m| m.last_created);
        let Some(id) = id else {
            self.log(
                stamp,
                LogLevel::Error,
                "[entity-ui] 创建成功但未回传实体 id",
            );
            return;
        };

        let add_mesh = EntityCommand::AddComponent {
            entity: id,
            kind: ComponentKind::Mesh,
        };
        let mesh_desc = add_mesh.description();
        let second = self
            .entity_model
            .as_mut()
            .map(|model| self.entity_history.execute(model, add_mesh));
        match second {
            Some(Ok(())) => {
                let message =
                    format!("[entity-ui] command ok: {create_desc}; {mesh_desc}");
                eprintln!("{message}");
                self.log(stamp, LogLevel::Ok, &message);
            }
            Some(Err(e)) => {
                let message = format!("[entity-ui] command failed: {mesh_desc}: {e}");
                eprintln!("{message}");
                self.log(stamp, LogLevel::Error, &message);
                self.pick_hint = Some(e);
            }
            None => {}
        }
        self.select_entity_id(id);
    }

    /// 新建空对象（Unity `GameObject > Create Empty`）：只有 Transform，不挂任何组件。
    ///
    /// 与“新建立方体”分开：空对象没有 renderer，选中后视口没有黄剪影、聚焦退回
    /// Transform 原点（`focus_bounds` 的 `origin` 分支）。
    fn create_empty(&mut self) {
        let create = EntityCommand::CreateEntity {
            name: "空对象".to_string(),
            parent: None,
        };
        let desc = create.description();
        let res = self
            .entity_model
            .as_mut()
            .map(|model| self.entity_history.execute(model, create));
        match res {
            Some(Ok(())) => {
                eprintln!("[entity-ui] command ok: {desc}");
                if let Some(id) = self.entity_model.as_ref().and_then(|m| m.last_created) {
                    self.select_entity_id(id);
                }
            }
            Some(Err(e)) => {
                let message = format!("[entity-ui] command failed: {desc}: {e}");
                eprintln!("{message}");
                self.pick_hint = Some(e);
            }
            None => {}
        }
    }

    /// 绑定确定性示例脚本。注意：当前无任意路径键盘输入通道。
    fn bind_example_script(&mut self, stamp: &str) {
        let Some(id) = self.entity_selection else {
            self.log(
                stamp,
                LogLevel::Warn,
                "[entity-ui] 请先选择要绑定脚本的实体",
            );
            self.pick_hint = Some("请先选择实体".to_string());
            return;
        };
        let (path, event) = Self::entity_script_draft(id);
        self.entity_execute(
            stamp,
            EntityCommand::BindScript {
                entity: id,
                path,
                event,
            },
        );
    }

    /// D20 保存实体场景到盘（文件菜单“保存实体场景”/Ctrl+S）。
    /// 走 `EditorModel::save_scene_to` → engine 真实文件 IO（EntityWorld→Scene→文本）。
    /// 路径优先级：`BECF_EDITOR_SAVE_SCENE`（绝对/相对均可）> 上次保存路径 >
    /// 默认 `crates/becf-engine/assets/scenes/editor.scene`。
    pub(crate) fn save_entity_scene(&mut self, stamp: &str) {
        let Some(model) = self.entity_model.as_mut() else {
            self.log(
                stamp,
                LogLevel::Warn,
                "[entity-ui] 实体模型未启用（需 BECF_EDITOR_ENTITY_MODEL=1）",
            );
            return;
        };
        let path = std::env::var("BECF_EDITOR_SAVE_SCENE")
            .ok()
            .map(std::path::PathBuf::from)
            .or_else(|| model.scene_path.clone())
            .unwrap_or_else(EditorModel::default_path);
        match model.save_scene_to(&path) {
            Ok(p) => {
                let msg = format!("[entity-ui] 场景已保存: {}", p.display());
                eprintln!("{msg}");
                eprintln!("[editor-save] saved path={} dirty_cleared=true", p.display());
                self.log(stamp, LogLevel::Ok, &msg);
                self.scene_dirty = false;
            }
            Err(e) => {
                let msg = format!("[entity-ui] 场景保存失败: {e}");
                eprintln!("{msg}");
                self.log(stamp, LogLevel::Error, &msg);
                self.pick_hint = Some(e);
            }
        }
    }

    /// D21 撤销一步实体命令（编辑菜单“撤销”）。
    ///
    /// Play 期按下编辑类快捷键（撤销/重做等）时的统一提示：每次按键一条，不刷屏。
    fn log_once_play_edit_blocked(&mut self, stamp: &str, what: &str) {
        let msg = format!("Play 进行中，{what}已禁用（Unity 语义：Play 期编辑栈不可用；先 Stop）");
        eprintln!("[editor-play] {msg}");
        self.log(stamp, LogLevel::Info, &msg);
    }

    /// 键盘 Ctrl+Z 需要 `Input` 暴露修饰键状态，`input.rs` 目前没有，故先给菜单
    /// 入口；撤销/重做只回放 `EntityCommand`，不碰相机/面板等 UI 状态。
    pub(crate) fn undo_entity(&mut self, stamp: &str) {
        let Some(model) = self.entity_model.as_mut() else {
            return;
        };
        let ok = self.entity_history.undo(model);
        // 撤销可能删掉选中实体：按世界现状裁剪选择集（失效剔除，不强制清空剩余选择）。
        self.prune_selection();
        let msg = if ok {
            "[entity-ui] 撤销 1 步"
        } else {
            "[entity-ui] 无可撤销"
        };
        eprintln!("{msg}");
        self.log(stamp, LogLevel::Ok, msg);
    }

    /// D21 重做一步实体命令（编辑菜单“重做”）。
    pub(crate) fn redo_entity(&mut self, stamp: &str) {
        let Some(model) = self.entity_model.as_mut() else {
            return;
        };
        let ok = self.entity_history.redo(model);
        // 重做后同样按世界现状裁剪选择集。
        self.prune_selection();
        let msg = if ok {
            "[entity-ui] 重做 1 步"
        } else {
            "[entity-ui] 无可重做"
        };
        eprintln!("{msg}");
        self.log(stamp, LogLevel::Ok, msg);
    }

    /// D20 从盘打开实体场景（文件菜单“打开实体场景”/Ctrl+O）。
    /// 路径优先级：`BECF_EDITOR_OPEN_SCENE` 环境变量 > 当前 scene_path >
    /// 默认 `crates/becf-engine/assets/scenes/editor.scene`。
    pub(crate) fn open_entity_scene(&mut self, stamp: &str) {
        let path = std::env::var("BECF_EDITOR_OPEN_SCENE")
            .ok()
            .map(std::path::PathBuf::from)
            .or_else(|| {
                self.entity_model
                    .as_ref()
                    .and_then(|m| m.scene_path.clone())
            })
            .unwrap_or_else(EditorModel::default_path);
        let Some(model) = self.entity_model.as_mut() else {
            self.log(
                stamp,
                LogLevel::Warn,
                "[entity-ui] 实体模型未启用（需 BECF_EDITOR_ENTITY_MODEL=1）",
            );
            return;
        };
        match model.load_scene_from(&path) {
            Ok(p) => {
                self.clear_selection();
                self.entity_expanded.clear();
                self.entity_history = CommandHistory::new();
                let msg = format!("[entity-ui] 场景已打开: {}", p.display());
                eprintln!("{msg}");
                self.log(stamp, LogLevel::Ok, &msg);
            }
            Err(e) => {
                let msg = format!("[entity-ui] 场景打开失败: {e}");
                eprintln!("{msg}");
                self.log(stamp, LogLevel::Error, &msg);
                self.pick_hint = Some(e);
            }
        }
    }

    /// 仅在命中矩形集合变化时输出一次，供 BECF_DEV_INPUT_FILE 动态生成点击时间线。
    fn emit_entity_hits(&mut self, stage: &str, state: &str, rects: &[(&str, Rect)]) {
        use std::fmt::Write as _;

        let mut sig = format!("{stage}|{state}");
        for (name, r) in rects {
            let _ = write!(
                &mut sig,
                "|{name}:{:.1},{:.1},{:.1},{:.1}",
                r.x, r.y, r.w, r.h
            );
        }
        let last = match stage {
            "hierarchy" => &mut self.entity_hierarchy_sig,
            "inspector" => &mut self.entity_inspector_sig,
            "add_menu" => &mut self.entity_menu_sig,
            _ => return,
        };
        if &sig == last {
            return;
        }
        *last = sig;
        for (name, r) in rects {
            eprintln!(
                "[entity-ui-hit] {stage} {name} x={:.1} y={:.1} w={:.1} h={:.1}",
                r.x, r.y, r.w, r.h
            );
        }
    }

    fn draw_entity_hierarchy(
        &mut self,
        ui: &mut Ui,
        body: Rect,
        stamp: &str,
        blocked: bool,
    ) {
        // H：层级树先吃滚轮（用上一帧的 content_h 算上限），再按偏移生成行。
        if !blocked && self.entity_model.is_some() {
            let content_h = self.last_hierarchy.as_ref().map_or(0.0, |l| l.content_h);
            list_wheel(ui, body, content_h, &mut self.hierarchy_scroll);
        }
        let Some(model) = self.entity_model.as_ref() else {
            return;
        };
        let layout = layout_hierarchy(
            model,
            body,
            &self.entity_selection_set,
            &self.entity_expanded,
            self.hierarchy_scroll,
            |s| ui.text_w(s, 13.0),
        );
        self.last_hierarchy = Some(layout.clone());

        let mut hit_rects = Vec::new();
        // 每行的 可见/锁定 开关矩形（供本帧点击处理；行内容来自 EntityWorld）。
        let mut toggle_targets: Vec<(EntityId, Rect, Rect)> = Vec::new();
        // H：滚动后行会越出面板，绘制统一裁到内容区（否则会糊到检查器/视口上）。
        ui.fb.set_clip(body);
        for row in &layout.rows {
            let hover = !blocked && row.row.contains(ui.input.mouse);
            if row.selected {
                ui.fb.rect_a(
                    Rect::new(row.row.x + 2.0, row.row.y, row.row.w - 4.0, row.row.h),
                    ACCENT,
                    22,
                );
                ui.fb.rect_xywh(
                    row.row.x + 1.0,
                    row.row.y + 1.0,
                    2.0,
                    row.row.h - 2.0,
                    ACCENT,
                );
            } else if hover {
                ui.fb.rect_a(
                    Rect::new(row.row.x + 2.0, row.row.y, row.row.w - 4.0, row.row.h),
                    BG_HOVER,
                    140,
                );
            }

            if let Some(arrow) = row.arrow {
                let c = if hover { TEXT_DIM } else { TEXT_FAINT };
                let cx = arrow.x + 6.0;
                let cy = arrow.center().y;
                if row.expanded {
                    ui.fb.line(Vec2::new(cx - 3.5, cy - 2.0), Vec2::new(cx, cy + 2.5), c);
                    ui.fb.line(Vec2::new(cx, cy + 2.5), Vec2::new(cx + 3.5, cy - 2.0), c);
                } else {
                    ui.fb.line(Vec2::new(cx - 2.0, cy - 3.5), Vec2::new(cx + 2.5, cy), c);
                    ui.fb.line(Vec2::new(cx + 2.5, cy), Vec2::new(cx - 2.0, cy + 3.5), c);
                }
            }

            // P0-ICON：行图标按组件注册表着色（灯光=黄、相机=蓝、网格=橙、UI=青…），
            // 不再让 Light 与纯 Group 共用灰点。
            let icon = crate::icon_registry::color_of(row.icon);
            let dot_x = row.row.x + 26.0 + row.depth.max(0) as f32 * 14.0;
            ui.fb.circle(Vec2::new(dot_x, row.row.center().y), 3.0, icon);
            let text_color = if row.selected {
                TEXT
            } else if hover {
                TEXT_DIM
            } else {
                TEXT_MUTED
            };
            // 右键 Rename 后的就地编辑草稿（复用 `RenameDraft`：Enter 提交 RenameEntity）。
            let renaming = self
                .inspector_rename
                .as_ref()
                .filter(|d| d.entity == row.entity)
                .map(|d| d.draft.clone());
            if let Some(draft) = renaming {
                let er = Rect::new(
                    row.text_x - 2.0,
                    row.row.y + 1.0,
                    (row.row.right() - 84.0 - row.text_x).max(60.0),
                    row.row.h - 2.0,
                );
                ui.fb.rounded_rect(er, RADIUS_SM, BG_INPUT);
                ui.fb.round_outline(er, RADIUS_SM, 1.0, ACCENT);
                ui.text_ellipsis(
                    er.x + 4.0,
                    row.row.y + (row.row.h - 13.0) * 0.5 - 1.0,
                    er.w - 8.0,
                    &format!("{draft}|"),
                    13.0,
                    TEXT,
                );
            } else {
                ui.text_ellipsis(
                    row.text_x,
                    row.row.y + (row.row.h - 13.0) * 0.5 - 1.0,
                    row.row.right() - row.text_x - 84.0,
                    &row.name,
                    13.0,
                    text_color,
                );
            }

            // ---- 类型徽标：Mesh/Camera/Light/Ui/Collider/Rigidbody/Script…（右对齐最多 3 个 + “+”）----
            if let Some(e) = model.world.get(row.entity) {
                let names = entity_component_badges(e);
                let badges = crate::editor_assets::badges(&names);
                let overflow = badges.len() > 3;
                let mut bx = row.row.right() - 44.0;
                if overflow {
                    bx -= 8.0;
                    ui.text(
                        bx,
                        row.row.y + (row.row.h - 9.0) * 0.5,
                        "+",
                        9.0,
                        TEXT_FAINT,
                    );
                    bx -= 3.0;
                }
                for name in badges.iter().rev().take(3) {
                    let letter = badge_letter(name);
                    let tw = ui.text_w(letter, 9.0);
                    bx -= tw;
                    ui.text(
                        bx,
                        row.row.y + (row.row.h - 9.0) * 0.5,
                        letter,
                        9.0,
                        badge_color(name),
                    );
                    bx -= 4.0;
                }

                // ---- 可见 / 锁定 开关（点一下走 SetEntityFlags，可撤销）----
                let eye = Rect::new(row.row.right() - 20.0, row.row.y + 2.0, 16.0, row.row.h - 4.0);
                let lock = Rect::new(row.row.right() - 38.0, row.row.y + 2.0, 16.0, row.row.h - 4.0);
                let eye_col = if e.visible { TEXT_MUTED } else { TEXT_FAINT };
                ui.fb.circle_outline(eye.center(), 3.5, 1.0, eye_col);
                if e.visible {
                    ui.fb.circle(eye.center(), 1.5, eye_col);
                }
                let lock_col = if e.locked { WARN } else { TEXT_FAINT };
                ui.fb.rect_xywh(lock.center().x - 3.0, lock.center().y - 4.0, 6.0, 5.0, lock_col);
                ui.fb.rect_xywh(lock.center().x - 3.0, lock.center().y + 1.0, 6.0, 2.0, lock_col);
                toggle_targets.push((row.entity, eye, lock));
            }
            hit_rects.push((format!("hier_{}", row.entity.0), row.row));
        }

        // ---- K（3D 收口）：拖拽改父的落点高亮 ----
        // 拖动中把鼠标下的行画成高亮目标行，并给出落点提示（合法=绿、成环=红）。
        if let Some(drag) = self.hier_drag.as_mut() {
            if drag.active {
                let m = ui.input.mouse;
                let hover_row = layout.rows.iter().find(|r| r.row.contains(m));
                let target = hover_row.map(|r| r.entity);
                drag.target = target;
                drag.hint = match target {
                    Some(t) => {
                        let name = model
                            .world
                            .get(t)
                            .map(|e| e.name.clone())
                            .unwrap_or_else(|| format!("#{}", t.0));
                        if t == drag.entity {
                            format!("禁止：不能挂到自己（{name}）")
                        } else if model.would_cycle(drag.entity, Some(t)) {
                            format!("禁止：{name} 是自己的后代")
                        } else {
                            format!("松开挂到 {name} 下")
                        }
                    }
                    None if body.contains(m) => "松开移到根级".to_string(),
                    None => "松开取消".to_string(),
                };
                drag.valid = match target {
                    Some(t) => t != drag.entity && !model.would_cycle(drag.entity, Some(t)),
                    None => body.contains(m),
                };
                if let Some(r) = hover_row {
                    let col = if drag.valid { ACCENT } else { ERR };
                    ui.fb.round_outline(r.row, RADIUS_SM, 1.5, col);
                    ui.fb.rect_a(r.row, col, 26);
                }
            }
        }
        ui.fb.reset_clip();

        // 先算出本帧要执行的开关命令（此时只读 `model`，不碰 `&mut self`）。
        let mut pending_flags: Option<EntityCommand> = None;
        let mut toggle_consumed = false;
        if !blocked && ui.input.mouse_pressed[0] {
            for (id, eye, lock) in &toggle_targets {
                if eye.contains(ui.input.mouse) {
                    let cur = model.world.get(*id).map(|e| e.visible).unwrap_or(true);
                    pending_flags = Some(EntityCommand::SetEntityFlags {
                        entity: *id,
                        visible: Some(!cur),
                        locked: None,
                        active: None,
                    });
                    toggle_consumed = true;
                    break;
                }
                if lock.contains(ui.input.mouse) {
                    let cur = model.world.get(*id).map(|e| e.locked).unwrap_or(false);
                    pending_flags = Some(EntityCommand::SetEntityFlags {
                        entity: *id,
                        visible: None,
                        locked: Some(!cur),
                        active: None,
                    });
                    toggle_consumed = true;
                    break;
                }
            }
        }
        if let Some(cmd) = pending_flags {
            self.entity_execute(stamp, cmd);
        }

        // 右键（Unity 语义）：实体行 → 实体菜单（Create Empty Child/Rename/Duplicate/Delete）；
        // 空白 → Create 子菜单。菜单打开期间不再重复打开。
        // 必须限定在 Hierarchy 面板矩形内：`hit_hierarchy` 对面板外的点也返回 Blank，
        // 不判区域时会把 Project 面板/视口里的右键也当成 Hierarchy 空白键，
        // 抢在 Project 面板之前开菜单（表现为「Project 右键没反应、反而新建了实体」）。
        let hierarchy_hit = crate::entity_ui::hit_hierarchy(&layout, ui.input.mouse);
        let in_hierarchy = layout.panel.contains(ui.input.mouse);
        if !blocked && in_hierarchy && ui.input.mouse_pressed[1] && self.ctx_menu.is_none() {
            match hierarchy_hit {
                crate::entity_ui::HierHit::Select(id) => {
                    if !self.entity_selection_set.contains(&id) {
                        self.select_entity_id(id);
                    }
                    self.open_hierarchy_ctx(ui.input.mouse, Some(id));
                }
                _ => self.open_hierarchy_ctx(ui.input.mouse, None),
            }
        }

        if !blocked && ui.input.mouse_pressed[0] && !toggle_consumed {
            match hit_hierarchy(&layout, ui.input.mouse) {
                crate::entity_ui::HierHit::Select(id) => {
                    // Unity 语义：Ctrl 切换（加/减）、Shift 区间连选、无修饰替换选择。
                    if ui.input.is_down(Key::Ctrl) {
                        self.toggle_selection(id);
                    } else if ui.input.is_down(Key::Shift) {
                        self.select_hierarchy_range(id, &layout.rows);
                    } else {
                        self.select_entity_id(id);
                    }
                    // 行上双击 = 选中 + 聚焦（与视口双击同一条 `frame_entity`）。
                    if !ui.input.is_down(Key::Ctrl) && !ui.input.is_down(Key::Shift) {
                        if self.is_double_click(0, id) {
                            self.frame_entity(id);
                        }
                    }
                }
                crate::entity_ui::HierHit::ToggleExpand(id) => {
                    if !self.entity_expanded.insert(id) {
                        self.entity_expanded.remove(&id);
                    }
                }
                crate::entity_ui::HierHit::Miss => {}
            }
        }

        // ---- K（3D 收口）：拖拽改父生命周期 ----
        // 行体按下 → 越过阈值才算拖拽（单击/双击不受影响）→ 松开执行 Reparent。
        // 目标为自己/后代时 `valid=false`，松开只提示不落命令（绝不半改）。
        if !blocked {
            let m = ui.input.mouse;
            if ui.input.mouse_pressed[0] && self.hier_drag.is_none() && !toggle_consumed {
                if let crate::entity_ui::HierHit::Select(id) = hit_hierarchy(&layout, m) {
                    self.hier_drag = Some(HierDrag {
                        entity: id,
                        start: m,
                        active: false,
                        target: None,
                        valid: false,
                        hint: String::new(),
                    });
                }
            }
            if ui.input.mouse_down[0] {
                if let Some(d) = self.hier_drag.as_mut() {
                    if !d.active && (m - d.start).length_sq() > 25.0 {
                        d.active = true;
                        eprintln!("[hier-drag] begin entity={}", d.entity.0);
                    }
                }
            } else if let Some(d) = self.hier_drag.take() {
                if d.active {
                    let parent_name = d.target.and_then(|t| {
                        self.entity_model
                            .as_ref()
                            .and_then(|mdl| mdl.world.get(t).map(|e| e.name.clone()))
                    });
                    eprintln!(
                        "[hier-drag] drop entity={} parent={:?} valid={} hint={}",
                        d.entity.0,
                        d.target.map(|t| t.0),
                        d.valid,
                        d.hint
                    );
                    if d.valid {
                        let cmd = EntityCommand::Reparent {
                            entity: d.entity,
                            new_parent: d.target,
                        };
                        let desc = cmd.description();
                        match self
                            .entity_model
                            .as_mut()
                            .map(|mdl| self.entity_history.execute(mdl, cmd))
                        {
                            Some(Ok(())) => {
                                self.scene_dirty = true;
                                let to = parent_name
                                    .clone()
                                    .unwrap_or_else(|| "根级".to_string());
                                self.log(
                                    stamp,
                                    LogLevel::Ok,
                                    &format!("改父：{} → {to}（世界变换保持不变）", desc),
                                );
                            }
                            Some(Err(e)) => self.log(
                                stamp,
                                LogLevel::Error,
                                &format!("改父失败：{e}"),
                            ),
                            None => {}
                        }
                    } else if !d.hint.is_empty() {
                        self.log(stamp, LogLevel::Warn, &format!("改父被拒绝：{}", d.hint));
                    }
                }
            }
        }

        // 底部不再放「新建空对象 / 新建立方体」两枚按钮（Unity 语义：右键 Create 菜单）。
        // 保留整块命中区签名输出，自动化改走 hierarchy 右键 + Create 子菜单。
        hit_rects.push((
            "hierarchy_body".to_string(),
            Rect::new(body.x, body.y, body.w, body.h),
        ));
        self.emit_entity_hits(
            "hierarchy",
            &format!("selected={:?}", self.entity_selection),
            &hit_rects
                .iter()
                .map(|(n, r)| (n.as_str(), *r))
                .collect::<Vec<_>>(),
        );
    }

    fn draw_entity_inspector(
        &mut self,
        ui: &mut Ui,
        ib: Rect,
        stamp: &str,
        blocked: bool,
    ) {
        let Some(id) = self.entity_selection else {
            ui.text(ib.x + 12.0, ib.y + 10.0, "未选中实体", 14.0, TEXT_MUTED);
            self.entity_add_menu = None;
            self.emit_entity_hits("inspector", "none", &[]);
            return;
        };

        // 快照在独立作用域内取出并结束 model 不可变借用，后续命令才能可变借用 Editor。
        let (name, kind_label, script_count, physics_snapshot) = {
            let Some(model) = self.entity_model.as_ref() else {
                return;
            };
        let Some(entity) = model.entity(id) else {
            ui.text(ib.x + 12.0, ib.y + 10.0, "选中实体已删除", 14.0, ERR);
            self.entity_add_menu = None;
            self.emit_entity_hits("inspector", "deleted", &[]);
            return;
        };
            if !entity.active {
                ui.text(ib.x + 12.0, ib.y + 10.0, "实体已删除", 14.0, ERR);
                self.entity_add_menu = None;
                return;
            }
            (
                entity.name.clone(),
                format!("{:?}", entity.kind),
                entity.scripts.len(),
                entity.physics.clone(),
            )
        };

        // 切换实体时丢弃上一个实体的编辑草稿与枚举下拉（草稿是 UI 临时状态，不进撤销快照）。
        if self
            .inspector_rename
            .as_ref()
            .map(|d| d.entity != id)
            .unwrap_or(false)
        {
            self.inspector_rename = None;
        }
        if self
            .inspector_field
            .as_ref()
            .map(|d| d.entity != id)
            .unwrap_or(false)
        {
            self.inspector_field = None;
        }
        if self
            .inspector_choice
            .as_ref()
            .map(|(e, _, _)| *e != id)
            .unwrap_or(false)
        {
            self.inspector_choice = None;
        }

        let x = ib.x + 6.0;
        let width = ib.w - 12.0;
        let mut y = ib.y + 8.0;

        // 名称行：点击进入就地编辑；Enter/失焦提交 RenameEntity（可撤销），Esc 取消不写。
        let name_row = Rect::new(x, y, width, 22.0);
        self.draw_inspector_name_row(ui, id, &name, &kind_label, name_row, blocked);
        y += 26.0;

        // 字段草稿文本输入（Backspace 退格；Enter 提交 / Esc 取消在主流程处理）。
        if let Some(d) = self.inspector_field.as_mut() {
            for ch in ui.input.text.chars() {
                match ch {
                    '\u{08}' => {
                        d.draft.pop();
                            }
                    c if c.is_control() => {}
                    c => d.draft.push(c),
                    }
                    }
                }

        // schema 驱动的组件卡片 + 字段行布局。
        // 检查器内容可滚动（Unity Inspector 口径）：粒子模块化后一张卡片就有 9 个模块，
        // 不滚动就看不到 Emission/Shape/…；滚轮走共用 `list_wheel`（H：面板体检统一口径）。
        let content_top = y;
        let content_bottom = (ib.bottom() - 34.0).max(content_top + 40.0);
        let content_r = Rect::new(ib.x, content_top, ib.w, content_bottom - content_top);
        let layout = {
            let model = self.entity_model.as_ref().expect("entity model");
            layout_inspector(
                model,
                id,
                x,
                content_top - self.inspector_scroll,
                width,
                |s| ui.text_w(s, 12.0),
            )
        };
        let layout = match layout {
            Some(l) => l,
            None => {
                ui.text(ib.x + 12.0, y, "实体不可编辑", FS_SM, TEXT_FAINT);
                self.entity_add_menu = None;
                return;
            }
        };
        // 内容高度 → 滚动上限（内容未溢出时归零，避免留白）。
        let content_h = (layout.next_y - (content_top - self.inspector_scroll)).max(0.0);
        let max_scroll = (content_h - content_r.h).max(0.0);
        if self.inspector_scroll > max_scroll {
            self.inspector_scroll = max_scroll;
        }
        // H：检查器滚轮也走共用 `list_wheel`（吃增量 + 夹紧 + 已到边界也消费，
        // 避免滚轮穿透给视口相机缩放）。放在布局之后：用本帧真实 content_h 做上限，
        // 比旧实现"先滚、布局后再夹"更准（旧版滚到一半会先画到面板外再被拉回）。
        if !blocked {
            list_wheel(ui, content_r, content_h, &mut self.inspector_scroll);
        }
        y = layout.next_y + 6.0;

        // 鼠标按下：草稿失焦先提交，再命中卡片/字段控件。
        if !blocked && ui.input.mouse_pressed[0] {
            let rename_focus = self.inspector_rename.is_some() && name_row.contains(ui.input.mouse);
            if self.inspector_rename.is_some() && !rename_focus {
                self.commit_inspector_rename(stamp);
            }
            let field_focus = self
                .inspector_field
                .as_ref()
                .map(|_| self.inspector_focus_rect.contains(ui.input.mouse))
                .unwrap_or(false);
            if self.inspector_field.is_some() && !field_focus {
                self.commit_inspector_field(stamp);
            }
            // Mesh 模型选择弹窗 / “…”按钮优先于通用字段命中，避免点按钮时进入文本编辑。
            let mut mesh_ui_consumed = false;
            if self.mesh_picker.is_some() {
                mesh_ui_consumed = self.mesh_picker_click(stamp, ui.input.mouse);
            }
            if !mesh_ui_consumed {
                if let Some((e, br)) = self.mesh_browse_rect {
                    if e == id && br.contains(ui.input.mouse) {
                        self.toggle_mesh_picker(e, br, ib.right(), ib.bottom());
                        mesh_ui_consumed = true;
                    }
                }
            }
            if !mesh_ui_consumed && content_r.contains(ui.input.mouse) {
                if let Some(hit) = hit_inspector(&layout, ui.input.mouse) {
                    self.apply_inspector_hit(stamp, &layout, hit);
                }
            }
        }

        // Esc：依次取消字段编辑 / 重命名草稿 / 枚举下拉；取消不产生命令、不写实体。
        if ui.input.just_pressed(Key::Escape) {
            if self.inspector_field.take().is_none() {
                self.inspector_rename.take();
                self.inspector_choice = None;
            }
        }
        if ui.input.just_pressed(Key::Enter) {
            if self.inspector_rename.is_some() {
                self.commit_inspector_rename(stamp);
            } else if self.inspector_field.is_some() {
                self.commit_inspector_field(stamp);
            }
        }

        // 枚举下拉浮层命中（覆盖在字段行之上）。
        let popup = self.choice_popup_rects(&layout, id);
        if !blocked && ui.input.mouse_pressed[0] {
            let mut picked = false;
            for (r, idx, _) in &popup {
                if r.contains(ui.input.mouse) {
                    self.pick_choice(stamp, id, *idx);
                    picked = true;
                    break;
                }
            }
            if !picked
                && self.inspector_choice.is_some()
                && !popup.iter().any(|(r, _, _)| r.contains(ui.input.mouse))
            {
                self.inspector_choice = None;
            }
        }

        // 绘制卡片标题行与字段行（裁剪在检查器内容区内，滚动时行不会画到面板外）。
        let mut action_rects: Vec<(String, Rect)> = Vec::new();
        self.mesh_browse_rect = None;
        ui.fb.set_clip(content_r);
        for card in &layout.cards {
            self.draw_inspector_card(ui, card, blocked, &mut action_rects);
            for m in &card.modules {
                ui.text(
                    m.rect.x,
                    m.rect.y + (m.rect.h - 11.0) * 0.5 - 1.0,
                    &m.label,
                    11.0,
                    ACCENT,
                );
            }
            for row in &card.fields {
                self.draw_inspector_field(ui, row, &self.inspector_field);
                // Mesh 段名（模型路径）右侧叠加“…”选择按钮：从项目资产里选真实文件。
                if row.comp == CompRef::Mesh && row.field == "segment" {
                    if let Some(box0) = row.boxes.first() {
                        let btn = Rect::new(
                            box0.right() - 22.0,
                            box0.y + 1.0,
                            20.0,
                            box0.h - 2.0,
                        );
                        self.mesh_browse_rect = Some((id, btn));
                        ui.fb.rounded_rect(btn, 3.0, BG_INPUT);
                        ui.fb.round_outline(btn, 3.0, 1.0, BORDER);
                        ui.text_center(
                            btn.center().x,
                            btn.y + 5.0,
                            "…",
                            12.0,
                            TEXT_DIM,
                        );
                    }
                }
            }
        }
        ui.fb.reset_clip();
        self.draw_choice_popup(ui, &popup);

        // B21：Physics 组件字段直接在检查器编辑。滑条拖动期间只改内存并在首次
        // 移动时压一次撤销点；松手后提交撤销复合步并写回 .scene。
        if let Some(physics) = physics_snapshot {
            ui.text(x, y, "物理体 Physics", 12.0, ACCENT);
            y += 18.0;
            let mut mass = physics.mass;
            let mut gravity = physics.gravity;
            let mut friction = physics.friction;
            let mut restitution = physics.restitution;
            let mut changed_fields: Vec<(String, f32)> = Vec::new();
            let field_h = 20.0;
            let mut slider = |label: &str,
                              field: &str,
                              value: &mut f32,
                              min: f32,
                              max: f32,
                              step: f32,
                              decimals: usize| {
                ui.text(
                    x,
                    y + (field_h - 12.0) * 0.5 - 1.0,
                    label,
                    12.0,
                    TEXT_FAINT,
                );
                let r = Rect::new(x + 74.0, y, width - 74.0, field_h);
                if ui.numeric_slider(r, value, min, max, step, decimals) {
                    changed_fields.push((field.to_string(), *value));
                }
                y += field_h + 2.0;
            };
            slider("质量 mass", "mass", &mut mass, 0.0, 100.0, 0.1, 2);
            slider("重力 gravity", "gravity", &mut gravity, -20.0, 20.0, 0.1, 2);
            slider("摩擦 friction", "friction", &mut friction, 0.0, 2.0, 0.01, 2);
            slider(
                "弹性 restitution",
                "restitution",
                &mut restitution,
                0.0,
                1.0,
                0.01,
                2,
            );

            let static_r = Rect::new(x, y, width, 22.0);
            let static_label = if physics.is_static {
                "静态刚体 is_static：开"
            } else {
                "静态刚体 is_static：关"
            };
            if ui.button_named(
                static_r,
                static_label,
                Btn::Ghost,
                "editor.entity.physics_static",
                !blocked,
            ) {
                self.entity_execute(
                    stamp,
                    EntityCommand::SetComponentProp {
                        entity: id,
                        kind: ComponentKind::Physics,
                        index: 0,
                        field: "is_static".to_string(),
                        value: FieldValue::Bool(!physics.is_static),
                    },
                );
                self.save_entity_scene(stamp);
            }
            y += 28.0;

            if !changed_fields.is_empty() {
                if self.physics_drag.is_none() {
                    if let Some(current) = self.entity_model.as_ref() {
                        self.entity_history.checkpoint(current.clone());
                    }
                }
                if let Some(model) = self.entity_model.as_mut() {
                    if let Some(entity) = model.world.get_mut(id) {
                        if let Some(p) = entity.physics.as_mut() {
                            for (field, value) in &changed_fields {
                                match field.as_str() {
                                    "mass" => p.mass = *value,
                                    "gravity" => p.gravity = *value,
                                    "friction" => p.friction = *value,
                                    "restitution" => p.restitution = *value,
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                let last_field = changed_fields.last().map(|(f, _)| f.clone());
                self.physics_drag = last_field.map(|f| (id, f));
            }
            let drag_ended = self
                .physics_drag
                .as_ref()
                .map(|(drag_id, _)| *drag_id == id && !ui.input.mouse_down[0])
                .unwrap_or(false);
            if drag_ended {
                self.entity_history.commit();
                self.save_entity_scene(stamp);
                self.physics_drag = None;
            }
        }

        let bind_r = Rect::new(x, y, width, 24.0);
        if ui.button_named(
            bind_r,
            "绑定示例脚本（start）",
            Btn::Ghost,
            "editor.entity.bind_example",
            !blocked,
        ) {
            self.bind_example_script(stamp);
        }
        action_rects.push(("bind_example".to_string(), bind_r));
        y += 30.0;

        let add_r = Rect::new(x, y.min(ib.bottom() - 30.0), width, 24.0);
        self.last_add_component_button = Some(add_r);
        if ui.button_named(
            add_r,
            "+ 添加组件",
            Btn::Ghost,
            "editor.entity.add_component",
            !blocked,
        ) {
            self.entity_add_open = !self.entity_add_open;
            eprintln!(
                "[entity-ui] add menu toggled open={} at {:?}",
                self.entity_add_open, add_r
            );
        }
        action_rects.push(("add_component".to_string(), add_r));

        let menu = {
            // G（2026-12-14）：先吃滚轮（面板内、按增量、向下为正），再布局。
            // 布局要用上一帧的 content_h 算上限，所以顺序必须是「先调 scroll，再 layout」。
            if self.entity_add_open {
                if let Some(prev) = self.entity_add_menu.as_ref() {
                    if prev.open
                        && prev.panel.contains(ui.input.mouse)
                        && ui.input.wheel.abs() > 0.0
                    {
                        let max_scroll = (prev.content_h - prev.panel.h).max(0.0);
                        let next =
                            (self.add_menu_scroll - ui.input.wheel * ADD_MENU_WHEEL_PX)
                                .clamp(0.0, max_scroll);
                        if (next - self.add_menu_scroll).abs() > 0.01 {
                            self.add_menu_scroll = next;
                        }
                    }
                }
            }
            let screen_bottom = ui.fb.height as f32;
            let model = self.entity_model.as_ref().expect("entity model");
            layout_add_menu(
                model,
                add_r,
                self.entity_add_open,
                Some(id),
                &self.add_menu_query,
                self.add_menu_scroll,
                screen_bottom,
            )
        };
        self.entity_add_menu = Some(menu);

        self.emit_entity_hits(
            "inspector",
            &format!("entity={} scripts={script_count}", id.0),
            &action_rects
                .iter()
                .map(|(n, r)| (n.as_str(), *r))
                .collect::<Vec<_>>(),
        );
    }

    // ── Inspector 就地编辑私有辅助（只服务 draw_entity_inspector）──

    fn current_value(&self, entity: EntityId, comp: CompRef, field: &str) -> Option<FieldValue> {
        self.entity_model
            .as_ref()
            .and_then(|m| m.world.get(entity))
            .and_then(|e| component::get_field(e, comp.kind(), comp.index(), field))
    }

    fn execute_field_prop(
        &mut self,
        stamp: &str,
        entity: EntityId,
        comp: CompRef,
        field: &str,
        value: FieldValue,
    ) {
        self.entity_execute(
            stamp,
            EntityCommand::SetComponentProp {
                entity,
                kind: comp.kind(),
                index: comp.index(),
                field: field.to_string(),
                value,
            },
        );
        self.save_entity_scene(stamp);
    }

    fn commit_inspector_rename(&mut self, stamp: &str) {
        let Some(d) = self.inspector_rename.clone() else {
            return;
        };
        match d.into_command() {
            Ok(cmd) => {
                self.inspector_rename = None;
                self.entity_execute(stamp, cmd);
                self.save_entity_scene(stamp);
            }
            Err(e) => self.pick_hint = Some(e),
        }
    }

    fn commit_inspector_field(&mut self, stamp: &str) {
        let Some(d) = self.inspector_field.clone() else {
            return;
        };
        let current = self.current_value(d.entity, d.comp, d.field);
        match d.commit_command(current.as_ref()) {
            Ok(cmd) => {
                self.inspector_field = None;
                self.entity_execute(stamp, cmd);
                self.save_entity_scene(stamp);
            }
            Err(e) => {
                self.pick_hint = Some(e.clone());
                self.log(stamp, LogLevel::Error, &format!("字段提交失败：{e}"));
            }
        }
    }

    fn apply_inspector_hit(&mut self, stamp: &str, layout: &InspectorLayout, hit: InspectorHit) {
        match hit {
            InspectorHit::Remove(comp) => {
                let entity = self.entity_selection.expect("selection");
                let is_physics = comp.kind() == ComponentKind::Physics;
                self.entity_execute(
                    stamp,
                    EntityCommand::RemoveComponentAt { entity, comp },
                );
                if is_physics {
                    self.save_entity_scene(stamp);
                }
            }
            InspectorHit::SetMainCamera(index) => {
                let entity = self.entity_selection.expect("selection");
                self.entity_execute(stamp, EntityCommand::SetMainCameraAt { entity, index });
            }
            InspectorHit::ToggleEnabled(comp) => {
                let entity = self.entity_selection.expect("selection");
                let cur = match self.current_value(entity, comp, "enabled") {
                    Some(FieldValue::Bool(b)) => b,
                    _ => true,
                };
                self.execute_field_prop(stamp, entity, comp, "enabled", FieldValue::Bool(!cur));
            }
            InspectorHit::ToggleFieldBool(comp, field) => {
                let entity = self.entity_selection.expect("selection");
                let cur = match self.current_value(entity, comp, field) {
                    Some(FieldValue::Bool(b)) => b,
                    _ => false,
                };
                self.execute_field_prop(stamp, entity, comp, field, FieldValue::Bool(!cur));
            }
            InspectorHit::ChoicePopup(comp, field) => {
                let entity = self.entity_selection.expect("selection");
                self.inspector_choice = match &self.inspector_choice {
                    Some((e, c, f)) if *e == entity && *c == comp && *f == field => None,
                    _ => Some((entity, comp, field)),
                };
            }
            InspectorHit::FocusField(comp, field, idx) => {
                let entity = self.entity_selection.expect("selection");
                self.inspector_choice = None;
                let rect = layout
                    .cards
                    .iter()
                    .find_map(|c| {
                        c.fields
                            .iter()
                            .find(|f| f.comp == comp && f.field == field)
                            .map(|f| f.boxes[usize::min(idx, 2)])
                    })
                    .unwrap_or_else(|| Rect::new(0.0, 0.0, 0.0, 0.0));
                self.inspector_focus_rect = rect;
                self.inspector_field = self.make_field_draft(entity, comp, field, idx);
            }
            InspectorHit::StepField(comp, field, dir) => {
                let entity = self.entity_selection.expect("selection");
                if let Some(cmd) = self.step_command(entity, comp, field, dir) {
                    self.entity_execute(stamp, cmd);
                    self.save_entity_scene(stamp);
                }
            }
        }
    }

    fn step_command(
        &self,
        entity: EntityId,
        comp: CompRef,
        field: &str,
        dir: StepperDir,
    ) -> Option<EntityCommand> {
        let def = component::schema(comp.kind()).field(field)?;
        let cur = self.current_value(entity, comp, field)?;
        let adj = step_number(&cur, dir, def.step, def.min, def.max)?;
        Some(EntityCommand::SetComponentProp {
            entity,
            kind: comp.kind(),
            index: comp.index(),
            field: field.to_string(),
            value: adj,
        })
    }

    fn make_field_draft(
        &self,
        entity: EntityId,
        comp: CompRef,
        field: &'static str,
        idx: usize,
    ) -> Option<FieldDraft> {
        let cur = self.current_value(entity, comp, field)?;
        let def = component::schema(comp.kind()).field(field)?;
        let draft = match cur {
            FieldValue::Vec3(a) => format!("{}", a[idx]),
            FieldValue::Vec2(a) => format!("{}", a[idx]),
            FieldValue::Color(c) => format!("{:06X}", c & 0xFF_FFFF),
            _ => component::edit_text(def, &cur),
        };
        Some(FieldDraft::new(entity, comp, field, idx, draft))
    }

    fn choice_popup_rects(
        &self,
        layout: &InspectorLayout,
        entity: EntityId,
    ) -> Vec<(Rect, u8, String)> {
        let Some((e, comp, field)) = &self.inspector_choice else {
            return Vec::new();
        };
        if *e != entity {
            return Vec::new();
        }
        let row = layout
            .cards
            .iter()
            .find_map(|c| c.fields.iter().find(|f| f.comp == *comp && f.field == *field));
        let Some(row) = row else {
            return Vec::new();
        };
        let Some(names) = component::schema(comp.kind())
            .field(field)
            .and_then(|f| f.choice_names())
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let ph = 22.0;
        let y0 = row.row.bottom() + 2.0;
        for (i, name) in names.iter().enumerate() {
            out.push((
                Rect::new(row.area.x, y0 + i as f32 * ph, row.area.w, ph),
                i as u8,
                name.to_string(),
            ));
        }
        out
    }

    fn pick_choice(&mut self, stamp: &str, entity: EntityId, idx: u8) {
        let Some((_, comp, field)) = self.inspector_choice.take() else {
            return;
        };
        self.execute_field_prop(stamp, entity, comp, field, FieldValue::Choice(idx));
    }

    fn draw_inspector_name_row(
        &mut self,
        ui: &mut Ui,
        entity: EntityId,
        current: &str,
        kind_label: &str,
        row: Rect,
        blocked: bool,
    ) {
        let editing = self
            .inspector_rename
            .as_ref()
            .map(|d| d.entity == entity)
            .unwrap_or(false);
        if editing {
            if let Some(d) = self.inspector_rename.as_mut() {
                for ch in ui.input.text.chars() {
                    match ch {
                        '\u{08}' => {
                            d.draft.pop();
                        }
                        c if c.is_control() => {}
                        c => d.draft.push(c),
                    }
                }
                ui.fb.rounded_rect(row, RADIUS_SM, BG_INPUT);
                ui.fb.round_outline(row, RADIUS_SM, 1.0, ACCENT);
                ui.text(
                    row.x + 8.0,
                    row.y + (row.h - 12.0) * 0.5 - 1.0,
                    &format!("{}|", d.draft),
                    14.0,
                    TEXT,
                );
            }
        } else {
            if !blocked && row.contains(ui.input.mouse) && ui.input.mouse_pressed[0] {
                self.inspector_rename = Some(RenameDraft::begin(entity, current));
            }
            ui.text(
                row.x + 8.0,
                row.y + (row.h - 12.0) * 0.5 - 1.0,
                current,
                14.0,
                TEXT,
            );
            ui.text_right(
                row.right() - 12.0,
                row.y + (row.h - 12.0) * 0.5,
                kind_label,
                11.0,
                TEXT_FAINT,
            );
        }
    }

    fn draw_inspector_card(
        &self,
        ui: &mut Ui,
        card: &InspectorCard,
        blocked: bool,
        rects: &mut Vec<(String, Rect)>,
    ) {
        ui.fb.rounded_rect(card.row, RADIUS_SM, BG_INPUT);
        let text_y = card.row.y + (card.row.h - 12.0) * 0.5 - 1.0;
        let title_x = card.row.x + if card.enabled.is_some() { 30.0 } else { 8.0 };
        ui.text(title_x, text_y, &card.title, 12.0, TEXT_DIM);

        // 只有数据、运行时未实现的组件：标题行右侧明确标注，不冒充已支持。
        if card.data_only {
            let badge = "数据组件（未运行）";
            let bw = ui.text_w(badge, 10.0);
            let right = if card.remove.w > 0.0 {
                card.remove.x - 8.0
            } else {
                card.row.right() - 8.0
            };
            ui.text(
                (right - bw).max(card.row.x + 8.0),
                card.row.y + (card.row.h - 10.0) * 0.5 - 1.0,
                badge,
                10.0,
                WARN,
            );
        }

        if let (Some(r), Some(on)) = (card.enabled_rect, card.enabled) {
            let hover = !blocked && r.contains(ui.input.mouse);
            ui.fb.rounded_rect(
                r,
                3.0,
                if on { ACCENT } else if hover { BG_HOVER } else { BG_RAISED },
            );
            if on {
                ui.fb.circle(Vec2::new(r.center().x, r.center().y), 4.0, BG_DEEP);
            }
            rects.push((format!("enable_{:?}", card.comp), r));
        }

        if let Some(mt) = card.main_toggle {
            let hover = !blocked && mt.contains(ui.input.mouse);
            ui.fb.rounded_rect(
                mt,
                RADIUS_SM,
                if card.main { ACCENT } else if hover { BG_HOVER } else { BG_RAISED },
            );
            ui.text_center(
                mt.center().x,
                mt.y + (mt.h - 11.0) * 0.5 - 1.0,
                if card.main { "主相机" } else { "设主" },
                11.0,
                if card.main { BG_DEEP } else { TEXT_DIM },
            );
            rects.push((format!("main_{:?}", card.comp), mt));
        }
        if card.remove.w > 0.0 {
            let hover = !blocked && card.remove.contains(ui.input.mouse);
            ui.fb.rounded_rect(
                card.remove,
                RADIUS_SM,
                if hover { ERR } else { BG_RAISED },
            );
            ui.text_center(
                card.remove.center().x,
                card.remove.y + (card.remove.h - 11.0) * 0.5 - 1.0,
                "移除",
                11.0,
                if hover { BG_DEEP } else { TEXT_DIM },
            );
            rects.push((format!("remove_{:?}", card.comp), card.remove));
        }
    }

    fn draw_inspector_field(
        &self,
        ui: &mut Ui,
        row: &InspectorFieldRow,
        draft: &Option<FieldDraft>,
    ) {
        let active = draft
            .as_ref()
            .map(|d| d.comp == row.comp && d.field == row.field)
            .unwrap_or(false);
        let text_y = row.row.y + (row.row.h - 12.0) * 0.5 - 1.0;
        ui.text(row.row.x, text_y, &row.label, 12.0, TEXT_FAINT);
        let def = component::schema(row.comp.kind())
            .field(row.field)
            .expect("schema field");
        let draft_text = draft.as_ref().map(|d| d.draft.clone()).unwrap_or_default();

        let box_bg = |ui: &mut Ui, r: Rect, focused: bool| {
            ui.fb.rounded_rect(r, RADIUS_SM, BG_INPUT);
            if focused {
                ui.fb.round_outline(r, RADIUS_SM, 1.0, ACCENT);
            }
        };

        match row.control {
            FieldRowControl::Bool => {
                let on = matches!(row.value, FieldValue::Bool(b) if b);
                box_bg(ui, row.boxes[0], false);
                if on {
                    ui.fb.rounded_rect(
                        Rect::new(
                            row.boxes[0].x + 3.0,
                            row.boxes[0].y + 3.0,
                            row.boxes[0].w - 6.0,
                            row.boxes[0].h - 6.0,
                        ),
                        2.0,
                        ACCENT,
                    );
                }
            }
            FieldRowControl::Choice => {
                box_bg(ui, row.boxes[0], active);
                ui.text(
                    row.boxes[0].x + 6.0,
                    text_y,
                    &component::edit_text(def, &row.value),
                    12.0,
                    TEXT_DIM,
                );
                ui.text_right(row.boxes[0].right() - 6.0, text_y, "▾", 11.0, TEXT_FAINT);
            }
            FieldRowControl::Number => {
                ui.fb.rounded_rect(row.boxes[1], RADIUS_SM, BG_RAISED);
                ui.text_center(row.boxes[1].center().x, text_y, "−", 12.0, TEXT_DIM);
                ui.fb.rounded_rect(row.boxes[2], RADIUS_SM, BG_RAISED);
                ui.text_center(row.boxes[2].center().x, text_y, "+", 12.0, TEXT_DIM);
                box_bg(ui, row.boxes[0], active);
                let txt = if active {
                    draft_text.clone()
                } else {
                    component::edit_text(def, &row.value)
                };
                ui.text_ellipsis(
                    row.boxes[0].x + 6.0,
                    text_y,
                    row.boxes[0].w - 10.0,
                    &txt,
                    12.0,
                    TEXT_DIM,
                );
            }
            FieldRowControl::Vec3 | FieldRowControl::Vec2 => {
                let n = if row.control == FieldRowControl::Vec3 { 3 } else { 2 };
                for i in 0..n {
                    let b = row.boxes[i];
                    let is_active = active
                        && draft.as_ref().map(|d| d.vec_index == i).unwrap_or(false);
                    box_bg(ui, b, is_active);
                    let cur = match row.value {
                        FieldValue::Vec3(a) => a[i].to_string(),
                        FieldValue::Vec2(a) => a[i].to_string(),
                        _ => String::new(),
                    };
                    let txt = if is_active { draft_text.clone() } else { cur };
                    ui.text_ellipsis(b.x + 4.0, text_y, b.w - 8.0, &txt, 11.0, TEXT_DIM);
                }
            }
            FieldRowControl::Color => {
                let rgb = match row.value {
                    FieldValue::Color(c) => c & 0xFF_FFFF,
                    _ => 0,
                };
                ui.fb.rect(row.boxes[0], rgb);
                ui.fb.stroke_rect(row.boxes[0], 1.0, BORDER);
                box_bg(ui, row.boxes[1], active);
                let txt = if active {
                    draft_text.clone()
                } else {
                    format!("{:06X}", rgb)
                };
                ui.text(row.boxes[1].x + 6.0, text_y, &txt, 12.0, TEXT_DIM);
            }
            FieldRowControl::Text => {
                box_bg(ui, row.boxes[0], active);
                let txt = if active {
                    draft_text.clone()
                } else {
                    match &row.value {
                        FieldValue::Text(s) => s.clone(),
                        _ => String::new(),
                    }
                };
                ui.text_ellipsis(
                    row.boxes[0].x + 6.0,
                    text_y,
                    row.boxes[0].w - 10.0,
                    &txt,
                    12.0,
                    TEXT_DIM,
                );
            }
        }
    }

    fn draw_choice_popup(&self, ui: &mut Ui, popup: &[(Rect, u8, String)]) {
        if popup.is_empty() {
            return;
        }
        let panel = Rect::new(
            popup[0].0.x,
            popup[0].0.y,
            popup[0].0.w,
            popup.len() as f32 * 22.0,
        );
        ui.fb.rounded_rect(panel, RADIUS_SM, BG_PANEL);
        ui.fb.round_outline(panel, RADIUS_SM, 1.0, BORDER);
        for (r, _, label) in popup {
            ui.text(
                r.x + 6.0,
                r.y + (r.h - 12.0) * 0.5 - 1.0,
                label,
                12.0,
                TEXT_DIM,
            );
        }
    }

    fn draw_entity_add_menu(&mut self, ui: &mut Ui, stamp: &str, blocked: bool) {
        let Some(menu) = self.entity_add_menu.clone() else {
            return;
        };
        if !menu.open {
            return;
        }

        ui.fb.rounded_rect(menu.panel, RADIUS, BG_PANEL);
        ui.fb.round_outline(menu.panel, RADIUS, 1.0, BORDER);

        // 顶部搜索框：草稿未占用输入时，Input.text 写入搜索词（Backspace 退格）。
        let query_before = self.add_menu_query.clone();
        ui.fb.rounded_rect(menu.search, RADIUS_SM, BG_INPUT);
        ui.fb.round_outline(menu.search, RADIUS_SM, 1.0, BORDER);
        if self.add_menu_query.is_empty() {
            ui.text(
                menu.search.x + 8.0,
                menu.search.y + (menu.search.h - 12.0) * 0.5 - 1.0,
                "搜索组件…",
                11.0,
                TEXT_FAINT,
            );
        } else {
            ui.text(
                menu.search.x + 8.0,
                menu.search.y + (menu.search.h - 12.0) * 0.5 - 1.0,
                &format!("{}|", self.add_menu_query),
                12.0,
                TEXT_DIM,
            );
        }
        if self.inspector_rename.is_none() && self.inspector_field.is_none() {
            for ch in ui.input.text.chars() {
                match ch {
                    '\u{08}' => {
                        self.add_menu_query.pop();
                    }
                    c if c.is_control() => {}
                    c => self.add_menu_query.push(c),
                }
            }
        }
        // G：搜索词变化 → 滚动归零。否则过滤后只剩两项却停在旧偏移上，
        // 面板里看着像"空列表"（用户会以为组件丢了）。
        if self.add_menu_query != query_before {
            self.add_menu_scroll = 0.0;
        }

        // 分组标题（非交互，仅展示分类）。
        ui.fb.set_clip(menu.panel);
        for h in &menu.headers {
            if h.rect.bottom() < menu.panel.y || h.rect.y > menu.panel.bottom() {
                continue;
            }
            ui.text(
                h.rect.x + 8.0,
                h.rect.y + (h.rect.h - 11.0) * 0.5 - 1.0,
                &h.label,
                10.0,
                TEXT_FAINT,
            );
        }

        let mut rects = Vec::new();
        // G（2026-12-14）：滚动后行会超出面板 —— 必须裁到面板内，
        // 否则会画到面板外面糊在检查器/视口上（旧实现完全没有裁剪）。
        ui.fb.set_clip(menu.panel);
        for item in &menu.items {
            // 完全在面板外的行直接跳过（滚动到看不见的部分）。
            if item.rect.bottom() < menu.panel.y || item.rect.y > menu.panel.bottom() {
                continue;
            }
            let hover = !blocked
                && item.rect.contains(ui.input.mouse)
                && menu.panel.contains(ui.input.mouse);
            ui.fb.rounded_rect(
                item.rect,
                RADIUS_SM,
                if !item.enabled {
                    BG_PANEL_HEAD
                } else if hover {
                    BG_HOVER
                } else {
                    BG_INPUT
                },
            );
            let text_color = if item.enabled { TEXT_DIM } else { TEXT_FAINT };
            ui.text(
                item.rect.x + 8.0,
                item.rect.y + (item.rect.h - 12.0) * 0.5 - 1.0,
                &item.label,
                12.0,
                text_color,
            );
            if let Some(reason) = &item.disabled_reason {
                ui.text_ellipsis(
                    item.rect.x + 70.0,
                    item.rect.y + (item.rect.h - 11.0) * 0.5 - 1.0,
                    (item.rect.w - 78.0).max(20.0),
                    reason,
                    10.0,
                    TEXT_FAINT,
                );
            }
            rects.push((item.label.clone(), item.rect));
        }
        ui.fb.reset_clip();

        if !blocked && ui.input.mouse_pressed[0] {
            if let Some(kind) = hit_add_menu(&menu, ui.input.mouse) {
                eprintln!("[entity-ui] add menu item clicked: {kind:?}");
                if let Some(id) = self.entity_selection {
                    self.entity_execute(
                        stamp,
                        EntityCommand::AddComponent { entity: id, kind },
                    );
                    if kind == ComponentKind::Physics {
                        self.save_entity_scene(stamp);
                    }
                    self.entity_add_open = false;
                    self.add_menu_query.clear();
                }
            } else if !menu.anchor.contains(ui.input.mouse)
                && !menu.panel.contains(ui.input.mouse)
            {
                eprintln!("[entity-ui] add menu closed by outside click");
                self.entity_add_open = false;
            }
        }

        self.emit_entity_hits(
            "add_menu",
            &format!("open=true selected={:?}", self.entity_selection),
            &rects
                .iter()
                .map(|(n, r)| (n.as_str(), *r))
                .collect::<Vec<_>>(),
        );
    }

    // ── 相机 3D 视锥（Unity Scene 视图口径） ─────────────────────────────────

    /// 选中相机时画 3D 视锥线框：近/远平面矩形 + 四角连线（12 条边）。
    ///
    /// 相机组件参数（fov/near/far）取实体上的 `CameraComp`；位姿取
    /// [`EntityWorld::world_transform`]（**含父链**位置/yaw），因此相机挂在父节点上
    /// 也能画对。投影用当前 Editor 视口相机（与 gizmo 同一套 `project_point`）。
    /// 每帧把结果写进 `camera_frustum_drawn / camera_frustum_reason`，
    /// 由证据 JSON 输出，便于诊断「图标层关 / 实体 invisible / 无相机组件」。
    fn draw_camera_frustum(&mut self, ui: &mut Ui, vp: Rect) {
        self.camera_frustum_drawn = false;
        self.camera_frustum_reason = "no-selection".to_string();
        let Some(view) = self.last_camera.clone() else {
            self.camera_frustum_reason = "no-view-camera".to_string();
            return;
        };
        let corners = {
            let Some(model) = self.entity_model.as_ref() else {
                self.camera_frustum_reason = "no-entity-model".to_string();
                return;
            };
            let Some(id) = self.entity_selection else {
                return;
            };
            let Some(e) = model.world.get(id) else {
                self.camera_frustum_reason = "entity-missing".to_string();
                return;
            };
            if !e.visible || !e.active {
                self.camera_frustum_reason = "entity-invisible".to_string();
                return;
            }
            let Some(cam) = e.cameras.iter().find(|c| c.enabled).or_else(|| e.cameras.first())
            else {
                self.camera_frustum_reason = "no-camera-component".to_string();
                return;
            };
            let Some((pos, yaw, _scale)) = model.world.world_transform(id) else {
                self.camera_frustum_reason = "no-world-transform".to_string();
                return;
            };
            let aspect = if vp.h > 1.0 { vp.w / vp.h } else { 16.0 / 9.0 };
            (
                camera_frustum_corners(cam.fov_y, cam.near, cam.far, aspect, pos, yaw),
                cam.far,
            )
        };
        let (corners, far) = corners;
        let eye = [view.eye.x, view.eye.y, view.eye.z];
        let target = [view.target.x, view.target.y, view.target.z];
        let up = [0.0f32, 1.0, 0.0];
        let vp4 = [vp.x, vp.y, vp.w, vp.h];
        let mut projected: [Option<[f32; 2]>; 8] = [None; 8];
        for (i, p) in corners.iter().enumerate() {
            projected[i] = gizmo_project_point(eye, target, up, view.fov_y, vp4, *p);
        }
        // 近平面 4 边 / 远平面 4 边 / 四角连线 4 条。
        let edges = [
            (0usize, 1usize),
            (1, 2),
            (2, 3),
            (3, 0),
            (4, 5),
            (5, 6),
            (6, 7),
            (7, 4),
            (0, 4),
            (1, 5),
            (2, 6),
            (3, 7),
        ];
        let mut drawn = 0usize;
        for (i, (a, b)) in edges.iter().enumerate() {
            if let (Some(pa), Some(pb)) = (projected[*a], projected[*b]) {
                let col = if i < 4 { ACCENT } else { INFO };
                ui.fb.line(
                    Vec2::new(pa[0], pa[1]),
                    Vec2::new(pb[0], pb[1]),
                    col,
                );
                drawn += 1;
            }
        }
        for p in projected.iter().flatten() {
            ui.fb.circle(Vec2::new(p[0], p[1]), 1.6, ACCENT);
        }
        if drawn == 0 {
            self.camera_frustum_reason = "projection-failed".to_string();
        } else {
            self.camera_frustum_drawn = true;
            self.camera_frustum_reason = format!("ok edges={drawn} far={far:.1}");
        }
    }

    // ── 右键上下文菜单（Unity 语义：Hierarchy / Project 共用） ────────────────

    /// 打开 Hierarchy 右键菜单：空白处 = `Create` 子菜单；实体行 = 实体操作。
    ///
    /// 口径与 Unity 一致：右键实体行会先选中它（不在选中集合里时替换选择），
    /// 所有可执行项都落到 [`EntityCommand`]（可撤销），菜单里不放假按钮。
    fn open_hierarchy_ctx(&mut self, at: Vec2, target: Option<EntityId>) {
        let (scope, items) = match target {
            None => (
                CtxScope::HierarchyBlank,
                vec![
                    CtxItem::new("新建空对象", "create_empty"),
                    CtxItem::sub("3D 对象", "", vec![CtxItem::new("立方体", "create_cube")]),
                    CtxItem::new("相机", "create_camera"),
                    CtxItem::sub(
                        "灯光",
                        "",
                        vec![CtxItem::new("平行光", "create_light")],
                    ),
                    CtxItem::new("地形", "create_terrain"),
                    CtxItem::new("体积云", "create_cloud"),
                    CtxItem::sub("UI", "", vec![CtxItem::new("画布", "create_canvas")]),
                ],
            ),
            Some(id) => (
                CtxScope::HierarchyEntity(id),
                vec![
                    CtxItem::new("新建子对象", "create_empty_child"),
                    CtxItem::new("另存为预制体…", "save_prefab"),
                    CtxItem::sep(),
                    CtxItem::new("重命名", "rename"),
                    CtxItem::new("复制", "duplicate"),
                    CtxItem::sep(),
                    CtxItem::new("删除", "delete"),
                ],
            ),
        };
        self.ctx_menu = Some(CtxMenu {
            scope,
            anchor: at,
            items,
            panel: Rect::new(at.x, at.y, 0.0, 0.0),
            open_sub: None,
            sub_panel: Rect::new(at.x, at.y, 0.0, 0.0),
            opened_frame: self.frame_count,
        });
    }

    /// 执行一条右键菜单动作。`scope` 决定“对谁做”。
    fn ctx_exec(&mut self, stamp: &str, action: &'static str, scope: CtxScope) {
        match action {
            "create_empty" => self.create_object(stamp, "GameObject", None, &[]),
            "create_cube" => {
                self.create_object(stamp, "Cube", None, &[crate::component::ComponentKind::Mesh])
            }
            "create_camera" => self.create_object(
                stamp,
                "Camera",
                None,
                &[crate::component::ComponentKind::Camera],
            ),
            "create_light" => self.create_object(
                stamp,
                "Directional Light",
                None,
                &[crate::component::ComponentKind::Light],
            ),
            "create_terrain" => self.create_object(
                stamp,
                "Terrain",
                None,
                &[crate::component::ComponentKind::Terrain],
            ),
            "create_cloud" => self.create_object(
                stamp,
                "Volume Cloud",
                None,
                &[crate::component::ComponentKind::VolumeCloud],
            ),
            "create_canvas" => self.create_object(
                stamp,
                "Canvas",
                None,
                &[crate::component::ComponentKind::Ui],
            ),
            "create_empty_child" => {
                if let CtxScope::HierarchyEntity(parent) = scope {
                    self.create_object(stamp, "GameObject", Some(parent), &[]);
                }
            }
            // J（3D 收口）：实体右键「另存为预制体…」→ 命名框 → prefabs/<name>.bscene。
            "save_prefab" => {
                if let CtxScope::HierarchyEntity(id) = scope {
                    self.project_dialog_open(ProjectDialogKind::NewPrefab(id));
                }
            }
            "rename" => {
                if let CtxScope::HierarchyEntity(id) = scope {
                    let name = self
                        .entity_model
                        .as_ref()
                        .and_then(|m| m.world.get(id))
                        .map(|e| e.name.clone())
                        .unwrap_or_default();
                    // 复用检查器的就地重命名草稿：Enter 提交 → RenameEntity（可撤销）。
                    self.inspector_rename = Some(RenameDraft::begin(id, &name));
                    self.select_entity_id(id);
                }
            }
            "duplicate" => {
                if let CtxScope::HierarchyEntity(id) = scope {
                    let cmd = EntityCommand::DuplicateEntities {
                        entities: vec![id],
                    };
                    self.entity_execute(stamp, cmd);
                }
            }
            "delete" => {
                if let CtxScope::HierarchyEntity(id) = scope {
                    self.entity_execute(stamp, EntityCommand::DeleteEntity { entity: id });
                }
            }
            "proj_new_folder" => self.project_dialog_open(ProjectDialogKind::NewFolder),
            "proj_new_cs" => {
                self.project_dialog_open(ProjectDialogKind::NewScript(ScriptKind::CSharp))
            }
            "proj_new_becf" => {
                self.project_dialog_open(ProjectDialogKind::NewScript(ScriptKind::Becf))
            }
            "proj_new_lua" => {
                self.project_dialog_open(ProjectDialogKind::NewScript(ScriptKind::Lua))
            }
            "proj_new_py" => {
                self.project_dialog_open(ProjectDialogKind::NewScript(ScriptKind::Python))
            }
            "proj_rename" => {
                if self.project_sel.is_some() {
                    self.project_dialog_open(ProjectDialogKind::Rename);
                }
            }
            "proj_delete" => {
                if self.project_sel.is_some() {
                    self.project_dialog_open(ProjectDialogKind::Delete);
                }
            }
            // J：Project 面板里对预制体资产右键 → 实例化到场景（根级）。
            "proj_instantiate_prefab" => {
                if let Some(rel) = self.project_sel.clone() {
                    let pos = self.camera_ground_point(8.0);
                    self.instantiate_prefab_asset(stamp, &rel, None, Some(pos));
                }
            }
            "proj_reimport" => {
                // 脚本没有导入清单（Unity 里 .cs 也是直接吃源码），这里对应资产的“重新扫描”。
                self.refresh_project_db();
                let rel = self.project_sel.clone().unwrap_or_default();
                self.log(stamp, LogLevel::Ok, &format!("[project] Reimport（重扫资产库）{rel}"));
            }
            "proj_reveal" | "proj_reveal_root" => {
                if let Some(root) = self.project_root.clone() {
                    let target = if action == "proj_reveal" {
                        self.project_sel
                            .as_deref()
                            .map(|rel| root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR)))
                            .unwrap_or_else(|| root.clone())
                    } else {
                        root.clone()
                    };
                    self.project_reveal(&target);
                }
            }
            "proj_import" => self.project_import_from_folder(stamp),
            // 2D 收口（2026-12-14）：单/多文件导入（原生对话框）与拖拽共用落盘路径。
            "proj_import_files" => self.project_import_files_dialog(stamp),
            // 2D 收口：右键 png → 一步变 Sprite 实体（实体 + Sprite 组件 + texture/PPU）。
            "proj_new_sprite" => {
                if let Some(rel) = self.project_sel.clone() {
                    self.create_sprite_from_texture(stamp, &rel);
                }
            }
            // 2D 收口：场景菜单「新建场景…」。
            "new_scene" => self.project_dialog_open(ProjectDialogKind::NewScene),
            _ => {}
        }
        self.ctx_menu = None;
    }

    /// 统一的对象创建入口（Unity `GameObject > Create`）：一条 CreateEntity，
    /// 随后按顺序挂组件；每步都是一条可撤销命令，与底部旧按钮的行为一致。
    fn create_object(
        &mut self,
        stamp: &str,
        name: &str,
        parent: Option<EntityId>,
        kinds: &[crate::component::ComponentKind],
    ) {
        let create = EntityCommand::CreateEntity {
            name: name.to_string(),
            parent,
        };
        let desc = create.description();
        let res = self
            .entity_model
            .as_mut()
            .map(|model| self.entity_history.execute(model, create));
        let Some(Ok(())) = res else {
            if let Some(Err(e)) = res {
                let message = format!("[entity-ui] command failed: {desc}: {e}");
                eprintln!("{message}");
                self.log(stamp, LogLevel::Error, &message);
                self.pick_hint = Some(e);
            }
            return;
        };
        let Some(id) = self.entity_model.as_ref().and_then(|m| m.last_created) else {
            self.log(
                stamp,
                LogLevel::Error,
                "[entity-ui] 创建成功但未回传实体 id",
            );
            return;
        };
        self.log(stamp, LogLevel::Ok, &format!("[entity-ui] command ok: {desc}"));
        for kind in kinds {
            let cmd = EntityCommand::AddComponent {
                entity: id,
                kind: *kind,
            };
            let d = cmd.description();
            let r = self
                .entity_model
                .as_mut()
                .map(|model| self.entity_history.execute(model, cmd));
            match r {
                Some(Ok(())) => self.log(stamp, LogLevel::Ok, &format!("[entity-ui] command ok: {d}")),
                Some(Err(e)) => {
                    let message = format!("[entity-ui] command failed: {d}: {e}");
                    eprintln!("{message}");
                    self.log(stamp, LogLevel::Error, &message);
                    self.pick_hint = Some(e);
                }
                None => {}
            }
        }
        self.select_entity_id(id);
    }

    /// 绘制并处理右键菜单（与 Unity 一致：左键点条目执行、点子菜单展开、点外部关闭）。
    ///
    /// 绘制在 `draw_chrome` 的最上层（在顶部菜单下拉之后、悬停说明之前），
    /// 因此不会被面板裁掉，也不会被底部内容覆盖。
    fn draw_ctx_menu(&mut self, ui: &mut Ui, stamp: &str, screen: Rect) {
        let Some(menu) = self.ctx_menu.clone() else {
            return;
        };
        const ROW_H: f32 = 22.0;
        const SEP_H: f32 = 9.0;

        // 主菜单尺寸：宽度按最长标签（子菜单留箭头位），高度按项数。
        let mut w = 132.0_f32;
        for it in &menu.items {
            let extra = if it.children.is_empty() { 28.0 } else { 48.0 };
            w = w.max(ui.text_w(&it.label, 12.0) + extra);
        }
        let w = w.min(320.0);
        let mut h = 8.0_f32;
        for it in &menu.items {
            h += if it.is_sep() { SEP_H } else { ROW_H };
        }
        let x = menu
            .anchor
            .x
            .min(screen.right() - w - 6.0)
            .max(screen.x + 6.0);
        let y = menu
            .anchor
            .y
            .min(screen.bottom() - h - 6.0)
            .max(screen.y + 6.0);
        let panel = Rect::new(x, y, w, h);

        // 行矩形与悬停项。
        let mut rows: Vec<Rect> = Vec::with_capacity(menu.items.len());
        let mut ry = y + 4.0;
        for it in &menu.items {
            let rh = if it.is_sep() { SEP_H } else { ROW_H };
            rows.push(Rect::new(x, ry, w, rh));
            ry += rh;
        }
        let mut hover: Option<usize> = None;
        for (i, it) in menu.items.iter().enumerate() {
            if !it.is_sep() && rows[i].contains(ui.input.mouse) {
                hover = Some(i);
            }
        }

        // 子菜单：鼠标悬停父项即展开；移到子面板内保持展开（避免每帧闪）。
        let mut open_sub = menu.open_sub;
        if let Some(i) = hover {
            open_sub = if menu.items[i].children.is_empty() {
                None
            } else {
                Some(i)
            };
        } else if open_sub.is_some() && menu.sub_panel.contains(ui.input.mouse) {
            // 保持
        }
        let sub_layout = open_sub.and_then(|i| {
            let it = menu.items.get(i)?;
            if it.children.is_empty() {
                return None;
            }
            let mut sw = 120.0_f32;
            for c in &it.children {
                sw = sw.max(ui.text_w(&c.label, 12.0) + 30.0);
            }
            let sw = sw.min(300.0);
            let mut sh = 8.0_f32;
            for c in &it.children {
                sh += if c.is_sep() { SEP_H } else { ROW_H };
            }
            let mut sx = panel.right() - 2.0;
            if sx + sw > screen.right() - 4.0 {
                sx = (panel.x - sw + 2.0).max(screen.x + 4.0);
            }
            let sy = rows[i].y.min(screen.bottom() - sh - 6.0).max(screen.y + 6.0);
            let sp = Rect::new(sx, sy, sw, sh);
            let mut srows = Vec::with_capacity(it.children.len());
            let mut cy = sy + 4.0;
            for c in &it.children {
                let ch = if c.is_sep() { SEP_H } else { ROW_H };
                srows.push(Rect::new(sx, cy, sw, ch));
                cy += ch;
            }
            Some((i, sp, srows))
        });

        // ---- 命中处理 ----
        let mut exec: Option<&'static str> = None;
        let mut close = false;
        let pressed = ui.input.mouse_pressed[0] || ui.input.mouse_pressed[1];
        if pressed {
            let mut handled = false;
            if let Some((si, sp, srows)) = &sub_layout {
                if sp.contains(ui.input.mouse) {
                    handled = true;
                    for (ci, c) in menu.items[*si].children.iter().enumerate() {
                        if srows[ci].contains(ui.input.mouse) && c.enabled && !c.is_sep() {
                            exec = Some(c.action);
                        }
                    }
                }
            }
            if !handled {
                if panel.contains(ui.input.mouse) {
                    if let Some(i) = hover {
                        let it = &menu.items[i];
                        if it.enabled && !it.children.is_empty() {
                            open_sub = Some(i);
                        } else if it.enabled {
                            exec = Some(it.action);
                        }
                    }
                } else {
                    close = true;
                }
            }
        }

        // ---- 绘制 ----
        ui.begin_overlay();
        ui.fb.rect_a(panel, BG_PANEL, 250);
        ui.fb.round_outline(panel, RADIUS_SM, 1.0, BORDER_STRONG);
        for (i, it) in menu.items.iter().enumerate() {
            let r = rows[i];
            if it.is_sep() {
                ui.fb.rect_xywh(r.x + 8.0, r.center().y, r.w - 16.0, 1.0, BORDER);
                continue;
            }
            let on = hover == Some(i);
            if on {
                ui.fb.rect_a(Rect::new(r.x + 2.0, r.y, r.w - 4.0, r.h), ACCENT, 40);
            }
            let col = if it.enabled {
                if on {
                    TEXT
                } else {
                    TEXT_DIM
                }
            } else {
                TEXT_FAINT
            };
            ui.text(r.x + 10.0, r.y + (r.h - 12.0) * 0.5 - 1.0, &it.label, 12.0, col);
            if !it.children.is_empty() {
                ui.text_right(r.right() - 10.0, r.y + (r.h - 12.0) * 0.5 - 1.0, "›", 12.0, col);
            }
        }
        if let Some((si, sp, srows)) = &sub_layout {
            ui.fb.rect_a(*sp, BG_PANEL, 250);
            ui.fb.round_outline(*sp, RADIUS_SM, 1.0, BORDER_STRONG);
            for (ci, c) in menu.items[*si].children.iter().enumerate() {
                let r = srows[ci];
                if c.is_sep() {
                    ui.fb.rect_xywh(r.x + 8.0, r.center().y, r.w - 16.0, 1.0, BORDER);
                    continue;
                }
                let on = r.contains(ui.input.mouse);
                if on {
                    ui.fb.rect_a(Rect::new(r.x + 2.0, r.y, r.w - 4.0, r.h), ACCENT, 40);
                }
                let col = if c.enabled {
                    if on {
                        TEXT
                    } else {
                        TEXT_DIM
                    }
                } else {
                    TEXT_FAINT
                };
                ui.text(r.x + 10.0, r.y + (r.h - 12.0) * 0.5 - 1.0, &c.label, 12.0, col);
            }
        }
        ui.end_overlay();

        // ---- 状态收尾 ----
        if let Some(action) = exec {
            let scope = menu.scope;
            self.ctx_exec(stamp, action, scope);
            return;
        }
        if close && self.frame_count != menu.opened_frame {
            self.ctx_menu = None;
            return;
        }
        if let Some(m) = self.ctx_menu.as_mut() {
            m.panel = panel;
            m.open_sub = open_sub;
            if let Some((_, sp, _)) = &sub_layout {
                m.sub_panel = *sp;
            }
        }
    }

    /// 前半：背景、顶栏、工具栏、面板、状态栏
    pub fn draw_chrome(
        &mut self,
        ui: &mut Ui,
        game: &mut dyn Game,
        l: &Layout,
        playing: bool,
        paused: bool,
        fps: f32,
        _scene_3d: bool,
        phase: ChromePhase,
    ) -> Actions {
        let mut act = Actions::default();
        // 本帧需要在最上层绘制的悬停说明（锚点矩形 + 文案）。
        let mut hover_tips: Vec<(Rect, &'static str)> = Vec::new();
        let w = l.top.w;
        let h = l.status.bottom();
        let gpu_chrome = editor_gpu_chrome_enabled(ui);
        // CPU 软渲染路径分两阶段：世界渲染前只清屏/画背景（BackgroundOnly），
        // 视口叠加层之后再画输入+面板（PanelsOnly），保证 chrome 最后绘制、
        // 面板能盖住任何越界 gizmo。PanelsOnly 跳过清屏，避免擦掉已渲染的世界。
        if phase != ChromePhase::PanelsOnly {
            // 新帧序中 game.update 会把 clip 留在中心视口；chrome 必须先恢复全屏
            // 裁剪，否则顶栏/侧栏/底部会被中心矩形裁掉。
            ui.fb.reset_clip();
            if gpu_chrome {
                // 中心视口必须保持透明；只补中心外的顶栏/侧栏/底部/间隙底色。
                draw_chrome_background(ui, l, w, h);
            } else {
                ui.fb.clear(BG_DEEP);
            }
        }
        if phase == ChromePhase::BackgroundOnly {
            // 仅清屏/背景；输入处理与面板绘制延后到视口叠加层之后。
            return act;
        }

        // 面板（如渲染后端切换）产生的日志在这里进编辑器控制台。
        // 面板在本帧稍后才 draw，因此点击产生的日志下一帧显示，延迟约一帧。
        let elapsed = self.started_at.elapsed().as_secs();
        let stamp = format!("{:02}:{:02}", elapsed / 60, elapsed % 60);
        // 验收自动化钩子：仅在显式设置环境变量时触发，正常人工操作不受影响。
        if let Some(delay) = self.auto_play_after {
            if !playing && !self.auto_play_requested && elapsed as f32 >= delay {
                self.auto_play_requested = true;
                // 走 Unity 语义的 Play（快照 + 切态），不是旧的 toggle_play 全屏运行。
                self.enter_play(&stamp);
            }
        }
        if playing {
            if let Some(delay) = self.auto_stop_after_play {
                if !self.auto_stop_requested && self.play_elapsed >= delay {
                    self.auto_stop_requested = true;
                    self.stop_play(&stamp);
                    act.stop_play = true;
                }
            }
            // 验收钩子：Play 中按"暂停"（`BECF_EDITOR_AUTO_PAUSE_AFTER_PLAY_MS`），
            // 之后按 `BECF_EDITOR_AUTO_STEP_FRAMES` 逐帧单步（每步间隔 400ms，方便抓帧）。
            if let Some(delay) = self.auto_pause_after_play {
                if !self.auto_pause_requested && self.play_elapsed >= delay {
                    self.auto_pause_requested = true;
                    self.set_play_paused(true);
                    self.auto_step_remaining = self.auto_step_frames;
                    self.auto_step_next = Some(std::time::Instant::now());
                    self.log(
                        &stamp,
                        LogLevel::Info,
                        &format!(
                            "验收钩子：已在 t={:.2}s 自动暂停（自动单步 {} 帧）",
                            self.play_elapsed, self.auto_step_frames
                        ),
                    );
                }
            }
            if self.play_paused && self.auto_step_remaining > 0 {
                let now = std::time::Instant::now();
                if self.auto_step_next.map(|t| now >= t).unwrap_or(true) {
                    if self.request_play_step() {
                        self.auto_step_remaining -= 1;
                        self.auto_step_next =
                            Some(now + std::time::Duration::from_millis(400));
                    }
                }
            }
        }
        for entry in CapabilityPanel::drain_logs() {
            let level = match entry.level {
                crate::panel::PanelLogLevel::Info => LogLevel::Info,
                crate::panel::PanelLogLevel::Ok => LogLevel::Ok,
                crate::panel::PanelLogLevel::Warn => LogLevel::Warn,
                crate::panel::PanelLogLevel::Error => LogLevel::Error,
            };
            self.log(&stamp, level, &entry.text);
        }

        // 宿主阻塞错误（如脚本绑定校验失败）：进入运行前弹错误面板。
        let host_errors = game.editor_errors();
        if !host_errors.is_empty() {
            if self.error_modal.as_ref() != Some(&host_errors) {
                self.error_modal = Some(host_errors);
                self.error_ack = false;
                self.error_scroll = 0.0;
            }
        } else if self.error_modal.is_some() {
            self.error_modal = None;
            self.error_ack = false;
            self.error_scroll = 0.0;
        }
        if self.error_ack && self.error_modal.is_some() {
            // 用户已确认但错误仍在：本帧不再拦截，下帧错误集合变化时重新弹出。
        }

        // Esc：依次关闭 教程 / 关于 / 错误 / 菜单 / 能力面板（G-UI 键盘返回）。
        if ui.input.just_pressed(Key::Escape) {
            if self.guide_panel.is_some() {
                // 教程面板是最上层模态：关掉它并把键盘焦点还给编辑器（否则
                // `editor_text_focused` 一直为真，视口 WASD 会被吞掉）。
                self.guide_panel = None;
                self.set_editor_text_focused(false);
            } else if self.ctx_menu.is_some() {
                self.ctx_menu = None;
            } else if self.about_open {
                self.about_open = false;
            } else if self.error_modal.is_some() {
                self.error_modal = None;
                self.error_ack = true;
                self.error_scroll = 0.0;
            } else if self.menu_open.is_some() {
                self.menu_open = None;
            } else if self.cap_panel.open {
                self.cap_panel.open = false;
            } else if self.mode.is_playing() {
                // P0（2026-12-14）：Play 中 Esc **只释放鼠标捕获**（Unity 同义）。
                // 不 stop_play、不 reset、不切标签；浮层/菜单优先于它（上面的分支）。
                self.release_play_cursor(&stamp);
            }
        }

        // 错误/关于模态打开时，把模态阻断标志置上，使其余 ui.hit 控件也不响应。
        if self.error_modal.is_some()
            || self.about_open
            || self.tex_preview.is_some()
            || self.guide_panel.is_some()
        {
            ui.st.modal_blocking = true;
        }

        // 面板分隔条命中区位于 4px 间隙内，避免遮挡标签和按钮。
        let left_handle = Rect::new(l.left.right(), l.left.y, GAP, l.left.h);
        let right_handle = Rect::new(l.right.x - GAP, l.right.y, GAP, l.right.h);
        let bottom_handle = Rect::new(l.bottom.x, l.bottom.y - GAP, l.bottom.w, GAP);

        // 模态（能力面板/错误/关于/教程）打开时，编辑器鼠标控件不响应。
        // 顶部菜单展开也算"模态"：否则点菜单项那一下会**穿透**到下面的工具条/面板
        // （实测：帮助→教程 的点击同时按到了工具条「能力」按钮，教程面板被盖住）。
        let mut mouse_blocked = ui.st.modal_blocking
            || self.error_modal.is_some()
            || self.about_open
            || self.guide_panel.is_some()
            || self.ctx_menu.is_some()
            || self.project_dialog.is_some()
            || self.script_edit.is_some()
            || self.menu_open.is_some();

        // Project 资产拖放生命周期（按下候选/移动阈值/松开投放），在各面板绘制前推进。
        self.update_project_drag(ui, &stamp, mouse_blocked);

        if std::env::var_os("BECF_DEBUG_INPUT").is_some() && ui.input.mouse_pressed[0] {
            eprintln!(
                "[editor-drag-debug] pressed mouse=({:.1},{:.1}) left_handle=({:.1},{:.1},{:.1},{:.1}) contains={} blocked={} menu={:?}",
                ui.input.mouse.x,
                ui.input.mouse.y,
                left_handle.x,
                left_handle.y,
                left_handle.w,
                left_handle.h,
                left_handle.contains(ui.input.mouse),
                mouse_blocked,
                self.menu_open
            );
        }

        if !mouse_blocked && self.menu_open.is_none() && ui.input.mouse_pressed[0] {
            if left_handle.contains(ui.input.mouse) {
                self.panel_drag.begin(PanelDrag::Left);
            } else if right_handle.contains(ui.input.mouse) {
                self.panel_drag.begin(PanelDrag::Right);
            } else if bottom_handle.contains(ui.input.mouse) {
                self.panel_drag.begin(PanelDrag::Bottom);
            }
        }

        if self.panel_drag.active.is_some() && !ui.input.mouse_down[0] {
            self.panel_drag.end();
        }

        if let Some(drag) = self.panel_drag.active {
            if ui.input.mouse_down[0] {
                let next = dragged_panel_size(
                    drag,
                    ui.input.mouse,
                    w,
                    h,
                    l.left.w,
                    l.right.w,
                );
                match drag {
                    PanelDrag::Left => self.panel_sizes.left_w = Some(next),
                    PanelDrag::Right => self.panel_sizes.right_w = Some(next),
                    PanelDrag::Bottom => self.panel_sizes.bottom_h = Some(next),
                }
                if std::env::var_os("BECF_DEBUG_INPUT").is_some() {
                    eprintln!(
                        "[editor-drag-debug] update drag={drag:?} mouse=({:.1},{:.1}) next={next:.1}",
                        ui.input.mouse.x,
                        ui.input.mouse.y
                    );
                }
            }
            // 拖拽期间阻断面板按钮和视口拾取，避免一次拖动误点控件。
            mouse_blocked = true;
            ui.st.modal_blocking = true;
        }

        // ---- 视口交互：滚轮缩放 / 中右键拖拽 / 左键拾取 ----
        let vp = l.center;
        self.last_viewport = Some(vp);
        // Edit 态相机证据一律取编辑器相机（宿主 empty 时 `editor_camera()` 为 None，
        // 用宿主会把 gizmo 证据写成 no_camera）。
        self.last_camera = self.editor_camera_descriptor();
        if self.gizmo_drag.is_some() {
            if ui.input.mouse_down[0] {
                // P0-6：碰撞体手柄默认吸附（工具栏“吸附”开启时），Ctrl 按住临时脱离；
                // 与 transform gizmo「Ctrl 按住才吸附」的方向相反，这是按碰撞体拖拽
                // 的明确口径实现的（默认网格吸附，Ctrl 自由拖）。
                let is_collider = self
                    .gizmo_drag
                    .as_ref()
                    .map_or(false, |d| d.collider.is_some());
                let snap = if is_collider {
                    if ui.input.is_down(Key::Ctrl) || !self.snap {
                        None
                    } else {
                        Some(crate::collider_gizmo::HANDLE_SNAP_STEP)
                    }
                } else if ui.input.is_down(Key::Ctrl) {
                    // Ctrl 按住时按模式吸附：平移 0.25 / 旋转 15° / 缩放 0.05。
                    let snap_step = self.gizmo_drag.as_ref().map(|d| match d.mode {
                        GizmoMode::Translate => 0.25,
                        GizmoMode::Rotate => 15.0,
                        GizmoMode::Scale => 0.05,
                    });
                    snap_step
                } else {
                    None
                };
                self.update_gizmo_drag(game, ui.input.mouse, snap);
            } else {
                self.end_gizmo_drag(game, &stamp);
            }
        }
        let vp_blocked = mouse_blocked || self.menu_open.is_some();
        // P0（2026-12-14）：标签条**先吃点击**。Scene/Game 标签在上面的 chrome 里已经
        // 处理过，这里必须短路，否则同一次按下会继续走进视口拾取 → 状态栏报
        // 「未命中场景实体」（现象 2 的另一半）。
        let on_tab_strip = self
            .viewport_tab_strip
            .map(|r| r.contains(ui.input.mouse))
            .unwrap_or(false);
        // Game 视图 = 游戏的画面，不是编辑器画布：不做 gizmo/拾取/框选（Unity 同义）。
        let game_tab = self.is_game_tab();
        // P0：Esc 释放过鼠标之后，在 Game 视图里点一下重新捕获（Unity 同义）。
        if game_tab
            && self.is_playing()
            && ui.input.mouse_pressed[0]
            && !on_tab_strip
            && vp.contains(ui.input.mouse)
        {
            self.regrab_play_cursor();
        }
        if !vp_blocked && !on_tab_strip && !game_tab && vp.contains(ui.input.mouse) {
            // 3D 自由相机：滚轮 dolly、右键视角、Alt+中键平移都由
            // EditorCamController（app 帧首 update_editor_camera）处理；
            // 旧 ViewportCam 拖拽只服务 2D 网格与叠加层读数。
            if !self.mode_3d {
                if ui.input.wheel != 0.0 {
                    self.viewport.wheel(ui.input.wheel);
                }
                for btn in [1u8, 2u8] {
                    if ui.input.mouse_pressed[btn as usize] {
                        self.viewport.begin_drag(btn, ui.input.mouse);
                    }
                    if self.viewport.drag_button == Some(btn) {
                        if ui.input.mouse_down[btn as usize] {
                            let d = ui.input.mouse_delta;
                            self.viewport
                                .drag(ui.input.mouse, d.x, d.y, self.mode_3d);
                        } else {
                            self.viewport.end_drag();
                        }
                    }
                }
            }
            // Alt+左键是绕 pivot 轨道，不能同时触发 gizmo/拾取。
            if ui.input.mouse_pressed[0] && !self.editor_alt_held {
                // B21：实体场景模式下，gizmo 轴优先；否则直接从场景文件世界拾取。
                // P0-D：双击 = 选中 + 聚焦，判定放在**按下**这一刻——
                // 第二下若压在 gizmo 轴上会被当成拖拽起点，放在松手判定就会漏（Unity 同义：
                // 双击不拖拽）。命中双击则整段按下降级为“选中并聚焦”，不进拖拽/框选。
                let mut dbl_handled = false;
                if self.entity_model.is_some() && !self.is_playing() {
                    if let Some(id) = self.pick_at_cursor(game, vp, ui.input.mouse) {
                        if self.is_double_click(1, id) {
                            self.apply_click_selection(
                                Some(id),
                                ui.input.is_down(Key::Shift),
                                ui.input.is_down(Key::Ctrl),
                            );
                            self.frame_entity(id);
                            self.pick_hint = Some("双击聚焦当前对象（Frame Selected）".to_string());
                            dbl_handled = true;
                        }
                    }
                }
                if dbl_handled {
                    self.marquee_anchor = None;
                    self.marquee_rect = None;
                } else if self.begin_gizmo_drag(game, vp, ui.input.mouse) {
                    self.pick_hint = Some("正在沿选中轴拖拽；松手写回场景".to_string());
                } else if self.begin_collider_drag(ui.input.mouse) {
                    self.pick_hint = Some(
                        "正在拖拽 Collider2D 手柄：边改尺寸（对边固定）、中心改偏移；Ctrl 临时脱离吸附"
                            .to_string(),
                    );
                } else if self.entity_model.is_some() && !self.is_playing() {
                    // Unity 语义：左键按下先记框选起点；命中判定延迟到松手——
                    // 阈值（3px）内视为点击射线拾取，超过阈值为矩形框选。
                    self.marquee_anchor = Some(ui.input.mouse);
                    self.marquee_rect = None;
                } else {
                    // 宿主自定义拾取（editor_pick）优先；返回 None 时走引擎通用
                    // 屏幕射线→节点世界 AABB（真 slab 求交，不用最近中心点近似）。
                    let mut picked: Option<usize> = None;
                    let mut miss_hint: Option<String> = None;
                    if let Some(idx) = game.editor_pick(vp, ui.input.mouse) {
                        picked = Some(idx);
                    } else {
                        match pick_node_aabb(game, vp, ui.input.mouse) {
                            AabbPick::Hit { idx, .. } => picked = Some(idx),
                            AabbPick::NoCamera => miss_hint = Some(
                                "视口拾取未接线：宿主未提供编辑器相机（editor_camera）".into(),
                            ),
                            AabbPick::NoAabb => miss_hint = Some(
                                "视口拾取未接线：宿主未提供节点世界 AABB（node_world_aabb）".into(),
                            ),
                            AabbPick::Miss => {
                                miss_hint = Some("未命中任何节点包围盒".into())
                            }
                        }
                    }
                    if let Some(idx) = picked {
                        // model 模式下 idx 是宿主 node 下标，与 EntityId 不同空间；
                        // 真正的选择由点击释放时的 apply_click_selection 落 EntityId，
                        // 这里只保留本地拾取高亮矩形，不污染 legacy sel_hier。
                        if self.entity_model.is_none() {
                            self.sel_hier = idx;
                        }
                        // 高亮框：宿主屏幕矩形优先；否则用相机 + 世界 AABB 八角投影兜底。
                        let rect = game.selection_screen_rect(idx, vp).or_else(|| {
                            let cam = self.editor_camera_descriptor().unwrap_or_else(|| self.editor_cam.descriptor());
                            let (mn, mx) = game.node_world_aabb(idx)?;
                            project_aabb_screen(vp, cam, mn, mx)
                        });
                        self.pick_rect = rect;
                        self.pick_hint = Some(if rect.is_some() {
                            format!("已拾取节点 #{idx}（射线-AABB 命中，包围盒已投影）")
                        } else {
                            format!("已拾取节点 #{idx}（屏幕包围盒待宿主投影）")
                        });
                    } else {
                        self.pick_rect = None;
                        self.pick_hint = miss_hint;
                    }
                }
            }
        }

        // 框选手势收尾：阈值内=点击拾取，超阈值=矩形框选（Shift 追加 / Ctrl 切换）。
        self.update_marquee_selection(game, vp, &ui.input);

        // B21：选中 OBB 与 X/Y/Z 轴 gizmo 改在 draw_overlay（游戏 3D 渲染之后）绘制，
        // 否则在 --capture 非 GPU-chrome 路径下会被世界像素覆盖。

        // ---- 顶栏 ----
        ui.fb.rect_xywh(0.0, 0.0, w, TOPBAR_H, BG_PANEL);
        ui.fb.rounded_rect(Rect::new(10.0, 9.0, 15.0, 15.0), 4.0, ACCENT);
        ui.font.draw(ui.fb, 14.5, 8.0, "b", 13.0, ACCENT_TEXT);
        ui.text(32.0, 9.0, "becf", 14.0, TEXT);
        // F（2026-12-14）：顶栏按**实测文字宽度**排布，不再写死起点。
        // 旧实现：标题从 x=66 无裁剪地画、菜单固定 x=150 —— 项目名一长（
        // 「飞机大战 · gl」）就压到「文件/编辑」上，出现 `g文件Edit编辑` 叠字。
        // 现在：标题可用宽度 = 菜单起点 − 66 − 徽标宽 − 间距，超宽走 ellipsis；
        // 菜单起点 = max(150, 66 + 标题实测宽 + 徽标宽 + 24)，并给右侧帧率区
        // 留 right_reserve 的最小间距（窗口太窄时宁可让标题提前截断）。
        let title_sub = format!("{} · {}", self.project_name, self.project_backend);
        let title_w = ui.text_w(&title_sub, 12.0);
        let mode_label = self.mode.as_str();
        let chip_w = ui.text_w(mode_label, 11.0) + 14.0;
        let menus = ["文件", "编辑", "场景", "运行", "窗口", "帮助"];
        let menu_widths: Vec<f32> = menus.iter().map(|m| ui.text_w(m, 13.0)).collect();
        let layout = topbar_layout(w, title_w, chip_w, &menu_widths, 220.0);
        ui.text_ellipsis(
            layout.title_x,
            10.0,
            layout.title_avail,
            &title_sub,
            12.0,
            TEXT_FAINT,
        );

        // ---- 运行态徽标（Edit / Play，跟随标题实测宽度）----
        {
            let chip = Rect::new(layout.chip_x, 6.0, chip_w, 16.0);
            let (bg, fg) = if self.mode.is_playing() {
                (ACCENT, ACCENT_TEXT)
            } else {
                (BG_HOVER, TEXT_MUTED)
            };
            ui.fb.rounded_rect(chip, 4.0, bg);
            ui.text(chip.x + 7.0, chip.y + 2.0, mode_label, 11.0, fg);
        }

        let mut menu_rects: Vec<(usize, Rect)> = Vec::new();
        for (mi, m) in menus.iter().enumerate() {
            let (left, right) = layout.menu_rects[mi];
            let mr = Rect::new(left, 4.0, right - left, TOPBAR_H - 8.0);
            menu_rects.push((mi, mr));
            let hover = !mouse_blocked && mr.contains(ui.input.mouse);
            let open = self.menu_open == Some(mi);
            if open {
                ui.fb.rounded_rect(Rect::new(mr.x, mr.y, mr.w, mr.h), RADIUS_SM, BG_HOVER);
            }
            ui.text(
                left + 8.0,
                10.0,
                m,
                13.0,
                if open || hover { TEXT } else { TEXT_MUTED },
            );
            if hover && ui.input.mouse_pressed[0] {
                self.menu_open = if open { None } else { Some(mi) };
            }
        }
        // 取证钩子：`BECF_EDITOR_MENU_DEBUG=1` 时打一次菜单矩形，供 AUTO_UI 精确点击
        // （顶栏菜单位置随窗口宽/项目名长度浮动，不能硬编码坐标）。
        if std::env::var_os("BECF_EDITOR_MENU_DEBUG").is_some() && !self.menu_debug_logged {
            self.menu_debug_logged = true;
            for (mi, m) in menus.iter().enumerate() {
                let (l, r) = layout.menu_rects[mi];
                eprintln!(
                    "[editor-menu] i={mi} label={m} x={:.1} w={:.1} cx={:.1} cy=16.0",
                    l,
                    r - l,
                    (l + r) * 0.5
                );
            }
        }

        // 右侧：帧率 / 版本
        ui.text_right(w - 16.0, 10.0, "v0.1.0", 12.0, TEXT_FAINT);
        // 呈现模式自曝：`83 fps (swap)` / `45 fps (softbuffer)`。
        // 诊断实例（BECF_DIRECT_PRESENT=0）一眼可辨，避免把 CPU 回退的低帧率误当成产品状态。
        // 未知（无头/单测）时不追加后缀，保持旧文本。
        let present_label = crate::stall::present_label();
        let fps_txt = if present_label.is_empty() {
            format!("{:.0} fps", fps)
        } else {
            format!("{:.0} fps ({present_label})", fps)
        };
        ui.text_right(w - 68.0, 10.0, &fps_txt, 12.0, TEXT_MUTED);
        ui.fb.circle(Vec2::new(w - 76.0, 16.0), 3.0, OK);

        // render.tex_filter：每帧把能力面板值同步到 GPU 采样器（幂等；变更才重设参数）。
        crate::caps::apply_runtime_overrides(&self.cap_state);
        // render.stats_overlay：中心视口左上角实时统计覆盖层。
        // 能力面板已放行（caps.rs available=true），勾选写 render.stats_overlay.enabled；
        // env BECF_RENDER_STATS=1 仍可强制开。
        let stats_on = {
            let env_on = std::env::var_os("BECF_RENDER_STATS").is_some();
            let cfg_on = self
                .cap_state
                .get("render.stats_overlay", "enabled")
                .and_then(|v| v.as_bool());
            stats_overlay_enabled_for(env_on, cfg_on)
        };
        if stats_on {
            let backend = ui.fb.gpu_kind().unwrap_or("cpu");
            // 第三轮收口：Scene 视图走 GpuSceneRenderer（SceneGl / Ocean）时，整帧场景由
            // 该渲染器自己的 GL 上下文提交，`fb`（gl_fixed 批次）里只有 UI/叠加层，
            // `fb.gpu_draw_calls()`/`fb.gpu_last_stats()` 恒为 0。宿主每帧把
            // `edit_render.gpu_stats` 注入 `scene_gpu_stats`，此处优先读它；
            // 非 GPU 场景路径（CPU/旧通道）仍回退到 fb 计数。
            let fb_stats = ui.fb.gpu_last_stats().map(|s| (s.tris, s.us));
            let (draw_calls, tris, gpu_us) = stats_overlay_pick(
                self.scene_gpu_stats,
                ui.fb.gpu_draw_calls(),
                fb_stats,
            );
            let lines = stats_overlay_lines(fps, backend, draw_calls, tris, gpu_us);
            let ox = l.center.x + 8.0;
            let oy = l.center.y + 8.0;
            let pw = 176.0;
            let ph = lines.len() as f32 * 15.0 + 10.0;
            ui.fb.rect_a(Rect::new(ox - 5.0, oy - 4.0, pw, ph), 0x000000, 150);
            for (i, line) in lines.iter().enumerate() {
                ui.text(ox, oy + i as f32 * 15.0, line, 11.0, TEXT_MUTED);
            }
        }

        ui.fb.rect_xywh(0.0, TOPBAR_H, w, 1.0, BORDER);

        // ---- 工具栏 ----
        ui.fb.rect_xywh(0.0, TOPBAR_H, w, TOOLBAR_H, BG_RAISED);
        let ty = TOPBAR_H + 10.0;
        let bh = 22.0;

        // 播放组：胶囊（G-UI：焦点/禁用/键盘激活；错误面板打开时阻止进入运行）。
        let play_r = Rect::new(12.0, ty, 34.0, bh);
        // P0（2026-12-14）：顶栏 Play 是**开关**（Unity 同义：再点一次退出 Play）。
        // 之前 Play 态把它禁用，于是"退出 Play"只剩 Esc 一条路，正好和
        // "Esc 只释放鼠标"打架。现在唯一合法的退出入口 = 顶栏 Play 再点一次 / Ctrl+P。
        let play_clicked = ui.icon_button_named(
            play_r,
            Icon::Play,
            self.mode.is_playing(),
            "editor.play",
            !mouse_blocked && self.error_modal.is_none(),
        );
        if play_clicked {
            if self.error_modal.is_some() {
                self.log(
                    &stamp,
                    LogLevel::Error,
                    "存在阻塞错误，已阻止进入运行模式（见错误面板）",
                );
            } else if self.mode.is_playing() {
                self.stop_play(&stamp);
                act.stop_play = true;
            } else {
                // Unity 语义：先进本编辑器的 Play 态（快照 + 留在编辑器布局），
                // 由宿主把 `is_playing()` 接到 `FrameCtx.playing`。
                self.enter_play(&stamp);
                act.reset = true;
            }
        }
        if !self.mode.is_playing() {
            hover_tips.push((play_r, "Play（Ctrl+P）：快照整个场景后进入运行，Stop 精确还原"));
        } else {
            hover_tips.push((play_r, "Stop / 退出 Play（Ctrl+P）：按 Play 前快照精确还原场景"));
        }

        // Stop：只在 Play 态可用；点击立即按快照还原（Unity 默认丢弃播放期改动）。
        let stop_r = Rect::new(46.0, ty, 26.0, bh);
        let stop_hover = !mouse_blocked && stop_r.contains(ui.input.mouse);
        let stop_enabled = self.mode.is_playing() && !mouse_blocked;
        ui.fb.rounded_rect(
            stop_r,
            RADIUS_SM,
            if stop_hover && stop_enabled { BG_HOVER } else { BG_PANEL },
        );
        let sq = if stop_enabled { TEXT } else { TEXT_FAINT };
        ui.fb.rect_xywh(stop_r.center().x - 4.0, stop_r.center().y - 4.0, 8.0, 8.0, sq);
        if stop_hover && stop_enabled && ui.input.mouse_pressed[0] {
            self.stop_play(&stamp);
            act.stop_play = true;
        }
        if !stop_enabled {
            hover_tips.push((stop_r, "Stop（Ctrl+P）：按 Play 前快照精确还原场景"));
        }

        // Ctrl+P 切换 Play/Stop；Ctrl+Z / Ctrl+Y 走实体命令历史。
        if !mouse_blocked && ui.input.is_down(Key::Ctrl) {
            if ui.input.just_pressed(Key::P) {
                if self.mode.is_playing() {
                    self.stop_play(&stamp);
                    act.stop_play = true;
                } else if self.error_modal.is_none() {
                    self.enter_play(&stamp);
                    act.reset = true;
                }
            }
            // Undo/Redo 在 Play 期禁用（Unity 语义：Play 中编辑栈不可用）。
            // 否则 Play 时按 Ctrl+Z 会就地改写编辑器世界，和"停止后还原快照"
            // 互相打脸：停止时又被快照覆盖，用户看到的是"撤销无效/物体跳变"。
            if ui.input.just_pressed(Key::Z) {
                if self.mode.is_playing() {
                    self.log_once_play_edit_blocked(&stamp, "撤销");
                } else {
                    self.undo_entity(&stamp);
                }
            }
            if ui.input.just_pressed(Key::Y) {
                if self.mode.is_playing() {
                    self.log_once_play_edit_blocked(&stamp, "重做");
                } else {
                    self.redo_entity(&stamp);
                }
            }
            if ui.input.just_pressed(Key::S) {
                self.save_entity_scene(&stamp);
            }
            // Ctrl+D：复制选中实体（Unity Duplicate；不触发相机平移——D 平移仅右键视角态）。
            if ui.input.just_pressed(Key::D) {
                self.duplicate_selection(&stamp);
            }
        }

        // Delete / Backspace：删除全部选中实体（无修饰键；Play 态禁用）。
        if !mouse_blocked && !self.is_playing() {
            if ui.input.just_pressed(Key::Delete) || ui.input.just_pressed(Key::Backspace) {
                self.delete_selection(&stamp);
            }
        }

        // W/E/R 切换移动/旋转/缩放 gizmo（Ctrl 组合键优先，避免与保存等冲突）。
        // 右键视角模式中 W/E/R 让给相机移动/升降，不切工具（Unity 语义）。
        // 2D 项目没有 gizmo：W/E/R 全部忽略（避免"切了工具但没有 gizmo"的死状态）。
        let dim2d = self.dimension.locks_to_2d();
        let view2d = !self.mode_3d;
        let look_mode = self.editor_cam.is_look_active();
        if !mouse_blocked && !ui.input.is_down(Key::Ctrl) && !view2d {
            let suppressed = if look_mode {
                [
                    (Key::W, "W"),
                    (Key::E, "E"),
                    (Key::R, "R"),
                ]
                .into_iter()
                .find(|(k, _)| ui.input.just_pressed(*k))
            } else {
                None
            };
            if let Some((_, name)) = suppressed {
                eprintln!(
                    "[editor-nav] 右键视角模式中按 {name}：不切换 gizmo 工具（输入让给相机）"
                );
                self.log(
                    &stamp,
                    LogLevel::Info,
                    &format!("右键视角模式：{name} 不切换 gizmo 工具"),
                );
            } else if ui.input.just_pressed(Key::W) {
                self.tool = 1;
                eprintln!("[editor-nav] W 切换移动 gizmo 工具（tool=1）");
                self.log(&stamp, LogLevel::Info, "W 切换移动工具");
            }
            if !look_mode && ui.input.just_pressed(Key::E) {
                self.tool = 2;
                eprintln!("[editor-nav] E 切换旋转 gizmo 工具（tool=2）");
            }
            if !look_mode && ui.input.just_pressed(Key::R) {
                self.tool = 3;
                eprintln!("[editor-nav] R 切换缩放 gizmo 工具（tool=3）");
            }
        }

        // 暂停/继续：Play 态可用（2026-12-14 接通；暂停冻结模拟，Step 前进一帧）。
        let pause_r = Rect::new(76.0, ty, 26.0, bh);
        let pause_enabled = self.mode.is_playing() && !mouse_blocked;
        let pause_active = self.play_paused;
        if ui.icon_button_named(
            pause_r,
            Icon::Pause,
            pause_active,
            "editor.pause",
            pause_enabled,
        ) {
            let now = self.toggle_play_paused();
            if now {
                self.log(&stamp, LogLevel::Info, "Play 已暂停（模拟冻结；Step 可前进一帧）");
            } else {
                self.log(&stamp, LogLevel::Info, "Play 继续");
            }
        }
        if !pause_enabled {
            hover_tips.push((pause_r, "暂停仅在运行模式可用（当前为编辑模式）"));
        } else {
            hover_tips.push((pause_r, "暂停/继续 Play（暂停时模拟冻结）"));
        }

        // 单步：暂停态下前进恰好一帧（1/60 s），再自动保持暂停。
        //（此前是 GAP-STEP 死按钮：宿主不消费 Actions.step，已改为真接线。）
        let step_r = Rect::new(106.0, ty, 26.0, bh);
        let step_enabled = self.mode.is_playing() && self.play_paused && !mouse_blocked;
        if ui.icon_button_named(step_r, Icon::Step, false, "editor.step", step_enabled) {
            if self.request_play_step() {
                act.step = true;
                self.log(&stamp, LogLevel::Info, "单步：前进 1 帧（1/60s）");
            }
        }
        if !self.mode.is_playing() {
            hover_tips.push((step_r, "单步调试需先 Play"));
        } else if !self.play_paused {
            hover_tips.push((step_r, "先按暂停，再单步前进一帧"));
        } else {
            hover_tips.push((step_r, "单步前进一帧（1/60s），保持暂停"));
        }

        ui.fb.rect_xywh(140.0, ty + 2.0, 1.0, bh - 4.0, BORDER_STRONG);

        // 工具组：0 选择 / 1 移动 / 2 旋转 / 3 缩放。W/E/R 与点击均可切换；
        // 选中实体后在视口拖拽对应 gizmo 手柄，Ctrl 吸附。
        // 2D 项目：只有选择工具（gizmo 是 3D 语义，不得在 2D 视图出现）。
        let tools = [Icon::Select, Icon::Move, Icon::Rotate, Icon::Scale];
        let tool_count = if view2d { 1 } else { tools.len() };
        for (i, icon) in tools.iter().take(tool_count).enumerate() {
            let r = Rect::new(150.0 + i as f32 * 28.0, ty, 24.0, bh);
            if ui.icon_button_named(
                r,
                *icon,
                self.tool == i,
                &format!("editor.tool{i}"),
                !mouse_blocked,
            ) {
                self.tool = i;
            }
            if i >= 1 {
                let label = match i {
                    1 => "移动 gizmo（W）：拖轴/中心平面，Ctrl 吸附 0.25",
                    2 => "旋转 gizmo（E）：拖圆环，Ctrl 吸附 15°",
                    _ => "缩放 gizmo（R）：拖轴/中心平面，Ctrl 吸附 0.05",
                };
                hover_tips.push((r, label));
            }
        }

        ui.fb.rect_xywh(266.0, ty + 2.0, 1.0, bh - 4.0, BORDER_STRONG);

        // 视图模式：3D/空项目是 2D↔3D 分段；2D 项目是**只读徽标**（项目维度锁定，不可切）。
        let seg = Rect::new(276.0, ty, 68.0, bh);
        if dim2d {
            ui.fb
                .rect_xywh(seg.x, seg.y, seg.w, seg.h, ACCENT_DIM);
            ui.fb.round_outline(seg, 4.0, 1.0, ACCENT);
            ui.text_center(seg.center().x, seg.center().y - FS_SM * 0.5, "2D", FS_SM, ACCENT);
            hover_tips.push((
                seg,
                "2D 项目（project.json template=2d）：Scene 视图锁定正交 2D，不支持 3D 自由视角",
            ));
        } else {
            let sel = if self.mode_3d { 1 } else { 0 };
            let new_sel = ui.segmented_named(
                seg,
                &["2D", "3D"],
                sel,
                12.0,
                "editor.view_mode",
                !mouse_blocked,
            );
            if new_sel != sel && self.set_mode_3d(new_sel == 1) {
                act.changed_3d = Some(self.mode_3d);
            }
        }

        // 网格吸附 + 网格显示
        ui.fb.rect_xywh(356.0, ty + 2.0, 1.0, bh - 4.0, BORDER_STRONG);
        let snap_r = Rect::new(366.0, ty, 28.0, bh);
        if ui.icon_button_named(
            snap_r,
            Icon::Grid,
            self.snap,
            "editor.snap",
            !mouse_blocked,
        ) {
            self.snap = !self.snap;
        }
        let grid_r = Rect::new(398.0, ty, 28.0, bh);
        if ui.icon_button_named(
            grid_r,
            Icon::Cube,
            self.show_grid,
            "editor.grid",
            !mouse_blocked,
        ) {
            self.show_grid = !self.show_grid;
        }

        let caps_r = Rect::new(434.0, ty, 56.0, bh);
        if ui.button_named(
            caps_r,
            "能力",
            if self.cap_panel.open { Btn::Primary } else { Btn::Ghost },
            "editor.caps",
            !mouse_blocked,
        ) {
            self.cap_panel.open = true;
        }

        // GAP 3.3：Local/Global 坐标系切换（Unity Scene 视图工具栏口径；无默认快捷键）。
        let coord_r = Rect::new(498.0, ty, 76.0, bh);
        let coord_sel = if self.coord_mode == CoordMode::Global { 0 } else { 1 };
        let new_coord = ui.segmented_named(
            coord_r,
            &["Global", "Local"],
            coord_sel,
            10.0,
            "editor.coord",
            !mouse_blocked,
        );
        if new_coord != coord_sel {
            self.coord_mode = if new_coord == 1 {
                CoordMode::Local
            } else {
                CoordMode::Global
            };
        }
        hover_tips.push((coord_r, "坐标系：Global＝世界轴；Local＝按实体 yaw 变换 gizmo 轴"));

        // GAP 3.4：Pivot/Center 枢轴切换（单选 Center＝选中包围盒中心；多选后续接入）。
        let pivot_r = Rect::new(582.0, ty, 88.0, bh);
        let pivot_sel = if self.pivot_mode == PivotMode::Pivot { 0 } else { 1 };
        let new_pivot = ui.segmented_named(
            pivot_r,
            &["Pivot", "Center"],
            pivot_sel,
            10.0,
            "editor.pivot",
            !mouse_blocked,
        );
        if new_pivot != pivot_sel {
            self.pivot_mode = if new_pivot == 1 {
                PivotMode::Center
            } else {
                PivotMode::Pivot
            };
        }
        hover_tips.push((pivot_r, "枢轴：Pivot＝实体自身枢轴；Center＝选中包围盒中心"));

        // C（2026-12-14）：渲染诊断开关（默认关；勾上后每秒一行落 logs/render-*.log）。
        // 关态零开销：`app.rs` 每帧只读这个 bool，不开就不采样、不写文件。
        let diag_r = Rect::new(690.0, ty, 128.0, bh);
        let diag_on = self.render_log_checkbox;
        let diag_hover = !mouse_blocked && diag_r.contains(ui.input.mouse);
        ui.fb.rounded_rect(
            diag_r,
            RADIUS_SM,
            if diag_hover { BG_HOVER } else { BG_PANEL },
        );
        let box_r = Rect::new(diag_r.x + 7.0, diag_r.center().y - 6.0, 12.0, 12.0);
        ui.fb
            .rect_xywh(box_r.x, box_r.y, box_r.w, box_r.h, if diag_on { ACCENT } else { BG_INPUT });
        ui.fb
            .round_outline(box_r, 2.0, 1.0, if diag_on { ACCENT } else { BORDER });
        if diag_on {
            // 勾：两条短线（不依赖字体/图标表，任何帧都能画出来）。
            ui.fb.line(
                Vec2::new(box_r.x + 3.0, box_r.center().y),
                Vec2::new(box_r.x + 5.5, box_r.y + 9.5),
                BG_DEEP,
            );
            ui.fb.line(
                Vec2::new(box_r.x + 5.5, box_r.y + 9.5),
                Vec2::new(box_r.x + 9.5, box_r.y + 2.5),
                BG_DEEP,
            );
        }
        ui.text(
            box_r.x + box_r.w + 7.0,
            diag_r.y + 4.0,
            "渲染诊断",
            11.0,
            if diag_on { TEXT } else { TEXT_MUTED },
        );
        if diag_hover && ui.input.mouse_pressed[0] {
            self.render_log_checkbox = !diag_on;
            let msg = if self.render_log_checkbox {
                "渲染诊断：已开启（每秒汇总 draw call / 材质贴图或纯色 / mip·aniso / 近远裁 / fps，落 logs/render-*.log）"
            } else {
                "渲染诊断：已关闭（不再采样，也不写 render-*.log）"
            };
            self.log(&stamp, LogLevel::Info, msg);
        }
        hover_tips.push((
            diag_r,
            "渲染诊断（默认关闭）：每秒一行 draw call、材质走贴图/纯色 Kd、mip 与各向异性、近/远裁网格、fps/frame_ms",
        ));

        // 右侧：搜索框（app.rs 未把键盘字符写入 Input.text，文本输入链路未接；
        // 按 G-UI 禁用态渲染，不伪装成可输入框。GAP-SEARCH-TEXT）。
        let search = Rect::new(w - 220.0, ty, 208.0, bh);
        ui.fb.rounded_rect(search, RADIUS_SM, BG_INPUT);
        ui.fb.round_outline(search, RADIUS_SM, 1.0, BORDER);
        ui.fb.circle_outline(Vec2::new(search.x + 15.0, search.center().y), 4.0, 1.2, TEXT_FAINT);
        ui.fb.line(
            Vec2::new(search.x + 18.0, search.center().y + 3.0),
            Vec2::new(search.x + 21.0, search.center().y + 6.0),
            TEXT_FAINT,
        );
        ui.text(
            search.x + 28.0,
            search.y + 4.0,
            "搜索（文本输入未接线）",
            12.0,
            TEXT_FAINT,
        );

        // ---- 左侧大纲 ----
        let body = ui.panel(l.left, "场景对象");
        // 统一裁剪到面板内容区：长实体名/徽标/滚动行绝不越界到间隙或相邻面板。
        ui.fb.set_clip(body);
        let rows = game.hierarchy();
        if self.entity_model.is_some() {
            self.draw_entity_hierarchy(ui, body, &stamp, mouse_blocked);
        } else {
        let row_h = 22.0;
        let mut y = body.y + 4.0;
        if rows.is_empty() {
            ui.text_center(
                body.x + body.w * 0.5,
                body.y + 24.0,
                "暂无节点",
                FS_SM,
                TEXT_FAINT,
            );
        }
        for (i, row) in rows.iter().enumerate() {
            if y + row_h > body.bottom() {
                break;
            }
            let r = Rect::new(body.x + 2.0, y, body.w - 4.0, row_h);
            let selected = i == self.sel_hier;
            let (clicked, _) = ui.tree_row(
                r,
                row.depth as f32,
                &row.name,
                Self::item_color(row.kind),
                selected,
                row.expandable,
                true,
            );
            if clicked {
                self.sel_hier = i;
            }
            y += row_h;
        }
        // 底部新建按钮：真实回调；宿主未实现时把可读错误写进控制台与提示，不做死按钮。
        let new_r = Rect::new(body.x + 8.0, body.bottom() - 32.0, body.w - 16.0, 24.0);
        if ui.button_named(
            new_r,
            "新建对象",
            Btn::Ghost,
            "editor.new_object",
            !mouse_blocked,
        ) {
            match game.create_object(self.sel_hier) {
                Ok(idx) => {
                    self.sel_hier = idx;
                    self.log(&stamp, LogLevel::Ok, &format!("已新建节点 #{idx}"));
                }
                Err(e) => {
                    self.log(&stamp, LogLevel::Error, &format!("新建对象失败：{e}"));
                    self.pick_hint = Some(e);
                }
            }
        }
        }
        ui.fb.reset_clip();

        // ---- 右侧检查器 ----
        let ib = ui.panel(l.right, "检查器");
        if self.entity_model.is_some() {
            self.draw_entity_inspector(ui, ib, &stamp, mouse_blocked);
        } else {
        let props = game.inspect(self.sel_hier);
        let mut y = ib.y + 8.0;
        let name = rows
            .get(self.sel_hier)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| "未选中".into());
        ui.text(ib.x + 12.0, y, &name, 14.0, TEXT);
        let tag = rows
            .get(self.sel_hier)
            .map(|r| format!("{:?}", r.kind))
            .unwrap_or_default();
        ui.text_right(ib.right() - 12.0, y + 1.0, &tag, 11.0, TEXT_FAINT);
        y += 26.0;

        if props.is_empty() {
            ui.text(ib.x + 12.0, y, "未选择可编辑属性", FS_SM, TEXT_FAINT);
            y += 22.0;
        }

        // 按分组聚合成卡片
        let mut groups: Vec<(String, Vec<(String, String)>)> = Vec::new();
        for p in &props {
            match groups.last_mut() {
                Some((g, items)) if *g == p.group => items.push((p.label.clone(), p.value.clone())),
                _ => groups.push((p.group.clone(), vec![(p.label.clone(), p.value.clone())])),
            }
        }
        for (group, items) in &groups {
            if y + 26.0 > ib.bottom() {
                break;
            }
            let card_r = Rect::new(ib.x + 6.0, y, ib.w - 12.0, 24.0 + items.len() as f32 * 22.0 + 6.0);
            ui.fb.rounded_rect(card_r, 5.0, BG_PANEL_HEAD);
            let head = Rect::new(card_r.x, card_r.y, card_r.w, 24.0);
            ui.fb.rounded_rect(head, RADIUS_SM, BG_RAISED);
            ui.fb.rect_xywh(head.x, head.bottom() - RADIUS_SM, head.w, RADIUS_SM, BG_RAISED);
            // 折叠箭头
            let cx = head.x + 12.0;
            let cy = head.center().y;
            ui.fb.line(Vec2::new(cx - 3.5, cy - 2.0), Vec2::new(cx, cy + 2.5), TEXT_MUTED);
            ui.fb.line(Vec2::new(cx, cy + 2.5), Vec2::new(cx + 3.5, cy - 2.0), TEXT_MUTED);
            ui.text(head.x + 22.0, head.y + 5.0, group, 13.0, TEXT_DIM);

            let mut ry = head.bottom() + 3.0;
            for (label, value) in items {
                let r = Rect::new(card_r.x + 8.0, ry, card_r.w - 16.0, 22.0);
                ui.prop_row(r, label, value);
                ry += 22.0;
            }
            y = card_r.bottom() + 6.0;
        }

        let add_r = Rect::new(ib.x + 6.0, y.min(ib.bottom() - 30.0), ib.w - 12.0, 24.0);
        if ui.button_named(
            add_r,
            "+ 添加组件",
            Btn::Ghost,
            "editor.add_component",
            !mouse_blocked,
        ) {
            match game.add_component(self.sel_hier, "component") {
                Ok(()) => self.log(&stamp, LogLevel::Ok, "已添加组件"),
                Err(e) => {
                    self.log(&stamp, LogLevel::Error, &format!("添加组件失败：{e}"));
                    self.pick_hint = Some(e);
                }
            }
        }
        }

        // ---- 底部面板 ----
        ui.fb.rounded_rect(l.bottom, RADIUS, BG_PANEL);
        ui.fb.round_outline(l.bottom, RADIUS, 1.0, BORDER);
        let tab_r = Rect::new(l.bottom.x + 8.0, l.bottom.y, 300.0, 26.0);
        let tabs = ["项目", "控制台", "资产"];
        let nt = ui.tabs_named(
            tab_r,
            &tabs,
            self.sel_tab,
            13.0,
            "editor.bottom_tabs",
            !mouse_blocked,
        );
        self.sel_tab = nt;

        // 右侧计数
        let warns = self.logs.iter().filter(|l| matches!(l.level, LogLevel::Warn)).count();
        let errs = self.logs.iter().filter(|l| matches!(l.level, LogLevel::Error)).count();
        let cnt = format!("{} 警告  {} 错误", warns, errs);
        let cc = if errs > 0 {
            ERR
        } else if warns > 0 {
            WARN
        } else {
            TEXT_FAINT
        };
        ui.text_right(l.bottom.right() - 12.0, l.bottom.y + 6.0, &cnt, 12.0, cc);
        ui.fb.rect_xywh(l.bottom.x, l.bottom.y + 26.0, l.bottom.w, 1.0, BORDER);

        let content = Rect::new(
            l.bottom.x + 8.0,
            l.bottom.y + 30.0,
            l.bottom.w - 16.0,
            l.bottom.h - 36.0,
        );
        // Project/Console/资产内容统一裁剪到标签条下方的内容矩形，长文本/树行不越界。
        ui.fb.set_clip(content);
        self.draw_bottom_content(ui, content, game, &stamp);
        ui.fb.reset_clip();

        // ---- 状态栏：窄窗两行，宽窗单行；所有段由纯函数分配，避免固定 x 重叠 ----
        let vp_txt = if self.mode_3d {
            format!(
                "3D 环绕 yaw {:.0}° pitch {:.0}°（世界相机待宿主接线）",
                self.viewport.yaw.to_degrees(),
                self.viewport.pitch.to_degrees()
            )
        } else {
            format!("2D 缩放 {:.0}%", self.viewport.zoom * 100.0)
        };
        let resolution = format!("{} × {} · becf 运行时", w as i32, h as i32);
        let status_layout = layout_status_bar(
            w,
            &game.status(),
            "mainstream.dll",
            "Secondaryflow.dll",
            &vp_txt,
            &resolution,
            |text| ui.text_w(text, STATUS_FONT_PX),
        );
        ui.fb
            .rect_xywh(0.0, l.status.y, w, status_layout.height, BG_DEEP);
        ui.fb.rect_xywh(0.0, l.status.y, w, 1.0, BORDER);
        ui.fb.circle(
            Vec2::new(12.0, l.status.y + status_layout.height * 0.5),
            3.0,
            ACCENT,
        );
        for segment in &status_layout.segments {
            let color = if segment.faint { TEXT_FAINT } else { TEXT_MUTED };
            ui.text(
                segment.x,
                l.status.y + segment.y,
                &segment.text,
                STATUS_FONT_PX,
                color,
            );
        }

        // 面板分隔条悬停/拖拽高亮（在面板内容之后、菜单之前）。
        self.draw_panel_resize_handles(ui, l, mouse_blocked);

        // 实体“添加组件”下拉覆盖在底部面板之上；顶部菜单仍最后绘制。
        self.draw_entity_add_menu(ui, &stamp, mouse_blocked);

        // Project 资产拖拽跟随提示 + Mesh 模型选择弹窗（均为最上层浮层）。
        self.draw_project_drag_overlay(ui, w, h);
        self.draw_mesh_picker(ui);

        // 顶部菜单下拉（最后绘制，覆盖面板）。
        self.draw_menu_dropdown(ui, &menu_rects, &stamp, &mut act);

        // 右键上下文菜单（Hierarchy / Project）：最上层，压过顶部下拉与面板内容。
        let screen = Rect::new(0.0, 0.0, w, h);
        self.draw_ctx_menu(ui, &stamp, screen);

        // Project 面板模态框（新建文件夹/脚本、重命名、删除确认）：压在右键菜单之上。
        self.draw_project_dialog(ui, screen, &stamp);

        // 2D 收口：Project 双击 png 的贴图预览（模态，Esc/点窗外关闭）。
        self.draw_tex_preview(ui, &stamp);

        // 教程（帮助 → 教程）：模态面板，正文与 `becf.exe --guide` 同一份内嵌文档。
        self.draw_guide_panel(ui, &stamp);

        // 内置脚本编辑器：最顶层模态（Unity 之外的增强）。
        self.draw_script_editor(ui, screen, &stamp);

        // 工具栏禁用/未接线控件的悬停说明（在菜单之后，保证最上层）。
        for (r, text) in &hover_tips {
            draw_hover_tip(ui, *r, text);
        }

        let panel_key = (l.left.w, l.right.w, l.bottom.h);
        if self.logged_panel != Some(panel_key) {
            eprintln!(
                "[editor-layout] left={:.1} right={:.1} bottom={:.1} center={:.1}x{:.1}",
                l.left.w, l.right.w, l.bottom.h, l.center.w, l.center.h
            );
            self.logged_panel = Some(panel_key);
        }

        if gpu_chrome {
            // 恢复 game.update 留下的中心视口裁剪，保持 draw_overlay 的既有行为。
            ui.fb.set_clip(l.center);
        }

        self.write_evidence_state(l);
        act
    }

    /// 绘制面板间隙中的 1px 拖拽指示线；颜色只使用现有边框/强调 token。
    fn draw_panel_resize_handles(&self, ui: &mut Ui, l: &Layout, blocked: bool) {
        let handles = [
            (
                PanelDrag::Left,
                Rect::new(l.left.right(), l.left.y, GAP, l.left.h),
                Rect::new(l.left.right(), l.left.y, 1.0, l.left.h),
            ),
            (
                PanelDrag::Right,
                Rect::new(l.right.x - GAP, l.right.y, GAP, l.right.h),
                Rect::new(l.right.x - 1.0, l.right.y, 1.0, l.right.h),
            ),
            (
                PanelDrag::Bottom,
                Rect::new(l.bottom.x, l.bottom.y - GAP, l.bottom.w, GAP),
                Rect::new(l.bottom.x, l.bottom.y, l.bottom.w, 1.0),
            ),
        ];

        for (drag, hit, line) in handles {
            let active = self.panel_drag.active == Some(drag);
            let hover = !blocked && hit.contains(ui.input.mouse);
            if active || hover {
                ui.fb.rect_xywh(
                    line.x,
                    line.y,
                    line.w,
                    line.h,
                    if active { ACCENT } else { BORDER_STRONG },
                );
            }
        }
    }

    /// 顶部菜单下拉：仅启用真实动作；未接线项以禁用态显示（G-UI 无死按钮）。
    fn draw_menu_dropdown(
        &mut self,
        ui: &mut Ui,
        menu_rects: &[(usize, Rect)],
        stamp: &str,
        act: &mut Actions,
    ) {
        let Some(mi) = self.menu_open else { return };
        let Some((_, top_r)) = menu_rects.iter().find(|(i, _)| *i == mi) else {
            return;
        };

        // 菜单定义：(标签, 是否可用, 动作)。
        let items: Vec<(&str, bool, &str)> = match mi {
            0 => {
                let entity_on = self.entity_model.is_some();
                vec![
                    ("保存配置", true, "save"),
                    ("保存实体场景 (Ctrl+S)", entity_on, "save_scene"),
                    ("打开实体场景 (Ctrl+O)", entity_on, "open_scene"),
                    ("退出窗口（请用窗口关闭按钮）", false, "exit"),
                ]
            }
            1 => {
                // 撤销/重做走实体命令历史（键盘 Ctrl+Z 尚未接 Input 修饰键，先给菜单入口）。
                let e = self.entity_model.is_some();
                vec![("撤销", e, "undo"), ("重做", e, "redo")]
            }
            // 2D 收口（2026-12-14）：新建场景接上。需要已打开项目（要落 scenes/ 并写清单）。
            2 => {
                let has_project = self.project_root.is_some();
                vec![("新建场景…", has_project, "new_scene")]
            }
            3 => vec![
                ("进入运行 (F5)", true, "play"),
                ("停止（运行中按 Esc 释放鼠标 / P 退出）", self.is_playing(), "stop"),
            ],
            4 => vec![
                ("能力面板", true, "caps"),
                ("控制台", true, "console"),
                ("资产", true, "assets"),
            ],
            5 => vec![("教程", true, "guides"), ("关于", true, "about")],
            _ => vec![],
        };

        let item_h = 26.0;
        let dd_w = 220.0;
        let dd = Rect::new(top_r.x, top_r.bottom() + 2.0, dd_w, items.len() as f32 * item_h + 8.0);

        // 点击菜单外区域关闭。
        if ui.input.mouse_pressed[0]
            && !dd.contains(ui.input.mouse)
            && !top_r.contains(ui.input.mouse)
        {
            self.menu_open = None;
            return;
        }

        ui.fb.rounded_rect(dd, RADIUS_SM, BG_PANEL);
        ui.fb.round_outline(dd, RADIUS_SM, 1.0, BORDER_STRONG);

        for (i, (label, enabled, action)) in items.iter().enumerate() {
            let ir = Rect::new(dd.x + 4.0, dd.y + 4.0 + i as f32 * item_h, dd.w - 8.0, item_h);
            let hover = *enabled && ir.contains(ui.input.mouse);
            let mouse_over = ir.contains(ui.input.mouse);
            if hover {
                ui.fb.rounded_rect(ir, RADIUS_SM, BG_HOVER);
            }
            ui.text(
                ir.x + 10.0,
                ir.y + (item_h - FS_BASE) * 0.5 - 1.0,
                label,
                FS_BASE,
                if *enabled { TEXT_DIM } else { TEXT_FAINT },
            );
            // 禁用菜单项：悬停给出未实现/不可用原因，避免“灰着但不知道为什么”。
            if !*enabled && mouse_over {
                if let Some(reason) = disabled_menu_reason(action) {
                    draw_hover_tip(ui, ir, reason);
                }
            }
            if *enabled && hover && ui.input.mouse_pressed[0] {
                self.menu_open = None;
                match *action {
                    "save" => match self.cap_state.save() {
                        Ok(()) => self.log(stamp, LogLevel::Ok, "配置已保存"),
                        Err(e) => self.log(stamp, LogLevel::Error, &format!("配置保存失败：{e}")),
                    },
                    "save_scene" => self.save_entity_scene(stamp),
                    "open_scene" => self.open_entity_scene(stamp),
                    "undo" => self.undo_entity(stamp),
                    "redo" => self.redo_entity(stamp),
                    "play" => {
                        if self.error_modal.is_none() {
                            act.toggle_play = true;
                        }
                    }
                    "caps" => self.cap_panel.open = true,
                    "console" => self.sel_tab = 1,
                    "assets" => self.sel_tab = 2,
                    "about" => self.about_open = true,
                    "guides" => self.open_guide_panel(stamp),
                    _ => {}
                }
            }
        }
    }

    /// 本场景引用的资源表（mesh / material / script / prefab），数据全部来自
    /// `EntityWorld`，不另建一套资源账本。字节数取磁盘 stat，取不到记 0。
    fn asset_entries(&self) -> Vec<crate::editor_assets::AssetEntry> {
        use crate::editor_assets::{AssetKind, AssetRef};
        let Some(model) = self.entity_model.as_ref() else {
            return Vec::new();
        };
        let mut refs: Vec<AssetRef> = Vec::new();
        let mut push = |kind: AssetKind, path: &str| {
            if path.trim().is_empty() {
                return;
            }
            let name = std::path::Path::new(path)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string());
            let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            refs.push(AssetRef {
                kind,
                name,
                path: path.to_string(),
                bytes,
            });
        };
        for e in &model.world.entities {
            if let Some(mesh) = &e.mesh {
                push(AssetKind::Mesh, &mesh.segment);
                if !mesh.material.is_empty() {
                    push(AssetKind::Material, &mesh.material);
                }
            }
            for s in &e.scripts {
                push(AssetKind::Script, &s.path);
            }
        }
        crate::editor_assets::asset_table(&refs)
    }

    // ── Project 面板（Unity Project 窗口口径的资产树） ─────────────────────────

    /// 解析项目根：显式注入（`App::open_hub_project`）> `BECF_PROJECT_ROOT`；
    /// 两者都必须含 `project.json`，否则视为未打开项目。
    fn project_root_path(&self) -> Option<PathBuf> {
        if let Some(root) = &self.project_root {
            if root.join("project.json").is_file() {
                return Some(root.clone());
            }
        }
        if let Ok(raw) = std::env::var("BECF_PROJECT_ROOT") {
            let root = PathBuf::from(raw);
            if root.join("project.json").is_file() {
                return Some(root);
            }
        }
        None
    }

    /// 同步资产库与项目根：复用 `asset_db` 的递归扫描（深度 8），root 不变不重扫。
    fn ensure_project_db(&mut self) {
        let Some(root) = self.project_root_path() else {
            self.project_db = None;
            self.project_db_root = None;
            return;
        };
        if self.project_db.is_some() && self.project_db_root.as_deref() == Some(root.as_path()) {
            return;
        }
        let db = crate::asset_db::AssetDb::load(&root);
        eprintln!(
            "[project] 资产库扫描 {} 条（{}）",
            db.len(),
            root.display()
        );
        self.project_db = Some(db);
        self.project_db_root = Some(root.clone());
        self.project_root = Some(root.clone());
        // 项目维度是硬属性：项目根一变就按 project.json 的 template 重落视图模式。
        self.reload_project_dimension();
    }

    /// 资产树行：目录由条目路径派生（`AssetDb` 是递归扫描，子目录也能显示）。
    fn project_rows(&self) -> Vec<ProjectRow> {
        let Some(db) = self.project_db.as_ref() else {
            return Vec::new();
        };
        use std::collections::BTreeSet;
        let mut dirs: BTreeSet<String> = BTreeSet::new();
        for e in db.entries() {
            let segs: Vec<&str> = e.rel.split('/').collect();
            if segs.len() < 2 {
                continue;
            }
            let mut acc = String::new();
            for s in &segs[..segs.len() - 1] {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(s);
                dirs.insert(acc.clone());
            }
        }
        let mut all: Vec<(String, bool)> = dirs.iter().map(|d| (d.clone(), true)).collect();
        for e in db.entries() {
            all.push((e.rel.clone(), false));
        }
        all.sort();
        let mut rows = Vec::with_capacity(all.len());
        for (rel, is_dir) in all {
            let segs: Vec<&str> = rel.split('/').collect();
            let mut hidden = false;
            let mut acc = String::new();
            for s in &segs[..segs.len().saturating_sub(1)] {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(s);
                if !self.project_expanded.contains(&acc) {
                    hidden = true;
                    break;
                }
            }
            if hidden {
                continue;
            }
            rows.push(ProjectRow {
                rel: rel.clone(),
                name: segs.last().map(|s| s.to_string()).unwrap_or_default(),
                depth: segs.len().saturating_sub(1),
                is_dir,
            });
        }
        rows
    }

    /// Project 面板的双击判定（用相对路径当 key，不复用实体专用的 `is_double_click`）。
    fn is_project_double_click(&mut self, key: &str) -> bool {
        let now = std::time::Instant::now();
        let hit = matches!(
            &self.project_last_click,
            Some((k, at)) if k == key && now.duration_since(*at).as_millis() <= 350u128
        );
        self.project_last_click = if hit {
            None
        } else {
            Some((key.to_string(), now))
        };
        hit
    }

    fn toggle_project_dir(&mut self, rel: &str) {
        if !self.project_expanded.remove(rel) {
            self.project_expanded.insert(rel.to_string());
        }
    }

    /// 强制重扫资产库（新建/重命名/删除/导入之后）。
    fn refresh_project_db(&mut self) {
        self.project_db = None;
        self.project_db_root = None;
        self.ensure_project_db();
    }

    /// 双击 Project 条目：脚本 → 内置脚本编辑器；场景 → 打开；其它仅记日志。
    fn open_project_entry(&mut self, root: &std::path::Path, rel: &str, stamp: &str) {
        let path = root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "becf" | "lua" | "py" | "cs" => {
                eprintln!("[project] 打开脚本 {}", path.display());
                self.script_open_request = Some(path);
                self.set_editor_text_focused(true);
            }
            // J：`prefabs/*.bscene` 双击 = 实例化到场景（不是打开场景）。
            "bscene" if Self::is_prefab_rel(rel) => {
                let pos = self.camera_ground_point(8.0);
                self.instantiate_prefab_asset(stamp, rel, None, Some(pos));
            }
            "bscene" => match self.open_scene_path(&path) {
                Ok(p) => self.log(
                    stamp,
                    LogLevel::Ok,
                    &format!("[project] 已打开场景 {}", p.display()),
                ),
                Err(e) => {
                    self.log(stamp, LogLevel::Error, &format!("[project] 打开场景失败: {e}"))
                }
            },
            // 双击模型资产：在相机前方地面生成实体并写入 Mesh 路径。
            // （Unity 双击模型是打开导入设置；本引擎验收口径为“双击即实例化”。）
            "obj" | "fbx" | "gltf" | "glb" => {
                let pos = self.camera_ground_point(8.0);
                self.instantiate_model_asset(stamp, rel, None, Some(pos));
            }
            // 2D 收口（2026-12-14）：双击 png = 打开贴图预览（Unity：双击贴图看预览/导入设置）。
            "png" => self.open_texture_preview(stamp, rel),
            _ => {
                self.log(stamp, LogLevel::Info, &format!("[project] 选中 {rel}"));
            }
        }
    }

    // ── Project 资产拖放 / 双击实例化 + Mesh 模型路径选择 ──────────────────

    /// 当前编辑器静态网格可直接绘制的模型扩展名。
    ///
    /// OBJ 直读；`gltf` / `glb` 经 `asset_import::import_model` 烘成 `assets/models/<id>/<id>.obj`
    /// 之后绘制（同一张 `.mtl` 决定材质色），所以这三类都算"可实例化"。
    /// 其余格式不伪装可渲染，走红字拒绝（见 [`Self::reject_unsupported_model`]）。
    fn is_renderable_model_rel(rel: &str) -> bool {
        matches!(Self::model_ext_of(rel).as_str(), "obj" | "gltf" | "glb")
    }

    /// 小写扩展名（无扩展名 → 空串）。
    fn model_ext_of(rel: &str) -> String {
        std::path::Path::new(rel)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    }

    /// 是否已经是导入产物（`assets/models/<id>/<id>.obj`）。
    ///
    /// 这类路径本身就是可绘制网格，**不再重复跑一遍导入**（否则会把产物当源再烘一次，
    /// 还会覆盖自己的 guid/设置）。
    fn is_imported_model_product(rel: &str) -> bool {
        let lower = rel.replace('\\', "/").to_ascii_lowercase();
        lower.starts_with("assets/models/") && lower.ends_with(".obj")
    }

    /// L（3D 收口）：不支持的模型格式 → 红字 + 日志 + 可执行指引，绝不静默。
    fn reject_unsupported_model(&mut self, stamp: &str, rel: &str) -> Option<EntityId> {
        let ext = Self::model_ext_of(rel);
        let ext_disp = if ext.is_empty() {
            "（无扩展名）".to_string()
        } else {
            format!(".{ext}")
        };
        let hint = match ext.as_str() {
            "fbx" => "FBX 原生几何不在编辑器直读范围内：请在 Blender 里 File → Export → glTF 2.0（.gltf/.glb）或 Export → Wavefront (.obj) 后重新导入。",
            "dae" | "3ds" | "blend" | "stl" | "ply" | "step" | "stp" | "iges" | "igs" | "usd"
            | "usda" | "usdc" | "abc" => {
                "编辑器静态网格只直读 OBJ / glTF / GLB：请先转成 glTF 2.0（.gltf/.glb）或 .obj 再导入。"
            }
            _ => "编辑器静态网格只直读 OBJ / glTF / GLB；请转成 glTF 2.0 或 .obj 再导入。",
        };
        self.log(
            stamp,
            LogLevel::Error,
            &format!("不能实例化 {rel}：不支持 {ext_disp}。{hint}"),
        );
        eprintln!("[model-reject] unsupported ext={ext} rel={rel}（请转 glTF/OBJ）");
        None
    }

    /// 把项目相对资产路径解析为磁盘绝对路径。
    /// 依次尝试：已打开项目根、`BECF_PROJECT_ROOT`、当前工作目录。
    fn resolve_project_asset_file(&self, rel: &str) -> Option<PathBuf> {
        let norm = rel.replace('\\', "/");
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(root) = &self.project_root {
            roots.push(root.clone());
        }
        if let Ok(r) = std::env::var("BECF_PROJECT_ROOT") {
            if !r.trim().is_empty() {
                roots.push(PathBuf::from(r));
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            roots.push(cwd);
        }
        for root in roots {
            let candidate = root.join(&norm);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    /// 相机前方、与地面 y=0 的交点（双击实例化的落点；无交点时取前方 8m）。
    fn camera_ground_point(&self, distance: f32) -> [f32; 3] {
        let cam = self.editor_camera_descriptor().unwrap_or_else(|| self.editor_cam.descriptor());
        let fwd = (cam.target - cam.eye).normalized();
        let t = if fwd.y < -1e-4 {
            (-cam.eye.y) / fwd.y
        } else {
            distance
        };
        let t = t.max(1.0);
        let p = cam.eye + fwd * t;
        [p.x, 0.0, p.z]
    }

    /// 用真实模型资产创建实体：CreateEntity → AddComponent(Mesh) →
    /// 把项目相对文件路径写入 `volume`/`segment`，可选落点变换。
    ///
    /// 这是拖放与双击共用的唯一实例化入口；不硬编码任何资产名。
    fn instantiate_model_asset(
        &mut self,
        stamp: &str,
        rel: &str,
        parent: Option<EntityId>,
        world_pos: Option<[f32; 3]>,
    ) -> Option<EntityId> {
        let norm = rel.replace('\\', "/");
        // J：预制体（`prefabs/*.bscene`）走模板实例化，不进模型路径。
        if Self::is_prefab_rel(&norm) {
            return self.instantiate_prefab_asset(stamp, &norm, parent, world_pos);
        }
        if !Self::is_renderable_model_rel(&norm) {
            return self.reject_unsupported_model(stamp, &norm);
        }
        let abs = match self.resolve_project_asset_file(&norm) {
            Some(p) => p,
            None => {
                self.log(
                    stamp,
                    LogLevel::Error,
                    &format!("模型文件不存在，无法实例化：{norm}"),
                );
                eprintln!("[project-instantiate] file missing: {norm}");
                return None;
            }
        };

        // L（3D 收口）：Mesh 组件只允许指向**项目内导入产物**。
        // 外部路径 / `assets/imported/*.{obj,gltf,glb}` 一律先走 `asset_import::import_model`
        // 落 `assets/models/<id>/`，拿 `<id>.obj` 去实体化 —— 绝不把源路径直接塞进组件
        // （否则打包时产物断链、重开项目也找不到网格）。
        let segment = if Self::is_imported_model_product(&norm) {
            norm.clone()
        } else {
            let root = match self.project_root.clone() {
                Some(r) => r,
                None => {
                    self.log(
                        stamp,
                        LogLevel::Error,
                        &format!("未打开项目，无法把 {norm} 导入资产库（没有 project_root）"),
                    );
                    return None;
                }
            };
            match self.import_model_for_instantiate(stamp, &root, &abs, &norm) {
                Some(prod) => prod,
                None => return None,
            }
        };

        let stem = std::path::Path::new(&norm)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("model")
            .to_string();

        // 1) 创建实体（走撤销历史；成功后 last_created 回传 id）。
        self.entity_execute(
            stamp,
            EntityCommand::CreateEntity {
                name: stem.clone(),
                parent,
            },
        );
        let id = self
            .entity_model
            .as_ref()
            .and_then(|m| m.last_created);
        let Some(id) = id else {
            self.log(
                stamp,
                LogLevel::Error,
                "[project-instantiate] 创建实体后未回传 id",
            );
            return None;
        };

        // 2) 挂 Mesh 组件。
        self.entity_execute(
            stamp,
            EntityCommand::AddComponent {
                entity: id,
                kind: ComponentKind::Mesh,
            },
        );

        // 3) 真实文件路径写入组件：`volume=obj`，`segment`=**导入产物**的项目相对路径。
        self.entity_execute(
            stamp,
            EntityCommand::SetComponentProp {
                entity: id,
                kind: ComponentKind::Mesh,
                index: 0,
                field: "volume".to_string(),
                value: FieldValue::Text("obj".to_string()),
            },
        );
        self.entity_execute(
            stamp,
            EntityCommand::SetComponentProp {
                entity: id,
                kind: ComponentKind::Mesh,
                index: 0,
                field: "segment".to_string(),
                value: FieldValue::Text(segment.clone()),
            },
        );

        // 4) 场景视口投放时设置世界坐标（Hierarchy 投放保持局部原点）。
        if let Some(pos) = world_pos {
            self.entity_execute(
                stamp,
                EntityCommand::SetTransform {
                    entity: id,
                    pos,
                    yaw: 0.0,
                    scale: [1.0, 1.0, 1.0],
                },
            );
        }

        self.select_entity_id(id);
        self.scene_dirty = true;
        eprintln!(
            "[project-instantiate] rel={norm} mesh={segment} abs={} entity={id:?} parent={parent:?} pos={world_pos:?}",
            abs.display()
        );
        self.log(
            stamp,
            LogLevel::Ok,
            &format!("已实例化模型 {norm} → 实体「{stem}」，Mesh 指向 {segment}（Ctrl+S 保存）"),
        );
        Some(id)
    }

    /// AUTO_UI / 双击共用：把模型实例化到相机前方地面。
    pub(crate) fn instantiate_model_at_ground(&mut self, stamp: &str, rel: &str) -> Option<EntityId> {
        let pos = self.camera_ground_point(8.0);
        self.instantiate_model_asset(stamp, rel, None, Some(pos))
    }

    /// L（3D 收口）：把 `rel`（项目内任意位置的 obj/gltf/glb）导入成资产，
    /// 返回可绘制的**产物**相对路径（`assets/models/<id>/<id>.obj`）。
    ///
    /// 同名资产处理：源 sha256 一致 → 幂等覆盖（不重写任何文件）；不一致 → 换 `<id>-2`
    /// 落新资产，避免把别人的模型悄悄覆盖掉。
    fn import_model_for_instantiate(
        &mut self,
        stamp: &str,
        root: &std::path::Path,
        abs: &std::path::Path,
        rel: &str,
    ) -> Option<String> {
        let bytes = match std::fs::read(abs) {
            Ok(b) => b,
            Err(e) => {
                self.log(
                    stamp,
                    LogLevel::Error,
                    &format!("读模型失败 {rel}：{e}"),
                );
                return None;
            }
        };
        let sha = crate::asset_import::sha256_hex(&bytes);
        let stem = std::path::Path::new(rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("model")
            .to_string();
        let base = {
            let s = crate::asset_import::sanitize_id(&stem);
            if s.is_empty() {
                "model".to_string()
            } else {
                s
            }
        };
        let mut id = base.clone();
        let mut overwrite = false;
        let mut n = 1usize;
        loop {
            let manifest = root
                .join("assets")
                .join("models")
                .join(&id)
                .join("asset.json");
            if !manifest.is_file() {
                break;
            }
            let same = std::fs::read_to_string(&manifest)
                .ok()
                .and_then(|t| crate::editor_assetdb::parse_json(&t))
                .and_then(|v| {
                    v.get("source")
                        .and_then(|s| s.get("sha256"))
                        .and_then(|x| x.as_str())
                        .map(str::to_string)
                })
                .map(|s| s == sha)
                .unwrap_or(false);
            if same {
                overwrite = true;
                break;
            }
            n += 1;
            id = format!("{base}-{n}");
            if n > 99 {
                break;
            }
        }

        let mut req = crate::asset_import::ImportRequest::new(root, abs, id.clone());
        req.overwrite = overwrite;
        match crate::asset_import::import_model(&req) {
            Ok(rec) => {
                eprintln!("[model-import] {}", rec.line());
                self.log(
                    stamp,
                    LogLevel::Ok,
                    &format!(
                        "已导入模型 {rel} → {}（{} 三角形 / {} 顶点 / {} 材质{}）",
                        rec.dir_rel,
                        rec.tris,
                        rec.verts,
                        rec.materials.len(),
                        if rec.unchanged { "，源未变未重写" } else { "" }
                    ),
                );
                Some(rec.obj_rel)
            }
            Err(e) => {
                self.log(stamp, LogLevel::Error, &format!("模型导入失败 {rel}：{e}"));
                eprintln!("[model-import] failed rel={rel} err={e}");
                None
            }
        }
    }

    /// 是否预制体资产（`prefabs/*.bscene` 模板，或历史 `.bprefab`）。
    fn is_prefab_rel(rel: &str) -> bool {
        let lower = rel.replace('\\', "/").to_ascii_lowercase();
        (lower.starts_with("prefabs/") && lower.ends_with(".bscene"))
            || lower.ends_with(".bprefab")
    }

    /// J（3D 收口）：从预制体文件实例化到当前场景（可撤销：一条 `InstantiatePrefab`）。
    ///
    /// 用户验收口径：实体数 +N、组件字段与源一致、保存重开仍在；实例化出来的
    /// 实体是普通实体，子节点照常可编辑（模板只是"拷贝一份"的语法糖）。
    fn instantiate_prefab_asset(
        &mut self,
        stamp: &str,
        rel: &str,
        parent: Option<EntityId>,
        world_pos: Option<[f32; 3]>,
    ) -> Option<EntityId> {
        let norm = rel.replace('\\', "/");
        let abs = match self.resolve_project_asset_file(&norm) {
            Some(p) => p,
            None => {
                self.log(
                    stamp,
                    LogLevel::Error,
                    &format!("预制体文件不存在，无法实例化：{norm}"),
                );
                eprintln!("[prefab] file missing: {norm}");
                return None;
            }
        };
        let prefab = match crate::entity_ui::EditorModel::prefab_from_file(&abs) {
            Ok(p) => p,
            Err(e) => {
                self.log(
                    stamp,
                    LogLevel::Error,
                    &format!("预制体解析失败 {norm}：{e}"),
                );
                eprintln!("[prefab] parse failed: {norm}: {e}");
                return None;
            }
        };
        let node_count = prefab.nodes.len();
        let before = self
            .entity_model
            .as_ref()
            .map(|m| m.world.entities.len())
            .unwrap_or(0);
        let cmd = EntityCommand::InstantiatePrefab {
            prefab,
            parent,
        };
        let res = self
            .entity_model
            .as_mut()
            .map(|m| self.entity_history.execute(m, cmd));
        let id = match res {
            Some(Ok(())) => self.entity_model.as_ref().and_then(|m| m.last_created),
            Some(Err(e)) => {
                self.log(stamp, LogLevel::Error, &format!("实例化预制体失败：{e}"));
                return None;
            }
            None => {
                self.log(stamp, LogLevel::Error, "实例化预制体失败：实体模型未启用");
                return None;
            }
        };
        let after = self
            .entity_model
            .as_ref()
            .map(|m| m.world.entities.len())
            .unwrap_or(before);
        if let (Some(root), Some(pos)) = (id, world_pos) {
            self.entity_execute(
                stamp,
                EntityCommand::SetTransform {
                    entity: root,
                    pos,
                    yaw: 0.0,
                    scale: [1.0, 1.0, 1.0],
                },
            );
        }
        if let Some(root) = id {
            self.select_entity_id(root);
            self.expand_ancestors(root);
        }
        self.scene_dirty = true;
        eprintln!(
            "[prefab] instantiate rel={norm} nodes={node_count} entities {before}->{after} root={:?} parent={parent:?}",
            id
        );
        self.log(
            stamp,
            LogLevel::Ok,
            &format!(
                "已实例化预制体 {norm}（{node_count} 节点，实体数 {before}→{after}），Ctrl+S 保存场景"
            ),
        );
        id
    }

    /// 拖放落点解析：Hierarchy 行=父实体（空白=根）；Scene 视口=地面交点（根级）。
    fn project_drop_target(&self, mouse: Vec2) -> (Option<EntityId>, Option<[f32; 3]>) {
        if let Some(h) = &self.last_hierarchy {
            if h.panel.contains(mouse) {
                let parent = h
                    .rows
                    .iter()
                    .find(|r| r.row.contains(mouse))
                    .map(|r| r.entity);
                return (parent, None);
            }
        }
        if let Some(vp) = self.last_viewport {
            if vp.contains(mouse) {
                let cam = self.editor_camera_descriptor().unwrap_or_else(|| self.editor_cam.descriptor());
                let (origin, dir) = screen_ray(vp, mouse, cam);
                let t = if dir.y < -1e-4 {
                    (-origin.y) / dir.y
                } else {
                    10.0
                };
                let t = t.max(0.5);
                let p = origin + dir * t;
                return (None, Some([p.x, 0.0, p.z]));
            }
        }
        (None, None)
    }

    /// 每帧面板绘制前推进 Project 拖拽生命周期（按下候选→移动阈值→松开投放）。
    /// 单击/双击不在此消费：仍由 Project 面板自身的按下/双击逻辑处理。
    fn update_project_drag(&mut self, ui: &Ui, stamp: &str, blocked: bool) {
        if self.is_playing() || blocked {
            if self.project_drag.is_some() {
                self.project_drag = None;
            }
            return;
        }
        let mouse = ui.input.mouse;

        if ui.input.mouse_pressed[0] && self.project_drag.is_none() {
            if let Some((rel, _)) = self
                .project_row_rects
                .iter()
                .rev()
                .find(|(_, r)| r.contains(mouse))
            {
                self.project_drag = Some(ProjectDragState {
                    rel: rel.clone(),
                    start: mouse,
                    active: false,
                });
            }
        }

        if ui.input.mouse_down[0] {
            let Some(drag) = self.project_drag.as_mut() else {
                return;
            };
            if !drag.active && (mouse - drag.start).length_sq() > 25.0 {
                drag.active = true;
                eprintln!(
                    "[project-drag] begin rel={} at=({:.0},{:.0})",
                    drag.rel, mouse.x, mouse.y
                );
            }
            return;
        }

        // 左键已松开：激活过才是投放；否则视为普通点击（交给面板）。
        let (rel, was_active) = {
            let Some(drag) = self.project_drag.as_ref() else {
                return;
            };
            (drag.rel.clone(), drag.active)
        };
        self.project_drag = None;
        if !was_active {
            return;
        }

        let (parent, pos) = self.project_drop_target(mouse);
        eprintln!(
            "[project-drag] drop rel={rel} mouse=({:.0},{:.0}) parent={parent:?} pos={pos:?}",
            mouse.x, mouse.y
        );
        self.instantiate_model_asset(stamp, &rel, parent, pos);
    }

    /// 拖拽中跟随鼠标的浮动提示（最上层绘制）。
    fn draw_project_drag_overlay(&self, ui: &mut Ui, w: f32, h: f32) {
        let Some(drag) = &self.project_drag else {
            return;
        };
        if !drag.active {
            return;
        }
        let mouse = ui.input.mouse;
        let label = format!("松开以实例化：{}", drag.rel);
        let bw = 300.0_f32;
        let bh = 24.0_f32;
        let x = (mouse.x + 14.0).min(w - bw - 8.0).max(8.0);
        let y = (mouse.y + 14.0).min(h - bh - 8.0).max(8.0);
        let r = Rect::new(x, y, bw, bh);
        ui.fb.rounded_rect(r, 4.0, BG_RAISED);
        ui.fb.round_outline(r, 4.0, 1.0, ACCENT);
        ui.text(r.x + 8.0, r.y + 6.0, &label, 11.0, TEXT);
    }

    /// Project 资产库中的模型条目（供 Mesh 检查器选择弹窗）。
    fn mesh_picker_models(&mut self) -> Vec<String> {
        // 资产库只在 Project 标签绘制时惰性扫描；Mesh 选择器可在未打开 Project
        // 标签时从 Inspector 唤起，因此这里先确保已扫描，避免弹窗为空。
        self.ensure_project_db();
        let mut out = Vec::new();
        if let Some(db) = &self.project_db {
            for e in db.entries() {
                // 目录资产（asset.json）按 AssetKind::Model 收录；平铺 *.obj 可能
                // 不被标成 Model，再按真实扩展名兜底，与双击实例化同一判定。
                let is_model = matches!(e.kind, crate::asset_db::AssetKind::Model)
                    || Self::is_renderable_model_rel(&e.rel);
                if is_model {
                    out.push(e.rel.clone());
                }
            }
        }
        out.sort();
        out
    }

    /// 打开/切换 Mesh 模型选择弹窗。`right_bound`/`bottom_bound` 为检查器（或屏幕）
    /// 的逻辑右/下缘，用于在锚点靠近边缘时向左/向上翻转，避免弹窗超出窗口点不到。
    fn toggle_mesh_picker(
        &mut self,
        entity: EntityId,
        anchor: Rect,
        right_bound: f32,
        bottom_bound: f32,
    ) {
        if let Some(st) = &self.mesh_picker {
            if st.entity == entity {
                self.mesh_picker = None;
                return;
            }
        }
        let models = self.mesh_picker_models();
        let row_h = 22.0_f32;
        let panel_w = 320.0_f32;
        let max_h = 260.0_f32;
        let panel_h = (models.len() as f32 * row_h + 30.0).clamp(54.0, max_h);
        let mut x = anchor.x;
        if x + panel_w > right_bound - 4.0 {
            x = (right_bound - panel_w - 4.0).max(4.0);
        }
        let mut y = anchor.bottom() + 2.0;
        if y + panel_h > bottom_bound - 4.0 {
            y = (anchor.y - panel_h - 2.0).max(4.0);
        }
        let panel = Rect::new(x, y, panel_w, panel_h);
        let mut rows = Vec::new();
        let mut ry = panel.y + 24.0;
        for rel in &models {
            let rr = Rect::new(panel.x + 6.0, ry, panel.w - 12.0, row_h - 3.0);
            rows.push((rel.clone(), rr));
            ry += row_h;
        }
        self.mesh_picker = Some(MeshPickerState {
            entity,
            anchor,
            panel,
            rows,
            scroll: 0.0,
            content_h: 24.0 + models.len() as f32 * row_h,
            models,
        });
    }

    /// 弹窗鼠标按下命中：返回 true 表示本次按下已被弹窗消费（不再触发字段编辑）。
    fn mesh_picker_click(&mut self, stamp: &str, mouse: Vec2) -> bool {
        let Some(st) = self.mesh_picker.clone() else {
            return false;
        };
        if let Some((rel, _)) = st
            .rows
            .iter()
            .find(|(_, r)| r.contains(mouse) && st.panel.contains(r.center()))
        {
            let entity = st.entity;
            let rel = rel.clone();
            self.choose_mesh_model(stamp, entity, &rel);
            return true;
        }
        if !st.panel.contains(mouse) {
            self.mesh_picker = None;
        }
        true
    }

    /// 把选中的模型路径真实写入 Mesh 组件（volume=obj / segment=项目相对路径）。
    fn choose_mesh_model(&mut self, stamp: &str, entity: EntityId, rel: &str) {
        let norm = rel.replace('\\', "/");
        let ext = std::path::Path::new(&norm)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        if ext == "obj" {
            self.entity_execute(
                stamp,
                EntityCommand::SetComponentProp {
                    entity,
                    kind: ComponentKind::Mesh,
                    index: 0,
                    field: "volume".to_string(),
                    value: FieldValue::Text("obj".to_string()),
                },
            );
        }
        self.entity_execute(
            stamp,
            EntityCommand::SetComponentProp {
                entity,
                kind: ComponentKind::Mesh,
                index: 0,
                field: "segment".to_string(),
                value: FieldValue::Text(norm.clone()),
            },
        );
        self.mesh_picker = None;
        self.scene_dirty = true;
        self.save_entity_scene(stamp);
        eprintln!("[mesh-pick] entity={entity:?} segment={norm}");
        self.log(
            stamp,
            LogLevel::Ok,
            &format!("Mesh 模型路径已写入：{norm}（Ctrl+S 可再次保存）"),
        );
    }

    /// 绘制 Mesh 模型选择弹窗（在检查器裁剪之外、所有面板之上）。
    fn draw_mesh_picker(&mut self, ui: &mut Ui) {
        // 选中实体变化/被删除时关闭，避免弹窗指向失效实体。
        let stale = self
            .mesh_picker
            .as_ref()
            .map(|st| self.entity_selection != Some(st.entity))
            .unwrap_or(false);
        if stale {
            self.mesh_picker = None;
        }
        let Some(mut st) = self.mesh_picker.clone() else {
            return;
        };
        // 检查器绘制时设置了内容裁剪；弹窗是跨面板浮层，必须先解除裁剪，
        // 否则左缘会被检查器内容区切掉。
        ui.fb.reset_clip();
        ui.fb.rounded_rect(st.panel, 5.0, BG_PANEL_HEAD);
        ui.fb.round_outline(st.panel, 5.0, 1.0, BORDER_STRONG);
        ui.text(
            st.panel.x + 10.0,
            st.panel.y + 6.0,
            "选择模型（写入 Mesh 路径）",
            11.0,
            TEXT_DIM,
        );
        if st.rows.is_empty() {
            ui.text(
                st.panel.x + 10.0,
                st.panel.y + 30.0,
                "项目内未发现模型文件（.obj/.fbx/.gltf/.glb）",
                11.0,
                TEXT_FAINT,
            );
            return;
        }
        // 行列表可能比面板高（模型多）：滚轮 + 裁剪，且面板外的行不许被点到。
        let list_r = Rect::new(
            st.panel.x + 4.0,
            st.panel.y + 22.0,
            st.panel.w - 8.0,
            st.panel.h - 26.0,
        );
        let content_h = st.content_h.max(list_r.h);
        let mut st_scroll = st.scroll;
        if list_wheel(ui, list_r, content_h, &mut st_scroll) {
            // 消费了就重算行位置（`st` 是克隆，写回 self）。
            let row_h = 22.0;
            let mut rows = Vec::new();
            let mut ry = list_r.y + 2.0 - st_scroll;
            for rel in &st.models {
                let rr = Rect::new(st.panel.x + 6.0, ry, st.panel.w - 12.0, row_h - 3.0);
                rows.push((rel.clone(), rr));
                ry += row_h;
            }
            if let Some(st2) = self.mesh_picker.as_mut() {
                st2.scroll = st_scroll;
                st2.rows = rows.clone();
            }
            st.rows = rows;
        } else if let Some(st2) = self.mesh_picker.as_mut() {
            st2.scroll = st_scroll;
        }
        ui.fb.set_clip(st.panel);
        for (rel, r) in &st.rows {
            if r.bottom() < list_r.y || r.y > list_r.bottom() {
                continue;
            }
            let hover = r.contains(ui.input.mouse) && list_r.contains(ui.input.mouse);
            if hover {
                ui.fb.rounded_rect(*r, 3.0, BG_RAISED);
            }
            ui.text_ellipsis(
                r.x + 8.0,
                r.y + 5.0,
                r.w - 16.0,
                rel,
                11.0,
                if hover { TEXT } else { TEXT_DIM },
            );
        }
        ui.fb.reset_clip();
    }

    /// 打开 Project 空白/条目右键菜单（Unity：空白 = Create 子菜单；条目 = 资产操作）。
    fn open_project_ctx(&mut self, at: Vec2, target: Option<String>) {
        let (scope, items) = match target {
            None => (
                CtxScope::ProjectBlank,
                vec![
                    CtxItem::sub(
                        "新建",
                        "",
                        vec![
                            CtxItem::new("文件夹", "proj_new_folder"),
                            CtxItem::new("C# 脚本", "proj_new_cs"),
                            CtxItem::new("BECF 脚本", "proj_new_becf"),
                            CtxItem::new("Lua 脚本", "proj_new_lua"),
                            CtxItem::new("Python 脚本", "proj_new_py"),
                        ],
                    ),
                    CtxItem::sep(),
                    CtxItem::new("从文件夹导入…", "proj_import"),
                    // 2D 收口（2026-12-14）：单/多文件导入（也可把文件直接拖进本面板）。
                    CtxItem::new("导入资产文件…", "proj_import_files"),
                    CtxItem::new("在资源管理器中显示", "proj_reveal_root"),
                ],
            ),
            Some(_) => {
                // J：预制体条目多一条「实例化到场景」；2D 收口：png 条目多一条
                // 「创建 Sprite 实体」。其它条目只有常规资产操作。
                let sel = self.project_sel.clone().unwrap_or_default();
                let is_prefab = Self::is_prefab_rel(&sel);
                let mut items = Vec::new();
                if is_prefab {
                    items.push(CtxItem::new("实例化到场景", "proj_instantiate_prefab"));
                    items.push(CtxItem::sep());
                }
                // 五格式贴图（png/jpg/jpeg/bmp/tga，大小写不敏感；解码按魔数优先）→
                // 「创建 Sprite 实体」。第三轮收口：门控从「只认 .png」改为与
                // `create_sprite_from_texture` / 教程完全一致的白名单 `sprite_texture_ok`，
                // 不再是「能力支持五格式、右键只给 png」的口径打架。
                if sprite_texture_ok(&sel) {
                    items.push(CtxItem::new("创建 Sprite 实体", "proj_new_sprite"));
                    items.push(CtxItem::sep());
                }
                items.extend([
                    CtxItem::new("重命名", "proj_rename"),
                    CtxItem::new("删除", "proj_delete"),
                    CtxItem::sep(),
                    CtxItem::new("重新导入", "proj_reimport"),
                    CtxItem::new("在资源管理器中显示", "proj_reveal"),
                ]);
                (CtxScope::ProjectEntry(0), items)
            }
        };
        self.ctx_menu = Some(CtxMenu {
            scope,
            anchor: at,
            items,
            panel: Rect::new(at.x, at.y, 0.0, 0.0),
            open_sub: None,
            sub_panel: Rect::new(at.x, at.y, 0.0, 0.0),
            opened_frame: self.frame_count,
        });
    }

    /// 新建条目的目标目录：选中目录就用它，选中文件则用其父目录，否则项目根。
    fn project_target_dir(&self) -> String {
        let Some(sel) = &self.project_sel else {
            return String::new();
        };
        if std::path::Path::new(sel).extension().is_none() {
            sel.clone()
        } else {
            sel.rsplit_once('/')
                .map(|(dir, _)| dir.to_string())
                .unwrap_or_default()
        }
    }

    fn project_dialog_open(&mut self, kind: ProjectDialogKind) {
        let mut dir = self.project_target_dir();
        // 没选中任何目录时新建脚本落到 `scripts/`（AssetDb 的扫描目录之一），
        // 否则文件写在项目根、面板里看不见（AssetDb 只扫 assets/scenes/scripts/prefabs）。
        if dir.is_empty() && matches!(kind, ProjectDialogKind::NewScript(_)) {
            dir = "scripts".to_string();
        }
        let (name, target) = match kind {
            ProjectDialogKind::Rename | ProjectDialogKind::Delete => {
                let sel = self.project_sel.clone().unwrap_or_default();
                let name = sel
                    .rsplit_once('/')
                    .map(|(_, n)| n.to_string())
                    .unwrap_or_else(|| sel.clone());
                (name, sel)
            }
            // J：预制体名字默认取实体名（去掉空白/非法字符），落 `prefabs/`。
            ProjectDialogKind::NewPrefab(entity) => {
                dir = "prefabs".to_string();
                let raw = self
                    .entity_model
                    .as_ref()
                    .and_then(|m| m.world.get(entity))
                    .map(|e| e.name.clone())
                    .unwrap_or_else(|| "Prefab".to_string());
                let cleaned: String = raw
                    .chars()
                    .map(|c| {
                        if c.is_alphanumeric() || c == '_' || c == '-' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let stem = if cleaned.trim_matches('_').is_empty() {
                    "Prefab".to_string()
                } else {
                    cleaned
                };
                (stem, String::new())
            }
            _ => (String::new(), String::new()),
        };
        self.project_dialog = Some(ProjectDialog {
            kind,
            dir,
            name,
            target,
            error: None,
        });
        self.set_editor_text_focused(true);
    }

    /// 在资源管理器里定位（Unity：Reveal in Explorer / Show in Explorer）。
    fn project_reveal(&mut self, path: &std::path::Path) {
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("explorer")
                .arg("/select,")
                .arg(path)
                .spawn();
        }
        #[cfg(not(windows))]
        {
            let dir = if path.is_dir() {
                path
            } else {
                path.parent().unwrap_or(path)
            };
            let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
        }
    }

    /// 弹原生对话框从文件夹导入资产：把支持的源文件复制进 `assets/imported/<文件夹名>/`。
    ///
    /// 这是「真导入」而非转换：复制 + 重扫资产库，文件保持原格式（与 Unity 的
    /// Import New Asset 一样不改源文件；模型/音频的转换流水线仍走既有 `asset_import`）。
    fn project_import_from_folder(&mut self, stamp: &str) {
        let Some(root) = self.project_root.clone() else {
            return;
        };
        let Some(src) = crate::folder_picker::pick_folder("选择要导入资产的文件夹", "") else {
            return;
        };
        let Some(name) = src.file_name().map(|n| n.to_string_lossy().to_string()) else {
            return;
        };
        let dst = root.join("assets").join("imported").join(&name);
        if let Err(e) = std::fs::create_dir_all(&dst) {
            self.log(stamp, LogLevel::Error, &format!("[project] 创建导入目录失败: {e}"));
            return;
        }
        let mut copied = 0usize;
        if let Ok(rd) = std::fs::read_dir(&src) {
            for entry in rd.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let Some(fname) = p.file_name() else { continue };
                if std::fs::copy(&p, dst.join(fname)).is_ok() {
                    copied += 1;
                }
            }
        }
        self.refresh_project_db();
        let rel = format!("assets/imported/{name}");
        self.project_expanded.insert(rel.clone());
        self.project_sel = Some(rel);
        self.log(
            stamp,
            LogLevel::Ok,
            &format!("[project] 已导入 {copied} 个文件 → assets/imported/{name}"),
        );
    }

    /// 2D 收口（2026-12-14）：**单文件 / 多文件**导入（原生文件对话框）。
    ///
    /// 与目录导入同口径：源文件原样复制进 `assets/imported/`（不改源、不转格式），
    /// 重名自动改名 `name_1.ext`（不静默覆盖用户文件）。返回成功复制的项目相对路径。
    /// 对外入口（AUTO_UI 验收钩子 `pickfiles` 用）：等价右键「导入资产文件…」。
    pub(crate) fn open_import_files_dialog(&mut self, stamp: &str) {
        self.project_import_files_dialog(stamp);
    }

    fn project_import_files_dialog(&mut self, stamp: &str) {
        let picked = crate::folder_picker::pick_files(
            "选择要导入的资产文件",
            &[
                ("图片 (PNG/JPG/BMP/TGA)", "*.png;*.jpg;*.jpeg;*.bmp;*.tga"),
                ("音频 (OGG/WAV)", "*.ogg;*.wav"),
                ("字体 (TTF/OTF)", "*.ttf;*.otf"),
                ("模型 (OBJ/GLB/GLTF)", "*.obj;*.glb;*.gltf"),
                ("所有文件", "*.*"),
            ],
        );
        // 2026-12-14：原生对话框"打开失败"必须打红字（以前一律当取消，静默吞错）。
        let paths = match picked {
            Ok(Some(v)) => v,
            Ok(None) => return,
            Err(e) => {
                self.log(
                    stamp,
                    LogLevel::Error,
                    &format!("[project] 打开文件对话框失败：{e}"),
                );
                return;
            }
        };
        let out = self.project_import_files(stamp, &paths);
        if out.is_empty() {
            self.log(stamp, LogLevel::Warn, "[project] 单文件导入：没有成功复制的文件");
        }
    }

    /// 把一组磁盘文件复制进 `assets/imported/`（单文件导入 / 拖拽共用这一条路径）。
    ///
    /// 目录会被递归展开（拖整个文件夹 = 目录导入）。返回项目相对路径列表。
    pub(crate) fn project_import_files(
        &mut self,
        stamp: &str,
        paths: &[PathBuf],
    ) -> Vec<String> {
        let Some(root) = self.project_root.clone() else {
            return Vec::new();
        };
        let dst_dir = root.join("assets").join("imported");
        if let Err(e) = std::fs::create_dir_all(&dst_dir) {
            self.log(
                stamp,
                LogLevel::Error,
                &format!("[project] 创建导入目录失败: {e}"),
            );
            return Vec::new();
        }
        let mut out: Vec<String> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        for p in paths {
            if p.is_dir() {
                // 拖文件夹 = 目录导入：整棵子树的文件平铺进同名子目录。
                let Some(name) = p.file_name().map(|n| n.to_string_lossy().to_string()) else {
                    continue;
                };
                let dir_dst = dst_dir.join(&name);
                let _ = std::fs::create_dir_all(&dir_dst);
                if let Ok(rd) = std::fs::read_dir(p) {
                    for entry in rd.flatten() {
                        let src = entry.path();
                        if !src.is_file() {
                            continue;
                        }
                        let Some(fname) = src.file_name() else { continue };
                        match std::fs::copy(&src, dir_dst.join(fname)) {
                            Ok(_) => out.push(format!(
                                "assets/imported/{name}/{}",
                                fname.to_string_lossy()
                            )),
                            Err(e) => failed.push(format!("{}: {e}", src.display())),
                        }
                    }
                }
                continue;
            }
            if !p.is_file() {
                failed.push(format!("{}: 不存在或不是文件", p.display()));
                continue;
            }
            let Some(fname) = p.file_name().map(|n| n.to_string_lossy().to_string()) else {
                continue;
            };
            // 重名不覆盖：`bird.png` → `bird_1.png`（Unity 也会拒绝静默覆盖）。
            let stem = std::path::Path::new(&fname)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| fname.clone());
            let ext = std::path::Path::new(&fname)
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            // L（3D 收口）：不支持的模型格式在**拖入/导入**这一步就红字拒绝，
            // 不复制进项目、不制造"看起来导进来了其实不能渲染"的假成功。
            if let Some(hint) = unsupported_model_hint(&ext) {
                self.log(
                    stamp,
                    LogLevel::Error,
                    &format!("[project] 不支持导入 {fname}：{hint}"),
                );
                eprintln!(
                    "[project-import] reject {} ext={ext}（请转 glTF/OBJ）",
                    p.display()
                );
                continue;
            }
            let mut target = dst_dir.join(&fname);
            let mut n = 1usize;
            while target.exists() {
                let alt = if ext.is_empty() {
                    format!("{stem}_{n}")
                } else {
                    format!("{stem}_{n}.{ext}")
                };
                target = dst_dir.join(alt);
                n += 1;
                if n > 999 {
                    break;
                }
            }
            match std::fs::copy(p, &target) {
                Ok(_) => {
                    // 文本 glTF 的几何常常外挂在同目录 `.bin`：一起搬过来，否则
                    // `import_model` 解析时会报"缺 .bin"（源目录不在项目里了）。
                    if ext == "gltf" {
                        if let Some(src_dir) = p.parent() {
                            if let Ok(rd) = std::fs::read_dir(src_dir) {
                                for sib in rd.flatten() {
                                    let sp = sib.path();
                                    let is_bin = sp
                                        .extension()
                                        .map(|e| e.eq_ignore_ascii_case("bin"))
                                        .unwrap_or(false);
                                    if !sp.is_file() || !is_bin {
                                        continue;
                                    }
                                    if let Some(n) = sp.file_name() {
                                        let _ = std::fs::copy(&sp, dst_dir.join(n));
                                    }
                                }
                            }
                        }
                    }
                    if let Some(name) = target.file_name().map(|n| n.to_string_lossy().to_string())
                    {
                        out.push(format!("assets/imported/{name}"));
                    }
                }
                Err(e) => failed.push(format!("{}: {e}", p.display())),
            }
        }
        for f in &failed {
            self.log(stamp, LogLevel::Error, &format!("[project] 导入失败 {f}"));
        }
        if !out.is_empty() {
            self.refresh_project_db();
            self.project_expanded.insert("assets/imported".to_string());
            self.project_sel = out.last().cloned();
            self.log(
                stamp,
                LogLevel::Ok,
                &format!(
                    "[project] 已导入 {} 个文件 → assets/imported/（最后一个 {}）",
                    out.len(),
                    out.last().cloned().unwrap_or_default()
                ),
            );
            eprintln!("[project-import] files={} first={}", out.len(), out[0]);
        }
        out
    }

    /// 2D 收口（2026-12-14）：新建场景（默认相机 + 落 `scenes/<name>.bscene`
    /// + 写进 `project.json` 的 `scenes` 列表 + 切到新场景）。
    ///
    /// 场景内容与「新建项目」同源：2D 项目给正交主相机（+ 脚手架里的 Sprite 占位节点），
    /// 3D 项目给主相机 + 平行光。**不改 `main_scene`**：那是打包入口场景，
    /// 新建一个空场景不应该悄悄改掉出包口径（Unity 的 Build Settings 同理）。
    pub(crate) fn new_scene(&mut self, stamp: &str, raw_name: &str) -> Result<String, String> {
        let root = self
            .project_root
            .clone()
            .ok_or_else(|| "未打开项目（没有 project_root）".to_string())?;
        let stem_raw = raw_name.trim().trim_end_matches(".bscene");
        let stem: String = stem_raw
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let stem = stem.trim_matches('_').to_string();
        if stem.is_empty() {
            return Err("场景名不能为空（只允许字母/数字/下划线/连字符）".to_string());
        }
        let rel = format!("scenes/{stem}.bscene");
        let path = root.join("scenes").join(format!("{stem}.bscene"));
        if path.exists() {
            return Err(format!("已存在：{rel}"));
        }
        let template = if self.mode_3d { "3d" } else { "2d" };
        let world = crate::scaffold::default_world_for(template, &stem);
        crate::scene_io::save_world_to_path(&world, &path)
            .map_err(|e| format!("写场景失败: {e}"))?;
        // 写清单的 scenes 列表（append，去重）。
        if let Err(e) = register_scene_in_manifest(&root, &rel) {
            self.log(stamp, LogLevel::Warn, &format!("[scene] 写 project.json 失败: {e}"));
        }
        // 切到新场景（Unity：新建即打开）。
        match self.open_scene_path(&path) {
            Ok(p) => eprintln!("[scene] 新建并打开 {}", p.display()),
            Err(e) => return Err(format!("已建好 {rel}，但打开失败: {e}")),
        }
        self.scene_dirty = false;
        self.log(
            stamp,
            LogLevel::Ok,
            &format!("[scene] 已新建场景 {rel}（模板 {template}，实体 {} 个）", world.entities.len()),
        );
        eprintln!(
            "[scene] new rel={rel} template={template} entities={}",
            world.entities.len()
        );
        Ok(rel)
    }

    /// 2D 收口（2026-12-14；2026-12-16 扩格式）：把一张贴图一步变成 Sprite 实体
    /// （Unity：拖图进场景即 Sprite）。
    ///
    /// 只接受能够解码的位图格式：PNG / JPG / JPEG / BMP / TGA。
    /// WebP / GIF / PSD 及无扩展名文件会被拒——`sprite2d::load_texture` 解不出来，
    /// 强行建实体只会得到一张空白精灵（还会让 `[sprite] missing=` 计数对不上）。
    pub(crate) fn create_sprite_from_texture(&mut self, stamp: &str, rel: &str) -> Option<EntityId> {
        let norm = rel.replace('\\', "/");
        let ext = std::path::Path::new(&norm)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if !sprite_texture_ok(&norm) {
            self.log(
                stamp,
                LogLevel::Error,
                &format!(
                    "[sprite] 贴图格式不支持：{norm}（支持 PNG/JPG/JPEG/BMP/TGA；WebP/GIF/PSD 请先转换）"
                ),
            );
            eprintln!("[sprite] unsupported texture ext={ext} rel={norm}");
            return None;
        }
        if self.resolve_project_asset_file(&norm).is_none() {
            self.log(stamp, LogLevel::Error, &format!("[sprite] 贴图文件不存在：{norm}"));
            return None;
        }
        let stem = std::path::Path::new(&norm)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "Sprite".to_string());
        self.entity_execute(
            stamp,
            EntityCommand::CreateEntity {
                name: stem.clone(),
                parent: None,
            },
        );
        let id = self.entity_model.as_ref().and_then(|m| m.last_created)?;
        self.entity_execute(
            stamp,
            EntityCommand::AddComponent {
                entity: id,
                kind: ComponentKind::Sprite,
            },
        );
        // 贴图路径 + Unity 口径默认值（PPU 100 / 中心轴心 / Default 层 / order 0）。
        for (field, value) in [
            ("texture", FieldValue::Text(norm.clone())),
            ("pixels_per_unit", FieldValue::F32(100.0)),
            (
                "pivot",
                FieldValue::Vec2([0.5, 0.5]),
            ),
            ("sorting_layer", FieldValue::Text("Default".to_string())),
            ("order", FieldValue::I32(0)),
        ] {
            self.entity_execute(
                stamp,
                EntityCommand::SetComponentProp {
                    entity: id,
                    kind: ComponentKind::Sprite,
                    index: 0,
                    field: field.to_string(),
                    value,
                },
            );
        }
        // 落点：2D 放视口中心（立刻看得见）；3D 放相机前方地面。
        let pos = if self.mode_3d {
            self.camera_ground_point(8.0)
        } else {
            let (cx, cy) = self.view_center_world_2d();
            [cx, cy, 0.0]
        };
        self.entity_execute(
            stamp,
            EntityCommand::SetTransform {
                entity: id,
                pos,
                yaw: 0.0,
                scale: [1.0, 1.0, 1.0],
            },
        );
        self.select_entity_id(id);
        self.scene_dirty = true;
        eprintln!("[sprite] created entity={id:?} texture={norm} pos={pos:?}");
        self.log(
            stamp,
            LogLevel::Ok,
            &format!("[sprite] 已创建 Sprite 实体「{stem}」贴图 {norm}（PPU 100，Ctrl+S 保存）"),
        );
        Some(id)
    }

    /// 2D 收口（2026-12-14）：双击 png → 贴图预览弹窗（尺寸 + 实际像素 + 透明区）。
    ///
    /// 解码走与精灵渲染**同一条**解码器（`png_tex::decode_png`），所以预览里看到的
    /// 像素就是精灵会画出来的像素；解码失败也给红字，不弹空窗口。
    fn open_texture_preview(&mut self, stamp: &str, rel: &str) {
        let Some(path) = self.resolve_project_asset_file(rel) else {
            self.log(stamp, LogLevel::Error, &format!("[texture] 文件不存在：{rel}"));
            return;
        };
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                self.log(stamp, LogLevel::Error, &format!("[texture] 读文件失败 {rel}: {e}"));
                return;
            }
        };
        match becf_assets::import::png_tex::decode_png(&bytes, rel) {
            Ok(tex) => {
                let mut px = Vec::with_capacity((tex.width as usize) * (tex.height as usize));
                for chunk in tex.rgba.chunks_exact(4) {
                    let a = chunk[3];
                    if a < 8 {
                        px.push(0xFF00FF00); // blit 的透明键（整值比较，保留高位）
                    } else {
                        // 24 位 0xRRGGBB（`Color` 就是 24 位，高位不参与显示）。
                        px.push(
                            ((chunk[0] as u32) << 16)
                                | ((chunk[1] as u32) << 8)
                                | (chunk[2] as u32),
                        );
                    }
                }
                eprintln!("[texture] preview rel={rel} {}x{}", tex.width, tex.height);
                self.log(
                    stamp,
                    LogLevel::Info,
                    &format!("[texture] 预览 {rel}（{}x{}）", tex.width, tex.height),
                );
                self.tex_preview = Some(TexPreview {
                    rel: rel.to_string(),
                    w: tex.width,
                    h: tex.height,
                    px,
                    err: None,
                    armed: false,
                });
            }
            Err(e) => {
                eprintln!("[texture] decode failed rel={rel} err={e}");
                self.log(stamp, LogLevel::Error, &format!("[texture] 解码失败 {rel}: {e}"));
                self.tex_preview = Some(TexPreview {
                    rel: rel.to_string(),
                    w: 0,
                    h: 0,
                    px: Vec::new(),
                    err: Some(format!("{e}")),
                    armed: false,
                });
            }
        }
    }

    /// 贴图预览弹窗：Esc / 点窗内「关闭」/ 点窗外 都关。返回 true 表示本帧吃掉了输入
    /// （调用方据此不再往下处理拾取，避免点窗外顺手选中了背后的实体）。
    fn draw_tex_preview(&mut self, ui: &mut Ui, stamp: &str) -> bool {
        let Some(mut pv) = self.tex_preview.take() else {
            return false;
        };
        let scr = (ui.fb.width as f32, ui.fb.height as f32);
        let max_w = (scr.0 - 120.0).max(240.0);
        let max_h = (scr.1 - 140.0).max(200.0);
        let (iw, ih) = if pv.w == 0 || pv.h == 0 {
            (0.0, 0.0)
        } else {
            let s = (max_w / pv.w as f32).min(max_h / pv.h as f32).min(4.0);
            ((pv.w as f32 * s).max(1.0), (pv.h as f32 * s).max(1.0))
        };
        let pad = 14.0;
        let head = 26.0;
        let foot = 26.0;
        let w = iw + pad * 2.0;
        let h = head + ih + foot + pad;
        let card = Rect::new(
            ((scr.0 - w) * 0.5).max(8.0),
            ((scr.1 - h) * 0.5).max(8.0),
            w,
            h,
        );
        // 遮罩：点窗外即关。分作用域借用 fb，避免与 ui.text* 的 &mut ui 冲突。
        {
            let fb = &mut *ui.fb;
            fb.rect_a(Rect::new(0.0, 0.0, scr.0, scr.1), SHADOW, SHADOW_ALPHA);
            fb.rounded_rect(card, RADIUS_SM, BG_PANEL);
            fb.round_outline(card, RADIUS_SM, 1.0, BORDER_STRONG);
        }
        let title = if pv.err.is_some() {
            format!("贴图预览（解码失败）· {}", pv.rel)
        } else {
            format!("{} · {}x{}", pv.rel, pv.w, pv.h)
        };
        ui.text_ellipsis(card.x + pad, card.y + 7.0, card.w - pad * 2.0, &title, 11.0, TEXT_DIM);
        if let Some(err) = &pv.err {
            ui.text_ellipsis(
                card.x + pad,
                card.y + head + 8.0,
                card.w - pad * 2.0,
                &format!("红字：{err}"),
                11.0,
                ERR,
            );
        } else if !pv.px.is_empty() {
            // 棋盘格底 + 贴图（洋红键控掉透明，露出棋盘格 = 一眼看出哪块是透明的）。
            let img = Rect::new(card.x + pad, card.y + head, iw, ih);
            let sq = 8.0;
            let fb = &mut *ui.fb;
            let mut y = img.y;
            while y < img.bottom() {
                let mut x = img.x;
                while x < img.right() {
                    let dark = ((x - img.x) / sq).floor() as i32 + ((y - img.y) / sq).floor() as i32;
                    fb.rect(
                        Rect::new(
                            x,
                            y,
                            sq.min(img.right() - x),
                            sq.min(img.bottom() - y),
                        ),
                        if dark % 2 == 0 {
                            0x3A3A3E
                        } else {
                            0x4A4A4E
                        },
                    );
                    x += sq;
                }
                y += sq;
            }
            fb.blit(img, &pv.px, pv.w as usize, pv.h as usize);
            drop(fb);
        }
        let btn = Rect::new(card.right() - pad - 62.0, card.bottom() - foot, 62.0, 20.0);
        let hover = btn.contains(ui.input.mouse);
        ui.fb
            .rounded_rect(btn, RADIUS_SM, if hover { BG_HOVER } else { BG_RAISED });
        ui.text(btn.x + 16.0, btn.y + 3.0, "关闭 (Esc)", 11.0, TEXT_DIM);
        // P1（2026-12-14）：开窗那一帧不吃「点窗外」。
        // 项目面板在本帧里先于覆盖层绘制，双击 png 刚把 tex_preview 置上时
        // `mouse_pressed[0]` 还是那次双击的按下，且鼠标正停在项目面板（卡片外），
        // 不加这个门控弹窗会在同一帧把自己关掉（现象：贴图预览闪一帧就消失）。
        let click_out = pv.armed && ui.input.mouse_pressed[0] && !card.contains(ui.input.mouse);
        let click_btn = ui.input.mouse_pressed[0] && hover;
        let esc = ui.input.just_pressed(Key::Escape);
        if !(click_out || click_btn || esc) {
            pv.armed = true;
            self.tex_preview = Some(pv);
        } else {
            eprintln!("[texture] preview closed rel={}", pv.rel);
            // 同一条关闭也落到编辑器控制台：用户报「闪一下」时能直接在控制台对上日志。
            let why = if click_btn {
                "点「关闭」"
            } else if esc {
                "Esc"
            } else {
                "点窗外"
            };
            self.log(
                stamp,
                LogLevel::Info,
                &format!("[texture] 关闭贴图预览 {rel}（{why}）", rel = pv.rel),
            );
        }
        true
    }

    // ── 帮助 → 教程（2026-12-14）：唯一真源 = `crate::guides` 内嵌的 docs/*.md ─────

    /// 打开教程面板：默认选第一条；键盘焦点交给面板（搜索框吃 `Input::text`，
    /// 与脚本编辑器同一条输入通道，不新造键盘路径）。
    ///
    /// `pub(crate)`：`BECF_EDITOR_AUTO_UI` 的 `guides` op 用它做取证入口
    /// （等价于人工点「帮助 → 教程」）。
    pub(crate) fn open_guide_panel(&mut self, stamp: &str) {
        if crate::guides::GUIDES.is_empty() {
            self.log(stamp, LogLevel::Warn, "[guide] 内嵌教程为空（编译期 include_str! 未命中）");
            return;
        }
        self.guide_panel = Some(GuidePanel {
            sel: 0,
            scroll: 0.0,
            list_scroll: 0.0,
            query: String::new(),
            age: 0,
            cache_key: (usize::MAX, i32::MIN),
            lines: Vec::new(),
        });
        self.set_editor_text_focused(true);
        eprintln!(
            "[guide] panel open guides={} first={}",
            crate::guides::GUIDES.len(),
            crate::guides::GUIDES[0].id
        );
        self.log(
            stamp,
            LogLevel::Info,
            "帮助 → 教程：已打开（正文与 becf.exe --guide 是同一份内嵌文档）",
        );
    }

    /// 搜索过滤：id 或标题命中（大小写不敏感）。空查询 = 全部。
    fn guide_filtered(query: &str) -> Vec<usize> {
        let q = query.trim().to_lowercase();
        crate::guides::GUIDES
            .iter()
            .enumerate()
            .filter(|(_, g)| {
                q.is_empty()
                    || g.id.to_lowercase().contains(&q)
                    || g.title.to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// 行内标记清理：`**粗体**` / `` `代码` `` / `[文字](链接)` 只留文字。
    ///
    /// 面板是纯行级渲染（不引外部 Markdown 库），但**不能把 `**`/`#` 原样吐出来**，
    /// 所以这里的唯一职责就是把这些标记字符吃掉。
    fn guide_inline(s: &str) -> String {
        let cs: Vec<char> = s.chars().collect();
        let mut out = String::with_capacity(s.len());
        let mut i = 0;
        while i < cs.len() {
            match cs[i] {
                // `**…**`：丢掉成对的星号，保留单个 `*`（避免吃掉 `2*3`）。
                '*' if i + 1 < cs.len() && cs[i + 1] == '*' => {
                    i += 2;
                }
                // 行内代码的反引号：只去标记，留文字。
                '`' => {
                    i += 1;
                }
                // 图片 `![alt](路径)`：面板不画图，丢掉 `!` 按链接处理（只留 alt 文字）。
                '!' if i + 1 < cs.len() && cs[i + 1] == '[' => {
                    i += 1;
                }
                '[' => match cs[i + 1..].iter().position(|c| *c == ']') {
                    Some(rel) => {
                        let close = i + 1 + rel;
                        let text: String = cs[i + 1..close].iter().collect();
                        let mut j = close + 1;
                        if j < cs.len() && cs[j] == '(' {
                            if let Some(rp) = cs[j + 1..].iter().position(|c| *c == ')') {
                                j = j + 1 + rp + 1;
                            }
                        }
                        out.push_str(&text);
                        i = j;
                    }
                    None => {
                        out.push('[');
                        i += 1;
                    }
                },
                c => {
                    out.push(c);
                    i += 1;
                }
            }
        }
        out
    }

    fn guide_style_size(style: GuideStyle) -> f32 {
        match style {
            GuideStyle::H1 => FS_LG,
            GuideStyle::H2 => FS_MD,
            GuideStyle::H3 => FS_BASE,
            GuideStyle::Body | GuideStyle::List => 11.5,
            GuideStyle::Code | GuideStyle::Quote => FS_SM,
            GuideStyle::Gap | GuideStyle::Rule => FS_XS,
        }
    }

    fn guide_line_h(style: GuideStyle) -> f32 {
        match style {
            GuideStyle::H1 => 24.0,
            GuideStyle::H2 => 21.0,
            GuideStyle::H3 => 18.0,
            GuideStyle::Code | GuideStyle::Quote => 15.0,
            GuideStyle::Gap => 9.0,
            GuideStyle::Rule => 11.0,
            _ => 16.0,
        }
    }

    /// Markdown 原文 → 折好的渲染行（行级处理；`width` 是正文可用宽度）。
    ///
    /// 支持：`#`/`##`/`###` 标题（分级字号 + 伪加粗）、`-`/`1.` 列表（缩进 + 圆点）、
    /// ``` 代码块（等宽色块）、`>` 引用、`|` 表格行、`---` 分隔线；其余按段落折行。
    fn guide_render(text: &str, width: f32, ui: &mut Ui) -> Vec<GuideLine> {
        let mut out: Vec<GuideLine> = Vec::new();
        let mut in_code = false;
        for raw in text.lines() {
            let cleaned = strip_html_comments(raw);
            let line = cleaned.trim_end();
            let t = line.trim_start();
            if t.starts_with("```") {
                in_code = !in_code;
                continue; // 围栏本身不画，代码块靠底色区分
            }
            if in_code {
                // 代码块保留原始缩进（`line` 未 trim_start）。
                guide_push_lines(&mut out, line, GuideStyle::Code, 0.0, "", width, ui);
                continue;
            }
            if t.is_empty() {
                out.push(GuideLine {
                    text: String::new(),
                    style: GuideStyle::Gap,
                    indent: 0.0,
                    marker: String::new(),
                });
                continue;
            }
            // 教程里留的截图占位注释不该出现在面板里。
            if t.starts_with("<!--") {
                continue;
            }
            // 标题：`# ` / `## ` / `### ` / `#### `。
            let hashes = t.chars().take_while(|c| *c == '#').count();
            if (1..=4).contains(&hashes) {
                let rest: String = t.chars().skip(hashes).collect();
                if rest.starts_with(' ') {
                    let style = match hashes {
                        1 => GuideStyle::H1,
                        2 => GuideStyle::H2,
                        _ => GuideStyle::H3,
                    };
                    guide_push_lines(
                        &mut out,
                        &Self::guide_inline(rest.trim()),
                        style,
                        0.0,
                        "",
                        width,
                        ui,
                    );
                    continue;
                }
            }
            // 分隔线。
            if t == "---" || t == "***" || t == "___" {
                out.push(GuideLine {
                    text: String::new(),
                    style: GuideStyle::Rule,
                    indent: 0.0,
                    marker: String::new(),
                });
                continue;
            }
            // 无序列表。
            if t.starts_with("- ") || t.starts_with("* ") || t.starts_with('+') {
                let body = if t.starts_with('+') && !t.starts_with("+ ") {
                    &t[1..]
                } else {
                    &t[2..]
                };
                guide_push_lines(
                    &mut out,
                    &Self::guide_inline(body.trim()),
                    GuideStyle::List,
                    10.0,
                    "•",
                    width,
                    ui,
                );
                continue;
            }
            // 有序列表：`1. xxx`。
            let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                let rest: String = t.chars().skip(digits.len()).collect();
                if rest.starts_with(". ") {
                    let marker = format!("{digits}.");
                    guide_push_lines(
                        &mut out,
                        &Self::guide_inline(rest[2..].trim()),
                        GuideStyle::List,
                        10.0,
                        &marker,
                        width,
                        ui,
                    );
                    continue;
                }
            }
            // 引用块。
            if t.starts_with("> ") {
                let body = Self::guide_inline(t[2..].trim());
                if body.trim().is_empty() {
                    continue; // 整行只有一个已被抹掉的 HTML 注释
                }
                guide_push_lines(&mut out, &body, GuideStyle::Quote, 12.0, "", width, ui);
                continue;
            }
            // 表格行：`| a | b |` → 单元格用两个空格分隔；`---` 分隔行丢掉。
            if t.starts_with('|') {
                let cells: Vec<&str> = t.trim_matches('|').split('|').map(str::trim).collect();
                let is_sep = !cells.is_empty()
                    && cells
                        .iter()
                        .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' '));
                if is_sep {
                    continue;
                }
                let joined = cells
                    .iter()
                    .map(|c| Self::guide_inline(c))
                    .collect::<Vec<_>>()
                    .join("   ");
                guide_push_lines(&mut out, &joined, GuideStyle::Quote, 8.0, "", width, ui);
                continue;
            }
            // 普通段落。
            guide_push_lines(
                &mut out,
                &Self::guide_inline(t),
                GuideStyle::Body,
                0.0,
                "",
                width,
                ui,
            );
        }
        out
    }

    /// 教程面板（模态）：左列表 + 右正文 + 顶部搜索框；Esc / 关闭按钮 收起。
    ///
    /// 返回 true 表示这一帧面板存在（调用方据此不再往下处理视口拾取）。
    fn draw_guide_panel(&mut self, ui: &mut Ui, _stamp: &str) -> bool {
        let Some(mut p) = self.guide_panel.take() else {
            return false;
        };
        p.age = p.age.saturating_add(1);
        // `age <= 1` 的帧不响应鼠标：打开面板那一下的按下事件还在同一帧里，
        // 否则"点菜单 → 面板刚建好就被自己的 click_out/行点击 吃掉"。
        let mouse_ok = p.age > 1;
        let scr = (ui.fb.width as f32, ui.fb.height as f32);
        let w = (scr.0 * 0.76).clamp(760.0, (scr.0 - 48.0).max(760.0));
        let h = (scr.1 * 0.82).clamp(440.0, (scr.1 - 48.0).max(440.0));
        let card = Rect::new(
            ((scr.0 - w) * 0.5).max(6.0),
            ((scr.1 - h) * 0.5).max(6.0),
            w,
            h,
        );
        let head_h = 30.0;
        let search_h = 24.0;
        let foot_h = 22.0;
        let left_w = 216.0;
        let pad = 12.0;
        let col_y = card.y + head_h + 6.0 + search_h + 8.0;
        let col_h = (card.bottom() - foot_h - 8.0 - col_y).max(60.0);
        let list_r = Rect::new(card.x + pad, col_y, left_w, col_h);
        let body_r = Rect::new(
            list_r.right() + 10.0,
            col_y,
            (card.right() - pad) - (list_r.right() + 10.0),
            col_h,
        );

        // ---- 输入（先吃键，再画）----
        // 搜索框：复用脚本编辑器那条 `Input::text` 通道（`\u{8}` 是退格）。
        let q_before = p.query.clone();
        for c in ui.input.text.chars() {
            if c == '\u{8}' {
                p.query.pop();
            } else if !c.is_control() {
                p.query.push(c);
            }
        }
        if p.query != q_before {
            p.list_scroll = 0.0;
        }
        let filtered = Self::guide_filtered(&p.query);
        if !filtered.is_empty() && !filtered.contains(&p.sel) {
            p.sel = filtered[0];
            p.scroll = 0.0;
        }
        // ↑↓ 切条目（列表可见时才响应，避免与搜索框打字冲突）。
        if !filtered.is_empty() {
            let pos = filtered.iter().position(|i| *i == p.sel).unwrap_or(0);
            if ui.input.just_pressed(Key::Down) && pos + 1 < filtered.len() {
                p.sel = filtered[pos + 1];
                p.scroll = 0.0;
            }
            if ui.input.just_pressed(Key::Up) && pos > 0 {
                p.sel = filtered[pos - 1];
                p.scroll = 0.0;
            }
        }

        // ---- 底板 ----
        {
            let fb = &mut *ui.fb;
            fb.rect_a(Rect::new(0.0, 0.0, scr.0, scr.1), SHADOW, SHADOW_ALPHA);
            fb.rounded_rect(card, RADIUS, BG_PANEL);
            fb.round_outline(card, RADIUS, 1.0, BORDER_STRONG);
            fb.rect_xywh(card.x, card.y, card.w, head_h, BG_PANEL_HEAD);
        }
        let title = format!("教程 · {} 条（与 becf.exe --guide 同源）", crate::guides::GUIDES.len());
        ui.text_ellipsis(card.x + pad, card.y + 8.0, card.w - pad * 2.0 - 80.0, &title, FS_BASE, TEXT);
        // 关闭按钮（右上角）。
        let close_r = Rect::new(card.right() - pad - 62.0, card.y + 5.0, 62.0, 20.0);
        let close_hover = close_r.contains(ui.input.mouse);
        ui.fb.rounded_rect(
            close_r,
            RADIUS_SM,
            if close_hover { BG_HOVER } else { BG_RAISED },
        );
        ui.text(close_r.x + 9.0, close_r.y + 4.0, "关闭 (Esc)", FS_SM, TEXT_DIM);

        // 搜索框。
        let search_r = Rect::new(card.x + pad, card.y + head_h + 6.0, left_w, search_h);
        ui.fb.rounded_rect(search_r, RADIUS_SM, BG_INPUT);
        ui.fb.round_outline(search_r, RADIUS_SM, 1.0, BORDER);
        let shown = if p.query.is_empty() {
            "搜索 id / 标题…".to_string()
        } else {
            p.query.clone()
        };
        ui.text_ellipsis(
            search_r.x + 8.0,
            search_r.y + 6.0,
            search_r.w - 14.0,
            &shown,
            FS_SM,
            if p.query.is_empty() { TEXT_FAINT } else { TEXT },
        );
        ui.text(
            search_r.right() - 44.0,
            search_r.y + 6.0,
            &format!("{}/{}", filtered.len(), crate::guides::GUIDES.len()),
            FS_SM,
            TEXT_FAINT,
        );

        // ---- 左侧列表 ----
        let row_h = 40.0;
        let content_h = filtered.len() as f32 * row_h;
        list_wheel(ui, list_r, content_h, &mut p.list_scroll);
        let max_list = (content_h - list_r.h).max(0.0);
        p.list_scroll = p.list_scroll.clamp(0.0, max_list);
        {
            let fb = &mut *ui.fb;
            fb.rounded_rect(list_r, RADIUS_SM, BG_RAISED);
            fb.round_outline(list_r, RADIUS_SM, 1.0, BORDER);
            fb.set_clip(list_r);
        }
        let mut ry = list_r.y + 4.0 - p.list_scroll;
        for &gi in &filtered {
            let g = &crate::guides::GUIDES[gi];
            let rr = Rect::new(list_r.x + 1.0, ry, list_r.w - 2.0, row_h - 4.0);
            let hov = rr.contains(ui.input.mouse) && list_r.contains(ui.input.mouse);
            let sel = gi == p.sel;
            if sel {
                ui.fb.rounded_rect(rr, RADIUS_SM, BG_ACTIVE);
                ui.fb.rect_xywh(rr.x, rr.y, 2.0, rr.h, ACCENT);
            } else if hov {
                ui.fb.rounded_rect(rr, RADIUS_SM, BG_HOVER);
            }
            ui.text(rr.x + 10.0, rr.y + 4.0, g.id, FS_XS, if sel { ACCENT } else { TEXT_FAINT });
            ui.text_ellipsis(
                rr.x + 10.0,
                rr.y + 17.0,
                rr.w - 18.0,
                g.title,
                FS_SM,
                if sel { TEXT } else { TEXT_DIM },
            );
            if hov && mouse_ok && ui.input.mouse_pressed[0] {
                p.sel = gi;
                p.scroll = 0.0;
            }
            ry += row_h;
        }
        ui.fb.reset_clip();
        if filtered.is_empty() {
            ui.text(
                list_r.x + 12.0,
                list_r.y + 12.0,
                "没有匹配的教程",
                FS_SM,
                TEXT_FAINT,
            );
        }

        // ---- 右侧正文 ----
        let browse = &crate::guides::GUIDES[p.sel.min(crate::guides::GUIDES.len() - 1)];
        let text_w = (body_r.w - pad * 2.0).max(80.0);
        let key = (p.sel, text_w as i32);
        if p.cache_key != key {
            p.lines = Self::guide_render(browse.body, text_w, ui);
            p.cache_key = key;
        }
        let total_h: f32 = p.lines.iter().map(|l| Self::guide_line_h(l.style)).sum();
        list_wheel(ui, body_r, total_h, &mut p.scroll);
        p.scroll = p.scroll.clamp(0.0, (total_h - body_r.h).max(0.0));
        {
            let fb = &mut *ui.fb;
            fb.rounded_rect(body_r, RADIUS_SM, BG_DEEP);
            fb.round_outline(body_r, RADIUS_SM, 1.0, BORDER);
            fb.set_clip(body_r);
        }
        let mut y = body_r.y + 8.0 - p.scroll;
        for l in &p.lines {
            let lh = Self::guide_line_h(l.style);
            if y + lh < body_r.y {
                y += lh;
                continue;
            }
            if y > body_r.bottom() {
                break;
            }
            let size = Self::guide_style_size(l.style);
            let x = body_r.x + pad + l.indent;
            match l.style {
                GuideStyle::Gap => {}
                GuideStyle::Rule => {
                    ui.fb.rect_xywh(x, y + 4.0, text_w, 1.0, BORDER_STRONG);
                }
                GuideStyle::Code => {
                    // 等宽色块：整行底色 + 左侧强调条（字体只有一套，靠底色区分代码）。
                    ui.fb
                        .rect_xywh(body_r.x + pad - 4.0, y - 1.0, text_w + 8.0, lh, BG_INPUT);
                    ui.text(x, y, &l.text, size, 0x9FD8C4);
                }
                GuideStyle::Quote => {
                    ui.fb.rect_xywh(x - 6.0, y - 1.0, 2.0, lh - 2.0, BORDER_STRONG);
                    ui.text(x, y, &l.text, size, TEXT_MUTED);
                }
                GuideStyle::H1 => {
                    guide_draw_text(ui, x, y + 2.0, &l.text, size, TEXT, true);
                    ui.fb.rect_xywh(x, y + lh - 5.0, text_w, 1.0, ACCENT);
                }
                GuideStyle::H2 => guide_draw_text(ui, x, y + 2.0, &l.text, size, TEXT, true),
                GuideStyle::H3 => guide_draw_text(ui, x, y + 1.0, &l.text, size, TEXT_DIM, true),
                GuideStyle::List => {
                    if !l.marker.is_empty() {
                        ui.text(x - 10.0, y, &l.marker, size, ACCENT);
                    }
                    ui.text(x, y, &l.text, size, TEXT_DIM);
                }
                GuideStyle::Body => ui.text(x, y, &l.text, size, TEXT_DIM),
            }
            y += lh;
        }
        ui.fb.reset_clip();

        // 底部状态行。
        ui.text_ellipsis(
            card.x + pad,
            card.bottom() - 17.0,
            card.w - pad * 2.0,
            &format!(
                "{} · {} · 滚轮滚动 · ↑↓ 切换 · 搜索框输入过滤 · 命令行同源：becf.exe --guide {}",
                browse.id, browse.title, browse.id
            ),
            FS_XS,
            TEXT_FAINT,
        );

        // ---- 关闭判定 ----
        let esc = ui.input.just_pressed(Key::Escape);
        let click_out = mouse_ok && ui.input.mouse_pressed[0] && !card.contains(ui.input.mouse);
        let click_close = mouse_ok && ui.input.mouse_pressed[0] && close_hover;
        let closed = esc || click_out || click_close;
        if closed {
            // 焦点还给编辑器：否则 `editor_text_focused` 一直为真，视口键盘被吞。
            self.set_editor_text_focused(false);
            eprintln!("[guide] panel closed");
        } else {
            self.guide_panel = Some(p);
        }
        true
    }

    /// 2D Scene 视图中心的**世界坐标**（正交相机下 = 视图中心平面点）。
    fn view_center_world_2d(&self) -> (f32, f32) {
        match self.editor_camera_descriptor() {
            Some(cam) => (cam.eye.x, cam.eye.y),
            None => (0.0, 0.0),
        }
    }

    /// Project 面板主体（行、滚动、单击/双击/右键）。
    fn draw_project_panel(&mut self, ui: &mut Ui, r: Rect, stamp: &str) {
        let Some(root) = self.project_root.clone() else {
            return;
        };
        let rows = self.project_rows();
        let total = self.project_db.as_ref().map(|d| d.len()).unwrap_or(0);
        let title = format!(
            "{} · {} 个资产 · 右键新建",
            root.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "项目".to_string()),
            total
        );
        ui.text_ellipsis(r.x, r.y, r.w - 8.0, &title, 10.0, TEXT_FAINT);

        let list = Rect::new(r.x, r.y + 13.0, r.w, (r.h - 14.0).max(1.0));
        let row_h = 17.0;
        let view_rows = ((list.h / row_h).floor() as usize).max(1);
        let max_scroll = rows.len().saturating_sub(view_rows);
        if self.project_scroll > max_scroll {
            self.project_scroll = max_scroll;
        }
        if list.contains(ui.input.mouse) && ui.input.wheel != 0.0 {
            let step = if ui.input.wheel > 0.0 { -2isize } else { 2isize };
            let v = (self.project_scroll as isize + step).clamp(0, max_scroll as isize);
            self.project_scroll = v as usize;
        }

        let mut y = list.y;
        let mut hover_row: Option<ProjectRow> = None;
        // 记录可见文件行矩形，供下一帧拖放按下命中（目录不参与拖放实例化）。
        let mut file_rects: Vec<(String, Rect)> = Vec::new();
        for row in rows.iter().skip(self.project_scroll).take(view_rows) {
            // 行只在「标签区」响应（不用整行铺满面板宽度）：Unity 里 Project 列表右侧
            // 是空白区，右键那里出的是 Create 菜单。整行铺满会让空白右键全部落到
            // 「文件条目菜单」上（重命名/删除），拿不到新建入口。
            let row_w = (list.w * 0.6).clamp(160.0, 460.0);
            let rr = Rect::new(list.x, y, row_w, row_h);
            let hover = rr.contains(ui.input.mouse);
            let selected = self.project_sel.as_deref() == Some(row.rel.as_str());
            if selected {
                ui.fb.rect_a(rr, ACCENT, 26);
            } else if hover {
                ui.fb.rect_a(rr, BG_HOVER, 80);
            }
            let indent = list.x + 4.0 + row.depth as f32 * 12.0;
            if row.is_dir {
                let open = self.project_expanded.contains(&row.rel);
                ui.text(indent, y + 1.0, if open { "▾" } else { "▸" }, 10.0, TEXT_MUTED);
                ui.text_ellipsis(
                    indent + 12.0,
                    y + 1.0,
                    list.w - indent - 14.0,
                    &row.name,
                    11.0,
                    TEXT_DIM,
                );
            } else {
                file_rects.push((row.rel.clone(), rr));
                let (letter, tint) = project_file_badge(&row.name);
                ui.script_file(Vec2::new(indent + 10.0, y + row_h * 0.5), 14.0, letter, tint);
                ui.text_ellipsis(
                    indent + 20.0,
                    y + 1.0,
                    list.w - indent - 22.0,
                    &row.name,
                    11.0,
                    TEXT_MUTED,
                );
            }
            if hover {
                hover_row = Some(row.clone());
            }
            y += row_h;
        }
        self.project_row_rects = file_rects;

        if let Some(row) = hover_row {
            if ui.input.mouse_pressed[0] {
                self.project_sel = Some(row.rel.clone());
                if row.is_dir {
                    self.toggle_project_dir(&row.rel);
                } else if self.is_project_double_click(&row.rel) {
                    self.open_project_entry(&root, &row.rel, stamp);
                }
            }
            if ui.input.mouse_pressed[1] && self.ctx_menu.is_none() {
                self.project_sel = Some(row.rel.clone());
                self.open_project_ctx(ui.input.mouse, Some(row.rel.clone()));
            }
        } else if ui.input.mouse_pressed[1] && self.ctx_menu.is_none() && list.contains(ui.input.mouse) {
            self.project_sel = None;
            self.open_project_ctx(ui.input.mouse, None);
        }
    }

    /// Project 面板模态框（新建文件夹/脚本、重命名、删除确认）。
    fn draw_project_dialog(&mut self, ui: &mut Ui, screen: Rect, stamp: &str) {
        let Some(dlg) = self.project_dialog.clone() else {
            return;
        };
        let (title, hint) = match dlg.kind {
            ProjectDialogKind::NewFolder => ("新建文件夹", "输入文件夹名"),
            ProjectDialogKind::NewScript(k) => ("新建脚本", k.label()),
            ProjectDialogKind::Rename => ("重命名", "输入新名字（含扩展名）"),
            ProjectDialogKind::Delete => ("删除", "此操作不可撤销"),
            ProjectDialogKind::NewPrefab(_) => {
                ("另存为预制体", "输入预制体名（落 prefabs/<name>.bscene）")
            }
            // 2D 收口：新场景带默认相机（2D = 正交主相机；3D = 主相机 + 平行光）。
            ProjectDialogKind::NewScene => (
                "新建场景",
                "输入场景名（落 scenes/<name>.bscene，自动写进 project.json 场景列表）",
            ),
        };
        let w = 420.0f32;
        let h = if dlg.error.is_some() { 150.0 } else { 128.0 };
        let panel = Rect::new(
            screen.center().x - w * 0.5,
            screen.center().y - h * 0.5,
            w,
            h,
        );
        ui.begin_overlay();
        ui.fb.rect_a(screen, 0x000000, 130);
        ui.fb.rect_a(panel, BG_PANEL, 255);
        ui.fb.round_outline(panel, RADIUS_SM, 1.0, BORDER_STRONG);
        ui.text(panel.x + 16.0, panel.y + 12.0, title, 13.0, TEXT);
        ui.text(panel.x + 16.0, panel.y + 32.0, hint, 11.0, TEXT_FAINT);

        let mut draft = dlg.name.clone();
        if !matches!(dlg.kind, ProjectDialogKind::Delete) {
            let ir = Rect::new(panel.x + 16.0, panel.y + 52.0, panel.w - 32.0, 24.0);
            ui.fb.rounded_rect(ir, RADIUS_SM, BG_INPUT);
            ui.fb.round_outline(ir, RADIUS_SM, 1.0, ACCENT);
            for c in ui.input.text.chars() {
                if c == '\u{8}' {
                    draft.pop();
                } else if !c.is_control() {
                    draft.push(c);
                }
            }
            ui.text_ellipsis(
                ir.x + 6.0,
                ir.y + 5.0,
                ir.w - 12.0,
                &format!("{draft}|"),
                12.0,
                TEXT,
            );
        } else {
            ui.text_ellipsis(
                panel.x + 16.0,
                panel.y + 54.0,
                panel.w - 32.0,
                &format!("删除 {} ?", dlg.target),
                12.0,
                WARN,
            );
        }
        if let Some(err) = &dlg.error {
            ui.text_ellipsis(panel.x + 16.0, panel.y + 84.0, panel.w - 32.0, err, 11.0, ERR);
        }
        let ok_label = if matches!(dlg.kind, ProjectDialogKind::Delete) {
            "删除"
        } else {
            "确定"
        };
        let by = panel.bottom() - 34.0;
        let ok_r = Rect::new(panel.right() - 176.0, by, 72.0, 22.0);
        let cancel_r = Rect::new(panel.right() - 96.0, by, 72.0, 22.0);
        let mut commit = ui.button_named(ok_r, ok_label, Btn::Primary, "project.dialog.ok", true);
        let mut cancel = ui.button_named(cancel_r, "取消", Btn::Ghost, "project.dialog.cancel", true);
        if ui.input.just_pressed(Key::Enter) {
            commit = true;
        }
        if ui.input.just_pressed(Key::Escape) {
            cancel = true;
        }
        ui.end_overlay();

        if let Some(d) = self.project_dialog.as_mut() {
            if !matches!(d.kind, ProjectDialogKind::Delete) {
                d.name = draft;
            }
        }
        if commit {
            self.project_confirm_dialog(stamp);
        } else if cancel {
            self.project_dialog = None;
            self.set_editor_text_focused(false);
        }
    }

    /// 提交 Project 对话框：新建文件夹/脚本、重命名、删除（全部真实落盘 + 重扫）。
    fn project_confirm_dialog(&mut self, stamp: &str) {
        let Some(root) = self.project_root.clone() else {
            self.project_dialog = None;
            return;
        };
        let Some(dlg) = self.project_dialog.clone() else {
            return;
        };
        let name = dlg.name.trim().to_string();
        let join_rel = |dir: &str, name: &str| -> String {
            if dir.is_empty() {
                name.to_string()
            } else {
                format!("{dir}/{name}")
            }
        };
        let to_path = |rel: &str| root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let mut error: Option<String> = None;
        match dlg.kind {
            ProjectDialogKind::NewFolder => {
                if name.is_empty() {
                    error = Some("名字不能为空".to_string());
                } else {
                    let rel = join_rel(&dlg.dir, &name);
                    match std::fs::create_dir_all(to_path(&rel)) {
                        Ok(()) => {
                            self.project_expanded.insert(rel.clone());
                            self.project_sel = Some(rel.clone());
                            self.log(stamp, LogLevel::Ok, &format!("[project] 新建文件夹 {rel}"));
                        }
                        Err(e) => error = Some(format!("创建失败: {e}")),
                    }
                }
            }
            ProjectDialogKind::NewScript(kind) => {
                let stem_raw = if name.is_empty() {
                    "NewScript".to_string()
                } else {
                    name.clone()
                };
                let suffix = format!(".{}", kind.ext());
                let stem = stem_raw
                    .strip_suffix(&suffix)
                    .unwrap_or(stem_raw.as_str())
                    .to_string();
                let file = format!("{stem}.{}", kind.ext());
                let rel = join_rel(&dlg.dir, &file);
                let path = to_path(&rel);
                if path.exists() {
                    error = Some(format!("已存在：{rel}"));
                } else if let Some(parent) = path.parent() {
                    if let Err(e) = std::fs::create_dir_all(parent) {
                        error = Some(format!("创建目录失败: {e}"));
                    } else {
                        match std::fs::write(&path, kind.template(&stem)) {
                            Ok(()) => {
                                self.log(stamp, LogLevel::Ok, &format!("[project] 新建脚本 {rel}"));
                                self.project_sel = Some(rel.clone());
                                self.refresh_project_db();
                                self.script_open_request = Some(path);
                                self.set_editor_text_focused(true);
                            }
                            Err(e) => error = Some(format!("写入失败: {e}")),
                        }
                    }
                }
            }
            ProjectDialogKind::Rename => {
                if name.is_empty() || dlg.target.is_empty() {
                    error = Some("名字不能为空".to_string());
                } else {
                    let dir = dlg
                        .target
                        .rsplit_once('/')
                        .map(|(d, _)| d.to_string())
                        .unwrap_or_default();
                    let rel = join_rel(&dir, &name);
                    if rel == dlg.target {
                        // 名字没变：直接关掉，不产生无意义 IO。
                    } else if to_path(&rel).exists() {
                        error = Some(format!("已存在：{rel}"));
                    } else {
                        match std::fs::rename(to_path(&dlg.target), to_path(&rel)) {
                            Ok(()) => {
                                self.project_sel = Some(rel.clone());
                                self.log(
                                    stamp,
                                    LogLevel::Ok,
                                    &format!("[project] 重命名 {} → {}", dlg.target, rel),
                                );
                            }
                            Err(e) => error = Some(format!("重命名失败: {e}")),
                        }
                    }
                }
            }
            ProjectDialogKind::Delete => {
                if !dlg.target.is_empty() {
                    let path = to_path(&dlg.target);
                    let res = if path.is_dir() {
                        std::fs::remove_dir_all(&path)
                    } else {
                        std::fs::remove_file(&path)
                    };
                    match res {
                        Ok(()) => {
                            self.project_sel = None;
                            self.log(
                                stamp,
                                LogLevel::Ok,
                                &format!("[project] 已删除 {}", dlg.target),
                            );
                        }
                        Err(e) => error = Some(format!("删除失败: {e}")),
                    }
                }
            }
            // J：把实体子树另存为预制体（真实写盘 + 重扫资产库）。
            ProjectDialogKind::NewPrefab(entity) => {
                let stem = if name.is_empty() {
                    "Prefab".to_string()
                } else {
                    name.clone()
                };
                let stem = stem.strip_suffix(".bscene").unwrap_or(&stem).to_string();
                let rel = format!("prefabs/{stem}.bscene");
                let path = to_path(&rel);
                if path.exists() {
                    error = Some(format!("已存在：{rel}"));
                } else {
                    let res = self
                        .entity_model
                        .as_ref()
                        .ok_or_else(|| "实体编辑器模型未启用".to_string())
                        .and_then(|m| m.save_prefab_to(&path, entity));
                    match res {
                        Ok(p) => {
                            self.project_sel = Some(rel.clone());
                            self.log(
                                stamp,
                                LogLevel::Ok,
                                &format!("[prefab] 已另存为预制体 {rel}（{}）", p.display()),
                            );
                            eprintln!("[prefab] save rel={rel} root={}", entity.0);
                        }
                        Err(e) => error = Some(format!("保存预制体失败: {e}")),
                    }
                }
            }
            // 2D 收口：新建场景（默认相机 + 落盘 + 写清单 + 切过去）。
            ProjectDialogKind::NewScene => {
                if name.is_empty() {
                    error = Some("场景名不能为空".to_string());
                } else {
                    match self.new_scene(stamp, &name) {
                        Ok(rel) => {
                            self.project_sel = Some(rel.clone());
                            self.refresh_project_db();
                        }
                        Err(e) => error = Some(e),
                    }
                }
            }
        }
        if let Some(err) = error {
            if let Some(d) = self.project_dialog.as_mut() {
                d.error = Some(err);
            }
            return;
        }
        self.project_dialog = None;
        self.set_editor_text_focused(self.script_open_request.is_some());
        self.refresh_project_db();
    }

    /// 内置脚本编辑器（Unity 之外的增强）：行号、光标、插入/删除/换行、Ctrl+S、
    /// `.becf/.lua/.py/.cs` 语法高亮、关闭。文件格式与磁盘内容不变，外部 IDE 照常可开。
    ///
    /// 保存 `.cs` 后调用既有 C# 预检查（`csharp_precheck::check_list`），
    /// 错误行就是后端给的 `文件:行:列 消息`，直接显示在状态栏。
    fn draw_script_editor(&mut self, ui: &mut Ui, screen: Rect, stamp: &str) {
        // 消费“打开脚本”请求（Project 双击 / 新建脚本）。
        if let Some(path) = self.script_open_request.take() {
            match crate::editor_script::CodeBuffer::open(&path) {
                Ok(buf) => {
                    eprintln!("[script-editor] 打开 {}", path.display());
                    self.script_edit = Some(ScriptEditorState {
                        buf,
                        hl: crate::editor_script::HighlightState {
                            in_block_comment: false,
                            in_string: false,
                        },
                        precheck: None,
                        caret_t: 0.0,
                        scroll_accum: 0.0,
                    });
                    self.set_editor_text_focused(true);
                }
                Err(e) => {
                    self.log(
                        stamp,
                        LogLevel::Error,
                        &format!("[script-editor] 打开 {} 失败: {e}", path.display()),
                    );
                }
            }
        }
        let mut want_save = false;
        let mut want_close = false;
        {
        let Some(st) = self.script_edit.as_mut() else {
            return;
        };

        let w = (screen.w * 0.62).clamp(560.0, (screen.w - 80.0).max(560.0));
        let h = (screen.h * 0.68).clamp(360.0, (screen.h - 80.0).max(360.0));
        let panel = Rect::new(
            screen.center().x - w * 0.5,
            screen.center().y - h * 0.5,
            w,
            h,
        );
        let header_h = 26.0;
        let status_h = 20.0;
        let body = Rect::new(
            panel.x,
            panel.y + header_h,
            panel.w,
            (panel.h - header_h - status_h).max(1.0),
        );
        let line_h = 16.0;
        let fs = 12.0;
        let gutter = 44.0;
        let view_h = ((body.h / line_h).floor() as usize).max(1);

        // ---- 输入（模态：先吃键，再画）----
        let ctrl = ui.input.is_down(Key::Ctrl);
        want_close = ui.input.just_pressed(Key::Escape);
        st.caret_t += 0.016;
        for c in ui.input.text.chars() {
            if c == '\u{8}' {
                st.buf.backspace();
            } else if !c.is_control() {
                st.buf.insert_char(c);
            }
        }
        if ctrl && ui.input.just_pressed(Key::S) {
            want_save = true;
        }
        if ui.input.just_pressed(Key::Enter) {
            st.buf.insert_newline();
        }
        if ui.input.just_pressed(Key::Delete) {
            st.buf.delete_forward();
        }
        if ui.input.just_pressed(Key::Left) {
            st.buf.move_left();
        }
        if ui.input.just_pressed(Key::Right) {
            st.buf.move_right();
        }
        if ui.input.just_pressed(Key::Up) {
            st.buf.move_up();
        }
        if ui.input.just_pressed(Key::Down) {
            st.buf.move_down();
        }
        // 滚轮 / 点击定位光标
        // E（2026-12-14）：滚动改为「累计增量 + 精确 clamp」，修三处旧伤：
        //  1) 旧实现只取 wheel 的**符号**，一次硬跳 3 行，触控板像素级增量被抹平；
        //  2) 旧上限写 `total_lines()`，滚到底还能继续滚 → 画面越滚越空，
        //     用户看到的是"滚不动/滚下去没内容"；这里 clamp 到 `total − view_h`；
        //  3) 旧判定只认正文区 `body`，点在行号槽或贴着标题下沿滚就完全没反应；
        //     现在整个面板正文带（含行号槽、右侧余量）都吃滚轮。
        let wheel_zone = Rect::new(panel.x, body.y, panel.w, body.h);
        if wheel_zone.contains(ui.input.mouse) && ui.input.wheel.abs() > 0.0 {
            let (s, a) = script_scroll_apply(
                st.buf.scroll,
                st.scroll_accum,
                ui.input.wheel,
                st.buf.total_lines(),
                view_h,
            );
            st.buf.scroll = s;
            st.scroll_accum = a;
        }
        // E 取证钩子：每帧注入一格滚轮（与真滚轮走同一个 `script_scroll_apply`，
        // 因此 dump 出来的位置就是用户滚到的位置）。
        if self.script_wheel_pending.abs() > 0.0 {
            let one = self.script_wheel_pending.signum();
            self.script_wheel_pending -= one;
            let (s, a) = script_scroll_apply(
                st.buf.scroll,
                st.scroll_accum,
                one,
                st.buf.total_lines(),
                view_h,
            );
            st.buf.scroll = s;
            st.scroll_accum = a;
            // 光标跟着滚（否则 `ensure_cursor_visible` 会把 scroll 拉回光标所在的首行）。
            let cur = (st.buf.scroll + view_h.saturating_sub(1))
                .min(st.buf.total_lines().saturating_sub(1));
            st.buf.set_cursor(cur, 0);
        }
        if body.contains(ui.input.mouse) && ui.input.mouse_pressed[0] {
            let line = (st.buf.scroll + ((ui.input.mouse.y - body.y) / line_h) as usize)
                .min(st.buf.total_lines().saturating_sub(1));
            let mut col = 0usize;
            if let Some(text) = st.buf.lines.get(line) {
                let target = ui.input.mouse.x - (body.x + gutter + 6.0);
                let mut acc = 0.0f32;
                for (i, ch) in text.chars().enumerate() {
                    let adv = ui.text_w(&ch.to_string(), fs);
                    if acc + adv * 0.5 > target {
                        break;
                    }
                    acc += adv;
                    col = i + 1;
                }
            }
            st.buf.set_cursor(line, col);
        }
        st.buf.ensure_cursor_visible(view_h);
        // 光标可见后再兜一次上限：`ensure_cursor_visible` 可能把 scroll 推到
        // 末尾，超过 `total − view_h` 会露空行。
        let max_scroll = st.buf.total_lines().saturating_sub(view_h);
        if st.buf.scroll > max_scroll {
            st.buf.scroll = max_scroll;
        }

        // ---- 绘制 ----
        ui.begin_overlay();
        ui.fb.rect_a(screen, 0x000000, 120);
        ui.fb.rect_a(panel, BG_PANEL, 255);
        ui.fb.round_outline(panel, RADIUS_SM, 1.0, BORDER_STRONG);

        let file_name = st
            .buf
            .path
            .as_ref()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "未命名".to_string());
        let dirty = if st.buf.dirty { " ●" } else { "" };
        let title = format!("{file_name}{dirty}");
        ui.text(panel.x + 12.0, panel.y + 7.0, &title, 13.0, TEXT);
        let tx = panel.x + 12.0 + ui.text_w(&title, 13.0) + 10.0;
        ui.text(tx, panel.y + 9.0, st.buf.lang().display_name(), 10.0, TEXT_FAINT);
        ui.text(
            panel.right() - 168.0,
            panel.y + 9.0,
            "Ctrl+S 保存 · Esc 关闭",
            10.0,
            TEXT_FAINT,
        );
        let close_r = Rect::new(panel.right() - 30.0, panel.y + 5.0, 22.0, 18.0);
        if ui.button_named(close_r, "×", Btn::Ghost, "script.close", true) {
            want_close = true;
        }

        // 行号槽
        ui.fb.rect_a(Rect::new(body.x, body.y, gutter, body.h), BG_INPUT, 255);
        // 语法高亮：从文件头累计块注释/多行字符串状态，保证滚动后仍然正确
        let lang = st.buf.lang();
        let mut hs = crate::editor_script::HighlightState {
            in_block_comment: false,
            in_string: false,
        };
        let start = st.buf.scroll.min(st.buf.lines.len());
        for i in 0..start {
            let _ = crate::editor_script::highlight_line(lang, &st.buf.lines[i], &mut hs);
        }
        for row in 0..view_h {
            let idx = start + row;
            let Some(text) = st.buf.lines.get(idx).cloned() else {
                break;
            };
            let y = body.y + row as f32 * line_h;
            ui.text(
                body.x + 8.0,
                y + 2.0,
                &format!("{}", idx + 1),
                10.0,
                TEXT_FAINT,
            );
            let mut spans = crate::editor_script::highlight_line(lang, &text, &mut hs);
            spans.sort_by_key(|s| s.start);
            let base_x = body.x + gutter + 6.0;
            let mut x = base_x;
            let mut cursor = 0usize;
            let char_count = text.chars().count();
            for sp in &spans {
                let s = sp.start.min(char_count);
                let e = sp.end.min(char_count);
                if e <= s {
                    continue;
                }
                if s > cursor {
                    let plain: String = text.chars().skip(cursor).take(s - cursor).collect();
                    ui.text(x, y + 2.0, &plain, fs, TEXT);
                    x += ui.text_w(&plain, fs);
                }
                let piece: String = text.chars().skip(s).take(e - s).collect();
                let col = match sp.tok {
                    crate::editor_script::Tok::Keyword => ACCENT,
                    crate::editor_script::Tok::Str => OK,
                    crate::editor_script::Tok::Comment => TEXT_FAINT,
                    crate::editor_script::Tok::Num => WARN,
                    crate::editor_script::Tok::Type => INFO,
                    crate::editor_script::Tok::Punct => TEXT_MUTED,
                };
                ui.text(x, y + 2.0, &piece, fs, col);
                x += ui.text_w(&piece, fs);
                cursor = e;
            }
            if cursor < char_count {
                let rest: String = text.chars().skip(cursor).collect();
                ui.text(x, y + 2.0, &rest, fs, TEXT);
            }
            if idx == st.buf.cursor_line {
                let pre: String = text.chars().take(st.buf.cursor_col).collect();
                let cx = base_x + ui.text_w(&pre, fs);
                let blink = (st.caret_t * 2.0).fract() < 0.6;
                if blink {
                    ui.fb.rect_xywh(cx, y + 1.0, 1.5, line_h - 2.0, ACCENT);
                }
            }
        }
        // 状态栏
        ui.fb.rect_a(
            Rect::new(panel.x, panel.bottom() - status_h, panel.w, status_h),
            0x0a0a0a,
            255,
        );
        ui.text(
            panel.x + 10.0,
            panel.bottom() - status_h + 4.0,
            &st.buf.status_text(),
            10.0,
            TEXT_DIM,
        );
        if let Some((ok, errors)) = &st.precheck {
            let msg = if *ok {
                "C# 预检查通过".to_string()
            } else {
                errors
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "C# 预检查失败".to_string())
            };
            ui.text_ellipsis(
                panel.x + 220.0,
                panel.bottom() - status_h + 4.0,
                panel.w - 230.0,
                &msg,
                10.0,
                if *ok { OK } else { ERR },
            );
        }
        ui.end_overlay();
        } // 结束 `script_edit` 的可变借用

        if want_close {
            self.script_edit = None;
            self.set_editor_text_focused(false);
            eprintln!("[script-editor] 关闭");
            return;
        }
        if want_save {
            let saved = self
                .script_edit
                .as_mut()
                .map(|s| s.buf.save())
                .unwrap_or_else(|| Ok(()));
            match saved {
                Ok(()) => {
                    let (path, lang) = self
                        .script_edit
                        .as_ref()
                        .map(|s| (s.buf.path.clone(), s.buf.lang()))
                        .unwrap_or((None, crate::editor_script::Lang::Plain));
                    self.log(
                        stamp,
                        LogLevel::Ok,
                        &format!(
                            "[script-editor] 已保存 {}",
                            path.as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default()
                        ),
                    );
                    // C#：保存后跑既有预检查，错误带 文件:行:列。
                    if lang == crate::editor_script::Lang::CSharp {
                        let root: Option<PathBuf> = self.project_root.clone();
                        let rel: Option<String> = path.as_ref().and_then(|p| {
                            root.as_ref().and_then(|r| {
                                p.strip_prefix(r)
                                    .ok()
                                    .map(|s| s.to_string_lossy().replace('\\', "/"))
                            })
                        });
                        let result = match (&root, &rel) {
                            (Some(root), Some(rel)) => crate::csharp_precheck::check_list(
                                root.as_path(),
                                std::slice::from_ref(rel),
                            ),
                            _ => Err("未打开项目，跳过 C# 预检查".to_string()),
                        };
                        if let Some(st) = self.script_edit.as_mut() {
                            let mut logs: Vec<(LogLevel, String)> = Vec::new();
                            match result {
                                Ok(list) => {
                                    let ok = list.iter().all(|c| c.ok);
                                    let mut errors = Vec::new();
                                    for c in &list {
                                        errors.extend(c.errors.iter().cloned());
                                    }
                                    if !ok {
                                        for e in &errors {
                                            logs.push((LogLevel::Error, format!("[csharp] {e}")));
                                        }
                                    }
                                    st.precheck = Some((ok, errors));
                                }
                                Err(e) => {
                                    st.precheck = Some((false, vec![e.clone()]));
                                    logs.push((LogLevel::Warn, format!("[csharp] {e}")));
                                }
                            }
                            for (lv, msg) in logs {
                                self.log(stamp, lv, &msg);
                            }
                        }
                    }
                }
                Err(e) => {
                    self.log(stamp, LogLevel::Error, &format!("[script-editor] 保存失败: {e}"));
                }
            }
        }
    }

    fn draw_bottom_content(&mut self, ui: &mut Ui, r: Rect, game: &dyn Game, stamp: &str) {
        let _ = game;
        match self.sel_tab {
            1 => {
                // 控制台
                if self.logs.is_empty() {
                    ui.text_center(
                        r.x + r.w * 0.5,
                        r.y + (r.h - FS_BASE) * 0.5,
                        "暂无日志",
                        FS_BASE,
                        TEXT_FAINT,
                    );
                    return;
                }
                let mut y = r.y;
                let line_h = 16.0;
                let start = self.logs.len().saturating_sub((r.h / line_h) as usize);
                for log in &self.logs[start..] {
                    if y + line_h > r.bottom() {
                        break;
                    }
                    ui.text(r.x, y, &log.stamp, 11.0, TEXT_FAINT);
                    let (lv, c) = match log.level {
                        LogLevel::Info => ("INFO", INFO),
                        LogLevel::Ok => ("OK", OK),
                        LogLevel::Warn => ("WARN", WARN),
                        LogLevel::Error => ("ERR", ERR),
                        LogLevel::Debug => ("DBG", TEXT_FAINT),
                    };
                    ui.text(r.x + 56.0, y, lv, 11.0, c);
                    // B（2026-12-14）：错误行**整行红字**，不只红标签。
                    // 之前正文固定 TEXT_DIM，用户扫日志时看不出哪行是脚本炸了。
                    let text_color = if log.level == LogLevel::Error {
                        ERR
                    } else if log.level == LogLevel::Warn {
                        WARN
                    } else {
                        TEXT_DIM
                    };
                    ui.text_ellipsis(r.x + 96.0, y, r.w - 96.0, &log.text, 11.0, text_color);
                    y += line_h;
                }
            }
            0 => {
                // 项目：Unity Project 窗口口径的资产树（assets/scenes/scripts/prefabs）。
                // 树数据复用 asset_db 的递归扫描；未打开项目时退回“本场景引用资源”卡片。
                self.ensure_project_db();
                if self.project_db.is_some() {
                    self.draw_project_panel(ui, r, stamp);
                    return;
                }
                let entries = self.asset_entries();
                if entries.is_empty() {
                    ui.text(
                        r.x + 4.0,
                        r.y,
                        "当前场景没有引用任何 mesh / material / script（实体模型未启用时为空）",
                        12.0,
                        TEXT_FAINT,
                    );
                    return;
                }
                let col_w = 158.0;
                for (i, e) in entries.iter().take(12).enumerate() {
                    let cx = r.x + (i % 4) as f32 * col_w;
                    let cy = r.y + (i / 4) as f32 * 28.0;
                    let (letter, tint) = match e.kind {
                        crate::editor_assets::AssetKind::Mesh => ("M", WARN),
                        crate::editor_assets::AssetKind::Material => ("Ma", INFO),
                        crate::editor_assets::AssetKind::Texture => ("T", OK),
                        crate::editor_assets::AssetKind::Script => ("B", ACCENT),
                        crate::editor_assets::AssetKind::Prefab => ("P", TEXT_MUTED),
                    };
                    ui.script_file(Vec2::new(cx + 11.0, cy + 12.0), 21.0, letter, tint);
                    ui.text_ellipsis(cx + 26.0, cy + 2.0, col_w - 30.0, &e.name, 12.0, TEXT_DIM);
                    let sub = format!("{} · ×{}", e.kind.as_str(), e.used_by);
                    ui.text(cx + 26.0, cy + 15.0, &sub, 10.0, TEXT_FAINT);
                }
            }
            _ => {
                // 资产：按类型分组列出本场景引用的全部资源（数量 + 字节数）
                let entries = self.asset_entries();
                if entries.is_empty() {
                    ui.text(
                        r.x + 4.0,
                        r.y,
                        "暂未引用资源：给实体加 Mesh 或 Script 后会出现在这里",
                        12.0,
                        TEXT_FAINT,
                    );
                    return;
                }
                let (total, bytes) = crate::editor_assets::asset_totals(&entries);
                let groups = crate::editor_assets::asset_groups(&entries);
                let mut y = r.y;
                ui.text(
                    r.x + 4.0,
                    y,
                    &format!(
                        "{} 项资源 · {}",
                        total,
                        crate::editor_assets::format_bytes(bytes)
                    ),
                    12.0,
                    TEXT_MUTED,
                );
                y += 18.0;
                let mut idx = 0usize;
                for (kind, count) in groups {
                    ui.text(
                        r.x + 4.0,
                        y,
                        &format!("{}（{count}）", kind.group_title()),
                        11.0,
                        TEXT_FAINT,
                    );
                    y += 15.0;
                    for e in entries.iter().filter(|e| e.kind == kind) {
                        if y + 16.0 > r.bottom() {
                            return;
                        }
                        let row = Rect::new(r.x, y - 1.0, r.w, 16.0);
                        if self.sel_asset == idx {
                            ui.fb.rect_a(row, ACCENT, 26);
                        } else if row.contains(ui.input.mouse) {
                            ui.fb.rect_a(row, BG_HOVER, 90);
                            if ui.input.mouse_pressed[0] {
                                self.sel_asset = idx;
                            }
                        }
                        ui.text_ellipsis(r.x + 12.0, y, r.w - 190.0, &e.name, 11.0, TEXT_DIM);
                        ui.text_right(
                            r.x + r.w - 96.0,
                            y,
                            &format!("×{}", e.used_by),
                            10.0,
                            TEXT_FAINT,
                        );
                        ui.text_right(
                            r.x + r.w - 8.0,
                            y,
                            &crate::editor_assets::format_bytes(e.bytes),
                            10.0,
                            TEXT_FAINT,
                        );
                        y += 16.0;
                        idx += 1;
                    }
                    y += 3.0;
                }
            }
        }
    }

    /// 错误模态尺寸：保留原 120 + 每条 20 的基线，换行后按实际行数增长并限制上限。
    fn error_modal_rect(c: Rect, line_count: usize) -> Rect {
        const ERROR_MODAL_W: f32 = 500.0;
        const ERROR_LINE_H: f32 = 20.0;
        const ERROR_MIN_H: f32 = 140.0;
        const ERROR_MAX_H: f32 = 360.0;

        let desired_h = 120.0 + line_count as f32 * ERROR_LINE_H;
        let mh = desired_h
            .clamp(ERROR_MIN_H, ERROR_MAX_H)
            .min(c.h - 16.0)
            .max(ERROR_MIN_H);
        Rect::new(
            (c.w - ERROR_MODAL_W) * 0.5 + c.x,
            (c.h - mh) * 0.5 + c.y,
            ERROR_MODAL_W,
            mh,
        )
    }

    /// 错误文本裁剪区与最大滚动距离；底部预留 46px 给“知道了”按钮。
    fn error_modal_content_geometry(mr: Rect, line_count: usize) -> (Rect, f32) {
        const ERROR_MODAL_W: f32 = 500.0;
        const ERROR_LINE_H: f32 = 20.0;
        const ERROR_HEADER_H: f32 = 44.0;
        const ERROR_FOOTER_H: f32 = 46.0;

        let content_top = mr.y + ERROR_HEADER_H;
        let content_bottom = mr.bottom() - ERROR_FOOTER_H;
        let content_h = (content_bottom - content_top).max(0.0);
        let total_h = line_count as f32 * ERROR_LINE_H;
        let max_scroll = (total_h - content_h).max(0.0);
        let content_r = Rect::new(mr.x + 18.0, content_top, ERROR_MODAL_W - 36.0, content_h);
        (content_r, max_scroll)
    }

    /// 后半：场景叠加层（在游戏绘制之后）
    pub fn draw_overlay(
        &mut self,
        ui: &mut Ui,
        game: &mut dyn Game,
        l: &Layout,
        scene_3d: bool,
    ) {
        let c = l.center;
        let playing = self.is_playing();
        // 视口背景由游戏绘制，这里只画叠加层
        // Play 态按 Unity Game 视图口径：Scene 浮动工具条 / 坐标轴 / 投影标签一律不绘制，
        // 否则会压住游戏 HUD（如示例场景分数行）。
        // ── Unity 语义中心视图标签：Scene / Game ──────────────────────────────
        // Edit 恒为 Scene；Play 不自动切，用户点 Game 才进入运行画面。
        let scene_tab = self.scene_view_active();
        let game_tab = self.is_game_tab();
        // 视口世界叠加层（实体 gizmo/方向轴/选框/视锥/碰撞体/提示）是否允许绘制：
        // 仅 Scene 标签且无浮动弹窗/模态遮挡。停靠面板由 center clip 裁剪。
        let world_overlay_on = scene_tab && !self.viewport_overlay_blocked();
        // BECF_GIZMO_DEBUG=1：2D Scene 帧输出一条碰撞线框链路诊断（含外层门控），
        // 即使下面的 draw_collider_gizmos 因投影 None / wires 空提前返回也能看到原因。
        if crate::collider_gizmo::debug_enabled() && !scene_3d {
            self.log_collider_gizmo_frame(scene_tab, world_overlay_on);
        }
        // 整条不透明底（300×26）在 Edit/Play、Scene/Game 都绘制，避免直显/HUD 层
        // 在上一帧画过、本帧条件跳过的区域残留旧像素（历史“一亮一灭”闪烁根因）。
        // P0-6：Scene 标签条在 2D 视图多放一个「碰撞」线框开关，宽度相应加宽；
        // Game 标签保持原 300px。
        let strip_w = if scene_tab && !scene_3d { 362.0 } else { 300.0 };
        let strip = Rect::new(c.x + 8.0, c.y + 8.0, strip_w, 26.0);
        ui.fb.rounded_rect(strip, RADIUS, BG_PANEL);
        ui.fb.rect_a(strip, SHADOW, SHADOW_ALPHA);
        ui.fb.round_outline(strip, 6.0, 1.0, BORDER_STRONG);
        let tab_sel = if game_tab { 1 } else { 0 };
        // P0（2026-12-14）：标签区 Edit/Play 都**可点**（Unity 语义）。enabled 必须恒 true，
        // 否则 Edit 态点 Game 会被 `tabs_named` 吞掉、点击穿透到视口拾取（现象 2）。
        let tabs_rect = Rect::new(c.x + 14.0, c.y + 11.0, 112.0, 20.0);
        let picked = ui.tabs_named(
            tabs_rect,
            &["Scene", "Game"],
            tab_sel,
            11.0,
            "vp_scene_game_tabs",
            true,
        );
        // 记录整条标签+底板矩形：视口拾取要用它做"点在这里就 return"的短路，
        // 免得把切标签的点击当成场景拾取（`未命中场景实体` 的另一半根因）。
        self.viewport_tab_strip = Some(Rect::new(
            strip.x,
            strip.y,
            strip.w,
            strip.h,
        ));
        // 仅在索引相对上一帧发生变化（真实点击/方向键）时才视为用户主动切换；
        // 无输入时 tabs_named 原样返回 tab_sel，不能据此重复写标签/置手动标记。
        if Self::tab_pick_is_user_change(tab_sel, picked) {
            if picked == 1 {
                self.viewport_tab = ViewportTab::Game;
                // Play 中用户手动切标签：Stop 时不再强制还原到 Play 前标签。
                if self.mode.is_playing() {
                    self.play_tab_manual_switch = true;
                }
            } else if picked == 0 {
                self.viewport_tab = ViewportTab::Scene;
                if self.mode.is_playing() {
                    self.play_tab_manual_switch = true;
                }
            }
        }

        if scene_tab {
            // Scene 标签：本地/吸附工具条（右移到标签之后）。
            let bar = Rect::new(c.x + 132.0, c.y + 10.0, 168.0, 26.0);
            ui.fb.circle(Vec2::new(bar.x + 14.0, bar.center().y), 3.5, ACCENT);
            ui.text(bar.x + 24.0, bar.y + 5.0, "本地", 12.0, TEXT_DIM);
            ui.fb.rect_xywh(bar.x + 62.0, bar.y + 6.0, 1.0, 14.0, BORDER_STRONG);
            ui.text(bar.x + 72.0, bar.y + 5.0, "吸附", 12.0, if self.snap { TEXT_DIM } else { TEXT_FAINT });
            let sw = Rect::new(bar.right() - 34.0, bar.y + 6.0, 24.0, 14.0);
            ui.switch_named(sw, &mut self.snap, "editor.snap_overlay", true);

            // P0-6：Collider2D 线框开关（仅 2D 视图；环境变量
            // BECF_EDITOR_COLLIDER_GIZMO=0 优先级更高，会强制关闭）。
            if !scene_3d {
                let col_label_x = c.x + 306.0;
                ui.text(
                    col_label_x,
                    c.y + 15.0,
                    "碰撞",
                    11.0,
                    if self.show_collider_gizmo {
                        TEXT_DIM
                    } else {
                        TEXT_FAINT
                    },
                );
                let col_sw = Rect::new(c.x + 334.0, c.y + 16.0, 24.0, 14.0);
                ui.switch_named(
                    col_sw,
                    &mut self.show_collider_gizmo,
                    "editor.collider_gizmo",
                    true,
                );
            }

            // 右上坐标轴 gizmo（仅 Scene 标签且无浮层遮挡；Game 标签不画任何编辑器叠加）。
            if world_overlay_on {
                let g = Vec2::new(c.right() - 40.0, c.y + 42.0);
                ui.fb.line(g, g + Vec2::new(0.0, -18.0), ERR);
                ui.fb.line(g, g + Vec2::new(16.0, 9.0), OK);
                ui.fb.line(g, g + Vec2::new(-16.0, 9.0), INFO);
                ui.fb.circle(g, 2.2, TEXT_DIM);
                ui.text(g.x - 3.0, g.y - 34.0, "X", 10.0, ERR);
                ui.text(g.x + 18.0, g.y + 6.0, "Y", 10.0, OK);
                ui.text(g.x - 24.0, g.y + 6.0, "Z", 10.0, INFO);
            }

            // 右下投影模式
            ui.text_right(c.right() - 12.0, c.bottom() - 18.0, if scene_3d { "透视" } else { "正交" }, 11.0, TEXT_FAINT);
        } else if game_tab {
            // Game 标签：仅一个运行状态点，不画 Scene 工具条/坐标轴/gizmo。
            // Unity 语义：Edit 态预览显示 "Preview"，Play 中显示 "运行中"。
            let (label, dot) = if playing {
                ("运行中", OK)
            } else {
                ("预览（未运行）", WARN)
            };
            ui.fb.circle(Vec2::new(c.x + 140.0, c.y + 21.0), 3.5, dot);
            ui.text(c.x + 150.0, c.y + 15.0, label, 11.0, TEXT_DIM);
            // Unity: "No cameras rendering" —— Game 视图找不到主相机时的明确提示，
            // 不许留一块空白让人以为编辑器坏了。
            if self.game_view_no_camera {
                let msg = "No cameras rendering";
                let tw = ui.text_w(msg, 14.0);
                ui.text(
                    c.center().x - tw * 0.5,
                    c.center().y - 8.0,
                    msg,
                    14.0,
                    TEXT_MUTED,
                );
                let hint = "场景里没有启用的主相机（Camera.main）";
                let hw = ui.text_w(hint, 11.0);
                ui.text(
                    c.center().x - hw * 0.5,
                    c.center().y + 12.0,
                    hint,
                    11.0,
                    TEXT_FAINT,
                );
            }
        }
        let _ = scene_3d;

        // 视口世界叠加层（选框/gizmo/视锥/碰撞体/提示）：仅 Scene 标签且无浮层遮挡时
        // 绘制；统一裁剪到中心视口，杜绝箭头/选框压到停靠面板或弹出窗上。
        if world_overlay_on {
        ui.fb.set_clip(c);
        // 选中节点包围盒高亮（宿主返回屏幕矩形；未接线时不绘制，避免伪造）。
        if let Some(r) = self.pick_rect {
            ui.fb.round_outline(r, 2.0, 1.5, ACCENT);
            let t = 7.0;
            let corners = [
                (r.x, r.y, 1.0, 1.0),
                (r.right(), r.y, -1.0, 1.0),
                (r.x, r.bottom(), 1.0, -1.0),
                (r.right(), r.bottom(), -1.0, -1.0),
            ];
            for (cx, cy, sx, sy) in corners {
                ui.fb.line(Vec2::new(cx, cy), Vec2::new(cx + sx * t, cy), ACCENT);
                ui.fb.line(Vec2::new(cx, cy), Vec2::new(cx, cy + sy * t), ACCENT);
            }
        }

        // 多选附加实体选中框（实体模型路径；宿主旧层级路径不画，避免伪造）。
        if self.entity_model.is_some() {
            for r in &self.selection_rects {
                ui.fb.round_outline(*r, 2.0, 1.5, INFO);
            }
            // 进行中的框选矩形（半透明填充 + 描边，Unity Scene 视图 marquee 口径）。
            if let Some(r) = self.marquee_rect {
                ui.fb.rect_a(r, ACCENT, 18);
                ui.fb.round_outline(r, 2.0, 1.0, ACCENT);
            }
        }

        // 实体三轴 gizmo（线+端点方块/中心平面手柄/旋转圆环）与选中 OBB。
        // 这里处于游戏 3D 渲染之后，不会被世界像素覆盖；相机用本帧缓存值。
        if self.entity_model.is_some() {
            let cam = self.last_camera.clone();
            if let Some(cam) = cam {
                ui.fb.set_clip(c);
                self.draw_gizmo_overlay(ui, game, &cam, c);
                ui.fb.reset_clip();
            }
        }

        // 选中相机：Unity Scene 视图口径的 3D 视锥线框（近/远平面 + 四角连线）。
        // Play 态不画（Game 视图里 Scene gizmo 一律隐藏），诊断原因写进证据 JSON。
        if playing {
            self.camera_frustum_drawn = false;
            self.camera_frustum_reason = "play-mode".to_string();
        } else if self.entity_model.is_some() {
            ui.fb.set_clip(c);
            self.draw_camera_frustum(ui, c);
            ui.fb.reset_clip();
        }

        // D22：Edit 态给每个带 Rigidbody 的实体画 collider 线框 + 质量读数。
        // Play 态的积分交给主线物理（这里只读不写，绝不在 Edit 态推进）。
        if !self.is_playing() {
            let cam = self.last_camera.clone();
            if let (Some(model), Some(cam)) = (self.entity_model.as_ref(), cam) {
                ui.fb.set_clip(c);
                draw_rigidbody_overlay(ui, model, &cam, c);
                ui.fb.reset_clip();
            }
        }

        // P0-6：2D Collider2D 线框（默认常显；trigger 虚线异色、选中加亮、
        // Play 态按刚体类型着色）。仅 2D 视图；与上面的 3D Rigidbody 线框互不影响。
        if !scene_3d {
            self.draw_collider_gizmos(ui, c);
        }

        // 拾取/相机提示（GAP 或最近一次操作结果）。
        ui.fb.set_clip(c);
        if let Some(hint) = &self.pick_hint {
            let w = (ui.text_w(hint, 11.0) + 20.0).min(c.w - 20.0);
            let hr = Rect::new(c.x + (c.w - w) * 0.5, c.bottom() - 34.0, w, 22.0);
            ui.fb.rounded_rect(hr, RADIUS_SM, 0x0C1220);
            ui.fb.round_outline(hr, RADIUS_SM, 1.0, BORDER);
            ui.text_ellipsis(hr.x + 10.0, hr.y + 5.0, hr.w - 20.0, hint, 11.0, TEXT_MUTED);
        }
        ui.fb.reset_clip();
        } // if world_overlay_on

        // 阻塞错误面板（进入运行前）。
        if let Some(errs) = self.error_modal.clone() {
            ui.begin_overlay();
            const ERROR_LINE_H: f32 = 20.0;
            let content_w = 500.0 - 36.0;
            let wrapped: Vec<Vec<String>> = errs
                .iter()
                .map(|e| ui.wrap_text(&format!("· {e}"), content_w, FS_BASE))
                .collect();
            let line_count = wrapped.iter().map(Vec::len).sum::<usize>();
            let mr = Self::error_modal_rect(c, line_count);

            ui.fb.rect_a(Rect::new(c.x, c.y, c.w, c.h), 0x000000, 150);
            ui.panel(mr, "无法进入运行模式");

            let (content_r, max_scroll) = Self::error_modal_content_geometry(mr, line_count);
            self.error_scroll = self.error_scroll.clamp(0.0, max_scroll);
            // H：错误弹窗列表也走共用 `list_wheel`。
            list_wheel(ui, content_r, max_scroll + content_r.h, &mut self.error_scroll);

            ui.fb.set_clip(content_r);
            let mut ey = content_r.y - self.error_scroll;
            for lines in &wrapped {
                for line in lines {
                    ui.text(mr.x + 18.0, ey, line, FS_BASE, ERR);
                    ey += ERROR_LINE_H;
                }
            }
            ui.fb.reset_clip();

            let ok_r = Rect::new(mr.right() - 110.0, mr.bottom() - 38.0, 92.0, 26.0);
            if ui.button_named(ok_r, "知道了", Btn::Primary, "editor.error_ok", true) {
                self.error_modal = None;
                self.error_ack = true;
                self.error_scroll = 0.0;
            }
            ui.end_overlay();
        }

        // 关于模态。
        if self.about_open {
            ui.begin_overlay();
            let mw = 420.0;
            let mh = 200.0;
            let mr = Rect::new(
                (c.w - mw) * 0.5 + c.x,
                (c.h - mh) * 0.5 + c.y,
                mw,
                mh,
            );
            ui.fb.rect_a(Rect::new(c.x, c.y, c.w, c.h), 0x000000, 150);
            ui.panel(mr, "关于 BECF 编辑器");
            ui.text(mr.x + 20.0, mr.y + 52.0, "BECF 双端移植 · 编辑器交互线（B）", 13.0, TEXT);
            ui.text(
                mr.x + 20.0,
                mr.y + 78.0,
                &format!("版本 {}", env!("CARGO_PKG_VERSION")),
                12.0,
                TEXT_MUTED,
            );
            ui.text(mr.x + 20.0, mr.y + 104.0, "能力面板由注册表自动生成（G12）；", 12.0, TEXT_MUTED);
            ui.text(mr.x + 20.0, mr.y + 124.0, "编辑器视口 3D 拾取/相机待宿主接线。", 12.0, TEXT_MUTED);
            let ok_r = Rect::new(mr.right() - 110.0, mr.bottom() - 38.0, 92.0, 26.0);
            if ui.button_named(ok_r, "关闭", Btn::Primary, "editor.about_ok", true) {
                self.about_open = false;
            }
            ui.end_overlay();
        }

        // 场景悬停提示
        self.hover_scene = c.contains(ui.input.mouse);
    }

    /// `BECF_GIZMO_DEBUG=1` 时每帧输出一条碰撞线框链路诊断（字段固定，见
    /// [`crate::collider_gizmo::debug_enabled`]）。只在 2D Scene 帧调用；
    /// 只读世界/投影/选择，不推进物理、不改任何状态。
    fn log_collider_gizmo_frame(&self, scene_tab: bool, overlay_on: bool) {
        // 编辑器 `frame_count` 在纯渲染帧不递增（实测恒 0），无法与 dump 帧号关联。
        // 用 overlay 帧序号（每次 draw_overlay 至多 +1）作为诊断帧号。
        let seq = crate::collider_gizmo::GIZMO_FRAME_SEQ
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let env_on = crate::collider_gizmo::env_enabled();
        let show = self.show_collider_gizmo;
        let playing = self.is_playing();
        let blocked = self.viewport_overlay_block_reason();

        let world = self.editor_entity_world();
        let snap = crate::projection::current();
        let selected = self.selection_ids();

        // 选中实体名（世界缺失时为空）。
        let selected_names: Vec<String> = selected
            .iter()
            .filter_map(|id| {
                world
                    .and_then(|w| w.get(*id))
                    .map(|e| format!("{}#{}", e.name, id.as_u64()))
            })
            .collect();

        // 收集结果 + 图层集合 + 投影后是否落在视口内。
        let (
            wires_n,
            selected_wires,
            on_screen,
            layers,
            active_visible,
            hidden_colliders,
        ) = match world {
            Some(w) => {
                let wires =
                    crate::collider_gizmo::collect_world(w, selected, playing);
                let selected_wires = wires.iter().filter(|x| x.selected).count();

                let mut layers: Vec<u8> = Vec::new();
                let mut active_visible = 0usize;
                // 有碰撞体、却因 active/visible 被 collect_world 跳过的实体：
                // 这是「Inspector 有字段、画面无线框」的典型运行时断点。
                let mut hidden_colliders: Vec<String> = Vec::new();
                for e in &w.entities {
                    if e.active && e.visible {
                        active_visible += 1;
                    } else if !e.colliders2d.is_empty() {
                        hidden_colliders
                            .push(format!("{}#{}", e.name, e.id.as_u64()));
                    }
                    for c in &e.colliders2d {
                        if !layers.contains(&c.layer) {
                            layers.push(c.layer);
                        }
                    }
                }

                let mut on_screen = 0usize;
                if let Some(s) = snap {
                    for ww in &wires {
                        let pts = crate::collider_gizmo::polyline(
                            &ww.geom,
                            crate::collider_gizmo::CIRCLE_SEGMENTS,
                        );
                        let any_visible = pts.iter().any(|p| {
                            let sc = crate::projection::world_to_screen(
                                &s,
                                [p[0], p[1], 0.0],
                            );
                            sc[2] > 0.5
                        });
                        if any_visible {
                            on_screen += 1;
                        }
                    }
                }

                (
                    wires.len(),
                    selected_wires,
                    on_screen,
                    layers,
                    active_visible,
                    hidden_colliders,
                )
            }
            None => (0, 0, 0, Vec::new(), 0, Vec::new()),
        };

        let (eye, half_h) = match self.editor_camera_descriptor() {
            Some(cam) => (
                format!(
                    "({:.2},{:.2},{:.2})",
                    cam.eye.x, cam.eye.y, cam.eye.z
                ),
                match cam.ortho_half_h {
                    Some(h) => format!("{h:.3}"),
                    None => "persp".to_string(),
                },
            ),
            None => ("None".to_string(), "None".to_string()),
        };

        let snap_s = match snap {
            Some(s) => format!(
                "Some(dim={},vp=({:.0},{:.0},{:.0},{:.0}),fb={:.0}x{:.0})",
                s.dim, s.vp.x, s.vp.y, s.vp.w, s.vp.h, s.fb_w, s.fb_h
            ),
            None => "None".to_string(),
        };

        // 选择一致性（验收用）：`selected=[...]` 是层级高亮 + gizmo 线框读的集合；
        // `primary`/`inspector` 是 Inspector 与碰撞手柄读的活动实体（同一字段，
        // 这里同时打两个标签便于 grep）；`hier` 是 legacy 节点下标（model 模式应为
        // 不被回写的陈旧值，不参与新面板）。`primary_in_set=false` 即选择状态分叉。
        let primary_name = self
            .entity_selection
            .map(|id| self.selection_name(id))
            .unwrap_or_else(|| "None".to_string());
        let primary_in_set = self
            .entity_selection
            .map(|p| self.entity_selection_set.contains(&p))
            .unwrap_or(true);
        let set_first_name = self
            .entity_selection_set
            .first()
            .map(|id| self.selection_name(*id))
            .unwrap_or_else(|| "None".to_string());

        eprintln!(
            "[gizmo-debug] f={seq} scene_tab={scene_tab} overlay_on={overlay_on} \
             blocked={blocked:?} env={env_on} switch={show} playing={playing} \
             world={} active_visible={active_visible} hidden_colliders={hidden_colliders:?} \
             snap={snap_s} eye={eye} half_h={half_h} selected={} [{}] wires={wires_n} \
             selected_wires={selected_wires} on_screen={on_screen} layers={layers:?} \
             primary={primary_name} inspector={primary_name} set_first={set_first_name} \
             hier={} primary_in_set={primary_in_set}",
            if world.is_some() { "Some" } else { "None" },
            selected.len(),
            selected_names.join(","),
            self.sel_hier,
        );
    }

    /// P0-6：2D 场景视口的 Collider2D 线框叠加。
    ///
    /// 绘制层级：世界网格/精灵之后、chrome 面板之前（由 `draw_overlay` 调用，
    /// 与选中框/三轴 gizmo 同层）。只读 `editor_entity_world()`，不推进物理、
    /// 不改组件；几何/配色/虚线切分全部在 [`crate::collider_gizmo`] 纯函数里。
    ///
    /// 仅 2D 视图调用（3D 透视下 XY 平面会侧成一条线，无意义）。投影使用
    /// 渲染端每帧发布的 MVP 快照（`crate::projection`），与画面严格同口径。
    fn draw_collider_gizmos(&self, ui: &mut Ui, vp: Rect) {
        if !crate::collider_gizmo::env_enabled() || !self.show_collider_gizmo {
            return;
        }
        let Some(world) = self.editor_entity_world() else {
            return;
        };
        let Some(snap) = crate::projection::current() else {
            return;
        };
        let playing = self.is_playing();
        let selected = self.selection_ids();
        let wires = crate::collider_gizmo::collect_world(world, selected, playing);
        if wires.is_empty() {
            return;
        }

        // 绘制侧诊断：实际提交的线段数、与裁剪矩形相交的 wire 数、主选 wire 屏幕 bbox。
        let dbg_draw = crate::collider_gizmo::debug_enabled();
        let mut seg_total = 0usize;
        let mut clip_hit = 0usize;
        let mut sel_bbox: Option<(f32, f32, f32, f32)> = None;
        let mut sel_id: u64 = u64::MAX;

        ui.fb.set_clip(vp);
        for w in &wires {
            let style = crate::collider_gizmo::style_for(&w.geom, w.selected, playing);
            let world_pts = crate::collider_gizmo::polyline(
                &w.geom,
                crate::collider_gizmo::CIRCLE_SEGMENTS,
            );
            let mut screen = Vec::with_capacity(world_pts.len());
            for p in &world_pts {
                // 2D 正交投影对 z 不敏感，传 0 即可（与 projection 模块注释一致）。
                let s = crate::projection::world_to_screen(&snap, [p[0], p[1], 0.0]);
                screen.push([s[0] as f32, s[1] as f32]);
            }
            let n = screen.len();
            if n < 2 {
                continue;
            }

            // 屏幕包围盒 + 与裁剪矩形相交判定（诊断用）。
            if dbg_draw {
                let mut mnx = f32::MAX;
                let mut mny = f32::MAX;
                let mut mxx = f32::MIN;
                let mut mxy = f32::MIN;
                for p in &screen {
                    mnx = mnx.min(p[0]);
                    mny = mny.min(p[1]);
                    mxx = mxx.max(p[0]);
                    mxy = mxy.max(p[1]);
                }
                let intersects = mxx >= vp.x
                    && mnx <= vp.x + vp.w
                    && mxy >= vp.y
                    && mny <= vp.y + vp.h;
                if intersects {
                    clip_hit += 1;
                }
                if w.selected {
                    sel_id = w.entity_id;
                    sel_bbox = Some((mnx, mny, mxx, mxy));
                }
            }

            if style.dashed {
                // 触发器：按屏幕像素步进跳段（虚线相位沿整条折线连续）。
                let dashes = crate::collider_gizmo::dash_polyline(
                    &screen,
                    true,
                    crate::collider_gizmo::TRIGGER_DASH_PX,
                    crate::collider_gizmo::TRIGGER_GAP_PX,
                );
                for (x1, y1, x2, y2) in dashes {
                    seg_total += 1;
                    crate::collider_gizmo::draw_line_alpha(
                        &mut ui.fb,
                        [x1, y1],
                        [x2, y2],
                        style.thickness,
                        style.color,
                        style.alpha,
                    );
                }
            } else {
                for i in 0..n {
                    let a = screen[i];
                    let b = screen[(i + 1) % n];
                    seg_total += 1;
                    crate::collider_gizmo::draw_line_alpha(
                        &mut ui.fb,
                        a,
                        b,
                        style.thickness,
                        style.color,
                        style.alpha,
                    );
                }
            }

            if style.corners {
                // 选中：屏幕包围盒四角 L 形标记（与 pick_rect 角标同口径）。
                let mut mnx = f32::MAX;
                let mut mny = f32::MAX;
                let mut mxx = f32::MIN;
                let mut mxy = f32::MIN;
                for p in &screen {
                    mnx = mnx.min(p[0]);
                    mny = mny.min(p[1]);
                    mxx = mxx.max(p[0]);
                    mxy = mxy.max(p[1]);
                }
                let t = crate::collider_gizmo::SELECT_CORNER_PX;
                let corners = [
                    (mnx, mny, 1.0, 1.0),
                    (mxx, mny, -1.0, 1.0),
                    (mnx, mxy, 1.0, -1.0),
                    (mxx, mxy, -1.0, -1.0),
                ];
                for (cx, cy, sx, sy) in corners {
                    seg_total += 1;
                    crate::collider_gizmo::draw_line_alpha(
                        &mut ui.fb,
                        [cx, cy],
                        [cx + sx * t, cy],
                        style.thickness,
                        style.color,
                        style.alpha,
                    );
                    seg_total += 1;
                    crate::collider_gizmo::draw_line_alpha(
                        &mut ui.fb,
                        [cx, cy],
                        [cx, cy + sy * t],
                        style.thickness,
                        style.color,
                        style.alpha,
                    );
                }
            }
        }

        // P0-6：选中实体的拖拽手柄（AABB 5 个 / 圆 2 个），画在线框之后、UI 之前。
        self.draw_collider_handles(ui, &snap);

        if dbg_draw {
            let seq = crate::collider_gizmo::GIZMO_FRAME_SEQ
                .load(std::sync::atomic::Ordering::Relaxed);
            match sel_bbox {
                Some((x0, y0, x1, y1)) => eprintln!(
                    "[gizmo-draw] f={seq} clip=({:.0},{:.0},{:.0},{:.0}) wires={} \
                     segs={} clip_hit={} sel_id={sel_id} sel_bbox=({x0:.1},{y0:.1})-({x1:.1},{y1:.1})",
                    vp.x, vp.y, vp.w, vp.h, wires.len(), seg_total, clip_hit
                ),
                None => eprintln!(
                    "[gizmo-draw] f={seq} clip=({:.0},{:.0},{:.0},{:.0}) wires={} \
                     segs={} clip_hit={} sel_id=None sel_bbox=None",
                    vp.x, vp.y, vp.w, vp.h, wires.len(), seg_total, clip_hit
                ),
            }
        }

        if dbg_draw {
            // 画完立即回读选中框顶边：edge_lit>0 证明线段确实写进当前像素缓冲，
            // 与 dump PNG 对应坐标一致；若 edge_lit=0 而 segs>0，则是
            // hud/direct/clip 门控或后续 present/回读覆盖。
            let fw = ui.fb.width as i32;
            let fh = ui.fb.height as i32;
            let mut edge_lit = 0usize;
            let mut edge_px = 0u32;
            if let Some((x0, y0, x1, _y1)) = sel_bbox {
                let y = y0.round() as i32;
                let xa = x0.round() as i32;
                let xb = x1.round() as i32;
                for x in xa..=xb {
                    if x >= 0 && y >= 0 && x < fw && y < fh {
                        let px = ui.fb.pixels[(y as usize) * (fw as usize) + x as usize];
                        let r = (px >> 16) & 0xFF;
                        let g = (px >> 8) & 0xFF;
                        let b = px & 0xFF;
                        if g > 120 && b > 120 && (g as i32 - r as i32) > 20 {
                            edge_lit += 1;
                            edge_px = px;
                        }
                    }
                }
            }
            let seq = crate::collider_gizmo::GIZMO_FRAME_SEQ
                .load(std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "[gizmo-pixels] f={seq} hud={} direct={} valid={} edge_lit={} edge_px=0x{edge_px:08X}",
                ui.fb.hud_overlay_active(),
                ui.fb.direct_present(),
                ui.fb.pixels_valid(),
                edge_lit,
            );
        }

        ui.fb.reset_clip();
    }

    /// P0-6：主选实体的 Collider2D 拖拽手柄。
    ///
    /// 仅 Edit 态；世界坐标经 `projection::current()` 同一快照投影（不另写
    /// unproject）。中心为实心方块，边/半径为空心方块；正在拖拽的手柄放大高亮，
    /// 禁用碰撞体用暗灰。手柄命中规则见 [`crate::collider_gizmo::hit_handle`]。
    fn draw_collider_handles(
        &self,
        ui: &mut Ui,
        snap: &crate::projection::ViewSnapshot,
    ) {
        if self.is_playing() {
            return;
        }
        let Some(id) = self.entity_selection else {
            return;
        };
        let Some(world) = self.editor_entity_world() else {
            return;
        };
        let Some(e) = world.get(id) else {
            return;
        };
        if e.colliders2d.is_empty() {
            return;
        }
        let active = self.gizmo_drag.as_ref().and_then(|d| d.collider);
        for (ci, c) in e.colliders2d.iter().enumerate() {
            let geom = crate::collider_gizmo::ColliderGeom::from_comp(e, c);
            for h in crate::collider_gizmo::handles_from_geom(&geom) {
                let s = crate::projection::world_to_screen(snap, [h.world[0], h.world[1], 0.0]);
                let p = [s[0] as f32, s[1] as f32];
                let is_active = active.map_or(false, |a| {
                    a.comp_index == ci && a.kind == h.kind
                });
                let (fill, outline, size) = if !c.enabled {
                    (
                        becf_core::color::rgb(42, 49, 60),
                        becf_core::color::rgb(74, 82, 96),
                        5.0,
                    )
                } else if is_active {
                    (
                        becf_core::color::rgb(255, 255, 255),
                        becf_core::color::rgb(255, 255, 255),
                        9.0,
                    )
                } else if h.kind == crate::collider_gizmo::ColliderHandleKind::Center {
                    (
                        becf_core::color::rgb(159, 232, 255),
                        becf_core::color::rgb(14, 34, 48),
                        7.0,
                    )
                } else {
                    (
                        becf_core::color::rgb(14, 34, 48),
                        becf_core::color::rgb(159, 232, 255),
                        7.0,
                    )
                };
                let half = size * 0.5;
                let r = Rect::new(p[0] - half, p[1] - half, size, size);
                ui.fb.rect_a(r, fill, 235);
                let (x0, y0, x1, y1) = (r.x, r.y, r.right(), r.bottom());
                let th = 1.2;
                crate::collider_gizmo::draw_line_alpha(
                    &mut ui.fb,
                    [x0, y0],
                    [x1, y0],
                    th,
                    outline,
                    255,
                );
                crate::collider_gizmo::draw_line_alpha(
                    &mut ui.fb,
                    [x1, y0],
                    [x1, y1],
                    th,
                    outline,
                    255,
                );
                crate::collider_gizmo::draw_line_alpha(
                    &mut ui.fb,
                    [x1, y1],
                    [x0, y1],
                    th,
                    outline,
                    255,
                );
                crate::collider_gizmo::draw_line_alpha(
                    &mut ui.fb,
                    [x0, y1],
                    [x0, y0],
                    th,
                    outline,
                    255,
                );
            }
        }
    }

    /// 场景视图中性网格（游戏没有覆盖到的地方露出）
    pub fn draw_scene_grid(&mut self, ui: &mut Ui, r: Rect, is_3d: bool) {
        // GPU chrome 帧序中网格位于 3D 之前，却不能在 resolve 后作为 HUD 覆盖层
        // 画到 3D 之上；游戏视口自身会绘制背景，因此 overlay chrome 模式跳过。
        if editor_gpu_chrome_enabled(ui) {
            return;
        }
        ui.fb.set_clip(r);
        ui.fb.rect(r, VIEW_BG);
        if !self.show_grid {
            ui.fb.reset_clip();
            return;
        }
        if is_3d {
            // 透视网格：消失点在视口上方中央
            let vx = r.center().x;
            let vy = r.y + r.h * 0.28;
            let horizon = vy;
            for i in 1..=11 {
                let t = i as f32 / 12.0;
                let y = horizon + (r.bottom() - horizon) * t * t;
                ui.fb.rect_xywh(r.x, y, r.w, 1.0, if t > 0.6 { GRID_FAR } else { GRID });
            }
            for i in -6..=6 {
                let x_end = vx + i as f32 * (r.w * 0.13);
                ui.fb.line(Vec2::new(vx, horizon), Vec2::new(x_end, r.bottom()), GRID_FAR);
            }
        } else {
            // 2D 网格：缩放/平移作用于编辑器自有网格（ViewportCam）。
            let step = (32.0 * self.viewport.zoom).max(8.0);
            let origin_x = r.center().x + self.viewport.pan_x;
            let origin_y = r.center().y + self.viewport.pan_y;
            let mut x = r.x + ((origin_x - r.x) % step);
            while x < r.right() {
                ui.fb.rect_xywh(x, r.y, 1.0, r.h, GRID_FAR);
                x += step;
            }
            let mut y = r.y + ((origin_y - r.y) % step);
            while y < r.bottom() {
                ui.fb.rect_xywh(r.x, y, r.w, 1.0, GRID_FAR);
                y += step;
            }
            // 原点十字
            ui.fb.line(
                Vec2::new(origin_x, r.y),
                Vec2::new(origin_x, r.bottom()),
                GRID,
            );
            ui.fb.line(
                Vec2::new(r.x, origin_y),
                Vec2::new(r.right(), origin_y),
                GRID,
            );
        }
        ui.fb.reset_clip();
    }
}

/// 松手校验：编辑器实体 transform 与宿主运行时场景节点（EngineGame.scene）是否一致。
///
/// - `host_node=None`：宿主回读为空——场景节点缺失（scene_id 未命中）或宿主未实现
///   `editor_scene_node_transform`，返回 `Err` 表示“无法校验”；调用方按 Warn 处理，
///   **不得**据此声称已一致。
/// - 位置容差 1e-3 m；yaw 容差 1e-3 rad（按最短弧归一化，避免 ±π 跳变误报）。
///
/// `end_gizmo_drag` 在 save_scene 后用宿主回读值调用本函数；数值不一致时写
/// `LogLevel::Error` 与 stderr，而不是只靠 `save_scene()` 写文件。
fn validate_drag_against_scene_node(
    scene_id: &str,
    entity: ([f32; 3], f32),
    host_node: Option<([f32; 3], f32)>,
) -> Result<(), String> {
    let Some((hpos, hyaw)) = host_node else {
        return Err(format!(
            "scene_id={scene_id} 宿主回读为空（场景节点缺失，或宿主未实现 editor_scene_node_transform），无法校验"
        ));
    };
    let (epos, eyaw) = entity;
    let mut dpos = 0.0f32;
    for i in 0..3 {
        dpos = dpos.max((epos[i] - hpos[i]).abs());
    }
    // 最短角差：先取模到 (-π, π]。
    let mut dyaw = (eyaw - hyaw) % std::f32::consts::TAU;
    if dyaw > std::f32::consts::PI {
        dyaw -= std::f32::consts::TAU;
    } else if dyaw < -std::f32::consts::PI {
        dyaw += std::f32::consts::TAU;
    }
    let dyaw = dyaw.abs();
    if dpos > 1e-3 || dyaw > 1e-3 {
        return Err(format!(
            "scene_id={scene_id} 拖拽后实体与运行时场景节点不一致：\
             entity pos={epos:?} yaw={eyaw:.5}；scene pos={hpos:?} yaw={hyaw:.5}；\
             dpos={dpos:.5} dyaw={dyaw:.5}"
        ));
    }
    Ok(())
}

/// F（2026-12-14）：顶栏布局（纯函数，可单测）。
///
/// 输入实测文字宽度，输出标题可用宽度、Edit/Play 徽标位置、菜单起点与每个
/// 菜单的 (left, right) 屏幕区间。规则：
/// - 菜单起点 = `max(150, 66 + 标题宽 + 徽标宽 + 24)`，但不得越入右侧保留区
///   （`right_reserve`，给帧率/版本留位）；窗口太窄时宁可提前截断标题；
/// - 标题可用宽度 = 菜单起点 − 66 − 徽标宽 − 24（超宽走 `text_ellipsis`）；
/// - 徽标紧跟标题实际（截断后）右缘，且与菜单至少留 12px。
#[derive(Clone, Debug, PartialEq)]
pub struct TopbarLayout {
    pub title_x: f32,
    pub title_avail: f32,
    pub chip_x: f32,
    pub chip_w: f32,
    pub menu_x: f32,
    /// 每个菜单的 (left, right)；left 含 8px 左内边距。
    pub menu_rects: Vec<(f32, f32)>,
}

pub fn topbar_layout(
    w: f32,
    title_w: f32,
    chip_w: f32,
    menu_widths: &[f32],
    right_reserve: f32,
) -> TopbarLayout {
    const TITLE_X: f32 = 66.0;
    const MENU_MIN_X: f32 = 150.0;
    const MENU_GAP: f32 = 18.0;
    const MENU_PAD: f32 = 8.0;
    const CHIP_GAP: f32 = 12.0;
    let menus_total: f32 = menu_widths.iter().sum::<f32>()
        + MENU_GAP * menu_widths.len().saturating_sub(1) as f32;
    let desired = (TITLE_X + title_w + chip_w + 24.0).max(MENU_MIN_X);
    let limit = (w - right_reserve - menus_total).max(MENU_MIN_X);
    let menu_x = desired.min(limit).max(MENU_MIN_X);
    let title_avail = (menu_x - TITLE_X - chip_w - 24.0).max(30.0);
    let chip_x = TITLE_X + title_avail.min(title_w) + CHIP_GAP;
    let mut rects = Vec::with_capacity(menu_widths.len());
    let mut mx = menu_x;
    for mw in menu_widths {
        rects.push((mx - MENU_PAD, mx - MENU_PAD + *mw + 16.0));
        mx += *mw + MENU_GAP;
    }
    TopbarLayout {
        title_x: TITLE_X,
        title_avail,
        chip_x,
        chip_w,
        menu_x,
        menu_rects: rects,
    }
}

/// E（2026-12-14）：脚本编辑器滚轮一帧的推进结果（纯函数，可单测）。
///
/// - `wheel` 取自 `Input::wheel`（`app.rs` 已改为帧内累加，单位是"格"）；
/// - 一格 = 3 行，正向（wheel>0）上滚，负向下滚；
/// - 小数部分留在 `accum`（触控板像素级增量攒够一行才动，反向能抵掉）；
/// - 结果 clamp 到 `0..=total_lines − view_h`，滚到底不会露出空行。
pub fn script_scroll_apply(
    scroll: usize,
    accum: f32,
    wheel: f32,
    total_lines: usize,
    view_h: usize,
) -> (usize, f32) {
    let mut accum = accum + wheel * 3.0;
    let whole = accum.trunc();
    let mut scroll = scroll;
    if whole != 0.0 {
        accum -= whole;
        let max_scroll = total_lines.saturating_sub(view_h);
        scroll = (scroll as isize - whole as isize).clamp(0, max_scroll as isize) as usize;
    }
    (scroll, accum)
}

/// G：添加组件下拉的滚轮步长（px/格，约 1.6 行）。
pub const ADD_MENU_WHEEL_PX: f32 = 42.0;

/// H（2026-12-14）：列表面板共用的滚轮处理（吃增量、夹紧、返回是否消费）。
///
/// 全编辑器面板统一走它，避免"这个能滚那个不能滚"。
/// - `rect`：**可滚动区域**（已含裁剪范围；鼠标在这里面滚才生效）；
/// - `content_h`：内容总高（px）；`view_h = rect.h`；
/// - `scroll`：偏移（px，向下为正），会被 clamp 到 `0..=content_h − view_h`；
/// - 返回 `true` 表示本帧消费了这次滚轮（调用方应把后续绘制裁到 `rect`）。
/// 教程面板的折行辅助：把一段正文按 `width` 折成若干 `GuideLine`。
///
/// 首行带标记（列表圆点/序号），续行只保留缩进 + 标记宽度，避免"回行顶格"。
fn guide_push_lines(
    out: &mut Vec<GuideLine>,
    body: &str,
    style: GuideStyle,
    indent: f32,
    marker: &str,
    width: f32,
    ui: &mut Ui,
) {
    let size = Editor::guide_style_size(style);
    let marker_w = if marker.is_empty() { 0.0 } else { 14.0 };
    let avail = (width - indent - marker_w).max(48.0);
    let wrapped = if body.is_empty() {
        vec![String::new()]
    } else {
        ui.wrap_text(body, avail, size)
    };
    for (i, l) in wrapped.into_iter().enumerate() {
        out.push(GuideLine {
            text: l,
            style,
            indent: indent + marker_w,
            marker: if i == 0 { marker.to_string() } else { String::new() },
        });
    }
}

/// 编辑器不支持的模型格式 → 引导文案（`None` = 不在拦截名单里，照常导入）。
///
/// L（3D 收口）口径：编辑器直读 OBJ / glTF / GLB；FBX 等一律显式拒绝并给转换指引。
/// 注意命令行（`becf.exe` 的导入子命令）仍能把 FBX 烘成 OBJ，那是打包侧的路径。
fn unsupported_model_hint(ext: &str) -> Option<&'static str> {
    match ext {
        "fbx" => Some(
            "FBX 不在编辑器直读范围内：请用 Blender File → Export → glTF 2.0（.gltf/.glb）或 Wavefront (.obj) 导出后再导入。",
        ),
        "dae" | "3ds" | "blend" | "stl" | "ply" | "step" | "stp" | "iges" | "igs" | "usd"
        | "usda" | "usdc" | "abc" => Some(
            "编辑器静态网格只直读 OBJ / glTF / GLB：请先转成 glTF 2.0（.gltf/.glb）或 .obj 再导入。",
        ),
        _ => None,
    }
}

/// 去掉行内 HTML 注释（`<!-- … -->`，教程里的截图占位就是这种写法）。
///
/// 行级渲染不认 HTML，但把 `<!-- SHOT: … -->` 原样吐在正文里会像"坏掉的字"，
/// 所以整段抹掉；抹完为空的行由调用方直接跳过。
fn strip_html_comments(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(begin) = rest.find("<!--") {
        out.push_str(&rest[..begin]);
        match rest[begin..].find("-->") {
            Some(end) => rest = &rest[begin + end + 3..],
            None => {
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// 伪加粗：字体只有一套字重，标题用 1px 偏移重绘一遍做出"加粗"观感。
fn guide_draw_text(ui: &mut Ui, x: f32, y: f32, s: &str, px: f32, c: Color, bold: bool) {
    ui.text(x, y, s, px, c);
    if bold {
        ui.text(x + 0.8, y, s, px, c);
    }
}

pub fn list_wheel(ui: &Ui, rect: Rect, content_h: f32, scroll: &mut f32) -> bool {
    if !rect.contains(ui.input.mouse) || ui.input.wheel.abs() <= 0.0 {
        return false;
    }
    let max_scroll = (content_h - rect.h).max(0.0);
    let next = (*scroll - ui.input.wheel * LIST_WHEEL_PX).clamp(0.0, max_scroll);
    *scroll = next;
    // 即使已到顶/到底也算"消费"：否则滚轮会穿透给下层（视口相机缩放）造成误操作。
    true
}

/// 列表滚轮每格的行距（px）。
pub const LIST_WHEEL_PX: f32 = 36.0;

#[cfg(test)]
mod tests {
    use super::*;

    /// P1 回归（2026-12-14）：贴图预览弹窗不能「开窗同帧就被自己关掉」。
    ///
    /// 真实路径：项目面板（`draw()` 前段）双击 png → `tex_preview = Some(..)`，
    /// 同一帧末尾的 `draw_tex_preview`（覆盖层段）立刻跑到；这一帧
    /// `ui.input.mouse_pressed[0]` 还是那次双击的按下、鼠标也还停在项目面板上
    /// （弹窗卡片之外）→ 修复前 `click_out` 恒真 → 弹窗当帧被丢弃，用户看到
    /// 「闪一帧就消失」。这里跑真实 `draw_overlay` 帧序列（不是手点）：
    ///   1. 开窗帧（按下、鼠标在卡片外）→ 必须还在；
    ///   2. 松手后两帧 → 必须还在；
    ///   3. 卡片内按下 → 不关；
    ///   4. 已武装之后在卡片外按下 → 这次才关。
    #[test]
    fn texture_preview_survives_its_own_opening_frame() {
        use crate::input::Input;
        use crate::ui::UiState;
        use becf_core::framebuffer::Framebuffer;
        use becf_core::text::FontSet;

        struct MockGame;
        impl Game for MockGame {
            fn update(&mut self, _ctx: &mut crate::game::FrameCtx) {}
        }

        let mut fb = Framebuffer::new(1180, 800);
        let mut font = FontSet::load_system();
        let mut ui_state = UiState::new();
        let mut editor = Editor::default();
        let mut game = MockGame;
        let layout = Layout {
            top: Rect::new(0.0, 0.0, 1180.0, 40.0),
            toolbar: Rect::new(0.0, 40.0, 1180.0, 36.0),
            left: Rect::new(0.0, 76.0, 250.0, 594.0),
            right: Rect::new(940.0, 76.0, 240.0, 594.0),
            center: Rect::new(250.0, 76.0, 690.0, 594.0),
            bottom: Rect::new(0.0, 670.0, 1180.0, 100.0),
            status: Rect::new(0.0, 770.0, 1180.0, 30.0),
        };

        let mut frame = |editor: &mut Editor, mouse: Vec2, pressed: bool| {
            let mut input = Input::new();
            input.mouse = mouse;
            input.mouse_pressed[0] = pressed;
            input.mouse_down[0] = pressed;
            fb.begin_hud_overlay();
            let mut ui = Ui::new(&mut fb, &mut font, &input, &mut ui_state);
            editor.draw_chrome(
                &mut ui,
                &mut game,
                &layout,
                false,
                false,
                60.0,
                false,
                ChromePhase::Full,
            );
        };

        let open = |editor: &mut Editor| {
            editor.tex_preview = Some(TexPreview {
                rel: "assets/imported/hero.png".to_string(),
                w: 2,
                h: 2,
                px: vec![0x00FF0000; 4],
                err: None,
                armed: false,
            });
        };

        // 1) 开窗帧：鼠标在项目面板（卡片外）+ 按下事件仍是双击的那一次。
        open(&mut editor);
        frame(&mut editor, Vec2::new(60.0, 700.0), true);
        assert!(
            editor.tex_preview.is_some(),
            "开窗那帧不能自己关掉（鼠标在卡片外、按下事件属于双击 png）"
        );
        assert!(
            editor.tex_preview.as_ref().unwrap().armed,
            "开窗帧结束后弹窗应已武装"
        );

        // 2) 松手后两帧：仍在（鼠标一动不动）。
        frame(&mut editor, Vec2::new(60.0, 700.0), false);
        frame(&mut editor, Vec2::new(60.0, 700.0), false);
        assert!(editor.tex_preview.is_some(), "松手后弹窗必须留在屏幕上");

        // 3) 卡片内按下：不关（2x2 贴图 → 卡片约 36x74，居中）。
        frame(&mut editor, Vec2::new(590.0, 400.0), true);
        assert!(editor.tex_preview.is_some(), "点卡片内部不关");

        // 4) 已武装之后在卡片外按下 → 这次才关。
        frame(&mut editor, Vec2::new(2.0, 2.0), true);
        assert!(editor.tex_preview.is_none(), "已武装后点窗外必须关闭");

        // 5) Esc 不受武装门控影响（新开一个，直接 Esc 关）。
        open(&mut editor);
        frame(&mut editor, Vec2::new(590.0, 400.0), false);
        {
            let mut input = Input::new();
            input.mouse = Vec2::new(590.0, 400.0);
            input.press(Key::Escape);
            fb.begin_hud_overlay();
            let mut ui = Ui::new(&mut fb, &mut font, &input, &mut ui_state);
            editor.draw_chrome(
                &mut ui,
                &mut game,
                &layout,
                false,
                false,
                60.0,
                false,
                ChromePhase::Full,
            );
        }
        assert!(editor.tex_preview.is_none(), "Esc 必须能关掉刚打开的弹窗");
    }

    /// 教程正文里的 `<!-- SHOT: … -->` 截图占位不能在面板里露出来。
    #[test]
    fn guide_strips_html_comment_placeholders() {
        assert_eq!(
            strip_html_comments("> `<!-- SHOT: 项目中心 2D 模板 -->`"),
            "> ``"
        );
        assert_eq!(strip_html_comments("正文 <!-- a -->中间<!-- b -->结尾"), "正文 中间结尾");
        assert_eq!(strip_html_comments("没有注释 <!-- 未闭合"), "没有注释 ");
        assert_eq!(strip_html_comments("纯正文"), "纯正文");
    }

    /// 2D 收口（2026-12-14）：新建场景要写进 `project.json` 的 `scenes` 列表，
    /// 但**绝不能动 `main_scene`**（那是打包入口场景）。
    #[test]
    fn register_scene_appends_without_touching_main_scene() {
        let dir = std::env::temp_dir().join(format!(
            "becf-scene-manifest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pj = dir.join("project.json");
        std::fs::write(
            &pj,
            "{\n  \"name\": \"demo\",\n  \"main_scene\": \"scenes/main.bscene\"\n}\n",
        )
        .unwrap();

        register_scene_in_manifest(&dir, "scenes/level_2.bscene").unwrap();
        let t1 = std::fs::read_to_string(&pj).unwrap();
        assert!(t1.contains("\"scenes\": [\"scenes/level_2.bscene\"]"), "{t1}");
        assert!(t1.contains("\"main_scene\": \"scenes/main.bscene\""), "{t1}");

        // 再写一个：追加进同一个数组，main_scene 仍然不动。
        register_scene_in_manifest(&dir, "scenes/level_3.bscene").unwrap();
        let t2 = std::fs::read_to_string(&pj).unwrap();
        assert!(t2.contains("\"scenes\": [\"scenes/level_2.bscene\",\"scenes/level_3.bscene\"]"), "{t2}");
        assert!(t2.contains("\"main_scene\": \"scenes/main.bscene\""), "{t2}");

        // 重复注册同一个场景：幂等（不重复追加）。
        register_scene_in_manifest(&dir, "scenes/level_3.bscene").unwrap();
        let t3 = std::fs::read_to_string(&pj).unwrap();
        assert_eq!(
            t3.matches("scenes/level_3.bscene").count(),
            1,
            "重复注册不应重复写入: {t3}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2D 收口：卷 2D 精灵接受 png/jpg/jpeg/bmp/tga（大小写不敏感）；
    /// gif/webp/psd/无扩展名必须被明确拒绝（而不是建出一片空白实体）。
    #[test]
    fn sprite_texture_gate_accepts_png_jpg_bmp_tga() {
        assert!(sprite_texture_ok("assets/imported/hero.png"));
        assert!(sprite_texture_ok("assets/imported/HERO.PNG"));
        assert!(sprite_texture_ok("assets/imported/hero.jpg"));
        assert!(sprite_texture_ok("assets/imported/hero.jpeg"));
        assert!(sprite_texture_ok("assets/imported/hero.bmp"));
        assert!(sprite_texture_ok("assets/imported/hero.tga"));
        assert!(!sprite_texture_ok("assets/imported/hero.gif"));
        assert!(!sprite_texture_ok("assets/imported/hero.webp"));
        assert!(!sprite_texture_ok("assets/imported/hero.psd"));
        assert!(!sprite_texture_ok("assets/imported/hero"));
    }

    #[test]
    fn stats_overlay_env_or_config_enables() {
        // env 强制开，即使配置为 false。
        assert!(stats_overlay_enabled_for(true, Some(false)));
        // 配置 true 开；false/None 且无 env 时关。
        assert!(stats_overlay_enabled_for(false, Some(true)));
        assert!(!stats_overlay_enabled_for(false, Some(false)));
        assert!(!stats_overlay_enabled_for(false, None));
    }

    #[test]
    fn stats_overlay_lines_format_fps_draw_and_optional_gpu() {
        let lines = stats_overlay_lines(59.6, "gl", 12, Some(3456), Some(8200));
        assert_eq!(lines[0], "60 fps · gl");
        assert!(lines[1].contains("12"), "draw calls 行: {}", lines[1]);
        assert!(lines.iter().any(|l| l.contains("3456")));
        assert!(lines.iter().any(|l| l.contains("8.20 ms")));

        // CPU 后端 / 无 GPU 统计时只保留两行，不出现 gpu/triangles 空字段。
        let cpu = stats_overlay_lines(30.0, "cpu", 0, None, None);
        assert_eq!(cpu.len(), 2);
        assert!(cpu[0].contains("30 fps"));
    }

    #[test]
    fn stats_overlay_prefers_scene_gpu_stats_over_fb_zero() {
        // 第三轮：Scene 走 GpuSceneRenderer 时 fb 计数为 0，应显示场景通道的真实数值。
        let (dc, tris, us) = stats_overlay_pick(Some((19, 98752, 3310)), 0, Some((0, 0)));
        assert_eq!(dc, 19);
        assert_eq!(tris, Some(98752));
        assert_eq!(us, Some(3310));
        // us=0 时省略 gpu 行（不显示 "gpu 0.00 ms" 误导）。
        let (_, _, us0) = stats_overlay_pick(Some((1, 294, 0)), 0, Some((0, 0)));
        assert_eq!(us0, None);
        // 非 GPU 场景通道：回退 fb 计数。
        let (dc, tris, us) = stats_overlay_pick(None, 7, Some((1200, 900)));
        assert_eq!((dc, tris, us), (7, Some(1200), Some(900)));
    }

    #[test]
    fn script_scroll_reaches_last_page_and_never_overflows() {
        // 100 行文件、10 行视图 → 最大 scroll = 90（末页刚好显示 91..100 行）。
        let total = 100usize;
        let view = 10usize;
        let mut scroll = 0usize;
        let mut accum = 0.0f32;
        // 连续 40 格下滚（wheel 为负 = 向下）。
        for _ in 0..40 {
            let (s, a) = script_scroll_apply(scroll, accum, -1.0, total, view);
            scroll = s;
            accum = a;
        }
        assert_eq!(scroll, 90, "滚到底必须停在 total−view_h，不能越界");
        // 再滚更多格也不越界。
        for _ in 0..10 {
            let (s, a) = script_scroll_apply(scroll, accum, -1.0, total, view);
            scroll = s;
            accum = a;
        }
        assert_eq!(scroll, 90, "已在底部，继续下滚不得越界");
    }

    #[test]
    fn script_scroll_reverse_returns_to_top() {
        let total = 100usize;
        let view = 10usize;
        let mut scroll = 90usize;
        let mut accum = 0.0f32;
        for _ in 0..40 {
            let (s, a) = script_scroll_apply(scroll, accum, 1.0, total, view);
            scroll = s;
            accum = a;
        }
        assert_eq!(scroll, 0, "反向滚必须回到 0 且不越界");
    }

    #[test]
    fn script_scroll_accumulates_small_pixel_deltas() {
        // 触控板像素级增量（每帧 0.2 格）不会丢失，攒够一行才动。
        let total = 100usize;
        let view = 10usize;
        let mut scroll = 0usize;
        let mut accum = 0.0f32;
        for i in 1..=6 {
            let (s, a) = script_scroll_apply(scroll, accum, -0.2, total, view);
            scroll = s;
            accum = a;
            // 0.2 格 = 0.6 行：前 1 次不足一行，累到第 2 次(1.2 行)才推进
            if i == 1 {
                assert_eq!(scroll, 0, "不足一行时不动");
            }
        }
        // 6 次 × 0.2 格 = 1.2 格 = 3.6 行 → 推进 3 行（末 0.6 行留作余量）。
        assert_eq!(scroll, 3, "小增量必须累计生效（1.2 格 = 3.6 行）: {scroll}");
        assert!(accum.abs() < 1.0, "余量保持在行为内: {accum}");
    }

    #[test]
    fn script_scroll_clamps_when_file_shorter_than_view() {
        // 5 行文件、10 行视图：max_scroll=0，任何滚动都不动。
        let (s, _a) = script_scroll_apply(0, 0.0, -1.0, 5, 10);
        assert_eq!(s, 0);
    }

    #[test]
    fn topbar_long_title_never_overlaps_menus() {
        // 用户现场：「飞机大战 · gl」这种长项目名 + 6 个菜单，顶栏不许叠字。
        let menu_widths: Vec<f32> = vec![26.0, 26.0, 26.0, 26.0, 26.0, 26.0];
        let layout = topbar_layout(1600.0, 220.0, 40.0, &menu_widths, 220.0);
        // 标题区必须给徽标让位：标题右缘 ≤ 徽标左缘 − 间距
        let title_right = layout.title_x + layout.title_avail.min(220.0);
        assert!(
            title_right + 12.0 <= layout.chip_x + 0.01,
            "标题与徽标重叠: title_right={title_right} chip_x={}", layout.chip_x
        );
        // 徽标不能压到菜单（菜单 rect 含 8px 左内边距）
        assert!(
            layout.chip_x + layout.chip_w + 4.0 <= layout.menu_rects[0].0,
            "徽标压到菜单: chip_end={} menu_left={}",
            layout.chip_x + layout.chip_w,
            layout.menu_rects[0].0
        );
        // 菜单左边界单调递增且互不相交
        let mut prev_right = f32::MIN;
        for (i, (l, r)) in layout.menu_rects.iter().enumerate() {
            assert!(*l > prev_right, "菜单 {i} 与上一个相交: {l} <= {prev_right}");
            assert!(r > l, "菜单 {i} 宽为负");
            prev_right = *r;
        }
        // 菜单起点尊重公式下限，且右侧给帧率区留出间距
        assert!(layout.menu_x >= 150.0, "菜单起点被压到 {}", layout.menu_x);
        assert!(
            prev_right <= 1600.0 - 220.0 + 0.01,
            "菜单超到右侧保留区: {prev_right}"
        );
    }

    #[test]
    fn topbar_short_title_keeps_default_menu_origin() {
        let menu_widths: Vec<f32> = vec![26.0; 6];
        let layout = topbar_layout(1600.0, 60.0, 34.0, &menu_widths, 220.0);
        // 短标题：菜单起于公式值 max(150, 66 + title_w + 徽标宽 + 24)，即 66+60+34+24=184。
        let expect: f32 = (66.0f32 + 60.0 + 34.0 + 24.0).max(150.0);
        assert_eq!(layout.menu_x, expect, "短标题菜单起点应是公式值");
        assert!(layout.title_avail >= 60.0, "短标题不该被截断");
    }

    #[test]
    fn topbar_title_gets_ellipsis_when_window_narrow() {
        // 窗口很窄：标题可用宽度必须为正，且不会把菜单推出去
        let menu_widths: Vec<f32> = vec![26.0; 6];
        let layout = topbar_layout(520.0, 400.0, 40.0, &menu_widths, 220.0);
        assert!(layout.title_avail >= 30.0, "可用宽度塌成 {}", layout.title_avail);
        let last_right = layout.menu_rects.last().unwrap().1;
        assert!(last_right <= 520.0, "窄窗菜单越界: {last_right}");
    }

    #[test]
    fn drag_validate_matches_within_tolerance_and_wraps_yaw() {
        // 完全一致（含 yaw 跨 ±π）。
        assert!(validate_drag_against_scene_node(
            "hero",
            ([1.0, 2.0, 3.0], std::f32::consts::PI),
            Some(([1.0, 2.0, 3.0], -std::f32::consts::PI)),
        )
        .is_ok());
        // 位置超差。
        assert!(validate_drag_against_scene_node(
            "hero",
            ([0.0, 0.0, 0.0], 0.0),
            Some(([0.01, 0.0, 0.0], 0.0)),
        )
        .is_err());
        // yaw 超差。
        assert!(validate_drag_against_scene_node(
            "hero",
            ([0.0, 0.0, 0.0], 0.0),
            Some(([0.0, 0.0, 0.0], 0.02)),
        )
        .is_err());
        // 宿主回读为空（节点缺失/未实现）：Err 但语义是“无法校验”，不是“数值不一致”。
        let err = validate_drag_against_scene_node("hero", ([0.0; 3], 0.0), None).unwrap_err();
        assert!(err.contains("回读为空"));
        // 数值不一致的错误必须同时带两边值，便于日志定位。
        let mismatch = validate_drag_against_scene_node(
            "hero",
            ([1.0, 0.0, 0.0], 0.0),
            Some(([0.0, 0.0, 0.0], 0.0)),
        )
        .unwrap_err();
        assert!(mismatch.contains("entity pos") && mismatch.contains("scene pos"));
    }


    #[test]
    fn error_modal_grows_with_wrapped_lines_and_caps_height() {
        let viewport = Rect::new(0.0, 0.0, 1000.0, 700.0);

        let one_line = Editor::error_modal_rect(viewport, 1);
        assert_eq!(one_line.h, 140.0);

        let three_lines = Editor::error_modal_rect(viewport, 3);
        assert_eq!(three_lines.h, 180.0);

        let capped = Editor::error_modal_rect(viewport, 20);
        assert_eq!(capped.h, 360.0);

        let (content, max_scroll) = Editor::error_modal_content_geometry(capped, 20);
        assert_eq!(content.h, 270.0);
        assert_eq!(max_scroll, 130.0);
    }

    #[test]
    fn error_modal_stays_inside_short_viewport() {
        let viewport = Rect::new(0.0, 0.0, 800.0, 200.0);
        let modal = Editor::error_modal_rect(viewport, 1);
        assert_eq!(modal.h, 140.0);
        assert!(modal.bottom() <= viewport.bottom());
    }

    fn ascii_cjk_measure(text: &str) -> f32 {
        text.chars()
            .map(|ch| if ch.is_ascii() { 6.0 } else { 11.0 })
            .sum()
    }

    fn assert_status_rows_non_overlapping(layout: &StatusLayout, window_w: f32) {
        assert!(layout.height > 0.0);
        for segment in &layout.segments {
            assert!(segment.x >= 0.0);
            assert!(segment.x + segment.width <= window_w - STATUS_PAD_X + 0.01);
        }

        let mut rows: std::collections::BTreeMap<i32, Vec<&StatusSegment>> =
            std::collections::BTreeMap::new();
        for segment in &layout.segments {
            rows.entry(segment.y as i32).or_default().push(segment);
        }
        for (_, mut row) in rows {
            row.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap());
            for pair in row.windows(2) {
                assert!(
                    pair[0].x + pair[0].width <= pair[1].x + 0.01,
                    "状态栏同行重叠：{:?} 与 {:?}",
                    pair[0],
                    pair[1]
                );
            }
        }
    }

    #[test]
    fn narrow_status_bar_uses_two_rows_and_never_overlaps() {
        let layout = layout_status_bar(
            880.0,
            "示例场景 · Stage 01 · 得分 0 · 生命 3 · 敌方剩余 8",
            "mainstream.dll",
            "Secondaryflow.dll",
            "2D 缩放 100%",
            "880 × 560 · becf 运行时",
            ascii_cjk_measure,
        );

        assert_eq!(layout.height, STATUS_TWO_ROW_H);
        assert_eq!(layout.segments.len(), 5);
        assert!(layout.segments.iter().any(|s| s.y == 5.0));
        assert!(layout.segments.iter().any(|s| s.y == 18.0));
        assert_status_rows_non_overlapping(&layout, 880.0);
    }

    #[test]
    fn wide_status_bars_keep_single_row_and_never_overlap() {
        for width in [1280.0, 1600.0] {
            let layout = layout_status_bar(
                width,
                "示例场景 · Stage 01 · 得分 0 · 生命 3 · 敌方剩余 8",
                "mainstream.dll",
                "Secondaryflow.dll",
                "2D 缩放 100%",
                &format!("{width:.0} × 800 · becf 运行时"),
                ascii_cjk_measure,
            );

            assert_eq!(layout.height, STATUSBAR_H);
            assert!(layout.segments.iter().all(|s| s.y == 5.0));
            assert_status_rows_non_overlapping(&layout, width);
        }
    }

    #[test]
    fn long_chinese_status_is_ellipsized_at_char_boundary() {
        let long_status = "示例场景".repeat(80);
        let layout = layout_status_bar(
            880.0,
            &long_status,
            "mainstream.dll",
            "Secondaryflow.dll",
            "2D 缩放 100%",
            "880 × 560 · becf 运行时",
            ascii_cjk_measure,
        );

        let game = layout
            .segments
            .iter()
            .find(|s| s.text.contains('…'))
            .expect("长中文状态应被省略");
        assert!(game.width <= 700.0);
        assert!(game.text.ends_with('…'));
        assert!(game.text.chars().count() < long_status.chars().count());
        assert!(game.text.is_char_boundary(game.text.len()));
        assert_status_rows_non_overlapping(&layout, 880.0);
    }

    #[test]
    fn status_layout_responds_to_dpi_logical_width() {
        // 150%/200% 下物理窗口放大，但编辑器布局仍按 framebuffer/逻辑尺寸计算。
        let at_150 = layout_with_sizes(880.0, 560.0, PanelSizes::default());
        let at_200 = layout_with_sizes(880.0, 560.0, PanelSizes::default());

        assert_eq!(at_150.status.h, STATUS_TWO_ROW_H);
        assert_eq!(at_200.status.h, STATUS_TWO_ROW_H);
        assert_eq!(at_150.status.y, 560.0 - STATUS_TWO_ROW_H);
        assert_eq!(at_200.status.y, 560.0 - STATUS_TWO_ROW_H);
    }

    #[test]
    fn entity_model_is_off_by_default() {
        let editor = Editor::default();
        assert!(editor.entity_model.is_none());
        assert!(editor.entity_selection.is_none());
        assert!(editor.entity_selection_set.is_empty());
        assert!(!editor.entity_add_open);
    }

    #[test]
    fn gpu_chrome_background_leaves_center_pixel_box_transparent() {
        use becf_core::framebuffer::Framebuffer;
        use becf_core::text::FontSet;
        use crate::input::Input;
        use crate::ui::UiState;

        let mut fb = Framebuffer::new(100, 100);
        fb.begin_hud_overlay();
        let mut font = FontSet::load_system();
        let input = Input::new();
        let mut ui_state = UiState::new();

        let dummy = Rect::new(0.0, 0.0, 0.0, 0.0);
        let integer = Layout {
            top: dummy,
            toolbar: dummy,
            left: dummy,
            right: dummy,
            center: Rect::new(10.0, 10.0, 50.0, 40.0),
            bottom: dummy,
            status: dummy,
        };
        let integer_rgba = {
            let mut ui = Ui::new(&mut fb, &mut font, &input, &mut ui_state);
            draw_chrome_background(&mut ui, &integer, 100.0, 100.0);
            let (w, h, rgba) = fb.hud_overlay_rgba().expect("overlay has chrome pixels");
            assert_eq!((w, h), (100, 100));
            rgba
        };
        for y in 10..50 {
            for x in 10..60 {
                let alpha = integer_rgba[(y as usize * 100 + x as usize) * 4 + 3];
                assert_eq!(alpha, 0, "integer center pixel ({x},{y}) must stay transparent");
            }
        }
        assert_eq!(integer_rgba[(10 * 100 + 9) * 4 + 3], 255);
        assert_eq!(integer_rgba[(9 * 100 + 10) * 4 + 3], 255);
        assert_eq!(integer_rgba[(50 * 100 + 10) * 4 + 3], 255);
        assert_eq!(integer_rgba[(10 * 100 + 60) * 4 + 3], 255);

        // 小数布局：中心实际拥有的像素盒是 ceil(x)..ceil(right)。
        fb.clear_hud_overlay();
        let fractional = Layout {
            center: Rect::new(10.5, 10.5, 50.5, 40.5),
            ..integer
        };
        let fractional_rgba = {
            let mut ui = Ui::new(&mut fb, &mut font, &input, &mut ui_state);
            draw_chrome_background(&mut ui, &fractional, 100.0, 100.0);
            fb.hud_overlay_rgba()
                .expect("overlay has fractional chrome pixels")
                .2
        };
        for y in 11..51 {
            for x in 11..61 {
                let alpha = fractional_rgba[(y as usize * 100 + x as usize) * 4 + 3];
                assert_eq!(alpha, 0, "fractional center pixel ({x},{y}) must stay transparent");
            }
        }
        // 小数边界外的像素仍由 chrome 覆盖，不能留下整圈透明缝。
        assert_eq!(fractional_rgba[(10 * 100 + 10) * 4 + 3], 255);
        assert_eq!(fractional_rgba[(10 * 100 + 11) * 4 + 3], 255);
        assert_eq!(fractional_rgba[(11 * 100 + 10) * 4 + 3], 255);
    }

    #[test]
    fn cube_camera_main_and_deterministic_script_chain() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("editor-test"));

        editor.create_cube("00:00");
        let id = editor.entity_selection.expect("新建立方体后应选中");
        assert_eq!(editor.entity_model.as_ref().unwrap().world.entities.len(), 1);

        editor.entity_execute(
            "00:00",
            EntityCommand::AddComponent {
                entity: id,
                kind: ComponentKind::Camera,
            },
        );
        editor.entity_execute(
            "00:00",
            EntityCommand::SetMainCameraAt {
                entity: id,
                index: 0,
            },
        );
        editor.bind_example_script("00:00");

        let entity = editor
            .entity_model
            .as_ref()
            .unwrap()
            .entity(id)
            .expect("立方体存在");
        assert!(entity.mesh.is_some());
        assert_eq!(entity.cameras.len(), 1);
        assert!(entity.cameras[0].main);
        assert_eq!(entity.scripts.len(), 1);
        assert_eq!(entity.scripts[0].path, "scripts/home_quest.becf");
        assert_eq!(entity.scripts[0].event, "start");

        // 命令历史可撤销最后一步；撤销后脚本绑定消失，但相机仍在。
        assert!(editor.entity_history.undo(editor.entity_model.as_mut().unwrap()));
        let entity = editor
            .entity_model
            .as_ref()
            .unwrap()
            .entity(id)
            .unwrap();
        assert!(entity.scripts.is_empty());
        assert_eq!(entity.cameras.len(), 1);
        assert!(entity.cameras[0].main);
    }

    #[test]
    fn editor_menu_undo_and_redo_roundtrip_a_component() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("editor-undo-test"));
        editor.create_cube("00:00");
        let id = editor.entity_selection.expect("新建立方体后应选中");

        editor.entity_execute(
            "00:00",
            EntityCommand::AddComponent {
                entity: id,
                kind: ComponentKind::Light,
            },
        );
        assert_eq!(
            editor.entity_model.as_ref().unwrap().entity(id).unwrap().lights.len(),
            1
        );

        // 菜单“撤销”：Light 行消失；实体本身仍存在，按 Unity 语义保留选择（仅剔除失效实体）。
        editor.undo_entity("00:00");
        assert!(editor.entity_selection.is_some());
        assert_eq!(editor.entity_selection_set, vec![id]);
        assert!(editor
            .entity_model
            .as_ref()
            .unwrap()
            .entity(id)
            .unwrap()
            .lights
            .is_empty());

        // 菜单“重做”：Light 行回来。
        editor.redo_entity("00:00");
        assert_eq!(
            editor.entity_model.as_ref().unwrap().entity(id).unwrap().lights.len(),
            1
        );

        // 再撤销一次再撤销：第二次应报“无可撤销”，状态不变。
        editor.undo_entity("00:00");
        editor.undo_entity("00:00");
        assert!(editor
            .entity_model
            .as_ref()
            .unwrap()
            .entity(id)
            .unwrap()
            .lights
            .is_empty());
    }

    #[test]
    fn selection_primary_set_and_legacy_hier_stay_consistent() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("selection-sync"));
        let a = editor
            .entity_model
            .as_mut()
            .unwrap()
            .world
            .insert("a", "A", crate::entity::EntityKind::Mesh);
        let b = editor
            .entity_model
            .as_mut()
            .unwrap()
            .world
            .insert("b", "B", crate::entity::EntityKind::Mesh);

        // model 模式下旧 node 下标不应被 runtime world 位置回写（不同索引空间）。
        editor.sel_hier = 777;
        editor.select_entity_id(a);
        assert_eq!(editor.entity_selection, Some(a));
        assert_eq!(editor.entity_selection_set, vec![a]);
        assert_eq!(editor.sel_hier, 777, "model 模式不得用 world 位置污染 sel_hier");

        // Shift 加选：集合保序，主选=最后点击的活动对象（Unity 语义），且仍在集合内。
        editor.add_to_selection(b);
        assert_eq!(editor.entity_selection_set, vec![a, b]);
        assert_eq!(editor.entity_selection, Some(b));
        assert!(editor
            .entity_selection
            .map(|p| editor.entity_selection_set.contains(&p))
            .unwrap_or(false));

        // Ctrl 取消主选 b：主选回退到剩余集合首元素 a。
        editor.toggle_selection(b);
        assert_eq!(editor.entity_selection_set, vec![a]);
        assert_eq!(editor.entity_selection, Some(a));

        // 清空：primary 与集合同时为空。
        editor.clear_selection();
        assert_eq!(editor.entity_selection, None);
        assert!(editor.entity_selection_set.is_empty());
    }

    #[test]
    fn shift_range_selects_contiguous_visible_rows() {
        let ids: Vec<EntityId> = (0..5).map(EntityId::from_u64).collect();
        // 锚点 1、点 3 → 连续 [1,2,3]，主选=3。
        assert_eq!(
            Editor::contiguous_range_ids(&ids, ids[1], ids[3]),
            Some(vec![ids[1], ids[2], ids[3]])
        );
        // 反向点击（锚点 4、点 2）→ [2,3,4]。
        assert_eq!(
            Editor::contiguous_range_ids(&ids, ids[4], ids[2]),
            Some(vec![ids[2], ids[3], ids[4]])
        );
        // 锚点不在可见行序（折叠/滚动/失效）→ None，调用方回退逐个追加。
        assert_eq!(
            Editor::contiguous_range_ids(&ids, EntityId::from_u64(99), ids[2]),
            None
        );
        // 同一点 → 只含该点。
        assert_eq!(
            Editor::contiguous_range_ids(&ids, ids[2], ids[2]),
            Some(vec![ids[2]])
        );
    }

    #[test]
    fn script_binding_source_is_deterministic_until_keyboard_input_exists() {
        let (path, event) = Editor::entity_script_draft(EntityId::from_u64(7));
        assert_eq!(path, "scripts/home_quest.becf");
        assert_eq!(event, "start");
    }

    #[test]
    fn b21_play_stop_state_machine_restores_transform_and_components() {
        let mut editor = Editor::default();
        assert_eq!(editor.mode, EditorMode::Edit);
        assert!(!editor.is_playing());

        let mut model = EditorModel::new("b21-state-machine");
        let id = model
            .world
            .insert("cube", "Cube", crate::entity::EntityKind::Mesh);
        model.world.get_mut(id).unwrap().transform.pos = [1.0, 2.0, 3.0];
        let scene_path = std::env::temp_dir().join(format!(
            "becf-b21-state-{}-{}.scene",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        model.scene_path = Some(scene_path.clone());
        editor.entity_model = Some(model);
        editor.select_entity_id(id);

        editor.enter_play("t");
        assert_eq!(editor.mode, EditorMode::Play);
        assert!(editor.is_playing());
        // 重复进入必须幂等，不能覆盖“进 Play 前”的快照。
        editor.enter_play("t");

        {
            let model = editor.entity_model.as_mut().unwrap();
            let e = model.world.get_mut(id).unwrap();
            e.transform.pos = [9.0, 8.0, 7.0];
            e.physics = Some(crate::entity::PhysicsComp {
                mass: 42.0,
                gravity: 1.0,
                friction: 0.2,
                restitution: 0.5,
                is_static: true,
            });
        }

        assert!(editor.stop_play("t"));
        assert_eq!(editor.mode, EditorMode::Edit);
        assert_eq!(
            editor.entity_selection,
            Some(id),
            "Stop 回滚世界后应保留仍存在实体的选择，Unity 语义不强制取消选中"
        );
        let restored = editor.entity_model.as_ref().unwrap().world.get(id).unwrap();
        assert_eq!(restored.transform.pos, [1.0, 2.0, 3.0]);
        assert!(
            restored.physics.is_none(),
            "Play 期新增组件必须随完整快照回滚，不能污染作者场景"
        );
        assert!(!scene_path.exists(), "Stop 本身不得把运行期状态落盘");

        // 已在 Edit 时 Stop 是幂等空操作。
        assert!(!editor.stop_play("t"));
        let _ = std::fs::remove_file(scene_path);
    }

    #[test]
    fn b21_gizmo_drag_state_uses_axis_screen_projection() {
        // 屏幕 y 向下、世界 Y 向上：鼠标向下 100px 沿 Y 轴产生 -2m 位移。
        let start = [0.0, 0.0, 0.0];
        let delta = drag_translate(
            start,
            transform_basis(CoordMode::Global, 0.0),
            GizmoAxis::Y,
            [0.0, 100.0],
            [0.0, -1.0],
            0.02,
            None,
        );
        assert!((delta[1] + 2.0).abs() < 1e-5, "delta={delta:?}");
        assert_eq!(delta[0], 0.0);
        assert_eq!(delta[2], 0.0);

        // X 轴拖拽不能改变 Y/Z。
        let delta = drag_translate(
            start,
            transform_basis(CoordMode::Global, 0.0),
            GizmoAxis::X,
            [50.0, 0.0],
            [1.0, 0.0],
            0.03,
            None,
        );
        assert!((delta[0] - 1.5).abs() < 1e-5);
        assert_eq!(delta[1], 0.0);
        assert_eq!(delta[2], 0.0);
    }
}

#[cfg(test)]
mod project_dimension_tests {
    use super::*;
    use becf_core::math::Rect;

    fn editor_with(vp_h: f32) -> Editor {
        let mut e = Editor::default();
        e.last_viewport = Some(Rect::new(0.0, 0.0, 1600.0, vp_h));
        e
    }

    /// template 字符串 → 维度（大小写/空白/未知值都不炸）。
    #[test]
    fn template_parses_to_dimension() {
        assert_eq!(ProjectDimension::from_template("2d"), ProjectDimension::TwoD);
        assert_eq!(ProjectDimension::from_template(" 2D "), ProjectDimension::TwoD);
        assert_eq!(ProjectDimension::from_template("3d"), ProjectDimension::ThreeD);
        assert_eq!(ProjectDimension::from_template("empty"), ProjectDimension::Empty);
        assert_eq!(ProjectDimension::from_template(""), ProjectDimension::Empty);
        assert_eq!(ProjectDimension::from_template("weird"), ProjectDimension::Empty);
        // 2D 项目锁 2D；3D/空项目默认 3D。
        assert!(ProjectDimension::TwoD.locks_to_2d());
        assert!(!ProjectDimension::TwoD.default_mode_3d());
        assert!(ProjectDimension::ThreeD.default_mode_3d());
        assert!(ProjectDimension::Empty.default_mode_3d());
    }

    /// 2D 项目：mode_3d 强制 false，切 3D 被硬拒绝且状态不变。
    #[test]
    fn two_d_project_locks_view_to_2d() {
        let mut e = editor_with(600.0);
        e.apply_project_dimension(ProjectDimension::TwoD, "unit-test");
        assert!(!e.mode_3d, "2D 项目必须 mode_3d=false");
        assert!(e.is_2d_project());
        assert!(e.editor_ortho_half_h().is_some());

        assert!(!e.set_mode_3d(true), "2D 项目切 3D 必须被拒绝");
        assert!(!e.mode_3d, "被拒绝后 mode_3d 不得改变");
        assert!(
            e.editor_camera_descriptor().unwrap().is_ortho(),
            "被拒绝后相机仍必须正交"
        );

        // 描述符必须是正交相机，且眼点在画面前方、朝 +Z 看。
        let cam = e.editor_camera_descriptor().expect("2D 必有相机");
        assert!(cam.is_ortho(), "2D Scene 相机必须正交：{:?}", cam.ortho_half_h);
        assert!((cam.ortho_half_h.unwrap() - EDIT_2D_ORTHO_H).abs() < 1e-5);
        assert!(cam.eye.z > cam.target.z, "2D 相机应在 +Z 侧朝 -Z 看（精灵正面）");
        assert!((cam.eye.x - cam.target.x).abs() < 1e-6);
    }

    /// 抓帧报告 `camera` 数组必须与编辑器 2D 相机描述逐项一致
    /// （`[eye xyz, target xyz]`，与 `capture::parse_camera` 同序）。
    #[test]
    fn capture_array_matches_editor_2d_descriptor() {
        let mut e = editor_with(600.0);
        e.apply_project_dimension(ProjectDimension::TwoD, "unit-test");
        let cam = e.editor_camera_descriptor().expect("2D 必有相机");
        let arr = cam.to_capture_array();
        assert_eq!(arr[0], cam.eye.x);
        assert_eq!(arr[1], cam.eye.y);
        assert_eq!(arr[2], cam.eye.z);
        assert_eq!(arr[3], cam.target.x);
        assert_eq!(arr[4], cam.target.y);
        assert_eq!(arr[5], cam.target.z);
        // 2D 正视：eye 在 +Z 侧、target 落在 z=0 平面；默认无平移时眼点 z=10。
        assert!(cam.eye.z > cam.target.z);
        assert!((cam.target.z).abs() < 1e-6);
        assert!((arr[2] - EDIT_2D_CAM_DIST).abs() < 1e-6);
    }

    /// 3D 项目：默认 3D 自由相机；切到 2D 辅助视图后相机变正交，切回来恢复。
    #[test]
    fn three_d_project_can_toggle_2d_plane_view() {
        let mut e = editor_with(600.0);
        e.apply_project_dimension(ProjectDimension::ThreeD, "unit-test");
        assert!(e.mode_3d, "3D 项目必须默认 mode_3d=true");
        let cam3d = e.editor_camera_descriptor().expect("3D 必有相机");
        assert!(!cam3d.is_ortho(), "3D 自由相机不得正交");
        assert_eq!(e.editor_ortho_half_h(), None, "3D 视图不应有正交半高");

        // 切 2D：允许，且相机立刻变平面正交（这是"点了没变化"的那个 bug 的守门断言）。
        assert!(e.set_mode_3d(false), "3D 项目允许切 2D 辅助视图");
        assert!(!e.mode_3d);
        let cam2d = e.editor_camera_descriptor().expect("2D 视图必有相机");
        assert!(cam2d.is_ortho(), "切到 2D 后相机必须正交");
        assert!((cam2d.eye.x - cam2d.target.x).abs() < 1e-6, "2D 相机正对 XY 平面");
        assert!(cam2d.eye.z > cam2d.target.z, "2D 相机在 +Z 侧朝 -Z 看");
        let hh = e.editor_ortho_half_h().expect("2D 视图必须有正交半高");
        assert!((hh - EDIT_2D_ORTHO_H).abs() < 1e-5);

        // 切回 3D：恢复自由相机，正交半高消失。
        assert!(e.set_mode_3d(true));
        assert!(e.mode_3d);
        assert!(!e.editor_camera_descriptor().unwrap().is_ortho());
        assert_eq!(e.editor_ortho_half_h(), None);
    }

    /// 2D 正交相机的平移/缩放：pan 只改中心、不改投影类型；zoom 只改半高。
    #[test]
    fn two_d_camera_pans_and_zooms() {
        let mut e = editor_with(600.0);
        e.apply_project_dimension(ProjectDimension::TwoD, "unit-test");
        let base = e.editor_camera_descriptor().unwrap();
        let base_h = base.ortho_half_h.unwrap();

        e.viewport.zoom = 2.0;
        let zoomed = e.editor_camera_descriptor().unwrap();
        assert!(
            (zoomed.ortho_half_h.unwrap() - base_h / 2.0).abs() < 1e-4,
            "zoom=2 半高应减半"
        );

        e.viewport.zoom = 1.0;
        e.viewport.pan_x = 100.0; // 屏幕像素：内容右移
        let panned = e.editor_camera_descriptor().unwrap();
        assert!(panned.is_ortho());
        assert!(panned.eye.x < -1e-3, "内容右移 = 相机左移，实际 {}", panned.eye.x);
        assert!((panned.eye.y).abs() < 1e-6);
    }

    /// 切项目不串状态：2D → 3D → 2D，每步视图模式都按新项目维度落定。
    #[test]
    fn switching_projects_does_not_leak_mode() {
        let mut e = editor_with(600.0);
        e.apply_project_dimension(ProjectDimension::TwoD, "proj-a");
        assert!(!e.mode_3d);
        e.apply_project_dimension(ProjectDimension::ThreeD, "proj-b");
        assert!(e.mode_3d, "切到 3D 项目必须回到 3D 视图");
        assert!(!e.editor_camera_descriptor().unwrap().is_ortho());
        e.apply_project_dimension(ProjectDimension::TwoD, "proj-c");
        assert!(!e.mode_3d, "切回 2D 项目必须重新锁 2D");
        assert!(e.editor_camera_descriptor().unwrap().is_ortho());
    }
}

#[cfg(test)]
mod editor_cam_controller_tests {
    use super::*;
    use crate::input::{Input, Key};
    use becf_core::math::{Rect, Vec2};

    fn vp() -> Rect {
        Rect::new(0.0, 0.0, 1000.0, 1000.0)
    }

    /// 右键按住 + W（可选 Shift/Ctrl）跑 n 帧；首帧进入视角模式。
    fn run_forward(c: &mut EditorCamController, n: usize, dt: f32, shift: bool, ctrl: bool) {
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.mouse_pressed[1] = true;
        input.mouse_down[1] = true;
        input.press(Key::W);
        if shift {
            input.press(Key::Shift);
        }
        if ctrl {
            input.press(Key::Ctrl);
        }
        for i in 0..n {
            if i > 0 {
                input.mouse_pressed[1] = false;
            }
            c.update(
                dt, &input, vp(), false, false, None, None, None, false,
            );
        }
    }

    #[test]
    fn forward_distance_is_dt_independent() {
        let mut a = EditorCamController::default();
        let mut b = EditorCamController::default();
        let z0 = a.pos.z;
        run_forward(&mut a, 60, 1.0 / 60.0, false, false);
        run_forward(&mut b, 120, 1.0 / 120.0, false, false);
        let da = z0 - a.pos.z;
        let db = z0 - b.pos.z;
        // 1s 理论行程 ≈ 10*(1-(1-e^-8)/8) ≈ 8.75m；两种步长误差应很小。
        assert!(da > 8.0, "60fps 行程异常: {da}");
        assert!((da - db).abs() < 0.25, "掉帧/步长导致跳速: {da} vs {db}");
    }

    #[test]
    fn shift_and_ctrl_scale_terminal_velocity() {
        let mut fast = EditorCamController::default();
        run_forward(&mut fast, 180, 1.0 / 60.0, true, false);
        assert!(
            (fast.vel.len() - 40.0).abs() < 1.0,
            "Shift 终速应≈40m/s，实际 {}",
            fast.vel.len()
        );

        let mut slow = EditorCamController::default();
        run_forward(&mut slow, 180, 1.0 / 60.0, false, true);
        assert!(
            (slow.vel.len() - 2.5).abs() < 0.2,
            "Ctrl 终速应≈2.5m/s，实际 {}",
            slow.vel.len()
        );
    }

    /// 右键门禁（Unity Scene 口径）：未进入右键视角模式时，W/A/S/D/Q/E 不得驱动相机平移。
    /// 这些字母在 Edit 态是 gizmo 工具键（W 移动 / E 旋转 / R 缩放），相机不能抢输入。
    #[test]
    fn movement_is_gated_behind_right_mouse_look() {
        let mut c = EditorCamController::default();
        let pose0 = c.pose();
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        // 不按右键：mouse_pressed[1] / mouse_down[1] 均为 false。
        for k in [
            Key::W,
            Key::A,
            Key::S,
            Key::D,
            Key::Q,
            Key::E,
        ] {
            input.press(k);
        }
        for _ in 0..30 {
            c.update(
                1.0 / 60.0,
                &input,
                vp(),
                false,
                false,
                None,
                None,
                None,
                false,
            );
        }
        assert!(!c.is_look_active(), "未按右键不应进入视角模式");
        assert_eq!(c.vel, Vec3::ZERO, "无视角模式不应产生平移速度");
        assert_eq!(c.pos, Vec3::new(0.0, 3.0, 8.0), "pos 不应被 WASD/QE 改动");
        assert_eq!(c.pivot, Vec3::new(0.0, 1.0, 0.0), "pivot 不应被 WASD/QE 改动");
        assert_eq!(c.pose(), pose0, "四字段位姿必须原样保留");
    }

    #[test]
    fn focus_loss_clears_velocity_and_keeps_position() {
        let mut c = EditorCamController::default();
        run_forward(&mut c, 30, 1.0 / 60.0, false, false);
        assert!(c.vel.len() > 1.0);
        let before = c.pos;

        // 失焦/切窗口路径：清键 + 退出视角 + 速度归零。
        c.on_focus_lost();
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        for _ in 0..10 {
            c.update(
                1.0 / 60.0, &input, vp(), false, false, None, None, None, false,
            );
        }
        assert_eq!(c.vel, Vec3::ZERO);
        assert_eq!(c.pos, before);
        assert!(!c.is_look_active());
    }

    #[test]
    fn clear_all_empties_key_bitmap_and_mouse_buttons() {
        let mut input = Input::default();
        input.press(Key::W);
        input.press(Key::Shift);
        input.mouse_down[1] = true;
        input.mouse_pressed[1] = true;
        input.clear_all();
        assert!(!input.is_down(Key::W));
        assert!(!input.is_down(Key::Shift));
        assert!(!input.mouse_down[1]);
        assert!(!input.mouse_pressed[1]);
    }

    #[test]
    fn wheel_dolly_moves_toward_cursor_ray_without_fov_change() {
        let mut c = EditorCamController::default();
        let start = c.pos;
        let dir = c.forward();
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.wheel = 1.0;
        // 光标射线命中距离 10m；每格 dolly = 0.1*10 = 1.0m。
        c.update(
            1.0 / 60.0,
            &input,
            vp(),
            false,
            false,
            None,
            None,
            Some((start, dir, Some(10.0))),
            false,
        );
        let expected = start + dir * 1.0;
        assert!((c.pos - expected).len() < 1e-4);
        assert!((c.last_dolly - 1.0).abs() < 1e-5);
        assert!((c.descriptor().fov_y - EDIT_CAM_FOV_Y).abs() < 1e-6);
    }

    #[test]
    fn play_scene_allows_editor_camera_but_play_game_freezes() {
        let mut editor = Editor::default();
        editor.mode_3d = true;
        editor.enter_play("00:00");
        editor.set_viewport_tab(ViewportTab::Scene);

        let game = crate::game::EmptyGame::new();
        let vp = Rect::new(0.0, 0.0, 1000.0, 1000.0);
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.mouse_pressed[1] = true;
        input.mouse_down[1] = true;
        input.mouse_delta = Vec2::new(120.0, 40.0);

        let before = editor.editor_camera_descriptor().unwrap();
        editor.update_editor_camera(1.0 / 60.0, &input, vp, &game);
        let after_scene = editor.editor_camera_descriptor().unwrap();
        assert!(
            (after_scene.target - before.target).len() > 1e-4,
            "Play + Scene 必须允许右键导航编辑器相机"
        );

        // Play + Game：编辑器相机冻结，右键不能改它。
        editor.set_viewport_tab(ViewportTab::Game);
        input.mouse_pressed[1] = false;
        input.mouse_delta = Vec2::new(-200.0, -80.0);
        let frozen = editor.editor_camera_descriptor().unwrap();
        editor.update_editor_camera(1.0 / 60.0, &input, vp, &game);
        let after_game = editor.editor_camera_descriptor().unwrap();
        assert_eq!(after_game.eye, frozen.eye);
        assert_eq!(after_game.target, frozen.target);
    }

    #[test]
    fn pitch_is_clamped_to_pm_89_degrees() {        let mut c = EditorCamController::default();
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.mouse_pressed[1] = true;
        input.mouse_down[1] = true;
        input.mouse_delta = Vec2::new(0.0, 100_000.0);
        c.update(1.0 / 60.0, &input, vp(), false, false, None, None, None, false);
        assert!(c.pitch <= EDIT_CAM_PITCH_LIMIT + 1e-6);
        input.mouse_delta = Vec2::new(0.0, -100_000.0);
        c.update(1.0 / 60.0, &input, vp(), false, false, None, None, None, false);
        assert!(c.pitch >= -EDIT_CAM_PITCH_LIMIT - 1e-6);
    }

    #[test]
    fn right_look_turns_90_degrees() {
        let mut c = EditorCamController::default();
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.mouse_pressed[1] = true;
        input.mouse_down[1] = true;
        input.mouse_delta = Vec2::new(
            std::f32::consts::FRAC_PI_2 / EDIT_CAM_LOOK_SENS,
            0.0,
        );
        c.update(1.0 / 60.0, &input, vp(), false, false, None, None, None, false);
        assert!((c.yaw + std::f32::consts::FRAC_PI_2).abs() < 1e-4);
    }

    #[test]
    fn f_focus_frames_selected_aabb() {
        let mut c = EditorCamController::default();
        c.pos = Vec3::new(0.0, 10.0, 20.0);
        c.pivot = Vec3::ZERO;
        c.sync_angles_from_offset();
        let mut input = Input::default();
        input.press(Key::F);
        let aabb = Some(([-1.0, -1.0, -1.0], [1.0, 1.0, 1.0]));
        c.update(1.0 / 60.0, &input, vp(), false, false, aabb, None, None, false);
        assert!((c.pivot - Vec3::ZERO).len() < 1e-4);
        let dist = (c.pos - c.pivot).len();
        let want = 1.0 * EDIT_CAM_FOCUS_MARGIN / (EDIT_CAM_FOV_Y * 0.5).tan();
        assert!((dist - want).abs() < 1e-3, "dist={dist} want={want}");
    }

    /// gizmo 验收：拖 X 轴只改 X 分量并打印向量/模长；选中 JSON 在 id 与 null 间切换；
    /// Play 态 begin_gizmo_drag 必须被门控（不显示/不拖）。
    #[test]
    fn gizmo_drag_x_selection_json_and_play_gate() {
        struct MockGame {
            cam: EditorCamera,
            syncs: Vec<(String, [f32; 3], f32, [f32; 3])>,
        }
        impl Game for MockGame {
            fn update(&mut self, _ctx: &mut crate::game::FrameCtx) {}
            fn editor_camera(&self) -> Option<EditorCamera> {
                Some(self.cam.clone())
            }
            fn editor_sync_entity_transform(
                &mut self,
                _entity_id: crate::entity::EntityId,
                scene_id: &str,
                pos: [f32; 3],
                yaw: f32,
                scale: [f32; 3],
            ) {
                self.syncs
                    .push((scene_id.to_string(), pos, yaw, scale));
            }
        }

        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("gizmo-drag"));
        editor.create_cube("00:00");
        let id = editor.entity_selection.expect("新建立方体后选中");
        editor.tool = 1; // Translate

        let cam = EditorCamera::perspective(Vec3::new(0.0, 3.0, 8.0), Vec3::new(0.0, 0.0, 0.0), Vec3::UP, 60.0_f32.to_radians());
        let mut game = MockGame {
            cam: cam.clone(),
            syncs: Vec::new(),
        };
        let vp = Rect::new(288.0, 76.0, 984.0, 582.0);

        let model = editor.entity_model.as_ref().unwrap();
        let geom = Editor::gizmo_geometry_build(
            model,
            id,
            &cam,
            vp,
            CoordMode::Global,
            PivotMode::Pivot,
        )
        .expect("gizmo 几何");
        let before = model.world.get(id).unwrap().transform.pos;

        // 在 X 锥尖按下，沿 X 屏幕方向拖 120px。
        let tip = geom.axis_x;
        assert!(editor.begin_gizmo_drag(&game, vp, Vec2::new(tip[0], tip[1])));
        let dx = tip[0] - geom.origin[0];
        let dy = tip[1] - geom.origin[1];
        let len = (dx * dx + dy * dy).sqrt().max(1e-6);
        let mouse = Vec2::new(tip[0] + dx / len * 120.0, tip[1] + dy / len * 120.0);
        editor.update_gizmo_drag(&mut game, mouse, None);

        let after = editor
            .entity_model
            .as_ref()
            .unwrap()
            .world
            .get(id)
            .unwrap()
            .transform
            .pos;
        let delta = [after[0] - before[0], after[1] - before[1], after[2] - before[2]];
        let norm = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
        eprintln!(
            "[GIZMO-X] before=[{:.4},{:.4},{:.4}] after=[{:.4},{:.4},{:.4}] delta=[{:.4},{:.4},{:.4}] norm={:.4}m",
            before[0], before[1], before[2], after[0], after[1], after[2],
            delta[0], delta[1], delta[2], norm
        );
        assert!(delta[0].abs() > 0.1, "X 应明显变化，实际 {delta:?}");
        assert!(delta[1].abs() < 1e-6 && delta[2].abs() < 1e-6, "仅 X 分量变化");

        // 宿主桥接：拖动必须经 editor_sync_entity_transform 把新值回灌 game，
        // 且最后一次同步的 pos 与 EditorModel.world 最终值一致（先宿主后 world）。
        assert!(
            !game.syncs.is_empty(),
            "拖动必须调用 editor_sync_entity_transform"
        );
        let (_sid, spos, _syaw, _sscale) = game.syncs.last().unwrap();
        for i in 0..3 {
            assert!(
                (spos[i] - after[i]).abs() < 1e-6,
                "宿主同步 pos[{i}]={} 应等于 world 最终值 {}",
                spos[i],
                after[i]
            );
        }

        // 选中证据 JSON：id 与 null。
        let tmp = std::env::temp_dir().join("becf-gizmo-selection-test.json");
        editor.evidence_path = Some(tmp.clone());
        let layout = Layout {
            top: vp,
            toolbar: vp,
            left: vp,
            right: vp,
            center: vp,
            bottom: vp,
            status: vp,
        };
        editor.write_evidence_state(&layout);
        let txt = std::fs::read_to_string(&tmp).unwrap();
        assert!(txt.contains("\"selected\":{\"id\":"), "选中 JSON 应含 id: {txt}");
        editor.clear_selection(); // 点空白：清空选择
        editor.write_evidence_state(&layout);
        let txt2 = std::fs::read_to_string(&tmp).unwrap();
        assert!(txt2.contains("\"selected\":null"), "空白后应为 null: {txt2}");
        let _ = std::fs::remove_file(&tmp);

        // Play 门控：进入 Play 后不允许开始 gizmo 拖拽。
        editor.enter_play("00:00");
        assert!(editor.is_playing());
        assert!(!editor.begin_gizmo_drag(&game, vp, Vec2::new(tip[0], tip[1])));
    }

    /// Stop 后应回到进入 Play 前的视口标签（默认 Scene），而不是停在空的 Game 预览。
    #[test]
    fn stop_restores_viewport_tab_from_before_play() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("tab-restore"));
        editor.create_cube("00:00");
        assert_eq!(editor.viewport_tab(), ViewportTab::Scene);
        editor.enter_play("00:00");
        // 模拟 enter_play 默认强制切到 Game（BECF_EDITOR_PLAY_TAB=scene 时也不影响）。
        editor.viewport_tab = ViewportTab::Game;
        assert!(editor.is_playing());
        editor.stop_play("00:00");
        assert!(!editor.is_playing());
        assert_eq!(
            editor.viewport_tab(),
            ViewportTab::Scene,
            "Stop 应还原 Play 前的 Scene 标签"
        );
    }

    /// Play 中用户手动切过标签时，Stop 尊重当前标签，不强制跳回 Play 前。
    #[test]
    fn stop_keeps_tab_when_user_manually_switched_during_play() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("tab-manual"));
        editor.create_cube("00:00");
        editor.set_viewport_tab(ViewportTab::Game);
        editor.enter_play("00:00");
        // 模拟用户在 Play 中点 Scene 标签（点击处理会置 play_tab_manual_switch）。
        editor.viewport_tab = ViewportTab::Scene;
        editor.play_tab_manual_switch = true;
        editor.stop_play("00:00");
        assert_eq!(
            editor.viewport_tab(),
            ViewportTab::Scene,
            "用户 Play 中手动切到 Scene，Stop 不应强制跳回 Game"
        );
    }

    /// 回归：`tabs_named` 无输入时原样返回当前选中索引。旧实现每帧把
    /// `picked == 1` 当点击，Play 中 Game 选中态会持续置位 manual，导致 Stop 不还原。
    #[test]
    fn tab_pick_unchanged_selection_is_not_user_switch() {
        assert!(!Editor::tab_pick_is_user_change(1, 1));
        assert!(!Editor::tab_pick_is_user_change(0, 0));
        assert!(Editor::tab_pick_is_user_change(0, 1));
        assert!(Editor::tab_pick_is_user_change(1, 0));
    }

    /// Play 期编辑命令必须被拒绝（Unity：Play 中不写回场景）。
    /// 否则 Play 里 Ctrl+Z / 删除 / 复制会就地改编辑器世界，Stop 又用快照覆盖，
    /// 表现为"撤销无效 / 物体跳变"这类串线症状。
    #[test]
    fn play_rejects_entity_commands_and_undo_redo() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("play-edit-gate"));
        editor.create_cube("00:00");
        let id = editor.entity_selection.expect("新建立方体后选中");
        let pos_before = editor
            .entity_model
            .as_ref()
            .unwrap()
            .world
            .get(id)
            .unwrap()
            .transform
            .pos;
        let count_before = editor.entity_model.as_ref().unwrap().world.iter().count();

        editor.enter_play("00:00");
        assert!(editor.is_playing());

        // ① 移动命令被拒：位置与实体数不变。
        editor.entity_execute(
            "00:00",
            EntityCommand::SetTransform {
                entity: id,
                pos: [9.0, 9.0, 9.0],
                yaw: 0.0,
                scale: [1.0, 1.0, 1.0],
            },
        );
        let model = editor.entity_model.as_ref().unwrap();
        let pos_after = model.world.get(id).unwrap().transform.pos;
        assert_eq!(pos_after, pos_before, "Play 期不应改实体位置");
        assert_eq!(model.world.iter().count(), count_before, "Play 期不应增删实体");

        // ② 撤销/重做不改变世界（编辑栈在 Play 期不参与）。
        editor.undo_entity("00:00");
        editor.redo_entity("00:00");
        let pos_after_undo = editor
            .entity_model
            .as_ref()
            .unwrap()
            .world
            .get(id)
            .unwrap()
            .transform
            .pos;
        assert_eq!(pos_after_undo, pos_before, "Play 期撤销不应生效");

        // ③ Stop 后恢复可编辑。
        editor.stop_play("00:00");
        assert!(!editor.is_playing());
        editor.entity_execute(
            "00:00",
            EntityCommand::SetTransform {
                entity: id,
                pos: [2.0, 0.0, 0.0],
                yaw: 0.0,
                scale: [1.0, 1.0, 1.0],
            },
        );
        let pos_stop = editor
            .entity_model
            .as_ref()
            .unwrap()
            .world
            .get(id)
            .unwrap()
            .transform
            .pos;
        assert!((pos_stop[0] - 2.0).abs() < 1e-5, "Stop 后应可编辑，实际 {pos_stop:?}");
    }

    /// GAP 3.4 回归：Center 模式 gizmo 原点＝选中世界 AABB 中心；Pivot 模式＝实体枢轴位置。
    #[test]
    fn gizmo_center_origin_projects_world_aabb_center() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("gizmo-center"));
        editor.create_cube("00:00");
        let id = editor.entity_selection.expect("新建立方体后选中");
        let model = editor.entity_model.as_ref().unwrap();
        let (mn, mx) = model
            .world
            .entity_world_aabb(id)
            .expect("立方体应有世界 AABB");
        let center = [
            (mn[0] + mx[0]) * 0.5,
            (mn[1] + mx[1]) * 0.5,
            (mn[2] + mx[2]) * 0.5,
        ];
        let cam = EditorCamera::perspective(Vec3::new(0.0, 3.0, 8.0), Vec3::new(0.0, 0.0, 0.0), Vec3::UP, EDIT_CAM_FOV_Y);
        let vp = Rect::new(288.0, 76.0, 984.0, 582.0);
        let eye = [cam.eye.x, cam.eye.y, cam.eye.z];
        let target = [cam.target.x, cam.target.y, cam.target.z];
        let up = [cam.up.x, cam.up.y, cam.up.z];
        let vp4 = [vp.x, vp.y, vp.w, vp.h];

        let geom_center = Editor::gizmo_geometry_build(
            model,
            id,
            &cam,
            vp,
            CoordMode::Global,
            PivotMode::Center,
        )
        .unwrap();
        let proj_center =
            gizmo_project_point(eye, target, up, cam.fov_y, vp4, center).unwrap();
        assert!(
            (geom_center.origin[0] - proj_center[0]).abs() < 1e-3
                && (geom_center.origin[1] - proj_center[1]).abs() < 1e-3,
            "Center 原点应投影自 AABB 中心：{:?} vs {:?}",
            geom_center.origin,
            proj_center
        );

        let e = model.world.get(id).unwrap();
        let geom_pivot = Editor::gizmo_geometry_build(
            model,
            id,
            &cam,
            vp,
            CoordMode::Global,
            PivotMode::Pivot,
        )
        .unwrap();
        let proj_pos =
            gizmo_project_point(eye, target, up, cam.fov_y, vp4, e.transform.pos).unwrap();
        assert!(
            (geom_pivot.origin[0] - proj_pos[0]).abs() < 1e-3
                && (geom_pivot.origin[1] - proj_pos[1]).abs() < 1e-3,
            "Pivot 原点应投影自实体枢轴位置：{:?} vs {:?}",
            geom_pivot.origin,
            proj_pos
        );
    }

    /// GAP 3.3/父链回归：gizmo 原点与局部轴取 `world_transform` 的世界位置/世界 yaw，
    /// 父级旋转后子物体轴方向跟随，而不是用子实体局部 transform。
    #[test]
    fn gizmo_geometry_uses_parent_world_pose() {
        use std::f32::consts::FRAC_PI_2;
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("gizmo-parent"));
        let _root;
        let child;
        {
            let world = &mut editor.entity_model.as_mut().unwrap().world;
            _root = world.insert("root", "Root", crate::entity::EntityKind::Group);
            child = world.insert("child", "Child", crate::entity::EntityKind::Mesh);
            world.set_parent(child, Some(_root));
            {
                let r = world.get_mut(_root).unwrap();
                r.transform.pos = [10.0, 0.0, 0.0];
                r.transform.yaw = FRAC_PI_2;
            }
            world.get_mut(child).unwrap().transform.pos = [1.0, 2.0, 0.0];
        }
        let model = editor.entity_model.as_ref().unwrap();
        let (world_pos, world_yaw, _) = model.world.world_transform(child).unwrap();

        let cam = EditorCamera::perspective(Vec3::new(0.0, 3.0, 8.0), Vec3::new(0.0, 0.0, 0.0), Vec3::UP, EDIT_CAM_FOV_Y);
        let vp = Rect::new(288.0, 76.0, 984.0, 582.0);
        let geom = Editor::gizmo_geometry_build(
            model,
            child,
            &cam,
            vp,
            CoordMode::Local,
            PivotMode::Pivot,
        )
        .unwrap();

        let eye = [cam.eye.x, cam.eye.y, cam.eye.z];
        let target = [cam.target.x, cam.target.y, cam.target.z];
        let up = [cam.up.x, cam.up.y, cam.up.z];
        let vp4 = [vp.x, vp.y, vp.w, vp.h];

        // 原点投影自世界位置（父链累加后），不是子局部 pos。
        let proj_origin =
            gizmo_project_point(eye, target, up, cam.fov_y, vp4, world_pos).unwrap();
        assert!(
            (geom.origin[0] - proj_origin[0]).abs() < 1e-3
                && (geom.origin[1] - proj_origin[1]).abs() < 1e-3,
            "原点应投影自 world_transform 世界位置：{:?} vs {:?}",
            geom.origin,
            proj_origin
        );

        // Local X 轴端点按世界 yaw（父 yaw + 子 yaw）累加后的基向量投影。
        let basis = transform_basis(CoordMode::Local, world_yaw);
        let endpoint = [
            world_pos[0] + basis[0][0],
            world_pos[1] + basis[0][1],
            world_pos[2] + basis[0][2],
        ];
        let proj_end = gizmo_project_point(eye, target, up, cam.fov_y, vp4, endpoint).unwrap();
        assert!(
            (geom.axis_x[0] - proj_end[0]).abs() < 1e-3
                && (geom.axis_x[1] - proj_end[1]).abs() < 1e-3,
            "Local X 轴应沿父链世界 yaw 后的基向量：{:?} vs {:?}",
            geom.axis_x,
            proj_end
        );
    }

    /// GAP 3.4 回归：Center 模式绕包围盒中心旋转，旋转后世界 AABB 中心保持不动。
    #[test]
    fn center_rotate_keeps_world_aabb_center() {
        struct MockGame {
            cam: EditorCamera,
            syncs: Vec<(String, [f32; 3], f32, [f32; 3])>,
        }
        impl Game for MockGame {
            fn update(&mut self, _ctx: &mut crate::game::FrameCtx) {}
            fn editor_camera(&self) -> Option<EditorCamera> {
                Some(self.cam.clone())
            }
            fn editor_sync_entity_transform(
                &mut self,
                _entity_id: crate::entity::EntityId,
                scene_id: &str,
                pos: [f32; 3],
                yaw: f32,
                scale: [f32; 3],
            ) {
                self.syncs
                    .push((scene_id.to_string(), pos, yaw, scale));
            }
        }

        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("gizmo-center-rotate"));
        editor.create_cube("00:00");
        let id = editor.entity_selection.expect("新建立方体后选中");
        editor.tool = 2; // Rotate
        editor.pivot_mode = PivotMode::Center;

        let cam = EditorCamera::perspective(Vec3::new(0.0, 3.0, 8.0), Vec3::new(0.0, 0.0, 0.0), Vec3::UP, EDIT_CAM_FOV_Y);
        let mut game = MockGame {
            cam: cam.clone(),
            syncs: Vec::new(),
        };
        let vp = Rect::new(288.0, 76.0, 984.0, 582.0);

        let center_of = |world: &EditorModel| -> [f32; 3] {
            let (mn, mx) = world.world.entity_world_aabb(id).expect("立方体应有 AABB");
            [
                (mn[0] + mx[0]) * 0.5,
                (mn[1] + mx[1]) * 0.5,
                (mn[2] + mx[2]) * 0.5,
            ]
        };
        let before = center_of(editor.entity_model.as_ref().unwrap());

        let geom = Editor::gizmo_geometry_build(
            editor.entity_model.as_ref().unwrap(),
            id,
            &cam,
            vp,
            CoordMode::Global,
            PivotMode::Center,
        )
        .expect("gizmo 几何");
        // 旋转环命中：环上一点取 X 轴端点。
        assert!(editor.begin_gizmo_drag(
            &game,
            vp,
            Vec2::new(geom.axis_x[0], geom.axis_x[1])
        ));
        editor.update_gizmo_drag(&mut game, Vec2::new(geom.origin[0] + 120.0, geom.origin[1]), None);

        let after = center_of(editor.entity_model.as_ref().unwrap());
        assert!(
            (after[0] - before[0]).abs() < 1e-4
                && (after[1] - before[1]).abs() < 1e-4
                && (after[2] - before[2]).abs() < 1e-4,
            "绕 Center 旋转后 AABB 中心应保持不动：{before:?} → {after:?}"
        );
        let moved_yaw = editor
            .entity_model
            .as_ref()
            .unwrap()
            .world
            .get(id)
            .unwrap()
            .transform
            .yaw;
        assert!(moved_yaw.abs() > 1e-3, "旋转拖拽应改变 yaw：{moved_yaw}");
    }

    #[test]
    fn play_freezes_editor_pose_even_with_wasd() {
        let mut c = EditorCamController::default();
        let before = c.pose();
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.mouse_pressed[1] = true;
        input.mouse_down[1] = true;
        input.press(Key::W);
        for _ in 0..30 {
            c.update(1.0 / 60.0, &input, vp(), false, false, None, None, None, true);
        }
        assert_eq!(c.pose(), before);
        assert_eq!(c.vel, Vec3::ZERO);
    }

    #[test]
    fn pose_json_roundtrip_has_four_fields() {
        let p = EditorPose::new([1.0, 2.0, 3.0], 0.5, -0.2, [4.0, 5.0, 6.0]);
        let v = becf_json::parse(&p.to_json()).expect("pose json");
        assert_eq!(v.get("yaw").and_then(|x| x.as_f64()).unwrap() as f32, 0.5);
        assert_eq!(v.get("pitch").and_then(|x| x.as_f64()).unwrap() as f32, -0.2);
        assert_eq!(v.get("pos").and_then(|a| a.at(2)).and_then(|x| x.as_f64()).unwrap() as f32, 3.0);
        assert_eq!(v.get("pivot").and_then(|a| a.at(0)).and_then(|x| x.as_f64()).unwrap() as f32, 4.0);
    }

    /// 验收数值打印（`cargo test -- --nocapture`）：W 2s 位移、90° yaw、dolly、
    /// 松键滑停/松右键归零、失焦清位图。数值来自真实控制器代码，非估算。
    #[test]
    fn acceptance_numbers_printed() {
        let dt = 1.0 / 60.0;
        let vp = vp();

        // ① W 按住 2s（右键视角），记录首末位姿与位移向量。
        let mut c = EditorCamController::default();
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.mouse_pressed[1] = true;
        input.mouse_down[1] = true;
        input.press(Key::W);
        let p0 = c.pose();
        for i in 0..120 {
            if i > 0 {
                input.mouse_pressed[1] = false;
            }
            c.update(dt, &input, vp, false, false, None, None, None, false);
        }
        let p1 = c.pose();
        let d = [p1.pos[0] - p0.pos[0], p1.pos[1] - p0.pos[1], p1.pos[2] - p0.pos[2]];
        let dn = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        eprintln!(
            "[ACCEPT] W2s pos0=[{:.4},{:.4},{:.4}] pos1=[{:.4},{:.4},{:.4}] delta=[{:.4},{:.4},{:.4}] norm={:.4}m",
            p0.pos[0], p0.pos[1], p0.pos[2], p1.pos[0], p1.pos[1], p1.pos[2], d[0], d[1], d[2], dn
        );

        // ① 90° yaw：注入 dx=(π/2)/0.0024。
        let mut cy = EditorCamController::default();
        let mut iy = Input::default();
        iy.mouse = Vec2::new(500.0, 500.0);
        iy.mouse_pressed[1] = true;
        iy.mouse_down[1] = true;
        cy.update(dt, &iy, vp, false, false, None, None, None, false);
        let y0 = cy.yaw;
        iy.mouse_pressed[1] = false;
        iy.mouse_delta = Vec2::new(std::f32::consts::FRAC_PI_2 / EDIT_CAM_LOOK_SENS, 0.0);
        cy.update(dt, &iy, vp, false, false, None, None, None, false);
        let dyaw = cy.yaw - y0;
        eprintln!(
            "[ACCEPT] yaw delta={:.6}rad = {:.3}deg (期望 -1.570796rad / -90.000deg)",
            dyaw,
            dyaw.to_degrees()
        );

        // ① dolly：光标射线命中 10m，滚轮一格。
        let mut cd = EditorCamController::default();
        let start = cd.pos;
        let dir = cd.forward();
        let mut id = Input::default();
        id.mouse = Vec2::new(500.0, 500.0);
        id.wheel = 1.0;
        cd.update(
            dt, &id, vp, false, false, None, None,
            Some((start, dir, Some(10.0))), false,
        );
        let dd = (cd.pos - start).len();
        eprintln!("[ACCEPT] dolly distance={:.4}m (期望 1.0000m, 命中深度10m*0.1)", dd);

        // ② 松 W（仍按住右键）阻尼滑停：统计速度降到 1e-3 的帧数/时间。
        let mut cs = EditorCamController::default();
        let mut is = Input::default();
        is.mouse = Vec2::new(500.0, 500.0);
        is.mouse_pressed[1] = true;
        is.mouse_down[1] = true;
        is.press(Key::W);
        for i in 0..120 {
            if i > 0 {
                is.mouse_pressed[1] = false;
            }
            cs.update(dt, &is, vp, false, false, None, None, None, false);
        }
        is.release(Key::W);
        let mut v_at_05s = 0.0f32;
        let mut settle_frames = 0usize;
        for i in 0..120 {
            cs.update(dt, &is, vp, false, false, None, None, None, false);
            if i == 29 {
                v_at_05s = cs.vel.len();
            }
            if cs.vel.len() < EDIT_CAM_VEL_EPS && settle_frames == 0 {
                settle_frames = i + 1;
            }
        }
        eprintln!(
            "[ACCEPT] W-up(仍按住右键) vel@0.5s={:.4}m/s, 降到{:.0e}用{}帧({:.2}s)",
            v_at_05s,
            EDIT_CAM_VEL_EPS,
            settle_frames,
            settle_frames as f32 * dt
        );

        // ② 松右键：release_look 立即清零，当帧位移为 0（验收"松右键 0.5s 内位移=0"）。
        is.mouse_down[1] = false;
        cs.update(dt, &is, vp, false, false, None, None, None, false);
        eprintln!(
            "[ACCEPT] RMB-release vel={:.6} last_move={:.6} look={}",
            cs.vel.len(),
            cs.last_move.len(),
            cs.is_look_active()
        );
        assert_eq!(cs.vel, Vec3::ZERO);
        assert_eq!(cs.last_move, Vec3::ZERO);

        // ② 失焦：clear_all 后按键位图为空（W/Shift/右键）。
        let mut ic = Input::default();
        ic.press(Key::W);
        ic.press(Key::Shift);
        ic.mouse_down[1] = true;
        ic.mouse_pressed[1] = true;
        ic.clear_all();
        eprintln!(
            "[ACCEPT] after clear_all W={} Shift={} RMB_down={} RMB_pressed={}",
            ic.is_down(Key::W),
            ic.is_down(Key::Shift),
            ic.mouse_down[1],
            ic.mouse_pressed[1]
        );

        // ④ Play 冻结：playing=true 跑 30 帧，四字段全等。
        let mut cp = EditorCamController::default();
        let before = cp.pose();
        let mut ip = Input::default();
        ip.mouse = Vec2::new(500.0, 500.0);
        ip.mouse_pressed[1] = true;
        ip.mouse_down[1] = true;
        ip.press(Key::W);
        for _ in 0..30 {
            cp.update(dt, &ip, vp, false, false, None, None, None, true);
        }
        let after = cp.pose();
        eprintln!(
            "[ACCEPT] play-freeze max_diff={:.8} (pos/yaw/pitch/pivot 全等)",
            before.max_abs_diff(&after)
        );

        // 断言数量级/方向，防止打印测试被误改。
        assert!(dn > 8.0, "W 2s 位移应在 8m 量级，实际 {dn}");
        assert!((dyaw + std::f32::consts::FRAC_PI_2).abs() < 1e-4);
        assert!((dd - 1.0).abs() < 1e-4);
        assert!(settle_frames > 0, "阻尼最终应归零");
        assert_eq!(before, after);
    }

    /// 2026-12-12 回归：右键 look 转 90° 后，**画面朝向（descriptor 的 eye→target）
    /// 必须跟着转**，且位置不动、到 pivot 的半径不变。
    /// 修复前只改 yaw/pitch 不同步 pivot，画面原地不转（验收取证发现）。
    #[test]
    fn look_rotation_turns_descriptor_view_and_keeps_position() {
        let mut c = EditorCamController::default();
        let before = c.descriptor();
        let fwd_before = (before.target - before.eye).normalized();
        let radius_before = (c.pos - c.pivot).len();
        let pos_before = c.pos;

        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.mouse_pressed[1] = true;
        input.mouse_down[1] = true;
        input.mouse_delta = Vec2::new(std::f32::consts::FRAC_PI_2 / EDIT_CAM_LOOK_SENS, 0.0);
        c.update(1.0 / 60.0, &input, vp(), false, false, None, None, None, false);

        let after = c.descriptor();
        let fwd_after = (after.target - after.eye).normalized();
        // yaw 只绕 Y 转：水平投影（XZ）应正好转 90°，即两水平分量互相垂直。
        // （整体 cos 不为 0 是因为 pitch≠0：默认机位 pitch≈0.25 rad。）
        let h0 = Vec2::new(fwd_before.x, fwd_before.z).normalized();
        let h1 = Vec2::new(fwd_after.x, fwd_after.z).normalized();
        let cos_h = h0.dot(h1);
        assert!(
            cos_h.abs() < 1e-3,
            "转 90° 后水平朝向应与原来垂直，实际 cos_h={cos_h}"
        );
        assert!(
            fwd_before.dot(fwd_after) < 0.2,
            "画面朝向必须明显改变（修复前完全不变）"
        );
        assert!((c.pos - pos_before).len() < 1e-6, "fly 语义：位置不动");
        assert!(
            ((c.pos - c.pivot).len() - radius_before).abs() < 1e-4,
            "到 pivot 的半径应保持"
        );
        // 朝向与 yaw/pitch 自洽：descriptor 前向 == forward()
        let f = c.forward();
        assert!((fwd_after - f).len() < 1e-4, "descriptor 朝向应等于 forward()");
    }

    /// 2026-12-12 回归：WASD/QE 平移与滚轮 dolly 都不得改变朝向（pos/pivot 同步平移）。
    #[test]
    fn translation_and_dolly_keep_view_direction() {
        let mut c = EditorCamController::default();
        let dir0 = (c.pivot - c.pos).normalized();
        let radius0 = (c.pos - c.pivot).len();
        run_forward(&mut c, 60, 1.0 / 60.0, false, false);
        let dir1 = (c.pivot - c.pos).normalized();
        assert!((dir1 - dir0).len() < 1e-5, "平移后朝向变了：{dir0:?} → {dir1:?}");
        assert!(((c.pos - c.pivot).len() - radius0).abs() < 1e-4, "平移后半径变了");

        let start = c.pos;
        let dir = c.forward();
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.wheel = 1.0;
        c.update(
            1.0 / 60.0,
            &input,
            vp(),
            false,
            false,
            None,
            None,
            Some((start, dir, Some(10.0))),
            false,
        );
        let dir2 = (c.pivot - c.pos).normalized();
        assert!((dir2 - dir0).len() < 1e-5, "dolly 后朝向变了：{dir0:?} → {dir2:?}");
        // GAP 2.3：命中时 pivot 迁到命中世界点（origin + dir·hit_t）；半径＝hit_t−step。
        let hit = start + dir * 10.0;
        assert!(
            (c.pivot - hit).len() < 1e-4,
            "命中时 pivot 应迁到命中世界点：{:?} → {:?}",
            hit,
            c.pivot
        );
        let radius_after = (c.pos - c.pivot).len();
        assert!(
            (radius_after - (10.0 - 1.0)).abs() < 1e-4,
            "dolly 后半径应为 hit_t−step=9，实际 {radius_after}"
        );
    }

    /// 2026-12-12 回归：恢复"角度变了、pivot 没变"的历史位姿时按朝向重建 pivot；
    /// 自洽位姿必须原样还原（Play→Stop 逐字段 diff=0 不受影响）。
    #[test]
    fn set_pose_normalizes_inconsistent_pivot_only() {
        let mut c = EditorCamController::default();
        let good = c.pose();
        c.set_pose(good);
        assert_eq!(c.pose(), good, "自洽位姿必须原样还原");

        // 造一个不自洽位姿：pos/pivot 取默认，但 yaw 改成 1.0 rad。
        let bad = EditorPose::new(
            [good.pos[0], good.pos[1], good.pos[2]],
            1.0,
            good.pitch,
            [good.pivot[0], good.pivot[1], good.pivot[2]],
        );
        c.set_pose(bad);
        let radius = (Vec3::new(good.pos[0], good.pos[1], good.pos[2])
            - Vec3::new(good.pivot[0], good.pivot[1], good.pivot[2]))
        .len();
        let want = c.pos + c.forward() * radius;
        assert!(
            (c.pivot - want).len() < 1e-4,
            "不自洽位姿应按朝向重建 pivot：got {:?} want {:?}",
            c.pivot,
            want
        );
        assert!((c.yaw - 1.0).abs() < 1e-6, "yaw/pitch 不得被改写");
    }

    /// GAP 2.3 回归：滚轮命中时光标射线命中点成为新 pivot（后续轨道绕该点），
    /// 眼点沿射线推进；yaw/pitch/FOV 不变，命中点与新眼点保持共线（钉在射线原位）。
    #[test]
    fn dolly_hit_relocates_pivot_to_hit_point_and_keeps_orientation() {
        let mut c = EditorCamController::default();
        let dt = 1.0 / 60.0;
        let start = c.pos;
        let dir = c.forward();
        let yaw0 = c.yaw;
        let pitch0 = c.pitch;
        let fov0 = c.descriptor().fov_y;

        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.wheel = 1.0;
        c.update(
            dt,
            &input,
            vp(),
            false,
            false,
            None,
            None,
            Some((start, dir, Some(2.0))),
            false,
        );

        let hit = start + dir * 2.0;
        assert!(
            (c.pivot - hit).len() < 1e-4,
            "命中时 pivot 应迁到命中世界点：{:?} → {:?}",
            hit,
            c.pivot
        );
        let step = 1.0 * EDIT_CAM_DOLLY_RATIO * 2.0;
        assert!((c.pos - (start + dir * step)).len() < 1e-4);
        let rel = (c.pivot - c.pos).normalized();
        assert!((rel - dir).len() < 1e-4, "命中点应与新眼点保持共线");
        assert_eq!(c.yaw, yaw0, "dolly 不得改 yaw");
        assert_eq!(c.pitch, pitch0, "dolly 不得改 pitch");
        assert_eq!(c.descriptor().fov_y, fov0, "dolly 不得改 FOV");
    }

    /// GAP 2.3 回归：未命中时回退当前 pivot：pos/pivot 同步平移，到 pivot 的半径与朝向不变。
    #[test]
    fn dolly_miss_falls_back_to_current_pivot_offset() {
        let mut c = EditorCamController::default();
        let dt = 1.0 / 60.0;
        let start = c.pos;
        let dir = c.forward();
        let offset0 = c.pivot - c.pos;

        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.wheel = 1.0;
        c.update(
            dt,
            &input,
            vp(),
            false,
            false,
            None,
            None,
            Some((start, dir, None)),
            false,
        );

        let offset1 = c.pivot - c.pos;
        assert!(
            (offset1 - offset0).len() < 1e-5,
            "未命中时 pivot 相对眼点的偏移应保持：{offset0:?} → {offset1:?}"
        );
        assert!(((c.pos - c.pivot).len() - offset0.len()).abs() < 1e-5);
    }

    /// GAP 2.7 回归：Alt+左键轨道松开后角速度继续积分滑停，最终精确归零（不瞬间停）。
    #[test]
    fn orbit_inertia_coasts_after_button_release() {
        let mut c = EditorCamController::default();
        let dt = 1.0 / 60.0;
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.mouse_down[0] = true;
        input.mouse_delta = Vec2::new(10.0, 0.0);
        c.update(dt, &input, vp(), false, true, None, None, None, false);
        let yaw_drag = c.yaw;

        // 松开左键（Alt 也不再按住）：惯性分支继续按角速度积分。
        input.mouse_down[0] = false;
        input.mouse_delta = Vec2::ZERO;
        c.update(dt, &input, vp(), false, false, None, None, None, false);
        assert!(
            (c.yaw - yaw_drag).abs() > 1e-3,
            "松手后轨道应继续滑转，实际 Δyaw={}",
            c.yaw - yaw_drag
        );

        for _ in 0..180 {
            c.update(dt, &input, vp(), false, false, None, None, None, false);
        }
        assert_eq!(c.orbit_vel, Vec2::ZERO, "轨道惯性应阻尼到精确归零");
        assert_eq!(c.pan_vel, Vec3::ZERO);
    }

    /// GAP 2.7 回归：Alt+中键平移松开后世界速度继续积分滑停，最终精确归零。
    #[test]
    fn pan_inertia_coasts_after_button_release() {
        let mut c = EditorCamController::default();
        let dt = 1.0 / 60.0;
        let mut input = Input::default();
        input.mouse = Vec2::new(500.0, 500.0);
        input.mouse_down[2] = true;
        input.mouse_delta = Vec2::new(0.0, 10.0);
        c.update(dt, &input, vp(), false, true, None, None, None, false);
        let pos_drag = c.pos;

        input.mouse_down[2] = false;
        input.mouse_delta = Vec2::ZERO;
        c.update(dt, &input, vp(), false, false, None, None, None, false);
        assert!(
            (c.pos - pos_drag).len() > 1e-3,
            "松手后平移应继续滑行，实际 Δpos={}",
            (c.pos - pos_drag).len()
        );

        for _ in 0..180 {
            c.update(dt, &input, vp(), false, false, None, None, None, false);
        }
        assert_eq!(c.pan_vel, Vec3::ZERO, "平移惯性应阻尼到精确归零");
        assert_eq!(c.orbit_vel, Vec2::ZERO);
    }

    // ── 多选 / Scene 框选 / Ctrl+D 回归（Unity Editor 语义）─────────────────────

    struct MarqueeMockGame {
        cam: EditorCamera,
    }
    impl Game for MarqueeMockGame {
        fn update(&mut self, _ctx: &mut crate::game::FrameCtx) {}
        fn editor_camera(&self) -> Option<EditorCamera> {
            Some(self.cam.clone())
        }
        fn editor_sync_entity_transform(
            &mut self,
            _entity_id: crate::entity::EntityId,
            _scene_id: &str,
            _pos: [f32; 3],
            _yaw: f32,
            _scale: [f32; 3],
        ) {
        }
    }

    fn mock_camera() -> EditorCamera {
        EditorCamera::perspective(Vec3::new(0.0, 3.0, 8.0), Vec3::ZERO, Vec3::UP, 60.0_f32.to_radians())
    }

    /// 矩形框选：实体世界 AABB 投影到屏幕后与框选矩形相交即命中（复用
    /// `project_aabb_screen` / `entity_world_aabb`）；视口外矩形不得命中。
    #[test]
    fn marquee_selects_by_world_aabb_projection_overlap() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("marquee"));
        editor.create_cube("00:00");
        let cube = editor.entity_selection.expect("新建立方体后选中");

        let game = MarqueeMockGame {
            cam: mock_camera(),
        };
        let vp = Rect::new(0.0, 0.0, 1000.0, 1000.0);

        let hit = editor.pick_in_rect(&game, vp, Rect::new(0.0, 0.0, 1000.0, 1000.0));
        assert!(
            hit.contains(&cube),
            "全屏框选应命中原点立方体: {hit:?}"
        );

        let miss = editor.pick_in_rect(&game, vp, Rect::new(9000.0, 9000.0, 10.0, 10.0));
        assert!(miss.is_empty(), "视口外矩形不应命中: {miss:?}");
    }

    /// Shift 加选、Ctrl 切换（加/减）、无修饰替换；未命中时空修饰键才清空，修饰键保留选择。
    #[test]
    fn selection_shift_adds_ctrl_toggles_plain_replaces() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("selection"));
        editor.create_cube("00:00");
        let a = editor.entity_selection.expect("第一个立方体");
        editor.create_cube("00:00");
        let b = editor.entity_selection.expect("第二个立方体");
        assert_eq!(editor.selection_ids(), &[b]);

        // Shift 加选 a；主选提升为 a。
        editor.apply_click_selection(Some(a), true, false);
        assert_eq!(editor.selection_ids(), &[b, a]);
        assert_eq!(editor.entity_selection, Some(a));

        // Ctrl 切换移除 a。
        editor.apply_click_selection(Some(a), false, true);
        assert_eq!(editor.selection_ids(), &[b]);
        assert_eq!(editor.entity_selection, Some(b));

        // Ctrl 再加回 a。
        editor.apply_click_selection(Some(a), false, true);
        assert_eq!(editor.selection_ids(), &[b, a]);

        // 无修饰替换为 b。
        editor.apply_click_selection(Some(b), false, false);
        assert_eq!(editor.selection_ids(), &[b]);

        // 未命中 + Ctrl 保留选择；无修饰才清空。
        editor.apply_click_selection(None, false, true);
        assert_eq!(editor.selection_ids(), &[b]);
        editor.apply_click_selection(None, false, false);
        assert!(editor.selection_ids().is_empty());
        assert!(editor.entity_selection.is_none());
    }

    /// Delete 多选：选中根及其子树级联软删除；撤销后父子复活；删除后选择清空。
    #[test]
    fn delete_selection_removes_subtree_and_undo_restores() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("delete-multi"));
        let model = editor.entity_model.as_mut().unwrap();
        model
            .apply(&EntityCommand::CreateEntity {
                name: "Root".into(),
                parent: None,
            })
            .unwrap();
        let root = model.last_created.expect("根实体");
        model
            .apply(&EntityCommand::CreateEntity {
                name: "Child".into(),
                parent: Some(root),
            })
            .unwrap();
        let child = model.last_created.expect("子实体");

        editor.set_selection(vec![root, child]);
        editor.delete_selection("00:00");

        let m = editor.entity_model.as_ref().unwrap();
        assert!(!m.alive(root), "根应被软删除");
        assert!(!m.alive(child), "子树应随根级联软删除");
        assert!(editor.selection_ids().is_empty(), "删除后选择应清空");

        editor.undo_entity("00:00");
        let m = editor.entity_model.as_ref().unwrap();
        assert!(m.alive(root), "撤销后根应复活");
        assert!(m.alive(child), "撤销后子实体应复活");
    }

    /// Ctrl+D 复制：新 id、新 scene_id/名称后缀、根 +X 偏移 0.5m、保留父级与组件、
    /// 子树随根复制且句柄重映射；撤销后世界实体数回到复制前。
    #[test]
    fn duplicate_creates_offset_copy_same_parent_with_unique_ids() {
        let mut editor = Editor::default();
        let mut model = EditorModel::new("duplicate");
        model
            .apply(&EntityCommand::CreateEntity {
                name: "Cube".into(),
                parent: None,
            })
            .unwrap();
        let root = model.last_created.expect("根实体");
        model
            .apply(&EntityCommand::CreateEntity {
                name: "Child".into(),
                parent: Some(root),
            })
            .unwrap();
        let child = model.last_created.expect("子实体");
        model
            .apply(&EntityCommand::SetTransform {
                entity: root,
                pos: [1.0, 2.0, 3.0],
                yaw: 0.0,
                scale: [1.0, 1.0, 1.0],
            })
            .unwrap();
        model
            .apply(&EntityCommand::AddComponent {
                entity: root,
                kind: ComponentKind::Light,
            })
            .unwrap();
        editor.entity_model = Some(model);

        editor.entity_execute(
            "00:00",
            EntityCommand::DuplicateEntities {
                entities: vec![root],
            },
        );
        let m = editor.entity_model.as_ref().unwrap();
        let new_root = *m.last_created_set.first().expect("副本根");
        assert_ne!(new_root, root);

        let nr = m.world.get(new_root).expect("副本根存在");
        assert_eq!(nr.parent, None, "副本保留原父级（根级仍为根）");
        assert!(
            (nr.transform.pos[0] - 1.5).abs() < 1e-6,
            "根副本沿 +X 偏移 0.5m: {:?}",
            nr.transform.pos
        );
        assert!((nr.transform.pos[1] - 2.0).abs() < 1e-6);
        assert!((nr.transform.pos[2] - 3.0).abs() < 1e-6);
        assert!(nr.scene_id.ends_with("_copy"), "新 scene_id 加后缀: {}", nr.scene_id);
        assert!(nr.name.ends_with(" copy"), "新名称加后缀: {}", nr.name);
        assert_eq!(nr.lights.len(), 1, "组件随副本保留");
        assert_eq!(nr.children.len(), 1, "子树随根复制");

        let new_child = nr.children[0];
        assert_ne!(new_child, child);
        let nc = m.world.get(new_child).expect("副本子实体存在");
        assert_eq!(nc.parent, Some(new_root), "副本子级挂到副本根下");
        assert_ne!(
            nc.scene_id,
            m.world.get(child).expect("原子实体").scene_id,
            "副本子级 scene_id 必须不同"
        );

        let count_before = m.world.entities.len();
        editor.undo_entity("00:00");
        let m = editor.entity_model.as_ref().unwrap();
        assert_eq!(
            m.world.entities.len(),
            count_before - 2,
            "撤销应移除副本根与副本子级"
        );
    }

    /// 撤销 / 重做 / Stop 后：选择集中指向失效实体的条目自动剔除，主选回退到集合首元素。
    #[test]
    fn prune_selection_drops_missing_entities_keeps_primary() {
        let mut editor = Editor::default();
        editor.entity_model = Some(EditorModel::new("prune"));
        editor.create_cube("00:00");
        let a = editor.entity_selection.expect("立方体");
        let ghost = EntityId::from_u64(999);

        editor.set_selection(vec![a, ghost]);
        assert_eq!(editor.selection_ids(), &[a, ghost]);

        editor.prune_selection();
        assert_eq!(editor.selection_ids(), &[a]);
        assert_eq!(editor.entity_selection, Some(a));
    }
}

/// `ui-text` 第 1 步取证：HUD/编辑器 chrome 文字接上 `UiBatch` 之后，
/// 光晕「整行两遍」修复前后的实拍对比。
///
/// 两条出口画的是同一屏 chrome，唯一差别是 `UiBatch::legacy_halo_order`：
/// `true` = 修复前（逐字：先光晕后正身，后字的 halo 压住前字正身 → 密排中文碎块），
/// `false` = 修复后（整行先铺光晕、再画正身）。产物落在
/// `docs/2d/shots/sdf/ui-equiv/hud-halo-{before,after}.png` 与 `-crop.png`。
#[cfg(test)]
mod hud_halo_capture {
    use super::*;
    use crate::game::Game;
    use crate::input::Input;
    use crate::ui::{Ui, UiState};
    use becf_core::framebuffer::Framebuffer;
    use becf_core::text::FontSet;
    use becf_gpu::text_atlas::TextAtlas;
    use becf_gpu::ui_batch::UiBatch;

    struct MockGame;
    impl Game for MockGame {
        fn update(&mut self, _ctx: &mut crate::game::FrameCtx) {}
    }

    fn layout() -> Layout {
        Layout {
            top: Rect::new(0.0, 0.0, 1180.0, 40.0),
            toolbar: Rect::new(0.0, 40.0, 1180.0, 36.0),
            left: Rect::new(0.0, 76.0, 250.0, 594.0),
            right: Rect::new(940.0, 76.0, 240.0, 594.0),
            center: Rect::new(250.0, 76.0, 690.0, 594.0),
            bottom: Rect::new(0.0, 670.0, 1180.0, 100.0),
            status: Rect::new(0.0, 770.0, 1180.0, 30.0),
        }
    }

    fn render(legacy: bool) -> Option<Framebuffer> {
        let mut font = FontSet::load_system();
        if !font.is_ok() {
            return None;
        }
        let (w, h) = (1180usize, 800usize);
        let mut fb = Framebuffer::new(w, h);
        fb.clear(becf_core::color::rgb(0x12, 0x14, 0x1A));
        let input = Input::new();
        let mut ui_state = UiState::new();
        let mut editor = Editor::default();
        let mut game = MockGame;
        let mut atlas = TextAtlas::new();
        let mut batch = UiBatch::new();
        batch.legacy_halo_order = legacy;
        fb.begin_hud_overlay();
        {
            let mut ui = Ui::new(&mut fb, &mut font, &input, &mut ui_state)
                .with_glyph_quads(&mut atlas, &mut batch)
                .with_text_halo(1.0);
            editor.draw_chrome(
                &mut ui,
                &mut game,
                &layout(),
                false,
                false,
                60.0,
                false,
                ChromePhase::Full,
            );
        }
        fb.end_hud_overlay();
        fb.composite_hud_overlay();
        assert_eq!(batch.dropped, 0, "不允许有放不进图集的字形");
        eprintln!(
            "[hud-halo] legacy={legacy} glyphs={} quads={} baked={}",
            batch.glyphs,
            batch.quads,
            atlas.baked()
        );
        Some(fb)
    }

    fn crop(src: &Framebuffer, x: usize, y: usize, w: usize, h: usize) -> Framebuffer {
        let mut out = Framebuffer::new(w, h);
        for row in 0..h {
            for col in 0..w {
                out.pixels[row * w + col] = src.pixels[(y + row) * src.width + (x + col)];
            }
        }
        out
    }

    #[test]
    fn hud_halo_before_after() {
        let (Some(before), Some(after)) = (render(true), render(false)) else {
            eprintln!("跳过：本机没有系统字体");
            return;
        };
        let dir = r"E:\becf\docs\2d\shots\sdf\ui-equiv";
        let _ = before.save_png(&format!(r"{dir}\hud-halo-before.png"));
        let _ = after.save_png(&format!(r"{dir}\hud-halo-after.png"));
        // 同区域裁图：左面板 + 顶栏，密排中文就在这一带。
        let (cx, cy, cw, ch) = (0usize, 0usize, 620usize, 260usize);
        let _ = crop(&before, cx, cy, cw, ch).save_png(&format!(r"{dir}\hud-halo-before-crop.png"));
        let _ = crop(&after, cx, cy, cw, ch).save_png(&format!(r"{dir}\hud-halo-after-crop.png"));

        // 差量：两图必须不同（否则说明光晕根本没开，取证无效），且差异只应出现在
        // 字形边缘一带 —— 这里只统计“完全不同像素数/最大差”，把数字报出来。
        let mut diff_px = 0usize;
        let mut max_d = 0u32;
        let mut dpx = Framebuffer::new(before.width, before.height);
        for i in 0..before.width * before.height {
            let (pa, pb) = (before.pixels[i], after.pixels[i]);
            let d = ((pa >> 16) & 0xFF)
                .abs_diff((pb >> 16) & 0xFF)
                .max(((pa >> 8) & 0xFF).abs_diff((pb >> 8) & 0xFF))
                .max((pa & 0xFF).abs_diff(pb & 0xFF));
            max_d = max_d.max(d);
            if d > 0 {
                diff_px += 1;
            }
            dpx.pixels[i] = if d > 32 {
                0x00FF_3030
            } else if d > 0 {
                0x0040_4020
            } else {
                0x0000_0000
            };
        }
        let _ = dpx.save_png(&format!(r"{dir}\hud-halo-diff.png"));
        eprintln!(
            "[hud-halo] 修前/修后差异像素={diff_px} 最大差={max_d}（0 说明光晕没生效）"
        );
        assert!(diff_px > 0, "修前/修后完全相同 → 光晕没打开，取证无效");
    }

    // ---- 第三轮收口：拖拽相关纯函数/落点语义单测 ----

    /// 面板分隔条拖拽尺寸计算：Right 分隔条 = Inspector 左缘（缩小/放大 Inspector），
    /// 三个方向都必须夹紧在 [MIN, MAX] 且跟随鼠标。
    /// 第三轮收口：Project 条目右键菜单的「创建 Sprite 实体」门控 = `sprite_texture_ok`
    /// （png/jpg/jpeg/bmp/tga，大小写不敏感），不再是「只认 .png」。
    #[test]
    fn project_ctx_menu_sprite_entry_gate_accepts_five_texture_formats() {
        for rel in [
            "assets/imported/hero.png",
            "assets/imported/hero.jpg",
            "assets/imported/hero.jpeg",
            "assets/imported/hero.bmp",
            "assets/imported/hero.tga",
            "assets/imported/HERO.PNG",
        ] {
            let mut ed = Editor::default();
            ed.project_sel = Some(rel.to_string());
            ed.open_project_ctx(Vec2::new(10.0, 10.0), Some(rel.to_string()));
            let menu = ed.ctx_menu.as_ref().expect("右键菜单应打开");
            assert!(
                menu.items.iter().any(|it| it.action == "proj_new_sprite"),
                "{rel} 右键菜单应出现「创建 Sprite 实体」"
            );
        }
        for rel in [
            "assets/imported/hero.gif",
            "assets/imported/hero.webp",
            "scripts/main.becf",
            "assets/models/box/box.obj",
        ] {
            let mut ed = Editor::default();
            ed.project_sel = Some(rel.to_string());
            ed.open_project_ctx(Vec2::new(10.0, 10.0), Some(rel.to_string()));
            let menu = ed.ctx_menu.as_ref().expect("右键菜单应打开");
            assert!(
                !menu.items.iter().any(|it| it.action == "proj_new_sprite"),
                "{rel} 不是五格式贴图，不应出现「创建 Sprite 实体」"
            );
        }
    }

    #[test]
    fn dragged_panel_size_right_inspector_divider_clamps() {
        let (w, h) = (960.0, 560.0);
        let (left_w, right_w) = (201.6, 230.4);
        // 鼠标从 (723,200) 拖到 (640,200)：右栏宽度 = w - GAP - x。
        let wide = dragged_panel_size(
            PanelDrag::Right,
            Vec2::new(640.0, 200.0),
            w,
            h,
            left_w,
            right_w,
        );
        assert!(
            (wide - (w - GAP - 640.0)).abs() < 1e-3,
            "右栏宽度应紧跟鼠标：{wide}"
        );
        // 拖到最右：夹到 RIGHT_PANEL_MIN_W（不会消失）。
        let min = dragged_panel_size(
            PanelDrag::Right,
            Vec2::new(950.0, 200.0),
            w,
            h,
            left_w,
            right_w,
        );
        assert!((min - RIGHT_PANEL_MIN_W).abs() < 1e-3, "右栏最窄应夹到 MIN：{min}");
        // 拖到最左：不超过 RIGHT_PANEL_MAX_W 且给中央视口留足最小宽度。
        let max = dragged_panel_size(
            PanelDrag::Right,
            Vec2::new(0.0, 200.0),
            w,
            h,
            left_w,
            right_w,
        );
        assert!(max <= RIGHT_PANEL_MAX_W + 1e-3, "右栏最宽应夹到 MAX：{max}");
        assert!(
            w - GAP * 4.0 - left_w - max >= CENTER_VIEWPORT_MIN_W - 1e-3,
            "右栏拉满后中央视口不得小于最小宽度"
        );
        // Left / Bottom 同样夹紧。
        let lmin = dragged_panel_size(PanelDrag::Left, Vec2::new(0.0, 200.0), w, h, left_w, right_w);
        assert!((lmin - LEFT_PANEL_MIN_W).abs() < 1e-3, "左栏最窄应夹到 MIN：{lmin}");
        let bmax = dragged_panel_size(
            PanelDrag::Bottom,
            Vec2::new(300.0, 0.0),
            w,
            h,
            left_w,
            right_w,
        );
        assert!(bmax <= BOTTOM_PANEL_MAX_H + 1e-3, "底部面板最高应夹到 MAX：{bmax}");
        let bmin = dragged_panel_size(
            PanelDrag::Bottom,
            Vec2::new(300.0, 560.0),
            w,
            h,
            left_w,
            right_w,
        );
        assert!(bmin >= BOTTOM_PANEL_MIN_H - 1e-3, "底部面板最矮应夹到 MIN：{bmin}");
    }

    /// Prefab 拖到 Hierarchy 行 / 视口的落点路径
    /// （`project_drop_target` → `instantiate_model_asset` → `instantiate_prefab_asset`）
    /// 的落点语义：parent 生效、world_pos 改写根变换、缺失文件不新增实体。
    #[test]
    fn instantiate_prefab_asset_parent_and_world_pos_semantics() {
        let dir = std::env::temp_dir().join(format!(
            "becf_prefab_drag_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("prefabs")).unwrap();
        std::fs::write(
            dir.join("prefabs/box.bscene"),
            "# becf prefab v1\nprefab box\nnode 0 box kind Group parent -\n\
             component 0 Transform pos 0,0,-4\n\
             component 0 Mesh volume obj segment assets/models/box/box.obj\n",
        )
        .unwrap();

        let mut editor = Editor::default();
        editor.project_root = Some(dir.clone());
        editor.entity_model = Some(EditorModel::new("prefab-drag-test"));

        // 模拟 Hierarchy 里已有一行父实体。
        editor.entity_execute(
            "00:00",
            EntityCommand::CreateEntity {
                name: "Parent".to_string(),
                parent: None,
            },
        );
        let parent = editor.entity_selection.expect("新建实体应被选中");
        let before = editor.entity_model.as_ref().unwrap().world.entities.len();

        // 1) 拖到 Hierarchy 行：parent=Some(row)，world_pos=None → 挂在父下，局部变换保持源值。
        let root = editor
            .instantiate_prefab_asset("00:00", "prefabs/box.bscene", Some(parent), None)
            .expect("预制体应实例化成功");
        {
            let model = editor.entity_model.as_ref().unwrap();
            assert_eq!(model.world.entities.len(), before + 1, "1 节点预制体应 +1 实体");
            let e = model.entity(root).expect("实例根实体存在");
            assert_eq!(e.parent, Some(parent), "拖到 Hierarchy 行应挂在目标实体下");
            assert_eq!(e.transform.pos, [0.0, 0.0, -4.0], "局部变换应与源一致");
            assert!(e.mesh.is_some(), "Mesh 组件应拷贝进实例");
        }
        assert!(editor.scene_dirty, "实例化后应标脏");

        // 2) 拖到视口：parent=None，world_pos=Some(落点) → 根实体位置改写为落点。
        let root2 = editor
            .instantiate_prefab_asset(
                "00:00",
                "prefabs/box.bscene",
                None,
                Some([1.5, 0.0, -2.0]),
            )
            .expect("预制体应实例化成功");
        {
            let model = editor.entity_model.as_ref().unwrap();
            let e = model.entity(root2).expect("实例根实体存在");
            assert_eq!(e.parent, None);
            assert_eq!(e.transform.pos, [1.5, 0.0, -2.0], "视口落点应写入根变换");
        }

        // 3) 缺失预制体 → None 且不新增实体（绝不半改）。
        let n = editor.entity_model.as_ref().unwrap().world.entities.len();
        assert!(
            editor
                .instantiate_prefab_asset("00:00", "prefabs/missing.bscene", None, None)
                .is_none()
        );
        assert_eq!(editor.entity_model.as_ref().unwrap().world.entities.len(), n);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
