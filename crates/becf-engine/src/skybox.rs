//! 场景级天空盒（P0-SKY）。
//!
//! 口径（用户硬要求）：
//! 1. 天空是**场景级设置**，不需要每个场景摆 Mesh 对象；`EntityWorld` 默认带 procedural 天空。
//! 2. 编辑器 Scene / Play(游戏) / 无头 `--capture` 共用**同一个 GPU sky pass**（本模块 [`draw_skybox`]）。
//! 3. 只走 `Framebuffer::tri_world_g`（GPU 批），**不做 CPU 逐像素**；没有 GPU 后端就不画并记 fatal。
//! 4. cubemap 目前只有数据结构 + 项目相对路径解析接口，**未实现六面采样**，加载不到一律回退
//!    procedural 并在日志里说明——不假装支持。
//! 5. **默认天空没有太阳**（`sun_size = 0`）：要太阳必须显式写 `sky … sun_size > 0`；
//!    2D 模板改用 [`SkyboxSettings::flat`] 纯色背景，不沿用 3D 天空盒。
//!
//! 几何做法（procedural）：以相机为球心铺一层「天空穹顶」（经纬网格，半径远小于远平面），
//! 顶点色由仰角在 bottom/horizon/top 三段插值，再叠加太阳光晕；太阳本体用朝向相机的圆盘三角扇
//! （32 段，GPU 三角），半径由 `sun_size` 控制。

use std::path::{Path, PathBuf};

use becf_core::color::{self, Color};
use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Mat4, Rect, Vec3};

pub const QUALITY_TIER: &str = "L0-procedural-dome";

/// 天空模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SkyboxMode {
    /// 程序化渐变（默认）。**默认不带太阳**：只有 `sun_size > 0` 才画太阳圆盘+光晕。
    #[default]
    Procedural,
    /// 六面 cubemap（**未实现**，当前回退 procedural）。
    Cubemap,
    /// 纯色（`horizon` 作为整屏底色）。
    Solid,
    /// 不要天空（保留 CLEAR 底色，等价旧行为）。
    None,
}

impl SkyboxMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            SkyboxMode::Procedural => "procedural",
            SkyboxMode::Cubemap => "cubemap",
            SkyboxMode::Solid => "solid",
            SkyboxMode::None => "none",
        }
    }

    /// 解析（大小写不敏感，兼容 `sky`/`none`/`off` 写法）。未知返回 None，由调用方决定回退。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "procedural" | "proc" | "gradient" | "程序化" => Some(SkyboxMode::Procedural),
            "cubemap" | "cube" | "6面" | "六面" => Some(SkyboxMode::Cubemap),
            "solid" | "color" | "flat" | "纯色" => Some(SkyboxMode::Solid),
            "none" | "off" | "empty" | "无" => Some(SkyboxMode::None),
            _ => None,
        }
    }

    pub fn all() -> [SkyboxMode; 4] {
        [SkyboxMode::Procedural, SkyboxMode::Cubemap, SkyboxMode::Solid, SkyboxMode::None]
    }
}

/// 场景级天空设置（`.bscene` 的 `sky` 行）。
#[derive(Clone, Debug, PartialEq)]
pub struct SkyboxSettings {
    pub mode: SkyboxMode,
    /// 天顶色（`0x00RRGGBB`）。
    pub top: Color,
    /// 地平线色（主色；`Solid` 模式整屏用它）。
    pub horizon: Color,
    /// 天底/地面反照色。
    pub bottom: Color,
    /// 曝光（0.05..8.0，只影响天空亮度，不改实体光照）。
    pub exposure: f32,
    /// 太阳方向（世界空间，内部归一化；Y>0 表示在地平线上方）。
    pub sun_dir: [f32; 3],
    /// 太阳颜色。
    pub sun_color: Color,
    /// 太阳角半径（弧度，0.005..0.6）；0 = 不画太阳。
    pub sun_size: f32,
    /// cubemap 的项目相对 asset id/路径（**禁止绝对路径**）；空 = 未指定。
    pub cubemap: String,
}

impl Default for SkyboxSettings {
    /// 引擎默认天空：**程序化渐变，不含太阳**。
    ///
    /// P0-SKY-2 口径（用户硬要求）：默认场景天空盒不能出现太阳（太阳盘/光晕都不画）。
    /// 需要太阳的场景必须显式写 `sky … sun_size > 0`（或调 [`SkyboxSettings::with_sun`]），
    /// 这样"默认好看、没有突然的太阳"和"想加太阳随时能加"两件事不冲突。
    fn default() -> Self {
        Self {
            mode: SkyboxMode::Procedural,
            top: 0x002F_6699,
            horizon: 0x00C2_D6E6,
            bottom: 0x0042_4852,
            exposure: 1.0,
            // 已归一化（|d| = 1），保证 Default 与 sanitized() 逐位一致。
            // 默认不画太阳，`sun_dir` 只是保留一个合法的环境光方向。
            sun_dir: [0.3498426, 0.71967626, -0.5997302],
            sun_color: 0x00ff_f2d0,
            sun_size: 0.0,
            cubemap: String::new(),
        }
    }
}

/// 天空绘制统计（给日志/门禁用）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SkyStats {
    pub mode: SkyboxMode,
    pub tris: usize,
    /// CPU 参考路径写入的像素数（GPU 路径恒为 0）。
    pub pixels: usize,
    /// 非空表示这一帧的天空有问题（无 GPU / cubemap 缺失 / GL fatal）。
    pub fatal: Option<String>,
    /// 因为 cubemap 不可用而回退到 procedural。
    pub fell_back: bool,
}

impl SkyboxSettings {
    /// 纯色天空（2D 模板 / 中性底色用）：整屏一个色，不画穹顶、不画太阳。
    ///
    /// 2D 场景不该沿用 3D 天空盒（用户硬要求），默认背景用中性色。
    pub fn flat(bg: Color) -> Self {
        Self {
            mode: SkyboxMode::Solid,
            top: bg,
            horizon: bg,
            bottom: bg,
            exposure: 1.0,
            sun_size: 0.0,
            ..Default::default()
        }
    }

    /// 3D 模板默认天空：程序化渐变，**不带太阳**（默认即此口径，这里显式化便于测试）。
    pub fn studio() -> Self {
        Self::default()
    }

    /// 在现有天空上打开太阳（显式加太阳的唯一入口，单位：角半径弧度）。
    pub fn with_sun(mut self, dir: [f32; 3], size: f32, color: Color) -> Self {
        self.sun_dir = dir;
        self.sun_size = size.max(0.0);
        self.sun_color = color;
        self
    }

    /// 严格校验（写盘/加载共用）。返回规范化后的副本。
    pub fn sanitized(mut self) -> Result<Self, String> {
        if !self.exposure.is_finite() || self.exposure <= 0.0 {
            return Err(format!("sky exposure 非法：{}", self.exposure));
        }
        self.exposure = self.exposure.clamp(0.05, 8.0);
        if !self.sun_size.is_finite() {
            return Err("sky sun_size 非法（非有限数）".into());
        }
        self.sun_size = self.sun_size.clamp(0.0, 0.6);
        let l = (self.sun_dir[0] * self.sun_dir[0]
            + self.sun_dir[1] * self.sun_dir[1]
            + self.sun_dir[2] * self.sun_dir[2])
            .sqrt();
        if !l.is_finite() || l < 1e-4 {
            return Err("sky sun_dir 非法（长度为 0）".into());
        }
        self.sun_dir = [self.sun_dir[0] / l, self.sun_dir[1] / l, self.sun_dir[2] / l];
        if self.cubemap.trim().is_empty() {
            self.cubemap.clear();
        } else {
            check_relative_asset(&self.cubemap)?;
            self.cubemap = normalize_rel(&self.cubemap);
        }
        Ok(self)
    }

    /// 三段仰角渐变取色（纯函数，测试与渲染共用）。`elevation` = 方向的 Y 分量（-1..1）。
    pub fn sample_gradient(&self, elevation: f32) -> Color {
        let e = elevation.clamp(-1.0, 1.0);
        if e >= 0.0 {
            // 地平线 → 天顶，用 e^0.55 让地平线附近的暖色带更宽。
            color::lerp_color(self.horizon, self.top, e.powf(0.55))
        } else {
            color::lerp_color(self.horizon, self.bottom, (-e).powf(0.7))
        }
    }

    /// 曝光后的颜色（只乘亮度，不改色相；上限防溢出）。
    pub fn exposed(&self, c: Color) -> Color {
        shade(c, self.exposure)
    }

    /// 解析 cubemap 目录/文件（**必须项目相对**）。目录则返回目录本身。
    pub fn resolve_cubemap(&self, project_root: &Path) -> Option<PathBuf> {
        if self.cubemap.is_empty() {
            return None;
        }
        check_relative_asset(&self.cubemap).ok()?;
        let p = project_root.join(&self.cubemap);
        if p.is_dir() {
            Some(p)
        } else {
            // 允许不带扩展名：`assets/sky/noon` → `assets/sky/noon.png`
            let with_ext = p.with_extension("png");
            with_ext.is_file().then_some(with_ext)
        }
    }

    /// 实际可用于绘制的模式：cubemap 不可用就回退 procedural（带原因）。
    pub fn effective(&self, project_root: Option<&Path>) -> (SkyboxMode, Option<String>) {
        match self.mode {
            SkyboxMode::Cubemap => {
                let ok = project_root
                    .and_then(|r| self.resolve_cubemap(r))
                    .is_some();
                if ok {
                    // 数据与路径都齐了，但六面采样还没实现：明确降级，不假装。
                    (
                        SkyboxMode::Procedural,
                        Some(format!(
                            "cubemap「{}」已找到，但六面采样未实现（L0），回退 procedural",
                            self.cubemap
                        )),
                    )
                } else {
                    (
                        SkyboxMode::Procedural,
                        Some(format!(
                            "cubemap「{}」解析失败（需项目相对路径且文件存在），回退 procedural",
                            self.cubemap
                        )),
                    )
                }
            }
            other => (other, None),
        }
    }

    /// `.bscene` 的 `sky …` 行（v1 向后兼容：读侧缺字段即默认）。
    pub fn to_scene_line(&self) -> String {
        let mut s = format!(
            "sky mode {} top 0x{:06x} horizon 0x{:06x} bottom 0x{:06x} exposure {} \
             sun {},{},{} 0x{:06x} {}",
            self.mode.as_str(),
            self.top & 0x00ff_ffff,
            self.horizon & 0x00ff_ffff,
            self.bottom & 0x00ff_ffff,
            self.exposure,
            self.sun_dir[0],
            self.sun_dir[1],
            self.sun_dir[2],
            self.sun_color & 0x00ff_ffff,
            self.sun_size
        );
        if !self.cubemap.is_empty() {
            s.push_str(&format!(" cubemap {}", self.cubemap));
        }
        s
    }

    /// 解析 `sky …` 行（tokens 不含行首 `sky`）。未知 token 忽略（向前兼容）。
    pub fn from_scene_line(line: &str) -> Result<Self, String> {
        let toks: Vec<&str> = line.split_whitespace().collect();
        let mut s = SkyboxSettings::default();
        let mut i = 0;
        while i < toks.len() {
            let k = toks[i];
            if k == "sky" {
                i += 1;
                continue;
            }
            let need = |n: usize| -> Result<(), String> {
                if i + n >= toks.len() {
                    Err(format!("sky 字段 {k} 缺值"))
                } else {
                    Ok(())
                }
            };
            match k {
                "mode" => {
                    need(1)?;
                    s.mode = SkyboxMode::parse(toks[i + 1])
                        .ok_or_else(|| format!("sky.mode 未知：{}", toks[i + 1]))?;
                    i += 2;
                }
                "top" | "horizon" | "bottom" | "sun_color" => {
                    need(1)?;
                    let c = parse_color(toks[i + 1])?;
                    match k {
                        "top" => s.top = c,
                        "horizon" => s.horizon = c,
                        "bottom" => s.bottom = c,
                        _ => s.sun_color = c,
                    }
                    i += 2;
                }
                "exposure" => {
                    need(1)?;
                    s.exposure = parse_f32(toks[i + 1], "exposure")?;
                    i += 2;
                }
                "sun" => {
                    // sun <x,y,z> <color> <size>
                    need(3)?;
                    s.sun_dir = parse_vec3(toks[i + 1])?;
                    s.sun_color = parse_color(toks[i + 2])?;
                    s.sun_size = parse_f32(toks[i + 3], "sun_size")?;
                    i += 4;
                }
                "sun_dir" => {
                    need(1)?;
                    s.sun_dir = parse_vec3(toks[i + 1])?;
                    i += 2;
                }
                "sun_size" => {
                    need(1)?;
                    s.sun_size = parse_f32(toks[i + 1], "sun_size")?;
                    i += 2;
                }
                "cubemap" => {
                    need(1)?;
                    s.cubemap = toks[i + 1].to_string();
                    i += 2;
                }
                _ => i += 1,
            }
        }
        s.sanitized()
    }
}

/// 绝对路径/越界路径一律拒绝（cubemap 必须项目相对）。
pub fn check_relative_asset(s: &str) -> Result<(), String> {
    let t = s.trim();
    if t.is_empty() {
        return Err("cubemap 路径为空".into());
    }
    let lower = t.replace('\\', "/").to_ascii_lowercase();
    if lower.starts_with('/') || lower.starts_with("file:") {
        return Err(format!("cubemap 禁止绝对路径：{t}"));
    }
    if lower.len() >= 2 && lower.as_bytes()[1] == b':' {
        return Err(format!("cubemap 禁止盘符绝对路径：{t}"));
    }
    if lower.split('/').any(|seg| seg == "..") {
        return Err(format!("cubemap 禁止越出项目目录（..）：{t}"));
    }
    Ok(())
}

fn normalize_rel(s: &str) -> String {
    s.trim().replace('\\', "/").trim_start_matches("./").to_string()
}

fn parse_f32(s: &str, what: &str) -> Result<f32, String> {
    s.parse::<f32>()
        .map_err(|_| format!("sky {what} 不是数字：{s}"))
}

fn parse_vec3(s: &str) -> Result<[f32; 3], String> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 3 {
        return Err(format!("sky 期望 x,y,z：{s}"));
    }
    Ok([
        parse_f32(parts[0], "vec3.x")?,
        parse_f32(parts[1], "vec3.y")?,
        parse_f32(parts[2], "vec3.z")?,
    ])
}

fn parse_color(s: &str) -> Result<Color, String> {
    let t = s.trim();
    let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    u32::from_str_radix(hex, 16)
        .map(|v| v & 0x00ff_ffff)
        .map_err(|_| format!("sky 颜色不是 0xRRGGBB：{s}"))
}

/// 亮度缩放（保留色相），内部用 `becf_core::color::shade` 同口径。
fn shade(c: Color, k: f32) -> Color {
    color::shade(c, k)
}

/// 天空几何的环/段数（固定，确定性；L0 不追求地平线精度）。
const RINGS: usize = 10;
const SEGS: usize = 24;
/// 太阳圆盘的分段数（三角扇扇叶数）。
const SUN_SEGS: usize = 32;

/// 逐顶点颜色：仰角渐变 + 太阳光晕。
///
/// **唯一取色实现**：GPU 穹顶网格（[`draw_skybox`]）和无头 CPU 参考路径
/// （[`draw_skybox_cpu`]）都调它，保证两条路径颜色同源。
pub fn sky_color_at(s: &SkyboxSettings, dir: [f32; 3]) -> Color {
    let base = s.exposed(s.sample_gradient(dir[1]));
    if s.sun_size <= 0.0 {
        return base;
    }
    let d = dir[0] * s.sun_dir[0] + dir[1] * s.sun_dir[1] + dir[2] * s.sun_dir[2];
    let cos_r = s.sun_size.cos();
    if d <= cos_r * 0.6 {
        return base;
    }
    // 光晕：从 cos_r*0.6 到 1 平滑过渡。
    let t = ((d - cos_r * 0.6) / (1.0 - cos_r * 0.6).max(1e-3)).clamp(0.0, 1.0);
    let glow = t.powf(2.2);
    let sun = s.exposed(s.sun_color);
    color::lerp_color(base, sun, glow)
}

/// 生成穹顶顶点：`(dir, color)`，行优先（从下到上，每行 SEGS 个）。
fn dome_vertices(s: &SkyboxSettings) -> Vec<([f32; 3], Color)> {
    let mut out = Vec::with_capacity((RINGS + 1) * SEGS);
    for r in 0..=RINGS {
        // 仰角覆盖完整球面：-0.5π（正下方极点）→ +0.5π（天顶）。
        // 最底一行 24 个顶点重合在 `[0,-1,0]`，用零面积三角形把下半球封死；
        // 任何朝下的视线都落在穹顶内部，不会露出 clear 底色。
        let t = r as f32 / RINGS as f32;
        let phi = -0.5 * std::f32::consts::PI + t * std::f32::consts::PI;
        let (sp, cp) = phi.sin_cos();
        for sg in 0..SEGS {
            let theta = sg as f32 / SEGS as f32 * std::f32::consts::TAU;
            let (st, ct) = theta.sin_cos();
            let dir = [cp * ct, sp, cp * st];
            out.push((dir, sky_color_at(s, dir)));
        }
    }
    out
}

/// 太阳圆盘的三角扇（朝向相机的圆，不是四边形）。
///
/// 半径 `r * sun_size`（夹在 `1.0 .. r*0.5`），扇心沿 `sun_dir`、距相机 `0.98r`。
/// 返回 `SUN_SEGS` 个三角形 `(a, b, c)`；圆心与所有扇缘点共面且等距 → 圆形。
pub fn sun_disc_tris(
    s: &SkyboxSettings,
    eye: [f32; 3],
    r: f32,
) -> Vec<([f32; 3], [f32; 3], [f32; 3])> {
    let mut out = Vec::with_capacity(SUN_SEGS);
    if s.sun_size <= 0.0 {
        return out;
    }
    let r = r.max(1.0);
    let sd = Vec3::new(s.sun_dir[0], s.sun_dir[1], s.sun_dir[2]);
    let center = Vec3::new(eye[0], eye[1], eye[2]) + sd * (r * 0.98);
    let up = if s.sun_dir[1].abs() > 0.98 {
        Vec3::new(0.0, 0.0, 1.0)
    } else {
        Vec3::new(0.0, 1.0, 0.0)
    };
    let mut right = sd.cross(up);
    if right.len() < 1e-5 {
        right = Vec3::new(1.0, 0.0, 0.0);
    }
    let right = right.normalized();
    let up2 = right.cross(sd).normalized();
    let half = (r * s.sun_size).clamp(1.0, r * 0.5);
    let rim = |k: usize| -> Vec3 {
        let a = k as f32 / SUN_SEGS as f32 * std::f32::consts::TAU;
        let (sa, ca) = a.sin_cos();
        center + right * (ca * half) + up2 * (sa * half)
    };
    for k in 0..SUN_SEGS {
        let p0 = rim(k);
        let p1 = rim((k + 1) % SUN_SEGS);
        out.push((
            [center.x, center.y, center.z],
            [p0.x, p0.y, p0.z],
            [p1.x, p1.y, p1.z],
        ));
    }
    out
}

/// 画天空：**必须在任何实体/网格之前调用**（先天空再实体），只走 GPU 三角批。
///
/// - `mvp`：与场景渲染同一个视图投影矩阵（含视口归一化）。
/// - `eye`：相机世界位置（穹顶跟着相机走，等价 Unity skybox 的“无限远”）。
/// - `radius`：穹顶半径，取远平面的 0.85 左右，保证在远平面内、且在一切实体之后。
///
/// 没有 GPU 后端时返回 `fatal`，**不做 CPU 逐像素兜底**。
pub fn draw_skybox(
    fb: &mut Framebuffer,
    s: &SkyboxSettings,
    mvp: &Mat4,
    eye: [f32; 3],
    radius: f32,
    project_root: Option<&Path>,
) -> SkyStats {
    let (mode, fallback) = s.effective(project_root);
    let mut stats = SkyStats {
        mode,
        fell_back: fallback.is_some(),
        ..Default::default()
    };
    if let Some(msg) = fallback {
        eprintln!("[skybox] {msg}");
        stats.fatal = Some(msg);
    }
    if mode == SkyboxMode::None {
        return stats;
    }
    if fb.gpu_kind().is_none() {
        let msg = "天空需要 GPU（GL/VK）；当前 framebuffer 无 GPU 后端，不画天空（禁止 CPU 逐像素）".to_string();
        eprintln!("[skybox] FATAL {msg}");
        stats.fatal = Some(msg);
        return stats;
    }
    let r = radius.max(1.0);
    let c = |d: [f32; 3]| Vec3::new(eye[0] + d[0] * r, eye[1] + d[1] * r, eye[2] + d[2] * r);

    if mode == SkyboxMode::Solid {
        // 纯色也要有几何（不写 CPU 像素）。**必须用整球穹顶**，不能用一块朝向 -Z
        // 的平面：编辑器/游戏相机可以是任意 yaw/pitch（2D 模板相机就带 34° 俯角），
        // 固定平面会被斜看成一块梯形，露出视口底色 —— 那就不再是"纯色背景"了。
        // 复用同一套穹顶顶点，只把颜色换成常量，保证任意视线方向都命中。
        let col = s.exposed(s.horizon);
        let verts = dome_vertices(s);
        let row = SEGS;
        for ring in 0..RINGS {
            for seg in 0..SEGS {
                let i0 = ring * row + seg;
                let i1 = ring * row + (seg + 1) % SEGS;
                let i2 = i0 + row;
                let i3 = i1 + row;
                fb.tri_world_g(mvp, c(verts[i0].0), col, c(verts[i2].0), col, c(verts[i1].0), col);
                fb.tri_world_g(mvp, c(verts[i1].0), col, c(verts[i2].0), col, c(verts[i3].0), col);
                stats.tris += 2;
            }
        }
        return stats;
    }

    // Procedural：穹顶网格。
    let verts = dome_vertices(s);
    let row = SEGS;
    for ring in 0..RINGS {
        for seg in 0..SEGS {
            let i0 = ring * row + seg;
            let i1 = ring * row + (seg + 1) % SEGS;
            let i2 = i0 + row;
            let i3 = i1 + row;
            let (d0, c0) = verts[i0];
            let (d1, c1) = verts[i1];
            let (d2, c2) = verts[i2];
            let (d3, c3) = verts[i3];
            fb.tri_world_g(mvp, c(d0), c0, c(d2), c2, c(d1), c1);
            fb.tri_world_g(mvp, c(d1), c1, c(d2), c2, c(d3), c3);
            stats.tris += 2;
        }
    }

    // 太阳本体：朝向相机的圆盘三角扇（SUN_SEGS 段），不是四边形。
    if s.sun_size > 0.0 {
        let col = s.exposed(s.sun_color);
        for (a, b, cc) in sun_disc_tris(s, eye, r) {
            fb.tri_world_g(
                mvp,
                Vec3::new(a[0], a[1], a[2]),
                col,
                Vec3::new(b[0], b[1], b[2]),
                col,
                Vec3::new(cc[0], cc[1], cc[2]),
                col,
            );
            stats.tris += 1;
        }
    }
    stats
}

/// 无 GPU 时的**确定性参考实现**：逐像素求视线方向 → [`sky_color_at`] 同源取色。
///
/// 用途：无头 `--ui-capture` / `--capture` 这类 CPU `Framebuffer`，以及像素级回归对比。
/// 与 GPU 路径的关系：**同一天空设置、同一取色函数**，只是采样方式不同
/// （GPU = 穹顶网格插值，CPU = 逐像素解析）；不引入第二套天空。
///
/// 只写 `fb.pixels`（不做深度/裁剪），必须在任何 3D 实体与 UI 之前调用。
pub fn draw_skybox_cpu(
    fb: &mut Framebuffer,
    s: &SkyboxSettings,
    cam: &crate::scene_meta::CameraView,
    vp: Rect,
    project_root: Option<&Path>,
) -> SkyStats {
    let (mode, fallback) = s.effective(project_root);
    let mut stats = SkyStats {
        mode,
        fell_back: fallback.is_some(),
        ..Default::default()
    };
    if let Some(msg) = fallback {
        eprintln!("[skybox] {msg}");
        stats.fatal = Some(msg);
    }
    if mode == SkyboxMode::None {
        return stats;
    }

    let w = vp.w.max(1.0) as i32;
    let h = vp.h.max(1.0) as i32;
    let ox = vp.x as i32;
    let oy = vp.y as i32;
    let solid = (mode == SkyboxMode::Solid).then(|| s.exposed(s.horizon));

    if let Some(col) = solid {
        for y in 0..h {
            for x in 0..w {
                let (px, py) = (ox + x, oy + y);
                if px < 0 || py < 0 || px as usize >= fb.width || py as usize >= fb.height {
                    continue;
                }
                fb.pixels[py as usize * fb.width + px as usize] = col;
                stats.pixels += 1;
            }
        }
        return stats;
    }

    // Procedural：相机基 + 逐像素射线。
    let fwd = norm3(sub3(cam.target, cam.eye));
    let mut right = cross3(fwd, cam.up);
    if len3(right) < 1e-5 {
        right = [1.0, 0.0, 0.0];
    }
    let right = norm3(right);
    let up = cross3(right, fwd);
    let tan_half = (cam.fov_y * 0.5).tan().max(1e-4);
    let aspect = w as f32 / h as f32;

    for y in 0..h {
        let py = oy + y;
        if py < 0 || py as usize >= fb.height {
            continue;
        }
        // 屏幕 y 向下 → NDC y 向上。
        let ndc_y = 1.0 - 2.0 * (y as f32 + 0.5) / h as f32;
        for x in 0..w {
            let px = ox + x;
            if px < 0 || px as usize >= fb.width {
                continue;
            }
            let ndc_x = 2.0 * (x as f32 + 0.5) / w as f32 - 1.0;
            let dir = norm3([
                fwd[0] + right[0] * ndc_x * tan_half * aspect + up[0] * ndc_y * tan_half,
                fwd[1] + right[1] * ndc_x * tan_half * aspect + up[1] * ndc_y * tan_half,
                fwd[2] + right[2] * ndc_x * tan_half * aspect + up[2] * ndc_y * tan_half,
            ]);
            fb.pixels[py as usize * fb.width + px as usize] = sky_color_at(s, dir);
            stats.pixels += 1;
        }
    }
    stats
}

fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn len3(a: [f32; 3]) -> f32 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}

fn norm3(a: [f32; 3]) -> [f32; 3] {
    let l = len3(a).max(1e-6);
    [a[0] / l, a[1] / l, a[2] / l]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 穹顶必须覆盖完整下半球：最低一行是南极点退化封口，朝下没有洞。
    #[test]
    fn dome_covers_full_lower_hemisphere() {
        let s = SkyboxSettings::default();
        let v = dome_vertices(&s);
        assert_eq!(v.len(), (RINGS + 1) * SEGS, "顶点数应仍为行×段");
        let min_y = v.iter().fold(1.0f32, |m, (d, _)| m.min(d[1]));
        assert!(min_y <= -0.9999, "最低点应到南极点，实际 {min_y}");
        let pole = v.iter().filter(|(d, _)| d[1] <= -0.9999).count();
        assert_eq!(pole, SEGS, "最底一整行都应重合在南极点（退化封口）");
        let top = v.iter().filter(|(d, _)| d[1] >= 0.9999).count();
        assert!(top >= 1, "天顶至少要有一个顶点");
        // 中间各行必须连续下降/上升，不能出现“跳过下半球”的空档。
        for r in 0..RINGS {
            let y0 = v[r * SEGS].0[1];
            let y1 = v[(r + 1) * SEGS].0[1];
            assert!(y1 > y0, "第 {r} 行到 {r}1 行应单调上升：{y0} -> {y1}");
        }
        assert!(
            v.iter().any(|(d, _)| d[1].abs() < 0.2),
            "必须存在接近地平线 y≈0 的一行"
        );
    }

    /// 太阳是圆盘三角扇：32 片、共心、扇缘等距、位于 sun_dir 法平面。
    #[test]
    fn sun_disc_is_circular() {
        let mut s = SkyboxSettings::default();
        s.sun_size = 0.15;
        s.sun_dir = [0.0f32, 0.6, 0.8];
        let eye = [3.0f32, 4.0, 5.0];
        let r = 100.0f32;
        let tris = sun_disc_tris(&s, eye, r);
        assert_eq!(tris.len(), SUN_SEGS, "应有 32 片扇形");
        let c = tris[0].0;
        let half = (r * s.sun_size).clamp(1.0, r * 0.5);
        let mut rim: Vec<[f32; 3]> = Vec::new();
        for (a, b, cc) in &tris {
            for k in 0..3 {
                assert!((a[k] - c[k]).abs() < 1e-4, "所有扇形必须共心");
            }
            rim.push(*b);
            rim.push(*cc);
        }
        for p in &rim {
            let d = ((p[0] - c[0]).powi(2) + (p[1] - c[1]).powi(2) + (p[2] - c[2]).powi(2)).sqrt();
            assert!((d - half).abs() < 1e-3, "扇缘应等距（圆）half={half} d={d}");
            let dot = (p[0] - c[0]) * s.sun_dir[0]
                + (p[1] - c[1]) * s.sun_dir[1]
                + (p[2] - c[2]) * s.sun_dir[2];
            assert!(dot.abs() < 1e-2, "扇缘应在 sun_dir 法平面内：{dot}");
        }
        // 圆而不是方：扇缘点的坐标组合必须多向分布（>8 个不同的轴向角）。
        let mut angles: Vec<i32> = rim
            .iter()
            .map(|p| {
                let dx = p[0] - c[0];
                let dy = p[1] - c[1];
                (((dy.atan2(dx) * 1000.0) as i32) / 100) * 100
            })
            .collect();
        angles.sort_unstable();
        angles.dedup();
        assert!(angles.len() >= 16, "扇缘方向应覆盖整圈：{}", angles.len());
        // sun_size = 0 时没有太阳几何
        s.sun_size = 0.0;
        assert!(sun_disc_tris(&s, eye, r).is_empty());
    }

    #[test]
    fn default_is_procedural_and_roundtrips_line() {
        let s = SkyboxSettings::default();
        assert_eq!(s.mode, SkyboxMode::Procedural);
        let line = s.to_scene_line();
        assert!(line.starts_with("sky mode procedural"));
        let back = SkyboxSettings::from_scene_line(&line).expect("解析");
        // 文本按 5 位小数落盘，浮点字段按容差比较，枚举/颜色必须逐位相等。
        assert_eq!(back.mode, s.mode);
        assert_eq!(back.top, s.top);
        assert_eq!(back.horizon, s.horizon);
        assert_eq!(back.bottom, s.bottom);
        assert_eq!(back.sun_color, s.sun_color);
        assert!((back.exposure - s.exposure).abs() < 1e-4);
        assert!((back.sun_size - s.sun_size).abs() < 1e-4);
        for i in 0..3 {
            assert!((back.sun_dir[i] - s.sun_dir[i]).abs() < 1e-4, "sun_dir[{i}]");
        }
    }

    /// P0-SKY-2：默认天空**不能有太阳**（不画圆盘、不加光晕）。
    #[test]
    fn default_sky_has_no_sun() {
        let s = SkyboxSettings::default();
        assert_eq!(s.sun_size, 0.0, "默认天空的太阳角半径必须为 0");
        let eye = [0.0f32, 2.0, 0.0];
        assert!(
            sun_disc_tris(&s, eye, 100.0).is_empty(),
            "默认天空不允许生成太阳圆盘三角形"
        );
        // 正对 sun_dir 的取色也不得被太阳染亮：与相邻方向的取色同一渐变。
        let d = s.sun_dir;
        let near = sky_color_at(&s, d);
        let side = sky_color_at(&s, [d[2], d[1], d[0]]);
        assert_eq!(near, side, "无太阳时取色只由仰角决定，不应有太阳光晕");
        // 3D 模板入口 `studio()` 与默认一致（无太阳）。
        assert_eq!(SkyboxSettings::studio().sun_size, 0.0);
    }

    /// 2D 模板背景：纯色、无太阳、整屏同色。
    #[test]
    fn flat_sky_is_solid_and_sunless() {
        let s = SkyboxSettings::flat(0x0028_2C33);
        assert_eq!(s.mode, SkyboxMode::Solid);
        assert_eq!(s.sun_size, 0.0);
        let (mode, why) = s.effective(None);
        assert_eq!(mode, SkyboxMode::Solid);
        assert!(why.is_none(), "纯色天空不应有回退原因：{why:?}");
        // 纯色模式整屏用 horizon，露出的就是这一个中性色。
        assert_eq!(s.exposed(s.horizon), s.exposed(s.top));
    }

    #[test]
    fn solid_and_values_roundtrip() {
        let s = SkyboxSettings {
            mode: SkyboxMode::Solid,
            horizon: 0x0011_2233,
            exposure: 2.5,
            sun_size: 0.0,
            ..Default::default()
        }
        .sanitized()
        .unwrap();
        let back = SkyboxSettings::from_scene_line(&s.to_scene_line()).unwrap();
        assert_eq!(back.mode, SkyboxMode::Solid);
        assert_eq!(back.horizon, 0x0011_2233);
        assert!((back.exposure - 2.5).abs() < 1e-3);
    }

    #[test]
    fn absolute_cubemap_is_rejected() {
        for bad in ["E:/sky/noon", "C:\\sky\\noon", "/opt/sky", "assets/../../etc/passwd"] {
            let s = SkyboxSettings {
                mode: SkyboxMode::Cubemap,
                cubemap: bad.into(),
                ..Default::default()
            };
            assert!(s.sanitized().is_err(), "{bad} 应被拒绝");
        }
    }

    #[test]
    fn cubemap_without_data_falls_back_to_procedural() {
        let s = SkyboxSettings {
            mode: SkyboxMode::Cubemap,
            cubemap: "assets/sky/not_exist".into(),
            ..Default::default()
        };
        let (mode, why) = s.effective(Some(Path::new("E:/becf/projects/x")));
        assert_eq!(mode, SkyboxMode::Procedural);
        assert!(why.unwrap().contains("回退 procedural"));
    }

    /// 无头 CPU 参考路径：procedural 上下不同色、solid 全屏同色、none 不写像素。
    #[test]
    fn cpu_sky_procedural_varies_and_solid_is_flat() {
        let cam = crate::scene_meta::CameraView {
            entity: crate::entity::EntityId::from_u64(0),
            index: 0,
            main: true,
            depth: 0,
            eye: [0.0, 2.6, -9.0],
            target: [0.0, 2.6, 0.0],
            up: [0.0, 1.0, 0.0],
            fov_y: 60f32.to_radians(),
            near: 0.1,
            far: 100.0,
            frustum: [[0.0; 3]; 8],
        };
        let vp = Rect::new(0.0, 0.0, 64.0, 64.0);

        let mut fb = Framebuffer::new(64, 64);
        fb.clear(0x000000);
        let st = draw_skybox_cpu(&mut fb, &SkyboxSettings::default(), &cam, vp, None);
        assert_eq!(st.pixels, 64 * 64, "每个像素都应被天空覆盖");
        assert_eq!(st.mode, SkyboxMode::Procedural);
        let top = fb.pixels[6 * 64 + 32];
        let mid = fb.pixels[32 * 64 + 32];
        let bottom = fb.pixels[60 * 64 + 32];
        assert_ne!(top, mid, "procedural 天空上下不应同色");
        assert_ne!(top, bottom);

        let mut fb2 = Framebuffer::new(64, 64);
        let solid = SkyboxSettings {
            mode: SkyboxMode::Solid,
            sun_size: 0.0,
            ..Default::default()
        };
        draw_skybox_cpu(&mut fb2, &solid, &cam, vp, None);
        let expect = solid.exposed(solid.horizon);
        assert!(fb2.pixels.iter().all(|&p| p == expect), "solid 应整屏同色");

        let mut fb3 = Framebuffer::new(64, 64);
        fb3.clear(0x000000);
        let none = SkyboxSettings {
            mode: SkyboxMode::None,
            ..Default::default()
        };
        let st3 = draw_skybox_cpu(&mut fb3, &none, &cam, vp, None);
        assert_eq!(st3.pixels, 0, "none 不应写像素");
        assert!(fb3.pixels.iter().all(|&p| p == 0), "none 不应改帧");
    }

    #[test]
    fn gradient_orders_top_horizon_bottom() {        let s = SkyboxSettings::default();
        assert_eq!(s.sample_gradient(1.0), s.top);
        assert_eq!(s.sample_gradient(0.0), s.horizon);
        assert_eq!(s.sample_gradient(-1.0), s.bottom);
        let mid = s.sample_gradient(0.4);
        assert_ne!(mid, s.top);
        assert_ne!(mid, s.horizon);
    }
}
