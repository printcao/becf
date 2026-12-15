//! G 线：命令行抓帧、场景/脚本 dump、日志落盘与默认关闭的帧调度。
//!
//! 依赖方向：本模块只依赖 `becf-core`，不认识 `becf-engine`。engine 侧实现
//! [`CaptureSource`]，并通过 `Game::capture_source` 暴露给 app 帧循环。
//!
//! 零开销口径：
//! - 未传任何 `--capture*` / `--dump-*` / `--log-file` 时，`CaptureConfig::from_args`
//!   仍只在启动时解析一次；app 中仅保留 `if self.capture.is_some()` 这一个每帧分支。
//! - 不做每帧节点遍历、像素遍历、JSON 序列化或文件 IO。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use becf_core::framebuffer::{Framebuffer, NodeWriteTrace};
use becf_core::render_report::{
    SceneDump, ScriptDump, DEFAULT_OVERLAP_TOP_N, REPORT_SCHEMA,
};

/// 无头抓帧相机覆盖环境变量：`eye xyz,target xyz`（顺序与 `--capture-cam` 相同）。
/// CLI 显式传参优先于该环境变量；二者都没有时才回退到编辑器当前相机。
pub const CAPTURE_CAMERA_ENV: &str = "BECF_CAPTURE_CAMERA";

/// 抓帧视图选择：`--capture-view scene|game|both`（env 别名 `BECF_EDITOR_DUMP_VIEW`）。
///
/// `scene` = 编辑态相机看到的中心视口（Scene 标签），`game` = Play 视图（Game 标签，会跑
/// `Game::update`），`both` = 同一进程内先抓 scene 再切 Game 标签跑几帧抓 game，产出两份。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureView {
    #[default]
    Scene,
    Game,
    Both,
}

impl CaptureView {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "scene" | "editor" => Some(CaptureView::Scene),
            "game" | "play" => Some(CaptureView::Game),
            "both" | "all" => Some(CaptureView::Both),
            _ => None,
        }
    }

    /// 本次要抓的视图序列（`both` 展开成 scene → game）。
    pub fn queue(self) -> Vec<CaptureView> {
        match self {
            CaptureView::Both => vec![CaptureView::Scene, CaptureView::Game],
            v => vec![v],
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            CaptureView::Scene => "scene",
            CaptureView::Game => "game",
            CaptureView::Both => "both",
        }
    }
}

/// 抓帧与诊断 dump 的启动配置。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CaptureConfig {
    /// 是否启用帧抓取。`--capture <png>` 出现即启用。
    pub enabled: bool,
    pub png: Option<PathBuf>,
    pub json: Option<PathBuf>,
    /// 跑到第 N 帧再抓；默认 30。
    pub after: u64,
    /// 6 个浮点：eye xyz, target xyz。
    pub camera: Option<[f32; 6]>,
    pub dump_scene: Option<PathBuf>,
    pub dump_scripts: Option<PathBuf>,
    pub log_file: Option<PathBuf>,
    pub overlap_top_n: usize,
    /// 抓哪个视图（`--capture-view`，env 别名 `BECF_EDITOR_DUMP_VIEW`）。默认 `scene`。
    pub view: CaptureView,
}

impl CaptureConfig {
    /// 从进程参数解析 G 线 CLI。未知参数忽略，避免影响既有 launcher/mainstream。
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut cfg = Self {
            after: 30,
            overlap_top_n: DEFAULT_OVERLAP_TOP_N,
            ..Self::default()
        };
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            let (key, inline_value) = if let Some((k, v)) = arg.split_once('=') {
                (k.to_string(), Some(v.to_string()))
            } else {
                (arg.clone(), None)
            };
            let mut next_value = |inline: Option<String>| -> Result<String, String> {
                if let Some(v) = inline {
                    Ok(v)
                } else {
                    iter.next().ok_or_else(|| format!("{key} 缺少参数值"))
                }
            };

            match key.as_str() {
                "--capture" => {
                    cfg.enabled = true;
                    cfg.png = Some(PathBuf::from(next_value(inline_value)?));
                }
                "--capture-json" => {
                    cfg.json = Some(PathBuf::from(next_value(inline_value)?));
                }
                "--capture-after" => {
                    let v = next_value(inline_value)?;
                    cfg.after = v
                        .parse::<u64>()
                        .map_err(|e| format!("--capture-after 必须是非负整数：{v:?} ({e})"))?;
                }
                "--capture-cam" => {
                    let v = next_value(inline_value)?;
                    cfg.camera = Some(parse_camera(&v)?);
                }
                "--dump-scene" => {
                    cfg.dump_scene = Some(PathBuf::from(next_value(inline_value)?));
                }
                "--capture-view" => {
                    let v = next_value(inline_value)?;
                    cfg.view = CaptureView::parse(&v).ok_or_else(|| {
                        format!("--capture-view 只接受 scene|game|both，收到 {v:?}")
                    })?;
                }
                "--dump-scripts" => {
                    cfg.dump_scripts = Some(PathBuf::from(next_value(inline_value)?));
                }
                "--log-file" => {
                    cfg.log_file = Some(PathBuf::from(next_value(inline_value)?));
                }
                "--capture-overlap-n" => {
                    let v = next_value(inline_value)?;
                    cfg.overlap_top_n = v
                        .parse::<usize>()
                        .map_err(|e| format!("--capture-overlap-n 必须是正整数：{v:?} ({e})"))?;
                    if cfg.overlap_top_n == 0 {
                        return Err("--capture-overlap-n 必须 >=1".into());
                    }
                }
                _ => {}
            }
        }

        // CLI 未显式给相机时，回退到环境变量 BECF_CAPTURE_CAMERA（同口径 6 个浮点）。
        // CLI 优先；env 非法直接报错，避免静默写出 null 相机。
        cfg.camera = merge_camera_env(
            cfg.camera,
            std::env::var(CAPTURE_CAMERA_ENV).ok().as_deref(),
        )?;

        if cfg.enabled && cfg.png.is_none() {
            return Err("--capture 已启用但缺少 PNG 路径".into());
        }
        // 编辑器 dump 环境变量别名：`BECF_EDITOR_DUMP_VIEW=scene|game|both`。
        // 优先级低于 CLI（`--capture-view` 显式给了就用 CLI 的）。
        if cfg.view == CaptureView::Scene {
            if let Ok(spec) = std::env::var("BECF_EDITOR_DUMP_VIEW") {
                if !spec.trim().is_empty() {
                    cfg.view = CaptureView::parse(&spec).ok_or_else(|| {
                        format!(
                            "BECF_EDITOR_DUMP_VIEW 只接受 scene|game|both，收到 {spec:?}"
                        )
                    })?;
                }
            }
        }
        Ok(cfg)
    }

    /// 把相机覆盖写入既有 `BECF_CAM` 环境变量。
    ///
    /// 必须在 `EngineGame::new()` 之前调用；engine 既有解析点为
    /// `crates/becf-engine/src/game.rs:294-311`，draw 期兜底在 `:967-971`。
    pub fn apply_camera_env(&self) {
        if let Some(cam) = self.camera {
            std::env::set_var(
                "BECF_CAM",
                format!(
                    "{},{},{},{},{},{}",
                    cam[0], cam[1], cam[2], cam[3], cam[4], cam[5]
                ),
            );
        }
    }

    /// 若显式传入 `--log-file`，把进程 stdout/stderr 句柄重定向到该文件。
    ///
    /// 仅 Windows 实机入口需要；其它平台返回不支持错误，避免静默假装落盘。
    pub fn install_log_file(&self) -> Result<(), String> {
        let Some(path) = &self.log_file else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("创建日志目录 {} 失败: {e}", parent.display()))?;
            }
        }
        let file = fs::File::create(path)
            .map_err(|e| format!("创建日志文件 {} 失败: {e}", path.display()))?;
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            let err_file = file
                .try_clone()
                .map_err(|e| format!("复制日志文件句柄失败: {e}"))?;
            unsafe {
                SetStdHandle(STD_OUTPUT_HANDLE, file.as_raw_handle() as *mut core::ffi::c_void);
                SetStdHandle(STD_ERROR_HANDLE, err_file.as_raw_handle() as *mut core::ffi::c_void);
            }
            // 句柄交给 OS 进程生命周期持有；不能在函数结束时关闭。
            std::mem::forget(file);
            std::mem::forget(err_file);
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = file;
            Err("--log-file 当前仅实现 Windows 句柄重定向".into())
        }
    }
}

/// G16/G17：渲染与窗口 CLI 覆盖（`--aa/--render-scale/--res/--fullscreen/--borderless`）。
///
/// 数据-only：app.rs / play.rs 负责把它写进各自的 `AppConfig` 与 winit 窗口属性。
/// 未传的字段为 `None`/`false`，不覆盖配置文件。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RenderCli {
    /// off|msaa4|msaa8|ssaa2。
    pub aa: Option<String>,
    /// 3D 渲染比例（G16：clamp 到 1.0..=2.0）。
    pub render_scale: Option<f32>,
    /// 物理像素分辨率 `(w,h)`，如 1920x1080。
    pub res: Option<(u32, u32)>,
    pub fullscreen: bool,
    pub borderless: bool,
}

impl RenderCli {
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut cli = Self::default();
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            let (key, inline) = if let Some((k, v)) = arg.split_once('=') {
                (k.to_string(), Some(v.to_string()))
            } else {
                (arg.clone(), None)
            };
            let mut value = |inline: Option<String>| -> Result<String, String> {
                if let Some(v) = inline {
                    Ok(v)
                } else {
                    iter.next().ok_or_else(|| format!("{key} 缺少参数值"))
                }
            };
            match key.as_str() {
                "--aa" => {
                    let v = value(inline)?;
                    let norm = v.trim().to_ascii_lowercase();
                    if !matches!(norm.as_str(), "off" | "msaa4" | "msaa8" | "ssaa2") {
                        return Err(format!(
                            "--aa={v} 不支持（只认 off|msaa4|msaa8|ssaa2）"
                        ));
                    }
                    cli.aa = Some(norm);
                }
                "--render-scale" => {
                    let v = value(inline)?;
                    let f: f32 = v
                        .parse()
                        .map_err(|e| format!("--render-scale 必须是数字：{v:?} ({e})"))?;
                    if !f.is_finite() {
                        return Err("--render-scale 必须是有限数".into());
                    }
                    // G16：3D 不得降采样；超采样上限 2.0。
                    cli.render_scale = Some(f.clamp(1.0, 2.0));
                }
                "--res" => {
                    let v = value(inline)?;
                    cli.res = Some(parse_res(&v)?);
                }
                "--fullscreen" => cli.fullscreen = true,
                "--borderless" => cli.borderless = true,
                _ => {}
            }
        }
        Ok(cli)
    }
}

/// 解析 `WxH`（x/X/× 分隔），要求正整数。
pub fn parse_res(s: &str) -> Result<(u32, u32), String> {
    let sep = s
        .find(['x', 'X', '×'])
        .ok_or_else(|| format!("--res 格式应为 WxH（如 1920x1080），收到 {s:?}"))?;
    let w: u32 = s[..sep]
        .trim()
        .parse()
        .map_err(|_| format!("--res 宽度非法：{s:?}"))?;
    let h: u32 = s[sep + 1..]
        .trim()
        .parse()
        .map_err(|_| format!("--res 高度非法：{s:?}"))?;
    if w == 0 || h == 0 {
        return Err("--res 宽高必须为正".into());
    }
    Ok((w, h))
}

fn parse_camera(s: &str) -> Result<[f32; 6], String> {
    parse_camera_named("--capture-cam", s)
}

/// 解析 6 个逗号分隔浮点（eye xyz + target xyz）。`source` 仅用于错误信息，
/// 让 CLI 与环境变量两条来源都能报出自己的名字。
fn parse_camera_named(source: &str, s: &str) -> Result<[f32; 6], String> {
    let parts: Vec<&str> = s.split(',').map(str::trim).collect();
    if parts.len() != 6 {
        return Err(format!("{source} 需要 6 个逗号分隔浮点，实际 {} 段", parts.len()));
    }
    let mut out = [0.0f32; 6];
    for (i, p) in parts.iter().enumerate() {
        let v = p
            .parse::<f32>()
            .map_err(|e| format!("{source} 第 {} 个值 {p:?} 不是浮点: {e}", i + 1))?;
        if !v.is_finite() {
            return Err(format!("{source} 第 {} 个值必须有限", i + 1));
        }
        out[i] = v;
    }
    Ok(out)
}

/// CLI/env 相机合并：CLI 显式值优先；否则解析 `BECF_CAPTURE_CAMERA`。
///
/// `env_value` 由调用方从进程环境读取，抽成纯函数便于单测（避免并行测试
/// 直接改全局环境变量产生竞争）。
pub fn merge_camera_env(
    cli: Option<[f32; 6]>,
    env_value: Option<&str>,
) -> Result<Option<[f32; 6]>, String> {
    if cli.is_some() {
        return Ok(cli);
    }
    match env_value {
        Some(raw) if !raw.trim().is_empty() => {
            Ok(Some(parse_camera_named(CAPTURE_CAMERA_ENV, raw)?))
        }
        _ => Ok(None),
    }
}

/// engine 侧实现的诊断数据源。engine 不直接依赖 engine。
pub trait CaptureSource {
    /// 启动后一次性 dump 场景节点树。
    fn scene_dump(&mut self) -> Option<SceneDump> {
        None
    }

    /// 启动后一次性 dump 脚本装载/编译/绑定/能力位。
    fn script_dump(&mut self) -> Option<ScriptDump> {
        None
    }

    /// 抓帧时由游戏侧提供报告。
    ///
    /// 实现方应在游戏完成本帧绘制、`flush_queue` 和世界缓冲放大之后调用；
    /// 像素统计必须来自真实帧缓冲/写入者钩子。无法提供的字段保留 `None`。
    fn capture_report(
        &mut self,
        _frame: u64,
        _fb: &Framebuffer,
        _backend: &str,
        _camera: Option<[f32; 6]>,
        _trace: Option<&NodeWriteTrace>,
        _overlap_top_n: usize,
    ) -> Option<becf_core::render_report::RenderReport> {
        None
    }
}

/// 全局 capture source 工厂注册点（B 线按主控要求预留；G 线稍后提供 provider）。
///
/// 与 [`CaptureSession`] 每帧持有的 `&mut dyn CaptureSource` 不同：这里注册的是
/// **工厂函数**，供启动期 / 诊断命令在没有现成 `&mut CaptureSource` 时取用。
/// `OnceLock` 保证重复注册以第一次为准；当前不实现任何具体 provider。
static INSTALLED_CAPTURE_SOURCE: OnceLock<fn() -> Box<dyn CaptureSource>> = OnceLock::new();

/// 注册 capture source 工厂（G 线 provider 稍后实现，现在不硬编码依赖）。
pub fn install_capture_source(f: fn() -> Box<dyn CaptureSource>) {
    let _ = INSTALLED_CAPTURE_SOURCE.set(f);
}

/// 读取已注册的 capture source 工厂；未注册返回 `None`。
pub fn installed_capture_source() -> Option<&'static fn() -> Box<dyn CaptureSource>> {
    INSTALLED_CAPTURE_SOURCE.get()
}

/// 每帧抓帧调度器。仅在 `--capture` 时由 app 持有。
#[derive(Debug)]
pub struct CaptureSession {
    cfg: CaptureConfig,
    frame: u64,
    fired: bool,
    started_at: Option<Instant>,
    /// G16：实际 AA/采样/渲染比例（由 app/play 在 GPU 初始化后注入）。
    render_report: Option<becf_core::render_report::AaReport>,
}

impl CaptureSession {
    pub fn new(mut cfg: CaptureConfig) -> Self {
        if cfg.overlap_top_n == 0 {
            cfg.overlap_top_n = DEFAULT_OVERLAP_TOP_N;
        }
        Self {
            cfg,
            frame: 0,
            fired: false,
            started_at: Some(Instant::now()),
            render_report: None,
        }
    }

    /// G16：注入本会话的实际渲染 AA 报告（写进 capture-json 顶层 `render` 与每条 `how`）。
    pub fn set_render_report(&mut self, report: becf_core::render_report::AaReport) {
        self.render_report = Some(report);
    }

    pub fn frame(&self) -> u64 {
        self.frame
    }

    /// app 每帧调用一次；返回 true 表示本帧应抓图。
    pub fn tick(&mut self) -> bool {
        self.frame = self.frame.saturating_add(1);
        if self.fired {
            return false;
        }
        if self.frame >= self.cfg.after {
            self.fired = true;
            true
        } else {
            false
        }
    }

    pub fn config(&self) -> &CaptureConfig {
        &self.cfg
    }

    /// 重新武装：`--capture-view both` 抓完 scene 后，切到 Game 视图再跑几帧再抓一次。
    pub fn rearm(&mut self) {
        self.fired = false;
    }

    /// 帧首、clear 之后调用：仅在目标抓帧开启 NodeWriteTrace。
    ///
    /// 非目标帧不调用 `begin_node_trace`，因此默认路径没有 trace 分配/热路径写入。
    pub fn begin_frame_trace(&self, fb: &mut Framebuffer) {
        if self.should_trace_current_frame() {
            fb.begin_node_trace();
        }
    }

    /// 帧首判断：`tick()` 在帧末才把 frame 加一，因此这里用 `frame + 1`。
    pub fn should_trace_current_frame(&self) -> bool {
        !self.fired && self.frame.saturating_add(1) >= self.cfg.after
    }

    pub fn elapsed_ms(&self) -> Option<u128> {
        self.started_at.map(|t| t.elapsed().as_millis())
    }

    /// 写出 PNG + JSON。`source` 为游戏侧 provider；未实现时仍落 PNG 和诚实的缺口报告。
    ///
    /// `editor_camera` 是编辑器当前相机（`Editor::editor_camera_descriptor()` 转成
    /// `[eye xyz, target xyz]`）；仅当 CLI/env 未显式给相机时才作为回退写入报告。
    /// 纯 CLI 无编辑器上下文时传 `None`，行为与旧版一致（JSON `camera` 为 `null`）。
    pub fn write_capture(
        &self,
        fb: &mut Framebuffer,
        source: Option<&mut dyn CaptureSource>,
        backend: &str,
        editor_camera: Option<[f32; 6]>,
    ) -> Result<CaptureArtifacts, String> {
        self.write_capture_tagged(fb, source, backend, editor_camera, "", "")
    }

    /// 带视图标签的抓帧：`tag` 为空表示沿用旧命名；`dimension` 写进 JSON（`2d`/`3d`）。
    ///
    /// 另外做非黑断言：帧内与**众数颜色**不同的像素占比必须 > `MIN_INK_RATIO`，
    /// 否则说明这一帧基本是空帧（抓起错视图/世界没画），直接报错而不是写一张“成功”的黑图。
    #[allow(clippy::too_many_arguments)]
    pub fn write_capture_tagged(
        &self,
        fb: &mut Framebuffer,
        source: Option<&mut dyn CaptureSource>,
        backend: &str,
        editor_camera: Option<[f32; 6]>,
        tag: &str,
        dimension: &str,
    ) -> Result<CaptureArtifacts, String> {
        let frame = self.frame;
        // 优先级：CLI/env 显式相机 > 编辑器当前相机 > None。
        let camera = self.cfg.camera.or(editor_camera);
        let (png_path, json_path) = numbered_outputs(
            self.cfg.png.as_deref().ok_or("缺少 PNG 路径")?,
            self.cfg.json.as_deref(),
            backend,
            frame,
        )?;
        let (png_path, json_path) = if tag.is_empty() {
            (png_path, json_path)
        } else {
            (tag_path(&png_path, tag), tag_path(&json_path, tag))
        };

        // 帧末取出 C 线合并后的写入追踪；必须在 GPU/外部回读之后、写 PNG 之前。
        let trace = fb.take_node_trace();

        let mut report = if let Some(source) = source {
            source
                .capture_report(
                    frame,
                    fb,
                    backend,
                    camera,
                    trace.as_ref(),
                    self.cfg.overlap_top_n,
                )
                .unwrap_or_else(|| {
                    let mut r = becf_core::render_report::RenderReport::new(
                        frame, backend, fb.width, fb.height,
                    );
                    r.camera = camera;
                    r.overlap_top_n = self.cfg.overlap_top_n;
                    r.add_limitation(
                        "CaptureSource::capture_report 未实现；未取得逐节点像素/深度/重叠数据。",
                    );
                    r
                })
        } else {
            let mut r = becf_core::render_report::RenderReport::new(
                frame, backend, fb.width, fb.height,
            );
            r.camera = camera;
            r.overlap_top_n = self.cfg.overlap_top_n;
            r.add_limitation(
                "Game::capture_source 未接线；未取得逐节点像素/深度/重叠数据。",
            );
            r
        };

        if let Some(trace) = &trace {
            report.trace_available = true;
            report.gpu_readback_frames = trace.gpu_readback_frames;
            report.external_readback_frames = trace.external_readback_frames;
            let whole_frame_readback =
                trace.gpu_readback_frames > 0 || trace.external_readback_frames > 0;
            report.attribution_source = Some(if whole_frame_readback {
                "gpu_readback".to_string()
            } else {
                "cpu_trace".to_string()
            });
            report.attribution_complete = !whole_frame_readback;
            report.overlap_complete = report.attribution_complete;
            if whole_frame_readback {
                report.overlap_incomplete_reason = Some(
                    "GPU/外部整帧回读无法恢复逐节点 writer；本帧 overlap 仅覆盖回读前 CPU 写入。"
                        .into(),
                );
            }
        } else {
            report.trace_available = false;
            report.attribution_source = Some("unavailable".to_string());
            report.overlap_complete = false;
            report.overlap_incomplete_reason = Some(
                "本帧未开启/未取得 NodeWriteTrace；pixels/bbox/depth/overlap 不能由最终颜色反推。"
                    .into(),
            );
        }
        report.schema = REPORT_SCHEMA.into();
        report.frame = frame;
        report.backend = backend.to_string();
        report.width = fb.width;
        report.height = fb.height;
        // 统一以解析后的相机为准（CLI/env 优先，其次编辑器相机）；
        // 即使 CaptureSource 自己填了 camera，也在此被同一口径覆盖，避免 null 回退。
        report.camera = camera;
        report.overlap_top_n = self.cfg.overlap_top_n;
        report.scene_dump_path = self.cfg.dump_scene.as_ref().map(|p| p.display().to_string());
        report.script_dump_path = self.cfg.dump_scripts.as_ref().map(|p| p.display().to_string());

        // G16：顶层 render 块 + 给每条 how 补 AA 字段（游戏侧已显式填的不覆盖）。
        if let Some(aa) = &self.render_report {
            report.render = Some(aa.clone());
            for h in &mut report.how {
                if h.aa.is_none() {
                    h.aa = aa.active.clone();
                }
                if h.samples.is_none() {
                    h.samples = aa.samples;
                }
                if h.render_scale.is_none() {
                    h.render_scale = aa.render_scale;
                }
                if h.depth_samples.is_none() {
                    h.depth_samples = aa.depth_samples;
                }
            }
        }

        report.view = if tag.is_empty() { None } else { Some(tag.to_string()) };
        report.dimension = if dimension.is_empty() {
            None
        } else {
            Some(dimension.to_string())
        };
        let ink = ink_ratio(&fb.pixels);
        report.ink_ratio = Some(ink);

        write_png(&png_path, fb.width, fb.height, &fb.pixels)?;
        fs::write(&json_path, report.to_json_pretty())
            .map_err(|e| format!("写 JSON {} 失败: {e}", json_path.display()))?;

        // 非黑断言：抓起错视图/世界没画时，报告里留痕且直接报错，不写“成功的空帧”。
        // 只对**视图抓帧**（带 tag）生效：旧 `--capture` 的既有用例会喂 8×4 全黑
        // framebuffer 检查相机/JSON 口径，那条路径的语义不能被这条断言改掉。
        if !tag.is_empty() && ink < MIN_INK_RATIO {
            return Err(format!(
                "非黑断言失败：view={tag:?} 与帧内众数颜色不同的像素只有 {:.3}%（阈值 {:.1}%），\
                 基本是空帧；PNG 已写在 {}",
                ink * 100.0,
                MIN_INK_RATIO * 100.0,
                png_path.display()
            ));
        }

        Ok(CaptureArtifacts {
            png: png_path,
            json: json_path,
            frame,
            backend: backend.to_string(),
        })
    }

    /// 启动期写场景/脚本 dump。provider 未实现时写空数组与 limitation，避免静默无文件。
    pub fn write_startup_dumps(
        &self,
        mut source: Option<&mut dyn CaptureSource>,
    ) -> Result<(), String> {
        if let Some(path) = &self.cfg.dump_scene {
            let mut dump = source
                .as_mut()
                .and_then(|s| s.scene_dump())
                .unwrap_or_else(|| SceneDump {
                    schema: REPORT_SCHEMA.into(),
                    frame: 0,
                    backend: String::new(),
                    camera: self.cfg.camera,
                    nodes: Vec::new(),
                    limitations: vec![
                        "CaptureSource::scene_dump 未实现或未注册；未枚举 engine 节点。".into()
                    ],
                });
            dump.schema = REPORT_SCHEMA.into();
            dump.camera = self.cfg.camera;
            write_json(path, &dump.to_json_pretty())?;
        }
        if let Some(path) = &self.cfg.dump_scripts {
            let mut dump = source
                .as_mut()
                .and_then(|s| s.script_dump())
                .unwrap_or_else(|| ScriptDump {
                    schema: REPORT_SCHEMA.into(),
                    loaded: Vec::new(),
                    compile: Vec::new(),
                    bound_nodes: Vec::new(),
                    backend_caps: Vec::new(),
                    limitations: vec![
                        "CaptureSource::script_dump 未实现或未注册；未读取脚本注册表/绑定。"
                            .into(),
                    ],
                });
            dump.schema = REPORT_SCHEMA.into();
            write_json(path, &dump.to_json_pretty())?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct CaptureArtifacts {
    pub png: PathBuf,
    pub json: PathBuf,
    pub frame: u64,
    pub backend: String,
}

fn write_json(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
        }
    }
    fs::write(path, content).map_err(|e| format!("写 {} 失败: {e}", path.display()))
}

/// 非黑断言阈值：与帧内众数颜色不同的像素占比低于此值即判为空帧。
pub const MIN_INK_RATIO: f32 = 0.005;

/// 给输出路径插视图标签：`cap_gl_f0030.png` → `cap_gl_f0030-scene.png`。
pub fn tag_path(p: &Path, tag: &str) -> PathBuf {
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("cap");
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
    let name = if ext.is_empty() {
        format!("{stem}-{tag}")
    } else {
        format!("{stem}-{tag}.{ext}")
    };
    p.with_file_name(name)
}

/// 非黑断言用的墨量：与帧内众数颜色不同的像素占比。
///
/// 用众数而不是固定背景色，是因为 2D/3D 两条链路的底色不同（2D 视口底是面板色，
/// 3D 是天空盒），抓帧不该内置某个具体底色。
pub fn ink_ratio(pixels: &[u32]) -> f32 {
    if pixels.is_empty() {
        return 1.0;
    }
    let mut counts: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    for p in pixels {
        *counts.entry(*p & 0x00FF_FFFF).or_insert(0) += 1;
    }
    let mode = counts.values().copied().max().unwrap_or(0) as f32;
    1.0 - mode / pixels.len() as f32
}

/// 生成带 backend 与帧号的 PNG/JSON 路径。
///
/// 若模板含 `{backend}` / `{frame}` 则替换；否则在文件名主干后插入
/// `_<backend>_f<frame:05>`。JSON 未显式给出时由最终 PNG 换扩展名得到。
pub fn numbered_outputs(
    png_template: &Path,
    json_template: Option<&Path>,
    backend: &str,
    frame: u64,
) -> Result<(PathBuf, PathBuf), String> {
    let backend = sanitize_backend(backend);
    let frame_tag = format!("f{frame:04}");
    let mut png = png_template.to_path_buf();

    if png.is_dir() {
        png = png.join(format!("cap_{backend}_{frame_tag}.png"));
    } else {
        let file_name = png
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("PNG 路径没有文件名: {}", png.display()))?
            .to_string();
        let stem = png
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("cap")
            .to_string();
        let ext = png
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("png")
            .to_string();
        let mut name = file_name;
        if name.contains("{backend}") || name.contains("{frame}") {
            name = name
                .replace("{backend}", &backend)
                .replace("{frame}", &frame_tag);
        } else {
            name = format!("{stem}_{backend}_{frame_tag}.{ext}");
        }
        png.set_file_name(name);
    }

    let json = match json_template {
        Some(j) => {
            let mut j = j.to_path_buf();
            if j.is_dir() {
                let stem = png
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("cap");
                j = j.join(format!("{stem}.json"));
            } else {
                let file_name = j
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| format!("JSON 路径没有文件名: {}", j.display()))?
                    .to_string();
                if file_name.contains("{backend}") || file_name.contains("{frame}") {
                    let name = file_name
                        .replace("{backend}", &backend)
                        .replace("{frame}", &frame_tag);
                    j.set_file_name(name);
                } else {
                    let stem = j
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("report")
                        .to_string();
                    j.set_file_name(format!("{stem}_{backend}_{frame_tag}.json"));
                }
            }
            j
        }
        None => png.with_extension("json"),
    };
    Ok((png, json))
}

fn sanitize_backend(backend: &str) -> String {
    let mut out: String = backend
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if out.is_empty() {
        out = "unknown".into();
    }
    out
}

/// 把 `0x00RRGGBB` 帧缓冲写成 8-bit RGB PNG。
pub fn write_png(path: &Path, width: usize, height: usize, pixels: &[u32]) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("PNG 尺寸不能为 0".into());
    }
    if pixels.len() != width * height {
        return Err(format!(
            "像素长度 {} 与 {width}x{height}={} 不一致",
            pixels.len(),
            width * height
        ));
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建截图目录 {} 失败: {e}", parent.display()))?;
        }
    }
    let rgb = pixels_to_rgb(width, height, pixels);
    let png = encode_png(width as u32, height as u32, &rgb)?;
    fs::write(path, png).map_err(|e| format!("写 PNG {} 失败: {e}", path.display()))
}

fn pixels_to_rgb(width: usize, height: usize, pixels: &[u32]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(width * height * 3);
    for &p in pixels {
        rgb.push(((p >> 16) & 0xFF) as u8);
        rgb.push(((p >> 8) & 0xFF) as u8);
        rgb.push((p & 0xFF) as u8);
    }
    let _ = height;
    rgb
}

/// 最小 PNG 编码器：IHDR + 每行 filter=0 + zlib stored deflate + IEND。
/// 不引入任何新依赖；zlib/deflate 均为手写存储块。
pub fn encode_png(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    let expected = width as usize * height as usize * 3;
    if rgb.len() != expected {
        return Err(format!("RGB 长度 {} 与 {width}x{height} 不符", rgb.len()));
    }

    let mut raw = Vec::with_capacity(expected + height as usize);
    let row_bytes = width as usize * 3;
    for y in 0..height as usize {
        raw.push(0u8); // filter type None
        let start = y * row_bytes;
        raw.extend_from_slice(&rgb[start..start + row_bytes]);
    }

    let mut out = Vec::with_capacity(raw.len() + 64);
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(2); // color type RGB
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    write_chunk(&mut out, b"IHDR", &ihdr);

    let zlib = zlib_stored(&raw);
    write_chunk(&mut out, b"IDAT", &zlib);
    write_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&[kind.as_slice(), data].concat());
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(parts: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in parts {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = if crc & 1 != 0 { 0xEDB8_8320 } else { 0 };
            crc = (crc >> 1) ^ mask;
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 + 11);
    out.extend_from_slice(&[0x78, 0x01]); // zlib header: default compression, no dict
    let mut offset = 0;
    while offset < data.len() {
        let chunk = &data[offset..(offset + 65535).min(data.len())];
        let final_block = offset + chunk.len() == data.len();
        out.push(if final_block { 1 } else { 0 });
        let len = chunk.len() as u16;
        let nlen = !len;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(chunk);
        offset += chunk.len();
    }
    if data.is_empty() {
        out.push(1);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

#[cfg(windows)]
extern "system" {
    fn SetStdHandle(n_std_handle: u32, h_handle: *mut core::ffi::c_void) -> i32;
}
#[cfg(windows)]
const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
#[cfg(windows)]
const STD_ERROR_HANDLE: u32 = (-12i32) as u32;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_and_camera() {
        let cfg = CaptureConfig::from_args([
            "--play".to_string(),
            "--game".to_string(),
            "engine".to_string(),
            "--capture".to_string(),
            "docs/shots/cap.png".to_string(),
            "--capture-json".to_string(),
            "docs/shots/cap.json".to_string(),
            "--capture-after=42".to_string(),
            "--capture-cam".to_string(),
            "1,2,3,4,5,6".to_string(),
            "--dump-scene".to_string(),
            "scene.json".to_string(),
            "--dump-scripts".to_string(),
            "scripts.json".to_string(),
            "--log-file".to_string(),
            "run.log".to_string(),
        ])
        .unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.after, 42);
        assert_eq!(cfg.camera, Some([1.0, 2.0, 3.0, 4.0, 5.0, 6.0]));
        assert_eq!(cfg.dump_scene.as_deref(), Some(Path::new("scene.json")));
        assert_eq!(cfg.log_file.as_deref(), Some(Path::new("run.log")));
    }

    #[test]
    fn rejects_bad_camera_and_missing_png() {
        assert!(CaptureConfig::from_args(["--capture-cam".into(), "1,2".into()]).is_err());
        assert!(CaptureConfig::from_args(["--capture".into(), "x.png".into(), "--capture-after".into(), "x".into()]).is_err());
        assert!(CaptureConfig::from_args(["--capture".into()]).is_err());
    }

    #[test]
    fn numbered_paths_include_backend_and_frame() {
        let (png, json) = numbered_outputs(
            Path::new("docs/shots/cap.png"),
            Some(Path::new("docs/shots/cap.json")),
            "gl",
            30,
        )
        .unwrap();
        assert_eq!(png.file_name().unwrap(), "cap_gl_f0030.png");
        assert_eq!(json.file_name().unwrap(), "cap_gl_f0030.json");

        let (png2, json2) =
            numbered_outputs(Path::new("cap.png"), None, "vk", 1).unwrap();
        assert_eq!(png2.file_name().unwrap(), "cap_vk_f0001.png");
        assert_eq!(json2.file_name().unwrap(), "cap_vk_f0001.json");
    }

    #[test]
    fn png_bytes_have_signature_and_chunks() {
        let pixels = vec![0x00FF0000u32, 0x0000FF00, 0x000000FF, 0x00FFFFFF];
        let rgb = pixels_to_rgb(2, 2, &pixels);
        let png = encode_png(2, 2, &rgb).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert!(png.windows(4).any(|w| w == b"IHDR"));
        assert!(png.windows(4).any(|w| w == b"IDAT"));
        assert!(png.windows(4).any(|w| w == b"IEND"));
        assert_eq!(&png[png.len() - 12..png.len() - 8], &[0, 0, 0, 0]); // IEND length
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }

    #[test]
    fn render_cli_parses_aa_scale_res_and_window_flags() {
        let cli = RenderCli::from_args([
            "--aa=ssaa2".to_string(),
            "--render-scale".to_string(),
            "1.5".to_string(),
            "--res".to_string(),
            "1920x1080".to_string(),
            "--fullscreen".to_string(),
            "--borderless".to_string(),
        ])
        .unwrap();
        assert_eq!(cli.aa.as_deref(), Some("ssaa2"));
        assert_eq!(cli.render_scale, Some(1.5));
        assert_eq!(cli.res, Some((1920, 1080)));
        assert!(cli.fullscreen);
        assert!(cli.borderless);
    }

    #[test]
    fn render_cli_clamps_scale_and_rejects_bad_aa_res() {
        let cli = RenderCli::from_args(["--render-scale=0.5".to_string()]).unwrap();
        assert_eq!(cli.render_scale, Some(1.0)); // G16：禁止降采样
        let cli = RenderCli::from_args(["--render-scale=3".to_string()]).unwrap();
        assert_eq!(cli.render_scale, Some(2.0));
        assert!(RenderCli::from_args(["--aa=bogus".to_string()]).is_err());
        assert!(RenderCli::from_args(["--res=1080p".to_string()]).is_err());
        assert_eq!(parse_res("2560X1080").unwrap(), (2560, 1080));
    }

    // ---- B 线：CLI/env 相机优先级 + 编辑器相机回退 ----

    #[test]
    fn merge_camera_env_prefers_cli_then_env() {
        // CLI 显式值优先，即使 env 也给了。
        let cli = Some([7.0, 7.0, 7.0, 1.0, 1.0, 1.0]);
        assert_eq!(
            merge_camera_env(cli, Some("1,2,3,4,5,6")).unwrap(),
            cli
        );
        // CLI 缺省时解析 env（顺序 eye xyz + target xyz）。
        assert_eq!(
            merge_camera_env(None, Some("1,2,3,4,5,6")).unwrap(),
            Some([1.0, 2.0, 3.0, 4.0, 5.0, 6.0])
        );
        // 空串/未设置 env 视为未提供。
        assert_eq!(merge_camera_env(None, Some("   ")).unwrap(), None);
        assert_eq!(merge_camera_env(None, None).unwrap(), None);
        // 非法 env 必须报错（不能静默写成 null）。
        assert!(merge_camera_env(None, Some("1,2")).is_err());
        assert!(merge_camera_env(None, Some("1,2,3,4,5,nan")).is_err());
    }

    /// 每个用例独立临时目录，避免并行测试互相覆盖文件名。
    /// 固定落在 target 目录（E 盘），不写系统临时盘。
    fn temp_capture_paths(tag: &str) -> (PathBuf, PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let target = std::env::var("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/target")));
        let dir = target.join("capture-cam-test").join(format!(
            "{pid}-{tag}-{n}",
            pid = std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        (dir.join("cap.png"), dir.join("cap.json"))
    }

    fn read_report_camera(json_path: &Path) -> becf_json::Json {
        let text = std::fs::read_to_string(json_path).unwrap();
        let report = becf_json::parse(&text).expect("报告 JSON 必须合法");
        report.get("camera").cloned().unwrap_or(becf_json::Json::Null)
    }

    #[test]
    fn editor_camera_is_written_when_cli_env_absent() {
        let (png, json) = temp_capture_paths("editor");
        let cfg = CaptureConfig {
            enabled: true,
            png: Some(png),
            json: Some(json),
            after: 1,
            camera: None,
            ..Default::default()
        };
        let mut session = CaptureSession::new(cfg);
        let mut fb = Framebuffer::new(8, 4);
        // 2D 视图：eye 在 +Z 侧、target 原点（与 editor_2d_camera 同口径）。
        let editor_cam = [0.0, 0.0, 10.0, 0.0, 0.0, 0.0];
        let art = session
            .write_capture(&mut fb, None, "rust", Some(editor_cam))
            .unwrap();

        let cam = read_report_camera(&art.json);
        let arr = cam.as_arr().expect("camera 必须是 6 元素数组");
        let nums: Vec<f64> = arr.iter().map(|v| v.as_f64().unwrap()).collect();
        assert_eq!(nums, vec![0.0, 0.0, 10.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn explicit_camera_beats_editor_fallback() {
        let (png, json) = temp_capture_paths("priority");
        let cli_cam = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
        let cfg = CaptureConfig {
            enabled: true,
            png: Some(png),
            json: Some(json),
            after: 1,
            camera: Some(cli_cam),
            ..Default::default()
        };
        let mut session = CaptureSession::new(cfg);
        let mut fb = Framebuffer::new(8, 4);
        let editor_cam = [9.0, 9.0, 9.0, 8.0, 8.0, 8.0];
        let art = session
            .write_capture(&mut fb, None, "rust", Some(editor_cam))
            .unwrap();

        let cam = read_report_camera(&art.json);
        let nums: Vec<f64> = cam
            .as_arr()
            .expect("camera 必须是数组")
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        assert_eq!(nums, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
    }

    #[test]
    fn no_camera_without_editor_context_stays_null() {
        let (png, json) = temp_capture_paths("none");
        let cfg = CaptureConfig {
            enabled: true,
            png: Some(png),
            json: Some(json),
            after: 1,
            camera: None,
            ..Default::default()
        };
        let mut session = CaptureSession::new(cfg);
        let mut fb = Framebuffer::new(8, 4);
        // 纯 CLI / 无编辑器上下文：editor_camera=None，行为与旧版一致。
        let art = session
            .write_capture(&mut fb, None, "rust", None)
            .unwrap();

        let cam = read_report_camera(&art.json);
        assert!(
            matches!(cam, becf_json::Json::Null),
            "无相机时 JSON camera 必须为 null，实际：{cam:?}"
        );
    }
}
