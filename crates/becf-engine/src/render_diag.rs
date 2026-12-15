//! C（2026-12-14）：可开关的渲染诊断。
//!
//! 目标：只靠**引擎自己已经知道的事实**，每秒落一行汇总，回答四个问题：
//! 1. 这一秒花了多少 draw call / 多少帧、fps 与 frame_ms；
//! 2. 每个"材质槽"走的是**贴图采样**还是**纯色 Kd**（2D 以精灵/瓦片组件的
//!    `texture` 字段为准；3D 以 `.level` 烘焙段的 `map_kd` + UV 完整性为准，
//!    与 `editor_render.rs` 的判定同一口径）；
//! 3. mip 链与各向异性过滤**是否生效**（mip：引擎软件 mip 链受
//!    `BECF_TEX_NOMIP` 控制、且只对 `Linear` 过滤 + ≥2px 的贴图生效；
//!    aniso：现查当前 GL 上下文的扩展串与 `MAX_TEXTURE_MAX_ANISOTROPY_EXT`，
//!    查询不到时如实写 `unknown`，绝不假装）；
//! 4. 被近/远裁面挡在视锥外的网格（相机 eye/forward + near/far + 实体 AABB
//!    估算，`est` 后缀标明是估算；渲染器实际画了哪些网格另有 `drawn/hidden/missing`
//!    三个来自渲染器自身的计数）。
//!
//! 开关（默认关闭，关了就只剩一次 bool 判断/帧）：
//! - 环境变量 `BECF_RENDER_LOG=1`；
//! - 编辑器日志面板的「渲染诊断」复选框（`RenderDiag::set_enabled`）。
//!
//! 落盘：`logs/render-<YYYYMMDD-HHMMSS>.log`（目录优先级同编辑器日志：
//! `BECF_PROJECT_ROOT` > 项目根 > 引擎临时目录，E 盘优先）。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::entity::{EntityWorld, EntityKind};
use crate::game::EditorCamera;

/// 材质槽走哪条路。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatPath {
    /// 有贴图（2D：`Sprite.texture`/`Tilemap.texture` 非空；3D：`map_kd` 且 UV 完整）。
    Texture,
    /// 无贴图，走纯色（3D：MTL `Kd`；2D：实体/组件颜色）。
    Flat,
}

/// 2D 组件贴图字段 → 材质路径（空串/纯空白 = 纯色）。
pub fn class_2d_texture(texture: &str) -> MatPath {
    if texture.trim().is_empty() {
        MatPath::Flat
    } else {
        MatPath::Texture
    }
}

/// 3D 烘焙段 → 材质路径（`map_kd` 有值且 UV 与位置等长才算贴图，与渲染器同口径）。
pub fn class_3d_part(map_kd: Option<&str>, uv_len: usize, pos_len: usize) -> MatPath {
    match map_kd {
        Some(kd) if !kd.trim().is_empty() && uv_len == pos_len && pos_len > 0 => MatPath::Texture,
        _ => MatPath::Flat,
    }
}

/// mip 链是否生效（编辑器/引擎侧能证明的部分）：
/// `BECF_TEX_NOMIP` 未设置 + 线性过滤 + 尺寸 ≥2px 才生成软件 mip 链。
pub fn mip_state_from_env(nomip_set: bool) -> &'static str {
    if nomip_set {
        "off(BECF_TEX_NOMIP)"
    } else {
        "on(软件 mip 链，Linear 且 ≥2px)"
    }
}

/// 各向异性描述（扩展存在时上传按 8x 设置，见 gl_fixed 纹理上传）。
pub fn aniso_state(ext: bool, max_aniso: f32) -> String {
    if !ext {
        return "unsupported(无 GL_EXT_texture_filter_anisotropic)".to_string();
    }
    if max_aniso > 1.0 {
        format!(
            "8x(上传按 8.0 设置；驱动上限 {:.0}x)",
            max_aniso
        )
    } else {
        "ext-present(驱动上限≤1x，实际不生效)".to_string()
    }
}

/// 视锥外的网格分类（估算）：整体在近面之前 / 远面之后。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrustumCull {
    Inside,
    Near,
    Far,
}

/// 用相机 eye/forward + near/far 与实体 AABB 估算该网格是否被近/远面整体裁掉。
///
/// 正交相机（2D）不做近远面判定（2D 靠 sorting layer 画序，near/far 只影响
/// 深度范围），一律返回 [`FrustumCull::Inside`]。
pub fn frustum_cull(
    cam: &EditorCamera,
    near: f32,
    far: f32,
    bmin: [f32; 3],
    bmax: [f32; 3],
) -> FrustumCull {
    if cam.ortho_half_h.is_some() {
        return FrustumCull::Inside;
    }
    let center = [
        (bmin[0] + bmax[0]) * 0.5,
        (bmin[1] + bmax[1]) * 0.5,
        (bmin[2] + bmax[2]) * 0.5,
    ];
    let radius = {
        let dx = (bmax[0] - bmin[0]) * 0.5;
        let dy = (bmax[1] - bmin[1]) * 0.5;
        let dz = (bmax[2] - bmin[2]) * 0.5;
        (dx * dx + dy * dy + dz * dz).sqrt()
    };
    let fwd = {
        let d = [
            cam.target.x - cam.eye.x,
            cam.target.y - cam.eye.y,
            cam.target.z - cam.eye.z,
        ];
        let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        if len <= 1e-6 {
            [0.0, 0.0, -1.0]
        } else {
            [d[0] / len, d[1] / len, d[2] / len]
        }
    };
    let depth = (center[0] - cam.eye.x) * fwd[0]
        + (center[1] - cam.eye.y) * fwd[1]
        + (center[2] - cam.eye.z) * fwd[2];
    if depth + radius < near {
        FrustumCull::Near
    } else if depth - radius > far {
        FrustumCull::Far
    } else {
        FrustumCull::Inside
    }
}

/// 一帧的输入（由 `app.rs` 采好后喂进来；全是引擎已有计数，不重复计算几何）。
#[derive(Clone, Debug, Default)]
pub struct FrameSample {
    pub fps: f32,
    pub backend: String,
    pub draw_calls: u64,
    /// 本帧精灵/瓦片四边形数（2D 渲染器自己报的）。
    pub quads_2d: usize,
    pub sprites_tex: usize,
    pub sprites_flat: usize,
    pub tiles_tex: usize,
    pub tiles_flat: usize,
    pub part_tex: usize,
    pub part_flat: usize,
    pub mesh_drawn: usize,
    pub mesh_hidden: usize,
    pub mesh_missing: usize,
    pub cull_near: usize,
    pub cull_far: usize,
    pub near: f32,
    pub far: f32,
}

/// 上一次 GPU 能力探测的结果（只探一次，探测失败也不重试到刷屏）。
#[derive(Clone, Debug, Default)]
pub struct GpuCaps {
    pub probed: bool,
    pub is_gl: bool,
    /// `GL_EXT_texture_filter_anisotropic` 是否存在。
    pub aniso_ext: bool,
    /// `GL_MAX_TEXTURE_MAX_ANISOTROPY_EXT`（拿不到写 0）。
    pub max_aniso: f32,
    /// 探测失败原因（有值就原样写进日志）。
    pub note: Option<String>,
}

#[cfg(target_os = "windows")]
mod glq {
    #[link(name = "opengl32")]
    extern "system" {
        pub fn glGetString(name: u32) -> *const u8;
        pub fn glGetFloatv(pname: u32, data: *mut f32);
    }
}

#[cfg(target_os = "windows")]
fn probe_gl_caps() -> GpuCaps {
    const GL_EXTENSIONS: u32 = 0x1F03;
    const GL_MAX_TEXTURE_MAX_ANISOTROPY_EXT: u32 = 0x84FF;
    // 只读：当前线程的 GL 上下文由 gl_fixed 在帧内 make_current；
    // 取不到（null）说明此刻无 GL 上下文，如实记 note。
    let mut caps = GpuCaps {
        probed: true,
        is_gl: true,
        ..Default::default()
    };
    unsafe {
        let p = glq::glGetString(GL_EXTENSIONS);
        if p.is_null() {
            caps.note = Some("glGetString(GL_EXTENSIONS)=null（当前无 GL 上下文）".to_string());
            return caps;
        }
        let mut s = String::new();
        let mut i = 0isize;
        loop {
            let c = *p.offset(i);
            if c == 0 || i > 65536 {
                break;
            }
            s.push(c as char);
            i += 1;
        }
        caps.aniso_ext = s.contains("GL_EXT_texture_filter_anisotropic");
        if caps.aniso_ext {
            let mut v = [0.0f32];
            glq::glGetFloatv(GL_MAX_TEXTURE_MAX_ANISOTROPY_EXT, v.as_mut_ptr());
            caps.max_aniso = v[0];
        }
    }
    caps
}

#[cfg(not(target_os = "windows"))]
fn probe_gl_caps() -> GpuCaps {
    GpuCaps {
        probed: true,
        is_gl: true,
        note: Some("非 Windows 平台无 GL 探针".to_string()),
        ..Default::default()
    }
}

/// 渲染诊断累计器（每秒 flush 一行）。
pub struct RenderDiag {
    enabled: bool,
    /// 编辑器复选框（与 `BECF_RENDER_LOG` 取或）。
    checkbox: bool,
    path: Option<PathBuf>,
    started: Instant,
    window_start: Instant,
    frames: u64,
    draw_calls: u64,
    quads_2d: u64,
    last: FrameSample,
    /// 累计材质槽（每秒取最后一帧的值，不跨秒相加）。
    mats: (usize, usize, usize, usize, usize, usize),
    lines: u64,
    caps: GpuCaps,
    /// 日志目录解析（懒：打开时才建目录/建文件）。
    logs_dir: Option<PathBuf>,
}

impl RenderDiag {
    pub fn new() -> Self {
        let enabled = std::env::var_os("BECF_RENDER_LOG").is_some_and(|v| {
            let s = v.to_string_lossy().to_ascii_lowercase();
            !(s == "0" || s == "off" || s == "false")
        });
        let now = Instant::now();
        Self {
            enabled,
            checkbox: false,
            path: None,
            started: now,
            window_start: now,
            frames: 0,
            draw_calls: 0,
            quads_2d: 0,
            last: FrameSample::default(),
            mats: (0, 0, 0, 0, 0, 0),
            lines: 0,
            caps: GpuCaps::default(),
            logs_dir: None,
        }
    }

    /// 当前是否开启（`BECF_RENDER_LOG=1` 或复选框）。
    pub fn is_enabled(&self) -> bool {
        self.enabled || self.checkbox
    }

    /// 复选框切换（返回切换后的状态）。关掉时不删已有日志，只停写。
    pub fn set_enabled(&mut self, on: bool) {
        self.checkbox = on;
    }

    /// 复选框状态（UI 画勾用）。
    pub fn checkbox(&self) -> bool {
        self.checkbox
    }

    /// 落盘路径（开启且已 flush 过才有值）。
    pub fn log_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 设定日志目录（编辑器在初始化时用与脚本错误同一个 `logs` 目录）。
    pub fn set_logs_dir(&mut self, dir: PathBuf) {
        self.logs_dir = Some(dir);
    }

    fn ensure_path(&mut self) {
        if self.path.is_some() {
            return;
        }
        let dir = self
            .logs_dir
            .clone()
            .or_else(|| std::env::var_os("BECF_PROJECT_ROOT").map(|p| PathBuf::from(p).join("logs")))
            .unwrap_or_else(|| PathBuf::from("E:\\becf\\tmp\\editor-logs"));
        let _ = std::fs::create_dir_all(&dir);
        let stamp = chrono_stamp();
        let p = dir.join(format!("render-{stamp}.log"));
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        self.path = Some(p);
    }

    /// 每帧调用（关闭时立即返回，零成本）。
    ///
    /// 返回 `Some(line)` 表示这一秒到点：调用方把它写进编辑器日志面板；
    /// 落盘由本模块自己做（追加写在同一个文件里）。
    pub fn note_frame(&mut self, s: FrameSample) -> Option<String> {
        if !self.is_enabled() {
            return None;
        }
        self.ensure_path();
        self.frames += 1;
        self.draw_calls += s.draw_calls;
        self.quads_2d += s.quads_2d as u64;
        self.mats = (
            s.sprites_tex,
            s.sprites_flat,
            s.tiles_tex,
            s.tiles_flat,
            s.part_tex,
            s.part_flat,
        );
        self.last = s;
        if self.window_start.elapsed() < Duration::from_secs(1) {
            return None;
        }
        let line = self.flush_line();
        self.window_start = Instant::now();
        self.frames = 0;
        self.draw_calls = 0;
        self.quads_2d = 0;
        self.lines += 1;
        Some(line)
    }

    fn flush_line(&mut self) -> String {
        let s = self.last.clone();
        let secs = self.started.elapsed().as_secs_f32();
        let frames = self.frames.max(1);
        let dc_per_frame = self.draw_calls as f32 / frames as f32;
        let frame_ms = if s.fps > 0.0 { 1000.0 / s.fps } else { 0.0 };
        // GL 能力只在真正用 GL 后端时探（vk 后端没有 GL 上下文，探了也是 null）。
        if !self.caps.probed && s.backend.starts_with("gl") {
            self.caps = probe_gl_caps();
        }
        let mip = mip_state_from_env(std::env::var_os("BECF_TEX_NOMIP").is_some());
        let aniso = if self.caps.probed && self.caps.is_gl {
            match &self.caps.note {
                Some(n) => format!("unknown({n})"),
                None => aniso_state(self.caps.aniso_ext, self.caps.max_aniso),
            }
        } else {
            "unknown(非 GL 后端未探测)".to_string()
        };
        let (st, sf, tt, tf, pt, pf) = self.mats;
        let line = format!(
            "[render-diag] t={secs:.1}s fps={fps:.1} frame_ms={frame_ms:.2} \
draw_calls={dc:.1}/帧 quads_2d={q:.1}/帧 \
mats(sprite_tex={st} sprite_flat={sf} tile_tex={tt} tile_flat={tf} mesh_part_tex={pt} mesh_part_flat={pf}) \
mesh(drawn={md} hidden={mh} missing={mm}) \
cull(near={cn} far={cf}) near={near:.3} far={far:.1} \
mip={mip} aniso={aniso} backend={backend}",
            secs = secs,
            fps = s.fps,
            frame_ms = frame_ms,
            dc = dc_per_frame,
            q = self.quads_2d as f32 / frames as f32,
            st = st,
            sf = sf,
            tt = tt,
            tf = tf,
            pt = pt,
            pf = pf,
            md = s.mesh_drawn,
            mh = s.mesh_hidden,
            mm = s.mesh_missing,
            cn = s.cull_near,
            cf = s.cull_far,
            near = s.near,
            far = s.far,
            mip = mip,
            aniso = aniso,
            backend = s.backend,
        );
        if let Some(path) = self.path.clone() {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                let _ = writeln!(f, "{line}");
            }
        }
        line
    }

    /// 当前日志文件（证据 JSON / 文档引用用）。
    pub fn path_display(&self) -> String {
        self.path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    }

    /// 已落盘行数。
    pub fn line_count(&self) -> u64 {
        self.lines
    }

    /// 采集一帧的 2D/3D 材质槽与被裁网格（纯只读遍历世界）。
    pub fn sample_world(
        &mut self,
        world: &EntityWorld,
        cam: Option<&EditorCamera>,
        near: f32,
        far: f32,
    ) -> (usize, usize, usize, usize, usize, usize, usize, usize) {
        let mut sp_tex = 0usize;
        let mut sp_flat = 0usize;
        let mut tl_tex = 0usize;
        let mut tl_flat = 0usize;
        let mut pt_tex = 0usize;
        let mut pt_flat = 0usize;
        let mut cull_near = 0usize;
        let mut cull_far = 0usize;
        for e in &world.entities {
            if !e.active || !e.visible {
                continue;
            }
            for s in &e.sprites {
                match class_2d_texture(&s.texture) {
                    MatPath::Texture => sp_tex += 1,
                    MatPath::Flat => sp_flat += 1,
                }
            }
            for t in &e.tilemaps {
                match class_2d_texture(&t.texture) {
                    MatPath::Texture => tl_tex += 1,
                    MatPath::Flat => tl_flat += 1,
                }
            }
            if let Some(m) = &e.mesh {
                // 3D：`.level` 烘焙段的 map_kd + UV 完整性（渲染器同一口径）。
                if let Some(parts) = crate::level::mesh_parts(&m.volume) {
                    let seg = m
                        .segment
                        .split('@')
                        .next()
                        .unwrap_or(m.segment.as_str())
                        .to_string();
                    let mut counted = false;
                    for (i, part) in parts.iter().enumerate() {
                        // 段名匹配：`volume#segment` 里的 segment 可能是段名或
                        // `段名/子网格序`；按前缀匹配，避免漏计。
                        if !seg.is_empty() && !part.name.starts_with(&seg) && i > 0 {
                            continue;
                        }
                        counted = true;
                        match class_3d_part(part.map_kd.as_deref(), part.uvs.len(), part.positions.len())
                        {
                            MatPath::Texture => pt_tex += 1,
                            MatPath::Flat => pt_flat += 1,
                        }
                    }
                    if !counted && !parts.is_empty() {
                        for part in &parts {
                            match class_3d_part(
                                part.map_kd.as_deref(),
                                part.uvs.len(),
                                part.positions.len(),
                            ) {
                                MatPath::Texture => pt_tex += 1,
                                MatPath::Flat => pt_flat += 1,
                            }
                        }
                    }
                }
                if let Some(c) = cam {
                    if let Some((mn, mx)) = crate::editor_render::mesh_bounds(&m.volume, &m.segment)
                    {
                        let off = e.transform.pos;
                        let bmin = [mn[0] + off[0], mn[1] + off[1], mn[2] + off[2]];
                        let bmax = [mx[0] + off[0], mx[1] + off[1], mx[2] + off[2]];
                        match frustum_cull(c, near, far, bmin, bmax) {
                            FrustumCull::Near => cull_near += 1,
                            FrustumCull::Far => cull_far += 1,
                            FrustumCull::Inside => {}
                        }
                    } else if e.kind == EntityKind::Mesh {
                        // 拿不到几何 AABB 的网格按点 AABB 估（记录口径见文档）。
                        let p = e.transform.pos;
                        let s = e.transform.scale;
                        let bmin = [p[0] - s[0] * 0.5, p[1] - s[1] * 0.5, p[2] - s[2] * 0.5];
                        let bmax = [p[0] + s[0] * 0.5, p[1] + s[1] * 0.5, p[2] + s[2] * 0.5];
                        match frustum_cull(c, near, far, bmin, bmax) {
                            FrustumCull::Near => cull_near += 1,
                            FrustumCull::Far => cull_far += 1,
                            FrustumCull::Inside => {}
                        }
                    }
                }
            }
        }
        (sp_tex, sp_flat, tl_tex, tl_flat, pt_tex, pt_flat, cull_near, cull_far)
    }
}

impl Default for RenderDiag {
    fn default() -> Self {
        Self::new()
    }
}

/// `YYYYMMDD-HHMMSS` 本地时间戳（只用于文件名；不引第三方日期库）。
fn chrono_stamp() -> String {
    let (y, mo, d, h, mi, s) = local_now_parts();
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// 从系统时间算本地时间（UTC+8 固定偏移；本项目全部在 CST 环境跑）。
fn local_now_parts() -> (i32, u32, u32, u32, u32, u32) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64
        + 8 * 3600;
    let days = secs / 86400;
    let tod = secs % 86400;
    let (h, mi, s) = ((tod / 3600) as u32, ((tod % 3600) / 60) as u32, (tod % 60) as u32);
    // 1970-01-01 起算的民用历（Howard Hinnant 算法）。
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (y + if m <= 2 { 1 } else { 0 }) as i32;
    (y, m, d, h, mi, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_2d_texture_empty_is_flat() {
        assert_eq!(class_2d_texture(""), MatPath::Flat);
        assert_eq!(class_2d_texture("   "), MatPath::Flat);
        assert_eq!(class_2d_texture("assets/art/chars/adv_a.png"), MatPath::Texture);
    }

    #[test]
    fn class_3d_part_needs_map_kd_and_uv() {
        assert_eq!(class_3d_part(None, 4, 4), MatPath::Flat);
        assert_eq!(class_3d_part(Some(""), 4, 4), MatPath::Flat);
        assert_eq!(class_3d_part(Some("t/0.png"), 0, 4), MatPath::Flat);
        assert_eq!(class_3d_part(Some("t/0.png"), 4, 4), MatPath::Texture);
    }

    #[test]
    fn mip_state_reflects_env() {
        assert!(mip_state_from_env(true).starts_with("off"));
        assert!(mip_state_from_env(false).starts_with("on"));
    }

    #[test]
    fn aniso_state_is_honest() {
        assert!(aniso_state(false, 16.0).starts_with("unsupported"));
        assert!(aniso_state(true, 16.0).starts_with("8x"));
        assert!(aniso_state(true, 1.0).starts_with("ext-present"));
    }

    #[test]
    fn frustum_ortho_never_culls() {
        let cam = EditorCamera::orthographic(
            becf_core::math::Vec3::new(0.0, 0.0, -10.0),
            becf_core::math::Vec3::new(0.0, 0.0, 0.0),
            becf_core::math::Vec3::new(0.0, 1.0, 0.0),
            4.0,
        );
        assert_eq!(
            frustum_cull(&cam, 0.1, 1000.0, [-50.0, -50.0, -50.0], [-49.0, -49.0, -49.0]),
            FrustumCull::Inside
        );
    }

    #[test]
    fn frustum_perspective_near_and_far() {
        let cam = EditorCamera::perspective(
            becf_core::math::Vec3::new(0.0, 0.0, 0.0),
            becf_core::math::Vec3::new(0.0, 0.0, -1.0),
            becf_core::math::Vec3::new(0.0, 1.0, 0.0),
            1.0,
        );
        // 在相机背后 10 单位 → 近裁
        assert_eq!(
            frustum_cull(&cam, 0.1, 100.0, [-1.0, -1.0, 9.0], [1.0, 1.0, 11.0]),
            FrustumCull::Near
        );
        // 前方 200 单位 → 远裁
        assert_eq!(
            frustum_cull(&cam, 0.1, 100.0, [-1.0, -1.0, -201.0], [1.0, 1.0, -199.0]),
            FrustumCull::Far
        );
        // 前方 5 单位 → 可见
        assert_eq!(
            frustum_cull(&cam, 0.1, 100.0, [-1.0, -1.0, -6.0], [1.0, 1.0, -4.0]),
            FrustumCull::Inside
        );
    }

    #[test]
    fn disabled_diag_never_flushes() {
        let mut d = RenderDiag::new();
        // 环境不设 BECF_RENDER_LOG 的进程里这是关闭态；此处强制关掉两边。
        d.set_enabled(false);
        d.enabled = false;
        assert!(!d.is_enabled());
        let out = d.note_frame(FrameSample {
            fps: 60.0,
            backend: "gl".into(),
            draw_calls: 12,
            ..Default::default()
        });
        assert!(out.is_none());
        assert_eq!(d.line_count(), 0);
    }

    #[test]
    fn flush_line_contains_required_fields() {
        let mut d = RenderDiag::new();
        d.enabled = true;
        d.set_logs_dir(PathBuf::from("E:\\becf\\tmp\\render-diag-test"));
        d.window_start = Instant::now() - Duration::from_millis(1500);
        let line = d
            .note_frame(FrameSample {
                fps: 59.5,
                backend: "gl".into(),
                draw_calls: 7,
                quads_2d: 12,
                sprites_tex: 2,
                tiles_tex: 1,
                near: 0.1,
                far: 1000.0,
                ..Default::default()
            })
            .expect("满 1s 必须 flush");
        for key in [
            "[render-diag]",
            "fps=",
            "frame_ms=",
            "draw_calls=",
            "quads_2d=",
            "mats(",
            "mesh(",
            "cull(",
            "mip=",
            "aniso=",
            "backend=",
        ] {
            assert!(line.contains(key), "缺字段 {key}: {line}");
        }
    }
}
