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
use winit::event::{DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent};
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
        let start = *self.start.get_or_insert_with(Instant::now);
        let elapsed_ms = start.elapsed().as_millis() as u64;
        let mut due = Vec::new();
        while self.next < self.steps.len() && self.steps[self.next].at_ms <= elapsed_ms {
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
    /// 窗口创建后是否等待首帧再 SW_RESTORE（避免被 winit 初始显示覆盖）。
    restore_pending: bool,
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    fb: Framebuffer,
    font: FontSet,
    input: Input,
    ui_state: UiState,
    editor: Editor,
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
    stat_frames: u32,
    last_mouse: Option<Vec2>,
    /// G 线抓帧会话；仅在 `--capture` 启用时为 `Some`，默认 `None`（热循环仅一个 Option 判断）。
    capture: Option<CaptureSession>,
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

/// 初始化阶段后端决策结果（M 线渲染硬门禁，红线 渲染后端约束）。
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
        BackendKind::Gl => match becf_gpu::create_raster_with_aa(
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

        // 光栅后端（2026-12-09 M 线硬门禁，红线 渲染后端约束）：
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
        Ok(App {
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
            input: Input::new(),
            ui_state: UiState::new(),
            editor,
            last: Instant::now(),
            time: 0.0,
            fps: 60.0,
            fps_acc: 0.0,
            fps_frames: 0,
            scale: 1.0,
            logged_window: None,
            scratch: Vec::new(),
            stat_frames: 0,
            last_mouse: None,
            capture,
            direct_present_enabled: std::env::var("BECF_DIRECT_PRESENT")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(direct_default),
            direct_probed: false,
            direct_available: false,
            direct_grace_frames: 0,
            dev_input_path: std::env::var_os("BECF_DEV_INPUT_FILE").map(PathBuf::from),
            dev_input: None,
            alt_down: false,
            was_playing: false,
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
            restore_pending: false,
        })
    }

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

    /// 项目中心帧：先处理延迟窗口恢复，再逐帧驱动 Hub；打开项目时切换游戏/编辑器。
    fn update_hub(&mut self) {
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
            hub.frame(
                &mut self.fb,
                &mut self.font,
                &self.input,
                &mut self.ui_state,
            )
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
        self.editor.set_project(&built.title, &backend);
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

    fn frame(&mut self) {
        let now = Instant::now();
        let raw_dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;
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
            // 显式帧首清屏：编辑器 GPU-chrome 路径以前完全不清主帧，导致 GPU 的
            // `new_frame()` 不触发、GL `frame_active` 永不复位、后续帧跳过 glClear，
            // 拖视角时旧人物像素残留成剪影（C2 已定位的真根因）。
            // GL 侧已在帧尾复位 `frame_active` 兜底，这里补上显式契约。
            if gpu_chrome {
                self.fb.clear(BG_DEEP);
            }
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
                );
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
            if !gpu_chrome {
                let mut ui = crate::ui::Ui::new(
                    &mut self.fb,
                    &mut self.font,
                    &self.input,
                    &mut self.ui_state,
                );
                let game = &mut *self.game;
                actions_out = Some(self.editor.draw_chrome(
                    &mut ui,
                    game,
                    &l,
                    self.editor.is_playing(),
                    false,
                    self.fps,
                    self.editor.mode_3d,
                ));
                self.editor.draw_scene_grid(&mut ui, l.center, self.editor.mode_3d);
            }

            // 游戏绘制到场景视图
            let is_3d = self.editor.mode_3d;
            self.game.set_3d(is_3d);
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
            // 两台相机：Edit 注入 Editor 自由相机；Play 恒 None（宿主走 Game 相机，
            // 禁止拿 Editor 相机顶替）。near/far 由宿主 trait 决定（engine 0.05/12000）。
            let editor_view = if playing {
                None
            } else {
                self.editor.editor_camera_descriptor()
            };
            let editor_near_far = self.game.editor_viewpoint_near_far();
            // Play 态：3D 场景只允许画在场景视图矩形里（Unity Game 视图语义）。
            // 少了这一步，模型会直接盖到左右面板/工具栏上（编辑器穿帮）。
            self.fb.set_clip(l.center);
            // 直显（direct_present）下主帧 CPU 像素写入会被丢弃，Play 态游戏 HUD
            // （2D 文字/矩形）必须落在 HUD overlay 透明层，才能随 swap 合成上屏
            // （与 play.rs 独立 exe 同一口径）。Edit 态游戏不画 HUD，无需开层。
            if playing {
                self.fb.begin_hud_overlay();
            }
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
                    editor_view,
                    editor_near_far,
                };
                self.game.update(&mut ctx);
            }
            if playing {
                self.fb.end_hud_overlay();
            }
            self.fb.reset_clip();
            // B21：最小刚体积分只在 Play 态推进；Edit 不调用，Stop 由快照恢复。
            self.editor.step_play_physics(dt);

            {
                let mut ui = crate::ui::Ui::new(
                    &mut self.fb,
                    &mut self.font,
                    &self.input,
                    &mut self.ui_state,
                );
                if gpu_chrome {
                    // 保留游戏 HUD 内容，编辑器 chrome 画在其上（中心留 alpha=0 透出 3D）。
                    //
                    // G6.1 钩子（编辑器线用）：本区间内可 `ui.fb.ui_batch().push(UiQuad{..})`
                    // 把 HUD/chrome 的字形四边形灌进矢量批次（`becf-core/src/framebuffer.rs`
                    // 的 `UiQuad` + `ui_batch/ui_batch_len/take_ui_batch`）。该批次当前只收集、
                    // 不上屏，`begin_hud_overlay_keep` 的像素路径与行为完全不变。
                    ui.fb.begin_hud_overlay_keep();
                    let game = &mut *self.game;
                    actions_out = Some(self.editor.draw_chrome(
                        &mut ui,
                        game,
                        &l,
                        self.editor.is_playing(),
                        false,
                        self.fps,
                        self.editor.mode_3d,
                    ));
                }
                self.editor
                    .draw_overlay(&mut ui, &mut *self.game, &l, is_3d);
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
        } else {
            self.fb.clear(BG_DEEP);
            let want_resume;
            let want_exit;
            let want_settlement;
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
                self.mode.escape_to_editor();
                self.editor.log(&stamp, LogLevel::Info, "返回编辑器");
                self.game.reset();
            }
            if self.input.just_pressed(Key::P) {
                self.mode.toggle_pause();
            }

            if self.mode == AppMode::Paused || self.mode == AppMode::Settlement {
                self.ui_state.begin();
                let mut ui = crate::ui::Ui::new(
                    &mut self.fb,
                    &mut self.font,
                    &self.input,
                    &mut self.ui_state,
                );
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
        }

        // C++ 后端队列里的 3D 三角形在呈现前统一落盘（2D 直写已在图元入口 flush）。
        self.fb.flush_external();

        // C18：--capture 永远离屏回读、不走直显；把 HUD 透明层回贴主帧，
        // 保证 capture PNG/JSON 里能看到 HUD（回贴计数只在 CPU 抓帧路径，不影响直显口径）。
        if self.capture.is_some() {
            self.fb.composite_hud_overlay();
        }

        // G 线诊断抓帧：仅在 --capture 启用时会话才存在；默认 None，此处只有一个 Option 判断。
        if let Some(session) = self.capture.as_mut() {
            if session.tick() {
                // gpu_kind/external_backend 均为 Option<&str>；write_capture 收 &str。
                let backend = self
                    .fb
                    .gpu_kind()
                    .or_else(|| self.fb.external_backend())
                    .unwrap_or("rust")
                    .to_string();
                let source = self.game.capture_source();
                match session.write_capture(&mut self.fb, source, &backend) {
                    Ok(art) => {
                        eprintln!(
                            "[capture] frame={} backend={} png={} json={}",
                            art.frame,
                            art.backend,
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
                        // 出帧即退（默认开，`--capture-hold` 可保留进程）：
                        // 抓帧是离屏一次性会话，进程常驻只会堆内存/占 mainstream.dll，
                        // 导致后续 cargo build 报 "failed to remove ... mainstream.dll"。
                        let hold = std::env::args().any(|a| a == "--capture-hold");
                        if !hold {
                            eprintln!("[capture] 出帧即退（--capture-hold 可保留进程）");
                            std::process::exit(0);
                        }
                    }
                    Err(e) => eprintln!("[capture] 抓帧失败: {e}"),
                }
            }
        }

        self.handle_gpu_fatal();
        self.report_render_stats();
        // G6.1/P0-2：直显是**默认且唯一**的 GPU 呈现路径（编辑器模式同样适用，
        // 编辑器 chrome/HUD 走透明 RGBA 层 + 全屏四边形叠加后 swap）。失败即 fatal，
        // 不再静默回退 CPU 合成。--capture 永远离屏回读，不 swap。
        let elapsed = now.elapsed();
        let direct_handled = self.direct_present_enabled
            && self.direct_available
            && self.capture.is_none()
            && self.try_direct_present();
        // 呈现路径归属（用于 [fr] 日志与 mode-switch 告警）。
        let new_mode: &'static str = if self.capture.is_some() {
            "offscreen"
        } else if direct_handled {
            "swap"
        } else {
            "softbuffer"
        };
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
            self.fb.composite_hud_overlay();
            // G6.1：帧末把真实 CPU 合成计数与 HWND 交给 L 的 present 钩子（只读上报）。
            // --capture 帧在上方已写 PNG/JSON，这里不 emit、不 swap，保持离屏回读原样。
            self.emit_frame_present();
            self.present();
        }
        self.log_frame(new_mode, direct_handled, elapsed);
        self.input.begin_frame();
    }

    /// 帧级呈现日志 `[fr]`：默认开启（`BECF_FRAME_LOG=0` 关），每 10 帧一行，
    /// 呈现路径变化时立刻额外打一行 `mode-switch`。用于定位"闪烁/残影"这类只在
    /// 呈现路径上出现的故障，不能只在调试开关打开时才输出。
    fn log_frame(&mut self, mode: &'static str, direct_handled: bool, elapsed: std::time::Duration) {
        self.frame_no = self.frame_no.wrapping_add(1);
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
            "[fr] frame={} mode={} attach_ok={} swap_ok={} resolve_ssaa={} readback_px={} \
             overlay={}x{} overlay_writes={} chrome={} pixels_valid={} glErr={} \
             submit_ms={:.2} frame_ms={:.2}",
            self.frame_no,
            mode,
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
    fn report_render_stats(&mut self) {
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
                let pos = becf_core::math::Vec2::new(
                    position.x as f32 / self.scale,
                    position.y as f32 / self.scale,
                );
                // 帧内累计鼠标位移（右键拖拽轨道相机用）；begin_frame 会清零。
                if let Some(prev) = self.last_mouse {
                    self.input.mouse_delta = self.input.mouse_delta + (pos - prev);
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
                self.input.wheel = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 40.0,
                };
            }
            _ => {}
        }
    }

    /// 失焦/切窗口：清空按键位图、退出右键视角、恢复光标、相机速度归零。
    /// 注意：winit 的 `ApplicationHandler` 没有同名回调，故放在 `impl App`（:2261）内。
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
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
            script.due_actions()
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
                            let scale = self.scale as f64;
                            let nx = self.input.mouse.x + dx as f32;
                            let ny = self.input.mouse.y + dy as f32;
                            eprintln!("[dev-input] CursorDelta=({dx:.1},{dy:.1}) -> logical=({nx:.1},{ny:.1})");
                            let event = WindowEvent::CursorMoved {
                                device_id: DeviceId::dummy(),
                                position: PhysicalPosition::new(nx as f64 * scale, ny as f64 * scale),
                            };
                            self.window_event(el, window_id, event);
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

        el.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_micros(8_300),
        ));
        if let Some(w) = &self.window {
            w.request_redraw();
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
    let el = EventLoop::new().map_err(|e| e.to_string())?;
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
        self.input.clear_all();
        self.alt_down = false;
        self.editor.on_editor_focus_lost();
        self.last_mouse = None;
        if let Some(window) = &self.window {
            use winit::window::CursorGrabMode;
            let _ = window.set_cursor_visible(true);
            let _ = window.set_cursor_grab(CursorGrabMode::None);
        }
    }
}
