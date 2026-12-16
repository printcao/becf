//! 应用外壳：winit 窗口 + softbuffer 呈现 + 帧循环。
//! 编辑器模式下渲染编辑器外壳，游戏模式下全屏渲染游戏。

use becf_core::framebuffer::{Framebuffer, PresentCtx};
use becf_core::math::{Rect, Vec2};
use becf_core::text::FontSet;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::PhysicalPosition;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::caps::RenderRuntimeStatus;
use crate::editor::{layout_with_sizes, Editor, LogLevel};
use crate::focus::AppMode;
use crate::capture::{CaptureConfig, CaptureSession};
use crate::game::{FrameCtx, Game};
use crate::hub::{Hub, HubOutcome};
use crate::pause::{draw_pause_overlay, draw_settlement_overlay};
use crate::input::{Input, Key};
use crate::theme::{self, BG_DEEP};
use crate::ui::UiState;

/// 帧内分段耗时累加器（`BECF_FRAME_SECTIONS=1` 时启用）。
///
/// 用法：帧首 [`FrameSecAcc::start`] 打点；每越过一个阶段边界调用
/// [`FrameSecAcc::tick`]，把「上一个 tick 到现在」的耗时计入刚结束的桶。
/// 各桶按顺序切分整帧，最后 [`FrameSecAcc::finish`] 汇总成 runlog 字段。
/// 默认关闭时所有方法都是一次 env 缓存判断 + 立即返回，热路径零分配。
#[derive(Default)]
struct FrameSecAcc {
    enabled: bool,
    last: Option<Instant>,
    input_ns: u64,
    update_ns: u64,
    scene_ns: u64,
    ui_ns: u64,
    present_ns: u64,
    misc_ns: u64,
}

/// 桶编号：与 [`crate::runlog::FrameSections`] 字段一一对应。
const SEC_INPUT: u8 = 0;
const SEC_UPDATE: u8 = 1;
const SEC_SCENE: u8 = 2;
const SEC_UI: u8 = 3;
const SEC_PRESENT: u8 = 4;
const SEC_MISC: u8 = 5;

impl FrameSecAcc {
    fn new() -> Self {
        Self {
            enabled: std::env::var_os("BECF_FRAME_SECTIONS").is_some(),
            ..Default::default()
        }
    }

    /// 帧首打点（不计时）。
    fn start(&mut self) {
        if self.enabled {
            self.last = Some(Instant::now());
        }
    }

    /// 结束上一段并把耗时计入 `bucket`。
    fn tick(&mut self, bucket: u8) {
        // 看门狗阶段映射：即使 BECF_FRAME_SECTIONS 关闭也要更新（不能放在 enabled 早退之后）。
        crate::stall::set_stage(match bucket {
            SEC_INPUT => "input",
            SEC_UPDATE => "update",
            SEC_SCENE => "scene",
            SEC_UI => "ui_text",
            SEC_PRESENT => "present",
            _ => "misc",
        });
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.last {
            let ns = now.duration_since(last).as_nanos() as u64;
            match bucket {
                SEC_INPUT => self.input_ns += ns,
                SEC_UPDATE => self.update_ns += ns,
                SEC_SCENE => self.scene_ns += ns,
                SEC_UI => self.ui_ns += ns,
                SEC_PRESENT => self.present_ns += ns,
                _ => self.misc_ns += ns,
            }
        }
        self.last = Some(now);
    }

    /// 汇总为 runlog 采样；同时附带本帧 quad/图集计数。
    fn finish(
        &self,
        quads: u64,
        glyphs: u64,
        atlas_cells: usize,
        atlas_baked: u64,
        fb_ui_quads: usize,
    ) -> crate::runlog::FrameSections {
        let ms = |ns: u64| ns as f32 / 1e6;
        crate::runlog::FrameSections {
            input_ms: ms(self.input_ns),
            update_ms: ms(self.update_ns),
            scene_ms: ms(self.scene_ns),
            ui_text_ms: ms(self.ui_ns),
            present_ms: ms(self.present_ns),
            misc_ms: ms(self.misc_ns),
            quads,
            glyphs,
            atlas_cells,
            atlas_baked,
            fb_ui_quads,
            // GPU 场景通道的细分耗时由 app 在 finish() 之后回填（见 frame()）。
            shadow_ms: 0.0,
            reflect_ms: 0.0,
            water_ms: 0.0,
            water_on: false,
            // previewr 复刻后端（OceanScene）的分段数字，同样由 app 回填。
            ocean_on: false,
            ocean_ms: 0.0,
            ocean_water_ms: 0.0,
            ocean_shadow_ms: 0.0,
            ocean_tris: 0,
            ocean_draws: 0,
            passes: 0,
        }
    }
}

pub struct AppConfig {
    pub title: String,
    pub width: f32,
    pub height: f32,
    pub start_in_editor: bool,
    /// 3D 光栅后端：`rust`（基准/回退）或 `cpp`（renderflow.dll）。
    pub render_backend: String,
    /// 3D 渲染超采样倍率（`--render-scale`，≥1.0）；与系统 DPI 无关，
    /// DPI 只来自 winit `scale_factor`（见 `sync_size` 与 `becf-core::dpi_layout`）。
    pub render_scale: f32,
    /// G16 抗锯齿档位（`off|msaa4|msaa8|ssaa2`，默认 `msaa4`）。
    /// mainstream 从 engine 配置 `render.aa`（布尔/枚举，config 已映射）注入；
    /// `run_impl` 再按 `--aa` / 环境变量 `BECF_AA` 集中覆盖。非法值启动即 fatal，
    /// 不允许 `unwrap_or_default` 静默回退（第20轮 A）。
    pub aa_mode: String,
    /// G 线诊断抓帧/转储配置（`--capture/--dump-scene/...`）；`None` 时热循环零开销。
    pub capture: Option<CaptureConfig>,
    /// 正式版（只发游戏）：禁止进入编辑器/项目中心，Esc/退出直接结束进程。
    /// 由 mainstream 依据包目录下的 `game.release` 标记置位；开发包恒为 false。
    pub release_only: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig {
            title: "becf — b引擎".into(),
            width: 1280.0,
            height: 760.0,
            start_in_editor: true,
            // 2026-12-09 M 线硬门禁：默认 gl；rust 仅允许 BECF_RENDER_BACKEND 显式诊断。
            render_backend: "gl".into(),
            render_scale: 1.0,
            aa_mode: "msaa4".into(),
            capture: None,
            release_only: false,
        }
    }
}

fn map_key(code: KeyCode) -> Option<Key> {
    Some(match code {
        KeyCode::KeyW => Key::W,
        KeyCode::KeyA => Key::A,
        KeyCode::KeyS => Key::S,
        KeyCode::KeyD => Key::D,
        KeyCode::KeyR => Key::R,
        KeyCode::KeyP => Key::P,
        KeyCode::KeyQ => Key::Q,
        KeyCode::KeyE => Key::E,
        KeyCode::KeyF => Key::F,
        KeyCode::Space => Key::Space,
        KeyCode::Enter => Key::Enter,
        KeyCode::Delete => Key::Delete,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Escape => Key::Escape,
        KeyCode::Tab => Key::Tab,
        KeyCode::ShiftLeft | KeyCode::ShiftRight => Key::Shift,
        KeyCode::ControlLeft | KeyCode::ControlRight => Key::Ctrl,
        KeyCode::ArrowUp => Key::Up,
        KeyCode::ArrowDown => Key::Down,
        KeyCode::ArrowLeft => Key::Left,
        KeyCode::ArrowRight => Key::Right,
        KeyCode::F1 => Key::F1,
        KeyCode::F2 => Key::F2,
        KeyCode::F5 => Key::F5,
        KeyCode::Digit1 => Key::Digit1,
        KeyCode::Digit2 => Key::Digit2,
        KeyCode::Digit3 => Key::Digit3,
        _ => Key::Other,
    })
}

/// 项目中心打开项目后，由宿主（mainstream）构造的游戏及其窗口尺寸/标题。
pub struct HubProjectGame {
    pub game: Box<dyn Game>,
    pub width: f32,
    pub height: f32,
    pub title: String,
}

/// 按项目路径与所选后端构造游戏；mainstream 依据 `project.json` 的 template 选 engine/sample。
pub type GameFactory =
    Box<dyn FnMut(&Path, &str) -> Result<HubProjectGame, String>>;

/// 物理窗口尺寸 → 编辑器/帧缓冲逻辑尺寸。
///
/// `render_scale` 是渲染超采样比例，不能当作系统 DPI；DPI 只来自 winit
/// `scale_factor()`。该纯函数用于在无法切换系统缩放时固定 150%/200% 映射测试。
pub fn editor_logical_size(
    physical_w: u32,
    physical_h: u32,
    dpi: f32,
    render_scale: f32,
) -> (usize, usize) {
    let rs = render_scale.max(1.0);
    let dpi = dpi.max(0.1);
    let width = (physical_w as f32 * rs / dpi)
        .round()
        .max(160.0) as usize;
    let height = (physical_h as f32 * rs / dpi)
        .round()
        .max(120.0) as usize;
    (width, height)
}

/// 开发模式事件注入动作。只允许通过 `App::window_event` 进入同一 winit 分发路径。
#[derive(Clone, Debug)]
enum DevInputAction {
    MoveLogical(f64, f64),
    /// 相对鼠标位移（逻辑像素）；用于右键视角/Alt 轨道的确定性转视角。
    MoveDelta(f64, f64),
    /// 鼠标键按下/抬起（0=左 1=右 2=中）。
    MouseButtonDown(u8),
    MouseButtonUp(u8),
    Wheel(f32),
    KeyDown(Key),
    KeyUp(Key),
    /// 模拟窗口失焦（验收"切窗口回来按键位图为空"）。
    FocusLost,
}

#[derive(Clone, Debug)]
struct DevInputStep {
    at_ms: u64,
    action: DevInputAction,
}

#[derive(Debug)]
struct DevInputScript {
    steps: Vec<DevInputStep>,
    next: usize,
    start: Option<Instant>,
}

impl DevInputScript {
    fn from_file(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("读取 BECF_DEV_INPUT_FILE 失败 {}: {e}", path.display()))?;
        let mut steps = Vec::new();
        for (line_no, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let at_ms = parts
                .next()
                .ok_or_else(|| format!("第 {} 行缺少时间", line_no + 1))?
                .parse::<u64>()
                .map_err(|e| format!("第 {} 行时间非法: {e}", line_no + 1))?;
            let action_name = parts.next().unwrap_or("");
            let action = match action_name {
                "move" => {
                    let x = parts
                        .next()
                        .ok_or_else(|| format!("第 {} 行缺少 x", line_no + 1))?
                        .parse::<f64>()
                        .map_err(|e| format!("第 {} 行 x 非法: {e}", line_no + 1))?;
                    let y = parts
                        .next()
                        .ok_or_else(|| format!("第 {} 行缺少 y", line_no + 1))?
                        .parse::<f64>()
                        .map_err(|e| format!("第 {} 行 y 非法: {e}", line_no + 1))?;
                    DevInputAction::MoveLogical(x, y)
                }
                "delta" => {
                    let x = parts
                        .next()
                        .ok_or_else(|| format!("第 {} 行缺少 dx", line_no + 1))?
                        .parse::<f64>()
                        .map_err(|e| format!("第 {} 行 dx 非法: {e}", line_no + 1))?;
                    let y = parts
                        .next()
                        .ok_or_else(|| format!("第 {} 行缺少 dy", line_no + 1))?
                        .parse::<f64>()
                        .map_err(|e| format!("第 {} 行 dy 非法: {e}", line_no + 1))?;
                    DevInputAction::MoveDelta(x, y)
                }
                "down" | "up" => {
                    // 可选按钮号：0=左（默认）1=右 2=中。
                    let btn = parts
                        .next()
                        .map(|s| s.parse::<u8>())
                        .transpose()
                        .map_err(|e| format!("第 {} 行按钮号非法: {e}", line_no + 1))?
                        .unwrap_or(0);
                    if action_name == "down" {
                        DevInputAction::MouseButtonDown(btn)
                    } else {
                        DevInputAction::MouseButtonUp(btn)
                    }
                }
                "wheel" => {
                    let delta = parts
                        .next()
                        .ok_or_else(|| format!("第 {} 行缺少 wheel delta", line_no + 1))?
                        .parse::<f32>()
                        .map_err(|e| format!("第 {} 行 wheel delta 非法: {e}", line_no + 1))?;
                    DevInputAction::Wheel(delta)
                }
                "focuslost" | "focus-lost" => DevInputAction::FocusLost,
                "keydown" | "keyup" => {
                    let key_name = parts
                        .next()
                        .ok_or_else(|| format!("第 {} 行缺少按键名", line_no + 1))?;
                    let key = match key_name.to_ascii_lowercase().as_str() {
                        "ctrl" | "control" => Key::Ctrl,
                        "shift" => Key::Shift,
                        "w" => Key::W,
                        "a" => Key::A,
                        "s" => Key::S,
                        "d" => Key::D,
                        "q" => Key::Q,
                        "e" => Key::E,
                        "f" => Key::F,
                        "r" => Key::R,
                        "p" => Key::P,
                        "z" => Key::Z,
                        "y" => Key::Y,
                        "delete" => Key::Delete,
                        "backspace" => Key::Backspace,
                        "escape" | "esc" => Key::Escape,
                        // 2026-12-14：抓帧验收需要跳跃（space）与方向键，
                        // 与 script_input::key_from_name 保持同一套键名。
                        "space" | " " => Key::Space,
                        "enter" | "return" => Key::Enter,
                        "tab" => Key::Tab,
                        "up" => Key::Up,
                        "down" => Key::Down,
                        "left" => Key::Left,
                        "right" => Key::Right,
                        "1" => Key::Digit1,
                        "2" => Key::Digit2,
                        "3" => Key::Digit3,
                        "f1" => Key::F1,
                        "f2" => Key::F2,
                        "f5" => Key::F5,
                        other => {
                            return Err(format!(
                                "第 {} 行未知按键 {other:?}",
                                line_no + 1
                            ))
                        }
                    };
                    if action_name == "keydown" {
                        DevInputAction::KeyDown(key)
                    } else {
                        DevInputAction::KeyUp(key)
                    }
                }
                other => {
                    return Err(format!(
                        "第 {} 行未知动作 {other:?}；只支持 move/down/up/wheel/keydown/keyup",
                        line_no + 1
                    ))
                }
            };
            steps.push(DevInputStep { at_ms, action });
        }
        if steps.is_empty() {
            return Err("BECF_DEV_INPUT_FILE 没有有效事件".into());
        }
        Ok(Self {
            steps,
            next: 0,
            start: None,
        })
    }

    fn due_actions(&mut self) -> Vec<DevInputAction> {
        self.due_actions_at_frame(0)
    }

    /// 投递到点的注入动作。
    ///
    /// `frame` = 当前帧序号（1 起）。`BECF_DEV_INPUT_FRAME_MODE=1` 时把步骤里的
    /// `at_ms` 当作**帧号**判定，用于离屏抓帧取证：帧耗时随首帧编译/GL 初始化抖动，
    /// 用墙钟毫秒会让"600ms 按键"落到不同的帧上，同一动作每次抓到的姿态都不一样。
    fn due_actions_at_frame(&mut self, frame: u64) -> Vec<DevInputAction> {
        let frame_mode = std::env::var("BECF_DEV_INPUT_FRAME_MODE")
            .map(|v| !(v == "0" || v.eq_ignore_ascii_case("false")))
            .unwrap_or(false);
        let clock = if frame_mode {
            frame
        } else {
            let start = *self.start.get_or_insert_with(Instant::now);
            start.elapsed().as_millis() as u64
        };
        let mut due = Vec::new();
        while self.next < self.steps.len() && self.steps[self.next].at_ms <= clock {
            due.push(self.steps[self.next].action.clone());
            self.next += 1;
        }
        due
    }
}

struct App {
    cfg: AppConfig,
    game: Box<dyn Game>,
    /// 项目中心；仅开发包无显式 `--game` 时由 mainstream 注入，打开项目后置 None。
    hub: Option<Hub>,
    /// 打开项目时的游戏构造工厂（按 template/backend）。
    game_factory: Option<GameFactory>,
    /// Hub 请求退出：下一帧结束后由事件循环退出。
    exit_requested: bool,
    /// 无人值守诊断：命令行 `--exit-after N`（或 `--exit-after=N`）跑满 N 帧后干净退出。
    /// 与 `BECF_MAX_FRAMES` 同口径；防止诊断/抓图窗口在桌面残留。
    exit_after_frames: Option<u64>,
    /// 窗口创建后是否等待首帧再 SW_RESTORE（避免被 winit 初始显示覆盖）。
    restore_pending: bool,
    window: Option<Arc<Window>>,
    #[cfg(not(target_os = "android"))]
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    // Android 无 softbuffer 后端；EGL 呈现由 play.rs/android_egl 负责。
    #[cfg(target_os = "android")]
    surface: Option<()>,
    fb: Framebuffer,
    font: FontSet,
    /// 文字四边形出口（`ui-text` 第 1 步）：覆盖率图集 + 批。跨帧保留，
    /// 图集烘焙结果与纹理 id 都靠它缓存。
    text_atlas: becf_gpu::text_atlas::TextAtlas,
    text_batch: becf_gpu::ui_batch::UiBatch,
    input: Input,
    ui_state: UiState,
    editor: Editor,
    /// Edit 态场景渲染器（引擎自己画 `EditorModel.world` 的模型 + 选中剪影）。
    edit_render: crate::editor_render::EditorSceneRenderer,
    /// C（2026-12-14）：可开关的渲染诊断（`BECF_RENDER_LOG=1` 或编辑器复选框）。
    render_diag: crate::render_diag::RenderDiag,
    /// A 取证（2026-12-14）：本帧待写的窗口 dump（帧号, 路径）；present 之后落盘。
    dump_pending: Option<(u64, std::path::PathBuf)>,
    mode: AppMode,
    last: Instant,
    time: f32,
    fps: f32,
    fps_acc: f32,
    fps_frames: u32,
    scale: f32,
    /// 最近一次已记录的物理窗口/DPI/帧缓冲尺寸，避免 Resized 事件刷屏。
    logged_window: Option<(u32, u32, f32, usize, usize)>,
    scratch: Vec<u32>,
    /// Android 方案2：present 前把 XRGB 合成帧转成 RGBA8 的复用缓冲（避免每帧分配）。
    present_rgba: Vec<u8>,
    stat_frames: u32,
    last_mouse: Option<Vec2>,
    /// G 线抓帧会话；仅在 `--capture` 启用时为 `Some`，默认 `None`（热循环仅一个 Option 判断）。
    capture: Option<CaptureSession>,
    /// `--capture-view both` 的视图队列：一次触发放一个视图，抓完队列才退进程。
    capture_views: Vec<crate::capture::CaptureView>,
    /// 切视图后先空转几帧再抓（Game 视图要等 `Game::update` 与相机稳定）。
    capture_settle: u64,
    /// G6.1 实验开关 `BECF_DIRECT_PRESENT=1`：交互帧跳过 CPU 回读，走可见窗
    /// resolve+HUD+SwapBuffers。默认关；`--capture` 由 framebuffer 强制关闭。
    direct_present_enabled: bool,
    /// 本会话是否已做过可见窗 attach 探测（只探一次，避免每帧刷屏/反复切上下文）。
    direct_probed: bool,
    /// 探测结果：attach 成功才允许 set_direct_present(true)，否则保持 CPU 回读。
    direct_available: bool,
    /// 刚打开项目时为 GPU 光栅初始化留的宽限帧数：Hub 是纯 CPU 2D，
    /// 打开项目当帧 fb.gpu 可能尚未建立，若立刻 probe 会误判 attach 失败并 fatal。
    direct_grace_frames: u32,
    /// 帧级呈现日志（`[fr]`）：默认**开**，release 正式包可用 `BECF_FRAME_LOG=0` 关。
    /// 用于定位闪烁/残影一类"只在呈现路径上出现"的故障，不能依赖调试开关才打。
    frame_log: bool,
    /// 递增帧号（仅用于日志/诊断，不参与游戏语义）。
    frame_no: u64,
    /// 上一帧实际走的呈现路径（"swap"/"softbuffer"/"offscreen"），用于 mode-switch 告警。
    present_mode: &'static str,
    /// 最近一次直显尝试的 attach / swap 结果（诊断用，失败原因同时单独打印）。
    last_attach_ok: bool,
    last_swap_ok: bool,
    /// 最近一次上传前的 overlay 尺寸与写入计数（上传成功后会清空，故须先快照）。
    last_overlay: (u32, u32, u64),
    /// 开发模式事件注入脚本路径；仅 BECF_DEV_INPUT_FILE 显式设置时启用。
    dev_input_path: Option<PathBuf>,
    dev_input: Option<DevInputScript>,
    /// Alt 修饰键状态（winit ModifiersChanged 跟踪；编辑器 Alt+左键轨道用）。
    alt_down: bool,
    /// 上一帧编辑器是否处于 Play（Game 相机进入/停止快照边沿检测）。
    was_playing: bool,
    /// Play 态是否已抓住光标（隐藏 + `CursorGrabMode::Locked`）。
    ///
    /// 与编辑器的右键视角锁定是两套独立状态：本标志只由
    /// [`App::sync_play_cursor_grab`] 维护，Esc/失焦/退出 Play 统一恢复。
    play_grab: bool,
    /// 2D 收口（2026-12-14）：`WindowEvent::DroppedFile` 收集到的待导入路径。
    ///
    /// 拖放事件在 winit 里可能一次来多个（不同文件各一条），而导入会碰文件系统和
    /// 编辑器状态，统一在这一帧交给 `Editor::project_import_files` 处理一次，
    /// 避免事件回调里做重活、也避免一次拖 5 个文件打 5 次日志。
    dropped_files: Vec<std::path::PathBuf>,
    /// 上一帧分段耗时/计数（`BECF_FRAME_SECTIONS=1` 时由 frame() 填充，
    /// feed_runlog 写入 `[frame]` 行；默认 None，零日志变化）。
    last_sections: Option<crate::runlog::FrameSections>,
}

/// Windows：经启动器/后台 shell 拉起时，STARTUPINFO 可能让窗口以最小化占位
/// （位置 -32000,-32000、尺寸 160x28）出现，恢复后才是设计尺寸。创建后显式
/// SW_RESTORE + 置前台，并打印一次真实状态用于验收。非 Windows 为空操作。
#[cfg(windows)]
fn restore_and_foreground(w: &winit::window::Window) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = w.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win) = handle.as_raw() else {
        return;
    };
    let hwnd = win.hwnd.get() as *mut std::ffi::c_void;

    #[link(name = "user32")]
    extern "system" {
        fn ShowWindow(hwnd: *mut std::ffi::c_void, cmd_show: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut std::ffi::c_void) -> i32;
        fn IsIconic(hwnd: *mut std::ffi::c_void) -> i32;
        fn GetClientRect(hwnd: *mut std::ffi::c_void, rect: *mut WinRect) -> i32;
        fn GetWindowRect(hwnd: *mut std::ffi::c_void, rect: *mut WinRect) -> i32;
    }

    #[repr(C)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    unsafe {
        // SW_RESTORE=9：从最小化/最大化恢复到正常位置与尺寸。
        ShowWindow(hwnd, 9);
        SetForegroundWindow(hwnd);

        let mut client = WinRect { left: 0, top: 0, right: 0, bottom: 0 };
        let mut outer = WinRect { left: 0, top: 0, right: 0, bottom: 0 };
        GetClientRect(hwnd, &mut client as *mut _);
        GetWindowRect(hwnd, &mut outer as *mut _);
        eprintln!(
            "[window] restore+foreground iconic={} client={}x{} outer=({},{})-({},{})",
            IsIconic(hwnd),
            client.right - client.left,
            client.bottom - client.top,
            outer.left,
            outer.top,
            outer.right,
            outer.bottom
        );
    }
}

#[cfg(not(windows))]
fn restore_and_foreground(_w: &winit::window::Window) {}

/// 初始化阶段后端决策结果（M 线渲染硬门禁，红线 docs/port/红线-渲染后端.md）。
struct PresentationBackend {
    /// 生效的请求值（env 覆盖后的小写串；历史别名 gpu 保留原值）。
    requested: String,
    /// 实际激活的短标识：gl/vk/rust/cpp。
    active: String,
    /// 给编辑器日志/面板看的人类可读说明。
    note: String,
    /// 非预期回退原因；初始化成功路径恒为 None（失败直接 Err/fatal）。
    fallback_reason: Option<String>,
    /// 是否为显式 rust/cpp 离线诊断模式（不是交付形态）。
    diagnostic: bool,
}

/// 后端名分类（纯函数，便于单测）。
enum BackendKind {
    Gl,
    Vk,
    RustDiagnostic,
    CppDiagnostic,
}

/// 把生效后端名分类。`env_explicit` 表示该值是否来自 `BECF_RENDER_BACKEND`。
/// rust/cpp 只允许环境变量显式指定；配置文件里的 rust/cpp 不作为交付启动，
/// 需离线诊断时由用户显式设置环境变量。
fn classify_backend(want: &str, env_explicit: bool) -> Result<BackendKind, String> {
    match want {
        // 空串（env 显式置空或配置为空）按默认 gl 处理；gpu 是 gl 的历史别名。
        "gl" | "gpu" | "" => Ok(BackendKind::Gl),
        "vk" => Ok(BackendKind::Vk),
        "rust" | "cpp" => {
            if env_explicit {
                if want == "rust" {
                    Ok(BackendKind::RustDiagnostic)
                } else {
                    Ok(BackendKind::CppDiagnostic)
                }
            } else {
                Err(format!(
                    "[render] fatal: 配置 render_backend={want:?} 不允许作为最终呈现；\
                     rust/cpp 仅允许通过环境变量 BECF_RENDER_BACKEND={want} 显式启动（离线诊断）"
                ))
            }
        }
        other => Err(format!(
            "[render] fatal: 未知 render_backend={other:?}（只认 gl|vk|gpu|rust|cpp；gpu 按 gl 解析）"
        )),
    }
}

/// G16 AA 档位集中解析（第20轮 A）。
///
/// 优先级（高→低）：`--aa` CLI > 环境变量 `BECF_AA` > engine 配置 `cfg.aa_mode`
/// （mainstream 已把 `render.aa` 布尔/枚举映射成规范字符串）> 内置默认 `msaa4`。
/// 环境变量覆盖配置，与既有 `BECF_RENDER_BACKEND` 的 env>config 惯例一致；
/// CLI 是单次启动的显式意图，优先级最高。
///
/// 任何非空但无法解析的值都返回 `Err`，由 `run_impl` 以非 0 退出；禁止
/// `unwrap_or_default` 静默回退。CLI 非法值已在
/// [`crate::capture::RenderCli::from_args`] 提前报错，这里是 env/config 的硬门禁。
pub(crate) fn resolve_aa_mode(
    cfg_aa: &str,
    env_aa: Option<&str>,
    cli_aa: Option<&str>,
) -> Result<(becf_gpu::AaMode, &'static str), String> {
    let (raw, source) = if let Some(v) = cli_aa {
        (v, "--aa")
    } else if let Some(v) = env_aa {
        (v, "BECF_AA")
    } else if !cfg_aa.trim().is_empty() {
        (cfg_aa, "engine.render.aa")
    } else {
        ("msaa4", "default")
    };
    let mode = becf_gpu::AaMode::parse(raw).ok_or_else(|| {
        format!(
            "[render] fatal: AA 档位 {raw:?}（来源 {source}）非法；\
             只认 off|msaa4|msaa8|ssaa2（非法值不静默回退）"
        )
    })?;
    Ok((mode, source))
}

/// 解析并初始化最终呈现后端。任何失败都打印 `[render] fatal: <阶段> <原因>`
/// 并返回 Err；调用方必须让进程以非 0 退出，不得进入事件循环或出帧。
///
/// 规则（2026-12-09 用户硬约束）：
/// * 默认/显式 gl：只建 GL，失败即 fatal，不回退 rust；
/// * 显式 vk：只建 VK，失败即 fatal，不回退 gl/rust；
/// * 显式 rust/cpp（仅 env）：诊断模式，日志标 diagnostic-only，不是交付形态；
/// * 未知后端名：fatal。
fn init_presentation_backend(
    fb: &mut Framebuffer,
    cfg_backend: &str,
    aa: becf_gpu::AaMode,
    // 是否为离屏抓帧会话（`--capture`）。VK 目前仅支持该模式。
    capture_enabled: bool,
) -> Result<PresentationBackend, String> {
    let env_explicit = std::env::var("BECF_RENDER_BACKEND")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let want = env_explicit
        .clone()
        .unwrap_or_else(|| cfg_backend.trim().to_ascii_lowercase());
    let kind = classify_backend(&want, env_explicit.is_some())?;

    match kind {
        BackendKind::Gl => {
            // Android：在 Win32/WGL 建窗之前，先用 bridge 注入的 ANativeWindow
            // 在 becf-gpu 内建立 EGL 上下文并打印版本取证。
            // 注意：当前 GlFixedRaster 尚未复用该上下文（其建窗/像素格式/
            // wglCreateContext/proc 加载/swap 仍是 Win32 路径），因此下面的
            // create_raster_with_aa 仍会在“仅支持 Windows”处失败并按红线退出。
            // 本块只证明“becf-gpu 内 EGL 上下文可由引擎初始化”，不是游戏帧。
            #[cfg(target_os = "android")]
            {
                if let Some(anw) = crate::android_bridge::take_android_native_window() {
                    match becf_gpu::android_egl::init_current(anw, 1920, 1080) {
                        Ok(e) => eprintln!(
                            "[gpu-android] EGL 上下文就绪 surface={}x{} egl={} gl={} proc=eglGetProcAddress",
                            e.width,
                            e.height,
                            e.egl_version,
                            e.gl_version.as_deref().unwrap_or("?")
                        ),
                        Err(e) => eprintln!("[gpu-android] EGL 初始化失败: {e}"),
                    }
                } else {
                    eprintln!(
                        "[gpu-android] bridge 未注入 ANativeWindow，跳过 gpu EGL 预初始化"
                    );
                }
            }
            match becf_gpu::create_raster_with_aa(
                1920, 1080, Some("gl"), aa, 1.0,
            ) {
            Ok((r, _warn, aa_actual)) => {
                let active = r.kind().to_string();
                let name = r.name().to_string();
                fb.attach_gpu_raster(r);
                // GPU 在线：禁止 UV 段在 GPU 缺失时静默走 CPU（framebuffer 守卫）。
                fb.set_cpu_render_allowed(false);
                eprintln!(
                    "[render] backend={active} gpu={name} cpu_fallback=forbidden \
                     assert_no_cpu_fallback=ok"
                );
                // 第20轮 A：打印请求档与驱动实际协商结果；off 时 samples=0/ssaa=false，
                // 后续每帧 [fr] resolve_ssaa 由 framebuffer 委托同一光栅上报。
                eprintln!(
                    "[render] aa requested={} active={} samples={} depth_samples={} ssaa={} note={:?}",
                    aa.as_str(),
                    aa_actual.active.as_str(),
                    aa_actual.samples,
                    aa_actual.depth_samples,
                    aa_actual.ssaa,
                    aa_actual.note,
                );
                Ok(PresentationBackend {
                    requested: want,
                    active: active.clone(),
                    note: format!("{active}（{name}）"),
                    fallback_reason: None,
                    diagnostic: false,
                })
            }
            Err(e) => {
                let msg = format!(
                    "[render] fatal: gl 初始化失败: {e}（默认后端 gl 失败，禁止静默回退 CPU；\
                     离线诊断请设置 BECF_RENDER_BACKEND=rust）"
                );
                Err(msg)
            }
            }
        },
        BackendKind::Vk => {
            // 第20轮 B（方案二，明确化）：vk_stream.rs 目前只有离屏 copy/map 回读
            // （end_frame(pixels)→record_and_read），没有 WSI surface/swapchain/
            // queue_present，也没有 bind_visible_hwnd/直显/HUD overlay 实现。
            // 交互窗口（非 `--capture`）在此**启动即 fatal**，不进入事件循环、
            // 不静默回退 gl；`--capture` 离屏抓帧是当前唯一支持的 VK 用途。
            if !capture_enabled {
                return Err(
                    "[render] fatal: VK 后端当前仅支持离屏抓帧（--capture <png>），\
                     交互直显（WSI surface/swapchain/queue_present/HUD overlay）未实现；\
                     交互启动请使用默认 gl，或加 --capture 走离屏回读。"
                        .to_string(),
                );
            }
            eprintln!(
                "[render] WARNING: VK 仅支持离屏抓帧（--capture）；交互直显未实现，\
                 本会话不会把画面呈现到窗口。"
            );
            match becf_gpu::create_raster_with_aa(
                1920, 1080, Some("vk"), aa, 1.0,
            ) {
                Ok((r, _warn, aa_actual)) => {
                    let active = r.kind().to_string();
                    let name = r.name().to_string();
                    fb.attach_gpu_raster(r);
                    fb.set_cpu_render_allowed(false);
                    eprintln!(
                        "[render] backend={active} gpu={name} cpu_fallback=forbidden \
                         assert_no_cpu_fallback=ok"
                    );
                    eprintln!(
                        "[render] aa requested={} active={} samples={} depth_samples={} ssaa={} note={:?}",
                        aa.as_str(),
                        aa_actual.active.as_str(),
                        aa_actual.samples,
                        aa_actual.depth_samples,
                        aa_actual.ssaa,
                        aa_actual.note,
                    );
                    Ok(PresentationBackend {
                        requested: want,
                        active: active.clone(),
                        note: format!("{active}（{name}，仅离屏抓帧）"),
                        fallback_reason: None,
                        diagnostic: false,
                    })
                }
                Err(e) => {
                    let msg = format!(
                        "[render] fatal: vk 初始化失败: {e}（显式 vk 不回退 gl/rust；\
                         离线诊断请设置 BECF_RENDER_BACKEND=rust）"
                    );
                    Err(msg)
                }
            }
        }
        BackendKind::RustDiagnostic => {
            // 显式诊断：保留 CPU 光栅（cpu_render_allowed 默认 true），不挂 GPU。
            eprintln!(
                "[render] backend=rust(diagnostic-only) gpu=none \
                 cpu_fallback=explicit-diagnostic assert_no_cpu_fallback=ok"
            );
            eprintln!(
                "[render] WARNING: CPU 软件光栅仅用于离线对照/诊断，不是交付形态；\
                 正式交付必须使用 gl/vk。"
            );
            Ok(PresentationBackend {
                requested: want,
                active: "rust".to_string(),
                note: "rust（diagnostic-only：CPU 软件光栅，仅离线对照，不是交付形态）".to_string(),
                fallback_reason: None,
                diagnostic: true,
            })
        }
        BackendKind::CppDiagnostic => {
            let cands = becf_core::raster_ext::default_candidates();
            let refs: Vec<&str> = cands.iter().map(|s| s.as_str()).collect();
            match becf_core::raster_ext::ExtRaster::load(&refs) {
                Ok(api) => {
                    let version = api.version;
                    let path = api.path.clone();
                    fb.attach_external_raster(api);
                    eprintln!(
                        "[render] backend=cpp(diagnostic-only) gpu=none \
                         cpu_fallback=explicit-diagnostic assert_no_cpu_fallback=ok"
                    );
                    eprintln!(
                        "[render] WARNING: C++ 外部光栅仅用于离线对照/诊断，不是交付形态；\
                         正式交付必须使用 gl/vk。"
                    );
                    Ok(PresentationBackend {
                        requested: want,
                        active: "cpp".to_string(),
                        note: format!(
                            "cpp（{path} v{version}，diagnostic-only：外部软件光栅仅离线对照，不是交付形态）"
                        ),
                        fallback_reason: None,
                        diagnostic: true,
                    })
                }
                Err(e) => {
                    let msg = format!(
                        "[render] fatal: cpp 初始化失败: {e}（显式 cpp 诊断后端加载失败，不静默回退 CPU）"
                    );
                    Err(msg)
                }
            }
        }
    }
}

impl App {
    fn new(
        game: Box<dyn Game>,
        cfg: AppConfig,
        hub: Option<Hub>,
        game_factory: Option<GameFactory>,
    ) -> Result<Self, String> {
        let font = FontSet::load_system();
        let mut editor = Editor::with_project_config();
        editor.log("00:00", LogLevel::Info, "becf 引擎启动");
        editor.log(
            "00:00",
            LogLevel::Ok,
            &format!("字体 {} 已加载", if font.is_ok() { font.name.as_str() } else { "缺失" }),
        );

        // 光栅后端（2026-12-09 M 线硬门禁，红线 docs/port/红线-渲染后端.md）：
        // * 可呈现后端只有 gl/vk；默认 gl（历史别名 gpu 按 gl 解析）。
        // * 显式 vk 失败即 fatal，不回退 gl/rust；默认 gl 失败同样 fatal。
        // * rust/cpp 仅在 BECF_RENDER_BACKEND 显式指定时作离线诊断，日志标 diagnostic-only。
        // * 未知后端名 fatal。任何路径都不再静默落到 CPU 出最终帧。
        // 注意：不再用 `BECF_RENDER_PICK` 环境变量强塞，pick 显式传给 create_raster_with。
        let mut fb = Framebuffer::new(1280, 720);
        // run_impl 已集中校验并规范化 aa_mode；这里是防御性二次解析，非法即 fatal。
        let aa = becf_gpu::AaMode::parse(&cfg.aa_mode).ok_or_else(|| {
            format!(
                "[render] fatal: aa_mode={:?} 非法（只认 off|msaa4|msaa8|ssaa2）；禁止静默回退",
                cfg.aa_mode
            )
        })?;
        // 仅 `--capture` 启用时才算离屏抓帧会话（mainstream 无条件 Some(capture)，
        // 但 enabled 默认 false，不能用 is_some 判定）。
        let capture_enabled = cfg.capture.as_ref().map_or(false, |c| c.enabled);
        let backend = match init_presentation_backend(
            &mut fb,
            &cfg.render_backend,
            aa,
            capture_enabled,
        ) {
            Ok(b) => b,
            Err(fatal) => {
                // 统一在此打印一行干净的 fatal；mainstream 还会再带前缀打印一次返回错误。
                eprintln!("{fatal}");
                return Err(fatal);
            }
        };
        editor.log(
            "00:00",
            if backend.diagnostic {
                LogLevel::Warn
            } else {
                LogLevel::Info
            },
            &format!("光栅后端：{}", backend.note),
        );

        // fallback 语义改为“是否发生非预期回退”：初始化失败即 fatal，成功路径为 false；
        // 仅运行时 vk→gl 等 GPU 间热切换会置 true（见 handle_gpu_fatal）。
        let fallback = backend.fallback_reason.is_some();
        editor.runtime = RenderRuntimeStatus {
            // requested 取生效值（含 BECF_RENDER_BACKEND 覆盖），便于面板/日志对照。
            requested_backend: backend.requested.clone(),
            active_backend: backend.active.clone(),
            fallback,
            fallback_reason: backend.fallback_reason.clone(),
            csm_active: false,
            csm_note: "GPU 场景管线待接入".to_string(),
            stats_overlay: std::env::var_os("BECF_RENDER_STATS").is_some(),
        };

        // 仅真正需要逐帧抓图（--capture）时才建会话；dump 走 run() 里的一次性会话，
        // 不传任何诊断参数时这里是 None，帧循环只多一个 Option 分支。
        let capture = cfg
            .capture
            .clone()
            .filter(|c| c.enabled)
            .map(CaptureSession::new);
        // `--capture-view`：默认只抓 scene；`both` 展开成 scene → game 两次落盘。
        // 起始视图是 game 时，进入帧循环前就把视口标签切过去。
        let capture_views = cfg
            .capture
            .as_ref()
            .filter(|c| c.enabled)
            .map(|c| c.view.queue())
            .unwrap_or_default();
        // 抓帧看门狗（第二轮堆进程事故的兜底）：抓帧是离屏一次性会话，
        // 若被卡住（着色器编译失败/驱动等待）就不会走到 write_capture 的“出帧即退”，
        // 进程会常驻吃提交内存。这里起一个守护线程，超时直接退出（exit code 3），
        // 保证单次抓帧绝不长期驻留。`--capture-hold` 显式保留进程时不起看门狗。
        if capture.is_some() && !std::env::args().any(|a| a == "--capture-hold") {
            let timeout_s = std::env::args()
                .position(|a| a == "--capture-timeout")
                .and_then(|i| std::env::args().nth(i + 1))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(90);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(timeout_s));
                eprintln!(
                    "[capture] 看门狗超时 {timeout_s}s 仍未出帧，强制退出（--capture-timeout 可调）"
                );
                std::process::exit(3);
            });
        }
        let start_paused = std::env::var_os("BECF_START_PAUSED").is_some();
        // 最终出帧必须是 GPU：gl/vk 默认开直显（GPU 直接画到可见窗 + swap），
        // 不得把"CPU 回读 + softbuffer"当最终呈现路径。rust/cpp 是离线诊断后端，
        // 没有 swap 桥，只能关直显。项目中心 Hub 是纯 CPU 2D（不是游戏运行），
        // 由 update_hub 与帧内 `self.hub.is_none()` 条件单独排除。
        // `BECF_DIRECT_PRESENT=0` 仅供诊断，不是支持的发布路径。
        let direct_default = !matches!(backend.active.as_str(), "rust" | "cpp");
        let mut app = App {
            mode: if cfg.start_in_editor {
                AppMode::Editor
            } else if start_paused {
                AppMode::Paused
            } else {
                AppMode::Playing
            },
            cfg,
            game,
            window: None,
            surface: None,
            fb,
            font,
            text_atlas: becf_gpu::text_atlas::TextAtlas::new(),
            text_batch: becf_gpu::ui_batch::UiBatch::new(),
            input: Input::new(),
            ui_state: UiState::new(),
            editor,
            edit_render: crate::editor_render::EditorSceneRenderer::new(),
            render_diag: {
                let mut d = crate::render_diag::RenderDiag::new();
                if let Some(root) = std::env::var_os("BECF_PROJECT_ROOT") {
                    d.set_logs_dir(std::path::PathBuf::from(root).join("logs"));
                }
                d
            },
            dump_pending: None,
            last: Instant::now(),
            time: 0.0,
            fps: 60.0,
            fps_acc: 0.0,
            fps_frames: 0,
            scale: 1.0,
            logged_window: None,
            scratch: Vec::new(),
            present_rgba: Vec::new(),
            stat_frames: 0,
            last_mouse: None,
            capture,
            capture_views,
            capture_settle: 0,
            direct_present_enabled: {
                let env_on = std::env::var("BECF_DIRECT_PRESENT")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(direct_default);
                // Android 无 Win32 可见 HWND：Win32 直显 attach 探测（probe_direct_attach）
                // 会因 visible_hwnd_and_size()=None 而致命退出。EGL surface/context 已由
                // android_egl 单例持有，故关闭该 Win32 直显开关；帧末走 GPU 渲染+回读合成，
                // 再由 present() 的 EGL swap 上屏。3D 仍由 GL 光栅绘制（非 CPU 软光栅）。
                // 后续可把 android EGL 接成零回读直显（visible_hwnd_and_size 返 Android 句柄）。
                #[cfg(target_os = "android")]
                let env_on = false;
                env_on
            },
            direct_probed: false,
            direct_available: false,
            direct_grace_frames: 0,
            dev_input_path: std::env::var_os("BECF_DEV_INPUT_FILE").map(PathBuf::from),
            dev_input: None,
            alt_down: false,
            was_playing: false,
            play_grab: false,
            dropped_files: Vec::new(),
            last_sections: None,
            frame_log: std::env::var("BECF_FRAME_LOG")
                .map(|v| !(v == "0" || v.eq_ignore_ascii_case("false")))
                .unwrap_or(true),
            frame_no: 0,
            present_mode: "init",
            last_attach_ok: false,
            last_swap_ok: false,
            last_overlay: (0, 0, 0),
            hub,
            game_factory,
            exit_requested: false,
            exit_after_frames: Self::parse_exit_after_frames(),
            restore_pending: false,
        };
        // `--capture-view game`：进帧循环前就把视口标签切到 Game，
        // 否则第一张抓的会是 Scene（队列首项与视口标签必须一致）。
        if let Some(first) = app.capture_views.first().copied() {
            app.editor.set_viewport_tab(match first {
                crate::capture::CaptureView::Game => crate::editor::ViewportTab::Game,
                _ => crate::editor::ViewportTab::Scene,
            });
        }
        Ok(app)
    }

    #[cfg(not(target_os = "android"))]
    fn rebuild_surface(&mut self) -> Result<(), String> {
        let Some(window) = self.window.clone() else {
            return Ok(());
        };
        let ctx = softbuffer::Context::new(window.clone()).map_err(|e| e.to_string())?;
        let surface =
            softbuffer::Surface::new(&ctx, window.clone()).map_err(|e| e.to_string())?;
        // Context 必须存活，泄漏到静态里最简单（窗口生命周期与进程一致）
        std::mem::forget(ctx);
        self.surface = Some(surface);
        Ok(())
    }

    #[cfg(target_os = "android")]
    fn rebuild_surface(&mut self) -> Result<(), String> {
        // EGL surface 在 android_main / play.rs 中按 ANativeWindow 建立，不走 softbuffer。
        Ok(())
    }

    fn sync_size(&mut self) {
        let Some(w) = &self.window else { return };
        let size = w.inner_size();
        let scale = w.scale_factor() as f32;
        self.scale = scale.max(0.5);
        // dpi 只作日志口径（winit 真实 scale_factor），不参与渲染尺寸换算。
        let dpi = scale;
        // 超采样倍率（--render-scale）：framebuffer = 逻辑尺寸 × rs。
        // 呈现时 surface 仍为 physical 尺寸，由 swap/downsample 缩回窗口，
        // 因此 HUD 取主 FB 尺寸（world_fb）时随 rs 放大、屏上不缩小。
        // rs<1 或非法值一律按 1.0（不做降采样，避免"低分辨率冒充流畅"）。
        let rs = if self.cfg.render_scale.is_finite() && self.cfg.render_scale >= 1.0 {
            self.cfg.render_scale
        } else {
            1.0
        };
        let lw = ((size.width as f32 / self.scale) * rs).round().max(160.0) as usize;
        let lh = ((size.height as f32 / self.scale) * rs).round().max(120.0) as usize;
        self.fb.resize(lw, lh);
        #[cfg(not(target_os = "android"))]
        if let Some(s) = &mut self.surface {
            if let (Some(nw), Some(nh)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
                let _ = s.resize(nw, nh);
            }
        }

        let key = (size.width, size.height, dpi, self.fb.width, self.fb.height);
        if self.logged_window != Some(key) {
            eprintln!(
                "[window] physical={}x{} dpi={:.3} render_scale={:.2} framebuffer={}x{}",
                size.width,
                size.height,
                dpi,
                self.cfg.render_scale,
                self.fb.width,
                self.fb.height
            );
            // C18 高 DPI：这是 winit 真实 scale_factor 探测（非 --render-scale）。
            // 本机 100% 时 dpi=1.0；150/200% 需用户在 Windows 显示设置改缩放后真机验证。
            eprintln!(
                "[dpi-probe] scale_factor={:.3} physical={}x{} logical_fb={}x{} render_scale={:.2} \
                 (150%/200% 真机需用户改系统显示缩放；--render-scale 不代表 DPI)",
                dpi,
                size.width,
                size.height,
                self.fb.width,
                self.fb.height,
                self.cfg.render_scale
            );
            self.logged_window = Some(key);
        }
    }

    /// 帧末呈现上报：仅交互模式、窗口有效时调用 `Framebuffer::emit_present`。
    ///
    /// 当前 `pixels_on_gpu=false`（仍走 end_frame 回读 + CPU 合成 + softbuffer）。
    /// 本方法**不**调用 swap：在 framebuffer 暴露 gpu swap 桥、B 组 HUD 改道元素层、
    /// 以及跳过回读的直显帧模式齐备并真机验证前，不打印 `present=swapbuffers`。
    fn emit_frame_present(&mut self) {
        if self.capture.is_some() {
            return;
        }
        let Some(w) = self.window.as_ref() else {
            return;
        };
        let size = w.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let hwnd = {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let Ok(handle) = w.window_handle() else {
                return;
            };
            match handle.as_raw() {
                RawWindowHandle::Win32(win) => win.hwnd.get() as usize,
                _ => 0,
            }
        };
        self.fb
            .emit_present(hwnd, size.width, size.height, false);
    }

    /// 取当前 winit 主窗的 Win32 HWND 与物理尺寸；窗口无效/非 Win32 时 None。
    fn visible_hwnd_and_size(&self) -> Option<(usize, u32, u32)> {
        let w = self.window.as_ref()?;
        let size = w.inner_size();
        if size.width == 0 || size.height == 0 {
            return None;
        }
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = w.window_handle().ok()?;
        let hwnd = match handle.as_raw() {
            RawWindowHandle::Win32(win) => win.hwnd.get() as usize,
            _ => 0,
        };
        if hwnd == 0 {
            return None;
        }
        Some((hwnd, size.width, size.height))
    }

    /// 帧顶一次性探测：GL 能否把上下文绑到可见主窗。成功才允许跳过回读。
    fn probe_direct_attach(&mut self) -> bool {
        let present_log = std::env::var_os("BECF_PRESENT_LOG").is_some();
        let Some((hwnd, _, _)) = self.visible_hwnd_and_size() else {
            if present_log {
                eprintln!("[present] probe: 无可见 HWND（窗口未就绪/尺寸为 0）");
            }
            return false;
        };
        let mut ok = false;
        let Some(()) = self.fb.with_raster_mut(|r| {
            ok = r.attach_visible_hwnd(hwnd as *mut std::ffi::c_void);
            // attach 成功后让 begin() 整帧保持在可见 DC；否则绘制仍落隐藏窗，
            // 帧末 swap 可见后缓冲会是黑屏（C17 真机根因）。
            if ok {
                r.set_direct_render(true);
            }
        }) else {
            if present_log {
                eprintln!("[present] probe: 无 GPU raster（后端未初始化/非 GL）");
            }
            return false;
        };
        if present_log {
            eprintln!("[present] probe: hwnd={hwnd} attach={ok}");
        }
        ok
    }

    /// G6.1 直显帧尾：在 `set_direct_present(true)` 已跳过整帧回读的前提下，
    /// 绑定可见 HWND → resolve SSAA（`finish_frame_no_readback`）→ 叠加 HUD 元素层
    /// → `SwapBuffers`，并上报真实 CPU 计数。
    ///
    /// 返回 `true` 表示 swap 成功，调用方必须跳过 softbuffer/GDI 拷贝（避免同窗
    /// 两种呈现互相覆盖）。任何一步失败都关闭直显并返回 `false`，由调用方回退
    /// 既有 CPU 合成路径；失败帧因已跳过回读可能陈旧一帧（仅实验开关下发生）。
    ///
    /// HUD 元素生产者（A 组）尚未改道：当前 `take_hud_elements()` 通常为空，
    /// 本方法只打通“空 HUD 也能 resolve+swap”。非空元素的 RGBA 光栅化待 B/A。
    fn try_direct_present(&mut self) -> bool {
        if self.capture.is_some() {
            return false;
        }
        let Some((hwnd, cw, ch)) = self.visible_hwnd_and_size() else {
            return false;
        };

        // 先取出 HUD 元素，避免在 with_raster_mut 的可变借用期间再借 fb。
        let hud_elements = self.fb.take_hud_elements();
        if !hud_elements.is_empty() && std::env::var_os("BECF_PRESENT_LOG").is_some() {
            eprintln!(
                "[present] HUD 矢量元素 {} 个（元素层消费者尚未实现，本帧走 RGBA overlay）",
                hud_elements.len()
            );
        }
        // C18：HUD 透明离屏层 RGBA（只转换不清除；直显失败回退 CPU 时还要回贴）。
        let hud_overlay = self.fb.hud_overlay_rgba();
        let hud_overlay_writes = self.fb.hud_overlay_writes();
        // 上传成功后 overlay 会被清空，故此处先快照尺寸/写入数供 [fr] 日志使用。
        self.last_overlay = match &hud_overlay {
            Some((w, h, _)) => (*w, *h, hud_overlay_writes),
            None => (0, 0, hud_overlay_writes),
        };
        let (fb_w, fb_h) = (self.fb.width as f32, self.fb.height as f32);

        let mut attached = false;
        let mut swapped = false;
        let raster = self.fb.with_raster_mut(|r| {
            if !r.attach_visible_hwnd(hwnd as *mut std::ffi::c_void) {
                return;
            }
            attached = true;
            // 顺序：先把 SSAA FBO resolve 到默认 FB，再叠 HUD，最后 swap。
            // 若先画 HUD 再 resolve，blit 会覆盖 HUD。
            r.finish_frame_no_readback();
            // C18：HUD overlay 作为全屏纹理四边形在 resolve 之后、swap 之前上屏。
            if let Some((ow, oh, rgba)) = &hud_overlay {
                if r.upload_hud_layer(*ow, *oh, rgba) {
                    r.draw_hud_quad(0.0, 0.0, fb_w, fb_h, fb_w, fb_h);
                } else if std::env::var_os("BECF_PRESENT_LOG").is_some() {
                    eprintln!("[present] HUD overlay 上传失败 {}x{}", ow, oh);
                }
            }
            swapped = r.swap_present();
        });

        self.last_attach_ok = attached;
        self.last_swap_ok = swapped;
        let Some(()) = raster else {
            // 无 GPU raster（rust/cpp 后端）：关闭直显，回退 CPU。
            self.fb.set_direct_present(false);
            self.direct_available = false;
            return false;
        };

        if !attached || !swapped {
            self.fb.set_direct_present(false);
            // 通知 GL 下一帧 begin() 回到隐藏 DC，避免回退 CPU 时仍画在可见 DC。
            self.fb.with_raster_mut(|r| r.set_direct_render(false));
            self.direct_available = false;
            if std::env::var_os("BECF_PRESENT_LOG").is_some() {
                eprintln!(
                    "[present] direct=failed attached={attached} swapped={swapped}；\
                     本会话回退 CPU softbuffer（本帧可能陈旧）"
                );
            }
            return false;
        }

        self.fb.emit_present(hwnd, cw, ch, true);
        if std::env::var_os("BECF_PRESENT_LOG").is_some() {
            eprintln!(
                "[present] mode=swapbuffers direct=1 cpu_composed={} readback={} hud={} \
                 hud_overlay_raster={} cpu_offscreen={} gpu_readback_ms={:.2} cpu_raster_ms={:.2}",
                self.fb.cpu_composited_pixels(),
                self.fb.cpu_readback_pixels(),
                self.fb.hud_composited_pixels(),
                hud_overlay_writes,
                self.fb.cpu_offscreen_pixels(),
                self.fb.gpu_readback_ms(),
                self.fb.cpu_raster_ms()
            );
        }
        // 直显成功：overlay 已上传，清空（下一帧 clear 也会清）。
        self.fb.clear_hud_overlay();
        // G6.1 钩子：本帧若有人往 `fb.ui_batch()` 里灌了字体图集四边形，这里如实披露。
        // 消费者（逐 quad 上屏）尚未接线，故 quad 数只打印、不改变上屏路径。
        let uiq = self.fb.ui_batch_len();
        if uiq > 0 && std::env::var_os("BECF_PRESENT_LOG").is_some() {
            eprintln!(
                "[present] ui_batch quads={uiq}（字体图集逐 quad 消费者未接，本帧仍走 RGBA overlay）"
            );
        }
        true
    }

    fn present(&mut self) {
        // G6.1 直显接线点（C15，待 L 组 framebuffer 呈现钩子落地后启用）：
        // 1) 仅在非 capture 交互模式、且 GL 已 bind_visible_hwnd(可见 HWND) 时，
        //    由 framebuffer 暴露的呈现钩子调用 GpuRaster::swap_present()；
        //    成功则跳过下面的 softbuffer/GDI 拷贝并打印 `present=swapbuffers`。
        // 2) `--capture` 必须保持离屏回读：capture 会话在本函数之前已写 PNG/JSON，
        //    此路径不得 swap、不得改变 fb 内容。
        // 3) HUD 独立层：L 提供 HUD RGBA 缓冲 + 每帧 CPU 合成像素计数后，
        //    经 GpuRaster::upload_hud_layer/draw_hud_quad 以纹理四边形叠加；
        //    在那之前仍走整帧 CPU 合成，不得宣称"最终帧零 CPU 像素"。
        #[cfg(target_os = "android")]
        {
            // Android 无 softbuffer 后端；禁止 CPU 回读拷贝冒充 GPU 出图。
            // 帧末直接经 GPU raster 的 EGL swap 把默认 FB 交换到屏幕。
            use std::sync::atomic::{AtomicU64, Ordering};
            use std::time::Instant;
            static FRAMES: AtomicU64 = AtomicU64::new(0);
            static LAST_T: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

            crate::android_log::set_pass("present");
            let mut swapped = false;
            let mut draws = 0u64;
            let mut tris = 0u64;
            let mut blit_ok = false;
            // fb_nonblack：逻辑帧（=letterbox 后的 viewport 内容区）非黑比例，
            // 阈值 max(R,G,B)>24。full_nonblack：按实际 surface 黑边面积换算的
            // 整屏比例（黑边不计非黑）。
            let mut fb_nonblack = -1.0f64;
            let mut full_nonblack = -1.0f64;
            // 方案2：softbuffer 回读 + CPU 合成后的最终帧在 fb.pixels（XRGB8888，
            // 顶行在前），而 EGL 默认 FB 未被最终合成覆盖。这里转 RGBA8（alpha 强制
            // 255），由 raster 全屏上传 + 等比 letterbox，再 swap。几何仍由 GPU 绘制。
            let (fw, fh) = (self.fb.width as usize, self.fb.height as usize);
            if fw > 0 && fh > 0 && self.fb.pixels_valid() {
                self.present_rgba.clear();
                self.present_rgba.reserve(fw * fh * 4);
                let mut nb = 0usize;
                let mut samp = 0usize;
                for (i, &p) in self.fb.pixels.iter().enumerate() {
                    let r = ((p >> 16) & 0xFF) as u8;
                    let g = ((p >> 8) & 0xFF) as u8;
                    let b = (p & 0xFF) as u8;
                    self.present_rgba.push(r);
                    self.present_rgba.push(g);
                    self.present_rgba.push(b);
                    self.present_rgba.push(255);
                    // 每 2 个线性像素采样一次（棋盘格，比例无偏）。
                    if (i & 1) == 0 {
                        samp += 1;
                        if r.max(g).max(b) > 24 {
                            nb += 1;
                        }
                    }
                }
                if samp > 0 {
                    fb_nonblack = 100.0 * nb as f64 / samp as f64;
                }
            }
            let rgba: &[u8] = &self.present_rgba;
            let _ = self.fb.with_raster_mut(|r| {
                if !rgba.is_empty() {
                    blit_ok = r.present_upload_frame(fw as u32, fh as u32, rgba);
                }
                swapped = r.swap_present();
                draws = r.frame_draw_calls();
                tris = r.frame_triangles();
            });
            // present_upload_frame 已写入本帧 letterbox 几何；黑边为纯黑，故整屏
            // 非黑比例 = 内容区比例 × (内容面积/表面面积)。
            if fb_nonblack >= 0.0 {
                if let Some((sw, sh, vw, vh)) = becf_gpu::android_gl_diag::letterbox() {
                    let surf = sw as f64 * sh as f64;
                    if surf > 0.0 {
                        let area = (vw as f64 * vh as f64) / surf;
                        full_nonblack = fb_nonblack * area;
                    }
                }
            }

            let n = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
            let mut fps = 0.0f64;
            if let Ok(mut last) = LAST_T.lock() {
                let now = Instant::now();
                if let Some(t0) = *last {
                    let dt = now.duration_since(t0).as_secs_f64();
                    if dt > 0.0 {
                        fps = 1.0 / dt;
                    }
                }
                *last = Some(now);
            }
            // 验收口径：gl_err 必须读 android_gl_diag 的【累计】计数（gl_check
            // 会排空粘性错误，swap 后再取 glGetError 恒为 0，是假象）。
            let glerr_total = becf_gpu::android_gl_diag::total_errors();
            let fixed_violations = becf_gpu::android_gl_diag::fixed_violations();
            static LAST_GLERR: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let prev_total = LAST_GLERR.swap(glerr_total, Ordering::Relaxed);
            let frame_new_err = glerr_total.saturating_sub(prev_total);
            if frame_new_err > 0 {
                if let Some((code, file, line)) = becf_gpu::android_gl_diag::first_error() {
                    crate::android_log::error(&format!(
                        "[gl-check] frame={n} 本帧新增 GL 错误 {frame_new_err} 个，累计 {glerr_total}；\
                         首个 0x{code:04X} {} @ {file}:{line}",
                        becf_gpu::android_gl_diag::enum_name(code)
                    ));
                }
            }
            if n <= 10 || n % 30 == 0 {
                eprintln!(
                    "[render] frame {n} swap={swapped} fps={fps:.1} tris={tris} draws={draws} \
                     glerr_total={glerr_total} fixed_violations={fixed_violations} \
                     vp_nb={fb_nonblack:.1}% full_nb={full_nonblack:.1}% blit={blit_ok} (回读合成帧全屏上传+swap)"
                );
            }
            // 每 60 帧一条结构化统计。固定管线（gl_fixed）没有独立的
            // shadow/water/reflect/passes 通道，如实标 na，绝不伪造计数。
            if n % 60 == 0 {
                let fbo_status =
                    becf_gpu::android_egl::AndroidGpuEgl::framebuffer_status();
                let first = match becf_gpu::android_gl_diag::first_error() {
                    Some((code, file, line)) => format!(
                        "0x{code:04X} {}@{file}:{line}",
                        becf_gpu::android_gl_diag::enum_name(code)
                    ),
                    None => "none".to_string(),
                };
                crate::android_log::info(&format!(
                    "[render] stats frame={n} passes=na shadow=na water=na reflect=na \
                     tris={tris} draws={draws} fbo_status=0x{fbo_status:08X} \
                     glerr_total={glerr_total} glerr_first={first} fixed_violations={fixed_violations} \
                     vp_nb={fb_nonblack:.1}% full_nb={full_nonblack:.1}% blit={blit_ok} \
                     (GLES3 shader 立即模式；vp_nb=逻辑内容/viewport 区非黑，full_nb=含 letterbox 黑边整屏；shadow/water/reflect 未启用；回读合成帧全屏上传)"
                ));
            }
            return;
        }
        #[cfg(not(target_os = "android"))]
        {
        let Some(s) = &mut self.surface else { return };
        let Some(w) = &self.window else { return };
        let size = w.inner_size();
        let (pw, ph) = (size.width as usize, size.height as usize);
        if pw == 0 || ph == 0 {
            return;
        }
        // 项目切换分辨率时，winit 的 Resized 事件可能晚于这一帧：
        // 此时 fb 已是新尺寸，但 softbuffer 的 buffer 还是旧尺寸，
        // 直接 copy_from_slice 会因长度不等 panic（表现为窗口黑屏）。
        // 这里先按当前客户区校正 surface，再取 buffer；仍不一致就跳过本帧。
        let want = pw * ph;
        let mut buf = match s.buffer_mut() {
            Ok(b) if b.len() == want => b,
            _ => {
                if let (Some(nw), Some(nh)) =
                    (NonZeroU32::new(pw as u32), NonZeroU32::new(ph as u32))
                {
                    if let Err(e) = s.resize(nw, nh) {
                        if std::env::var_os("BECF_PRESENT_LOG").is_some() {
                            eprintln!("[present] surface.resize({pw}x{ph}) 失败：{e}");
                        }
                        return;
                    }
                }
                match s.buffer_mut() {
                    Ok(b) if b.len() == want => b,
                    Ok(b) => {
                        if std::env::var_os("BECF_PRESENT_LOG").is_some() {
                            eprintln!(
                                "[present] buffer 尺寸不符：window={pw}x{ph} buffer={}，跳过本帧",
                                b.len()
                            );
                        }
                        return;
                    }
                    Err(_) => return,
                }
            }
        };
        if pw == self.fb.width && ph == self.fb.height && buf.len() == self.fb.pixels.len() {
            buf.copy_from_slice(&self.fb.pixels);
        } else {
            // 高 DPI：最近邻放大（保持像素锐利，UI 不会糊）
            self.scratch.resize(want, 0);
            for y in 0..ph {
                let sy = (y * self.fb.height / ph).min(self.fb.height - 1);
                let src_row = sy * self.fb.width;
                let dst_row = y * pw;
                for x in 0..pw {
                    let sx = (x * self.fb.width / pw).min(self.fb.width - 1);
                    self.scratch[dst_row + x] = self.fb.pixels[src_row + sx];
                }
            }
            buf.copy_from_slice(&self.scratch);
        }
        let _ = buf.present();
        }
    }

    /// 项目中心帧：先处理延迟窗口恢复，再逐帧驱动 Hub；打开项目时切换游戏/编辑器。
    fn update_hub(&mut self) {
        // 验收自动化钩子（仅在显式设置环境变量时生效，正常人工操作不受影响）：
        // `BECF_AUTO_OPEN_PROJECT=<dir>` 跳过 Hub 点击，直接以指定后端打开项目。
        static AUTO_OPEN_DONE: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if let Ok(p) = std::env::var("BECF_AUTO_OPEN_PROJECT") {
            if !p.trim().is_empty()
                && !AUTO_OPEN_DONE.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let backend = std::env::var("BECF_AUTO_OPEN_BACKEND")
                    .unwrap_or_else(|_| "gl".to_string());
                eprintln!("[acceptance] 自动打开项目 {p} backend={backend}");
                self.open_hub_project(std::path::PathBuf::from(p), backend);
            }
        }

        // Hub 是纯 CPU 2D：显式关掉直显，保证本帧像素会经 softbuffer 真正上屏。
        // （从编辑器/游戏返回项目中心时，直显标志可能还留着。）
        if self.fb.direct_present() {
            self.fb.set_direct_present(false);
            self.fb.with_raster_mut(|r| r.set_direct_render(false));
        }
        let outcome = {
            let Some(hub) = self.hub.as_mut() else {
                return;
            };
            self.ui_state.begin();
            self.fb.clear(BG_DEEP);
            // Hub 是纯 CPU 2D：绘制期间强制文字/矢量走 CPU 光栅，避免 GL 队列与交替的
            // CPU 矩形互相 flush（整帧 glReadPixels）把 ui_text_ms 顶到数百 ms。
            // 先排空可能残留的 GPU 帧，保证 CPU 绘制基于最新 pixels。
            self.fb.flush_external();
            self.fb.set_cpu_2d_force(true);
            let hub_outcome = hub.frame(
                &mut self.fb,
                &mut self.font,
                &self.input,
                &mut self.ui_state,
            );
            self.fb.set_cpu_2d_force(false);
            hub_outcome
        };

        match outcome {
            HubOutcome::Continue => {}
            HubOutcome::Exit => {
                self.exit_requested = true;
            }
            HubOutcome::OpenProject { path, backend } => {
                self.open_hub_project(path, backend);
            }
        }
    }

    /// 项目主场景：`project.json` 的 `main_scene` > `scenes/*.bscene` > `scenes/*.scene`。
    fn project_main_scene(dir: &Path) -> Option<PathBuf> {
        if let Ok(text) = std::fs::read_to_string(dir.join("project.json")) {
            if let Ok(j) = becf_json::parse(&text) {
                if let Some(rel) = j.get("main_scene").and_then(becf_json::Json::as_str) {
                    let p = dir.join(rel);
                    if p.exists() {
                        return Some(p);
                    }
                }
            }
        }
        let scenes = dir.join("scenes");
        for ext in ["bscene", "scene"] {
            let Ok(rd) = std::fs::read_dir(&scenes) else {
                continue;
            };
            let mut cands: Vec<PathBuf> = rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.eq_ignore_ascii_case(ext))
                        .unwrap_or(false)
                })
                .collect();
            cands.sort();
            if let Some(p) = cands.into_iter().next() {
                return Some(p);
            }
        }
        None
    }

    /// 用项目清单的模板/后端构造游戏，切换到编辑器并同步窗口标题/尺寸。
    fn open_hub_project(&mut self, path: PathBuf, backend: String) {
        eprintln!("[hub] 打开项目 {} backend={backend}", path.display());

        let built = if let Some(factory) = self.game_factory.as_mut() {
            match factory(&path, &backend) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("[hub] 构造游戏失败: {e}");
                    return;
                }
            }
        } else {
            eprintln!("[hub] 未配置游戏工厂，无法打开项目");
            return;
        };

        // 后端字段必须落地：写入 cfg 与编辑器标题；gl 为当前光栅默认即已生效。
        // 注意：Framebuffer 不支持运行时热切换光栅，非 gl 后端需重启进程才真正重建。
        let active = self
            .fb
            .gpu_kind()
            .or_else(|| self.fb.external_backend())
            .unwrap_or("rust");
        if active != backend.as_str() {
            eprintln!(
                "[hub] 警告：请求后端 {backend} 与当前光栅 {active} 不一致；运行时无法热切换，需重启生效。"
            );
        }
        self.cfg.render_backend = backend.clone();
        self.cfg.width = built.width;
        self.cfg.height = built.height;
        self.cfg.title = built.title.clone();
        self.game = built.game;
        // F（2026-12-14）：`built.title` 已经带了 "· 后端"（如「飞机大战 · gl」），
        // 编辑器标题自己又会拼一次后端 → 顶栏出现「飞机大战 · gl · gl」。
        // 这里只把项目名交给编辑器，后端由 `title_sub` 统一追加。
        let dup_suffix = format!(" · {backend}");
        let display_name = built
            .title
            .strip_suffix(&dup_suffix)
            .unwrap_or(&built.title)
            .to_string();
        self.editor.set_project(&display_name, &backend);
        // Project 面板要显示项目资产树，必须知道项目根（Unity 的 Project 窗口口径）。
        self.editor.set_project_root(path.clone());
        // 2D 收口（2026-12-14）：把项目根注入 `BECF_PROJECT_ROOT`。
        //
        // 引擎里所有资源解析器（`sprite2d::resolve_path` / `editor_render` 的 mesh 搜索根 /
        // `play` 的音频根）都先看这个变量。GUI 打开项目以前只把根交给编辑器内部，
        // 渲染器拿不到 → 新建的 Sprite 贴图 `assets/imported/x.png` 解析失败，
        // 视口里只剩"缺纹理"。这里与无头/打包路径（host_entry 注入同名变量）统一口径。
        // 进程内单写：打开项目在窗口事件线程执行，编辑器不并发读该变量。
        std::env::set_var("BECF_PROJECT_ROOT", &path);
        self.editor.open = true;
        self.mode = AppMode::Editor;

        // 打开项目 = 打开它的主场景（Unity 里 .unity 场景是项目的一部分）。
        // 场景路径来自 project.json 的 main_scene，缺失时取 scenes 下第一个。
        if let Some(scene) = Self::project_main_scene(&path) {
            match self.editor.open_scene_path(&scene) {
                Ok(p) => eprintln!("[hub] 已载入主场景 {}", p.display()),
                Err(e) => eprintln!("[hub] 载入主场景失败: {e}"),
            }
        }
        if let Some(win) = &self.window {
            win.set_title(&built.title);
            // winit 0.30：request_inner_size 异步请求，返回实际物理尺寸（可能为 None）。
            let _ = win.request_inner_size(winit::dpi::LogicalSize::new(built.width, built.height));
        }
        self.hub = None;
        // Hub 阶段没有 GPU 三角形；进入编辑器后给光栅初始化留 2 帧再探测直显。
        self.direct_grace_frames = 2;
        eprintln!(
            "[hub] 已进入编辑器：{}（{}x{}，backend={backend}）",
            built.title, built.width, built.height
        );
    }

    /// 解析无人值守帧上限 `--exit-after N` / `--exit-after=N`（与 `BECF_MAX_FRAMES` 同口径）。
    /// 非法值忽略（返回 None），不影响正常启动。
    fn parse_exit_after_frames() -> Option<u64> {
        let args: Vec<String> = std::env::args().collect();
        args.iter()
            .position(|a| a == "--exit-after")
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse::<u64>().ok())
            .or_else(|| {
                args.iter()
                    .find_map(|a| a.strip_prefix("--exit-after="))
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .filter(|n| *n > 0)
    }

    fn frame(&mut self) {
        #[cfg(target_os = "android")]
        {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            crate::android_log::set_pass("update");
            if n <= 3 || n % 30 == 0 {
                eprintln!(
                    "[loop] frame_enter n={n} game={} direct_en={}",
                    self.mode.is_game(),
                    self.direct_present_enabled
                );
            }
        }
        let now = Instant::now();
        let raw_dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        // 看门狗心跳：每帧仅原子写（frame/毫秒/stage），不刷盘。
        crate::stall::set_mode(self.mode.is_game());
        crate::stall::beat(self.frame_no + 1, "input");
        // 分段耗时诊断（BECF_FRAME_SECTIONS=1）；默认关闭，start 仅一次 env 判断。
        let mut sec = FrameSecAcc::new();
        sec.start();
        // 致命早退帧不写旧的分段数据；正常路径在帧尾重新填充。
        self.last_sections = None;
        let mut dt = raw_dt.clamp(0.0, 0.05);
        // 验收/对比专用：BECF_FIXED_DT=<秒> 固定每帧步长。
        // 仅用于"同机位两次进程必须同动画相位"的 A/B 取证（如 VK/GL parity、加法开/关），
        // 不改变任何游戏语义；未设置时零副作用。步长本身仍受 0.05 上界裁剪保护。
        if let Ok(spec) = std::env::var("BECF_FIXED_DT") {
            if let Ok(fixed) = spec.trim().parse::<f32>() {
                if fixed.is_finite() && fixed > 0.0 {
                    dt = fixed.clamp(0.0, 0.05);
                }
            }
        }
        if self.mode == AppMode::Playing {
            self.time += dt;
        }

        // 文字出口统计（`ui-text` 第 1 步）：HUD/编辑器 chrome 的文字现在走
        // `UiBatch`（覆盖率图集 + 逐字四边形），这里如实报上一帧的数量。
        // `BECF_UI_TEXT_LOG=1` 打开（每帧一行，验收用）。
        if std::env::var_os("BECF_UI_TEXT_LOG").is_some() {
            eprintln!(
                "[ui-text] path=quads glyphs={} quads={} dropped={} atlas_baked={}",
                self.text_batch.glyphs,
                self.text_batch.quads,
                self.text_batch.dropped,
                self.text_atlas.baked()
            );
        }
        self.text_batch.sync_frame(self.fb.frame_seq());

        // Play 光标抓取（隐藏 + Locked）。放在帧首：本帧的游戏逻辑与脚本读取的
        // `mouse_delta` 已是抓取态语义；Esc/暂停造成的释放由帧末再次同步兜住。
        self.sync_play_cursor_grab();

        // 首帧（winit 已完成首次显示）再恢复，避免创建瞬间的 SW_RESTORE 被覆盖。
        // 放在公共 frame 入口：hub 与显式 --game 路径都要修复最小化启动。
        if self.restore_pending {
            self.restore_pending = false;
            if let Some(win) = &self.window {
                restore_and_foreground(win);
            }
        }

        // G6.1 直显：必须在本帧任何 GPU flush（含游戏渲染中的世界批→模型批中间
        // flush）之前开启，flush_gpu 才会跳过 end_frame 回读。会话级标志，clear
        // 不重置；--capture 由 framebuffer 自动拒绝（capture_locked/CLI 识别）。
        // 先做一次可见窗 attach 探测：失败则本会话保持 CPU 回读，避免“已跳过
        // 回读却 swap 失败”导致整帧陈旧。
        // 编辑器模式同样走 GPU 直显：编辑器 chrome（大纲/检查器/控制台/菜单）已改道
        // 到 HUD 透明层，中心视口留 alpha=0 透出 3D。`BECF_EDITOR_GPU_CHROME=0` 可
        // 退回旧的 CPU 像素路径（诊断用）。
        let editor_gpu_chrome = std::env::var("BECF_EDITOR_GPU_CHROME")
            .map(|v| !(v == "0" || v.eq_ignore_ascii_case("false")))
            .unwrap_or(true);
        if self.direct_present_enabled
            && self.capture.is_none()
            // 项目中心是纯 CPU 2D 界面（没有三角形、也没有 HUD 透明层），
            // 走直显时 GPU 侧没有任何可 swap 的内容，窗口会全黑。
            // 因此 Hub 会话固定走 CPU softbuffer，进入编辑器/游戏后再开直显。
            && self.hub.is_none()
            && (self.mode != AppMode::Editor || editor_gpu_chrome)
        {
            eprintln!(
                "[present] 直显门控 probed={} avail={} grace={} mode={:?} hub={}",
                self.direct_probed,
                self.direct_available,
                self.direct_grace_frames,
                self.mode,
                self.hub.is_some()
            );
            if !self.direct_probed {
                if self.direct_grace_frames > 0 {
                    // Hub 打开项目后的首帧：让本帧先把编辑器/场景真正画一遍，
                    // GPU 光栅建立后再 probe；否则会把“尚未初始化”误判为 attach 失败。
                    self.direct_grace_frames -= 1;
                    if std::env::var_os("BECF_PRESENT_LOG").is_some() {
                        eprintln!(
                            "[present] probe: 宽限帧（剩余 {}），本帧不做直显探测",
                            self.direct_grace_frames
                        );
                    }
                } else {
                    self.direct_probed = true;
                    self.direct_available = self.probe_direct_attach();
                    if !self.direct_available {
                        // P0-2：attach 失败不得静默回退 CPU 出最终帧 —— 直接 fatal 退出。
                        eprintln!(
                            "[render] fatal: 直显 attach 失败（GL 上下文无法绑到可见主窗）；\
                             禁止静默回退 CPU 出最终帧。BECF_DIRECT_PRESENT=0 仅供诊断。"
                        );
                        self.exit_requested = true;
                        return;
                    }
                }
            }
            if self.direct_available {
                self.fb.set_direct_present(true);
            }
        }

        // G 线像素追踪：仅在本帧是抓帧目标帧时由 begin_frame_trace 内部开启
        // （clear 不重置 trace，故在绘制前开启即可）；非抓帧帧/未传 --capture 时
        // 只有一个 Option 判断，不分配 NodeWriteTrace、不产生写入热路径开销。
        // 帧末 write_capture 内 take_node_trace 并交给 capture_report。
        if let Some(session) = self.capture.as_ref() {
            session.begin_frame_trace(&mut self.fb);
        }

        // FPS 统计（每 0.25s 更新）
        self.fps_acc += raw_dt;
        self.fps_frames += 1;
        if self.fps_acc >= 0.25 {
            self.fps = self.fps_frames as f32 / self.fps_acc;
            self.fps_acc = 0.0;
            self.fps_frames = 0;
        }

        let w = self.fb.width as f32;
        let h = self.fb.height as f32;
        let stamp = format!("{:02}:{:02}", (self.time as u32) / 60, (self.time as u32) % 60);

        if self.hub.is_some() {
            self.update_hub();
        } else if self.editor.open && self.mode.is_editor() {
            let panel_sizes = self.editor.panel_sizes;
            let l = layout_with_sizes(w, h, panel_sizes);
            // P0-3：编辑器 chrome（大纲/检查器/控制台/菜单）走 HUD 透明层，与 3D 一起
            // GPU 出帧。条件：开关打开 + 直显可用 + 非抓帧。--capture 恒离屏，走旧路径。
            let gpu_chrome = editor_gpu_chrome
                && self.direct_present_enabled
                && self.direct_available
                && self.capture.is_none();
            // softbuffer 回退（BECF_DIRECT_PRESENT=0）性能修复（方案 a：chrome/HUD 直接画进
            // CPU 帧缓冲）。非直显时 `gpu_chrome=false`，但字形三角此前仍因 fb.gpu=Some 走
            // GL 队列；编辑器里文字与 CPU 矩形/线条交替，每次 CPU 写都经
            // rect_a→flush_external→flush_gpu 触发整帧 glReadPixels，一帧数十次，全部计入
            // SEC_UI（实测 ui_text_ms=285~430、整帧 2.2~3.4fps）。开启后 chrome/UI 阶段的
            // 2D 三角强制走 CPU 光栅，期间不产生 GPU 回读。仅在非直显 chrome 阶段生效；
            // 3D 场景阶段必须关闭（见下方边界切换），否则场景会退化为 CPU 光栅。
            // BECF_SOFTBUFFER_CPU_UI=0/false 可关闭，回退旧的 GPU 交错行为（A/B 对照）。
            let cpu_ui_force = !gpu_chrome
                && std::env::var("BECF_SOFTBUFFER_CPU_UI")
                    .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                    .unwrap_or(true);
            // 显式帧首清屏：编辑器 GPU-chrome 路径以前完全不清主帧，导致 GPU 的
            // `new_frame()` 不触发、GL `frame_active` 永不复位、后续帧跳过 glClear，
            // 拖视角时旧人物像素残留成剪影（C2 已定位的真根因）。
            // GL 侧已在帧尾复位 `frame_active` 兜底，这里补上显式契约。
            //
            // B22 修「Play 态『本地｜吸附』工具条闪烁」：非 GPU-chrome 路径以前**每帧
            // 完全不清主帧**。视口与面板会覆盖自己的区域，但一旦某元素在 Play 态被
            // 条件跳过（`draw_overlay` 的 `if !playing` 分支），它上一帧留下的像素就
            // 一直在；加上呈现双缓冲交替，屏幕上表现为该元素一亮一灭的闪烁/残影。
            // 因此清屏改为两条路径都做（与 hub 分支同一口径），不再依赖各绘制块自清。
            self.fb.clear(BG_DEEP);
            // 诊断：确认为什么走了/没走 GPU chrome（只在有问题时才有差异）。
            if self.time < 0.2 && std::env::var_os("BECF_PRESENT_LOG").is_some() {
                eprintln!(
                    "[editor-gpu] t={:.3} gpu_chrome={gpu_chrome} enabled={editor_gpu_chrome} \
                     direct_enabled={} direct_avail={} capture={} mode_editor={}",
                    self.time,
                    self.direct_present_enabled,
                    self.direct_available,
                    self.capture.is_some(),
                    self.mode.is_editor()
                );
            }

            // 帧首输入/模态预处理：两条路径都要，且本身不绘制。
            self.ui_state.begin();
            {
                let mut ui = crate::ui::Ui::new(
                    &mut self.fb,
                    &mut self.font,
                    &self.input,
                    &mut self.ui_state,
                )
                .with_glyph_quads(&mut self.text_atlas, &mut self.text_batch);
                ui.process_focus_keys();
                ui.st.modal_blocking = self.editor.cap_panel.open;
            }

            // Unity 语义 Editor 相机：场景 key 同步（per-scene 位姿）→ 帧更新。
            // 必须在 draw_chrome（拾取/gizmo 读 editor_camera）与 game.update
            // （渲染覆盖）之前完成，保证同帧一致。Play 态控制器内部冻结。
            let vp_rect = Rect::new(l.center.x, l.center.y, l.center.w, l.center.h);
            let scene_key = self.editor.resolve_scene_key(&*self.game);
            self.editor.sync_scene_key(scene_key);
            self.editor.set_editor_alt_held(self.alt_down);
            self.editor
                .update_editor_camera(dt, &self.input, vp_rect, &*self.game);
            // 右键视角模式的光标锁定/恢复（winit 调用）。
            // BECF_EDITOR_NO_CURSOR_LOCK=1 仅用于确定性注入自动化：跳过 OS 光标锁定，
            // 避免锁定回中产生的真实 CursorMoved 污染脚本 delta；控制器 look 状态不变。
            if let Some(grab) = self.editor.take_editor_cursor_grab() {
                if std::env::var_os("BECF_EDITOR_NO_CURSOR_LOCK").is_none() {
                    if let Some(window) = &self.window {
                        use winit::window::CursorGrabMode;
                        let _ = window.set_cursor_visible(!grab);
                        let _ = window.set_cursor_grab(if grab {
                            CursorGrabMode::Locked
                        } else {
                            CursorGrabMode::None
                        });
                    }
                }
            }

            let mut actions_out = None;
            // 验收自动化：`BECF_EDITOR_AUTO_UI` 脚本化鼠标/键盘（J/K 的 UI 入口取证）。
            // 在整帧 UI 之前注入，走真实 `hit_*` 命中与拖拽生命周期，不绕过任何分支。
            self.apply_auto_ui_script();
            // 2D 收口（2026-12-14）：本帧收集到的拖拽文件一次性导入（走编辑器同一条
            // `project_import_files` 路径，重名改名、源文件不动）。
            self.flush_dropped_files();
            sec.tick(SEC_INPUT);
            // 背景 chrome（清屏/网格）阶段：softbuffer 下强制 CPU 2D，避免与 GPU 队列交错回读。
            self.fb.set_cpu_2d_force(cpu_ui_force);
            if !gpu_chrome {
                let mut ui = crate::ui::Ui::new(
                    &mut self.fb,
                    &mut self.font,
                    &self.input,
                    &mut self.ui_state,
                )
                .with_glyph_quads(&mut self.text_atlas, &mut self.text_batch);
                // CPU 软渲染两阶段之一：世界渲染前只清屏/画背景。输入与面板延后到
                // 视口叠加层（gizmo/选框）之后，确保 chrome 最后绘制、面板盖住越界箭头。
                self.editor.draw_chrome(
                    &mut ui,
                    &mut *self.game,
                    &l,
                    self.editor.is_playing(),
                    false,
                    self.fps,
                    self.editor.mode_3d,
                    crate::editor::ChromePhase::BackgroundOnly,
                );
                self.editor.draw_scene_grid(&mut ui, l.center, self.editor.mode_3d);
            }
            // 背景 chrome 结束：进入世界/场景渲染前关闭 CPU-2D 强制，3D 仍走原 GPU 路径。
            self.fb.set_cpu_2d_force(false);
            sec.tick(SEC_UI);

            // 游戏绘制到场景视图
            let is_3d = self.editor.mode_3d;
            self.game.set_3d(is_3d);
            // GPU 场景通道的时间基准（水面波纹/焦散）：与游戏时钟同源，保证同一 t 可复现。
            self.edit_render.scene_time = self.time;
            // 第三轮收口：render.shadow 能力面板值（配置文件显式写的 render.shadow）同步到
            // GPU 场景通道阴影档位；环境变量 BECF_SHADOW_QUALITY 存在时优先（沿用既有语义）。
            if std::env::var_os("BECF_SHADOW_QUALITY").is_none() {
                if let Some(q) = crate::caps::render_shadow_quality_config(&self.editor.cap_state) {
                    self.edit_render.set_shadow_quality_cap(&q);
                }
            }
            // Edit/Play 分离门禁（第 24 轮）：Edit 态只跑编辑器输入与渲染。
            // 模拟/脚本/物理由 `ctx.playing|ctx.editor` 下传后统一不推进，
            // 模型时钟由 becf-engine `set_editor_freeze` 压回 bind pose(t=0)。
            // B21：编辑器外壳内的 Edit/Play 由 EditorMode 决定。
            // Edit 时 ctx.playing=false、ctx.editor=true：脚本/物理/AI/游戏逻辑
            // 均不得推进；Play 时才把模拟交给宿主。
            let playing = self.editor.is_playing();
            // Edit 态把编辑器权威 EntityWorld 每帧交给宿主重建渲染节点（trait 默认空实现；
            // engine 侧指纹门控，世界未变直接返回）。必须在 game.update 渲染前完成：否则宿主
            // scene.nodes 为空（[模型绘制] 场景节点=0），拖动时 editor_sync_entity_transform
            // 只会 scene_node=miss。Play 态不推（游戏跑自己的世界，Stop 由快照恢复）。
            if !playing {
                if let Some(world) = self.editor.editor_entity_world() {
                    self.game.editor_sync_entity_world(world);
                }
            }
            // 两台相机：Edit 注入 Editor 自由相机；Play + Game 恒 None（宿主走 Game 相机，
            // 禁止拿 Editor 相机顶替）。near/far 由宿主 trait 决定（engine 0.05/12000）。
            // Unity 语义 Scene/Game 分离（2026-12-14 P0 重写）：
            // - 视图只由标签决定，与是否在 Play 无关：Game 标签 = 游戏的画面，
            //   Scene 标签 = 编辑器相机 + 编辑叠加层。
            // - Edit + Game：显示场景主相机画面 + HUD，但**脚本不 tick、物理不步进**
            //   （`WorldSource::Preview`）—— Unity 的 Game 视图预览语义。
            // - Play + Scene：编辑器相机画编辑世界，游戏在后台继续跑，不画 HUD。
            // - Play + Game：不注入编辑器相机，运行画面由 game.update / 兜底渲染。
            let scene_view = self.editor.scene_view_active();
            let game_view = self.editor.is_game_tab();
            // HUD 只属于 Game 视图：Scene 标签一律不贴世界 UI（现象 1 的根治点）。
            self.edit_render.world_ui_visible = game_view;
            let editor_view = if scene_view {
                self.editor.editor_camera_descriptor()
            } else {
                None
            };
            let editor_near_far = self.game.editor_viewpoint_near_far();
            // Play 态：3D 场景只允许画在场景视图矩形里（Unity Game 视图语义）。
            // 少了这一步，模型会直接盖到左右面板/工具栏上（编辑器穿帮）。
            self.fb.set_clip(l.center);
            // 直显（direct_present）下主帧 CPU 像素写入会被丢弃，Play 态游戏 HUD
            // （2D 文字/矩形）必须落在 HUD overlay 透明层，才能随 swap 合成上屏
            // （与 play.rs 独立 exe 同一口径）。Edit 态游戏不画 HUD，无需开层。
            if game_view {
                self.fb.begin_hud_overlay();
            }
            let world_source = if game_view {
                if playing {
                    crate::game::WorldSource::Game
                } else {
                    crate::game::WorldSource::Preview
                }
            } else {
                crate::game::WorldSource::Scene
            };
            sec.tick(SEC_UPDATE);
            {
                let mut ctx = FrameCtx {
                    dt,
                    time: self.time,
                    frame: 0,
                    input: &self.input,
                    fb: &mut self.fb,
                    font: &mut self.font,
                    rect: Rect::new(l.center.x, l.center.y, l.center.w, l.center.h),
                    playing,
                    paused: true,
                    editor: !playing,
                    request_exit: false,
                    request_resume: false,
                    request_settlement: false,
                    editor_gizmo_drag: self.editor.is_gizmo_dragging(),
                    world_source,
                    editor_view,
                    editor_near_far,
                };
                self.game.update(&mut ctx);
            }
            sec.tick(SEC_UPDATE);
            // BECF_EDITOR_PHYS2D=1：无头/编辑器预览可选推进 2D 物理（默认关闭）。
            // 位置在本帧编辑器世界渲染之前，因此抓帧能看到刚体下落。不设该环境变量时
            // `editor_phys2d_enabled()` 为 false，整个 if 体一行都不执行，编辑器行为与
            // 历史完全一致（默认路径零副作用由 physics2d 单测锁定）。
            if crate::physics2d::editor_phys2d_enabled() {
                if let Some(world) = self.editor.editor_entity_world_mut() {
                    let _ = crate::physics2d::step_world_logged(world, dt);
                }
            }
            sec.tick(SEC_UPDATE);
            // Edit 态场景渲染（Unity Scene 语义）：引擎按 `EditorModel.world` 自己出图，
            // 不依赖宿主画世界；随后给选中实体画黄色 GPU 反向壳剪影（贴模型边缘）。
            // 位置在宿主 update 之后、`reset_clip` 之前：吃到视口裁剪，也不与 Play 自绘叠加。
            // 第三轮收口：stats overlay 的 Scene 统计默认清空（本帧不是 GPU 场景通道时
            // 回退读 fb 计数）；实际走 edit_render.draw 的路径在 draw 之后注入。
            self.editor.scene_gpu_stats = None;
            if let Some(cam) = editor_view {
                let mut icon_screens: Vec<(u64, f32, f32)> = Vec::new();
                let mut overlay_stats: Option<(u64, u64, u64)> = None;
                if let Some(world) = self.editor.editor_entity_world() {
                    self.edit_render
                        .draw(&mut self.fb, world, cam, vp_rect, editor_near_far);
                    if self.edit_render.gpu_active {
                        let s = self.edit_render.gpu_stats;
                        overlay_stats = Some((
                            s.draw_calls as u64,
                            s.tris,
                            (s.total_ms * 1000.0) as u64,
                        ));
                    }
                    // P0-E：场景图标 GPU overlay（世界之后、剪影之前 →
                    // 图标压在世界之上但不遮黄色剪影与 gizmo；Play 态不进这段）。
                    let icons = self.editor.icon_instances();
                    if self.editor.icon_visible() {
                        self.edit_render.draw_icons(
                            &mut self.fb,
                            cam,
                            vp_rect,
                            editor_near_far,
                            &icons,
                        );
                        icon_screens = self.edit_render.icon_screens().to_vec();
                    }
                    if let Some(sel) = self.editor.selection_ids().first().copied() {
                        self.edit_render.draw_silhouette(
                            &mut self.fb,
                            world,
                            sel,
                            cam,
                            vp_rect,
                            editor_near_far,
                        );
                    }
                }
                // 借用结束后回执图标位置（拾取下一帧用；图标关时清空）。
                self.editor.set_icon_screens(icon_screens);
                self.editor.scene_gpu_stats = overlay_stats;
            }
            // Play 态兜底：宿主未提供游戏相机时（如编辑器内置 EmptyGame），
            // 用编辑器静态网格渲染器绘制权威实体世界，保证“进入 Play 能看到模型”。
            // 真实宿主若提供 game_camera 并自行绘制 3D，则不叠加，避免双重绘制。
            // 仅静态 OBJ 网格；SkinnedMesh/Animator 运行时仍未接线（见验收说明）。
            // Game 标签且宿主未提供游戏相机时，用静态网格渲染器兜底；
            // Scene 标签下 editor_view 已在上面绘制，不能再叠加一次（同帧混画）。
            // 2026-12-14：Play 态优先画**运行时世界**（`SceneRuntime` 里脚本/物理/相机
            // 推进后的那一份），并用场景主相机（2D 正交 + 跟随已写回）当机位；
            // 编辑器世界只在 Edit/无运行时时用，避免"Play 了但画面是编辑态"。
            if game_view && self.game.game_camera().is_none() {
                // 机位优先级（显式，不再靠 `editor_view.is_some()` 猜）：
                //   Play  → 运行时场景主相机（脚本每帧写回，含 2D 跟随）→ 无则编辑器相机兜底；
                //   Edit  → 编辑世界里的场景主相机（预览）；**无则真空 + "No cameras rendering"**，
                //           绝不拿编辑器自由相机顶替（Unity 不会这么做）。
                let play_cam = if self.editor.is_playing() {
                    self.editor.play_camera_descriptor()
                } else {
                    self.editor.preview_camera_descriptor()
                };
                let fallback_cam = if self.editor.is_playing() && play_cam.is_none() {
                    self.editor.editor_camera_descriptor()
                } else {
                    None
                };
                let (cam, cam_src) = match (play_cam, fallback_cam) {
                    (Some(c), _) => (Some(c), if self.editor.is_playing() { "game" } else { "preview" }),
                    (None, Some(c)) => (Some(c), "editor"),
                    (None, None) => (None, "none"),
                };
                let world = self
                    .editor
                    .play_world()
                    .or_else(|| self.editor.editor_entity_world());
                if let (Some(world), Some(cam)) = (world, cam) {
                    self.edit_render.draw(
                        &mut self.fb,
                        world,
                        cam,
                        vp_rect,
                        editor_near_far,
                    );
                    if self.edit_render.gpu_active {
                        let s = self.edit_render.gpu_stats;
                        self.editor.scene_gpu_stats = Some((
                            s.draw_calls as u64,
                            s.tris,
                            (s.total_ms * 1000.0) as u64,
                        ));
                    }
                    // 2026-12-14（3D 收口批 I）：回执本帧真实机位，供证据 JSON 断言
                    // 「Play 用游戏相机、不是编辑器自由相机」。
                    if self.editor.is_playing() {
                        self.editor.note_play_render_cam(cam_src, cam);
                    }
                }
                // 证据/UI：Game 视图没有主相机要明说（视口里画 "No cameras rendering"）。
                self.editor.set_game_view_no_camera(cam_src == "none");
                self.editor.set_world_source(cam_src);
            } else if scene_view {
                self.editor.set_world_source("scene");
            } else {
                self.editor.set_world_source("host");
            }
            if game_view {
                self.fb.end_hud_overlay();
            }
            self.fb.reset_clip();
            sec.tick(SEC_SCENE);
            // 2026-12-14（3D 收口批 I）：Play 的脚本输入必须走与 LevelGame / headless
            // 完全同一入口（`script_input::set`）。必须在 `step_play_physics`（内含
            // `rt.update`）之前喂进去，否则脚本这一帧读到的还是空快照。
            self.editor.feed_play_input(
                &self.input,
                Rect::new(l.center.x, l.center.y, l.center.w, l.center.h),
                game_view,
            );
            // B21：最小刚体积分只在 Play 态推进；Edit 不调用，Stop 由快照恢复。
            static PLAY_FRAME_DBG: std::sync::atomic::AtomicU32 =
                std::sync::atomic::AtomicU32::new(0);
            let _pfn = if self.editor.is_playing() {
                Some(PLAY_FRAME_DBG.fetch_add(
                    1,
                    std::sync::atomic::Ordering::Relaxed,
                ))
            } else {
                None
            };
            if let Some(n) = _pfn {
                if n < 8 && std::env::var_os("BECF_PLAY_TRACE").is_some() {
                    eprintln!("[play-bracket] app step_physics BEGIN play_frame={n}");
                }
            }
            self.editor.step_play_physics(dt);
            if self.editor.is_playing() {
                // Play 里程碑 6/6：第一帧真正推进模拟（每轮 Play 仅一次）。
                crate::stall::first_game_frame();
            }
            if let Some(n) = _pfn {
                if n < 8 && std::env::var_os("BECF_PLAY_TRACE").is_some() {
                    eprintln!("[play-bracket] app step_physics END play_frame={n}");
                }
            }
            sec.tick(SEC_UPDATE);

            // 面板/overlay/文字 chrome 阶段：softbuffer 下强制 CPU 2D（方案 a）。
            // 先把 3D 场景的 GPU 帧回读到 pixels（若尚未回读），否则之后首个 CPU 矩形
            // 触发的延迟 glReadPixels 会把先画的 CPU 文字覆盖掉。gpu_pending=false 时
            // flush 是 no-op，不会产生额外回读。
            if cpu_ui_force {
                self.fb.flush_external();
            }
            // 第四轮修复：GPU-chrome（直显）下 chrome/overlay 的底板与图标是 CPU 写入
            // HUD 透明层（overlay），而文字四边形此前仍进 GL 队列画在 GPU 主帧里——呈现时
            // overlay 整层纹理最后叠上去，把所有落在不透明面板上的字形盖没，只剩面板透明
            // 处的少数标签。这里让 chrome 阶段统一走 CPU-2D：字形/图标四边形写进同一张
            // overlay（tri_clip_uv/g 已支持 hud_overlay_active 源覆盖），保持“先底板后文字”
            // 的画家序，overlay 仍是最后上传的唯一一层。
            let chrome_cpu_2d = cpu_ui_force || gpu_chrome;
            self.fb.set_cpu_2d_force(chrome_cpu_2d);
            {
                let mut ui = crate::ui::Ui::new(
                    &mut self.fb,
                    &mut self.font,
                    &self.input,
                    &mut self.ui_state,
                )
                .with_glyph_quads(&mut self.text_atlas, &mut self.text_batch);
                if gpu_chrome {
                    // 每帧全清 HUD/chrome 透明层后重画：禁止 begin_hud_overlay_keep 保留
                    // 上一帧像素（那会让 Play 态消失的 Scene 工具条/坐标轴残留成鬼影）。
                    // 游戏 HUD 已在前面的 game_view 区间独立 begin/end 合成，不受此清空影响。
                    ui.fb.begin_hud_overlay();
                }
                // Unity z-order：中心 Scene/Game 视口内容与视口内叠加层（gizmo/选框/网格，
                // 严格 clip 到 center）先画；停靠面板/弹窗等 chrome 最后绘制，从而在几何
                // 重叠或浮层覆盖时由不透明面板盖住 gizmo，而不是箭头压在 UI 上。
                self.editor
                    .draw_overlay(&mut ui, &mut *self.game, &l, is_3d);
                // 进入 chrome 前恢复全屏裁剪（overlay 内部可能把 clip 留在 center）。
                ui.fb.reset_clip();
                // GPU 路径：draw_chrome 内部画透明中心背景 + 面板（Full）。
                // CPU 路径：世界已在前面渲染，这里只画输入+面板（PanelsOnly，跳过清屏）。
                let phase = if gpu_chrome {
                    crate::editor::ChromePhase::Full
                } else {
                    crate::editor::ChromePhase::PanelsOnly
                };
                // G6.1 钩子（编辑器线用）：本区间内可 `ui.fb.ui_batch().push(UiQuad{..})`
                // 把 HUD/chrome 的字形四边形灌进矢量批次（`becf-core/src/framebuffer.rs`
                // 的 `UiQuad` + `ui_batch/ui_batch_len/take_ui_batch`）。该批次当前只收集、
                // 不上屏，HUD 层的像素路径与行为完全不变。
                let game = &mut *self.game;
                actions_out = Some(self.editor.draw_chrome(
                    &mut ui,
                    game,
                    &l,
                    self.editor.is_playing(),
                    false,
                    self.fps,
                    self.editor.mode_3d,
                    phase,
                ));
                if self.editor.cap_panel.open {
                    // 能力面板是全屏模态：必须解除编辑器 chrome 收尾设置的
                    // `set_clip(l.center)`，否则遮罩只覆盖视口、面板本体被裁掉。
                    ui.fb.reset_clip();
                    self.editor.cap_panel.draw(
                        &mut ui,
                        &self.editor.caps,
                        &mut self.editor.cap_state,
                        &self.editor.runtime,
                        w,
                        h,
                    );
                }
            }

            // HUD/chrome 区间收尾：chrome + draw_overlay（+ 能力面板）都写完后必须 end，
            // 呈现层才会把本帧的 HUD 层上传/回贴。少了这一步，直显(swap)路径会一直用
            // 上一次 end 时的旧纹理 —— 表现为「Play 态『本地｜吸附』工具条/坐标轴残留、
            // 一亮一灭」。softbuffer 路径走 composite_hud_overlay 直接合成 CPU 缓冲，
            // 所以只有直显会露出这个问题。
            self.fb.end_hud_overlay();
            if let Some(n) = _pfn {
                if n < 8 && std::env::var_os("BECF_PLAY_TRACE").is_some() {
                    eprintln!("[play-bracket] app end_hud_overlay PLAY frame={n}");
                }
            }
            // chrome/UI 阶段结束：复位 CPU-2D 强制，帧尾呈现与下一帧场景恢复原路径。
            self.fb.set_cpu_2d_force(false);
            sec.tick(SEC_UI);

            // 两条路径必有一条调用过 draw_chrome（GPU chrome 时延后到游戏之后）。
            let actions = actions_out.expect("draw_chrome 每帧必须调用一次");
            if actions.toggle_play {
                // B21：编辑器内 Play 必须留在编辑器外壳分支，才能继续推进
                // EditorMode::Play 的物理积分、证据 JSON 与 Stop 快照恢复。
                // AppMode 仍保持 Editor；宿主模拟由 ctx.playing=true 开启。
                self.editor.enter_play(&stamp);
                self.editor.log(&stamp, LogLevel::Ok, "进入游戏运行模式");
                self.game.reset();
            }
            if actions.reset {
                // 编辑器 Play 按钮在进入运行的同一帧请求重置宿主运行时。
                self.game.reset();
            }
            if actions.stop_play {
                // Editor::stop_play 已恢复实体世界；宿主玩家/物理/AI 运行时也要复位。
                self.game.reset();
            }
            if let Some(on3d) = actions.changed_3d {
                self.editor
                    .log(&stamp, LogLevel::Info, if on3d { "切换到 3D 视图" } else { "切换到 2D 视图" });
            }
            if self.input.just_pressed(Key::F5) {
                self.editor.enter_play(&stamp);
                self.editor.log(&stamp, LogLevel::Ok, "F5 运行");
                self.game.reset();
            }

            // Play/Stop 边沿的 Game 相机证据（此时 enter/stop 与 game.reset 均已执行）。
            // 2026-12-12 修：采 `game_camera()`（Play 绑定的 Game 相机），不再用
            // `editor_camera()`——后者在 Edit 覆盖未清的那一帧返回的是 Editor 自由相机。
            let playing_now = self.editor.is_playing();
            if playing_now && !self.was_playing {
                let cam = self.game.game_camera();
                let source = self.game.game_camera_source();
                self.editor.record_game_cam_before(cam);
                let j = match cam {
                    Some(c) => format!(
                        r#"{{"eye":[{:.6},{:.6},{:.6}],"target":[{:.6},{:.6},{:.6}],"fov_y":{:.6}}}"#,
                        c.eye.x, c.eye.y, c.eye.z, c.target.x, c.target.y, c.target.z, c.fov_y
                    ),
                    None => "null".to_string(),
                };
                self.editor.nav_trace_event(
                    "play_enter_game_cam",
                    &format!(r#""game_cam":{j},"source":"{source}""#),
                );
            }
            if !playing_now && self.was_playing {
                let after = self.game.game_camera();
                let source = self.game.game_camera_source();
                let json = self.editor.game_cam_play_stop_json(after);
                self.editor
                    .nav_trace_event("play_stop_game_cam", &format!(r#"{json},"source":"{source}""#));
            }
            self.was_playing = playing_now;
            sec.tick(SEC_MISC);
        } else {
            self.fb.clear(BG_DEEP);
            let want_resume;
            let want_exit;
            let want_settlement;
            sec.tick(SEC_INPUT);
            {
                let mut ctx = FrameCtx {
                    dt,
                    time: self.time,
                    frame: 0,
                    input: &self.input,
                    fb: &mut self.fb,
                    font: &mut self.font,
                    rect: Rect::new(0.0, 0.0, w, h),
                    playing: self.mode.is_game(),
                    paused: self.mode == AppMode::Paused,
                    editor: false,
                    request_exit: false,
                    request_resume: false,
                    request_settlement: false,
                    editor_gizmo_drag: false,
                    // 非编辑器模式：主画面归宿主（独立游戏 / release-only 包）。
                    world_source: crate::game::WorldSource::Host,
                    editor_view: None,
                    editor_near_far: (0.1, 1000.0),
                };
                self.game.update(&mut ctx);
                crate::script_host::tick_global_reload();
                want_resume = ctx.request_resume;
                want_exit = ctx.request_exit;
                want_settlement = ctx.request_settlement;
            }
            if want_resume {
                self.mode.resume();
            }
            if want_settlement {
                self.mode.settle();
            }
            if want_exit {
                if self.cfg.release_only {
                    std::process::exit(0);
                }
                self.mode.exit_to_editor();
                self.editor.log(&stamp, LogLevel::Info, "游戏请求退出，返回编辑器");
                self.game.reset();
            }
            if self.input.just_pressed(Key::Escape) && self.mode.is_game() {
                if self.cfg.release_only {
                    std::process::exit(0);
                }
                // P0（2026-12-14）：编辑器内的 Play **不走这里**。Unity 语义：Play 中
                // Esc 只释放鼠标捕获（光标记可见），`playing` 不动、视图不切、不 reset。
                // 编辑器 Play 的 Esc 已在 `Editor::draw_chrome` 的浮层优先级链末端处理。
                if self.editor.is_playing() {
                    self.editor.release_play_cursor(&stamp);
                } else {
                    self.mode.escape_to_editor();
                    self.editor.log(&stamp, LogLevel::Info, "返回编辑器");
                    self.game.reset();
                }
            }
            if self.input.just_pressed(Key::P) {
                self.mode.toggle_pause();
            }
            // 模式刚变化（Esc/暂停/结算重开）：立刻同步光标，不留一帧"锁定但已退出"。
            self.sync_play_cursor_grab();

            if self.mode == AppMode::Paused || self.mode == AppMode::Settlement {
                self.ui_state.begin();
                let mut ui = crate::ui::Ui::new(
                    &mut self.fb,
                    &mut self.font,
                    &self.input,
                    &mut self.ui_state,
                )
                .with_glyph_quads(&mut self.text_atlas, &mut self.text_batch);
                ui.process_focus_keys();

                if self.mode == AppMode::Paused {
                    let action = draw_pause_overlay(&mut ui, w, h);
                    if action.resume {
                        self.mode.resume();
                    }
                    if action.exit {
                        if self.cfg.release_only {
                            std::process::exit(0);
                        }
                        self.mode.exit_to_editor();
                        self.game.reset();
                    }
                } else {
                    let action = draw_settlement_overlay(&mut ui, w, h);
                    if action.restart {
                        self.game.reset();
                        self.mode.enter_play();
                    }
                    if action.exit {
                        if self.cfg.release_only {
                            std::process::exit(0);
                        }
                        self.mode.exit_to_editor();
                        self.game.reset();
                    }
                }
            }
            sec.tick(SEC_UPDATE);
        }

        // C++ 后端队列里的 3D 三角形在呈现前统一落盘（2D 直写已在图元入口 flush）。
        sec.tick(SEC_MISC);
        self.fb.flush_external();

        // C18：--capture 永远离屏回读、不走直显；把 HUD 透明层回贴主帧，
        // 保证 capture PNG/JSON 里能看到 HUD（回贴计数只在 CPU 抓帧路径，不影响直显口径）。
        if self.capture.is_some() {
            self.fb.composite_hud_overlay();
        }

        // 验收专用：连续多帧 PNG dump（BECF_EDITOR_DUMP_FRAMES="a,b,c"，
        // BECF_EDITOR_DUMP_DIR=目录）。在 HUD 回贴之后、present/退出之前写盘，
        // 用于 Play 后相邻帧哈希/像素差，证明无闪烁。默认不设置则零开销。
        if let Some(dump_dir) = std::env::var_os("BECF_EDITOR_DUMP_DIR") {
            static DUMP_FRAME: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = DUMP_FRAME.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let want: Vec<u64> = std::env::var("BECF_EDITOR_DUMP_FRAMES")
                .ok()
                .map(|s| {
                    // 支持逗号分隔的精确帧与 a-b 闭区间，如 "95-115,200-202"。
                    s.split(',')
                        .flat_map(|tok| {
                            let t = tok.trim();
                            if let Some((a, b)) = t.split_once('-') {
                                match (a.trim().parse::<u64>(), b.trim().parse::<u64>()) {
                                    (Ok(a), Ok(b)) if b >= a => (a..=b).collect::<Vec<_>>(),
                                    _ => Vec::new(),
                                }
                            } else {
                                t.parse::<u64>().ok().into_iter().collect::<Vec<_>>()
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            if want.contains(&n) {
                let path = std::path::Path::new(&dump_dir)
                    .join(format!("dump_f{n:05}.png"));
                // A 取证修复（2026-12-14）：窗口 dump 不能在帧**中段**写。
                // 此时精灵/网格刚被画进 GPU 纹理，`fb.pixels` 里只有 CPU 侧底色
                // 与 chrome —— 早期版本因此拍出「纯黑/只有面板底色」的假证据。
                // 改为记账，等本帧 present（内部做 resolve/回读）之后再落盘。
                self.dump_pending = Some((n, path));
            }
            // I（3D 收口）：按**模拟时间**抓帧（`BECF_EDITOR_DUMP_ELAPSED="3.2,3.25"`）。
            // Play 暂停后 `play_elapsed` 冻结，桌面帧号仍在涨 —— 只按帧号抓不到
            // "暂停后连续两帧"。这里用 play_elapsed 跨过阈值的那一帧记账。
            if let Ok(spec) = std::env::var("BECF_EDITOR_DUMP_ELAPSED") {
                let t = self.editor.play_elapsed_secs();
                let mut crossed: Vec<f32> = spec
                    .split(',')
                    .filter_map(|x| x.trim().parse::<f32>().ok())
                    .filter(|at| t >= *at && t < at + 0.05)
                    .collect();
                crossed.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                if let Some(at) = crossed.first() {
                    let path = std::path::Path::new(&dump_dir)
                        .join(format!("dump_el{at:.2}.png"));
                    self.dump_pending = Some((n, path));
                }
            }
            // I（3D 收口）：暂停态连续 N 帧抓帧（`BECF_EDITOR_DUMP_PAUSED_FRAMES=2`）。
            // 用来证明 Pause 真冻结：窗口帧号在涨、画面像素一致。
            if let Ok(spec) = std::env::var("BECF_EDITOR_DUMP_PAUSED_FRAMES") {
                static PAUSED_N: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let want_n = spec.trim().parse::<u32>().unwrap_or(0);
                if want_n > 0 && self.editor.play_paused() {
                    let k = PAUSED_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if k <= u64::from(want_n) {
                        let path = std::path::Path::new(&dump_dir)
                            .join(format!("dump_pause_{k}_f{n:05}.png"));
                        self.dump_pending = Some((n, path));
                    }
                }
            }
            // I（3D 收口）：**单步之后**抓帧（`BECF_EDITOR_DUMP_STEP_FRAMES=1`）。
            // 判据：暂停两帧像素差 ≤1，Step 之后的帧必须与暂停帧不同。
            if let Ok(spec) = std::env::var("BECF_EDITOR_DUMP_STEP_FRAMES") {
                static STEP_DONE: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let want_n = spec.trim().parse::<u32>().unwrap_or(0);
                let steps = self.editor.play_step_count();
                if want_n > 0 && self.editor.play_paused() && steps > 0 {
                    let k = STEP_DONE.load(std::sync::atomic::Ordering::Relaxed);
                    if k < steps && k < u64::from(want_n) {
                        STEP_DONE.store(steps, std::sync::atomic::Ordering::Relaxed);
                        let path = std::path::Path::new(&dump_dir)
                            .join(format!("dump_step{steps}_f{n:05}.png"));
                        self.dump_pending = Some((n, path));
                    }
                }
            }
        }

        // G 线诊断抓帧：仅在 --capture 启用时会话才存在；默认 None，此处只有一个 Option 判断。
        if let Some(session) = self.capture.as_mut() {
            if self.capture_settle > 0 {
                // 刚切到另一个视图：让 game.update / 相机先跑一两帧再抓。
                self.capture_settle -= 1;
            } else if session.tick() {
                // gpu_kind/external_backend 均为 Option<&str>；write_capture 收 &str。
                let backend = self
                    .fb
                    .gpu_kind()
                    .or_else(|| self.fb.external_backend())
                    .unwrap_or("rust")
                    .to_string();
                let source = self.game.capture_source();
                // CLI/env 未显式给相机时，把编辑器当前相机写进报告（2D 视图 eye 在 +Z、
                // target 原点）；显式相机在 write_capture 内优先，不会被覆盖。
                let editor_camera = self
                    .editor
                    .editor_camera_descriptor()
                    .map(|cam| cam.to_capture_array());
                let view = self
                    .capture_views
                    .first()
                    .copied()
                    .unwrap_or(crate::capture::CaptureView::Scene);
                let dimension = match std::env::var("BECF_CAPTURE_DIM") {
                    // 打包目录（只有 `scenes/*.level`、没有 `project.json`）时模板判不出
                    // 维度（日志会打 `dimension=empty`），允许显式声明，避免报告里写错。
                    Ok(v) if v.trim() == "2d" => "2d",
                    Ok(v) if v.trim() == "3d" => "3d",
                    _ => {
                        if self.editor.mode_3d {
                            "3d"
                        } else {
                            "2d"
                        }
                    }
                };
                match session.write_capture_tagged(
                    &mut self.fb,
                    source,
                    &backend,
                    editor_camera,
                    view.tag(),
                    dimension,
                ) {
                    Ok(art) => {
                        eprintln!(
                            "[capture] frame={} backend={} view={} dim={} png={} json={}",
                            art.frame,
                            art.backend,
                            view.tag(),
                            dimension,
                            art.png.display(),
                            art.json.display()
                        );
                        // --capture 永远走离屏回读：不绑定可见窗、不 swap。
                        if std::env::var_os("BECF_PRESENT_LOG").is_some() {
                            eprintln!(
                                "[present] mode=offscreen_capture frame={} pixels_on_gpu=false",
                                art.frame
                            );
                        }
                        // 队列里还有视图：切视口标签、重新武装、空转两帧再抓。
                        self.capture_views.remove(0);
                        if let Some(next) = self.capture_views.first().copied() {
                            eprintln!(
                                "[capture] 切到 {} 视图继续（队列剩余 {}）",
                                next.tag(),
                                self.capture_views.len()
                            );
                            self.editor.set_viewport_tab(match next {
                                crate::capture::CaptureView::Game => {
                                    crate::editor::ViewportTab::Game
                                }
                                _ => crate::editor::ViewportTab::Scene,
                            });
                            session.rearm();
                            self.capture_settle = 2;
                        } else {
                            // 出帧即退（默认开，`--capture-hold` 可保留进程）：
                            // 抓帧是离屏一次性会话，进程常驻只会堆内存/占 mainstream.dll，
                            // 导致后续 cargo build 报 "failed to remove ... mainstream.dll"。
                            let hold = std::env::args().any(|a| a == "--capture-hold");
                            if !hold {
                                eprintln!("[capture] 出帧即退（--capture-hold 可保留进程）");
                                std::process::exit(0);
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("[capture] 抓帧失败（view={}）: {e}", view.tag());
                        // 抓帧失败不吞：抓完这一张就退出，避免“失败也当成功”的假绿。
                        std::process::exit(4);
                    }
                }
            }
        }

        self.handle_gpu_fatal();
        self.report_render_stats();
        sec.tick(SEC_MISC);
        // G6.1/P0-2：直显是**默认且唯一**的 GPU 呈现路径（编辑器模式同样适用，
        // 编辑器 chrome/HUD 走透明 RGBA 层 + 全屏四边形叠加后 swap）。失败即 fatal，
        // 不再静默回退 CPU 合成。--capture 永远离屏回读，不 swap。
        let elapsed = now.elapsed();
        // B22：「Play 态『本地｜吸附』工具条闪烁」的修法不在这里改呈现路径，而是让
        // Play 态在**同一位置**继续画一个「Game 视图」标签条（见 `draw_overlay`）。
        // 原因：直显(swap) 路径复用 HUD 透明层纹理，一个元素「上一帧画、这一帧不画」
        // 时会以旧像素残留，并在 swap/softbuffer 交替时表现为一闪一闪
        // （`logs/gui/play2` 三帧区域均值 38.9 / 162.3 / 38.9）；同位置改画新内容
        // 就没有「消失的元素」，残留与闪烁一起消失，且与 Unity Game 视图顶部有信息条一致。
        static PLAY_TAIL_DBG: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0);
        let _ptn = if self.editor.is_playing() {
            Some(PLAY_TAIL_DBG.fetch_add(
                1,
                std::sync::atomic::Ordering::Relaxed,
            ))
        } else {
            None
        };
        if let Some(n) = _ptn {
            if n < 8 && std::env::var_os("BECF_PLAY_TRACE").is_some() {
                eprintln!("[play-bracket] tail before try_direct_present n={n}");
            }
        }
        let direct_handled = self.direct_present_enabled
            && self.direct_available
            && self.capture.is_none()
            && self.try_direct_present();
        if let Some(n) = _ptn {
            if n < 8 && std::env::var_os("BECF_PLAY_TRACE").is_some() {
                eprintln!("[play-bracket] tail after try_direct_present n={n} handled={direct_handled}");
            }
        }
        // 呈现路径归属（用于 [fr] 日志与 mode-switch 告警）。
        let new_mode: &'static str = if self.capture.is_some() {
            "offscreen"
        } else if direct_handled {
            "swap"
        } else {
            "softbuffer"
        };
        // 状态栏 fps 后缀 / 诊断自曝：每帧同步实际呈现路径。
        crate::stall::set_present(new_mode);
        if !direct_handled {
            let direct_expected = self.direct_present_enabled
                && self.capture.is_none()
                // 项目中心不是直显 owner：它走 CPU softbuffer。
                && self.hub.is_none()
                // 刚打开项目、还没跑过 probe 的过渡帧不算失败；下一帧门控会探测。
                && self.direct_probed
                && (self.mode != AppMode::Editor || editor_gpu_chrome);
            if direct_expected {
                // 直显本应是唯一 owner：失败帧**不上屏**（不上陈旧 CPU 帧），
                // 否则会出现"直显一帧 + 陈旧 CPU 一帧"的交替闪烁。
                eprintln!(
                    "[render] fatal: 直显失败（attach={} swap={}）；本帧不上屏、不回退 CPU，请求退出。\
                     BECF_DIRECT_PRESENT=0 仅供诊断。",
                    self.last_attach_ok, self.last_swap_ok
                );
                self.exit_requested = true;
                self.log_frame(new_mode, direct_handled, elapsed);
                self.input.begin_frame();
                return;
            }
            // C18：非直显（含 BECF_DIRECT_PRESENT 关闭）把 HUD 透明层回贴主帧，
            // softbuffer 才能显示 HUD。capture 帧已在上方回贴并清空，这里是幂等 no-op。
            if let Some(n) = _ptn {
                if n < 8 && std::env::var_os("BECF_PLAY_TRACE").is_some() {
                    eprintln!("[play-bracket] tail before composite/present n={n}");
                }
            }
            self.fb.composite_hud_overlay();
            // G6.1：帧末把真实 CPU 合成计数与 HWND 交给 L 的 present 钩子（只读上报）。
            // --capture 帧在上方已写 PNG/JSON，这里不 emit、不 swap，保持离屏回读原样。
            self.emit_frame_present();
            self.present();
            if let Some(n) = _ptn {
                if n < 8 && std::env::var_os("BECF_PLAY_TRACE").is_some() {
                    eprintln!("[play-bracket] tail after softbuffer present n={n}");
                }
            }
        }
        if let Some(n) = _ptn {
            if n < 8 && std::env::var_os("BECF_PLAY_TRACE").is_some() {
                eprintln!("[play-bracket] tail after present block n={n}");
            }
        }
        sec.tick(SEC_PRESENT);
        // 帧末落盘：present 之后 GPU 内容已回读到 `fb.pixels`（CPU 呈现路径），
        // 这时写 PNG 才是「窗口里真实看到的那一帧」。
        self.flush_frame_dump();
        sec.tick(SEC_MISC);
        // 汇总本帧分段耗时与累积计数，供 log_frame→feed_runlog 写入 [frame] 行。
        let mut sections = sec.finish(
            self.text_batch.quads,
            self.text_batch.glyphs,
            self.text_atlas.cells_len(),
            self.text_atlas.baked(),
            self.fb.ui_batch_len(),
        );
        // GPU 场景通道细分耗时（阴影 / 反射 / 水面）：只有接管帧才有数，其余保持 0。
        let gs = self.edit_render.gpu_stats;
        sections.shadow_ms = gs.shadow_ms;
        sections.reflect_ms = gs.reflect_ms;
        sections.water_ms = gs.water_ms;
        sections.water_on = gs.water;
        // previewr 复刻后端（OceanScene）的分段数字：只有它接管时才有值。
        sections.ocean_on = gs.ocean;
        sections.ocean_ms = gs.ocean_ms;
        sections.ocean_water_ms = gs.ocean_water_ms;
        sections.ocean_shadow_ms = gs.ocean_shadow_ms;
        sections.ocean_tris = gs.tris;
        sections.ocean_draws = gs.ocean_draws;
        sections.passes = if gs.active { gs.passes } else { 0 };
        self.last_sections = Some(sections);
        self.log_frame(new_mode, direct_handled, elapsed);
        self.input.begin_frame();
        // 无人值守/诊断：BECF_MAX_FRAMES=N 或命令行 `--exit-after N` 跑满 N 帧后干净退出
        // （A/B、600 帧曲线、抓图/诊断实例）。`--exit-after` 是给自动化脚本的确定性帧上限，
        // 与外部 30s 超时兜底叠加，避免诊断窗口在用户桌面残留。
        let max_frames = std::env::var("BECF_MAX_FRAMES")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .or(self.exit_after_frames);
        if let Some(n) = max_frames {
            if n > 0 && self.frame_no >= n {
                crate::runlog::finish(0, "max-frames");
                std::process::exit(0);
            }
        }
    }

    /// 验收自动化：按时间轴脚本化鼠标/键盘（`BECF_EDITOR_AUTO_UI`）。
    ///
    /// 语法：`<毫秒>:<op>[:<参数>]`，多条用 `|` 分隔；时间从进程启动算起（墙钟）。
    /// 支持的 op：`move:x,y`（逻辑像素，粘性保持）、`down`、`up`、`rclick`、
    /// `key:<名字>`（同 `script_input::key_from_name`）、`text:<要输入的字符>`。
    ///
    /// 为什么不用外部注入：本环境 `omni_device_use` 在子层不可用，而窗口级
    /// 注入又会污染真实输入；这里在**帧首**改 `self.input`，编辑器随后照常走
    /// `hit_hierarchy` / 拖拽生命周期 / 上下文菜单，全程不绕过任何分支。
    fn apply_auto_ui_script(&mut self) {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        static STEPS: std::sync::OnceLock<Vec<(f32, String)>> = std::sync::OnceLock::new();
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        static LAST_MOUSE: std::sync::OnceLock<std::sync::Mutex<Option<Vec2>>> =
            std::sync::OnceLock::new();
        let Ok(spec) = std::env::var("BECF_EDITOR_AUTO_UI") else {
            return;
        };
        let last_mouse = LAST_MOUSE.get_or_init(|| std::sync::Mutex::new(None));
        // 粘性鼠标位置：窗口没有真实移动事件时，注入的坐标每帧都要保持，
        // 否则 hover/拖拽落点会被上一帧的清零状态带偏。
        if let Ok(g) = last_mouse.lock() {
            if let Some(m) = *g {
                self.input.mouse = m;
            }
        }
        let steps = STEPS.get_or_init(|| {
            spec.split('|')
                .filter_map(|tok| {
                    let t = tok.trim();
                    if t.is_empty() {
                        return None;
                    }
                    let (t0, op) = t.split_once(':')?;
                    let t0 = t0.trim().parse::<f32>().ok()?;
                    Some((t0, op.trim().to_string()))
                })
                .collect::<Vec<_>>()
        });
        let start = START.get_or_init(std::time::Instant::now);
        let now = start.elapsed().as_secs_f32() * 1000.0;
        loop {
            let i = NEXT.load(std::sync::atomic::Ordering::Relaxed);
            if i >= steps.len() {
                break;
            }
            let (t0, op) = &steps[i];
            if now < *t0 {
                break;
            }
            NEXT.store(i + 1, std::sync::atomic::Ordering::Relaxed);
            eprintln!("[auto-ui] t={:.0}ms op={op}", now);
            if let Some(arg) = op.strip_prefix("move:") {
                let mut it = arg.split(',');
                if let (Some(x), Some(y)) = (it.next(), it.next()) {
                    if let (Ok(x), Ok(y)) = (x.trim().parse::<f32>(), y.trim().parse::<f32>()) {
                        let p = Vec2::new(x, y);
                        self.input.mouse = p;
                        if let Ok(mut g) = last_mouse.lock() {
                            *g = Some(p);
                        }
                    }
                }
            } else if op == "down" {
                self.input.mouse_down[0] = true;
                self.input.mouse_pressed[0] = true;
            } else if op == "up" {
                self.input.mouse_down[0] = false;
                self.input.mouse_pressed[0] = false;
            } else if op == "rclick" {
                self.input.mouse_down[1] = true;
                self.input.mouse_pressed[1] = true;
            } else if op == "rrelease" {
                self.input.mouse_down[1] = false;
                self.input.mouse_pressed[1] = false;
            } else if let Some(name) = op.strip_prefix("key:") {
                if let Some(k) = crate::script_input::key_from_name(name.trim()) {
                    self.input.press(k);
                }
            } else if let Some(name) = op.strip_prefix("keyup:") {
                // 松键：`Input::press` 只在"键之前没按下"时置 just_pressed，
                // 连续两次 `key:down` 只有第一次生效 —— 自动化切条目必须配对 keyup。
                if let Some(k) = crate::script_input::key_from_name(name.trim()) {
                    self.input.release(k);
                }
            } else if let Some(txt) = op.strip_prefix("text:") {
                self.input.text.push_str(txt);
            } else if let Some(d) = op.strip_prefix("wheel:") {
                // 教程面板取证：滚轮与真滚轮同一条通道（`Input::wheel` 帧内累加）。
                if let Ok(v) = d.trim().parse::<f32>() {
                    self.input.wheel += v;
                }
            } else if op == "guides" {
                // 等价于「帮助 → 教程」：打开教程面板（与脚本编辑器同一条输入通道）。
                let stamp = format!("{:02}:{:02}", (self.time as u32) / 60, (self.time as u32) % 60);
                self.editor.open_guide_panel(&stamp);
            } else if let Some(arg) = op.strip_prefix("drop:") {
                // L（3D 收口）：等价 OS 拖放（`WindowEvent::DroppedFile`）——
                // 进同一条 `flush_dropped_files` 通道，走的还是编辑器真实导入逻辑。
                for s in arg.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                    self.dropped_files.push(std::path::PathBuf::from(s));
                }
                eprintln!("[auto-ui] drop queued arg={arg}");
            } else if let Some(rel) = op.strip_prefix("model:") {
                // L（3D 收口）：等价项目面板双击模型（实例化到相机前方地面）。
                let stamp = format!("{:02}:{:02}", (self.time as u32) / 60, (self.time as u32) % 60);
                if self
                    .editor
                    .instantiate_model_at_ground(&stamp, rel.trim())
                    .is_some()
                {
                    self.editor.save_entity_scene(&stamp);
                }
            } else if op == "save" {
                // 验收钩子：等价 Ctrl+S（保存当前场景），用于"拖拽/改父后落盘"的证据。
                let stamp = format!("{:02}:{:02}", (self.time as u32) / 60, (self.time as u32) % 60);
                self.editor.save_entity_scene(&stamp);
            } else if op == "pickfiles" {
                // 验收钩子：等价右键「导入资产文件…」（弹原生多选对话框）。
                let stamp = format!("{:02}:{:02}", (self.time as u32) / 60, (self.time as u32) % 60);
                self.editor.open_import_files_dialog(&stamp);
            } else if let Some(arg) = op.strip_prefix("import:") {
                // 2D 收口：无原生对话框的自动化入口 —— 直接把路径喂进导入落盘路径。
                let stamp = format!("{:02}:{:02}", (self.time as u32) / 60, (self.time as u32) % 60);
                let paths = arg
                    .split(';')
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(std::path::PathBuf::from)
                    .collect::<Vec<_>>();
                self.editor.project_import_files(&stamp, &paths);
            } else if let Some(rel) = op.strip_prefix("sprite:") {
                // 2D 收口：等价于项目面板右键「创建 Sprite 实体」。
                let stamp = format!("{:02}:{:02}", (self.time as u32) / 60, (self.time as u32) % 60);
                if self.editor.create_sprite_from_texture(&stamp, rel.trim()).is_some() {
                    self.editor.save_entity_scene(&stamp);
                }
            } else if let Some(name) = op.strip_prefix("newscene:") {
                // 2D 收口：等价于场景菜单「新建场景…」+ 命名确认。
                let stamp = format!("{:02}:{:02}", (self.time as u32) / 60, (self.time as u32) % 60);
                match self.editor.new_scene(&stamp, name.trim()) {
                    Ok(rel) => eprintln!("[auto-ui] 新建场景 {rel}"),
                    Err(e) => eprintln!("[auto-ui] 新建场景失败: {e}"),
                }
            } else {
                eprintln!("[auto-ui] 未知 op：{op}");
            }
        }
    }

    /// 2D 收口（2026-12-14）：处理本帧收到的拖拽文件（`WindowEvent::DroppedFile`）。
    ///
    /// 空列表时零开销。导入走编辑器同一条 `project_import_files`：目录递归展开、
    /// 重名自动改名、源文件不动，日志口径与「Import Asset Files…」对话框一致。
    fn flush_dropped_files(&mut self) {
        if self.dropped_files.is_empty() {
            return;
        }
        let paths = std::mem::take(&mut self.dropped_files);
        let stamp = format!("{:02}:{:02}", (self.time as u32) / 60, (self.time as u32) % 60);
        eprintln!("[drop] files={} first={}", paths.len(), paths[0].display());
        let out = self.editor.project_import_files(&stamp, &paths);
        eprintln!("[drop] imported={}", out.len());
    }

    /// 把本帧待写的验收 dump 落盘（`BECF_EDITOR_DUMP_FRAMES/DIR`）。
    ///
    /// 必须在 `present()` 之后调用：直显路径不回读，`pixels_for_read` 会明确
    /// 拒绝陈旧缓冲并打一行说明，而不是写出黑图当证据。
    fn flush_frame_dump(&mut self) {
        let Some((n, path)) = self.dump_pending.take() else {
            return;
        };
        let (w, h) = (self.fb.width, self.fb.height);
        match self.fb.pixels_for_read("editor-dump") {
            Ok(px) => match crate::capture::write_png(&path, w, h, px) {
                Ok(()) => eprintln!("[dump] frame={n} -> {}", path.display()),
                Err(e) => eprintln!("[dump] 写帧失败 {}: {e}", path.display()),
            },
            Err(e) => eprintln!(
                "[dump] frame={n} 跳过 {}：{e}（直显模式不回读，请用 BECF_DIRECT_PRESENT=0）",
                path.display()
            ),
        }
    }

    /// 运行日志逐帧喂入（runlog 内部决定采样间隔；未启动时零开销）。
    fn feed_runlog(&mut self, present_now: &'static str) {
        let f = self.frame_no;
        let (w, h) = (self.fb.width, self.fb.height);
        let backend = self
            .fb
            .gpu_backend()
            .or_else(|| self.fb.external_backend())
            .unwrap_or("rust")
            .to_string();
        // 本帧实际直显状态（帧尾 try_direct_present 成功才为 true）。
        let direct_actual = self.fb.direct_present();
        // 配置/探测门控口径（保留给 headless 验收解析 direct_present=1）。
        let direct_gate =
            self.direct_present_enabled && self.direct_available && self.capture.is_none();
        crate::runlog::render_info(
            &backend,
            &self.fb.gpu_info_line().unwrap_or_default(),
            w,
            h,
            self.fb.aa_resolve_mode(),
            direct_actual,
            direct_gate,
            present_now,
        );
        // GPU 场景通道接管时，framebuffer 的旧统计是 0：先取通道自报的数字，
        // 否则 [frame] 一直 tris=0 draws=0（假数据，排查时误导）。
        let gs_now = self.edit_render.gpu_stats;
        let (tris, draws) = if self.edit_render.gpu_active && gs_now.tris > 0 {
            (gs_now.tris, gs_now.ocean_draws as u64)
        } else if let Some(s) = self.fb.gpu_last_stats() {
            (s.tris, self.fb.gpu_draw_calls())
        } else if let Some(s) = self.fb.external_last_stats() {
            (s.tris, 0)
        } else {
            (0, 0)
        };
        let cam = if self.mode == AppMode::Editor {
            self.editor.editor_camera_descriptor()
        } else {
            self.game.game_camera()
        };
        // 像素统计只在采样帧做（默认每 10 帧），且只在 CPU 像素有效时。
        let luma = if f <= 1 || f % 10 == 0 {
            self.fb
                .pixels_for_read("runlog")
                .ok()
                .map(|px| {
                    let step = (px.len() / 20_000).max(1);
                    let (mut sum, mut n, mut nonbg) = (0f64, 0u64, 0u64);
                    for c in px.iter().step_by(step) {
                        let r = (c >> 16) & 0xFF;
                        let g = (c >> 8) & 0xFF;
                        let b = c & 0xFF;
                        sum += 0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64;
                        n += 1;
                        // 引擎清屏底色（BG_DEEP）视为背景。
                        if *c != 0 && *c != 0x000B_0D10 {
                            nonbg += 1;
                        }
                    }
                    let n = n.max(1) as f64;
                    ((sum / n) as f32, (nonbg as f64 / n) as f32)
                })
        } else {
            None
        };
        let mode_str: &'static str = if self.hub.is_some() {
            "hub"
        } else {
            match self.mode {
                AppMode::Editor => "editor",
                AppMode::Playing => "play",
                AppMode::Paused => "paused",
                AppMode::Settlement => "settlement",
            }
        };
        // 用本帧帧尾判定的呈现路径（present_now），而不是上一帧的 self.present_mode，
        // 这样首帧/切换帧的 [frame] 行也能立即反映 softbuffer/swap。
        let present: &'static str = if self.capture.is_some() {
            "offscreen"
        } else {
            present_now
        };
        crate::runlog::frame(crate::runlog::FrameSample {
            frame: f,
            mode: mode_str,
            present,
            direct: direct_actual,
            width: w,
            height: h,
            tris,
            draws,
            fps: self.fps,
            cam_eye: cam.as_ref().map(|c| [c.eye.x, c.eye.y, c.eye.z]),
            cam_target: cam.as_ref().map(|c| [c.target.x, c.target.y, c.target.z]),
            cam_fov: cam.as_ref().map(|c| c.fov_y.to_degrees()),
            pixels_valid: self.fb.pixels_valid(),
            luma,
            sections: self.last_sections,
        });
    }

    /// 帧级呈现日志 `[fr]`：默认开启（`BECF_FRAME_LOG=0` 关），每 10 帧一行，
    /// 呈现路径变化时立刻额外打一行 `mode-switch`。用于定位"闪烁/残影"这类只在
    /// 呈现路径上出现的故障，不能只在调试开关打开时才输出。
    fn log_frame(&mut self, mode: &'static str, direct_handled: bool, elapsed: std::time::Duration) {
        self.frame_no = self.frame_no.wrapping_add(1);
        // P1 运行日志（默认开）：帧号 / draw call / 三角数 / 相机 / 黑屏检测。
        // 与界面无关，只读上报；`BECF_RUNLOG=0` 关闭。
        self.feed_runlog(mode);
        if !self.frame_log {
            return;
        }
        if mode != self.present_mode {
            eprintln!(
                "[fr] mode-switch from={} to={} 原因={} attach_ok={} swap_ok={} \
                 direct_enabled={} direct_avail={} capture={}",
                self.present_mode,
                mode,
                if direct_handled {
                    "直显成功"
                } else if self.capture.is_some() {
                    "--capture 离屏"
                } else if self.direct_present_enabled {
                    "直显 attach/swap 失败"
                } else {
                    "BECF_DIRECT_PRESENT=0"
                },
                self.last_attach_ok,
                self.last_swap_ok,
                self.direct_present_enabled,
                self.direct_available,
                self.capture.is_some()
            );
            self.present_mode = mode;
        }
        if self.frame_no % 10 != 0 {
            return;
        }
        let (ow, oh) = (self.last_overlay.0, self.last_overlay.1);
        eprintln!(
            "[fr] frame={} mode={} direct={} attach_ok={} swap_ok={} resolve_ssaa={} readback_px={} \
             overlay={}x{} overlay_writes={} chrome={} pixels_valid={} glErr={} \
             submit_ms={:.2} frame_ms={:.2}",
            self.frame_no,
            mode,
            if direct_handled { 1 } else { 0 },
            self.last_attach_ok,
            self.last_swap_ok,
            self.fb.aa_resolve_mode(),
            self.fb.cpu_readback_pixels(),
            ow,
            oh,
            self.last_overlay.2,
            if self.mode == AppMode::Editor {
                "editor"
            } else {
                "game"
            },
            self.fb.pixels_valid(),
            "none",
            self.fb.cpu_raster_ms() + self.fb.gpu_readback_ms(),
            elapsed.as_secs_f64() * 1000.0
        );
    }

    /// GPU 帧内致命错误（如 VK device lost）：记录到运行时状态；VK 尽力热切换 GL。
    /// 热切换后下一帧 `clear()` 会重置深度并由游戏重绘，当前帧可能残缺一帧。
    ///
    /// M 线硬门禁：任何 GPU 间热切换失败都**禁止静默落到 rust 出最终帧**；
    /// 无法恢复时打印 `[render] fatal:` 并置 exit_requested，事件循环在本帧后退出。
    fn handle_gpu_fatal(&mut self) {
        let Some(reason) = self.fb.take_gpu_fatal() else {
            return;
        };
        eprintln!("[render] GPU 帧内致命错误: {reason}");
        let was_vk = self.fb.gpu_kind() == Some("vk");
        if was_vk {
            match becf_gpu::create_raster_with(1920, 1080, Some("gl")) {
                Ok(gl) => {
                    self.fb.attach_gpu_raster(gl);
                    self.editor.runtime.active_backend = "gl".to_string();
                    self.editor.runtime.fallback = true;
                    self.editor.runtime.fallback_reason = Some(format!(
                        "vk 帧内 device lost: {reason}；已热切换 gl（热切换路径未在本机复现验证）"
                    ));
                    eprintln!("[render] VK 帧内失败，已热切换到 gl");
                    return;
                }
                Err(e) => {
                    eprintln!(
                        "[render] fatal: 帧内 vk device lost 且 gl 热切换失败: {e}；\
                         禁止回退 CPU，请求退出"
                    );
                    self.editor.runtime.fallback = true;
                    self.editor.runtime.fallback_reason = Some(format!(
                        "vk 帧内 device lost: {reason}；gl 热切换失败: {e}（已请求退出，未回退 CPU）"
                    ));
                    self.exit_requested = true;
                    return;
                }
            }
        }
        // gl（或其他 GPU）帧内致命错误：没有第二个 GPU 可热切换，禁止静默回退 CPU。
        eprintln!(
            "[render] fatal: 帧内 GPU 错误且无可用 GPU 热切换: {reason}；禁止回退 CPU，请求退出"
        );
        self.editor.runtime.fallback = true;
        self.editor.runtime.fallback_reason =
            Some(format!("gpu 帧内错误（已请求退出，未回退 CPU）: {reason}"));
        self.exit_requested = true;
    }

    /// `BECF_RENDER_STATS=1` 时每 60 帧打印一次后端统计（验收对比用）。
    fn render_diag_frame(&mut self) {
        // 编辑器复选框 + `BECF_RENDER_LOG` 取或；两者都关时这里立刻返回。
        self.render_diag
            .set_enabled(self.editor.render_log_checkbox());
        if !self.render_diag.is_enabled() {
            return;
        }
        // 近/远裁面与真实出图用的世界/相机口径必须和上面的绘制分支一致：
        // Game 标签优先运行时世界 + 场景主相机，其余走编辑器世界/机位。
        let (near, far) = if self.editor.is_playing() {
            (0.1f32, 1000.0f32)
        } else {
            self.game.editor_viewpoint_near_far()
        };
        let game_view = self.editor.is_game_tab();
        let mats = {
            let (world, cam) = if game_view {
                (
                    self.editor
                        .play_world()
                        .or_else(|| self.editor.editor_entity_world()),
                    if self.editor.is_playing() {
                        self.editor
                            .play_camera_descriptor()
                            .or_else(|| self.editor.editor_camera_descriptor())
                    } else {
                        // Edit + Game：诊断也按预览机位（无主相机则没有 cam，跳过采样）。
                        self.editor.preview_camera_descriptor()
                    },
                )
            } else {
                (
                    self.editor.editor_entity_world(),
                    self.editor.editor_camera_descriptor(),
                )
            };
            match world {
                Some(w) => {
                    self.render_diag.sample_world(w, cam.as_ref(), near, far)
                }
                None => (0, 0, 0, 0, 0, 0, 0, 0),
            }
        };
        let sample = crate::render_diag::FrameSample {
            fps: self.fps,
            backend: self.fb.gpu_kind().unwrap_or("cpu").to_string(),
            draw_calls: self.fb.gpu_draw_calls(),
            quads_2d: self.edit_render.sprite_quads,
            sprites_tex: mats.0,
            sprites_flat: mats.1,
            tiles_tex: mats.2,
            tiles_flat: mats.3,
            part_tex: mats.4,
            part_flat: mats.5,
            mesh_drawn: self.edit_render.drawn_mesh_ids().len(),
            mesh_hidden: self.edit_render.hidden_mesh_ids().len(),
            mesh_missing: self.edit_render.missing_mesh_ids().len(),
            cull_near: mats.6,
            cull_far: mats.7,
            near,
            far,
        };
        if let Some(line) = self.render_diag.note_frame(sample) {
            self.editor.push_render_diag_line(&line);
        }
    }

    fn report_render_stats(&mut self) {
        // C（2026-12-14）：可开关的渲染诊断，每帧采样、每秒汇总一行。
        // 关闭时只是一次 bool 判断 + 一次 return，不影响帧率。
        self.render_diag_frame();
        if std::env::var_os("BECF_RENDER_STATS").is_none() {
            return;
        }
        self.stat_frames = self.stat_frames.wrapping_add(1);
        if self.stat_frames % 60 != 0 {
            return;
        }
        // 外层用“请求后端”（如 gpu/vk/gl），括号内是实际光栅设备名，
        // 因此默认 gpu→gl 时打印 `backend=gpu(gpu-gl)`；显式 vk 成功为 `vk(gpu-vk(...))`。
        let want = self.editor.runtime.requested_backend.clone();
        let backend = if let Some(p) = self.fb.external_backend() {
            format!("{want}({p})")
        } else if self.fb.gpu_kind().is_some() {
            // 实际后端为 vk/gl；gpu_backend() 保留完整设备名用于日志细节。
            match self.fb.gpu_backend() {
                Some(name) => format!("{want}({name})"),
                None => want,
            }
        } else {
            want
        };
        if self.fb.gpu_backend().is_some() {
            if let Some(s) = self.fb.gpu_last_stats() {
                eprintln!(
                    "[render] backend={backend} fps={:.1} frame_ms={:.2} gpu_tris={} gpu_us={} frames={}",
                    self.fps,
                    1000.0 / self.fps.max(1.0),
                    s.tris,
                    s.us,
                    self.fb.gpu_frames()
                );
                return;
            }
        }
        if let Some(s) = self.fb.external_last_stats() {
            eprintln!(
                "[render] backend={backend} fps={:.1} frame_ms={:.2} cpp_tris={} cpp_pixels={} cpp_us={} threads={}",
                self.fps,
                1000.0 / self.fps.max(1.0),
                s.tris,
                s.pixels,
                s.us,
                s.threads
            );
        } else {
            eprintln!(
                "[render] backend={backend} fps={:.1} frame_ms={:.2}",
                self.fps,
                1000.0 / self.fps.max(1.0)
            );
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        #[cfg(target_os = "android")]
        {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            eprintln!(
                "[loop] resumed n={n} window_present={}",
                self.window.is_some()
            );
        }
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(self.cfg.title.clone())
            .with_inner_size(winit::dpi::LogicalSize::new(
                self.cfg.width,
                self.cfg.height,
            ))
            .with_min_inner_size(winit::dpi::LogicalSize::new(880.0, 560.0));
        match el.create_window(attrs) {
            Ok(w) => {
                let w = Arc::new(w);
                self.window = Some(w.clone());
                // 不在创建瞬间恢复（会被 winit 随后的首次 ShowWindow 覆盖回 iconic）；
                // 标记后由首帧 frame() 延迟 SW_RESTORE + 置前。
                self.restore_pending = true;
                if let Err(e) = self.rebuild_surface() {
                    eprintln!("创建绘制表面失败: {e}");
                    el.exit();
                    return;
                }
                self.sync_size();
                w.request_redraw();
            }
            Err(e) => {
                eprintln!("创建窗口失败: {e}");
                el.exit();
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if std::env::var_os("BECF_DEBUG_INPUT").is_some() {
            match &event {
                WindowEvent::CursorMoved { position, .. } => eprintln!(
                    "[input-debug] CursorMoved physical=({:.2},{:.2}) scale={:.3} mapped=({:.2},{:.2})",
                    position.x,
                    position.y,
                    self.scale,
                    position.x / self.scale as f64,
                    position.y / self.scale as f64
                ),
                WindowEvent::MouseInput { state, button, .. } => {
                    eprintln!("[input-debug] MouseInput state={state:?} button={button:?}")
                }
                WindowEvent::Focused(focused) => {
                    eprintln!("[input-debug] Focused focused={focused}");
                    if !focused {
                        self.handle_window_focus_lost();
                    }
                }
                WindowEvent::ModifiersChanged(modifiers) => {
                    self.alt_down = modifiers.state().alt_key();
                }
                _ => {}
            }
        }
        match event {
            WindowEvent::CloseRequested => el.exit(),
            // 2D 收口（2026-12-14）：把文件/文件夹**拖进窗口**即导入到 `assets/imported/`。
            // 与「Import Asset Files…」对话框共用 `Editor::project_import_files`，
            // 落盘口径（重名自动改名、源文件不动）完全一致。
            WindowEvent::DroppedFile(path) => {
                self.dropped_files.push(path);
                // 拖放是平台事件，可能一次来多个；这一帧末统一处理（见 `flush_dropped_files`）。
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    let _ = size;
                    self.sync_size();
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.sync_size();
            }
            WindowEvent::RedrawRequested => {
                #[cfg(target_os = "android")]
                {
                    static N: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n <= 3 || n % 30 == 0 {
                        eprintln!("[loop] redraw n={n}");
                    }
                }
                self.frame();
                if self.exit_requested {
                    el.exit();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    if let Some(k) = map_key(code) {
                        match event.state {
                            ElementState::Pressed => self.input.press(k),
                            ElementState::Released => self.input.release(k),
                        }
                    }
                }
                // 字符流：项目中心搜索框/新建对话框的名称、位置输入依赖它。
                // 优先用 winit 给出的 text；Backspace 若未带 '\u{08}' 则按物理键兜底。
                if event.state == ElementState::Pressed {
                    if let Some(t) = &event.text {
                        for ch in t.chars() {
                            if ch == '\u{08}' {
                                self.input.text.push('\u{08}');
                            } else if !ch.is_control() {
                                self.input.text.push(ch);
                            }
                        }
                    } else if event.physical_key == PhysicalKey::Code(KeyCode::Backspace) {
                        self.input.text.push('\u{08}');
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                // 注入回放期间不累计绝对坐标差、也不更新位移基准（见 device_event
                // 的同款说明）：位移唯一来源是时间线里的 `move`/`delta`。这里只
                // 更新指针位置，保证 UI 命中/悬停口径仍然可用。
                if self.dev_input.is_some() {
                    self.input.mouse = becf_core::math::Vec2::new(
                        position.x as f32 / self.scale,
                        position.y as f32 / self.scale,
                    );
                    return;
                }
                let pos = becf_core::math::Vec2::new(
                    position.x as f32 / self.scale,
                    position.y as f32 / self.scale,
                );
                // 帧内累计鼠标位移：编辑器右键轨道/Play 的**回退**来源。
                // Play 抓取态优先用原始位移（device_event），且抓取时过滤回中大跳。
                if let Some(prev) = self.last_mouse {
                    let win = (self.fb.width as f32, self.fb.height as f32);
                    self.input.cursor_motion(pos - prev, win, self.play_grab);
                }
                self.last_mouse = Some(pos);
                self.input.mouse = pos;
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let idx = match button {
                    MouseButton::Left => 0,
                    MouseButton::Right => 1,
                    MouseButton::Middle => 2,
                    _ => 3,
                };
                if idx < 3 {
                    match state {
                        ElementState::Pressed => {
                            self.input.mouse_down[idx] = true;
                            self.input.mouse_pressed[idx] = true;
                        }
                        ElementState::Released => self.input.mouse_down[idx] = false,
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // E（2026-12-14）：一帧内多格滚轮必须**累加**，不能覆盖赋值。
                // 旧实现 `=` 会让同一帧的第 2..n 个 wheel 事件冲掉第 1 个，
                // 快速滚动的幅度全丢，表现为"脚本编辑器经常滚不动"。
                // `input.clear()` 每帧清零，所以这里是"帧内累计"。
                let d = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 40.0,
                };
                self.input.wheel += d;
            }
            _ => {}
        }
    }

    /// 失焦/切窗口：清空按键位图、退出右键视角、恢复光标、相机速度归零。
    /// 注意：winit 的 `ApplicationHandler` 没有同名回调，故放在 `impl App`（:2261）内。
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        #[cfg(target_os = "android")]
        {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n <= 3 || n % 30 == 0 {
                eprintln!(
                    "[loop] about_to_wait n={n} window_present={}",
                    self.window.is_some()
                );
            }
        }
        // Android 生命周期兜底（仅 android）：入口 EGL 探针在 winit EventLoop 创建前
        // 调用 poll_events，消费了 InitWindow/Resume。winit 0.30.9 仅在 InitWindow 时
        // 发 Resumed（mod.rs:214），且 RedrawRequested 受内部 running（Resume 置位，
        // mod.rs:332/274）门控，因此 resumed()/RedrawRequested 都不会触发。
        // EGL surface/context 已由 App::new 的 android_egl 单例建好，这里在
        // about_to_wait（始终派发，mod.rs:360）按 ~60fps 直接驱动 frame()，绕过缺失的
        // winit 重绘事件。winit 窗口仅用于输入/尺寸，EGL 直显不依赖它。
        #[cfg(target_os = "android")]
        {
            if self.window.is_none() {
                let now = Instant::now();
                if now.duration_since(self.last).as_millis() >= 16 {
                    self.frame();
                    if self.exit_requested {
                        el.exit();
                        return;
                    }
                }
                el.set_control_flow(ControlFlow::WaitUntil(
                    now + Duration::from_millis(8),
                ));
                return;
            }
        }
        // 开发模式事件注入：文件可在窗口启动后写入；首次读取成功后按时间线投递。
        if self.dev_input.is_none() {
            if let Some(path) = self.dev_input_path.clone() {
                match DevInputScript::from_file(&path) {
                    Ok(script) => {
                        eprintln!("[dev-input] loaded {} events from {}", script.steps.len(), path.display());
                        self.dev_input = Some(script);
                    }
                    Err(err) => {
                        eprintln!("[dev-input] 暂未加载：{err}");
                    }
                }
            }
        }

        let due_actions = if let Some(script) = self.dev_input.as_mut() {
            script.due_actions_at_frame(self.frame_no)
        } else {
            Vec::new()
        };
        if !due_actions.is_empty() {
            let window_id = self.window.as_ref().map(|w| w.id());
            if let Some(window_id) = window_id {
                for action in due_actions {
                    match action {
                        DevInputAction::KeyDown(key) => {
                            eprintln!("[dev-input] KeyDown {key:?}");
                            self.input.press(key);
                            continue;
                        }
                        DevInputAction::KeyUp(key) => {
                            eprintln!("[dev-input] KeyUp {key:?}");
                            self.input.release(key);
                            continue;
                        }
                        DevInputAction::MoveLogical(x, y) => {
                            let scale = self.scale as f64;
                            eprintln!("[dev-input] CursorMoved logical=({x:.1},{y:.1}) physical=({:.1},{:.1})", x * scale, y * scale);
                            let event = WindowEvent::CursorMoved {
                                device_id: DeviceId::dummy(),
                                position: PhysicalPosition::new(x * scale, y * scale),
                            };
                            // 必须走与真实 winit 事件相同的 window_event 分发，不直接调用 Editor。
                            self.window_event(el, window_id, event);
                        }
                        DevInputAction::MoveDelta(dx, dy) => {
                            eprintln!("[dev-input] CursorDelta=({dx:.1},{dy:.1}) 逻辑坐标保持({:.1},{:.1})", self.input.mouse.x, self.input.mouse.y);
                            // 注入位移一律按「原始设备位移」处理，与真机锁定光标同语义：
                            // 真机 Play 下视角只认 `DeviceEvent::MouseMotion`（raw_delta），
                            // 而离屏抓帧既没有设备事件、又没有 `last_mouse` 基准
                            // （`Input::cursor_motion` 要求有上一位置才产生位移），
                            // 若走绝对坐标差就恒为零 → 抓帧里鼠标视角永远不动。
                            // 因此这里直接调 `raw_motion`：写入 raw_delta 并同步
                            // mouse_delta（脚本 `mouse_delta()` / 编辑器视角读到的就是它）。
                            //
                            // **不移动逻辑指针**：锁定光标语义下指针是固定的，只有位移量。
                            // 旧版把 delta 也累加到 `input.mouse`，指针很快被推到视口外，
                            // 编辑器右键视角的 `mouse_in_vp` 判据随即失败，注入的拖拽
                            // 直接被忽略（表现为"拖 Scene 没反应"）。位置请用 `move x y`。
                            self.input.raw_motion(dx as f32, dy as f32);
                        }
                        DevInputAction::MouseButtonDown(btn) => {
                            let button = match btn {
                                1 => MouseButton::Right,
                                2 => MouseButton::Middle,
                                _ => MouseButton::Left,
                            };
                            eprintln!("[dev-input] MouseInput Pressed btn={btn}");
                            let event = WindowEvent::MouseInput {
                                device_id: DeviceId::dummy(),
                                state: ElementState::Pressed,
                                button,
                            };
                            self.window_event(el, window_id, event);
                        }
                        DevInputAction::MouseButtonUp(btn) => {
                            let button = match btn {
                                1 => MouseButton::Right,
                                2 => MouseButton::Middle,
                                _ => MouseButton::Left,
                            };
                            eprintln!("[dev-input] MouseInput Released btn={btn}");
                            let event = WindowEvent::MouseInput {
                                device_id: DeviceId::dummy(),
                                state: ElementState::Released,
                                button,
                            };
                            self.window_event(el, window_id, event);
                        }
                        DevInputAction::Wheel(delta) => {
                            eprintln!("[dev-input] MouseWheel delta={delta:.2}");
                            self.input.wheel += delta;
                        }
                        DevInputAction::FocusLost => {
                            eprintln!("[dev-input] FocusLost（模拟切窗口）");
                            self.handle_window_focus_lost();
                        }
                    }
                }
            }
        }

        // Android：winit 官方建议用 Poll（WaitUntil 在部分设备上被判定空闲而挂起，
        // 且本循环末尾本就 request_redraw）。Windows 保持 8.3ms 定时，逐行不动。
        #[cfg(target_os = "android")]
        el.set_control_flow(ControlFlow::Poll);
        #[cfg(not(target_os = "android"))]
        el.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_micros(8_300),
        ));
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// 原始鼠标位移（`WM_INPUT` 通道）。
    ///
    /// 这是 Play 抓取态唯一可信的位移来源：不受窗口裁剪、光标回中、绝对坐标
    /// 跳变影响。`delta` 是物理像素，先除以 DPI 缩放再交给 [`Input`]，与
    /// `mouse`/`mouse_delta` 的逻辑像素口径一致。
    ///
    /// 无窗口（headless）或驱动不提供该事件时不会到达这里，此时
    /// `mouse_delta` 退回绝对坐标差（见 [`Input::cursor_motion`]）。
    fn device_event(
        &mut self,
        _el: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::MouseMotion { delta } = event {
            // 注入回放期间忽略真实设备位移：抓帧时桌面上真实鼠标的任何抖动都会
            // 混进视角（曾经把 `fire` 轮次的 pitch 拽到 -0.26，导致同一批帧
            // 不可复现）。回放期唯一输入源是时间线文件。
            if self.dev_input.is_some() {
                return;
            }
            let s = if self.scale > 0.01 { self.scale } else { 1.0 };
            self.input
                .raw_motion((delta.0 as f32) / s, (delta.1 as f32) / s);
        }
    }
}

/// 启动引擎。由 mainstream.dll 调用。
pub fn run(game: Box<dyn Game>, cfg: AppConfig) -> Result<(), String> {
    run_impl(game, cfg, None, None)
}

/// 以项目中心（Hub）启动：无显式 `--game` 的开发包使用；打开项目后由工厂构造游戏。
pub fn run_with_hub(
    game: Box<dyn Game>,
    cfg: AppConfig,
    hub: Hub,
    factory: GameFactory,
) -> Result<(), String> {
    run_impl(game, cfg, Some(hub), Some(factory))
}

fn run_impl(
    game: Box<dyn Game>,
    mut cfg: AppConfig,
    hub: Option<Hub>,
    factory: Option<GameFactory>,
) -> Result<(), String> {
    // 无头资产验收：`--rig-probe <bf> <clip> [t...]` 在创建窗口/初始化渲染前直接运行并退出。
    if let Some(code) = crate::rig_probe_cli::handle_cli_if_present() {
        std::process::exit(code);
    }
    let _ = theme::BG_DEEP;
    // CLI 渲染覆盖（`--render-scale` / `--res` / `--aa`）：必须在**所有**启动汇合点生效。
    // 此前只有 play.rs（game-only 正式外壳）解析写进它自己的 AppConfig，mainstream
    // 走的 app::run 路径不解析，导致 `--render-scale 2`/`--res`/`--aa` 被静默忽略。
    // 这里集中应用一次；fullscreen/borderless 仍只在 play.rs 外壳处理（app 结构未拥有）。
    let cli = match crate::capture::RenderCli::from_args(std::env::args()) {
        Ok(cli) => cli,
        Err(e) => return Err(e),
    };
    if let Some(s) = cli.render_scale {
        cfg.render_scale = s;
    }
    if let Some((w, h)) = cli.res {
        cfg.width = w as f32;
        cfg.height = h as f32;
    }
    // G16 AA 集中解析（第20轮 A）：默认 msaa4 → engine 配置 cfg.aa_mode →
    // 环境变量 BECF_AA → CLI `--aa`（CLI 优先级最高；env>config 与 BECF_RENDER_BACKEND
    // 惯例一致）。非法值由 resolve_aa_mode 返回 Err，进程非 0 退出，不静默回退。
    let config_aa = cfg.aa_mode.clone();
    let env_aa = std::env::var("BECF_AA").ok();
    let (aa, aa_source) =
        resolve_aa_mode(&config_aa, env_aa.as_deref(), cli.aa.as_deref())?;
    cfg.aa_mode = aa.as_str().to_string();
    eprintln!(
        "[render] aa requested={} source={} (engine/config={:?}, BECF_AA={:?}, --aa={:?})",
        aa.as_str(),
        aa_source,
        config_aa,
        env_aa,
        cli.aa
    );
    // Android：winit 要求用 EventLoopBuilderExtAndroid 注入 android-activity 的 AndroidApp，
    // 否则 EventLoop::new() 会在 winit android 后端 panic（"An AndroidApp ... is required"）。
    // 与 play.rs 同一套桥；Windows 路径保持 EventLoop::new() 不变。
    #[cfg(not(target_os = "android"))]
    let el = EventLoop::new().map_err(|e| e.to_string())?;
    #[cfg(target_os = "android")]
    let el = {
        use winit::platform::android::EventLoopBuilderExtAndroid;
        let app = crate::android_bridge::take_android_app().ok_or_else(|| {
            "AndroidApp 未注入：android_main 未调用 becf_engine::android_bridge::set_android_app"
                .to_string()
        })?;
        winit::event_loop::EventLoopBuilder::new()
            .with_android_app(app)
            .build()
            .map_err(|e| e.to_string())?
    };
    #[cfg(target_os = "android")]
    el.set_control_flow(ControlFlow::Poll);
    #[cfg(not(target_os = "android"))]
    el.set_control_flow(ControlFlow::WaitUntil(
        Instant::now() + Duration::from_millis(8),
    ));
    // 后端初始化失败（GPU 不可用/未知后端/诊断后端加载失败）在此直接返回 Err，
    // 由 mainstream 打印并以非 0 退出；不会进入事件循环、不会出帧。
    let mut app = App::new(game, cfg, hub, factory)?;

    // G 线启动期 dump（--dump-scene/--dump-scripts）：一次性会话，不进帧循环、不做每帧统计。
    if let Some(capture_cfg) = app.cfg.capture.as_ref() {
        if capture_cfg.dump_scene.is_some() || capture_cfg.dump_scripts.is_some() {
            let session = CaptureSession::new(capture_cfg.clone());
            let source = app.game.capture_source();
            if let Err(e) = session.write_startup_dumps(source) {
                eprintln!("[capture] 启动 dump 失败: {e}");
            }
        }
    }

    el.run_app(&mut app).map_err(|e| e.to_string())
}

#[cfg(test)]
mod render_gate_tests {
    use super::{classify_backend, resolve_aa_mode, BackendKind};
    use becf_gpu::AaMode;

    #[test]
    fn aa_precedence_cli_over_env_over_config_over_default() {
        // 全缺省 → 默认 msaa4。
        assert_eq!(
            resolve_aa_mode("", None, None).unwrap().0,
            AaMode::Msaa4
        );
        // 仅 engine 配置。
        assert_eq!(
            resolve_aa_mode("off", None, None).unwrap(),
            (AaMode::Off, "engine.render.aa")
        );
        // env 覆盖配置。
        assert_eq!(
            resolve_aa_mode("msaa4", Some("msaa8"), None).unwrap(),
            (AaMode::Msaa8, "BECF_AA")
        );
        // CLI 最高，覆盖 env 与配置。
        assert_eq!(
            resolve_aa_mode("msaa4", Some("msaa8"), Some("off")).unwrap(),
            (AaMode::Off, "--aa")
        );
    }

    #[test]
    fn aa_bool_alias_false_maps_off() {
        // engine 配置层已把布尔 false 映射成 "off"；解析器也保留历史别名兜底。
        assert_eq!(
            resolve_aa_mode("false", None, None).unwrap().0,
            AaMode::Off
        );
        assert_eq!(
            resolve_aa_mode("OFF", None, None).unwrap().0,
            AaMode::Off
        );
    }

    #[test]
    fn aa_invalid_values_are_fatal_not_silent_fallback() {
        // env 非法：Err（调用方必须退出），不得 unwrap_or_default。
        assert!(resolve_aa_mode("msaa4", Some("bogus"), None).is_err());
        // 配置非法：Err。
        assert!(resolve_aa_mode("nope", None, None).is_err());
        // CLI 非法：RenderCli 已先报错；这里再兜一层。
        assert!(resolve_aa_mode("msaa4", None, Some("16x")).is_err());
    }

    #[test]
    fn default_and_aliases_classify_as_gl() {
        for w in ["gl", "gpu", ""] {
            assert!(
                matches!(classify_backend(w, false), Ok(BackendKind::Gl)),
                "want={w:?} 必须是 gl"
            );
        }
    }

    #[test]
    fn explicit_vk_classifies_as_vk_even_from_config() {
        // 配置文件显式 vk 也算显式选择；初始化失败由 init 层 fatal，不回退。
        assert!(matches!(
            classify_backend("vk", false),
            Ok(BackendKind::Vk)
        ));
    }

    #[test]
    fn rust_cpp_require_env_explicit() {
        assert!(matches!(
            classify_backend("rust", true),
            Ok(BackendKind::RustDiagnostic)
        ));
        assert!(matches!(
            classify_backend("cpp", true),
            Ok(BackendKind::CppDiagnostic)
        ));
        // 仅配置文件（env 未显式设置）的 rust/cpp 不允许作为交付启动。
        assert!(classify_backend("rust", false).is_err());
        assert!(classify_backend("cpp", false).is_err());
    }

    #[test]
    fn unknown_backend_is_fatal() {
        assert!(classify_backend("vulkan", true).is_err());
        assert!(classify_backend("bogus", false).is_err());
    }
}

impl App {
    /// 是否处于播放态（Edit/Play 分离的唯一判据，不另设状态）。
    ///
    /// 编辑器视图里点 Play / F5 → `mode.enter_play()` → 本函数转 true；
    /// 其余（Edit / Paused / Settlement 之外的编辑器停留）都是 false。
    fn is_playing(&self) -> bool {
        self.mode.is_game()
    }

    /// 失焦/切窗口：清空按键位图、退出右键视角、恢复光标、相机速度归零。
    fn handle_window_focus_lost(&mut self) {
        // 自动化注入（`BECF_DEV_INPUT_FILE`）时不允许失焦清理：离屏抓帧窗口
        // 经常拿不到前台焦点，winit 会在中途补一条 `Focused(false)`，一旦清空
        // 按键位图与位移，注入的 `down`/`keydown`/`delta` 就被抹掉，表现为
        // "同一动作有时生效、有时画面完全不变"（像素差恒 0）。注入回放期间
        // 输入的唯一来源是时间线文件，因此这里保留位图。
        if self.dev_input.is_some() {
            eprintln!("[dev-input] 收到失焦事件：注入回放中，保留按键位图与鼠标位移");
        } else {
            self.input.clear_all();
        }
        self.alt_down = false;
        self.editor.on_editor_focus_lost();
        self.last_mouse = None;
        // Play 抓取态一并复位：回到前台后由 `sync_play_cursor_grab` 重新抓。
        self.play_grab = false;
        if let Some(window) = &self.window {
            use winit::window::CursorGrabMode;
            let _ = window.set_cursor_visible(true);
            let _ = window.set_cursor_grab(CursorGrabMode::None);
        }
    }

    /// Play 态光标抓取/恢复（每帧幂等调用）。
    ///
    /// 语义（Unity Play 同口径）：
    /// * 进入 Play **且停在 Game 标签** → 隐藏光标 + `CursorGrabMode::Locked`，
    ///   鼠标位移只由原始位移（`DeviceEvent::MouseMotion`）提供；
    /// * Play 但停在 Scene 标签 → **不抓光标**，鼠标完整交给编辑器 Scene 导航，
    ///   游戏脚本也拿不到 Scene 的鼠标/键盘（LevelGame 侧按 `editor_view` 门控）；
    /// * 退出 Play / 暂停 / 结算 / 回编辑器 → 光标可见 + `CursorGrabMode::None`；
    /// * `BECF_EDITOR_NO_CURSOR_LOCK=1`（无头/注入自动化）→ 一律不抓，只打一行
    ///   `play_grab=skipped`，保证抓帧进程不会被 OS 光标锁定影响；
    /// * 无窗口（`--headless`）→ 直接返回。
    ///
    /// 判据有两个来源：
    /// * `editor.is_playing() && editor.is_game_tab()`：编辑器态 Play 的 Game 标签；
    /// * `AppMode::Playing`：release-only 包直接进游戏（`start_in_editor=false`）。
    fn sync_play_cursor_grab(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let editor_game_tab = self.editor.is_playing()
            && self.editor.is_game_tab()
            && !self.editor.play_cursor_released();
        let want = editor_game_tab || self.mode == AppMode::Playing;
        let skipped = std::env::var_os("BECF_EDITOR_NO_CURSOR_LOCK").is_some();
        let want = want && !skipped;
        if want == self.play_grab {
            return;
        }
        use winit::window::CursorGrabMode;
        let _ = window.set_cursor_visible(!want);
        let _ = window.set_cursor_grab(if want {
            CursorGrabMode::Locked
        } else {
            CursorGrabMode::None
        });
        self.play_grab = want;
        // 抓取切换必然伴随光标位置跳变：丢掉上一帧位置，防止把跳变当位移。
        self.last_mouse = None;
        self.input.mouse_delta = Vec2::ZERO;
        self.input.raw_delta = Vec2::ZERO;
        self.input.raw_seen = false;
        eprintln!(
            "[input] play_grab={}{}",
            if want { "locked" } else { "released" },
            if skipped {
                " (BECF_EDITOR_NO_CURSOR_LOCK=1 skipped)"
            } else {
                ""
            }
        );
    }
}


