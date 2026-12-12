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
    EntityCommand, FieldDraft, FieldRowControl, HierIcon, HierLayout, InspectorCard,
    InspectorFieldRow, InspectorHit, InspectorLayout, RenameDraft, StepperDir,
};
use crate::editor_gizmo::{
    arrow_shape, drag_rotate_yaw, drag_scale, drag_translate, hit_test as gizmo_hit_test,
    project_point as gizmo_project_point, rotate_about_pivot, rotate_yaw_vec, scale_about_pivot,
    transform_basis, CoordMode, GizmoAxis, GizmoGeometry, GizmoMode, PivotMode,
};
use crate::game::{
    pick_node_aabb, project_aabb_screen, screen_ray, AabbPick, EditorCamera, EditorPose, Game,
    ItemKind,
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
/// `becf-engine/src/game.rs` 串行窗口接入（见 编辑器界面约定 报备 1）。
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

// ── Unity Scene 视图自由相机（2026-12-12 定稿，编辑器场景导航设计）──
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
        EditorCamera {
            eye: self.pos,
            target: self.pivot,
            up: Vec3::UP,
            fov_y: EDIT_CAM_FOV_Y,
        }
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

pub struct Editor {
    pub open: bool,
    pub sel_hier: usize,
    pub sel_tab: usize,
    pub tool: usize,
    pub mode_3d: bool,
    pub snap: bool,
    pub show_grid: bool,
    pub logs: Vec<LogLine>,
    pub sel_asset: usize,
    pub hover_scene: bool,
    pub caps: CapabilityRegistry,
    pub cap_state: CapabilityState,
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
    /// 当前运行态（Edit / Play）。Play 由宿主 `playing` 标志同步。
    pub mode: EditorMode,
    /// 进 Play 前的整场景快照；Stop 时据此精确还原。
    play_snapshot: Option<crate::entity::WorldSnapshot>,
    /// B21 最小刚体积分器的运行期速度；不序列化，Stop 时清空。
    physics_velocities: HashMap<EntityId, [f32; 3]>,
    /// 本次 Play 已累计的模拟时间（秒），供验收 JSON 对齐 t≈0/t≈1s。
    play_elapsed: f32,
    /// 自动化验收：启动后自动进入 Play 的延迟（秒）；不设置则不自动触发。
    auto_play_after: Option<f32>,
    /// 自动化验收：进入 Play 后自动 Stop 的模拟时间（秒）；不设置则不自动触发。
    auto_stop_after_play: Option<f32>,
    auto_play_requested: bool,
    auto_stop_requested: bool,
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
    /// 导航证据 JSONL 输出（BECF_EDITOR_NAV_TRACE；None=不写）。
    nav_trace: Option<std::io::BufWriter<std::fs::File>>,
    /// 最近一次 Play 进入时的 Game 相机描述符（只读通道，证据用）。
    play_game_cam_before: Option<EditorCamera>,
    /// GAP 3.3 功能组：gizmo 坐标系（Unity Scene 视图 Local/Global；默认 Global）。
    coord_mode: CoordMode,
    /// GAP 3.4 功能组：gizmo 枢轴参考点（Unity Pivot/Center；默认 Pivot）。
    pivot_mode: PivotMode,
    // ── 功能组：多选 / Scene 框选（Unity Editor 语义；字段追加在结构体末尾，不重排既有字段）──
    /// 多选集合（点击顺序；`entity_selection` 主选始终是集合首元素）。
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
            mode_3d: true,
            snap: true,
            show_grid: true,
            logs: Vec::new(),
            sel_asset: 0,
            hover_scene: false,
            caps,
            cap_state,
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
            entity_expanded: HashSet::new(),
            entity_add_open: false,
            entity_add_menu: None,
            last_hierarchy: None,
            last_add_component_button: None,
            physics_drag: None,
            entity_hierarchy_sig: String::new(),
            entity_inspector_sig: String::new(),
            entity_menu_sig: String::new(),
            mode: EditorMode::Edit,
            play_snapshot: None,
            physics_velocities: HashMap::new(),
            play_elapsed: 0.0,
            auto_play_after: parse_ms("BECF_EDITOR_AUTO_PLAY_AFTER_MS"),
            auto_stop_after_play: parse_ms("BECF_EDITOR_AUTO_STOP_AFTER_MS"),
            auto_play_requested: false,
            auto_stop_requested: false,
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
        }
    }
}

impl Editor {
    /// 从项目配置发现并加载能力参数；App 启动时使用。
    pub fn with_project_config() -> Self {
        let mut editor = Self::default();
        editor.cap_state = CapabilityState::discover(&editor.caps);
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
                        {
                            let want_id = std::env::var("BECF_EDITOR_AUTOSELECT_ID")
                                .ok()
                                .and_then(|s| s.trim().parse::<u64>().ok())
                                .map(crate::entity::EntityId);
                            let picked = editor.entity_model.as_ref().and_then(|m| {
                                if let Some(want) = want_id {
                                    m.world
                                        .entities
                                        .iter()
                                        .find(|e| e.id == want && e.active && e.visible)
                                        .map(|e| e.id)
                                } else {
                                    m.world
                                        .entities
                                        .iter()
                                        .find(|e| e.active && e.visible)
                                        .map(|e| e.id)
                                }
                            });
                            if let Some(id) = picked {
                                editor.select_entity_id(id);
                                eprintln!("[gizmo-diag] autoselect id={id:?}");
                            } else if want_id.is_some() {
                                eprintln!("[gizmo-diag] autoselect 指定 id 未找到/不可见: {want_id:?}");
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

    // ---- Edit / Play 两态（Unity 语义）----

    /// 当前是否处于播放态。**这是给主线的开关**：`app.rs` 用它在编辑器分支里
    /// 决定是否 tick（`is_playing()` 为 false 时必须完全不推进模拟）。
    pub fn is_playing(&self) -> bool {
        self.mode.is_playing()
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
        if self.mode.is_playing() {
            return;
        }
        let snapshot = self.entity_model.as_ref().map(|m| m.world.snapshot_world());
        let count = snapshot.as_ref().map(|s| s.entities.len()).unwrap_or(0);
        self.play_snapshot = snapshot;
        self.play_edit_count = 0;
        self.physics_velocities.clear();
        self.play_elapsed = 0.0;
        self.auto_stop_requested = false;
        self.mode = EditorMode::Play;
        // Unity 语义：Play 期间 Editor 相机冻结并快照；Stop 时逐字段还原。
        self.editor_play_enter();
        self.log(stamp, LogLevel::Ok, &format!("Play：已快照 {count} 个实体"));
        eprintln!("[editor-mode] enter_play snapshot_entities={count}");
    }

    /// Stop：按快照精确还原（除非 `set_keep_play_changes(true)`）。
    /// 返回是否真的发生了还原。
    pub fn stop_play(&mut self, stamp: &str) -> bool {
        if !self.mode.is_playing() {
            return false;
        }
        self.mode = EditorMode::Edit;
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
    pub fn editor_camera_descriptor(&self) -> Option<EditorCamera> {
        Some(self.editor_cam.descriptor())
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
    /// 计算选中 AABB、视口中心/光标射线命中，交给控制器；Play 态控制器内部冻结。
    pub fn update_editor_camera(
        &mut self,
        dt: f32,
        input: &Input,
        vp: Rect,
        game: &dyn Game,
    ) {
        let playing = self.mode.is_playing();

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

        // 首帧用宿主只读相机初始化（避免默认机位跳变）。
        if !self.editor_cam.initialized() {
            if let Some(cam) = game.editor_camera() {
                self.editor_cam.init_from_host(cam);
                let p = self.editor_cam.pose();
                self.nav_trace_event("edit_init", &format!(r#""pose":{}"#, p.to_json()));
            }
        }

        // 选中 AABB：实体模型优先；否则旧层级下标（engine node_world_aabb）。
        let selected_aabb = if let Some(model) = self.entity_model.as_ref() {
            self.entity_selection
                .and_then(|id| model.world.entity_world_aabb(id))
        } else {
            game.node_world_aabb(self.sel_hier)
        };

        let cam = self.editor_cam.descriptor();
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

    /// Stop：按 Play 前快照逐字段还原（冻结期间本就不变，双保险），返回最大字段差。
    pub fn editor_play_stop(&mut self) -> f32 {
        let before = self.play_editor_pose.take();
        let after = self.editor_cam.pose();
        let diff = before.map(|b| b.max_abs_diff(&after)).unwrap_or(0.0);
        if let Some(b) = before {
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
                r#""before":{},"after":{},"max_abs_diff":{:.8}"#,
                before.map(|b| b.to_json()).unwrap_or_else(|| "null".into()),
                after.to_json(),
                diff
            ),
        );
        eprintln!("[editor-cam] Stop：Editor 相机还原，max_abs_diff={diff:.8}");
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

impl Editor {
    /// B21：仅在 Play 态推进最小刚体积分器。Edit/Stop 后不调用，世界由快照恢复。
    pub fn step_play_physics(&mut self, dt: f32) {
        if !self.mode.is_playing() {
            return;
        }
        let Some(model) = self.entity_model.as_mut() else {
            return;
        };
        let dt = dt.clamp(0.0, 1.0 / 30.0);
        self.play_elapsed += dt;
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
    }

    /// 切换选中（Ctrl 点选语义）：在集合中移除，否则加入；主选随之回退到集合首元素。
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
    }

    /// 清空选择（点击空白，无修饰键）。
    fn clear_selection(&mut self) {
        self.entity_selection = None;
        self.entity_selection_set = Vec::new();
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
    }

    /// 整体替换选择集（去重保序），主选 = 首元素。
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
    }

    fn sync_hier_index(&mut self) {
        let Some(model) = self.entity_model.as_ref() else {
            return;
        };
        if let Some(id) = self.entity_selection {
            if let Some(idx) = model.world.entities.iter().position(|e| e.id == id) {
                self.sel_hier = idx;
            }
        }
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
        }
        self.marquee_anchor = None;
    }

    /// 光标射线拾取（与旧单击路径同一 `pick_entity_world` 最近 AABB 命中）。
    fn pick_at_cursor(&self, game: &dyn Game, vp: Rect, point: Vec2) -> Option<EntityId> {
        let model = self.entity_model.as_ref()?;
        let cam = game.editor_camera()?;
        crate::editor_gizmo::pick_entity_world(
            &model.world,
            [cam.eye.x, cam.eye.y, cam.eye.z],
            [cam.target.x, cam.target.y, cam.target.z],
            [cam.up.x, cam.up.y, cam.up.z],
            cam.fov_y,
            [vp.x, vp.y, vp.w, vp.h],
            [point.x, point.y],
        )
    }

    /// 矩形框选：实体世界 AABB 投影到屏幕后与框选矩形相交即命中（复用
    /// `project_aabb_screen`；相机/灯光为编辑器辅助对象，不参与框选，与单击口径一致）。
    fn pick_in_rect(&self, game: &dyn Game, vp: Rect, rect: Rect) -> Vec<EntityId> {
        let Some(model) = self.entity_model.as_ref() else {
            return Vec::new();
        };
        let Some(cam) = game.editor_camera() else {
            return Vec::new();
        };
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
        let cam = game.editor_camera()?;
        Some((
            cam,
            [vp.x, vp.y, vp.w, vp.h],
        ))
    }

    fn gizmo_geometry(&self, game: &dyn Game, vp: Rect) -> Option<GizmoGeometry> {
        let model = self.entity_model.as_ref()?;
        let id = self.entity_selection?;
        let cam = game.editor_camera()?;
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
                    game.editor_camera(),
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
        if !drag.committed {
            // 按下但未发生实际移动：清掉 begin 时的“正在拖拽”提示。
            self.pick_hint = None;
            return;
        }
        let Some(model) = self.entity_model.as_mut() else {
            return;
        };
        match model.save_scene() {
            Ok(path) => {
                let (pos, yaw, scale, scene_id) = model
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
                    .unwrap_or_default();
                let msg = format!(
                    "gizmo 拖拽已写回 {}：pos=({:.3},{:.3},{:.3}) yaw={:.3} scale=({:.3},{:.3},{:.3})",
                    path.display(),
                    pos[0],
                    pos[1],
                    pos[2],
                    yaw,
                    scale[0],
                    scale[1],
                    scale[2]
                );
                self.pick_hint = Some(format!(
                    "已完成拖拽并写回：pos=({:.2},{:.2},{:.2}) yaw={:.1}° scale=({:.2},{:.2},{:.2})",
                    pos[0], pos[1], pos[2], yaw, scale[0], scale[1], scale[2]
                ));
                self.log(stamp, LogLevel::Ok, &msg);
                eprintln!(
                    "[editor-gizmo] saved path={} scene_id={scene_id:?} pos={pos:?} yaw={yaw:.4} scale={scale:?}",
                    path.display()
                );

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
            Err(err) => {
                self.log(stamp, LogLevel::Error, &format!("gizmo 写盘失败: {err}"));
                eprintln!("[editor-gizmo] save failed: {err}");
            }
        }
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
    fn write_evidence_state(&mut self, vp: Rect) {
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
                for (i, e) in m.world.entities.iter().enumerate() {
                    if i > 0 {
                        list.push(',');
                    }
                    let tags = object_type_tags(e);
                    list.push_str(&format!(
                        r#"{{"id":{},"scene_id":"{}","name":"{}","kind":"{}","tags":{:?},"visible":{},"active":{},"pos":[{:.3},{:.3},{:.3}]}}"#,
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
        let json = format!(
            r#"{{"schema":"becf-b21-editor-state/1","frame":{},"mode":"{}","play_elapsed":{:.4},"entity_count":{},"scene_path":"{}","viewport":{{"x":{:.2},"y":{:.2},"w":{:.2},"h":{:.2}}},"selected":{},"gizmo":{},"gizmo_reason":"{}","tool":{},"viewport_camera":"{}","editor_pose":{},"camera":{},"hierarchy":{},"add_component_button":{},"add_menu":{},"entities":{}}}"#,
            self.frame_count,
            self.mode_label(),
            self.play_elapsed,
            entity_count,
            json_escape(&scene_path),
            vp.x,
            vp.y,
            vp.w,
            vp.h,
            selected_json,
            gizmo_json,
            gizmo_reason,
            self.tool,
            viewport_camera,
            editor_pose_json,
            camera_json,
            hierarchy_json,
            add_button_json,
            add_menu_json,
            entities_json,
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

/// 实体实际拥有的组件名（与 `editor_assets::BADGE_ORDER` 同名），供 Outliner 徽标使用。
///
/// 只做“有没有这个组件”的判断，不看组件内部字段；顺序无关（`badges` 会重排）。
fn entity_component_badges(e: &crate::entity::Entity) -> Vec<String> {
    let mut out = Vec::new();
    if e.mesh.is_some() {
        out.push("Mesh".to_string());
    }
    if !e.cameras.is_empty() {
        out.push("Camera".to_string());
    }
    if !e.lights.is_empty() {
        out.push("Light".to_string());
    }
    if !e.uis.is_empty() {
        out.push("Ui".to_string());
    }
    if !e.colliders.is_empty() {
        out.push("Collider".to_string());
    }
    if !e.rigidbodies.is_empty() || e.physics.is_some() {
        out.push("Rigidbody".to_string());
    }
    if !e.scripts.is_empty() {
        out.push("Script".to_string());
    }
    if !e.audios.is_empty() {
        out.push("Audio".to_string());
    }
    if !e.terrains.is_empty() {
        out.push("Terrain".to_string());
    }
    if !e.particles.is_empty() {
        out.push("Particle".to_string());
    }
    // 旧式 `.scene` 节点用 `kind` 声明类型（`kind Mesh` 但不带 mesh 段），
    // 这类实体没有组件数据，徽标要跟着 kind 走，否则 Outliner 里只剩名字。
    let k = e.kind.as_str();
    if matches!(k, "Mesh" | "Camera" | "Light" | "Ui" | "Collider" | "Script")
        && !out.iter().any(|s| s == k)
    {
        out.push(k.to_string());
    }
    out
}

/// 组件徽标的紧凑字面（`Mesh→M`、`Collider→Col`、`Rigidbody→Rb`…），9px 下最多放 3 个。
fn badge_letter(name: &str) -> &'static str {
    match name {
        "Mesh" => "M",
        "Camera" => "C",
        "Light" => "L",
        "Ui" => "UI",
        "Collider" => "Col",
        "Rigidbody" => "Rb",
        "Script" => "S",
        "Audio" => "A",
        "Terrain" => "T",
        "Particle" => "P",
        _ => "?",
    }
}

fn badge_color(name: &str) -> u32 {
    match name {
        "Mesh" => WARN,
        "Camera" => INFO,
        "Light" => WARN,
        "Ui" => OK,
        "Collider" => TEXT_DIM,
        "Rigidbody" => INFO,
        "Script" => ACCENT,
        _ => TEXT_FAINT,
    }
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
        "new_scene" => "新建场景尚未接入",
        "save_scene" | "open_scene" => {
            "实体编辑器未启用：启动前设置 BECF_EDITOR_ENTITY_MODEL=1"
        }
        "stop" => "停止运行请在运行中按 Esc 或 P",
        _ => return None,
    })
}

impl Editor {
    pub fn log(&mut self, stamp: &str, level: LogLevel, text: &str) {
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
                self.log(stamp, LogLevel::Ok, &msg);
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
        let Some(model) = self.entity_model.as_ref() else {
            return;
        };
        let layout = layout_hierarchy(
            model,
            body,
            &self.entity_selection_set,
            &self.entity_expanded,
            |s| ui.text_w(s, 13.0),
        );
        self.last_hierarchy = Some(layout.clone());

        let mut hit_rects = Vec::new();
        // 每行的 可见/锁定 开关矩形（供本帧点击处理；行内容来自 EntityWorld）。
        let mut toggle_targets: Vec<(EntityId, Rect, Rect)> = Vec::new();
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

            let icon = match row.icon {
                HierIcon::Root => TEXT_FAINT,
                HierIcon::Group => TEXT_MUTED,
                HierIcon::Mesh => WARN,
                HierIcon::Camera => INFO,
                HierIcon::Script => ACCENT,
                HierIcon::Other => TEXT_MUTED,
            };
            let dot_x = row.row.x + 26.0 + row.depth.max(0) as f32 * 14.0;
            ui.fb.circle(Vec2::new(dot_x, row.row.center().y), 3.0, icon);
            let text_color = if row.selected {
                TEXT
            } else if hover {
                TEXT_DIM
            } else {
                TEXT_MUTED
            };
            ui.text_ellipsis(
                row.text_x,
                row.row.y + (row.row.h - 13.0) * 0.5 - 1.0,
                row.row.right() - row.text_x - 84.0,
                &row.name,
                13.0,
                text_color,
            );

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

        if !blocked && ui.input.mouse_pressed[0] && !toggle_consumed {
            match hit_hierarchy(&layout, ui.input.mouse) {
                crate::entity_ui::HierHit::Select(id) => {
                    // Unity 语义：Shift 加选、Ctrl 切换（加/减）、无修饰替换选择。
                    if ui.input.is_down(Key::Ctrl) {
                        self.toggle_selection(id);
                    } else if ui.input.is_down(Key::Shift) {
                        self.add_to_selection(id);
                    } else {
                        self.select_entity_id(id);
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

        let new_r = Rect::new(body.x + 8.0, body.bottom() - 32.0, body.w - 16.0, 24.0);
        if ui.button_named(
            new_r,
            "新建立方体",
            Btn::Ghost,
            "editor.entity.new_cube",
            !blocked,
        ) {
            self.create_cube(stamp);
        }
        hit_rects.push(("new_cube".to_string(), new_r));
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
        let layout = {
            let model = self.entity_model.as_ref().expect("entity model");
            layout_inspector(model, id, x, y, width, |s| ui.text_w(s, 12.0))
        };
        let layout = match layout {
            Some(l) => l,
            None => {
                ui.text(ib.x + 12.0, y, "实体不可编辑", FS_SM, TEXT_FAINT);
                self.entity_add_menu = None;
                return;
            }
        };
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
            if let Some(hit) = hit_inspector(&layout, ui.input.mouse) {
                self.apply_inspector_hit(stamp, &layout, hit);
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

        // 绘制卡片标题行与字段行。
        let mut action_rects: Vec<(String, Rect)> = Vec::new();
        for card in &layout.cards {
            self.draw_inspector_card(ui, card, blocked, &mut action_rects);
            for row in &card.fields {
                self.draw_inspector_field(ui, row, &self.inspector_field);
            }
        }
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
            let model = self.entity_model.as_ref().expect("entity model");
            layout_add_menu(model, add_r, self.entity_add_open, Some(id), &self.add_menu_query)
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

        // 分组标题（非交互，仅展示分类）。
        for h in &menu.headers {
            ui.text(
                h.rect.x + 8.0,
                h.rect.y + (h.rect.h - 11.0) * 0.5 - 1.0,
                &h.label,
                10.0,
                TEXT_FAINT,
            );
        }

        let mut rects = Vec::new();
        for item in &menu.items {
            let hover = !blocked && item.rect.contains(ui.input.mouse);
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
    ) -> Actions {
        let mut act = Actions::default();
        // 本帧需要在最上层绘制的悬停说明（锚点矩形 + 文案）。
        let mut hover_tips: Vec<(Rect, &'static str)> = Vec::new();
        let w = l.top.w;
        let h = l.status.bottom();
        let gpu_chrome = editor_gpu_chrome_enabled(ui);
        if gpu_chrome {
            // 新帧序中 game.update 会把 clip 留在中心视口；chrome 必须先恢复全屏
            // 裁剪，否则顶栏/侧栏/底部会被中心矩形裁掉。
            ui.fb.reset_clip();
            // 中心视口必须保持透明；只补中心外的顶栏/侧栏/底部/间隙底色。
            draw_chrome_background(ui, l, w, h);
        } else {
            ui.fb.clear(BG_DEEP);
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

        // Esc：依次关闭 关于 / 错误 / 菜单 / 能力面板（G-UI 键盘返回）。
        if ui.input.just_pressed(Key::Escape) {
            if self.about_open {
                self.about_open = false;
            } else if self.error_modal.is_some() {
                self.error_modal = None;
                self.error_ack = true;
                self.error_scroll = 0.0;
            } else if self.menu_open.is_some() {
                self.menu_open = None;
            } else if self.cap_panel.open {
                self.cap_panel.open = false;
            }
        }

        // 错误/关于模态打开时，把模态阻断标志置上，使其余 ui.hit 控件也不响应。
        if self.error_modal.is_some() || self.about_open {
            ui.st.modal_blocking = true;
        }

        // 面板分隔条命中区位于 4px 间隙内，避免遮挡标签和按钮。
        let left_handle = Rect::new(l.left.right(), l.left.y, GAP, l.left.h);
        let right_handle = Rect::new(l.right.x - GAP, l.right.y, GAP, l.right.h);
        let bottom_handle = Rect::new(l.bottom.x, l.bottom.y - GAP, l.bottom.w, GAP);

        // 模态（能力面板/错误/关于）打开时，编辑器鼠标控件不响应。
        let mut mouse_blocked = ui.st.modal_blocking
            || self.error_modal.is_some()
            || self.about_open;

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
        self.last_camera = game.editor_camera();
        if self.gizmo_drag.is_some() {
            if ui.input.mouse_down[0] {
                // Ctrl 按住时按模式吸附：平移 0.25 / 旋转 15° / 缩放 0.05。
                let snap_step = self.gizmo_drag.as_ref().map(|d| match d.mode {
                    GizmoMode::Translate => 0.25,
                    GizmoMode::Rotate => 15.0,
                    GizmoMode::Scale => 0.05,
                });
                let snap = if ui.input.is_down(Key::Ctrl) {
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
        if !vp_blocked && vp.contains(ui.input.mouse) {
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
                if self.begin_gizmo_drag(game, vp, ui.input.mouse) {
                    self.pick_hint = Some("正在沿选中轴拖拽；松手写回场景".to_string());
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
                        self.sel_hier = idx;
                        // 高亮框：宿主屏幕矩形优先；否则用相机 + 世界 AABB 八角投影兜底。
                        let rect = game.selection_screen_rect(idx, vp).or_else(|| {
                            let cam = game.editor_camera()?;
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
        let title_sub = format!("{} · {}", self.project_name, self.project_backend);
        ui.text(66.0, 10.0, &title_sub, 12.0, TEXT_FAINT);

        // ---- 运行态徽标（Edit / Play）----
        {
            let label = self.mode.as_str();
            let tw = ui.text_w(label, 11.0);
            let chip = Rect::new(66.0 + ui.text_w(&title_sub, 12.0) + 12.0, 6.0, tw + 14.0, 16.0);
            let (bg, fg) = if self.mode.is_playing() {
                (ACCENT, ACCENT_TEXT)
            } else {
                (BG_HOVER, TEXT_MUTED)
            };
            ui.fb.rounded_rect(chip, 4.0, bg);
            ui.text(chip.x + 7.0, chip.y + 2.0, label, 11.0, fg);
        }

        let menus = ["文件", "编辑", "场景", "运行", "窗口", "帮助"];
        let mut mx = 150.0;
        let mut menu_rects: Vec<(usize, Rect)> = Vec::new();
        for (mi, m) in menus.iter().enumerate() {
            let mw = ui.text_w(m, 13.0);
            let mr = Rect::new(mx - 8.0, 4.0, mw + 16.0, TOPBAR_H - 8.0);
            menu_rects.push((mi, mr));
            let hover = !mouse_blocked && mr.contains(ui.input.mouse);
            let open = self.menu_open == Some(mi);
            if open {
                ui.fb.rounded_rect(Rect::new(mr.x, mr.y, mr.w, mr.h), RADIUS_SM, BG_HOVER);
            }
            ui.text(
                mx,
                10.0,
                m,
                13.0,
                if open || hover { TEXT } else { TEXT_MUTED },
            );
            if hover && ui.input.mouse_pressed[0] {
                self.menu_open = if open { None } else { Some(mi) };
            }
            mx += mw + 18.0;
        }

        // 右侧：帧率 / 版本
        ui.text_right(w - 16.0, 10.0, "v0.1.0", 12.0, TEXT_FAINT);
        let fps_txt = format!("{:.0} fps", fps);
        ui.text_right(w - 68.0, 10.0, &fps_txt, 12.0, TEXT_MUTED);
        ui.fb.circle(Vec2::new(w - 76.0, 16.0), 3.0, OK);

        ui.fb.rect_xywh(0.0, TOPBAR_H, w, 1.0, BORDER);

        // ---- 工具栏 ----
        ui.fb.rect_xywh(0.0, TOPBAR_H, w, TOOLBAR_H, BG_RAISED);
        let ty = TOPBAR_H + 10.0;
        let bh = 22.0;

        // 播放组：胶囊（G-UI：焦点/禁用/键盘激活；错误面板打开时阻止进入运行）。
        let play_r = Rect::new(12.0, ty, 34.0, bh);
        let play_clicked = ui.icon_button_named(
            play_r,
            Icon::Play,
            self.mode.is_playing(),
            "editor.play",
            !mouse_blocked && self.error_modal.is_none() && !self.mode.is_playing(),
        );
        if play_clicked {
            if self.error_modal.is_some() {
                self.log(
                    &stamp,
                    LogLevel::Error,
                    "存在阻塞错误，已阻止进入运行模式（见错误面板）",
                );
            } else if !self.mode.is_playing() {
                // Unity 语义：先进本编辑器的 Play 态（快照 + 留在编辑器布局），
                // 由宿主把 `is_playing()` 接到 `FrameCtx.playing`。
                self.enter_play(&stamp);
                act.reset = true;
            }
        }
        if !self.mode.is_playing() {
            hover_tips.push((play_r, "Play（Ctrl+P）：快照整个场景后进入运行，Stop 精确还原"));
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
            if ui.input.just_pressed(Key::Z) {
                self.undo_entity(&stamp);
            }
            if ui.input.just_pressed(Key::Y) {
                self.redo_entity(&stamp);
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
        let look_mode = self.editor_cam.is_look_active();
        if !mouse_blocked && !ui.input.is_down(Key::Ctrl) {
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

        // 暂停仅在运行中可用；编辑器分支 playing 恒为 false（app.rs:333-355），故禁用。
        let pause_r = Rect::new(76.0, ty, 26.0, bh);
        let pause_enabled = playing && !mouse_blocked;
        ui.icon_button_named(
            pause_r,
            Icon::Pause,
            paused,
            "editor.pause",
            pause_enabled,
        );
        if !pause_enabled {
            hover_tips.push((pause_r, "暂停仅在运行模式可用（当前为编辑模式）"));
        }

        // 单步调试：app.rs 未消费 Actions.step（仅 toggle_play/changed_3d），
        // 为避免“点了没反应”的死按钮，禁用并给悬停说明（GAP-STEP）。
        let step_r = Rect::new(106.0, ty, 26.0, bh);
        ui.icon_button_named(step_r, Icon::Step, false, "editor.step", false);
        hover_tips.push((
            step_r,
            "单步调试尚未接入：宿主未消费 Actions.step（GAP-STEP）",
        ));

        ui.fb.rect_xywh(140.0, ty + 2.0, 1.0, bh - 4.0, BORDER_STRONG);

        // 工具组：0 选择 / 1 移动 / 2 旋转 / 3 缩放。W/E/R 与点击均可切换；
        // 选中实体后在视口拖拽对应 gizmo 手柄，Ctrl 吸附。
        let tools = [Icon::Select, Icon::Move, Icon::Rotate, Icon::Scale];
        for (i, icon) in tools.iter().enumerate() {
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

        // 2D / 3D（双面开发）
        let seg = Rect::new(276.0, ty, 68.0, bh);
        let sel = if self.mode_3d { 1 } else { 0 };
        let new_sel = ui.segmented_named(
            seg,
            &["2D", "3D"],
            sel,
            12.0,
            "editor.view_mode",
            !mouse_blocked,
        );
        if new_sel != sel {
            self.mode_3d = new_sel == 1;
            act.changed_3d = Some(self.mode_3d);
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
        self.draw_bottom_content(ui, content, game);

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

        // 顶部菜单下拉（最后绘制，覆盖面板）。
        self.draw_menu_dropdown(ui, &menu_rects, &stamp, &mut act);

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

        self.write_evidence_state(l.center);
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
            2 => vec![("新建场景", false, "new_scene")],
            3 => vec![
                ("进入运行 (F5)", true, "play"),
                ("停止（运行中用 Esc/P）", false, "stop"),
            ],
            4 => vec![
                ("能力面板", true, "caps"),
                ("控制台", true, "console"),
                ("资产", true, "assets"),
            ],
            5 => vec![("关于", true, "about")],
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

    fn draw_bottom_content(&mut self, ui: &mut Ui, r: Rect, game: &dyn Game) {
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
                    ui.text_ellipsis(r.x + 96.0, y, r.w - 96.0, &log.text, 11.0, TEXT_DIM);
                    y += line_h;
                }
            }
            0 => {
                // 项目：本场景真实引用的资源卡片（数据来自 EntityWorld，不另建一套）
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
        if !playing {
        // 左上浮动工具条
        let bar = Rect::new(c.x + 10.0, c.y + 10.0, 168.0, 26.0);
        ui.fb.rounded_rect(bar, RADIUS, BG_PANEL);
        ui.fb.rect_a(bar, SHADOW, SHADOW_ALPHA);
        ui.fb.round_outline(bar, 6.0, 1.0, BORDER_STRONG);
        ui.fb.circle(Vec2::new(bar.x + 14.0, bar.center().y), 3.5, ACCENT);
        ui.text(bar.x + 24.0, bar.y + 5.0, "本地", 12.0, TEXT_DIM);
        ui.fb.rect_xywh(bar.x + 62.0, bar.y + 6.0, 1.0, 14.0, BORDER_STRONG);
        ui.text(bar.x + 72.0, bar.y + 5.0, "吸附", 12.0, if self.snap { TEXT_DIM } else { TEXT_FAINT });
        let sw = Rect::new(bar.right() - 34.0, bar.y + 6.0, 24.0, 14.0);
        ui.switch_named(sw, &mut self.snap, "editor.snap_overlay", true);
        let _ = scene_3d;

        // 右上坐标轴 gizmo
        let g = Vec2::new(c.right() - 40.0, c.y + 42.0);
        ui.fb.line(g, g + Vec2::new(0.0, -18.0), ERR);
        ui.fb.line(g, g + Vec2::new(16.0, 9.0), OK);
        ui.fb.line(g, g + Vec2::new(-16.0, 9.0), INFO);
        ui.fb.circle(g, 2.2, TEXT_DIM);
        ui.text(g.x - 3.0, g.y - 34.0, "X", 10.0, ERR);
        ui.text(g.x + 18.0, g.y + 6.0, "Y", 10.0, OK);
        ui.text(g.x - 24.0, g.y + 6.0, "Z", 10.0, INFO);

        // 右下投影模式
        ui.text_right(c.right() - 12.0, c.bottom() - 18.0, if scene_3d { "透视" } else { "正交" }, 11.0, TEXT_FAINT);
        }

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

        // 拾取/相机提示（GAP 或最近一次操作结果）。
        if let Some(hint) = &self.pick_hint {
            let w = (ui.text_w(hint, 11.0) + 20.0).min(c.w - 20.0);
            let hr = Rect::new(c.x + (c.w - w) * 0.5, c.bottom() - 34.0, w, 22.0);
            ui.fb.rounded_rect(hr, RADIUS_SM, 0x0C1220);
            ui.fb.round_outline(hr, RADIUS_SM, 1.0, BORDER);
            ui.text_ellipsis(hr.x + 10.0, hr.y + 5.0, hr.w - 20.0, hint, 11.0, TEXT_MUTED);
        }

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
            if content_r.contains(ui.input.mouse) && ui.input.wheel != 0.0 {
                self.error_scroll =
                    (self.error_scroll - ui.input.wheel * 26.0).clamp(0.0, max_scroll);
            }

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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn pitch_is_clamped_to_pm_89_degrees() {
        let mut c = EditorCamController::default();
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

        let cam = EditorCamera {
            eye: Vec3::new(0.0, 3.0, 8.0),
            target: Vec3::new(0.0, 0.0, 0.0),
            up: Vec3::UP,
            fov_y: 60.0_f32.to_radians(),
        };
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
        editor.write_evidence_state(vp);
        let txt = std::fs::read_to_string(&tmp).unwrap();
        assert!(txt.contains("\"selected\":{\"id\":"), "选中 JSON 应含 id: {txt}");
        editor.clear_selection(); // 点空白：清空选择
        editor.write_evidence_state(vp);
        let txt2 = std::fs::read_to_string(&tmp).unwrap();
        assert!(txt2.contains("\"selected\":null"), "空白后应为 null: {txt2}");
        let _ = std::fs::remove_file(&tmp);

        // Play 门控：进入 Play 后不允许开始 gizmo 拖拽。
        editor.enter_play("00:00");
        assert!(editor.is_playing());
        assert!(!editor.begin_gizmo_drag(&game, vp, Vec2::new(tip[0], tip[1])));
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
        let cam = EditorCamera {
            eye: Vec3::new(0.0, 3.0, 8.0),
            target: Vec3::new(0.0, 0.0, 0.0),
            up: Vec3::UP,
            fov_y: EDIT_CAM_FOV_Y,
        };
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

        let cam = EditorCamera {
            eye: Vec3::new(0.0, 3.0, 8.0),
            target: Vec3::new(0.0, 0.0, 0.0),
            up: Vec3::UP,
            fov_y: EDIT_CAM_FOV_Y,
        };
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

        let cam = EditorCamera {
            eye: Vec3::new(0.0, 3.0, 8.0),
            target: Vec3::new(0.0, 0.0, 0.0),
            up: Vec3::UP,
            fov_y: EDIT_CAM_FOV_Y,
        };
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
        EditorCamera {
            eye: Vec3::new(0.0, 3.0, 8.0),
            target: Vec3::ZERO,
            up: Vec3::UP,
            fov_y: 60.0_f32.to_radians(),
        }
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
