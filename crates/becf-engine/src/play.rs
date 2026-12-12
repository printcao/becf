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
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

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
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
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

        Ok(PlayApp {
            cfg,
            game,
            window: None,
            surface: None,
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
        })
    }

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
        if let Some(s) = &mut self.surface {
            if let (Some(nw), Some(nh)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
                let _ = s.resize(nw, nh);
            }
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
            if self.direct_ok {
                self.fb.set_direct_present(true);
            }
        }

        self.fb.clear(BG_DEEP);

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
                editor_view: None,
                editor_near_far: (0.1, 1000.0),
            };
            self.game.update(&mut ctx);
            want_resume = ctx.request_resume;
            want_exit = ctx.request_exit;
        }
        self.fb.end_hud_overlay();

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
            if !self.try_direct_present() {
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
        self.log_present_mode(direct_expected && self.direct_ok);
        self.input.begin_frame();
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

    let el = EventLoop::new().map_err(|e| e.to_string())?;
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
    use super::{classify_backend, BackendKind};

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
