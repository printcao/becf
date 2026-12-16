//! `game-only` 正式版外壳：只有窗口 + 帧循环 + 游戏，不含编辑器 / 项目中心 /
//! 资源浏览器等任何开发期代码。由 `--features game-only` 编译，`becf-engine::run`
//! 与 `AppConfig` 在本特性下改为本模块实现。
//!
//! 为什么单独写一份而不是在 `app.rs` 里加 cfg：`app.rs` 的 App 结构、事件处理、
//! 帧循环都与 `Editor` / `Hub` 强耦合，逐处加 `cfg` 仍会把编辑器代码编进产物；
//! 正式版必须“物理不带编辑器”，因此这里只保留游戏必需的最小循环。

use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Rect, Vec2};
use becf_core::text::FontSet;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorGrabMode, Window, WindowId};

use becf_gpu::{AaActual, AaMode};

use crate::capture::{CaptureSession, RenderCli};
use crate::game::{FrameCtx, Game};
use crate::input::{Input, Key};
use crate::theme::BG_DEEP;

/// 正式版配置。与开发版 AppConfig 保持字段一致，方便 mainstream 复用同一段
/// 构造代码；正式版外壳只实际使用 title/width/height。
pub struct AppConfig {
    pub title: String,
    pub width: f32,
    pub height: f32,
    pub start_in_editor: bool,
    pub render_backend: String,
    pub capture: Option<crate::capture::CaptureConfig>,
    pub release_only: bool,
    /// G16：AA 请求档 off|msaa4|msaa8|ssaa2。
    pub aa_mode: String,
    /// G16：3D 渲染比例（≥1.0）。
    pub render_scale: f32,
    pub fullscreen: bool,
    pub borderless: bool,
    pub res: Option<(u32, u32)>,
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig {
            title: "becf — 游戏".into(),
            width: 1280.0,
            height: 760.0,
            start_in_editor: false,
            // 2026-12-09 M 线硬门禁：正式版默认 gl；rust 仅允许 BECF_RENDER_BACKEND 显式诊断。
            render_backend: "gl".into(),
            capture: None,
            release_only: true,
            aa_mode: AaMode::Msaa4.as_str().to_string(),
            render_scale: 1.0,
            fullscreen: false,
            borderless: false,
            res: None,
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

/// Windows：STARTUPINFO 可能让窗口以最小化占位出现；首帧后显式恢复并置前。
/// 不依赖 HUB/编辑器，只调 user32。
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
    }
    unsafe {
        ShowWindow(hwnd, 9); // SW_RESTORE
        SetForegroundWindow(hwnd);
    }
}

#[cfg(not(windows))]
fn restore_and_foreground(_w: &winit::window::Window) {}

/// 正式版外壳的后端初始化结果（与 app.rs 同口径；game-only 下两模块互斥，
/// 暂以同构小函数复制，避免为抽取而新增第三个源文件）。
struct PresentationBackend {
    /// 实际激活短标识：gl/vk/rust/cpp。
    active: String,
    /// GPU 设备名（gl/vk 成功时）。
    gpu_name: Option<String>,
    /// 是否为显式 rust/cpp 离线诊断模式。
    diagnostic: bool,
    /// G16：GPU 实际 AA 协商结果（rust/cpp 为 None）。
    aa: Option<AaActual>,
    /// 周期统计日志用标签。
    label: String,
}

enum BackendKind {
    Gl,
    Vk,
    RustDiagnostic,
    CppDiagnostic,
}

/// 后端名分类。rust/cpp 仅当值来自 `BECF_RENDER_BACKEND` 环境变量时允许。
fn classify_backend(want: &str, env_explicit: bool) -> Result<BackendKind, String> {
    match want {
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

/// 建 GPU/诊断后端并挂到 Framebuffer。失败打印 `[render] fatal:` 并返回 Err，
/// 调用方必须以非 0 退出，不得进入事件循环。
fn init_presentation_backend(
    fb: &mut Framebuffer,
    cfg_backend: &str,
    aa_mode: AaMode,
    render_scale: f32,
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
            1920, 1080, Some("gl"), aa_mode, render_scale,
        ) {
            Ok((r, _warn, aa)) => {
                let active = r.kind().to_string();
                let name = r.name().to_string();
                fb.attach_gpu_raster(r);
                fb.set_cpu_render_allowed(false);
                eprintln!(
                    "[render] backend={active} gpu={name} aa={} samples={} depth_samples={} \
                     render_scale={:.2} ssaa={} cpu_fallback=forbidden assert_no_cpu_fallback=ok",
                    aa.active.as_str(), aa.samples, aa.depth_samples, render_scale, aa.ssaa,
                );
                if let Some(note) = &aa.note {
                    eprintln!("[render] aa note: {note}");
                }
                Ok(PresentationBackend {
                    label: format!("{active}({name})"),
                    active,
                    gpu_name: Some(name),
                    diagnostic: false,
                    aa: Some(aa),
                })
            }
            Err(e) => {
                let msg = format!(
                    "[render] fatal: gl 初始化失败: {e}（正式版禁止 CPU 出图；\
                     离线诊断请设置 BECF_RENDER_BACKEND=rust）"
                );
                Err(msg)
            }
        },
        BackendKind::Vk => match becf_gpu::create_raster_with_aa(
            1920, 1080, Some("vk"), aa_mode, render_scale,
        ) {
            Ok((r, _warn, aa)) => {
                let active = r.kind().to_string();
                let name = r.name().to_string();
                fb.attach_gpu_raster(r);
                fb.set_cpu_render_allowed(false);
                eprintln!(
                    "[render] backend={active} gpu={name} aa={} samples={} depth_samples={} \
                     render_scale={:.2} ssaa={} cpu_fallback=forbidden assert_no_cpu_fallback=ok",
                    aa.active.as_str(), aa.samples, aa.depth_samples, render_scale, aa.ssaa,
                );
                if let Some(note) = &aa.note {
                    eprintln!("[render] aa note: {note}");
                }
                Ok(PresentationBackend {
                    label: format!("{active}({name})"),
                    active,
                    gpu_name: Some(name),
                    diagnostic: false,
                    aa: Some(aa),
                })
            }
            Err(e) => {
                let msg = format!(
                    "[render] fatal: vk 初始化失败: {e}（显式 vk 不回退 gl/rust；\
                     离线诊断请设置 BECF_RENDER_BACKEND=rust）"
                );
                Err(msg)
            }
        },
        BackendKind::RustDiagnostic => {
            eprintln!(
                "[render] backend=rust(diagnostic-only) gpu=none \
                 cpu_fallback=explicit-diagnostic assert_no_cpu_fallback=ok"
            );
            eprintln!(
                "[render] WARNING: CPU 软件光栅仅用于离线对照/诊断，不是交付形态；\
                 正式版必须使用 gl/vk。"
            );
            Ok(PresentationBackend {
                label: "rust(diagnostic-only)".to_string(),
                active: "rust".to_string(),
                gpu_name: None,
                diagnostic: true,
                aa: None,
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
                         正式版必须使用 gl/vk。"
                    );
                    Ok(PresentationBackend {
                        label: format!("cpp({path} v{version},diagnostic-only)"),
                        active: "cpp".to_string(),
                        gpu_name: None,
                        diagnostic: true,
                        aa: None,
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

/// 双线性缩放 `0x00RRGGBB`（边缘 clamp）。G16：present 禁止最近邻放大。
fn bilinear_scale_u32(
    src: &[u32],
    sw: usize,
    sh: usize,
    dst: &mut [u32],
    dw: usize,
    dh: usize,
) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return;
    }
    for dy in 0..dh {
        let fy = ((dy as f32 + 0.5) * sh as f32 / dh as f32) - 0.5;
        let y0 = fy.floor().max(0.0) as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = (fy - y0 as f32).clamp(0.0, 1.0);
        for dx in 0..dw {
            let fx = ((dx as f32 + 0.5) * sw as f32 / dw as f32) - 0.5;
            let x0 = fx.floor().max(0.0) as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = (fx - x0 as f32).clamp(0.0, 1.0);
            let c00 = src[y0 * sw + x0];
            let c10 = src[y0 * sw + x1];
            let c01 = src[y1 * sw + x0];
            let c11 = src[y1 * sw + x1];
            let mut out = 0u32;
            for shift in [16u32, 8, 0] {
                let ch = |c: u32| ((c >> shift) & 0xFF) as f32;
                let top = ch(c00) * (1.0 - wx) + ch(c10) * wx;
                let bot = ch(c01) * (1.0 - wx) + ch(c11) * wx;
                let v = (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u32;
                out |= v << shift;
            }
            dst[dy * dw + dx] = out;
        }
    }
}

struct PlayApp {
    cfg: AppConfig,
    game: Box<dyn Game>,
    window: Option<Arc<Window>>,
    #[cfg(not(target_os = "android"))]
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    // Android：自建 EGL 直显后端（当前仅完成上下文/surface 建立与版本查询；
    // 游戏 GL 绘制仍绑定 WGL，帧级对接是 GAP，见 docs/android）。
    #[cfg(target_os = "android")]
    android_egl: Option<crate::android_egl::AndroidEgl>,
    fb: Framebuffer,
    /// 实际后端标签（周期 fps 日志用），如 `gl(GlFixedRaster)` / `rust(diagnostic-only)`。
    backend_label: String,
    font: FontSet,
    input: Input,
    last: Instant,
    time: f32,
    fps: f32,
    fps_acc: f32,
    fps_frames: u32,
    scale: f32,
    /// 正式版窗口是否已锁定/隐藏光标。`game-only` 没有 `App::sync_play_cursor_grab`，
    /// 必须由本外壳自己维护；否则包内 exe 光标常显、`DeviceEvent::MouseMotion`
    /// 也没有任何消费者，FPS 视角会完全不动。
    cursor_grabbed: bool,
    /// 窗口是否在前台；失焦必须释放光标，回焦重新锁定。
    focused: bool,
    scratch: Vec<u32>,
    paused: bool,
    exited: bool,
    restore_pending: bool,
    last_title: Instant,
    next_frame: Instant,
    // ── 功能组：GPU 直显（正式版最终出帧必须走 GPU swap，禁止 CPU softbuffer 兜底）──
    /// 直显开关（gl/vk 默认开；rust/cpp 诊断后端关；`BECF_DIRECT_PRESENT=0` 仅供诊断）。
    direct_enabled: bool,
    /// 是否已做过可见窗 attach 探测（会话级，一次）。
    direct_probed: bool,
    /// attach 探测结果；false 时按 fatal 处理，不回退 CPU 出最终帧。
    direct_ok: bool,
    /// 帧号（呈现日志用）。
    frame_no: u64,
    /// 上一次呈现路径标签（切换时额外打一行）。
    present_mode: &'static str,
    /// G 线诊断抓帧会话：仅在 `--capture` 生效时为 Some（正式版无头出帧）。
    capture: Option<CaptureSession>,
    /// P0-SKY：上一帧天空实际模式与三角数（日志/证据用）。
    sky_mode: crate::skybox::SkyboxMode,
    sky_tris: usize,
    /// P0-PHYS：Play 侧物理世界（`BECF_PLAY_PHYSICS=1` / `--physics-demo` / `BECF_PLAY_SCENE=<bscene>`）。
    phys_world: Option<crate::entity::EntityWorld>,
    phys: crate::physics_runtime::PhysicsRuntime,
    /// 演示计时（自动起跳用）。
    phys_t: f32,
    phys_player: Option<crate::entity::EntityId>,
    phys_jumped: bool,
    /// 上一帧物理盒三角数（日志/证据）。
    phys_tris: usize,
    /// P0-AUDIO：场景音频运行时（play_on_awake / play_stop / 3D 衰减 / 离线混音）。
    audio: crate::audio::AudioRuntime,
    /// 输出设备（`None` = 无设备；已在 `[audio]` 日志里写明原因）。
    audio_dev: Option<crate::audio::AudioEngine>,
    /// 已推给设备的 voice 数（日志）。
    audio_pushed: usize,
}

/// 正式版是否应该隐藏/锁定光标。抓帧会话与自动化跳过硬门禁；失焦必须释放。
fn cursor_grab_wanted(focused: bool, capture: bool, skip: bool) -> bool {
    focused && !capture && !skip
}

impl PlayApp {
    fn new(game: Box<dyn Game>, cfg: AppConfig) -> Result<Self, String> {
        let width = cfg.width.max(320.0) as usize;
        let height = cfg.height.max(240.0) as usize;
        let mut fb = Framebuffer::new(width, height);

        // G16：AA 档与渲染比例（run() 已用 CLI 覆盖 cfg；这里容错解析）。
        let aa_mode = AaMode::parse(&cfg.aa_mode).unwrap_or_default();
        let render_scale = cfg.render_scale.clamp(1.0, 2.0);
        // 正式版硬门禁：默认 gl；GPU 建不起来直接 fatal 返回 Err，绝不静默 CPU 出图。
        // 显式 BECF_RENDER_BACKEND=rust|cpp 仅作离线诊断（init 内已打 diagnostic-only）。
        let backend = init_presentation_backend(
            &mut fb,
            &cfg.render_backend,
            aa_mode,
            render_scale,
        )
        .map_err(|e| {
            // 统一打印一行干净的 fatal；mainstream 还会带前缀再打印一次。
            eprintln!("{e}");
            e
        })?;
        if !backend.diagnostic && !matches!(backend.active.as_str(), "gl" | "vk") {
            let msg = "[render] fatal: 断言失败：非诊断模式下 active 后端不是 gl/vk，\
                       CPU 回退被禁止"
                .to_string();
            eprintln!("{msg}");
            return Err(msg);
        }
        let backend_label = backend.label.clone();
        // 正式版最终出帧必须是 GPU：gl/vk 默认直显；rust/cpp 诊断后端没有 swap 桥。
        let direct_default = !matches!(backend.active.as_str(), "rust" | "cpp");
        eprintln!(
            "[play] 后端就绪 active={} gpu={} diagnostic={} label={backend_label}",
            backend.active,
            backend.gpu_name.as_deref().unwrap_or("none"),
            backend.diagnostic,
        );

        // 无头出帧会话：`--capture` 生效时建（正式版也能离屏抓帧，出帧即退）。
        let capture = cfg
            .capture
            .clone()
            .filter(|c| c.enabled)
            .map(CaptureSession::new);
        // 抓帧看门狗：与开发版同口径，超时强退（exit code 3），避免进程常驻。
        if capture.is_some() && !std::env::args().any(|a| a == "--capture-hold") {
            let timeout_s = std::env::args()
                .position(|a| a == "--capture-timeout")
                .and_then(|i| std::env::args().nth(i + 1))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(90);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(timeout_s));
                eprintln!(
                    "[capture] 看门狗超时 {timeout_s}s 仍未出帧，强制退出（--capture-timeout 可调）"
                );
                std::process::exit(3);
            });
        }

        let (phys_world, phys_player) = phys_world_init();

        // P0-AUDIO：Play 进场按 AudioSource.play_on_awake 起播，并尝试打开输出设备。
        let audio_root = audio_project_root();
        let mut audio = crate::audio::AudioRuntime::new();
        let started = match game.scene_world() {
            Some(w) => audio.start_scene(w, &audio_root),
            None => 0,
        };
        let audio_dev = match crate::audio::AudioEngine::new() {
            Ok(e) => {
                eprintln!(
                    "[audio] 输出设备就绪 device={} sr={} ch={}",
                    e.device_name, e.out_rate, e.out_channels
                );
                Some(e)
            }
            Err(e) => {
                eprintln!(
                    "[audio] 无输出设备：{e}（Play 内不出声；离线混音/导出 WAV 仍可用）"
                );
                None
            }
        };
        if started > 0 || !audio.voices.is_empty() {
            eprintln!(
                "[audio] play_on_awake 起播 {started} 条 root={}",
                audio_root.display()
            );
        }
        let audio_pushed = match (&audio_dev, audio.voices.is_empty()) {
            (Some(dev), false) => match audio.push_to_device(dev) {
                Ok(n) => {
                    eprintln!("[audio] 已推 {n} 条 voice 到设备混音器");
                    n
                }
                Err(e) => {
                    eprintln!("[audio] 推送到设备失败：{e}");
                    0
                }
            },
            _ => 0,
        };
        Ok(PlayApp {
            cfg,
            game,
            window: None,
            #[cfg(not(target_os = "android"))]
            surface: None,
            #[cfg(target_os = "android")]
            android_egl: None,
            fb,
            backend_label,
            font: FontSet::load_system(),
            input: Input::new(),
            last: Instant::now(),
            time: 0.0,
            fps: 60.0,
            fps_acc: 0.0,
            fps_frames: 0,
            scale: 1.0,
            cursor_grabbed: false,
            focused: true,
            scratch: Vec::new(),
            paused: false,
            exited: false,
            restore_pending: true,
            last_title: Instant::now(),
            next_frame: Instant::now(),
            direct_enabled: std::env::var("BECF_DIRECT_PRESENT")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(direct_default),
            direct_probed: false,
            direct_ok: false,
            frame_no: 0,
            present_mode: "init",
            capture,
            sky_mode: crate::skybox::SkyboxMode::Procedural,
            sky_tris: 0,
            phys_world,
            phys: crate::physics_runtime::PhysicsRuntime::new(),
            phys_t: 0.0,
            phys_player,
            phys_jumped: false,
            phys_tris: 0,
            audio,
            audio_dev,
            audio_pushed,
        })
    }

    /// P0-PHYS：推进本帧物理并把碰撞体画成 GPU 盒（Play 与 `--capture` 同一路径）。
    ///
    /// 口径：模拟在 CPU（固定 50Hz），绘制走 `tri_world_g`（GPU 三角），日志标
    /// `sim=cpu(50Hz) render=gpu`。不是 PhysX，缺的能力见 `physics_runtime::GAPS`。
    fn phys_frame(&mut self, dt: f32, cam: &crate::game::EditorCamera) {
        let Some(world) = self.phys_world.as_mut() else {
            return;
        };
        self.phys_t += dt;
        let stats = self.phys.step(world, dt);
        let mut jump_log = String::new();
        if let Some(p) = self.phys_player {
            // 演示：1.0s 后一旦 grounded 就起跳（等价宿主/脚本 `rb.velocity.y = 6`）。
            if !self.phys_jumped && self.phys_t > 1.0 {
                if let Ok(v) = self.phys.try_jump(p, 6.0) {
                    self.phys_jumped = true;
                    jump_log = format!(" jump=vy{:.2}", v[1]);
                }
            }
            if self.frame_no % 15 == 0 {
                let (y, vy) = match world.get(p) {
                    Some(e) => (e.transform.pos[1], self.phys.velocity(p)[1]),
                    None => (0.0, 0.0),
                };
                eprintln!(
                    "[phys] t={:.2} frame={} y={:.3} vy={:.3} grounded={} dyn={} static={} sim=cpu(50Hz) render=gpu{}",
                    self.phys_t,
                    self.frame_no,
                    y,
                    vy,
                    self.phys.is_grounded(p),
                    stats.dynamic,
                    stats.statics,
                    jump_log
                );
            }
        }

        // GPU 盒绘制（世界空间 AABB → 12 三角）
        let w = self.fb.width as f32;
        let h = self.fb.height as f32;
        if w < 1.0 || h < 1.0 {
            return;
        }
        let view = becf_core::math::Mat4::look_at(cam.eye, cam.target, cam.up);
        let mvp = becf_core::math::Mat4::perspective(cam.fov_y, w / h, 0.1, 1000.0).mul(&view);
        let mut tris = 0usize;
        for e in &world.entities {
            let color = if e.rigidbodies.iter().any(|rb| rb.enabled && !rb.kinematic) {
                0xE0A030
            } else if e.colliders.iter().any(|c| c.is_trigger) {
                0x40A0E0
            } else {
                0x556055
            };
            for c in &e.colliders {
                if !c.enabled {
                    continue;
                }
                if let Some(a) = crate::physics_runtime::collider_aabb(world, e.id, c) {
                    draw_aabb_tris(&mut self.fb, &mvp, &a, color);
                    tris += 12;
                }
            }
        }
        self.phys_tris = tris;
    }

    #[cfg(not(target_os = "android"))]
    fn rebuild_surface(&mut self) -> Result<(), String> {
        let Some(window) = self.window.clone() else {
            return Ok(());
        };
        let ctx = softbuffer::Context::new(window.clone()).map_err(|e| e.to_string())?;
        let surface =
            softbuffer::Surface::new(&ctx, window.clone()).map_err(|e| e.to_string())?;
        // Context 必须存活；泄漏到静态里（与 dev app 相同做法）。
        std::mem::forget(ctx);
        self.surface = Some(surface);
        Ok(())
    }

    #[cfg(target_os = "android")]
    fn rebuild_surface(&mut self) -> Result<(), String> {
        // Android：窗口创建后建立 EGL surface。游戏帧绘制尚未接到 EGL（GAP），
        // 这里只保证 ANativeWindow→EGLDisplay/Config/Context/Surface 链路可建。
        let Some(window) = self.window.clone() else {
            return Ok(());
        };
        match crate::android_egl::AndroidEgl::from_window(&window) {
            Ok(egl) => {
                eprintln!(
                    "[android-egl] surface ready {}x{} gl={}",
                    egl.width,
                    egl.height,
                    egl.gl_version.as_deref().unwrap_or("?")
                );
                self.android_egl = Some(egl);
                Ok(())
            }
            Err(e) => {
                eprintln!("[android-egl] init failed: {e}");
                Err(e)
            }
        }
    }

    fn sync_size(&mut self) {
        let Some(w) = &self.window else { return };
        let size = w.inner_size();
        // G16/G17：物理像素基准 × render_scale；鼠标坐标同映射（physical*rs/dpi）。
        let dpi = w.scale_factor() as f32;
        let rs = self.cfg.render_scale.max(1.0);
        self.scale = (dpi / rs).max(0.5);
        let lw = (size.width as f32 * rs / dpi).round().max(320.0) as usize;
        let lh = (size.height as f32 * rs / dpi).round().max(240.0) as usize;
        self.fb.resize(lw, lh);
        #[cfg(not(target_os = "android"))]
        if let Some(s) = &mut self.surface {
            if let (Some(nw), Some(nh)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
                let _ = s.resize(nw, nh);
            }
        }
        // Android EGL surface 尺寸变化的重建在帧循环/resize 事件中处理（GAP：当前仅记录）。
        #[cfg(target_os = "android")]
        if let Some(egl) = &mut self.android_egl {
            egl.width = size.width as i32;
            egl.height = size.height as i32;
        }
    }

    /// 可见主窗 HWND + 物理尺寸（直显 attach / swap 用；非 Windows 返回 None）。
    fn visible_hwnd_and_size(&self) -> Option<(usize, u32, u32)> {
        let w = self.window.as_ref()?;
        #[cfg(windows)]
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let handle = w.window_handle().ok()?;
            let RawWindowHandle::Win32(win) = handle.as_raw() else {
                return None;
            };
            let hwnd = win.hwnd.get() as usize;
            if hwnd == 0 {
                return None;
            }
            let size = w.inner_size();
            Some((hwnd, size.width, size.height))
        }
        #[cfg(not(windows))]
        {
            let _ = w;
            None
        }
    }

    /// 帧顶一次性探测：GL 能否把上下文绑到可见主窗。成功才允许跳过回读。
    fn probe_direct_attach(&mut self) -> bool {
        let Some((hwnd, _, _)) = self.visible_hwnd_and_size() else {
            return false;
        };
        let mut ok = false;
        let Some(()) = self.fb.with_raster_mut(|r| {
            ok = r.attach_visible_hwnd(hwnd as *mut std::ffi::c_void);
            if ok {
                r.set_direct_render(true);
            }
        }) else {
            return false;
        };
        ok
    }

    /// 直显帧尾：resolve SSAA → 叠加 HUD 透明层 → `SwapBuffers`。
    /// 返回 true 表示已由 GPU 上屏，调用方必须跳过 softbuffer 拷贝。
    fn try_direct_present(&mut self) -> bool {
        let Some((hwnd, cw, ch)) = self.visible_hwnd_and_size() else {
            return false;
        };
        let hud_overlay = self.fb.hud_overlay_rgba();
        let hud_overlay_writes = self.fb.hud_overlay_writes();
        let (fb_w, fb_h) = (self.fb.width as f32, self.fb.height as f32);

        let mut attached = false;
        let mut swapped = false;
        let raster = self.fb.with_raster_mut(|r| {
            if !r.attach_visible_hwnd(hwnd as *mut std::ffi::c_void) {
                return;
            }
            attached = true;
            // 顺序：先 resolve SSAA 到默认 FB，再叠 HUD，最后 swap。
            r.finish_frame_no_readback();
            if let Some((ow, oh, rgba)) = &hud_overlay {
                if r.upload_hud_layer(*ow, *oh, rgba) {
                    r.draw_hud_quad(0.0, 0.0, fb_w, fb_h, fb_w, fb_h);
                }
            }
            swapped = r.swap_present();
        });

        if raster.is_none() || !attached || !swapped {
            self.fb.set_direct_present(false);
            self.fb.with_raster_mut(|r| r.set_direct_render(false));
            self.direct_ok = false;
            if std::env::var_os("BECF_PRESENT_LOG").is_some() {
                eprintln!(
                    "[present] direct=failed attached={attached} swapped={swapped}；\
                     正式版禁止回退 CPU softbuffer 出最终帧"
                );
            }
            return false;
        }

        self.fb.emit_present(hwnd, cw, ch, true);
        if std::env::var_os("BECF_PRESENT_LOG").is_some() {
            eprintln!(
                "[present] mode=swapbuffers direct=1 cpu_composed={} readback={} hud={} hud_overlay_raster={}",
                self.fb.cpu_composited_pixels(),
                self.fb.cpu_readback_pixels(),
                self.fb.hud_composited_pixels(),
                hud_overlay_writes
            );
        }
        self.fb.clear_hud_overlay();
        true
    }

    /// GPU 场景通道帧（ocean / SceneGl）的 GPU 上屏：世界已由 GPU 渲染并回读到
    /// `fb.pixels`（HUD overlay 已合成），这里把整帧转成 RGBA8 纹理，在 gl_fixed 的
    /// 可见窗上下文里铺满四边后 `SwapBuffers`（GPU 上屏，不落 CPU softbuffer）。
    /// 返回 true 表示已上屏。
    fn present_frame_texture_gpu(&mut self) -> bool {
        let Some((hwnd, cw, ch)) = self.visible_hwnd_and_size() else {
            return false;
        };
        let (w, h) = (self.fb.width, self.fb.height);
        if w == 0 || h == 0 {
            return false;
        }
        let rgba: Vec<u8> = match self.fb.pixels_for_read("present_frame_texture_gpu") {
            Ok(px) => {
                let mut v = Vec::with_capacity(px.len() * 4);
                for &c in px.iter() {
                    v.push(((c >> 16) & 0xFF) as u8);
                    v.push(((c >> 8) & 0xFF) as u8);
                    v.push((c & 0xFF) as u8);
                    v.push(255);
                }
                v
            }
            Err(e) => {
                eprintln!("[present] GPU 场景帧上屏失败：{e}");
                return false;
            }
        };
        let (wf, hf) = (w as f32, h as f32);
        let mut attached = false;
        let mut drawn = false;
        let mut swapped = false;
        let raster = self.fb.with_raster_mut(|r| {
            if !r.attach_visible_hwnd(hwnd as *mut std::ffi::c_void) {
                return;
            }
            attached = true;
            r.set_direct_render(true);
            // 本帧没往 gl_fixed 排过三角形：显式 begin 建立正交投影 + 清默认 FB。
            r.begin(w as i32, h as i32, &[], (0.0, 0.0, wf, hf));
            if r.upload_hud_layer(w as u32, h as u32, &rgba) {
                drawn = r.draw_hud_quad(0.0, 0.0, wf, hf, wf, hf);
            }
            r.finish_frame_no_readback();
            swapped = r.swap_present();
        });
        if raster.is_none() || !attached || !drawn || !swapped {
            self.fb.with_raster_mut(|r| r.set_direct_render(false));
            self.direct_ok = false;
            if std::env::var_os("BECF_PRESENT_LOG").is_some() {
                eprintln!(
                    "[present] scene-texture failed attached={attached} drawn={drawn} swapped={swapped}"
                );
            }
            return false;
        }
        self.fb.emit_present(hwnd, cw, ch, true);
        if std::env::var_os("BECF_PRESENT_LOG").is_some() {
            eprintln!("[present] mode=swapbuffers scene_texture=1 direct=1 size={w}x{h}");
        }
        true
    }

    #[cfg(not(target_os = "android"))]
    fn present_softbuffer(&mut self) {
        let Some(s) = &mut self.surface else { return };
        let Some(w) = &self.window else { return };
        let size = w.inner_size();
        let (pw, ph) = (size.width as usize, size.height as usize);
        if pw == 0 || ph == 0 {
            return;
        }
        let Ok(mut buf) = s.buffer_mut() else { return };
        if pw == self.fb.width && ph == self.fb.height {
            buf.copy_from_slice(&self.fb.pixels);
        } else {
            // G16：高 DPI/超采样下采样用双线性，禁止最近邻放大。
            self.scratch.resize(pw * ph, 0);
            bilinear_scale_u32(
                &self.fb.pixels,
                self.fb.width,
                self.fb.height,
                &mut self.scratch,
                pw,
                ph,
            );
            buf.copy_from_slice(&self.scratch);
        }
        let _ = buf.present();
    }

    /// Android：不做 CPU 帧拷贝冒充 GPU 出图（红线）。游戏帧 EGL 呈现是 GAP。
    #[cfg(target_os = "android")]
    fn present_softbuffer(&mut self) {
        // no-op：最终画面必须走 EGL/GLES；此处禁止把 fb 像素经 CPU 上屏。
    }

    /// 呈现路径切换日志（只在实际切换时打一行，避免刷屏）。
    fn log_present_mode(&mut self, direct: bool) {
        self.frame_no = self.frame_no.wrapping_add(1);
        let mode: &'static str = if direct { "swap" } else { "cpu" };
        if mode != self.present_mode {
            eprintln!(
                "[fr] mode-switch from={} to={} direct_enabled={} direct_ok={}",
                self.present_mode, mode, self.direct_enabled, self.direct_ok
            );
            self.present_mode = mode;
        }
    }

    /// 正式版没有 `App::sync_play_cursor_grab`，这里补齐：窗口在前台就隐藏并锁定光标，
    /// 失焦/抓帧自动化则释放。否则包内 exe 光标常显，`mouse_delta` 也没有原始设备来源。
    fn sync_cursor_grab(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let skip = self.capture.is_some()
            || std::env::var_os("BECF_EDITOR_NO_CURSOR_LOCK").is_some();
        let want = cursor_grab_wanted(self.focused, self.capture.is_some(), skip);
        if want == self.cursor_grabbed {
            return;
        }

        let _ = window.set_cursor_visible(!want);
        let mode = if want {
            CursorGrabMode::Locked
        } else {
            CursorGrabMode::None
        };
        let mut result = window.set_cursor_grab(mode);
        // 个别 Windows 驱动不支持 Locked，退到 Confined；光标仍隐藏，至少能拿到设备位移。
        if want && result.is_err() {
            result = window.set_cursor_grab(CursorGrabMode::Confined);
        }
        self.cursor_grabbed = want && result.is_ok();
        // 抓取切换必然伴随光标跳变：丢掉上一帧位移，避免被当成一次视角甩动。
        self.input.mouse_delta = Vec2::ZERO;
        self.input.raw_delta = Vec2::ZERO;
        self.input.raw_seen = false;
        if want {
            self.input.mouse = Vec2::new(self.cfg.width * 0.5, self.cfg.height * 0.5);
        }
        eprintln!(
            "[input] play_grab={}{} focused={} result={:?}",
            if want { "locked" } else { "released" },
            if skip { " (capture/no-cursor-lock skipped)" } else { "" },
            self.focused,
            result.as_ref().err()
        );
    }

    fn frame(&mut self) {
        let now = Instant::now();
        // 固定 60Hz 节拍：软件光栅单帧约 3ms，若不加节拍会空转到 300fps，
        // 白烧一个 CPU 核并和编辑器/其他进程抢时间，表现为“卡”。
        if now < self.next_frame {
            return;
        }
        self.next_frame = now + Duration::from_micros(16_667);
        let raw_dt = now.duration_since(self.last).as_secs_f32();
        self.last = now;
        let dt = raw_dt.clamp(0.0, 0.05);
        self.time += dt;

        self.fps_acc += raw_dt;
        self.fps_frames += 1;
        if self.fps_acc >= 0.25 {
            self.fps = self.fps_frames as f32 / self.fps_acc;
            self.fps_acc = 0.0;
            self.fps_frames = 0;
        }

        if self.restore_pending {
            self.restore_pending = false;
            if let Some(w) = &self.window {
                restore_and_foreground(w);
            }
        }

        // 正式版没有编辑器状态栏，把实时 fps 写进标题栏（每 0.5s 一次），
        // 便于用户肉眼判断是 CPU 软件光栅慢，还是系统被别的进程占满。
        if self.last_title.elapsed() >= Duration::from_millis(500) {
            self.last_title = Instant::now();
            if let Some(w) = &self.window {
                w.set_title(&format!("{} · {:.0} fps", self.cfg.title, self.fps));
            }
            if std::env::var_os("BECF_RENDER_STATS").is_some() {
                eprintln!(
                    "[play] fps={:.1} frame_ms={:.2} backend={} fb={}x{}",
                    self.fps,
                    1000.0 / self.fps.max(1.0),
                    self.backend_label,
                    self.fb.width,
                    self.fb.height
                );
            }
        }

        let w = self.fb.width as f32;
        let h = self.fb.height as f32;
        // GPU 直显：必须在本帧任何 GPU flush 之前开启，flush 才会跳过整帧回读。
        // attach 探测失败 = fatal（正式版不允许静默回退 CPU 出最终帧）。
        let capture_on = self
            .cfg
            .capture
            .as_ref()
            .map_or(false, |c| c.enabled);
        // GPU 场景通道帧（有 Mesh 的世界 / 挂了 Sky·Water·ProceduralMesh 的 FX 场景）：
        // 世界由 EditorSceneRenderer::try_gpu_scene 在自带 GL 上下文里出图并回读到
        // fb.pixels（ocean / SceneGl）。此类帧：
        //   * 不走 framebuffer 直显契约（否则 CPU pixels 写入被跳过 → 正式包黑屏）；
        //   * 不走 play 自己的天空 pass（GPU 场景通道自带天空，重复画还会让 gl_fixed 队列
        //     与回读互相覆盖）；
        //   * 上屏走「整帧纹理 + 可见窗 swap」（GPU 上屏，不落 CPU softbuffer）。
        // 2026-12-16：海岸场景正式包实跑发现以上三条，见 docs/3d/阴影与水面接线-20261215.md §20。
        let gpu_scene_frame = self.game.host_gpu_scene_frame();
        let direct_expected = self.direct_enabled && !capture_on;
        if direct_expected {
            if !self.direct_probed {
                self.direct_probed = true;
                self.direct_ok = self.probe_direct_attach();
                if !self.direct_ok {
                    eprintln!(
                        "[render] fatal: 直显 attach 失败（GL 上下文无法绑到可见主窗）；\
                         正式版禁止回退 CPU softbuffer 出最终帧"
                    );
                    self.exited = true;
                    return;
                }
            }
            if self.direct_ok && !gpu_scene_frame {
                self.fb.set_direct_present(true);
            }
        }

        if gpu_scene_frame {
            // GPU 场景通道帧用 fb.pixels 当当前帧有效缓冲（世界 blit / HUD 合成都写它），
            // 必须是「非直显」契约；上一帧若开过直显这里显式关掉。
            self.fb.set_direct_present(false);
        }

        if let Some(sess) = self.capture.as_ref() {
            sess.begin_frame_trace(&mut self.fb);
        }
        self.fb.clear(BG_DEEP);

        // ── P0-SKY：先天空，再 grid/实体（与 Scene 同一个 GPU sky pass） ──
        // 相机用 Game 的 game_camera()，MVP 与 Scene 同口径（EditorSceneRenderer::view_proj）。
        // GPU 场景通道帧跳过：世界通道自己出天空（ocean shader 天空 / SceneGl 天空 pass），
        // 这里再画一遍既重复，又会把三角形塞进 gl_fixed 队列与回读互相覆盖。
        if !gpu_scene_frame {
        if let Some(cam) = self.game.game_camera() {
            let vp = Rect::new(0.0, 0.0, self.fb.width as f32, self.fb.height as f32);
            // 正式包（game-only）没有 `editor_render`，这里按同一口径现算 MVP：
            // 全屏 vp ⇒ viewport_matrix 为恒等，直接 look_at × perspective。
            // （与 `EditorSceneRenderer::view_proj` 同公式，改那边要同步改这里。）
            let aspect = if vp.h > 1e-6 { vp.w / vp.h } else { 1.0 };
            let view = becf_core::math::Mat4::look_at(cam.eye, cam.target, cam.up);
            let mvp = becf_core::math::Mat4::perspective(cam.fov_y, aspect, 0.1, 1000.0).mul(&view);
            let root = std::env::var("BECF_PROJECT_ROOT").ok().map(std::path::PathBuf::from);
            let stats = crate::skybox::draw_skybox(
                &mut self.fb,
                &self.game.effective_sky(),
                &mvp,
                [cam.eye.x, cam.eye.y, cam.eye.z],
                850.0,
                root.as_deref(),
            );
            self.sky_mode = stats.mode;
            self.sky_tris = stats.tris;
            if let Some(f) = &stats.fatal {
                eprintln!("[skybox] {f}");
            }
        }
        } // if !gpu_scene_frame

        // ── 3D 世界：正式版唯一接缝（sky 之后、HUD overlay 之前） ──
        // HUD overlay 是独立的透明层，3D 三角画进去不参与合成，所以必须先画主帧。
        self.fb.clear_depth();
        let world_cam = self.game.game_camera();
        let full_rect = Rect::new(
            0.0,
            0.0,
            self.fb.width as f32,
            self.fb.height as f32,
        );
        self.game.draw_world_3d(&mut self.fb, full_rect, world_cam.as_ref());
        // 本帧世界是否真的由 GPU 场景通道接管（ocean / SceneGl 出图并已 blit 进 fb.pixels）。
        let gpu_scene_drawn = gpu_scene_frame && self.game.gpu_scene_active();
        if gpu_scene_frame && !gpu_scene_drawn {
            // 预计走 GPU 通道但本帧没接管（例：Mesh 资源缺失 → plan 空）：世界走的是
            // CPU 路径（draw_with_projection 自己会画天空），直显契约下 CPU 像素无效，
            // 这里把 framebuffer 切回非直显，末尾按 CPU 帧合成 + softbuffer 上屏。
            self.fb.set_direct_present(false);
        }

        // ── P0-PHYS：物理推进 + GPU 盒绘制（Play 与 `--capture` 同一条路径）──
        if let Some(cam) = self.game.game_camera() {
            self.phys_frame(dt, &cam);
        }

        let mut want_resume = false;
        let mut want_exit = false;
        // 直显下主帧 CPU 像素写入会被丢弃：游戏 HUD（2D 文字/矩形）必须落在
        // HUD overlay 透明层，帧末由 GPU 叠四边形后再 swap（与编辑器 Play 同一口径）。
        self.fb.begin_hud_overlay();
        {
            let mut ctx = FrameCtx {
                dt,
                time: self.time,
                frame: 0,
                input: &self.input,
                fb: &mut self.fb,
                font: &mut self.font,
                rect: Rect::new(0.0, 0.0, w, h),
                playing: true,
                paused: self.paused,
                editor: false,
                request_exit: false,
                request_resume: false,
                request_settlement: false,
                editor_gizmo_drag: false,
                // 独立播放器：主画面归宿主。
                world_source: crate::game::WorldSource::Host,
                editor_view: None,
                editor_near_far: (0.1, 1000.0),
            };
            self.game.update(&mut ctx);
            want_resume = ctx.request_resume;
            want_exit = ctx.request_exit;
        }
        self.fb.end_hud_overlay();

        // 3D 资产线：Host 独立播放时让 AudioListener 跟随相机、声源跟随实体。
        // （编辑器 Game 视图由 level_game.rs 自己的 AudioRuntime 处理。）
        let host_eye = self
            .game
            .game_camera()
            .map(|c| [c.eye.x, c.eye.y, c.eye.z]);
        if let Some(world) = self.game.scene_world() {
            self.audio.sync_from_world(world, host_eye);
        }

        if want_resume {
            self.paused = false;
        }
        if want_exit {
            self.exited = true;
            return;
        }
        if self.input.just_pressed(Key::P) {
            self.paused = !self.paused;
        }
        if self.input.just_pressed(Key::Escape) {
            self.exited = true;
            return;
        }


        self.fb.flush_external();
        // 最终出帧：GPU 直显成功即跳过 softbuffer；失败则 fatal（不回退 CPU）。
        if direct_expected && self.direct_ok {
            let presented = if gpu_scene_frame {
                self.fb.composite_hud_overlay();
                if gpu_scene_drawn {
                    // GPU 场景通道帧：整帧纹理 + 可见窗 swap（GPU 上屏）。
                    self.present_frame_texture_gpu()
                } else {
                    // 预期 GPU 通道但本帧没接管：世界是 CPU 路径画的，整帧已在 fb.pixels。
                    self.present_softbuffer();
                    true
                }
            } else {
                self.try_direct_present()
            };
            if !presented {
                eprintln!(
                    "[render] fatal: 直显 swap 失败；正式版不回退 CPU softbuffer，请求退出"
                );
                self.exited = true;
                return;
            }
        } else {
            // 诊断后端（rust/cpp）/抓帧会话：CPU 合成 + softbuffer 仅供离线诊断。
            self.fb.composite_hud_overlay();
            self.present_softbuffer();
        }
        // 离屏抓帧（正式版无头出帧）：目标帧写 PNG + JSON，默认出帧即退。
        if let Some(session) = self.capture.as_mut() {
            if session.tick() {
                let backend = self
                    .fb
                    .gpu_kind()
                    .or_else(|| self.fb.external_backend())
                    .unwrap_or("rust")
                    .to_string();
                let source = self.game.capture_source();
                // 独立游戏运行时没有编辑器相机上下文：传 None，CLI/env 相机仍生效。
                match session.write_capture(&mut self.fb, source, &backend, None) {
                    Ok(art) => {
                        eprintln!(
                            "[capture] frame={} backend={} png={} json={}",
                            art.frame,
                            art.backend,
                            art.png.display(),
                            art.json.display()
                        );
                        crate::runlog::event(
                            "capture",
                            &[
                                ("frame", art.frame.to_string()),
                                ("png", art.png.display().to_string()),
                                ("json", art.json.display().to_string()),
                                ("backend", art.backend.clone()),
                            ],
                        );
                        let hold = std::env::args().any(|a| a == "--capture-hold");
                        if !hold {
                            eprintln!("[capture] 出帧即退（--capture-hold 可保留进程）");
                            crate::runlog::finish(0, "capture done");
                            std::process::exit(0);
                        }
                    }
                    Err(e) => eprintln!("[capture] 抓帧失败: {e}"),
                }
            }
        }

        self.log_present_mode(direct_expected && self.direct_ok);
        self.feed_runlog(direct_expected && self.direct_ok);
        self.input.begin_frame();
    }

    /// 运行日志逐帧喂入（与开发版同口径：帧号/后端/三角数/draw call/相机/黑屏）。
    fn feed_runlog(&mut self, direct_handled: bool) {
        let f = self.frame_no;
        let (w, h) = (self.fb.width, self.fb.height);
        let backend = self
            .fb
            .gpu_kind()
            .or_else(|| self.fb.external_backend())
            .unwrap_or("rust")
            .to_string();
        let present: &'static str = if self.capture.is_some() {
            "offscreen"
        } else if direct_handled {
            "swap"
        } else {
            "softbuffer"
        };
        crate::runlog::render_info(
            &backend,
            &self.fb.gpu_info_line().unwrap_or_default(),
            w,
            h,
            self.fb.aa_resolve_mode(),
            direct_handled,
            self.direct_enabled && self.direct_ok,
            present,
        );
        let (tris, draws) = if let Some(s) = self.fb.gpu_last_stats() {
            (s.tris, self.fb.gpu_draw_calls())
        } else if let Some(s) = self.fb.external_last_stats() {
            (s.tris, 0)
        } else {
            (0, 0)
        };
        let cam = self.game.game_camera();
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
        crate::runlog::frame(crate::runlog::FrameSample {
            frame: f,
            mode: if self.paused { "paused" } else { "play" },
            present,
            direct: direct_handled,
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
            sections: None,
        });
    }
}

impl ApplicationHandler for PlayApp {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let mut attrs = Window::default_attributes()
            .with_title(self.cfg.title.clone())
            .with_inner_size(winit::dpi::LogicalSize::new(self.cfg.width, self.cfg.height))
            .with_min_inner_size(winit::dpi::LogicalSize::new(880.0, 560.0));
        // G17：无边框 / 桌面全屏。
        if self.cfg.borderless {
            attrs = attrs.with_decorations(false);
        }
        if self.cfg.fullscreen {
            attrs = attrs.with_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
        }
        match el.create_window(attrs) {
            Ok(w) => {
                let w = Arc::new(w);
                self.window = Some(w.clone());
                self.restore_pending = true;
                if let Err(e) = self.rebuild_surface() {
                    eprintln!("[play] 创建绘制表面失败: {e}");
                    el.exit();
                    return;
                }
                self.sync_size();
                self.sync_cursor_grab();
                w.request_redraw();
            }
            Err(e) => {
                eprintln!("[play] 创建窗口失败: {e}");
                el.exit();
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                if !focused {
                    self.input.clear_all();
                    // 抓取失败时 cursor_grabbed 可能为 false，但光标仍被隐藏；
                    // 失焦必须无条件恢复，不能依赖 sync_cursor_grab 的幂等短路。
                    if let Some(w) = &self.window {
                        let _ = w.set_cursor_visible(true);
                        let _ = w.set_cursor_grab(CursorGrabMode::None);
                    }
                    self.cursor_grabbed = false;
                }
                self.sync_cursor_grab();
            }
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    self.sync_size();
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => self.sync_size(),
            WindowEvent::RedrawRequested => {
                self.frame();
                if self.exited {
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
            }
            WindowEvent::CursorMoved { position, .. } => {
                let pos = Vec2::new(
                    position.x as f32 / self.scale,
                    position.y as f32 / self.scale,
                );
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

    fn device_event(
        &mut self,
        _el: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        let DeviceEvent::MouseMotion { delta } = event else {
            return;
        };
        // 抓帧自动化只认时间线注入；真实鼠标抖动不能污染同一批帧。
        if self.capture.is_some() || !self.focused {
            return;
        }
        let s = if self.scale > 0.01 { self.scale } else { 1.0 };
        self.input
            .raw_motion((delta.0 as f32) / s, (delta.1 as f32) / s);
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let now = Instant::now();
        let target = self.next_frame;
        el.set_control_flow(ControlFlow::WaitUntil(target));
        if now >= target {
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
    }
}

/// 正式版启动入口；签名与开发版 `run` 一致，mainstream 只需切 import。
pub fn run(game: Box<dyn Game>, mut cfg: AppConfig) -> Result<(), String> {
    // G16/G17：CLI 覆盖（--aa/--render-scale/--res/--fullscreen/--borderless）。
    match RenderCli::from_args(std::env::args()) {
        Ok(cli) => {
            if let Some(aa) = cli.aa {
                cfg.aa_mode = aa;
            }
            if let Some(s) = cli.render_scale {
                cfg.render_scale = s;
            }
            if let Some((w, h)) = cli.res {
                cfg.width = w as f32;
                cfg.height = h as f32;
                cfg.res = Some((w, h));
            }
            cfg.fullscreen |= cli.fullscreen;
            cfg.borderless |= cli.borderless;
        }
        Err(e) => return Err(e),
    }

    #[cfg(not(target_os = "android"))]
    let el = EventLoop::new().map_err(|e| e.to_string())?;
    // Android：winit 要求用 EventLoopBuilderExtAndroid 注入 android-activity 的 AndroidApp。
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
    el.set_control_flow(ControlFlow::WaitUntil(
        Instant::now() + Duration::from_millis(8),
    ));
    // GPU/诊断后端初始化失败时在此返回 Err（mainstream 以非 0 退出），
    // 不会进入事件循环、不会创建窗口或出帧。
    let mut app = PlayApp::new(game, cfg)?;

    // G 线启动期 dump（--dump-scene/--dump-scripts）：正式版外壳也必须支持，
    // 写完即退出，避免无窗口自动化验收挂在事件循环里。
    if let Some(capture_cfg) = app.cfg.capture.as_ref() {
        if capture_cfg.dump_scene.is_some() || capture_cfg.dump_scripts.is_some() {
            let session = CaptureSession::new(capture_cfg.clone());
            let source = app.game.capture_source();
            if let Err(e) = session.write_startup_dumps(source) {
                eprintln!("[capture] 启动 dump 失败: {e}");
            }
            return Ok(());
        }
    }

    el.run_app(&mut app).map_err(|e| e.to_string())
}

#[cfg(test)]
mod render_gate_tests {
    use super::{classify_backend, cursor_grab_wanted, BackendKind};

    #[test]
    fn game_cursor_grab_requires_focus_and_real_window() {
        assert!(cursor_grab_wanted(true, false, false));
        assert!(!cursor_grab_wanted(false, false, false), "失焦必须释放光标");
        assert!(!cursor_grab_wanted(true, true, false), "抓帧会话不得锁光标");
        assert!(!cursor_grab_wanted(true, false, true), "自动化跳过不得锁光标");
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
    fn rust_cpp_require_env_explicit() {
        assert!(matches!(
            classify_backend("rust", true),
            Ok(BackendKind::RustDiagnostic)
        ));
        assert!(matches!(
            classify_backend("cpp", true),
            Ok(BackendKind::CppDiagnostic)
        ));
        assert!(classify_backend("rust", false).is_err());
        assert!(classify_backend("cpp", false).is_err());
    }

    #[test]
    fn unknown_backend_is_fatal() {
        assert!(classify_backend("vulkan", true).is_err());
        assert!(classify_backend("nope", false).is_err());
    }
}

/// P0-PHYS 演示世界：地面 + 墙 + 平台 + 玩家（Rigidbody + BoxCollider）。
///
/// 触发条件：`BECF_PLAY_PHYSICS=1` 或 CLI `--physics-demo`；另可用
/// 音频 clip 相对路径的解析根（`BECF_PROJECT_ROOT` → `BECF_GAMES_ROOT` → cwd）。
fn audio_project_root() -> std::path::PathBuf {
    for k in ["BECF_PROJECT_ROOT", "BECF_GAMES_ROOT"] {
        if let Ok(v) = std::env::var(k) {
            if !v.trim().is_empty() {
                return std::path::PathBuf::from(v);
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}
/// `BECF_PLAY_SCENE=<xxx.bscene>` 直接拿场景里的刚体/碰撞体跑物理。
fn phys_world_init() -> (Option<crate::entity::EntityWorld>, Option<crate::entity::EntityId>) {
    use crate::entity::{ColliderComp, EntityKind, EntityWorld, RigidbodyComp};
    if let Ok(path) = std::env::var("BECF_PLAY_SCENE") {
        match crate::scene_io::load_world_from_path(std::path::Path::new(&path)) {
            Ok(mut w) => {
                crate::physics_runtime::unify_legacy_physics(&mut w);
                let player = w
                    .entities
                    .iter()
                    .find(|e| e.rigidbodies.iter().any(|rb| rb.enabled))
                    .map(|e| e.id);
                eprintln!("[phys] 场景物理已加载 {}（刚体 {} 个）", path, player.is_some() as u32);
                return (Some(w), player);
            }
            Err(e) => eprintln!("[phys] BECF_PLAY_SCENE 读失败：{e}"),
        }
    }
    let demo = std::env::var("BECF_PLAY_PHYSICS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
        || std::env::args().any(|a| a == "--physics-demo");
    if !demo {
        return (None, None);
    }
    let mut w = EntityWorld::new("phys_demo");
    let ground = w.insert("ground", "Ground", EntityKind::default());
    if let Some(e) = w.get_mut(ground) {
        e.transform.pos = [0.0, -0.5, 0.0];
        e.colliders.push(ColliderComp {
            shape: crate::entity::ColliderShape::Box,
            size: [20.0, 1.0, 20.0],
            friction: 0.6,
            ..Default::default()
        });
    }
    let wall = w.insert("wall", "Wall", EntityKind::default());
    if let Some(e) = w.get_mut(wall) {
        e.transform.pos = [3.0, 1.0, 0.0];
        e.colliders.push(ColliderComp {
            shape: crate::entity::ColliderShape::Box,
            size: [0.5, 3.0, 6.0],
            ..Default::default()
        });
    }
    let plat = w.insert("platform", "Platform", EntityKind::default());
    if let Some(e) = w.get_mut(plat) {
        e.transform.pos = [-2.5, 1.0, 0.0];
        e.colliders.push(ColliderComp {
            shape: crate::entity::ColliderShape::Box,
            size: [2.0, 0.3, 2.0],
            ..Default::default()
        });
    }
    let player = w.insert("player", "Player", EntityKind::default());
    if let Some(e) = w.get_mut(player) {
        e.transform.pos = [0.0, 4.0, 0.0];
        e.rigidbodies.push(RigidbodyComp::default());
        e.colliders.push(ColliderComp {
            shape: crate::entity::ColliderShape::Box,
            size: [1.0, 1.0, 1.0],
            ..Default::default()
        });
    }
    eprintln!("[phys] 演示世界：ground/wall/platform/player（player y=4 自由落体 → 起跳）");
    (Some(w), Some(player))
}

/// 世界 AABB → 12 个 GPU 三角（每面两片，颜色按面微调以便分辨朝向）。
fn draw_aabb_tris(
    fb: &mut becf_core::framebuffer::Framebuffer,
    mvp: &becf_core::math::Mat4,
    a: &crate::physics_runtime::Aabb,
    rgb: u32,
) {
    use becf_core::math::Vec3;
    let c = |d: f32| -> u32 {
        let f = 0.75 + 0.25 * d;
        becf_core::color::rgb(
            (((rgb >> 16) & 0xFF) as f32 * f) as u8,
            (((rgb >> 8) & 0xFF) as f32 * f) as u8,
            ((rgb & 0xFF) as f32 * f) as u8,
        )
    };
    let p = |i: usize| {
        Vec3::new(
            if i & 1 == 0 { a.min[0] } else { a.max[0] },
            if i & 2 == 0 { a.min[1] } else { a.max[1] },
            if i & 4 == 0 { a.min[2] } else { a.max[2] },
        )
    };
    // 六个面：各取 4 角（0..7 位编码 x/y/z）
    let faces: [[usize; 4]; 6] = [
        [0, 2, 6, 4], // -x
        [1, 5, 7, 3], // +x
        [0, 4, 5, 1], // -y
        [2, 3, 7, 6], // +y
        [0, 1, 3, 2], // -z
        [4, 6, 7, 5], // +z
    ];
    for (fi, f) in faces.iter().enumerate() {
        let col = c(if fi % 2 == 0 { 0.0 } else { 1.0 });
        fb.tri_world_g(
            mvp,
            p(f[0]),
            col,
            p(f[1]),
            col,
            p(f[2]),
            col,
        );
        fb.tri_world_g(
            mvp,
            p(f[0]),
            col,
            p(f[2]),
            col,
            p(f[3]),
            col,
        );
    }
}