//! 通用 `.level` 玩法宿主（正式包 `game-only`）。
//!
//! 之前 `game-only` 只装配 `EmptyGame`，打包出的 EXE 能开窗但画面全黑
//! （`[mainstream] 启动空白游戏占位`）。BECF 脚本项目的玩法全在 `.level` +
//! `scripts/*`，不需要每个项目再写一份 C#/Rust 玩法宿主；本模块就是这层
//! **通用宿主**：
//!
//! * 打开 `<project>/scenes/<main_scene>.level`（`level::detect_for_project`）；
//! * `SceneRuntime` 跑场景脚本（BECF/Lua/Python，经统一脚本宿主）；
//! * `EditorSceneRenderer` 把 `.level` 里的编译网格真正画到主帧；
//! * `ui_runtime` 把 Canvas/HUD 画进 HUD 层；
//! * 相机取场景主相机实体（无相机时给一个可见的默认机位）。
//!
//! 它不是“新玩法”，也不含任何管道/小鸟常量：关卡与脚本都由项目提供。

use std::path::{Path, PathBuf};
use std::time::Instant;

use becf_core::framebuffer::Framebuffer;
use becf_core::math::Rect;

use crate::editor_render::EditorSceneRenderer;
use crate::game::{EditorCamera, FrameCtx, Game};
use crate::scene_meta::active_scene_camera;
use crate::scene_runtime::SceneRuntime;

pub struct LevelGame {
    rt: SceneRuntime,
    render: EditorSceneRenderer,
    project: PathBuf,
    level: PathBuf,
    title: String,
    camera: EditorCamera,
    started: bool,
    /// 本帧世界绘制已处理（画过或明确跳过），避免 play.rs 再走一次 `draw_world_3d`。
    world_drawn_this_frame: bool,
    /// `play()` 失败后不每帧重试刷屏；`reset()` 时清掉。
    play_failed: bool,
    /// BECF_LEVEL_GAME_TRACE 诊断用帧计数（默认 0，不影响行为）。
    trace_frames: u64,
    /// BECF_FRAME_PROFILE 诊断用帧计数；默认 0，不影响行为。
    prof_frames: u64,
    /// 2D 物理跨帧运行期状态（触发区进入/离开边沿记忆）；不写场景、不挂 Entity。
    phys_state: crate::physics2d::Physics2DState,
    /// 3D 资产线：Animator/Animation 组件驱动（clip/速度/循环/切 clip）。
    anim: crate::animator_runtime::AnimatorDirector,
    /// 3D 资产线：编辑器 Game 视图的音频运行时（Host 独立播放由 play.rs 负责）。
    audio: crate::audio::AudioRuntime,
    /// 编辑器 Game 视图的输出设备（None=无设备，离线混音/日志仍可用）。
    audio_dev: Option<crate::audio::AudioEngine>,
    /// 本轮 Play 是否已 start_scene。
    audio_started: bool,
    /// 音频诊断日志帧计数。
    audio_trace: u64,
    /// 进入 Play 后的场景时间（秒）：水面波纹/焦散/泡沫动画的时间基准。
    ///
    /// 2026-12-16 晚：`EditorSceneRenderer::scene_time` 之前全仓只有 `app.rs`（编辑器
    /// Scene 视图）写入，`LevelGame`（正式包 Host / 编辑器 Game 视图）从不写 →
    /// `scene_time` 恒 0 → `ocean_params.p.time` / `water_config.cfg.time` 恒 0 →
    /// 用户实测"海浪不会动"。这里按 Play 时钟推进并写进 `render.scene_time`。
    play_time: f32,
    /// 内置自由相机（无脚本接管相机时的默认视角控制，见 `play_cam` 模块）。
    free_cam: crate::play_cam::PlayCam,
    /// `free_cam` 是否已从场景主相机实体同步过（进入/离开 Play 清零）。
    free_cam_ready: bool,
    /// 内置自由相机激活帧计数（`BECF_PLAY_CAM_LOG=1` 诊断日志用）。
    free_cam_frames: u64,
}

impl LevelGame {
    /// 打开项目关卡并建立世界；**不自动进入 Play**。
    /// 脚本/相机跟随由 `update()` 在 `FrameCtx.playing && !FrameCtx.editor` 的首帧启动。
    /// 失败时返回可读原因，由宿主决定是否退回 EmptyGame。
    pub fn load(project: &Path) -> Result<Self, String> {
        let main_scene = read_main_scene(project);
        let level = crate::level::detect_for_project(project, main_scene.as_deref())
            .ok_or_else(|| format!("项目没有 .level：{}", project.display()))?;
        let world = crate::level::load_world(&level)?;
        let title = world.scene_name.clone();
        let mut rt = SceneRuntime::new(title.clone());
        rt.model.world = world;
        rt.set_script_base(project);
        rt.set_ui_viewport(Rect::new(0.0, 0.0, 1180.0, 800.0));
        rt.set_ui_camera(None);
        // 关键：加载只建立世界，不自动 play。
        // 编辑器打开项目时场景必须先保持 Edit 态；脚本/相机跟随只能在
        // `FrameCtx.playing && !FrameCtx.editor` 的第一帧启动。
        // 旧实现在 load() 里直接 `rt.play()`，导致编辑器一打开场景脚本就运行、
        // 场景相机被玩家脚本驱动，Scene 视图被误绑到 Game 相机。
        let camera = default_camera(&rt);
        Ok(Self {
            rt,
            render: EditorSceneRenderer::new(),
            project: project.to_path_buf(),
            level,
            title,
            camera,
            started: true,
            // 首帧 draw_world_3d 在 update 之前调用；先标记“已处理”，
            // 由 update 自己画一次，避免正式包首帧双重绘制。
            world_drawn_this_frame: true,
            play_failed: false,
            trace_frames: 0,
            prof_frames: 0,
            phys_state: crate::physics2d::Physics2DState::default(),
            anim: crate::animator_runtime::AnimatorDirector::new(),
            audio: crate::audio::AudioRuntime::new(),
            audio_dev: None,
            audio_started: false,
            audio_trace: 0,
            play_time: 0.0,
            free_cam: crate::play_cam::PlayCam::new([0.0, 3.0, 9.6], 0.0, 0.0),
            free_cam_ready: false,
            free_cam_frames: 0,
        })
    }

    pub fn project(&self) -> &Path {
        &self.project
    }
    pub fn level(&self) -> &Path {
        &self.level
    }
    pub fn runtime(&self) -> &SceneRuntime {
        &self.rt
    }
    pub fn runtime_mut(&mut self) -> &mut SceneRuntime {
        &mut self.rt
    }

    fn current_camera(&self) -> EditorCamera {
        scene_camera(&self.rt).unwrap_or(self.camera)
    }

    /// 进入 Play 时启动场景脚本；加载阶段不再自动启动。
    fn start_play(&mut self) {
        if self.rt.is_playing() || self.play_failed {
            return;
        }
        // 新一局：清空上一局的触发重叠记忆，避免快照恢复后产生虚假 exit。
        self.phys_state.clear();
        // 新一局：场景时间归零（水面动画从 t=0 起播）、自由相机首帧重新同步主相机实体。
        self.play_time = 0.0;
        self.render.scene_time = 0.0;
        self.free_cam_ready = false;
        self.free_cam_frames = 0;
        match self.rt.play() {
            Ok(report) => {
                // 稳定机器可读行 `[scripts] play started=… failed=…` 已由
                // SceneRuntime::play 统一发射（打包 smoke 抓取）；这里只在
                // 显式开启 trace 时补一份含失败明细的人读诊断。
                if std::env::var_os("BECF_LEVEL_GAME_TRACE").is_some() {
                    eprintln!(
                        "[level-game-trace] play report scripts={} started={} skipped_disabled={} skipped_inactive={} failed={:?}",
                        report.scripts,
                        report.started,
                        report.skipped_disabled,
                        report.skipped_inactive,
                        report.failed
                    );
                }
            }
            Err(e) => {
                self.play_failed = true;
                eprintln!("[level-game] play 失败：{e}");
                // play() 整体 Err（当前实现几乎不发生）：如实打一条失败原因，
                // 不伪造 started 计数。
                eprintln!("[script-failed] reason=\"play 返回错误：{e}\"");
            }
        }
    }

    /// 离开 Play / 回到编辑器：停止脚本并恢复运行时快照。
    fn stop_play(&mut self) {
        if self.rt.is_playing() {
            self.rt.stop();
        }
        self.phys_state.clear();
        self.play_failed = false;
        // 3D 资产线：离开 Play 时停音频、清动画实体状态（模板保留）。
        self.audio.stop();
        self.audio_started = false;
        self.audio_trace = 0;
        self.anim.clear_states();
        // 离开 Play：场景时间/自由相机状态复位（下次 Play 从 t=0 起）。
        self.play_time = 0.0;
        self.render.scene_time = 0.0;
        self.free_cam_ready = false;
        self.free_cam_frames = 0;
        // 编辑器 Edit 态的世界由 app.rs 的编辑器相机渲染；这边明确跳过，
        // 防止 `draw_world_3d` 在后续接缝里用场景相机再画一层。
        self.world_drawn_this_frame = true;
    }

    /// Play 已启动后：无脚本接管相机时，用内置自由相机驱动场景主相机实体。
    ///
    /// * 门控：`free_cam_allowed(game_view, 正交相机, 活跃脚本数, BECF_PLAY_CAM=0,
    ///   BECF_PLAY_CAM=1)`；默认仅在无活跃脚本时启用，`BECF_PLAY_CAM=1` 可在有脚本时
    ///   强制接管（正常 Play/运行模式下覆盖脚本侧/宿主已有相机路径）；
    /// * 首帧从主相机实体的**世界变换**同步（`world_transform` 的世界 pos/yaw +
    ///   `CameraComp.pitch`，与 `active_scene_camera`/`CameraView::from_entity` 同一数据源）；
    ///   之后每帧 `PlayCam::update` 吃输入，把世界 `eye/yaw/pitch` 写回实体——
    ///   `current_camera()` / 音频 / 水面相机参数自动跟随；
    /// * **带父级的主相机**：写回时用直接父级世界变换把世界 pos/yaw 逆换算成局部
    ///   （`play_cam::local_pose_from_world`，与 `EntityWorld::world_transform` /
    ///   `SceneRuntime::world_to_local` 同公式），父级 yaw/scale 不被重复叠加；
    ///   每帧输入前先按当前父链同步世界姿态，父级移动/旋转时相机保持局部偏移、跟随父级；
    /// * 视角操作口径同编辑器 Scene 导航（见 `play_cam` 模块头注释）；
    /// * `BECF_PLAY_CAM_LOG=1` 时打 `[play-cam] f=… eye=… yaw=… pitch=…` 诊断行。
    fn update_free_camera(&mut self, ctx: &FrameCtx, game_view: bool) {
        let env_disabled = env_off("BECF_PLAY_CAM");
        let env_force = env_force_on("BECF_PLAY_CAM");
        if !free_cam_allowed(
            game_view,
            scene_ortho_half_h(&self.rt).is_some(),
            self.rt.live_script_count(),
            env_disabled,
            env_force,
        ) {
            self.free_cam_ready = false;
            return;
        }
        // 解析活动主相机实体（选择规则与 active_scene_camera 一致）。
        let (cam_id, cam_idx, parent_id) = {
            let world = &self.rt.model.world;
            let Some(view) = active_scene_camera(world) else {
                self.free_cam_ready = false;
                return;
            };
            let parent = world.get(view.entity).and_then(|e| e.parent);
            (view.entity, view.index, parent)
        };
        // 直接父级的世界变换（整链累积）。父链损坏（父实体缺失/层级过深）时不把世界
        // 坐标误写进子级局部，复位 ready，等下一帧父链恢复后重新同步。
        let parent_world = match parent_id {
            Some(p) => match self.rt.world_transform(p) {
                Some(pw) => Some(pw),
                None => {
                    self.free_cam_ready = false;
                    return;
                }
            },
            None => None,
        };
        if !self.free_cam_ready {
            // 首帧：world_transform 已含父链（根实体即局部值）；pitch 是相机组件上的
            // 局部俯仰，父级只绕 Y，不影响 pitch。
            let sync = {
                let world = &self.rt.model.world;
                let Some(e) = world.get(cam_id) else {
                    return;
                };
                let (wpos, wyaw, _) = world
                    .world_transform(cam_id)
                    .unwrap_or((e.transform.pos, e.transform.yaw, e.transform.scale));
                let pitch = e.cameras.get(cam_idx).map_or(0.0, |c| c.pitch);
                (wpos, wyaw, pitch)
            };
            self.free_cam = crate::play_cam::PlayCam::new(sync.0, sync.1, sync.2);
            self.free_cam_ready = true;
        } else if parent_id.is_some() {
            // 带父级：脚本/物理可能在本帧之前移动了父级。按当前父链把世界位姿同步进
            // PlayCam（保留速度阻尼），使相机维持局部偏移、跟随父级移动/旋转，再吃输入。
            let sync = {
                let world = &self.rt.model.world;
                let pitch = world
                    .get(cam_id)
                    .and_then(|e| e.cameras.get(cam_idx))
                    .map_or(0.0, |c| c.pitch);
                world
                    .world_transform(cam_id)
                    .map(|(p, y, _)| (p, y, pitch))
            };
            if let Some((wpos, wyaw, pitch)) = sync {
                self.free_cam.sync_world_pose(wpos, wyaw, pitch);
            }
        }
        // 正式包（Host）：play.rs 已锁定并隐藏光标，`mouse_delta` 来自原始设备位移，
        // 鼠标动即转视角；编辑器 Game 视图（未抓取光标时）沿用"按住右键转视角"约定。
        let allow_look = ctx.world_source == crate::game::WorldSource::Host
            || ctx.input.mouse_down[1];
        let dt = if ctx.dt.is_finite() && ctx.dt > 0.0 {
            ctx.dt
        } else {
            0.0
        };
        let changed = self.free_cam.update(dt, ctx.input, allow_look);
        let cam = self.free_cam;
        if let Some(e) = self.rt.model.world.get_mut(cam_id) {
            if let Some(pw) = parent_world {
                // 世界空间积分结果逆变换回父级局部，父级 yaw/scale 不被重复叠加。
                let (local_pos, local_yaw) =
                    crate::play_cam::local_pose_from_world(pw, cam.eye, cam.yaw);
                e.transform.pos = local_pos;
                e.transform.yaw = local_yaw;
            } else {
                e.transform.pos = cam.eye;
                e.transform.yaw = cam.yaw;
            }
            if let Some(c) = e.cameras.get_mut(cam_idx) {
                c.pitch = crate::entity::CameraComp::clamp_pitch(cam.pitch);
            }
        }
        self.free_cam_frames += 1;
        if std::env::var_os("BECF_PLAY_CAM_LOG").is_some()
            && (changed || self.free_cam_frames == 1 || self.free_cam_frames % 60 == 0)
        {
            eprintln!(
                "[play-cam] f={} changed={} allow_look={} eye=({:.3},{:.3},{:.3}) yaw={:.5} pitch={:.5}",
                self.free_cam_frames,
                changed,
                allow_look,
                cam.eye[0],
                cam.eye[1],
                cam.eye[2],
                cam.yaw,
                cam.pitch
            );
        }
    }
}

fn read_main_scene(project: &Path) -> Option<String> {
    let text = std::fs::read_to_string(project.join("project.json")).ok()?;
    let j = becf_json::parse(&text).ok()?;
    j.get("main_scene")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| {
            j.get("scene")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
}

fn default_camera(rt: &SceneRuntime) -> EditorCamera {
    match scene_camera(rt) {
        Some(c) => c,
        None => EditorCamera::perspective(becf_core::math::Vec3::new(0.0, 3.0, 9.6), becf_core::math::Vec3::new(0.0, 2.0, 0.0), becf_core::math::Vec3::new(0.0, 1.0, 0.0), 55f32.to_radians()),
    }
}

fn scene_camera(rt: &SceneRuntime) -> Option<EditorCamera> {
    let v = active_scene_camera(&rt.model.world)?;
    Some(EditorCamera::perspective(becf_core::math::Vec3::new(v.eye[0], v.eye[1], v.eye[2]), becf_core::math::Vec3::new(v.target[0], v.target[1], v.target[2]), becf_core::math::Vec3::new(0.0, 1.0, 0.0), v.fov_y))
}

/// 2D：主相机是正交时返回正交半高（世界单位）。
fn scene_ortho_half_h(rt: &SceneRuntime) -> Option<f32> {
    let w = &rt.model.world;
    let v = active_scene_camera(w)?;
    let c = w.get(v.entity)?.cameras.get(v.index)?;
    (c.projection == 1).then(|| c.ortho_size.max(0.01))
}

/// 从游戏视口矩形算宽高比；宽或高非正时退化为 1.0（相机横向半宽=半高）。
fn viewport_aspect(rect: Rect) -> f32 {
    if rect.w > 0.0 && rect.h > 0.0 && rect.w.is_finite() && rect.h.is_finite() {
        rect.w / rect.h
    } else {
        1.0
    }
}

/// 本帧是否应把 LevelGame 世界画到游戏视口。
///
/// 2026-12-14（P0）：改由引擎帧首的显式枚举 [`crate::game::WorldSource`] 决定，
/// 不再用 `editor_view.is_some()` 反推"这帧是不是 Scene"。
/// `Game`（Play + Game 标签）与 `Host`（打包产物：没有编辑器，整窗就是游戏视图）
/// 由 LevelGame 出图；`Preview`（Edit + Game）由编辑器渲染器"只画不跑"出图，
/// `Scene` 与 LevelGame 无关。
fn draws_game_world(src: crate::game::WorldSource) -> bool {
    matches!(
        src,
        crate::game::WorldSource::Game | crate::game::WorldSource::Host
    )
}

/// `BECF_*` 开关关断判定（`0/off/false/no` 视为关）——与 `editor_render::env_off` 同口径。
fn env_off(name: &str) -> bool {
    std::env::var(name)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "off" | "false" | "no"
            )
        })
        .unwrap_or(false)
}

/// `BECF_PLAY_CAM=1/on/true/yes` 显式强制启用（有脚本也接管）；与 [`env_off`] 同口径。
fn env_force_on(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .as_deref()
        .map_or(false, parse_force_flag)
}

/// 强制开关值解析（纯函数，便于单测）：`1/on/true/yes`（大小写/首尾空白不敏感）为真。
fn parse_force_flag(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "on" | "true" | "yes"
    )
}

/// 内置自由相机启用判定（纯函数，便于单测）。
///
/// 2026-12-16 晚：正式版 `E:\海岸\真实水面.exe` 双击后视角完全不能动——`ocean.bscene`
/// 没有任何脚本（`[scripts] play started=0`），`play.rs` 累计的 `mouse_delta`/键集没有
/// 消费者，相机恒停在 `Main Camera` 实体的静态位姿。约定：**只有"没有脚本接管相机"
/// 且非 2D 正交相机（正交相机由 `camera2d` 跟随/边界驱动）时**，内置自由相机才生效；
/// 有脚本（如 `main.bscene` 的 `cruise.becf` 每帧 `set_component("Main Camera", …)`）
/// 时脚本全权接管，内置控制器让位。`BECF_PLAY_CAM=0` 可显式关（对比取证用）。
///
/// 2026-12-16 第二轮（round5）：`BECF_PLAY_CAM=1` 强制启用——正常 Play/运行模式下即使
/// `live_script_count()>0`（脚本侧/宿主已启用内置相机或已有相机路径），也强制走自由相机
/// 写回。结构性门控（非 Game 视图、2D 正交、显式 `=0` 关闭）仍然优先，不被 force 覆盖。
fn free_cam_allowed(
    game_view: bool,
    ortho: bool,
    live_scripts: usize,
    env_disabled: bool,
    env_force: bool,
) -> bool {
    if !game_view || ortho || env_disabled {
        return false;
    }
    if env_force {
        return true;
    }
    live_scripts == 0
}

impl Game for LevelGame {
    fn title(&self) -> &str {
        &self.title
    }

    fn scene_name(&self) -> String {
        self.title.clone()
    }

    fn supports_3d(&self) -> bool {
        true
    }

    fn update(&mut self, ctx: &mut FrameCtx) {
        if !self.started {
            return;
        }

        // 编辑器 Edit 态：Scene 是编辑器自己的视角，LevelGame 不得运行脚本，
        // 也不得用场景相机画世界（世界由 app.rs 的 editor_view 绘制）。
        // 旧实现无条件 `rt.update` + `current_camera()`，导致编辑器一打开场景
        // 就被玩家脚本/相机跟随绑定，右键拖 Scene 时模型看起来在转。
        if ctx.editor || !ctx.playing {
            self.stop_play();
            crate::script_input::clear();
            self.world_drawn_this_frame = true;
            return;
        }

        // Play 第一帧才启动脚本；load() 只建立世界。
        self.start_play();
        if !self.rt.is_playing() {
            crate::script_input::clear();
            self.world_drawn_this_frame = true;
            return;
        }

        // ── 场景时间（水面波纹/焦散/泡沫动画的时间基准，2026-12-16 晚修）──
        // 之前这里从不写 `render.scene_time`（全仓只有 app.rs 的编辑器 Scene 写），
        // 正式包宿主传给 `try_gpu_scene` 的 `scene_time` 恒为 0 →
        // `ocean_params` 的 `p.time = env_num("BECF_OCEAN_TIME", time)` = 0 →
        // 用户实测"海浪不会动"。现在按 Play 时钟推进（进入/离开 Play 归零），
        // `BECF_OCEAN_TIME` / `BECF_WATER_TIME` 仍只在显式设置时固定 t（复现证据用）。
        let pdt = if ctx.dt.is_finite() && ctx.dt > 0.0 {
            ctx.dt
        } else {
            0.0
        };
        self.play_time += pdt;
        self.render.scene_time = self.play_time;

        // 只有 Game 视图消费游戏输入。Play + Scene 标签下鼠标/键盘属于编辑器
        // Scene 导航，不能传给玩家脚本，否则 Scene 里移动鼠标会带动游戏角色视角。
        let game_view = draws_game_world(ctx.world_source);
        let rect = ctx.rect;
        self.rt.set_ui_viewport(rect);
        if game_view {
            crate::script_input::set(ctx.input);
            let pressed = ctx.input.mouse_pressed[0];
            self.rt.ui_pointer_input(
                [ctx.input.mouse.x, ctx.input.mouse.y],
                ctx.input.mouse_down[0],
                pressed,
            );
        } else {
            // 清空脚本输入快照；同时把 UI 指针移出，避免 Scene 里点击误触 HUD。
            crate::script_input::clear();
            self.rt.ui_pointer_input([-1.0, -1.0], false, false);
        }
        let profile = std::env::var_os("BECF_FRAME_PROFILE").is_some();
        let t_scripts = Instant::now();
        self.rt.refresh_ui();
        let trace = std::env::var_os("BECF_LEVEL_GAME_TRACE").is_some();
        let rc = self.rt.update(ctx.dt);
        let script_ms = t_scripts.elapsed().as_secs_f32() * 1000.0;
        if let Err(e) = &rc {
            eprintln!("[level-game] 脚本帧失败：{e}");
        }
        // 2D 物理最小集：脚本帧之后推进（重力/阻尼/分轴解算，grounded 写回实体）。
        // 不改动冻结的 scene_runtime.rs；BECF_PHYS2D_LOG=1 时每 60 帧输出一行，
        // 触发区进入/离开事件经跨帧 phys_state 做边沿差分（脚本派发本轮未接）。
        let t_phys = Instant::now();
        let (_phys_stats, trigger_events) = crate::physics2d::step_world_logged_tracked(
            &mut self.rt.model.world,
            ctx.dt,
            &mut self.phys_state,
        );
        // 触发区边沿 → 动态体脚本收件箱（脚本在 update 里经 get_component 读取）。
        // 物理在脚本帧之后推进，因此事件最早在下一帧 update 被脚本消费（1 帧延迟）。
        self.rt
            .api
            .push_trigger_events(&self.rt.model.world, &trigger_events);
        let phys_ms = t_phys.elapsed().as_secs_f32() * 1000.0;
        // 2D 相机跟随/边界：物理之后、渲染之前，用当前游戏视口宽高比。
        // 视口尺寸拿不到（w/h<=0）时退化为 1.0（见 viewport_aspect）。
        let aspect = viewport_aspect(ctx.rect);
        crate::camera2d::update_camera_2d_aspect(
            &mut self.rt.model.world,
            ctx.dt,
            aspect,
        );

        // ── 内置自由相机（2026-12-16 晚）：无脚本接管相机时的默认视角控制 ──
        // 数据通路与脚本 `set_component("Main Camera", "Transform", …)` 相同：
        // 把输入写回主相机实体的 `Transform.pos/yaw` + `CameraComp.pitch`。
        self.update_free_camera(ctx, game_view);

        // ── 3D 资产线（2026-12-16）：Animator/Animation 组件每帧推进 ──
        // 只加调用点，不重构 scene_runtime/editor_render。组件驱动的矩阵
        // 由 AnimatorDirector 持有；渲染器像素级接入归 3D 渲染线（见报告）。
        let cam_eye = {
            let c = self.current_camera();
            [c.eye.x, c.eye.y, c.eye.z]
        };
        self.anim
            .update_world(&mut self.rt.model.world, ctx.dt, &self.project);

        // 音频：编辑器 Game 视图（WorldSource::Game）由本宿主起播并让
        // AudioListener/声源跟随相机；独立 Host（play.rs）已有设备运行时，
        // 这里不重复 start_scene，避免双重发声。
        if game_view && ctx.world_source == crate::game::WorldSource::Game {
            if !self.audio_started {
                self.audio_started = true;
                let started = self
                    .audio
                    .start_scene(&self.rt.model.world, &self.project);
                match crate::audio::AudioEngine::new() {
                    Ok(dev) => {
                        let pushed = self.audio.push_to_device(&dev).unwrap_or(0);
                        eprintln!(
                            "[audio] editor-play start_scene started={started} pushed={pushed}"
                        );
                        self.audio_dev = Some(dev);
                    }
                    Err(e) => {
                        eprintln!(
                            "[audio] 编辑器 Play 无输出设备：{e}（离线混音/诊断日志仍可用）"
                        );
                    }
                }
            }
            self.audio
                .sync_from_world(&self.rt.model.world, Some(cam_eye));
            self.audio_trace += 1;
            if self.audio_trace <= 3 || self.audio_trace % 60 == 0 {
                for line in self.audio.diagnostics() {
                    eprintln!("[audio-runtime] f={} {line}", self.audio_trace);
                }
            }
        }

        if trace {
            self.trace_frames += 1;
            if self.trace_frames <= 3 || self.trace_frames % 30 == 0 {
                let cam = self.current_camera();
                let w = &self.rt.model.world;
                let player = w
                    .entities
                    .iter()
                    .find(|e| e.name == "Player")
                    .and_then(|e| w.get(e.id))
                    .map(|n| n.transform.pos);
                eprintln!(
                    "[level-game-trace] f={} dt={:.4} playing={} editor={} game_view={} rc={:?} calls={:?} rt_playing={} eye=({:.2},{:.2},{:.2}) target=({:.2},{:.2},{:.2}) player={:?}",
                    self.trace_frames,
                    ctx.dt,
                    ctx.playing,
                    ctx.editor,
                    game_view,
                    rc.as_ref().err().map(|e| e.as_str()),
                    rc.as_ref().ok(),
                    self.rt.is_playing(),
                    cam.eye.x,
                    cam.eye.y,
                    cam.eye.z,
                    cam.target.x,
                    cam.target.y,
                    cam.target.z,
                    player
                );
            }
        }

        // Game 视图才画游戏世界与 HUD；Play + Scene 由编辑器渲染自己的 Scene，
        // 不能用场景相机把游戏画面盖到编辑器视口上。
        self.world_drawn_this_frame = true;
        self.render.set_skin_playing(true);
        let t_world = Instant::now();
        if game_view {
            let camera = self.current_camera();
            let _ = self.render.draw_with_projection(
                ctx.fb,
                &self.rt.model.world,
                camera,
                ctx.rect,
                (0.05, 12000.0),
                scene_ortho_half_h(&self.rt),
            );
        }
        let world_ms = t_world.elapsed().as_secs_f32() * 1000.0;
        let t_ui = Instant::now();
        if game_view {
            self.rt.draw_ui(ctx.fb, ctx.font);
        }
        let ui_ms = t_ui.elapsed().as_secs_f32() * 1000.0;
        if profile {
            self.prof_frames += 1;
            if self.prof_frames <= 3 || self.prof_frames % 30 == 0 {
                eprintln!(
                    "[level-prof] f={} scripts={:.2} phys={:.2} world={:.2} ui={:.2} total={:.2} game_view={}",
                    self.prof_frames,
                    script_ms,
                    phys_ms,
                    world_ms,
                    ui_ms,
                    script_ms + phys_ms + world_ms + ui_ms,
                    game_view
                );
            }
        }
        crate::script_input::clear();
    }

    fn reset(&mut self) {
        self.stop_play();
        self.started = true;
    }

    /// Play 的 Game 相机（场景 Camera 实体 > 默认机位）。
    ///
    /// 明确不实现 `editor_camera()`：编辑器 Scene 相机由 `EditorCamController`
    /// 独立维护，绝不能从场景 Camera 反初始化，否则 Scene/Game 又会被绑在一起。
    fn game_camera(&mut self) -> Option<EditorCamera> {
        Some(self.current_camera())
    }

    /// 暴露场景世界给 play.rs 的每帧音频跟随/天空等宿主接缝。
    fn scene_world(&self) -> Option<&crate::entity::EntityWorld> {
        Some(&self.rt.model.world)
    }

    fn game_camera_source(&self) -> &'static str {
        "scene_camera"
    }

    /// 正式版宿主帧首预测：与 `EditorSceneRenderer::try_gpu_scene` 的接管条件同口径
    /// （透视相机 + GPU 通道未关 + 世界有 Mesh 实体，或挂了 Sky/Water/ProceduralMesh）。
    /// 此类帧由 GPU 场景通道（ocean / SceneGl）整帧出图（自带天空），play.rs 据此
    /// 跳过自己的天空 pass 并改走整帧纹理 swap 上屏。
    fn host_gpu_scene_frame(&self) -> bool {
        if !crate::scene_gpu::GpuSceneRenderer::enabled_by_env()
            || scene_ortho_half_h(&self.rt).is_some()
        {
            return false;
        }
        let w = &self.rt.model.world;
        crate::scene_gpu::world_has_fx(w)
            || w.entities
                .iter()
                .any(|e| e.active && e.visible && e.mesh.as_ref().map_or(false, |m| m.visible))
    }

    /// 上一帧 `draw_world_3d` 是否真的由 GPU 场景通道接管出图。
    fn gpu_scene_active(&self) -> bool {
        self.render.gpu_active
    }

    fn draw_world_3d(
        &mut self,
        fb: &mut Framebuffer,
        rect: Rect,
        camera: Option<&EditorCamera>,
    ) {
        if self.world_drawn_this_frame {
            return;
        }
        let cam = camera.copied().unwrap_or_else(|| self.current_camera());
        let _ = self.render.draw_with_projection(
            fb,
            &self.rt.model.world,
            cam,
            rect,
            (0.05, 12000.0),
            scene_ortho_half_h(&self.rt),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{draws_game_world, free_cam_allowed, parse_force_flag, viewport_aspect};
    use becf_core::math::Rect;
    use crate::game::WorldSource;

    #[test]
    fn editor_edit_never_draws_game_view() {
        // Edit + Scene：编辑器出图。
        assert!(!draws_game_world(WorldSource::Scene));
        // Edit + Game（Preview）：编辑器"只画不跑"，LevelGame 不参与。
        assert!(!draws_game_world(WorldSource::Preview));
        // 独立游戏（打包产物）：整窗就是游戏视图，LevelGame 必须自己出图。
        // 2D 收口（2026-12-14）：之前这里是 `!draws_game_world(Host)`，
        // 于是打包出的 2D 游戏只画天空、精灵一个不出（用户实测："窗口只剩天空"）。
        assert!(draws_game_world(WorldSource::Host));
    }

    #[test]
    fn play_scene_with_editor_camera_is_not_game_view() {
        assert!(!draws_game_world(WorldSource::Scene));
    }

    #[test]
    fn only_play_without_editor_camera_draws_game_view() {
        assert!(draws_game_world(WorldSource::Game));
    }

    #[test]
    fn world_source_semantics() {
        // Unity 语义表：HUD 只在 Game/Preview；模拟只在 Game。
        assert!(WorldSource::Game.draws_world_ui());
        assert!(WorldSource::Preview.draws_world_ui());
        assert!(!WorldSource::Scene.draws_world_ui());
        assert!(!WorldSource::Host.draws_world_ui());
        assert!(WorldSource::Game.steps_simulation());
        assert!(!WorldSource::Preview.steps_simulation());
        assert!(!WorldSource::Scene.steps_simulation());
        assert_eq!(WorldSource::Preview.as_str(), "preview");
    }

    #[test]
    fn viewport_aspect_from_rect() {
        // 16:9 视口。
        assert!((viewport_aspect(Rect::new(0.0, 0.0, 1600.0, 900.0)) - 16.0 / 9.0).abs() < 1e-6);
        // 零尺寸/负尺寸/非有限值拿不到 aspect 时退化为 1.0（正交半宽=半高）。
        assert_eq!(viewport_aspect(Rect::new(0.0, 0.0, 0.0, 900.0)), 1.0);
        assert_eq!(viewport_aspect(Rect::new(0.0, 0.0, 1600.0, 0.0)), 1.0);
        assert_eq!(viewport_aspect(Rect::new(0.0, 0.0, -1.0, 900.0)), 1.0);
        assert_eq!(viewport_aspect(Rect::new(0.0, 0.0, f32::NAN, 900.0)), 1.0);
    }

    #[test]
    fn free_cam_gate_semantics() {
        // 海岸正式包（Host + 无脚本 + 透视相机）→ 内置自由相机生效。
        assert!(free_cam_allowed(true, false, 0, false, false));
        // 场景有脚本（如 main.bscene 的 cruise.becf 驱动相机）→ 默认脚本接管，内置让位。
        assert!(!free_cam_allowed(true, false, 1, false, false));
        assert!(!free_cam_allowed(true, false, 3, false, false));
        // BECF_PLAY_CAM=1：有脚本也强制启用（正常 Play 下覆盖脚本/宿主已有相机路径）。
        assert!(free_cam_allowed(true, false, 1, false, true));
        assert!(free_cam_allowed(true, false, 9, false, true));
        // 显式关闭（=0）优先于强制；同一变量不会同时为 0/1，这里钉死优先级。
        assert!(!free_cam_allowed(true, false, 0, true, true));
        assert!(!free_cam_allowed(true, false, 2, true, true));
        // 2D 正交相机由 camera2d 跟随/边界驱动 → 即使强制也不抢。
        assert!(!free_cam_allowed(true, true, 0, false, false));
        assert!(!free_cam_allowed(true, true, 1, false, true));
        // 非游戏视图（Scene / Preview）不消费游戏输入，强制也不启用。
        assert!(!free_cam_allowed(false, false, 0, false, false));
        assert!(!free_cam_allowed(false, false, 1, false, true));
        // BECF_PLAY_CAM=0 显式关闭（对比取证用）。
        assert!(!free_cam_allowed(true, false, 0, true, false));
    }

    #[test]
    fn play_cam_force_env_value_parsing() {
        // 与 env_off 同口径：大小写/首尾空白不敏感。
        for v in ["1", "ON", "True", "yes", " 1 ", "\tYES\n"] {
            assert!(parse_force_flag(v), "应识别为强制开启：{v:?}");
        }
        // 0/off/false/no 与未知值都不算强制（未知值保持默认门控，不误开）。
        for v in ["0", "off", "false", "no", "2", "maybe", "", "  "] {
            assert!(!parse_force_flag(v), "不应识别为强制开启：{v:?}");
        }
    }
}
