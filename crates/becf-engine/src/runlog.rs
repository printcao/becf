//! 运行日志（P1）：开发期默认开启；正式 release 默认关闭。
//!
//! 一份运行 = 两个文件（同一目录、同一 stem）：
//! * `<stem>.log`   —— 人读：`[时:分:秒.毫秒] [类别] key=value ...` 一行一条；
//! * `<stem>.jsonl` —— 机解析：一行一个 JSON 对象，字段与 .log 同名同值。
//!
//! 目录优先级：`BECF_RUNLOG_DIR` > `<项目根>/logs/run` > `./logs/run`；
//! release 由 mainstream 强制改为 `%LOCALAPPDATA%\BECF\logs\run`，不落包目录。
//! 开关：release 默认关，`--runlog` / `BECF_RUNLOG=1` 显式开启；`BECF_RUNLOG=0` 强制关闭。
//!
//! 必记字段（验收口径）：
//! * 渲染后端 / 适配器 / 分辨率（`t=render`）
//! * 帧号与 draw call / 三角数（`t=frame`）
//! * 相机（eye/target/fov，`t=frame`）
//! * 每个模型的资产路径与世界坐标（`t=scene`）
//! * 组件 / 脚本加载（`t=scene`，脚本附文件存在性）
//! * 缺资源（`t=asset_missing`）
//! * panic / 错误（`t=panic` / `t=error`）
//! * 连续黑屏检测及帧号（`t=black`）
//! * 退出（`t=exit`）
//!
//! 设计约束：默认路径每帧只做常数级判断；采样帧才做像素统计（CPU 像素有效时）。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::entity::{Entity, EntityId, EntityWorld};

/// 帧内分段耗时（毫秒）与累积计数。仅在 `BECF_FRAME_SECTIONS=1` 时由帧循环填充，
/// 其余情况为 `None`，`[frame]` 行不追加任何字段（零行为/日志变化）。
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameSections {
    /// 帧首输入/光标/UI 焦点/相机预处理（game.update 之前）。
    pub input_ms: f32,
    /// game.update + 物理步进 + 脚本输入。
    pub update_ms: f32,
    /// 场景/世界渲染（edit_render、sprite、gizmo 之外的世界绘制）。
    pub scene_ms: f32,
    /// 编辑器 chrome / overlay / 文字（含 SDF 图集）绘制。
    pub ui_text_ms: f32,
    /// 回读 + HUD 合成 + softbuffer/swap 呈现。
    pub present_ms: f32,
    /// 其余（动作边沿、dump、capture、统计、runlog 采样等）。
    pub misc_ms: f32,
    /// 本帧文字四边形数（text_batch.quads）。
    pub quads: u64,
    /// 本帧字形数（text_batch.glyphs）。
    pub glyphs: u64,
    /// TextAtlas 当前 cells 数（累积，不随帧清空）。
    pub atlas_cells: usize,
    /// TextAtlas 累计烘焙字形数。
    pub atlas_baked: u64,
    /// framebuffer.ui_quads 当前长度（跨帧是否清空的旁证）。
    pub fb_ui_quads: usize,
    /// GPU 场景通道：方向光阴影 pass 耗时（ms）。0 = 阴影关 / 未接管。
    pub shadow_ms: f32,
    /// GPU 场景通道：平面反射 pass 耗时（ms）。
    pub reflect_ms: f32,
    /// GPU 场景通道：水面 pass 耗时（ms）。
    pub water_ms: f32,
    /// GPU 场景通道：本帧是否画了水面。
    pub water_on: bool,
    /// GPU 场景通道：本帧是否由 previewr 复刻后端（`OceanScene`）接管。
    pub ocean_on: bool,
    /// Ocean 后端：整帧 / 水面 / 阴影耗时（ms）。
    pub ocean_ms: f32,
    pub ocean_water_ms: f32,
    pub ocean_shadow_ms: f32,
    /// Ocean 后端：三角数与 draw call 数（阴影 + 主帧合计）。
    pub ocean_tris: u64,
    pub ocean_draws: u32,
    /// 本帧 GPU pass 数（阴影 pass + 主帧 pass；无 GPU 接管时为 0）。
    pub passes: u32,
}

/// 逐帧采样数据（由 app / play 帧循环喂入）。
#[derive(Clone, Debug, Default)]
pub struct FrameSample {
    pub frame: u64,
    /// `editor` / `play` / `paused` / `hub`
    pub mode: &'static str,
    /// `swap` / `softbuffer` / `offscreen`
    pub present: &'static str,
    /// 本帧是否真正走了直显（swap）。与 `present=="swap"` 等价，但显式给机读字段，
    /// 方便诊断实例一眼区分 `BECF_DIRECT_PRESENT=0` 的 CPU 回退路径。
    pub direct: bool,
    pub width: usize,
    pub height: usize,
    pub tris: u64,
    pub draws: u64,
    pub fps: f32,
    pub cam_eye: Option<[f32; 3]>,
    pub cam_target: Option<[f32; 3]>,
    pub cam_fov: Option<f32>,
    /// 本帧 CPU 像素是否可读（离屏抓帧 / CPU 合成路径）。
    pub pixels_valid: bool,
    /// 采样帧的像素统计：(均值亮度 0..255, 非背景像素占比 0..1)。
    pub luma: Option<(f32, f32)>,
    /// 分段耗时/累积计数（`BECF_FRAME_SECTIONS=1` 时 Some）。
    pub sections: Option<FrameSections>,
}

/// 启动上下文（由 mainstream 在 `run()` 之前填入已知信息）。
#[derive(Clone, Debug, Default)]
pub struct StartCtx {
    /// 日志目录覆盖（None 时按环境变量/项目根推断）。
    pub dir: Option<PathBuf>,
    /// 运行名（项目名 / game id），用于文件名。
    pub name: String,
    pub exe: String,
    pub cmdline: String,
    pub cwd: String,
    pub project_root: Option<PathBuf>,
    pub scene: Option<PathBuf>,
    pub game: Option<String>,
    pub release: bool,
}

struct RunLog {
    stem: String,
    log: File,
    jsonl: File,
    start_ms: i64,
    started: Instant,
    every: u64,
    frames: u64,
    black_start: Option<u64>,
    black_reported: bool,
    black_events: u32,
    render_logged: bool,
    inventory_logged: bool,
    closed: bool,
}

static RUNLOG: OnceLock<Mutex<Option<RunLog>>> = OnceLock::new();

fn cell() -> &'static Mutex<Option<RunLog>> {
    RUNLOG.get_or_init(|| Mutex::new(None))
}

/// 默认开；`BECF_RUNLOG=0/false/off` 关闭。
pub fn enabled() -> bool {
    match std::env::var("BECF_RUNLOG") {
        Ok(v) => !(v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off")),
        Err(_) => true,
    }
}

/// 当前这次运行的日志 stem（不含扩展名）；未启动时 None。
pub fn current_stem() -> Option<String> {
    cell().lock().ok().and_then(|g| g.as_ref().map(|r| r.stem.clone()))
}

/// 当前这次运行的人读日志绝对路径。
pub fn current_path() -> Option<PathBuf> {
    let g = cell().lock().ok()?;
    g.as_ref().map(|r| PathBuf::from(format!("{}.log", r.stem)))
}

/// 当前本地墙钟时间（UTC+8，`YYYY-MM-DD HH:MM:SS`），供 hang.flag 等外部脚本读取。
pub(crate) fn wall_now() -> String {
    // 不引入 chrono：用 SystemTime 拆 UTC+8 的 Y-M-D H:M:S。
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64
        + 8 * 3600;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

/// 1970-01-01 起的天数 → (年, 月, 日)（Howard Hinnant 算法）。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// unix 毫秒 → (完整时间戳 "YYYY-MM-DD HH:MM:SS.mmm", "HH:MM:SS.mmm")，UTC+8。
fn fmt_ts(epoch_ms: i64) -> (String, String) {
    let local_ms = epoch_ms + 8 * 3600 * 1000;
    let secs = local_ms.div_euclid(1000);
    let ms = local_ms.rem_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, m, d) = civil_from_days(days);
    (
        format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}.{ms:03}"),
        format!("{h:02}:{mi:02}:{s:02}.{ms:03}"),
    )
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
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

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_alphanumeric() || c == '-' || c == '_' || (c as u32) > 0x2E7F {
            out.push(c);
        } else if c == ' ' || c == '.' || c == '\\' || c == '/' {
            out.push('-');
        }
        if out.chars().count() >= 40 {
            break;
        }
    }
    if out.is_empty() {
        "run".to_string()
    } else {
        out
    }
}

fn log_dir(ctx: &StartCtx) -> PathBuf {
    if let Some(d) = &ctx.dir {
        return d.clone();
    }
    if let Ok(d) = std::env::var("BECF_RUNLOG_DIR") {
        if !d.trim().is_empty() {
            return PathBuf::from(d);
        }
    }
    if let Some(root) = &ctx.project_root {
        return root.join("logs").join("run");
    }
    PathBuf::from("logs").join("run")
}

/// 启动本次运行日志。重复调用是 no-op（返回已有 stem）。
pub fn start(ctx: &StartCtx) -> Result<String, String> {
    if !enabled() {
        return Ok(String::new());
    }
    let mut g = cell().lock().map_err(|_| "runlog 锁中毒".to_string())?;
    if let Some(r) = g.as_ref() {
        return Ok(r.stem.clone());
    }
    let dir = log_dir(ctx);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建日志目录失败 {}：{e}", dir.display()))?;

    let wall = wall_now();
    let ts: String = wall
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect::<String>(); // YYYYMMDDHHMMSS
    let stem_base = slug(&format!(
        "{}-{}",
        if ctx.name.trim().is_empty() { "run" } else { ctx.name.trim() },
        &ts[..ts.len().min(14)]
    ));
    // 同秒重跑：追加 -2/-3…，保证每次运行独立文件。
    let mut stem = dir.join(&stem_base).to_string_lossy().into_owned();
    let mut n = 1;
    while Path::new(&format!("{stem}.log")).exists() {
        n += 1;
        stem = dir
            .join(format!("{stem_base}-{n}"))
            .to_string_lossy()
            .into_owned();
    }

    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{stem}.log"))
        .map_err(|e| format!("创建 {} 失败：{e}", stem))?;
    let jsonl = OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{stem}.jsonl"))
        .map_err(|e| format!("创建 {stem}.jsonl 失败：{e}"))?;
    let every = std::env::var("BECF_RUNLOG_EVERY")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(10);

    let mut r = RunLog {
        stem: stem.clone(),
        log,
        jsonl,
        start_ms: now_ms(),
        started: Instant::now(),
        every,
        frames: 0,
        black_start: None,
        black_reported: false,
        black_events: 0,
        render_logged: false,
        inventory_logged: false,
        closed: false,
    };
    r.write(
        "run",
        &[
            ("event", "start".into()),
            ("time", wall),
            ("exe", ctx.exe.clone()),
            ("cmdline", ctx.cmdline.clone()),
            ("cwd", ctx.cwd.clone()),
            (
                "project",
                ctx.project_root
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            ),
            (
                "scene",
                ctx.scene
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            ),
            ("game", ctx.game.clone().unwrap_or_default()),
            ("release", ctx.release.to_string()),
            ("sample_every", every.to_string()),
            ("log", format!("{stem}.log")),
        ],
    );
    eprintln!("[runlog] 本次运行日志：{stem}.log");
    eprintln!("[runlog] 机读日志：{stem}.jsonl");
    *g = Some(r);
    Ok(stem)
}

impl RunLog {
    fn write(&mut self, kind: &str, kv: &[(&str, String)]) {
        if self.closed {
            return;
        }
        let (ts, hhmmss) = {
            let now = self.start_ms + self.started.elapsed().as_millis() as i64;
            fmt_ts(now)
        };
        // 人读行
        let mut line = format!("[{hhmmss}] [{kind}]");
        for (k, v) in kv {
            if v.is_empty() {
                continue;
            }
            if v.contains(' ') || v.contains('"') {
                line.push_str(&format!(" {k}=\"{}\"", v.replace('"', "'")));
            } else {
                line.push_str(&format!(" {k}={v}"));
            }
        }
        line.push('\n');
        let _ = self.log.write_all(line.as_bytes());
        let _ = self.log.flush();
        // 机读行
        let mut obj = format!("{{\"ts\":\"{}\",\"t\":\"{}\"", ts, json_escape(kind));
        for (k, v) in kv {
            let is_num = !v.is_empty()
                && v.chars()
                    .all(|c| c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == '+');
            if is_num {
                obj.push_str(&format!(",\"{}\":{}", json_escape(k), v));
            } else if v == "true" || v == "false" {
                obj.push_str(&format!(",\"{}\":{}", json_escape(k), v));
            } else {
                obj.push_str(&format!(",\"{}\":\"{}\"", json_escape(k), json_escape(v)));
            }
        }
        obj.push_str("}\n");
        let _ = self.jsonl.write_all(obj.as_bytes());
        let _ = self.jsonl.flush();
    }
}

/// 写一条自定义事件（人读 + 机读）。
pub fn event(kind: &str, kv: &[(&str, String)]) {
    if let Ok(mut g) = cell().lock() {
        if let Some(r) = g.as_mut() {
            r.write(kind, kv);
        }
    }
}

/// 渲染后端 / 适配器 / 分辨率：每进程写一次（首帧调用）。
///
/// `present` 是首帧实际呈现路径（`swap`/`softbuffer`/`offscreen`）；`direct_actual`
/// 是本帧是否真正直显成功（`fb.direct_present()`）。`direct_gate` 是「环境开关 +
/// 探测可用 + 非抓帧」的配置门控，写入 `direct_present=`，供旧解析器（headless 验收）
/// 继续使用；诊断实例看 `present=`/`direct=`。
pub fn render_info(
    backend: &str,
    adapter: &str,
    width: usize,
    height: usize,
    aa: &str,
    direct_actual: bool,
    direct_gate: bool,
    present: &str,
) {
    if let Ok(mut g) = cell().lock() {
        if let Some(r) = g.as_mut() {
            if r.render_logged {
                return;
            }
            r.render_logged = true;
            r.write(
                "render",
                &[
                    ("backend", backend.to_string()),
                    ("adapter", adapter.to_string()),
                    ("width", width.to_string()),
                    ("height", height.to_string()),
                    ("aa", aa.to_string()),
                    ("present", present.to_string()),
                    ("direct", direct_actual.to_string()),
                    ("direct_present", direct_gate.to_string()),
                ],
            );
        }
    }
}

fn world_pos(world: &EntityWorld, e: &crate::entity::Entity) -> [f32; 3] {
    // 世界坐标：与渲染同源（`EntityWorld::world_transform` 沿 parent 链累加 pos/yaw/scale）。
    world
        .world_transform(e.id)
        .map(|(p, _, _)| p)
        .unwrap_or(e.transform.pos)
}

/// 场景清单：实体 / 模型（资产路径 + 世界坐标）/ 组件 / 脚本（含文件存在性）。
pub fn inventory(world: &EntityWorld, project_root: Option<&Path>) {
    let Ok(mut g) = cell().lock() else { return };
    let Some(r) = g.as_mut() else { return };
    if r.inventory_logged {
        return;
    }
    r.inventory_logged = true;

    r.write(
        "scene",
        &[
            ("event", "begin".into()),
            ("name", world.scene_name.clone()),
            ("entities", world.entities.len().to_string()),
        ],
    );
    let mut models = 0usize;
    let mut scripts = 0usize;
    for e in &world.entities {
        let pos = world_pos(world, e);
        let mut comps: Vec<String> = Vec::new();
        if e.mesh.is_some() {
            comps.push("Mesh".into());
        }
        if !e.cameras.is_empty() {
            comps.push("Camera".into());
        }
        if !e.lights.is_empty() {
            comps.push("Light".into());
        }
        if !e.scripts.is_empty() {
            comps.push("Script".into());
        }
        if !e.colliders.is_empty() {
            comps.push("Collider".into());
        }
        r.write(
            "entity",
            &[
                ("id", format!("#{}", e.id.0)),
                ("scene_id", e.scene_id.clone()),
                ("name", e.name.clone()),
                ("kind", format!("{:?}", e.kind)),
                ("parent", e.parent.map(|p| format!("#{}", p.0)).unwrap_or_default()),
                ("active", e.active.to_string()),
                ("components", comps.join(",")),
                ("pos", format!("{:.3},{:.3},{:.3}", pos[0], pos[1], pos[2])),
            ],
        );
        if let Some(m) = &e.mesh {
            models += 1;
            // 关卡优先（§6.2）：已挂载 .level 且命中 model/<segment> 时，
            // 资产来源记为 level，并打印固定证据行；不再按散放 obj 判缺失。
            let level_hit = crate::level::active().and_then(|l| {
                if l.mesh_parts(&m.segment).is_some() {
                    Some(l.path().display().to_string())
                } else {
                    None
                }
            });
            if let Some(level_path) = &level_hit {
                eprintln!("[asset] level={level_path} segment={}", m.segment);
            }
            // 资产路径：逻辑卷 + 段名。P0-I 起优先用目录式布局
            // `assets/models/<asset>/<asset>.obj`（导入资产），否则退回扁平布局。
            let asset = if let Some(lp) = &level_hit {
                format!("level:{lp}#{}", m.segment)
            } else if m.volume.eq_ignore_ascii_case("obj") {
                let dir_rel = format!("assets/models/{}/{}.obj", m.segment, m.segment);
                let dir_ok = project_root
                    .map(|root| root.join(&dir_rel).is_file())
                    .unwrap_or(false);
                if dir_ok {
                    dir_rel
                } else {
                    format!("assets/models/{}.obj", m.segment)
                }
            } else {
                format!("{}#{}", m.volume, m.segment)
            };
            r.write(
                "model",
                &[
                    ("entity", e.name.clone()),
                    ("asset", asset.clone()),
                    ("volume", m.volume.clone()),
                    ("segment", m.segment.clone()),
                    (
                        "level",
                        level_hit.clone().unwrap_or_default(),
                    ),
                    ("visible", m.visible.to_string()),
                    ("pos", format!("{:.3},{:.3},{:.3}", pos[0], pos[1], pos[2])),
                ],
            );
            if m.volume.eq_ignore_ascii_case("obj") && level_hit.is_none() {
                if let Some(root) = project_root {
                    let p = root.join(&asset);
                    if !p.exists() {
                        r.write(
                            "asset_missing",
                            &[
                                ("kind", "mesh".into()),
                                ("entity", e.name.clone()),
                                ("asset", asset.clone()),
                                ("path", p.display().to_string()),
                            ],
                        );
                    }
                }
            }
        }
        for c in &e.cameras {
            let (yaw, pitch) = match c.target {
                Some(t) => look_angles(c.eye.unwrap_or([pos[0], pos[1], pos[2]]), t),
                None => (yaw_of(world, e), 0.0),
            };
            let eye = c.eye.unwrap_or(pos);
            r.write(
                "camera",
                &[
                    ("id", format!("#{}", e.id.0)),
                    ("entity", e.name.clone()),
                    ("type", "camera".into()),
                    ("pos", format!("{:.3},{:.3},{:.3}", eye[0], eye[1], eye[2])),
                    (
                        "rot",
                        format!("yaw={:.2},pitch={:.2}", yaw.to_degrees(), pitch.to_degrees()),
                    ),
                    ("fov", format!("{:.1}", c.fov_y.to_degrees())),
                    ("near", format!("{:.3}", c.near)),
                    ("far", format!("{:.1}", c.far)),
                    ("main", c.main.to_string()),
                    ("depth", c.depth.to_string()),
                    ("enabled", c.enabled.to_string()),
                    (
                        "target",
                        c.target
                            .map(|t| format!("{:.3},{:.3},{:.3}", t[0], t[1], t[2]))
                            .unwrap_or_else(|| "(none)".into()),
                    ),
                ],
            );
        }
        for cl in &e.clouds {
            r.write(
                "cloud",
                &[
                    ("id", format!("#{}", e.id.0)),
                    ("entity", e.name.clone()),
                    ("type", "volume_cloud".into()),
                    (
                        "pos",
                        format!("{:.3},{:.3},{:.3}", pos[0], pos[1], pos[2]),
                    ),
                    (
                        "size",
                        format!("{:.2},{:.2},{:.2}", cl.size[0], cl.size[1], cl.size[2]),
                    ),
                    ("density", format!("{:.3}", cl.density)),
                    ("color", format!("#{:06x}", cl.color & 0xFFFFFF)),
                    (
                        "wind",
                        format!("{:.2},{:.2},{:.2}", cl.wind[0], cl.wind[1], cl.wind[2]),
                    ),
                    ("seed", cl.seed.to_string()),
                    ("enabled", cl.enabled.to_string()),
                ],
            );
        }
        for s in &e.scripts {
            scripts += 1;
            let mut abs = String::new();
            // 清单阶段只做“磁盘是否存在”的确定判定；磁盘没有时，内嵌包是否命中
            // 可能受尾块加载时机/模块定位影响，因此这里**绝不**提前写 file_missing
            // 或 asset_missing。真正的终态由宿主加载脚本后经
            // [`script_terminal`] 补写（见 scene_runtime::play）。
            let mut state = "declared".to_string();
            let mut disk_present = false;
            if let Some(root) = project_root {
                let p = root.join(&s.path);
                abs = p.display().to_string();
                disk_present = p.is_file();
                // 旧打包把 C# 引用改写成 scripts/x.dll；开发工程里实际是 x.cs。
                // 磁盘判定要把 dll→cs 别名算进去，避免把存在的源码误判成缺失。
                if !disk_present
                    && Path::new(&s.path)
                        .extension()
                        .and_then(|x| x.to_str())
                        .map(|x| x.eq_ignore_ascii_case("dll"))
                        .unwrap_or(false)
                {
                    disk_present = p.with_extension("cs").is_file();
                }
                if disk_present {
                    state = "file_ok".to_string();
                } else if crate::embedded_scripts::lookup(&s.path).is_some() {
                    // 正式包里脚本是编译产物（BECFSCR1 内嵌），落盘目录里本来就没有
                    // `scripts/*`。尾块已就绪时直接记 embedded；未就绪则保留
                    // declared，等加载终态补写，绝不在此误报 file_missing。
                    state = "embedded".to_string();
                }
            }
            r.write(
                "script",
                &[
                    ("entity", e.name.clone()),
                    ("event", s.event.clone()),
                    ("path", s.path.clone()),
                    ("abs", abs.clone()),
                    ("enabled", s.enabled.to_string()),
                    ("state", state),
                    ("phase", "inventory".to_string()),
                    ("disk_present", disk_present.to_string()),
                ],
            );
        }
    }
    r.write(
        "scene",
        &[
            ("event", "end".into()),
            ("name", world.scene_name.clone()),
            ("models", models.to_string()),
            ("scripts", scripts.to_string()),
            ("entities", world.entities.len().to_string()),
        ],
    );
}

/// 缺资源（运行期加载失败时调用）。
pub fn missing_asset(what: &str, path: &str, reason: &str) {
    event(
        "asset_missing",
        &[
            ("kind", what.to_string()),
            ("path", path.to_string()),
            ("reason", reason.to_string()),
        ],
    );
}

/// 脚本文件存在性终态（纯函数，便于单测）。
///
/// 判定优先级（与打包口径一致）：
/// 1. 磁盘上有文件（含 C# `.dll`→`.cs` 别名）→ `file_ok`；
/// 2. 磁盘没有、但内嵌包命中 → `embedded`；
/// 3. 两者都不成立 → `file_missing`（唯一允许写 `asset_missing` 的场景）。
pub fn classify_script_state(disk_exists: bool, embedded_hit: bool) -> &'static str {
    if disk_exists {
        "file_ok"
    } else if embedded_hit {
        "embedded"
    } else {
        "file_missing"
    }
}

/// 宿主真正加载/跳过一个脚本后补写的终态记录。
///
/// 清单阶段（[`inventory`]）只写 `declared`/`file_ok`/`embedded` 的初步状态；
/// 这里由 `SceneRuntime::play` 在真实装载结果出来后补一条 `phase=terminal` 的
/// `[script]` 行，避免“扫描时内嵌尾块尚未就绪 → 误报 file_missing”。
#[derive(Clone, Debug, Default)]
pub struct ScriptTerminal<'a> {
    pub entity: &'a str,
    pub event: &'a str,
    pub path: &'a str,
    /// 解析后的绝对路径（可能为空，例如没有 project_root）。
    pub abs: &'a str,
    pub enabled: bool,
    /// `file_ok` / `embedded` / `file_missing` / `skipped_disabled` /
    /// `skipped_inactive` / `failed`。
    pub state: &'a str,
    /// 实际装载来源：`disk` / `embedded`；跳过/失败时可为 None。
    pub source: Option<&'a str>,
    /// 失败/缺失原因（成功时为 None）。
    pub reason: Option<&'a str>,
}

/// 写一条脚本终态 `[script] phase=terminal`；`file_missing` 时同时写
/// `asset_missing`（这是脚本缺资源唯一允许的上报点）。
pub fn script_terminal(t: ScriptTerminal<'_>) {
    let mut kv: Vec<(&str, String)> = vec![
        ("entity", t.entity.to_string()),
        ("event", t.event.to_string()),
        ("path", t.path.to_string()),
        ("abs", t.abs.to_string()),
        ("enabled", t.enabled.to_string()),
        ("state", t.state.to_string()),
        ("phase", "terminal".to_string()),
    ];
    if let Some(source) = t.source {
        kv.push(("source", source.to_string()));
    }
    if let Some(reason) = t.reason {
        kv.push(("reason", reason.to_string()));
    }
    event("script", &kv);

    if t.state == "file_missing" {
        let reason = t
            .reason
            .unwrap_or("磁盘与内嵌脚本包均未找到该脚本");
        event(
            "asset_missing",
            &[
                ("kind", "script".to_string()),
                ("entity", t.entity.to_string()),
                ("path", t.abs.to_string()),
                ("reason", reason.to_string()),
            ],
        );
    }
}

/// 脚本编译/初始化/start 失败（文件本身可能存在，故不写 asset_missing）。
pub fn script_failed(entity: &str, path: &str, reason: &str) {
    event(
        "script_failed",
        &[
            ("entity", entity.to_string()),
            ("path", path.to_string()),
            ("reason", reason.to_string()),
        ],
    );
}

/// 错误（非 panic）。
pub fn error(scope: &str, msg: &str) {
    event("error", &[("scope", scope.to_string()), ("msg", msg.to_string())]);
    eprintln!("[runlog] 错误 {scope}: {msg}");
}

/// 逐帧喂入。采样帧写 `t=frame`；黑屏状态变化写 `t=black`。
pub fn frame(s: FrameSample) {
    let Ok(mut g) = cell().lock() else { return };
    let Some(r) = g.as_mut() else { return };
    r.frames = r.frames.max(s.frame);

    // BECF_FRAME_SECTIONS=1：分段诊断需要逐帧曲线，强制每帧写 `[frame]`。
    let sections_on = std::env::var_os("BECF_FRAME_SECTIONS").is_some();
    let sample = sections_on || s.frame <= 1 || s.frame % r.every == 0;
    // 连续黑屏/空画面：几乎无内容（非背景像素 < 0.05%），或亮度极低。
    if let Some((luma, nonbg)) = s.luma {
        let is_black = luma < 1.0 || nonbg < 0.0005;
        match (is_black, r.black_start) {
            (true, None) => r.black_start = Some(s.frame),
            (false, Some(start)) => {
                let len = s.frame.saturating_sub(start);
                r.write(
                    "black",
                    &[
                        ("event", "end".into()),
                        ("start_frame", start.to_string()),
                        ("end_frame", s.frame.to_string()),
                        ("frames", len.to_string()),
                        ("luma", format!("{luma:.2}")),
                    ],
                );
                r.black_start = None;
                r.black_reported = false;
            }
            _ => {}
        }
        if let Some(start) = r.black_start {
            let len = s.frame.saturating_sub(start);
            if !r.black_reported && len >= 30 {
                r.black_reported = true;
                r.black_events += 1;
                r.write(
                    "black",
                    &[
                        ("event", "detected".into()),
                        ("start_frame", start.to_string()),
                        ("frame", s.frame.to_string()),
                        ("frames", len.to_string()),
                        ("luma", format!("{luma:.2}")),
                        ("tris", s.tris.to_string()),
                        ("draws", s.draws.to_string()),
                    ],
                );
                eprintln!(
                    "[runlog] 连续黑屏：frame {}..{}（{} 帧，luma={luma:.2}, tris={}）",
                    start, s.frame, len, s.tris
                );
            }
        }
    }

    if !sample {
        return;
    }
    let mut kv: Vec<(&str, String)> = vec![
        ("frame", s.frame.to_string()),
        ("mode", s.mode.to_string()),
        ("present", s.present.to_string()),
        ("direct", if s.direct { "1" } else { "0" }.to_string()),
        ("res", format!("{}x{}", s.width, s.height)),
        ("tris", s.tris.to_string()),
        ("draws", s.draws.to_string()),
        ("fps", format!("{:.1}", s.fps)),
        (
            "black",
            if r.black_start.is_some() { "1".to_string() } else { "0".to_string() },
        ),
    ];
    if let Some(sec) = s.sections {
        kv.extend([
            ("input_ms", format!("{:.2}", sec.input_ms)),
            ("update_ms", format!("{:.2}", sec.update_ms)),
            ("scene_ms", format!("{:.2}", sec.scene_ms)),
            ("ui_text_ms", format!("{:.2}", sec.ui_text_ms)),
            ("present_ms", format!("{:.2}", sec.present_ms)),
            ("misc_ms", format!("{:.2}", sec.misc_ms)),
            ("quads", sec.quads.to_string()),
            ("glyphs", sec.glyphs.to_string()),
            ("atlas_cells", sec.atlas_cells.to_string()),
            ("atlas_baked", sec.atlas_baked.to_string()),
            ("fb_ui_quads", sec.fb_ui_quads.to_string()),
            ("shadow_ms", format!("{:.2}", sec.shadow_ms)),
            ("reflect_ms", format!("{:.2}", sec.reflect_ms)),
            ("water_ms", format!("{:.2}", sec.water_ms)),
            ("water", if sec.water_on { "1" } else { "0" }.to_string()),
            // previewr 复刻后端（BECF_OCEAN=1 + 场景有 Water 组件）：
            ("ocean", if sec.ocean_on { "1" } else { "0" }.to_string()),
            ("ocean_ms", format!("{:.2}", sec.ocean_ms)),
            ("ocean_water_ms", format!("{:.2}", sec.ocean_water_ms)),
            ("ocean_shadow_ms", format!("{:.2}", sec.ocean_shadow_ms)),
            ("ocean_tris", sec.ocean_tris.to_string()),
            ("ocean_draws", sec.ocean_draws.to_string()),
            ("passes", sec.passes.to_string()),
        ]);
    }
    if let (Some(eye), Some(tgt)) = (s.cam_eye, s.cam_target) {
        kv.push((
            "cam",
            format!(
                "eye({:.2},{:.2},{:.2}) target({:.2},{:.2},{:.2})",
                eye[0], eye[1], eye[2], tgt[0], tgt[1], tgt[2]
            ),
        ));
    }
    if let Some(f) = s.cam_fov {
        kv.push(("fov", format!("{:.1}", f)));
    }
    match s.luma {
        Some((luma, nonbg)) => {
            kv.push(("luma", format!("{luma:.2}")));
            kv.push(("nonbg", format!("{nonbg:.4}")));
        }
        None => kv.push(("luma", "na".to_string())),
    }
    r.write("frame", &kv);
}

/// 退出汇总。
pub fn finish(code: i32, reason: &str) {
    if let Ok(mut g) = cell().lock() {
        if let Some(r) = g.as_mut() {
            let ms = r.started.elapsed().as_millis();
            let frames = r.frames;
            let black = r.black_events;
            let stem = r.stem.clone();
            r.write(
                "exit",
                &[
                    ("code", code.to_string()),
                    ("reason", reason.to_string()),
                    ("frames", frames.to_string()),
                    ("black_events", black.to_string()),
                    ("elapsed_ms", ms.to_string()),
                ],
            );
            r.closed = true;
            eprintln!("[runlog] 结束：{stem}.log frames={frames} black={black} ms={ms}");
        }
    }
}

/// 安装 panic hook：panic 先写日志再走原 hook（release 是 abort，日志已经落盘）。
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<非字符串 panic>".to_string());
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        event(
            "panic",
            &[("msg", msg.clone()), ("location", loc.clone())],
        );
        eprintln!("[runlog] panic: {msg} @ {loc}");
        prev(info);
    }));
}

/// 便捷：自磁盘读场景并写清单（启动期调用；读失败只记错误，不影响运行）。
pub fn inventory_from_path(scene: &Path, project_root: Option<&Path>) {
    match crate::scene_io::load_world_from_path(scene) {
        Ok(w) => inventory(&w, project_root),
        Err(e) => error("scene_load", &format!("{}: {e}", scene.display())),
    }
}

/// 由实体句柄取世界坐标（诊断/测试用）。
pub fn world_position(world: &EntityWorld, id: EntityId) -> Option<[f32; 3]> {
    world.get(id).map(|e| world_pos(world, e))
}

/// 由 look-at 反解 (yaw, pitch)（弧度，与编辑器相机同口径）。
fn look_angles(eye: [f32; 3], target: [f32; 3]) -> (f32, f32) {
    let d = [eye[0] - target[0], eye[1] - target[1], eye[2] - target[2]];
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-6);
    (d[0].atan2(d[2]), (d[1] / len).clamp(-1.5533, 1.5533).asin())
}

/// 实体世界 yaw（弧度）。
fn yaw_of(world: &EntityWorld, e: &Entity) -> f32 {    world
        .world_transform(e.id)
        .map(|(_, y, _)| y)
        .unwrap_or(e.transform.yaw)
}

/// 相机实体汇报行：`entity id/type=camera/pos/rot/fov/near/far`（+ main/target）。
///
/// 无头相机验收要求“设置/读取后能看见”，因此写日志与读回走同一份数据。
#[allow(clippy::too_many_arguments)]
pub fn camera(
    id: u64,
    name: &str,
    pos: [f32; 3],
    yaw_deg: f32,
    pitch_deg: f32,
    fov_deg: f32,
    near: f32,
    far: f32,
    main: bool,
    eye: Option<[f32; 3]>,
    target: Option<[f32; 3]>,
) {
    event(
        "camera",
        &[
            ("id", format!("#{id}")),
            ("entity", name.to_string()),
            ("type", "camera".into()),
            ("pos", format!("{:.3},{:.3},{:.3}", pos[0], pos[1], pos[2])),
            ("rot", format!("yaw={yaw_deg:.2},pitch={pitch_deg:.2}")),
            ("fov", format!("{fov_deg:.1}")),
            ("near", format!("{near:.3}")),
            ("far", format!("{far:.1}")),
            ("main", main.to_string()),
            (
                "eye",
                eye.map(|e| format!("{:.3},{:.3},{:.3}", e[0], e[1], e[2]))
                    .unwrap_or_else(|| "(none)".into()),
            ),
            (
                "target",
                target
                    .map(|t| format!("{:.3},{:.3},{:.3}", t[0], t[1], t[2]))
                    .unwrap_or_else(|| "(none)".into()),
            ),
        ],
    );
}

// ── P0-I：资产导入 / 实例化 ──────────────────────────────────────────────

/// 资产导入行：`asset_id / dir / obj / src / sha256 / bytes / tris / verts / parts / format`。
///
/// 路径全部是**项目相对**路径（正斜杠）；源文件只给项目内的相对路径与文件名，
/// 不把桌面绝对路径写进日志以外的地方（日志里的 `src` 也是项目内的副本）。
#[allow(clippy::too_many_arguments)]
pub fn asset(
    guid: &str,
    asset_id: &str,
    dir_rel: &str,
    obj_rel: &str,
    source_rel: &str,
    sha256: &str,
    bytes: u64,
    tris: usize,
    verts: usize,
    parts: usize,
    format: &str,
    converter: &str,
) {
    eprintln!(
        "[asset] guid={guid} asset_id={asset_id} dir={dir_rel} mesh={obj_rel} src={source_rel} sha256={sha256} \
         bytes={bytes} tris={tris} verts={verts} parts={parts} format={format}"
    );
    event(
        "asset",
        &[
            ("guid", guid.to_string()),
            ("asset_id", asset_id.to_string()),
            ("dir", dir_rel.to_string()),
            ("mesh", obj_rel.to_string()),
            ("src", source_rel.to_string()),
            ("sha256", sha256.to_string()),
            ("bytes", bytes.to_string()),
            ("tris", tris.to_string()),
            ("verts", verts.to_string()),
            ("parts", parts.to_string()),
            ("format", format.to_string()),
            (
                "converter",
                if converter.is_empty() {
                    "obj直通".to_string()
                } else {
                    converter.to_string()
                },
            ),
        ],
    );
}

/// 资产实例行：场景里挂上来的对象（`EntityId` + 资产 + 组件 + 相对路径）。
pub fn asset_instance(
    id: u64,
    name: &str,
    guid: &str,
    asset_id: &str,
    mesh_rel: &str,
    components: &str,
    pos: [f32; 3],
    script: Option<&str>,
) {
    eprintln!(
        "[asset-instance] id=#{id} entity={name} guid={guid} asset_id={asset_id} mesh={mesh_rel} \
         components={components} pos={:.3},{:.3},{:.3} script={}",
        pos[0],
        pos[1],
        pos[2],
        script.unwrap_or("-")
    );
    event(
        "asset_instance",
        &[
            ("id", format!("#{id}")),
            ("entity", name.to_string()),
            ("guid", guid.to_string()),
            ("asset_id", asset_id.to_string()),
            ("mesh", mesh_rel.to_string()),
            ("components", components.to_string()),
            ("pos", format!("{:.3},{:.3},{:.3}", pos[0], pos[1], pos[2])),
            ("script", script.unwrap_or("-").to_string()),
        ],
    );
}


// ── P0-H：UI（Canvas / Graphic）──────────────────────────────────────────

/// Canvas 行：`entity id/name/mode/camera/sorting/viewport/visible/nodes`。
///
/// `viewport` 是屏幕矩形 `(x, y, w, h)`（px，y 向下）；`skip` 说明本帧为何不绘制。
#[allow(clippy::too_many_arguments)]
pub fn ui_canvas(
    id: u64,
    name: &str,
    mode: &str,
    camera: &str,
    sorting: i32,
    viewport: becf_core::math::Rect,
    visible: bool,
    skip: Option<&str>,
    nodes: usize,
) {
    let cam = if camera.is_empty() { "(main)" } else { camera };
    event(
        "ui_canvas",
        &[
            ("id", format!("#{id}")),
            ("entity", name.to_string()),
            ("type", "canvas".into()),
            ("mode", mode.to_string()),
            ("camera", cam.to_string()),
            ("sorting_order", sorting.to_string()),
            (
                "viewport",
                format!(
                    "{:.1},{:.1},{:.1},{:.1}",
                    viewport.x, viewport.y, viewport.w, viewport.h
                ),
            ),
            ("visible", visible.to_string()),
            ("nodes", nodes.to_string()),
            ("skip", skip.unwrap_or("-").to_string()),
        ],
    );
}

/// UI 元素行：`entity id/name/canvas/widget/text/rect/layer/visible/order`。
///
/// `rect` 是屏幕矩形 `(x, y, w, h)`（px，y 向下，已完成 RectTransform 布局）。
#[allow(clippy::too_many_arguments)]
pub fn ui_node(
    id: u64,
    name: &str,
    canvas: &str,
    widget: &str,
    text: &str,
    rect: becf_core::math::Rect,
    layer: i32,
    visible: bool,
    order: usize,
) {
    event(
        "ui",
        &[
            ("id", format!("#{id}")),
            ("entity", name.to_string()),
            ("canvas", canvas.to_string()),
            ("widget", widget.to_string()),
            ("text", text.to_string()),
            (
                "rect",
                format!("{:.1},{:.1},{:.1},{:.1}", rect.x, rect.y, rect.w, rect.h),
            ),
            ("layer", layer.to_string()),
            ("visible", visible.to_string()),
            ("order", order.to_string()),
        ],
    );
}

/// UI 汇总行（`draws` = 本帧 UI draw call 数 = 可见且非空矩形的节点数）。
pub fn ui_summary(canvases: usize, nodes: usize, draws: usize, w: usize, h: usize) {
    event(
        "ui_draws",
        &[
            ("canvases", canvases.to_string()),
            ("nodes", nodes.to_string()),
            ("draws", draws.to_string()),
            ("viewport", format!("{w}x{h}")),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_script_state_priority() {
        // 磁盘优先：即使内嵌也命中，只要落盘有文件就是 file_ok。
        assert_eq!(classify_script_state(true, true), "file_ok");
        assert_eq!(classify_script_state(true, false), "file_ok");
        // 无磁盘但内嵌命中 → embedded（打包正式包的唯一正常形态）。
        assert_eq!(classify_script_state(false, true), "embedded");
        // 两者都没有才是 file_missing。
        assert_eq!(classify_script_state(false, false), "file_missing");
    }

    #[test]
    fn terminal_writer_does_not_panic_without_started_log() {
        // 未 start runlog 时 event() 静默丢弃；不能 panic。
        script_terminal(ScriptTerminal {
            entity: "Bird",
            event: "update",
            path: "scripts/player.lua",
            abs: "",
            enabled: true,
            state: "embedded",
            source: Some("embedded"),
            reason: None,
        });
        script_failed("Bird", "scripts/player.py", "boom");
    }
}


