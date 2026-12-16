//! 正式版 / Play 宿主的内置自由相机（`LevelGame` 用：场景**没有脚本接管相机**时的默认视角控制）。
//!
//! 背景（2026-12-16 晚，用户实测 `E:\海岸\真实水面.exe`）：“画面出来了但视角不能动”——
//! 正式版 `PlayApp` → `LevelGame` 的相机恒取场景主相机实体（`Camera main true`）的
//! `Transform.pos/yaw` + `CameraComp.pitch`，而 `ocean.bscene` 没有任何脚本
//! （`[scripts] play started=0`）；`play.rs` 虽已锁定光标、累计了 `input.mouse_delta`
//! 与键盘键集，却没有任何消费者 → 相机永远不动。本模块就是那个消费者。
//!
//! 口径与编辑器 Scene 导航（`editor::EditorCamController`）一致：
//! * 鼠标位移 → yaw/pitch（右移向右看、下移低头；pitch 正 = 低头，钳 ±89°）；
//! * W/A/S/D 沿视线飞（W/S 含俯仰分量），Q 下降 / E 上升；
//! * Shift ×4 加速，Ctrl ×0.25 精调；
//! * 滚轮沿视线 dolly（不改 FOV；每格 [`PLAY_CAM_DOLLY_STEP`] 米）；
//! * 一阶阻尼 k=8（与编辑器同系数），松键滑停。
//!
//! 数据通路与脚本 `set_component("Main Camera", "Transform", 0, "pos"/"yaw", …)`
//! 完全相同：宿主每帧把主相机实体换算成 [`PlayCam`]，喂本帧 `Input`，再把
//! `eye/yaw/pitch` 写回实体 —— 于是 `current_camera()` / 音频跟随 / 水面
//! `cam_eye/cam_target` 全部自动跟随，不引入第二套相机状态。
//!
//! 注意：本模块不依赖 `editor.rs`（`game-only` 正式版不编译编辑器模块），
//! 常量取值与 `editor::EDIT_CAM_*` 对齐，改一边要同步另一边。

use crate::input::{Input, Key};

/// 平移速度（m/s）。与 `editor::EDIT_CAM_SPEED` 同值（Unity Scene 视图参考 10 m/s）。
pub const PLAY_CAM_SPEED: f32 = 10.0;
/// Shift 加速倍率（Unity 参考 ×4）。
pub const PLAY_CAM_SHIFT_MUL: f32 = 4.0;
/// Ctrl 减速倍率（Unity 参考 ×0.25）。
pub const PLAY_CAM_CTRL_MUL: f32 = 0.25;
/// 速度阻尼系数 k（1/s）：`v += (target-v)*(1-exp(-k*dt))`，与编辑器同口径。
pub const PLAY_CAM_DAMP_K: f32 = 8.0;
/// 鼠标视角灵敏度（rad/px），与 `editor::EDIT_CAM_LOOK_SENS` 同值。
pub const PLAY_CAM_LOOK_SENS: f32 = 0.0024;
/// pitch 钳制 ±89°（与 `CameraComp::PITCH_LIMIT` 同口径，避免与 Up 共线）。
pub const PLAY_CAM_PITCH_LIMIT: f32 = 89.0_f32.to_radians();
/// 滚轮 dolly：每格（LineDelta ±1）沿视线移动的距离（m）。
/// 编辑器按"到 pivot 的深度 × 0.1"缩放；自由相机没有 pivot，按海岸场景尺度（~60m）取 2m/格。
pub const PLAY_CAM_DOLLY_STEP: f32 = 2.0;
/// 速度低于该阈值且无输入时直接归零（松键滑停在有限帧内精确停住）。
pub const PLAY_CAM_VEL_EPS: f32 = 1e-3;
/// 单帧 dt 上限（秒）：窗口拖动/卡顿后不让一次积分把相机甩出去。
pub const PLAY_CAM_MAX_DT: f32 = 0.1;

/// 自由相机姿态。字段语义与场景相机实体一致：
/// `eye` ↔ `Transform.pos`，`yaw` ↔ `Transform.yaw`，`pitch` ↔ `CameraComp.pitch`。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayCam {
    /// 眼点（世界坐标，`Transform.pos`）。
    pub eye: [f32; 3],
    /// 偏航（弧度，绕 +Y）。前向 xz = `(sin yaw, cos yaw)`（`CameraView::from_entity` 同口径）。
    pub yaw: f32,
    /// 俯仰（弧度，**正 = 低头**）。与 `CameraView::from_entity` 的 `fwd.y = -sin(pitch)` 同号。
    pub pitch: f32,
    /// 当前平移速度（m/s，阻尼积分用；不持久化）。
    pub vel: [f32; 3],
}

impl PlayCam {
    /// 由相机实体姿态构造（`pitch` 会按 ±89° 钳制；NaN 归零）。
    pub fn new(eye: [f32; 3], yaw: f32, pitch: f32) -> Self {
        Self {
            eye: sanitize_eye(eye),
            yaw: if yaw.is_finite() { yaw } else { 0.0 },
            pitch: clamp_pitch(pitch),
            vel: [0.0; 3],
        }
    }

    /// 外部（父级移动/层级变化）同步世界姿态：只覆盖 eye/yaw/pitch，
    /// **保留速度阻尼 `vel`**（父级平移不产生相机自身的飞行速度）。
    ///
    /// 用于带父级的主相机：每帧输入前按当前父链世界变换把实体世界位姿同步进来，
    /// 父级移动时相机保持局部偏移、自然跟随（见 [`local_pose_from_world`]）。
    pub fn sync_world_pose(&mut self, eye: [f32; 3], yaw: f32, pitch: f32) {
        self.eye = sanitize_eye(eye);
        self.yaw = if yaw.is_finite() { yaw } else { 0.0 };
        self.pitch = clamp_pitch(pitch);
    }

    /// 由"眼点 + 前向"构造（`CameraView::forward()` 是 `from_entity` 的正向，这里是反解）。
    /// 用于首帧从任意 `CameraView` 同步；与 [`PlayCam::forward`] 互为逆运算。
    pub fn from_eye_forward(eye: [f32; 3], forward: [f32; 3]) -> Self {
        let [fx, fy, fz] = forward;
        let len = (fx * fx + fy * fy + fz * fz).sqrt();
        if !(len > 1e-6) || !len.is_finite() {
            return Self::new(eye, 0.0, 0.0);
        }
        let (fx, fy, fz) = (fx / len, fy / len, fz / len);
        // fwd = (sin yaw·cp, -sin pitch, cos yaw·cp)，cp>0（pitch 钳在 ±89°）→ 反解唯一。
        let pitch = (-fy).clamp(-1.0, 1.0).asin();
        let yaw = fx.atan2(fz);
        Self::new(eye, yaw, pitch)
    }

    /// 视线前向（单位向量）。公式与 `scene_meta::CameraView::from_entity` 一致：
    /// `[sin yaw·cos pitch, -sin pitch, cos yaw·cos pitch]`（pitch 正 = 低头）。
    pub fn forward(&self) -> [f32; 3] {
        let (sp, cp) = self.pitch.sin_cos();
        let (sy, cy) = self.yaw.sin_cos();
        [sy * cp, -sp, cy * cp]
    }

    /// 相机右向（`forward × up`，归一；与 `editor::EditorCamController::right` 同叉积顺序）。
    pub fn right(&self) -> [f32; 3] {
        let f = self.forward();
        // f × (0,1,0) = (-f.z, 0, f.x)
        let r = [-f[2], 0.0, f[0]];
        let len = (r[0] * r[0] + r[2] * r[2]).sqrt();
        if len > 1e-6 {
            [r[0] / len, 0.0, r[2] / len]
        } else {
            [0.0, 0.0, 0.0]
        }
    }

    /// 吃一帧输入并更新姿态。`allow_look` = 本帧是否接受鼠标视角位移
    /// （正式版光标已锁定 → 恒 true；编辑器 Game 视图未锁光标时由调用方传"右键按住"）。
    ///
    /// 返回 `true` 表示姿态（eye/yaw/pitch）本帧有变化。
    pub fn update(&mut self, dt: f32, input: &Input, allow_look: bool) -> bool {
        let dt = if dt.is_finite() && dt > 0.0 {
            dt.min(PLAY_CAM_MAX_DT)
        } else {
            0.0
        };
        let before = (self.eye, self.yaw, self.pitch);

        // ── 1) 鼠标位移 → 视角（符号与编辑器右键视角一致：右移向右看、下移低头）──
        if allow_look {
            let d = input.mouse_delta;
            if d.x.is_finite() && d.y.is_finite() && (d.x != 0.0 || d.y != 0.0) {
                self.yaw -= d.x * PLAY_CAM_LOOK_SENS;
                self.pitch = clamp_pitch(self.pitch + d.y * PLAY_CAM_LOOK_SENS);
            }
        }

        // ── 2) 滚轮 → 沿视线 dolly（不改 FOV；与编辑器 `滚轮 dolly` 同方向：正 = 前进）──
        if input.wheel.is_finite() && input.wheel != 0.0 {
            let f = self.forward();
            let step = input.wheel * PLAY_CAM_DOLLY_STEP;
            self.eye = [
                self.eye[0] + f[0] * step,
                self.eye[1] + f[1] * step,
                self.eye[2] + f[2] * step,
            ];
        }

        // ── 3) WASD/QE 平移 ──
        let f = self.forward();
        let r = self.right();
        let mut wish = [0.0f32; 3];
        let mut add = |v: [f32; 3]| {
            wish[0] += v[0];
            wish[1] += v[1];
            wish[2] += v[2];
        };
        if input.is_down(Key::W) {
            add(f);
        }
        if input.is_down(Key::S) {
            add([-f[0], -f[1], -f[2]]);
        }
        if input.is_down(Key::D) {
            add(r);
        }
        if input.is_down(Key::A) {
            add([-r[0], -r[1], -r[2]]);
        }
        // Q 下降、E 上升（Unity Scene 视图惯例）。
        if input.is_down(Key::E) {
            add([0.0, 1.0, 0.0]);
        }
        if input.is_down(Key::Q) {
            add([0.0, -1.0, 0.0]);
        }
        let wl = (wish[0] * wish[0] + wish[1] * wish[1] + wish[2] * wish[2]).sqrt();
        let mut target_v = [0.0f32; 3];
        if wl > 1e-6 {
            let mut speed = PLAY_CAM_SPEED;
            if input.is_down(Key::Shift) {
                speed *= PLAY_CAM_SHIFT_MUL;
            }
            if input.is_down(Key::Ctrl) {
                speed *= PLAY_CAM_CTRL_MUL;
            }
            let s = speed / wl;
            target_v = [wish[0] * s, wish[1] * s, wish[2] * s];
        }
        // 一阶阻尼积分（与编辑器同公式）：v += (target-v)*(1-exp(-k·dt))。
        let k = if dt > 0.0 {
            1.0 - (-PLAY_CAM_DAMP_K * dt).exp()
        } else {
            0.0
        };
        let mut vel = [0.0f32; 3];
        for i in 0..3 {
            vel[i] = self.vel[i] + (target_v[i] - self.vel[i]) * k;
        }
        if wl <= 1e-6 {
            let sp = (vel[0] * vel[0] + vel[1] * vel[1] + vel[2] * vel[2]).sqrt();
            if sp < PLAY_CAM_VEL_EPS {
                vel = [0.0; 3];
            }
        }
        self.vel = vel;
        if dt > 0.0 {
            let mv = [vel[0] * dt, vel[1] * dt, vel[2] * dt];
            self.eye = [self.eye[0] + mv[0], self.eye[1] + mv[1], self.eye[2] + mv[2]];
        }

        // NaN 保护：绝不让坏 dt/输入把相机写坏（写回实体后每帧都用它渲染）。
        if !(self.eye[0].is_finite() && self.eye[1].is_finite() && self.eye[2].is_finite()) {
            self.eye = [0.0, 3.0, 9.6];
        }
        if !self.yaw.is_finite() {
            self.yaw = 0.0;
        }
        if !self.pitch.is_finite() {
            self.pitch = 0.0;
        }

        (self.eye, self.yaw, self.pitch) != before
    }
}

fn clamp_pitch(p: f32) -> f32 {
    if p.is_finite() {
        p.clamp(-PLAY_CAM_PITCH_LIMIT, PLAY_CAM_PITCH_LIMIT)
    } else {
        0.0
    }
}

fn sanitize_eye(e: [f32; 3]) -> [f32; 3] {
    if e[0].is_finite() && e[1].is_finite() && e[2].is_finite() {
        e
    } else {
        [0.0, 3.0, 9.6]
    }
}

/// 把自由相机的**世界**眼点/yaw 换算成相对父级世界变换的**局部** pos/yaw。
///
/// 带父级的主相机实体：`EntityWorld::world_transform` 沿父链合成
/// （`world = parent_world + R(parent_yaw)·(local·parent_scale)`，`world_yaw = parent_yaw + local_yaw`），
/// 渲染/`active_scene_camera` 读到的是世界值；自由相机在世界空间积分，写回时必须逆变换，
/// 否则父级 yaw/scale 会被重复叠加。公式与 `EntityWorld::world_transform`、
/// `SceneRuntime::world_to_local` 完全一致（父级只绕 Y；缩放按父空间，0 缩放按 1e-6 兜底）。
///
/// `parent_world` 为**直接父实体**的 `(世界位置, 世界 yaw, 世界缩放)`（整链累积值）。
/// 返回 `(局部 pos, 局部 yaw)`；pitch 是相机组件上的局部俯仰，不随父级 Y 旋转改变，由调用方直接写。
pub fn local_pose_from_world(
    parent_world: ([f32; 3], f32, [f32; 3]),
    world_eye: [f32; 3],
    world_yaw: f32,
) -> ([f32; 3], f32) {
    let (pp, py, ps) = parent_world;
    let (sy, cy) = py.sin_cos();
    let d = [
        world_eye[0] - pp[0],
        world_eye[1] - pp[1],
        world_eye[2] - pp[2],
    ];
    // 逆旋转 R(-py) 再除父级世界缩放（与 SceneRuntime::world_to_local 同式）。
    let inv = |k: usize| -> f32 {
        let s = if ps[k].abs() < 1e-6 { 1e-6 } else { ps[k] };
        match k {
            1 => d[1] / s,
            0 => (cy * d[0] - sy * d[2]) / s,
            _ => (sy * d[0] + cy * d[2]) / s,
        }
    };
    let local_pos = [inv(0), inv(1), inv(2)];
    // yaw 沿父链相加，逆运算直接相减（不做 2π 归一：sin/cos 周期等价，且与 world_to_local 一致）。
    let local_yaw = world_yaw - py;
    (local_pos, local_yaw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input_with_mouse(dx: f32, dy: f32) -> Input {
        let mut i = Input::new();
        if dx != 0.0 || dy != 0.0 {
            i.raw_motion(dx, dy);
        }
        i
    }

    fn dt() -> f32 {
        1.0 / 60.0
    }

    #[test]
    fn look_sign_matches_editor_convention() {
        // 海岸主相机初始位姿（ocean.bscene）：eye(11.80, 10.37, 46.23) yaw 3.3415927 pitch 8.0214°。
        let mut c = PlayCam::new([11.8035, 10.3726, 46.2287], 3.3415927, 8.0214_f32.to_radians());
        let f0 = c.forward();
        // 基准朝向：yaw≈π+0.2 → 前向 -Z 偏 -X，pitch 正 → 低头（fwd.y < 0）。
        assert!(f0[2] < -0.9 && f0[0] < 0.0 && f0[1] < 0.0, "f0={f0:?}");

        // 鼠标右移（dx>0）→ yaw 减 → 视线向相机右侧转（与编辑器 `yaw -= d.x*SENS` 同）。
        let mut a = c;
        assert!(a.update(dt(), &input_with_mouse(100.0, 0.0), true));
        assert!(a.yaw < c.yaw);
        assert!((c.yaw - a.yaw - 100.0 * PLAY_CAM_LOOK_SENS).abs() < 1e-5);
        let fr = a.right();
        let f1 = a.forward();
        // 新前向 = 旧前向朝右向分量旋转 → 与 right 点积为正。
        let dot = f1[0] * fr[0] + f1[2] * fr[2] - (f0[0] * fr[0] + f0[2] * fr[2]);
        assert!(dot > 0.0, "turn-right dot={dot}");

        // 鼠标下移（dy>0）→ pitch 增 → 更低头（fwd.y 更小）。
        let mut b = c;
        assert!(b.update(dt(), &input_with_mouse(0.0, 100.0), true));
        assert!((b.pitch - c.pitch - 100.0 * PLAY_CAM_LOOK_SENS).abs() < 1e-5);
        assert!(b.forward()[1] < f0[1]);
        c.pitch = 0.0;
        // 鼠标上移（dy<0）→ 抬头。
        let mut u = c;
        assert!(u.update(dt(), &input_with_mouse(0.0, -50.0), true));
        assert!(u.forward()[1] > 0.0);

        // allow_look=false（编辑器 Game 视图未按右键）→ 鼠标不动视角。
        let mut n = c;
        assert!(!n.update(dt(), &input_with_mouse(400.0, 400.0), false));
        assert_eq!((n.eye, n.yaw, n.pitch), (c.eye, c.yaw, c.pitch));
    }

    #[test]
    fn pitch_clamped_to_89_degrees_and_no_panic() {
        let mut c = PlayCam::new([0.0, 0.0, 0.0], 0.0, 0.0);
        c.update(dt(), &input_with_mouse(0.0, 1.0e6), true);
        assert!((c.pitch - PLAY_CAM_PITCH_LIMIT).abs() < 1e-6);
        c.update(dt(), &input_with_mouse(0.0, -2.0e6), true);
        assert!((c.pitch + PLAY_CAM_PITCH_LIMIT).abs() < 1e-6);
        // 极端视角下 right() 仍有限、不 NaN。
        let r = c.right();
        assert!(r[0].is_finite() && r[2].is_finite());
        // 坏 dt / NaN 位移不把状态写坏。
        let mut b = PlayCam::new([1.0, 2.0, 3.0], 0.5, 0.1);
        b.update(f32::NAN, &input_with_mouse(f32::NAN, 0.0), true);
        assert!(b.eye.iter().all(|v| v.is_finite()) && b.yaw.is_finite() && b.pitch.is_finite());
        assert_eq!(PlayCam::new([f32::NAN, 0.0, 0.0], f32::NAN, f32::NAN).eye, [0.0, 3.0, 9.6]);
    }

    #[test]
    fn wasd_fly_along_view_direction() {
        // yaw=π pitch=0 → forward = (0,0,-1)，right = (+1,0,0)。
        let mut c = PlayCam::new([0.0, 5.0, 10.0], std::f32::consts::PI, 0.0);
        let f = c.forward();
        let r = c.right();
        assert!((f[2] + 1.0).abs() < 1e-6 && (r[0] - 1.0).abs() < 1e-6, "f={f:?} r={r:?}");

        // 按住 W 0.5s（30 帧）→ 沿前向（-Z）前进，且不改变 x/y。
        let mut inp = Input::new();
        inp.press(Key::W);
        let mut w = c;
        for _ in 0..30 {
            w.update(dt(), &inp, true);
        }
        assert!(w.eye[2] < 10.0 - 1.0, "W 没前进: {:?}", w.eye);
        assert!((w.eye[0]).abs() < 1e-4 && (w.eye[1] - 5.0).abs() < 1e-4, "W 偏轴: {:?}", w.eye);

        // 按住 D 0.5s → 沿右向（+X）。
        let mut inp = Input::new();
        inp.press(Key::D);
        let mut d = c;
        for _ in 0..30 {
            d.update(dt(), &inp, true);
        }
        assert!(d.eye[0] > 1.0 && (d.eye[2] - 10.0).abs() < 1e-4, "D 没向右: {:?}", d.eye);

        // E 上升 / Q 下降。
        let mut inp = Input::new();
        inp.press(Key::E);
        let mut e = c;
        for _ in 0..30 {
            e.update(dt(), &inp, true);
        }
        assert!(e.eye[1] > 6.0 && (e.eye[2] - 10.0).abs() < 1e-4, "E 没上升: {:?}", e.eye);
        let mut inp = Input::new();
        inp.press(Key::Q);
        let mut q = c;
        for _ in 0..30 {
            q.update(dt(), &inp, true);
        }
        assert!(q.eye[1] < 4.0, "Q 没下降: {:?}", q.eye);

        // 松键后阻尼滑停：再跑 120 帧速度归零、eye 不再变。
        let mut inp = Input::new();
        inp.press(Key::W);
        for _ in 0..10 {
            w.update(dt(), &inp, true);
        }
        let mut rel = Input::new();
        rel.release(Key::W);
        for _ in 0..180 {
            w.update(dt(), &rel, true);
        }
        let rest = w.eye;
        assert!(w.vel.iter().all(|v| v.abs() < 1e-6), "vel 没停: {:?}", w.vel);
        assert!(!w.update(dt(), &rel, true));
        assert_eq!(w.eye, rest);
    }

    #[test]
    fn shift_accelerates_ctrl_slows() {
        let base = PlayCam::new([0.0, 0.0, 0.0], std::f32::consts::PI, 0.0);
        let run = |extra: Option<Key>| {
            let mut c = base;
            let mut inp = Input::new();
            inp.press(Key::W);
            if let Some(k) = extra {
                inp.press(k);
            }
            for _ in 0..60 {
                c.update(dt(), &inp, true);
            }
            (c.eye[2]).abs()
        };
        let plain = run(None);
        let fast = run(Some(Key::Shift));
        let slow = run(Some(Key::Ctrl));
        // 1s 定时 = 10 m/s × (1 - (1-e^-8)/8) ≈ 8.75 m（一阶阻尼 k=8 的积分解）。
        assert!((plain - 8.75).abs() < 0.3, "plain={plain}");
        assert!((fast / plain - 4.0).abs() < 1e-3, "fast={fast} plain={plain}");
        assert!((slow / plain - 0.25).abs() < 1e-3, "slow={slow} plain={plain}");
    }

    #[test]
    fn wheel_dollies_along_forward_without_changing_angles() {
        let c0 = PlayCam::new([0.0, 5.0, 10.0], std::f32::consts::PI, 0.0);
        let mut c = c0;
        let mut inp = Input::new();
        inp.wheel = 3.0;
        assert!(c.update(dt(), &inp, true));
        // 正滚轮 = 前进（沿前向 -Z）3 格 × 2m = 6m。
        assert!((c.eye[2] - 4.0).abs() < 1e-4, "eye={:?}", c.eye);
        assert_eq!((c.yaw, c.pitch), (c0.yaw, c0.pitch));
        // 反滚轮退回。
        let mut back = Input::new();
        back.wheel = -3.0;
        c.update(dt(), &back, true);
        assert!((c.eye[2] - 10.0).abs() < 1e-4);
        // 滚轮不产生速度（不会滑行）。
        assert_eq!(c.vel, [0.0; 3]);
    }

    #[test]
    fn forward_round_trip_with_scene_camera_formula() {
        // 与 `CameraView::from_entity` 同公式：fwd = (sin yaw·cp, -sin p, cos yaw·cp)。
        for (yaw, pitch) in [
            (3.3415927_f32, 8.0214_f32.to_radians()),
            (0.0, 0.0),
            (0.2, 0.14),
            (-1.3, -0.4),
            (2.9, 0.0),
        ] {
            let c = PlayCam::new([1.0, 2.0, 3.0], yaw, pitch);
            let f = c.forward();
            let back = PlayCam::from_eye_forward([1.0, 2.0, 3.0], f);
            // atan2 落在 (-π, π]：yaw 与 yaw±2π 表示同一朝向（|Δ| 按 2π 归一到 (-π, π]）。
            let wrap = |a: f32| {
                (a + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU)
                    - std::f32::consts::PI
            };
            assert!(wrap(back.yaw - yaw).abs() < 1e-4, "yaw {yaw} → {}", back.yaw);
            assert!((back.pitch - pitch).abs() < 1e-4, "pitch {pitch} → {}", back.pitch);
            assert_eq!(back.eye, [1.0, 2.0, 3.0]);
        }
        // 零向量/NaN 前向退化到默认朝向，不 panic。
        let z = PlayCam::from_eye_forward([0.0, 0.0, 0.0], [0.0, 0.0, 0.0]);
        assert_eq!((z.yaw, z.pitch), (0.0, 0.0));
    }

    #[test]
    fn mouse_delta_from_stream_is_consumed_once_per_update() {
        // 多帧累计位移：每帧只吃当帧 mouse_delta（begin_frame 清零），不会重复放大。
        let mut c = PlayCam::new([0.0, 5.0, 10.0], 3.3415927, 0.14);
        let mut i = Input::new();
        i.raw_motion(50.0, 0.0);
        c.update(dt(), &i, true);
        let yaw1 = c.yaw;
        i.begin_frame();
        // 下一帧无位移 → 不再变化。
        assert!(!c.update(dt(), &i, true));
        assert_eq!(c.yaw, yaw1);
    }

    #[test]
    fn parented_camera_world_local_round_trip_matches_entity_world_transform() {
        use crate::entity::{EntityKind, EntityWorld};
        let mut w = EntityWorld::new("t");
        let parent = w.insert("Rig", "Rig", EntityKind::Group);
        let cam = w.insert("Main Camera", "Camera", EntityKind::Group);
        {
            let p = w.get_mut(parent).unwrap();
            p.transform.pos = [10.0, 0.0, 0.0];
            p.transform.yaw = std::f32::consts::FRAC_PI_2;
            p.transform.scale = [2.0, 1.0, 2.0];
            let c = w.get_mut(cam).unwrap();
            c.transform.pos = [1.0, 2.0, 3.0];
            c.transform.yaw = 0.3;
            c.cameras.push(crate::entity::CameraComp::default());
        }
        w.set_parent(cam, Some(parent));

        let (wpos, wyaw, _) = w.world_transform(cam).unwrap();
        let (pp, py, ps) = w.world_transform(parent).unwrap();
        let (lp, ly) = local_pose_from_world((pp, py, ps), wpos, wyaw);
        let e = w.get(cam).unwrap();
        assert!((lp[0] - e.transform.pos[0]).abs() < 1e-5, "lp={lp:?}");
        assert!((lp[1] - e.transform.pos[1]).abs() < 1e-5, "lp={lp:?}");
        assert!((lp[2] - e.transform.pos[2]).abs() < 1e-5, "lp={lp:?}");
        assert!((ly - e.transform.yaw).abs() < 1e-5, "ly={ly}");

        // 自由相机在世界空间飞 1s，逆变换写回局部后，实体世界变换精确等于自由相机位姿。
        let mut pc = PlayCam::new(wpos, wyaw, 0.0);
        let mut inp = Input::new();
        inp.press(Key::W);
        for _ in 0..60 {
            pc.update(dt(), &inp, true);
        }
        let (new_local, new_yaw) = local_pose_from_world((pp, py, ps), pc.eye, pc.yaw);
        {
            let e = w.get_mut(cam).unwrap();
            e.transform.pos = new_local;
            e.transform.yaw = new_yaw;
        }
        let (got_pos, got_yaw, _) = w.world_transform(cam).unwrap();
        assert!(
            (got_pos[0] - pc.eye[0]).abs() < 1e-4
                && (got_pos[1] - pc.eye[1]).abs() < 1e-4
                && (got_pos[2] - pc.eye[2]).abs() < 1e-4,
            "got={got_pos:?} want={:?}",
            pc.eye
        );
        assert!((got_yaw - pc.yaw).abs() < 1e-4, "got_yaw={got_yaw} want={}", pc.yaw);
    }

    #[test]
    fn moving_parent_is_followed_when_local_offset_preserved() {
        use crate::entity::{EntityKind, EntityWorld};
        let mut w = EntityWorld::new("t");
        let parent = w.insert("Rig", "Rig", EntityKind::Group);
        let cam = w.insert("Main Camera", "Camera", EntityKind::Group);
        w.get_mut(cam).unwrap().transform.pos = [1.0, 2.0, 3.0];
        w.set_parent(cam, Some(parent));
        let local0 = w.get(cam).unwrap().transform.pos;

        // 父级平移 + 旋转，子局部不变：相机世界位姿随父级改变。
        {
            let p = w.get_mut(parent).unwrap();
            p.transform.pos = [5.0, 0.0, -2.0];
            p.transform.yaw = std::f32::consts::FRAC_PI_2;
        }
        let (w1, y1, _) = w.world_transform(cam).unwrap();
        // 父 yaw=90°：子局部 (1,2,3) → 世界偏移 (3,2,-1)，再加父位置 (5,0,-2)。
        assert!((w1[0] - 8.0).abs() < 1e-5, "w1={w1:?}");
        assert!((w1[1] - 2.0).abs() < 1e-5, "w1={w1:?}");
        assert!((w1[2] + 3.0).abs() < 1e-5, "w1={w1:?}");
        assert!((y1 - std::f32::consts::FRAC_PI_2).abs() < 1e-5);

        // 用新父级世界变换逆算，仍还原同一局部偏移（跟随语义：父动子随，局部不被改写）。
        let (pp, py, ps) = w.world_transform(parent).unwrap();
        let (lp, ly) = local_pose_from_world((pp, py, ps), w1, y1);
        assert!((lp[0] - local0[0]).abs() < 1e-5, "lp={lp:?}");
        assert!((lp[1] - local0[1]).abs() < 1e-5, "lp={lp:?}");
        assert!((lp[2] - local0[2]).abs() < 1e-5, "lp={lp:?}");
        assert!(ly.abs() < 1e-5, "ly={ly}");
    }

    #[test]
    fn sync_world_pose_keeps_damping_velocity_and_sanitizes() {
        let mut c = PlayCam::new([0.0, 5.0, 10.0], std::f32::consts::PI, 0.0);
        let mut inp = Input::new();
        inp.press(Key::W);
        for _ in 0..10 {
            c.update(dt(), &inp, true);
        }
        let vel = c.vel;
        assert!(vel[2] < 0.0, "W 应产生 -Z 速度：{vel:?}");

        // 父级移动后外部同步世界姿态：eye/yaw/pitch 更新，速度阻尼保留。
        c.sync_world_pose([1.0, 2.0, 3.0], 0.5, 0.1);
        assert_eq!(c.eye, [1.0, 2.0, 3.0]);
        assert!((c.yaw - 0.5).abs() < 1e-6);
        assert!((c.pitch - 0.1).abs() < 1e-6);
        assert_eq!(c.vel, vel);

        // NaN/坏值不把状态写坏。
        c.sync_world_pose([f32::NAN, 0.0, 0.0], f32::NAN, f32::NAN);
        assert_eq!(c.eye, [0.0, 3.0, 9.6]);
        assert_eq!(c.yaw, 0.0);
        assert_eq!(c.pitch, 0.0);
    }
}