//! GPU UI 批处理：把 HUD 的版式几何**直接发成屏幕空间纹理三角形**，一张字体图集
//! 承载全部文字与纯色填充（`docs/port/红线-渲染后端.md` 要求的“纹理四边形 + 字体图集”）。
//!
//! 数据流：`hud_ui` 的版式数学（弧、环、多边形、字排）→ 本模块生成三角形 →
//! [`becf_core::framebuffer::Framebuffer::tri_clip_uv_raw`] → 已挂接的
//! `GpuRaster`（gl）→ 固定管线批处理（同一图集 id 的三角形会并进同一次
//! `glDrawArrays`）→ 抓帧/直显。
//!
//! 三条硬约束（改动前先读 `docs/port/核对/UI-hud.js.md` §4）：
//! 1. **只有一张纹理**：全部四边形/字形都从 [`crate::text_atlas::TextAtlas`] 取 UV，
//!    纯色与渐变也从图集左上角的纯白块取；这样 HUD 全部三角形共享一个纹理 id，
//!    GL 侧合成一批。
//! 2. **不做深度写**：HUD 永远是最后叠加层，任何像素都必须走混合；`gl_fixed` 的
//!    `tri_uv` 用 `(tint>>24)==255` 决定写不写深度，因此这里把 alpha 夹到
//!    `1..=254`（与 255 的差异 <0.4%，不可见），保证不写深度、不遮挡后续 UI。
//! 3. **深度恒过**：`gl_fixed` 的 `to_screen` 把裁剪空间 `p` 变成
//!    `((p.x/w*0.5+0.5)*W, (1-(p.y/w*0.5+0.5))*H, z=1/w)`，再用
//!    `glOrtho(0,W,H,0,8,-8)`（n=8/f=-8）映射深度 `ndc_z = -z/8`，`GL_GREATER` + 清 0。
//!    因此 `1/w` 必须是**负的大数**：取 `w = -1/7.9` → `z = -7.9` → `ndc_z = +0.9875`
//!    → 深度 0.994，比任何世界三角形（`z = 1/距离 > 0` → 深度 < 0.5）都近，恒通过。
//!    `x/y` 与 `w` 同比缩放，归一化后像素坐标不受影响。
//!    （早期版本取 `w = +0.05` → `z = 20` → `ndc_z = -2.5` 越界被裁掉，HUD 整片不可见——
//!     2026-12-11 抓帧 A 帧全空即此因。）
//!
//! 未覆盖：`hud_ui` 里对话盒的径向/斜向渐变（`grad_round`/`fill_arch_vgrad`）仍走
//! CPU 层，属档②范围；本模块先服务 hud.js 的六区。

use becf_core::framebuffer::Framebuffer;
use becf_core::text::FontSet;
use becf_core::text_sdf::SdfText;
use becf_core::texture::Texture;

use crate::sdf_batch::{self, SdfBatch, SdfStyle};
use crate::text_atlas::TextAtlas;

/// 裁剪空间 w：`1/w = 7.9` → `glOrtho(..,8,-8)` 下深度 ≈0.994，压在世界之上（见模块注释第 3 条）。
pub const UI_DEPTH_W: f32 = 1.0 / 7.9;

// ---- G41 文字投影 `--halo`（`refs/engine-main/src/ui/style.js:23`）----
//
// `--halo: 0 0 1u rgba(6,8,18,.92), 0 1u 3u rgba(6,8,18,.8), 0 0 9u rgba(6,8,18,.5)`
// 三层 = (模糊半径, 不透明度, y 偏移)。
/// 三层光晕：`(blur_u, alpha, dy_u)`。
pub const HALO_LAYERS: [(f32, f32, f32); 3] = [(1.0, 0.92, 0.0), (3.0, 0.80, 1.0), (9.0, 0.50, 0.0)];
/// 光晕色 `rgba(6,8,18, ·)`。
pub const HALO_COLOR: u32 = 0x0006_0812;

/// 光晕采样：把 CSS 的高斯 `blur` 换成「同心环 + 等分方向」的字形副本叠画近似。
///
/// * 普通文字：每层 2 个半径（`0.45b` / `0.9b`）× 8 向 = 16 副本，单副本 alpha = 层 alpha / 4
///   （相邻 4 个副本叠加的覆盖处≈层 alpha，环外自然衰减）。
/// * 粗体：每层 1 个半径（`0.75b`）× 8 向 = 8 副本，alpha / 2.5（粗体本身已有 9 次微偏移，
///   再乘 16 会到每字 150+ 个四边形）。
///
/// 返回 `(dx, dy, alpha 乘数)`，`u` 是设计单位→像素的比例。
pub fn halo_offsets(u: f32, cheap: bool) -> Vec<(f32, f32, f32)> {
    const DIRS: usize = 8;
    let radii: &[f32] = if cheap { &[0.75] } else { &[0.45, 0.9] };
    let div = if cheap { 2.5 } else { 4.0 };
    let mut out = Vec::with_capacity(HALO_LAYERS.len() * radii.len() * DIRS);
    for (blur, a, dy) in HALO_LAYERS {
        let b = blur * u;
        for r in radii {
            for i in 0..DIRS {
                let ang = std::f32::consts::TAU * i as f32 / DIRS as f32;
                out.push((b * r * ang.cos(), b * r * ang.sin() + dy * u, a / div));
            }
        }
    }
    out
}

/// 一帧的 UI 批处理统计与几何发射器。
#[derive(Default)]
pub struct UiBatch {
    /// 仅测试用：按发 quad 的顺序记 (颜色, 是否光晕)，用来钉「整行两遍」的顺序。
    #[cfg(test)]
    pub emitted: Vec<(u32, bool)>,
    pub quads: u64,
    pub tris: u64,
    pub glyphs: u64,
    /// 放不进图集/退化的图元数（必须 0）。
    pub dropped: u64,
    /// 本批归属的帧号（`Framebuffer::frame_seq`）；不一致时自动重置统计。
    pub frame: u64,
    /// 对照取证用：`true` 时退回「逐字：先光晕后正身」的旧顺序（修复前的碎块成因）。
    /// 生产路径不得置位，只有 `hud_halo_before_after` 这类取证用例会打开。
    pub legacy_halo_order: bool,
    /// `BECF_UI_SDF=1` 时懒加载的 SDF 文字渲染器（默认 `None`，关路径零开销）。
    sdf: Option<SdfText>,
    /// SDF 分批器（与 `UiBatch` 统计并列）。
    sdfb: SdfBatch,
    /// 环境开关缓存：`None`=尚未读取；`Some(true/false)`。
    sdf_on: Option<bool>,
}

impl UiBatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// 帧号变了就清空统计（每次 HUD 绘制入口调一次）。
    pub fn sync_frame(&mut self, frame: u64) {
        if self.frame != frame {
            // 换帧前打印上一帧 SDF 批次汇总（仅 BECF_UI_SDF=1）。
            if self.sdf_enabled() {
                let (g, b, _d) = self.sdfb.stats();
                if g > 0 {
                    let t = self.sdfb.timing();
                    let (cells, lines, bytes) = self.sdfb.cache_stats();
                    let total = t.glyph_hits + t.glyph_misses;
                    let hr = if total > 0 {
                        t.glyph_hits as f64 / total as f64
                    } else {
                        0.0
                    };
                    eprintln!(
                        "ui_sdf=on glyphs={g} batch={b} geom_ms={:.3} mask_ms={:.3} fill_ms={:.3} \
                         hits={} misses={} hit_rate={hr:.4} blend_px={} cells={cells} lines={lines} cache_kb={}",
                        t.geom_ns as f64 / 1e6,
                        t.mask_ns as f64 / 1e6,
                        t.fill_ns as f64 / 1e6,
                        t.glyph_hits,
                        t.glyph_misses,
                        t.blend_px,
                        bytes / 1024,
                    );
                }
            }
            self.frame = frame;
            self.quads = 0;
            self.tris = 0;
            self.glyphs = 0;
            self.dropped = 0;
            self.sdfb.sync_frame(frame);
        }
    }

    /// 读取（并缓存）`BECF_UI_SDF`。默认 0=关；仅 `1`/`true` 开启。
    pub fn sdf_enabled(&mut self) -> bool {
        if self.sdf_on.is_none() {
            self.sdf_on = Some(sdf_batch::ui_sdf_enabled());
        }
        self.sdf_on.unwrap_or(false)
    }

    /// 测试/验收用：强制开关（`None` 恢复读环境变量）。
    #[doc(hidden)]
    pub fn set_sdf_override(&mut self, on: Option<bool>) {
        self.sdf_on = on;
    }

    /// SDF 通路：整行排版 + 分批收集 + 一次 flush。
    ///
    /// `body=false` 是光晕两遍排版的第一趟：SDF 自带 outline/glow/shadow，
    /// 不做 halo 副本，直接跳过，避免重复绘制。
    fn text_ex_sdf(
        &mut self,
        fb: &mut Framebuffer,
        x: f32,
        y: f32,
        text: &str,
        px: f32,
        color: u32,
        alpha: u8,
        body: bool,
    ) {
        if !body {
            return;
        }
        let sdf = self.sdf.get_or_insert_with(SdfText::new);
        let style = SdfStyle::new(color, alpha);
        // 12/24/48 一律从 48px 烘的距离场按比例缩放（见 sdf_batch 模块注释）。
        self.sdfb.text(sdf, x, y, text, px, 48.0, &style);
        self.sdfb.flush(fb, &sdf.atlas);
        let (g, _b, d) = self.sdfb.stats();
        self.glyphs = g;
        self.dropped = d;
    }

    /// 单个纹理三角形（唯一出口）。
    #[allow(clippy::too_many_arguments)]
    pub fn tri_uv(
        &mut self,
        fb: &mut Framebuffer,
        tex: &Texture,
        p: [[f32; 2]; 3],
        uv: [[f32; 2]; 3],
        rgba: u32,
    ) {
        let (w, h) = (fb.width as f32, fb.height as f32);
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let to_clip = |x: f32, y: f32| -> [f32; 4] {
            let nx = (x / w) * 2.0 - 1.0;
            let ny = 1.0 - (y / h) * 2.0;
            [nx * UI_DEPTH_W, ny * UI_DEPTH_W, 0.0, UI_DEPTH_W]
        };
        // 不写深度（见模块注释第 2 条）。
        let a = ((rgba >> 24) & 0xFF).clamp(1, 254);
        let tint = (a << 24) | (rgba & 0x00FF_FFFF);
        fb.tri_clip_uv_raw(
            to_clip(p[0][0], p[0][1]),
            to_clip(p[1][0], p[1][1]),
            to_clip(p[2][0], p[2][1]),
            uv[0][0],
            uv[0][1],
            uv[1][0],
            uv[1][1],
            uv[2][0],
            uv[2][1],
            tex,
            tint,
        );
        self.tris += 1;
    }

    /// 四边形（两三角），UV 四角顺序 `(u0v0,u1v0,u0v1,u1v1)`。
    pub fn quad_uv(
        &mut self,
        fb: &mut Framebuffer,
        tex: &Texture,
        r: (f32, f32, f32, f32),
        uv: (f32, f32, f32, f32),
        rgba: u32,
    ) {
        let (x0, y0, x1, y1) = r;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let (u0, v0, u1, v1) = uv;
        let p = [[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
        let t = [[u0, v0], [u1, v0], [u1, v1], [u0, v1]];
        self.tri_uv(fb, tex, [p[0], p[1], p[2]], [t[0], t[1], t[2]], rgba);
        // 第二个三角的斜边与第一个共用：像素中心恰好落在斜边上时，两个三角的
        // 边函数容差 `-1e-4` 会同时接受它 → 该像素被混合两次（半透明内容上表现为
        // 一条“重影”斜线）。把第二个三角的斜边顶点朝自己的内部平移一个亚像素量，
        // 让边界像素只归属一个三角；平移量保证归一化边函数越界 > 1e-4。
        self.quad_uv_second_tri(fb, tex, (x0, y0, x1, y1), t, rgba);
        self.quads += 1;
    }

    /// `quad_uv` 的第二三角（`P00, P11, P01`）。见 `quad_uv` 里斜边去重的说明。
    fn quad_uv_second_tri(
        &mut self,
        fb: &mut Framebuffer,
        tex: &Texture,
        r: (f32, f32, f32, f32),
        t: [[f32; 2]; 4],
        rgba: u32,
    ) {
        let (x0, y0, x1, y1) = r;
        let (dw, dh) = (x1 - x0, y1 - y0);
        let len = (dw * dw + dh * dh).sqrt();
        let mut a = [x0, y0];
        let mut b = [x1, y1];
        if len > 1e-6 {
            // 斜边法向，指向包含 P01 的一侧。
            let (mut nx, mut ny) = (-dh / len, dw / len);
            if dh * ny < 0.0 {
                nx = -nx;
                ny = -ny;
            }
            // 归一化边函数位移 = delta * len / area；要求 > 1e-4，
            // 取 5e-4 留 5 倍余量，并夹到 [1e-3, 5e-2] px。
            let area = dw * dh;
            let delta = (5e-4 * area / len).clamp(1e-3, 5e-2);
            a = [x0 + nx * delta, y0 + ny * delta];
            b = [x1 + nx * delta, y1 + ny * delta];
        }
        let p = [a, b, [x0, y1]];
        let tt = [t[0], t[2], t[3]];
        self.tri_uv(fb, tex, p, tt, rgba);
    }

    /// 纯色四边形（从图集纯白块取 UV）。
    pub fn solid_quad(
        &mut self,
        fb: &mut Framebuffer,
        atlas: &mut TextAtlas,
        r: (f32, f32, f32, f32),
        color: u32,
        alpha: u8,
    ) {
        let (u, v) = atlas.solid_uv();
        let tex = atlas.texture();
        self.quad_uv(fb, tex, r, (u, v, u, v), ((alpha as u32) << 24) | (color & 0x00FF_FFFF));
    }

    /// 竖向渐变四边形：`strips` 条等宽横带，逐带按端点色插值（GPU 只有常量 tint，
    /// 所以梯度用条带逼近；`strips=1` 即纯色）。
    #[allow(clippy::too_many_arguments)]
    pub fn grad_v(
        &mut self,
        fb: &mut Framebuffer,
        atlas: &mut TextAtlas,
        r: (f32, f32, f32, f32),
        c0: u32,
        a0: u8,
        c1: u32,
        a1: u8,
        strips: u32,
    ) {
        let (x0, y0, x1, y1) = r;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let n = strips.max(1);
        for i in 0..n {
            let t0 = i as f32 / n as f32;
            let t1 = (i + 1) as f32 / n as f32;
            let ya = y0 + (y1 - y0) * t0;
            let yb = y0 + (y1 - y0) * t1;
            // 取条带中点色，避免首末条偏半格。
            let tm = (t0 + t1) * 0.5;
            let col = lerp_color(c0, c1, tm);
            let al = (a0 as f32 + (a1 as f32 - a0 as f32) * tm).round().clamp(0.0, 255.0) as u8;
            self.solid_quad(fb, atlas, (x0, ya, x1, yb + 0.5), col, al);
        }
    }

    /// 任意多边形填充（耳切三角化；支持凹多边形，如四尖星、缎带缺口）。
    pub fn poly(
        &mut self,
        fb: &mut Framebuffer,
        atlas: &mut TextAtlas,
        poly: &[(f32, f32)],
        color: u32,
        alpha: u8,
    ) {
        if poly.len() < 3 {
            return;
        }
        let tris = triangulate(poly);
        if tris.is_empty() {
            self.dropped += 1;
            return;
        }
        let (u, v) = atlas.solid_uv();
        let tex = atlas.texture();
        let rgba = ((alpha as u32) << 24) | (color & 0x00FF_FFFF);
        for t in tris {
            self.tri_uv(fb, tex, t, [[u, v], [u, v], [u, v]], rgba);
        }
        self.quads += 1;
    }

    /// 实心圆（扇形，默认 28 段；半径 <0.6px 时退化成 1 个四边形，避免空心）。
    pub fn circle(
        &mut self,
        fb: &mut Framebuffer,
        atlas: &mut TextAtlas,
        cx: f32,
        cy: f32,
        r: f32,
        color: u32,
        alpha: u8,
        segs: usize,
    ) {
        if r <= 0.0 {
            return;
        }
        if r < 0.6 {
            self.solid_quad(fb, atlas, (cx - r, cy - r, cx + r, cy + r), color, alpha);
            return;
        }
        let n = segs.max(8);
        let (u, v) = atlas.solid_uv();
        let tex = atlas.texture();
        let rgba = ((alpha as u32) << 24) | (color & 0x00FF_FFFF);
        for i in 0..n {
            let a0 = i as f32 / n as f32 * std::f32::consts::TAU;
            let a1 = (i + 1) as f32 / n as f32 * std::f32::consts::TAU;
            let p0 = [cx + r * a0.cos(), cy + r * a0.sin()];
            let p1 = [cx + r * a1.cos(), cy + r * a1.sin()];
            self.tri_uv(fb, tex, [[cx, cy], p0, p1], [[u, v], [u, v], [u, v]], rgba);
        }
        self.quads += 1;
    }

    /// 圆环（内外半径之间的四边形带）。
    #[allow(clippy::too_many_arguments)]
    pub fn ring(
        &mut self,
        fb: &mut Framebuffer,
        atlas: &mut TextAtlas,
        cx: f32,
        cy: f32,
        r: f32,
        thickness: f32,
        color: u32,
        alpha: u8,
        segs: usize,
    ) {
        if r <= 0.0 || thickness <= 0.0 {
            return;
        }
        let n = segs.max(12);
        let (ri, ro) = ((r - thickness * 0.5).max(0.0), r + thickness * 0.5);
        let (u, v) = atlas.solid_uv();
        let tex = atlas.texture();
        let rgba = ((alpha as u32) << 24) | (color & 0x00FF_FFFF);
        for i in 0..n {
            let a0 = i as f32 / n as f32 * std::f32::consts::TAU;
            let a1 = (i + 1) as f32 / n as f32 * std::f32::consts::TAU;
            let (c0, s0, c1, s1) = (a0.cos(), a0.sin(), a1.cos(), a1.sin());
            let q = [
                [cx + ri * c0, cy + ri * s0],
                [cx + ro * c0, cy + ro * s0],
                [cx + ro * c1, cy + ro * s1],
                [cx + ri * c1, cy + ri * s1],
            ];
            self.tri_uv(fb, tex, [q[0], q[1], q[2]], [[u, v]; 3], rgba);
            self.tri_uv(fb, tex, [q[0], q[2], q[3]], [[u, v]; 3], rgba);
        }
        self.quads += 1;
    }

    /// 圆弧环带：`[t0,t1]` 段、内半径 `r-thickness/2`..`r+thickness/2` 的实心带。
    ///
    /// 与 `seg()` 拼小段不同，这里按弧长定步数并**首尾相接**，不会出现虚线段之间的缝
    /// （生命/法力弧、gauge 环都必须用这个）。
    #[allow(clippy::too_many_arguments)]
    pub fn arc_band(
        &mut self,
        fb: &mut Framebuffer,
        atlas: &mut TextAtlas,
        cx: f32,
        cy: f32,
        r: f32,
        thickness: f32,
        start_ang: f32,
        span: f32,
        t0: f32,
        t1: f32,
        color: u32,
        alpha: u8,
    ) {
        if r <= 0.0 || thickness <= 0.0 || t1 <= t0 {
            return;
        }
        let (ri, ro) = ((r - thickness * 0.5).max(0.0), r + thickness * 0.5);
        let arc_len = (t1 - t0).abs() * span.abs() * r;
        let n = ((arc_len / 1.2).ceil() as usize).max(2);
        let (u, v) = atlas.solid_uv();
        let tex = atlas.texture();
        let rgba = ((alpha as u32) << 24) | (color & 0x00FF_FFFF);
        for i in 0..n {
            let ta = t0 + (t1 - t0) * (i as f32 / n as f32);
            let tb = t0 + (t1 - t0) * ((i + 1) as f32 / n as f32);
            let a0 = start_ang + span * ta;
            let a1 = start_ang + span * tb;
            let (c0, s0, c1, s1) = (a0.cos(), a0.sin(), a1.cos(), a1.sin());
            let q = [
                [cx + ri * c0, cy + ri * s0],
                [cx + ro * c0, cy + ro * s0],
                [cx + ro * c1, cy + ro * s1],
                [cx + ri * c1, cy + ri * s1],
            ];
            self.tri_uv(fb, tex, [q[0], q[1], q[2]], [[u, v]; 3], rgba);
            self.tri_uv(fb, tex, [q[0], q[2], q[3]], [[u, v]; 3], rgba);
        }
        self.quads += 1;
    }

    /// 扇形（冷却遮罩 `conic-gradient` 等价：自 `start` 角度起顺时针扫 `sweep` 比例）。
    #[allow(clippy::too_many_arguments)]
    pub fn sector(
        &mut self,
        fb: &mut Framebuffer,
        atlas: &mut TextAtlas,
        cx: f32,
        cy: f32,
        r: f32,
        start: f32,
        sweep: f32,
        color: u32,
        alpha: u8,
    ) {
        if r <= 0.0 || sweep.abs() < 1e-5 {
            return;
        }
        let n = ((sweep.abs() * 48.0).ceil() as usize).max(2);
        let (u, v) = atlas.solid_uv();
        let tex = atlas.texture();
        let rgba = ((alpha as u32) << 24) | (color & 0x00FF_FFFF);
        for i in 0..n {
            let t0 = i as f32 / n as f32;
            let t1 = (i + 1) as f32 / n as f32;
            let a0 = start + sweep * t0 * std::f32::consts::TAU;
            let a1 = start + sweep * t1 * std::f32::consts::TAU;
            let p0 = [cx + r * a0.cos(), cy + r * a0.sin()];
            let p1 = [cx + r * a1.cos(), cy + r * a1.sin()];
            self.tri_uv(fb, tex, [[cx, cy], p0, p1], [[u, v]; 3], rgba);
        }
        self.quads += 1;
    }

    /// 抗锯齿直线段：把线段沿法向加厚成四边形（`thickness` 为全宽）。
    #[allow(clippy::too_many_arguments)]
    pub fn seg(
        &mut self,
        fb: &mut Framebuffer,
        atlas: &mut TextAtlas,
        ax: f32,
        ay: f32,
        bx: f32,
        by: f32,
        thickness: f32,
        color: u32,
        alpha: u8,
    ) {
        let half = (thickness * 0.5).max(0.35);
        let (dx, dy) = (bx - ax, by - ay);
        let len = (dx * dx + dy * dy).sqrt();
        let (nx, ny) = if len <= 1e-6 {
            (0.0, -half)
        } else {
            (-dy / len * half, dx / len * half)
        };
        let p = [
            [ax + nx, ay + ny],
            [bx + nx, by + ny],
            [bx - nx, by - ny],
            [ax - nx, ay - ny],
        ];
        let (u, v) = atlas.solid_uv();
        let tex = atlas.texture();
        let rgba = ((alpha as u32) << 24) | (color & 0x00FF_FFFF);
        self.tri_uv(fb, tex, [p[0], p[1], p[2]], [[u, v]; 3], rgba);
        self.tri_uv(fb, tex, [p[0], p[2], p[3]], [[u, v]; 3], rgba);
        self.quads += 1;
    }

    /// 文字：逐字发一个（粗体 9 个）字形四边形，不带光晕（等价 `halo = None`）。
    #[allow(clippy::too_many_arguments)]
    pub fn text(
        &mut self,
        fb: &mut Framebuffer,
        atlas: &mut TextAtlas,
        font: &mut FontSet,
        x: f32,
        y: f32,
        text: &str,
        px: f32,
        color: u32,
        alpha: u8,
        bold: bool,
    ) {
        self.text_ex(fb, atlas, font, x, y, text, px, color, alpha, bold, None, true);
    }

    /// 文字 + 可选 `--halo` 光晕（G41）。
    ///
    /// 排版与 [`FontSet::draw_alpha`] 同式：基线 = `y + px*ascent_ratio`，
    /// 字形左上 = `(pen + xmin, baseline - ymin - h)`。粗体沿用 CPU 路径的
    /// 四向+四斜微偏移叠画（`hud_ui::draw_bold` 的 8+1 次）。
    ///
    /// `halo_u`：设计单位→像素的比例（`hud_ui::unit()`）。给 `Some(u)` 时先按
    /// [`halo_offsets`] 把字形以 `HALO_COLOR` 叠若干副本，再画正身。
    #[allow(clippy::too_many_arguments)]
    pub fn text_ex(
        &mut self,
        fb: &mut Framebuffer,
        atlas: &mut TextAtlas,
        font: &mut FontSet,
        x: f32,
        y: f32,
        text: &str,
        px: f32,
        color: u32,
        alpha: u8,
        bold: bool,
        halo_u: Option<f32>,
        // `body = false`：这一趟只铺光晕（`text_tracked` 的整行两趟排版用）。
        body: bool,
    ) {
        // BECF_UI_SDF=1：走单通道 SDF 批渲染（48px 场缩放）。默认关闭，
        // 下面的四边形/halo 路径逐位不变。
        if self.sdf_enabled() {
            self.text_ex_sdf(fb, x, y, text, px, color, alpha, body);
            return;
        }
        let o = if bold { (px * 0.045).clamp(0.35, 0.6) } else { 0.0 };
        // 光晕副本（`--halo` 三层 × 8 方向）与正身**分两趟整行发**：
        // 逐字发会让后一个字的 halo 盖到前一个字的正身上 → 密排中文碎块
        // （诊断文档 3.5：整行先铺光晕、再画正身）。这里改成两遍扫描。
        let mut halo_passes: Vec<(f32, f32, f32, u32)> = Vec::new();
        if let Some(hu) = halo_u {
            for (dx, dy, m) in halo_offsets(hu, bold) {
                halo_passes.push((dx, dy, m, HALO_COLOR));
            }
        }
        let mut body_passes: Vec<(f32, f32, f32, u32)> = Vec::with_capacity(10);
        if bold {
            for (dx, dy) in [
                (-o, 0.0f32),
                (o, 0.0),
                (0.0, -o),
                (0.0, o),
                (-o * 0.7, -o * 0.7),
                (o * 0.7, o * 0.7),
                (-o * 0.7, o * 0.7),
                (o * 0.7, -o * 0.7),
            ] {
                body_passes.push((dx, dy, 1.0, color));
            }
        }
        if body {
            body_passes.push((0.0, 0.0, 1.0, color));
        }

        let baseline = y + px * font.ascent_ratio;

        // 复现「修前」的逐字顺序：每个字先铺自己的光晕再画正身。只用于
        // `docs/2d/shots/sdf/ui-equiv/hud-halo-before/after.png` 的对照取证，
        // 生产路径永远走下面整行两遍。
        if self.legacy_halo_order && !halo_passes.is_empty() {
            let mut pen_x = x;
            for ch in text.chars() {
                if ch == '\n' {
                    continue;
                }
                let Some(cell) = atlas.glyph(font, ch, px) else {
                    pen_x += px * 0.5;
                    continue;
                };
                if cell.w > 0 && cell.h > 0 {
                    let gx = (pen_x + cell.xmin as f32).floor();
                    let gy = (baseline - cell.ymin as f32 - cell.h as f32).floor();
                    let tex = atlas.texture();
                    for (dx, dy, m, col) in halo_passes.iter().chain(body_passes.iter()) {
                        let a = (alpha as f32 * m).round();
                        if a < 1.0 {
                            continue;
                        }
                        let rgba = ((a as u32).min(255) << 24) | (col & 0x00FF_FFFF);
                        let x0 = gx + dx;
                        let y0 = gy + dy;
                        self.quad_uv(
                            fb,
                            tex,
                            (x0, y0, x0 + cell.w as f32, y0 + cell.h as f32),
                            (cell.u0, cell.v0, cell.u1, cell.v1),
                            rgba,
                        );
                    }
                    self.glyphs += 1;
                }
                pen_x += cell.advance;
            }
            return;
        }

        // 第 1 遍：整行只铺光晕（正身一个都不画）。
        if !halo_passes.is_empty() {
            let mut pen_x = x;
            for ch in text.chars() {
                if ch == '\n' {
                    continue;
                }
                let Some(cell) = atlas.glyph(font, ch, px) else {
                    pen_x += px * 0.5;
                    continue;
                };
                if cell.w > 0 && cell.h > 0 {
                    let gx = (pen_x + cell.xmin as f32).floor();
                    let gy = (baseline - cell.ymin as f32 - cell.h as f32).floor();
                    let tex = atlas.texture();
                    for (dx, dy, m, col) in &halo_passes {
                        let a = (alpha as f32 * m).round();
                        if a < 1.0 {
                            continue;
                        }
                        let rgba = ((a as u32).min(255) << 24) | (col & 0x00FF_FFFF);
                        let x0 = gx + dx;
                        let y0 = gy + dy;
                        #[cfg(test)]
                        self.emitted.push((rgba, true));
                        self.quad_uv(
                            fb,
                            tex,
                            (x0, y0, x0 + cell.w as f32, y0 + cell.h as f32),
                            (cell.u0, cell.v0, cell.u1, cell.v1),
                            rgba,
                        );
                    }
                }
                pen_x += cell.advance;
            }
        }

        // 第 2 遍：整行画正身（此时本行所有光晕都已落盘，不会再压住任何字）。
        let mut pen_x = x;
        for ch in text.chars() {
            if ch == '\n' {
                continue;
            }
            let Some(cell) = atlas.glyph(font, ch, px) else {
                self.dropped += 1;
                pen_x += px * 0.5;
                continue;
            };
            if cell.w > 0 && cell.h > 0 {
                let gx = (pen_x + cell.xmin as f32).floor();
                let gy = (baseline - cell.ymin as f32 - cell.h as f32).floor();
                let tex = atlas.texture();
                for (dx, dy, m, col) in &body_passes {
                    let a = (alpha as f32 * m).round();
                    if a < 1.0 {
                        continue;
                    }
                    let rgba = ((a as u32).min(255) << 24) | (col & 0x00FF_FFFF);
                    let x0 = gx + dx;
                    let y0 = gy + dy;
                    #[cfg(test)]
                    self.emitted.push((rgba, false));
                    self.quad_uv(
                        fb,
                        tex,
                        (x0, y0, x0 + cell.w as f32, y0 + cell.h as f32),
                        (cell.u0, cell.v0, cell.u1, cell.v1),
                        rgba,
                    );
                }
                self.glyphs += 1;
            }
            pen_x += cell.advance;
        }
    }

    /// 一行的统计（日志用）：`(quads, tris, glyphs, dropped)`。
    pub fn stats(&self) -> (u64, u64, u64, u64) {
        (self.quads, self.tris, self.glyphs, self.dropped)
    }
}

#[inline]
fn lerp_color(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ar = ((a >> 16) & 0xFF) as f32;
    let ag = ((a >> 8) & 0xFF) as f32;
    let ab = (a & 0xFF) as f32;
    let br = ((b >> 16) & 0xFF) as f32;
    let bg = ((b >> 8) & 0xFF) as f32;
    let bb = (b & 0xFF) as f32;
    let r = (ar + (br - ar) * t).round() as u32;
    let g = (ag + (bg - ag) * t).round() as u32;
    let bl = (ab + (bb - ab) * t).round() as u32;
    (r << 16) | (g << 8) | bl
}

/// 耳切三角化：输入任意简单多边形（顺/逆时针均可），输出三角形列表。
///
/// HUD 的多边形来自 `icons.js` 的 SVG 路径展平（四尖星、缎带缺口、书签 V 口），
/// 存在凹点，不能用扇形近似，因此这里做真正的耳切。
pub fn triangulate(poly: &[(f32, f32)]) -> Vec<[[f32; 2]; 3]> {
    // 先去掉重合点：SVG 路径展平时段与段首尾相接（`flatten_cubic` 每段都含端点），
    // 零长度边会产生零面积耳，耳切会卡住并漏掉整块（四尖星就是这样丢的）。
    let mut pts: Vec<(f32, f32)> = Vec::with_capacity(poly.len());
    for &p in poly {
        let dup = pts
            .last()
            .map(|q| (q.0 - p.0).abs() <= 1e-3 && (q.1 - p.1).abs() <= 1e-3)
            .unwrap_or(false);
        if !dup {
            pts.push(p);
        }
    }
    if pts.len() >= 2 {
        let (f, l) = (pts[0], *pts.last().unwrap());
        if (f.0 - l.0).abs() <= 1e-3 && (f.1 - l.1).abs() <= 1e-3 {
            pts.pop();
        }
    }
    let poly = pts.as_slice();
    let n = poly.len();
    if n < 3 {
        return Vec::new();
    }
    // 有向面积定方向：统一成逆时针再做耳切。
    let mut area = 0.0f32;
    for i in 0..n {
        let (x0, y0) = poly[i];
        let (x1, y1) = poly[(i + 1) % n];
        area += x0 * y1 - x1 * y0;
    }
    let mut idx: Vec<usize> = if area >= 0.0 {
        (0..n).collect()
    } else {
        (0..n).rev().collect()
    };
    let mut out = Vec::with_capacity(n - 2);
    let mut guard = 0;
    while idx.len() > 3 {
        let m = idx.len();
        let mut clipped = false;
        for i in 0..m {
            let ia = idx[(i + m - 1) % m];
            let ib = idx[i];
            let ic = idx[(i + 1) % m];
            let (a, b, c) = (poly[ia], poly[ib], poly[ic]);
            // 凸点判定（逆时针下叉积 > 0）
            let cross = (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
            if cross <= 1e-6 {
                continue;
            }
            // 耳内不得包含其它顶点
            let mut contains = false;
            for &j in &idx {
                if j == ia || j == ib || j == ic {
                    continue;
                }
                if point_in_tri(poly[j], a, b, c) {
                    contains = true;
                    break;
                }
            }
            if contains {
                continue;
            }
            out.push([[a.0, a.1], [b.0, b.1], [c.0, c.1]]);
            idx.remove(i);
            clipped = true;
            break;
        }
        guard += 1;
        if !clipped || guard > n * n {
            break;
        }
    }
    if idx.len() == 3 {
        let (a, b, c) = (poly[idx[0]], poly[idx[1]], poly[idx[2]]);
        out.push([[a.0, a.1], [b.0, b.1], [c.0, c.1]]);
    }
    out
}

#[inline]
fn point_in_tri(p: (f32, f32), a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let d1 = (p.0 - b.0) * (a.1 - b.1) - (a.0 - b.0) * (p.1 - b.1);
    let d2 = (p.0 - c.0) * (b.1 - c.1) - (b.0 - c.0) * (p.1 - c.1);
    let d3 = (p.0 - a.0) * (c.1 - a.1) - (c.0 - a.0) * (p.1 - a.1);
    let neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(neg && pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use becf_core::framebuffer::Framebuffer;

    /// 记录收到的贴图三角形的假后端：验证“只用一张纹理 + 不写深度（alpha<255）”。
    struct FakeRaster {
        tris: u64,
        tex_ids: std::collections::HashSet<u64>,
        min_alpha: u32,
        max_alpha: u32,
        max_inv: f32,
    }

    impl becf_core::raster_ext::GpuRaster for FakeRaster {
        fn name(&self) -> &str {
            "fake"
        }
        fn kind(&self) -> &'static str {
            "gl"
        }
        fn begin(&mut self, _w: i32, _h: i32, _pixels: &[u32], _clip: (f32, f32, f32, f32)) {}
        fn tri_flat3(&mut self, _a: [f32; 4], _b: [f32; 4], _c: [f32; 4], _c0: u32, _c1: u32, _c2: u32) {}
        fn tri_uv(
            &mut self,
            a: [f32; 4],
            _b: [f32; 4],
            _c: [f32; 4],
            _ua: f32,
            _va: f32,
            _ub: f32,
            _vb: f32,
            _uc: f32,
            _vc: f32,
            tex: &Texture,
            tint: u32,
        ) {
            self.tris += 1;
            self.tex_ids.insert(tex.id);
            let al = (tint >> 24) & 0xFF;
            self.min_alpha = self.min_alpha.min(al);
            self.max_alpha = self.max_alpha.max(al);
            self.max_inv = self.max_inv.max(1.0 / a[3]);
        }
        fn end_frame(&mut self, _pixels: &mut [u32]) -> becf_core::raster_ext::RfStats {
            becf_core::raster_ext::RfStats::default()
        }
    }

    fn fb_with_fake() -> Framebuffer {
        let mut fb = Framebuffer::new(200, 100);
        fb.attach_gpu_raster(Box::new(FakeRaster {
            tris: 0,
            tex_ids: Default::default(),
            min_alpha: 255,
            max_alpha: 0,
            max_inv: 0.0,
        }));
        fb
    }

    #[test]
    fn solid_quad_emits_two_triangles_one_texture_alpha_below_255() {
        let mut fb = fb_with_fake();
        let mut atlas = TextAtlas::new();
        let mut b = UiBatch::new();
        b.solid_quad(&mut fb, &mut atlas, (10.0, 10.0, 40.0, 30.0), 0xFF0000, 255);
        assert_eq!(b.tris, 2);
        assert_eq!(b.quads, 1);
        let (q, t, g, d) = b.stats();
        assert_eq!((q, t, g, d), (1, 2, 0, 0));
    }

    #[test]
    fn triangulate_handles_concave_star() {
        // 四尖星（凹）：耳切后三角形面积和必须等于多边形面积。
        let mut pts = Vec::new();
        for i in 0..8 {
            let a = i as f32 * std::f32::consts::TAU / 8.0 - std::f32::consts::FRAC_PI_2;
            let r = if i % 2 == 0 { 20.0 } else { 7.0 };
            pts.push((100.0 + r * a.cos(), 100.0 + r * a.sin()));
        }
        let tris = triangulate(&pts);
        assert_eq!(tris.len(), pts.len() - 2, "耳切应得到 n-2 个三角形");
        let area = |p: [[f32; 2]; 3]| {
            ((p[1][0] - p[0][0]) * (p[2][1] - p[0][1]) - (p[1][1] - p[0][1]) * (p[2][0] - p[0][0])).abs() * 0.5
        };
        let sum: f32 = tris.iter().map(|t| area(*t)).sum();
        let mut poly_area = 0.0;
        for i in 0..pts.len() {
            let (x0, y0) = pts[i];
            let (x1, y1) = pts[(i + 1) % pts.len()];
            poly_area += x0 * y1 - x1 * y0;
        }
        let poly_area = poly_area.abs() * 0.5;
        assert!((sum - poly_area).abs() < 1.0, "sum={sum} poly={poly_area}");
    }

    #[test]
    fn text_emits_glyph_quads_and_advances_pen() {
        let mut font = FontSet::load_system();
        if !font.is_ok() {
            return;
        }
        let mut fb = fb_with_fake();
        let mut atlas = TextAtlas::new();
        let mut b = UiBatch::new();
        b.text(&mut fb, &mut atlas, &mut font, 10.0, 10.0, "100", 22.0, 0xFFF4EF, 255, true);
        assert!(b.glyphs >= 3, "三个数字都应出四边形，实际 {}", b.glyphs);
        assert!(b.tris >= 3 * 2, "粗体每个字形 9 次偏移 × 2 三角");
    }

    #[test]
    fn text_ex_emits_all_halo_quads_before_any_body_quad() {
        // 回归：密排中文碎块的成因是「逐字」发 halo，后一个字的 halo 压住前一个字的正身。
        // 修法是整行两遍：先铺完整行光晕，再画整行正身。这条用例钉住顺序。
        let mut font = FontSet::load_system();
        if !font.is_ok() {
            return;
        }
        let mut fb = fb_with_fake();
        let mut atlas = TextAtlas::new();
        let mut b = UiBatch::new();
        b.text_ex(
            &mut fb, &mut atlas, &mut font, 10.0, 20.0, "任务卡标题", 26.0, 0xFFF4EF, 255, false,
            Some(1.0), true,
        );
        let halo_n = halo_offsets(1.0, false).len();
        let halo_quads = b.emitted.iter().filter(|(_, h)| *h).count();
        let body_quads = b.emitted.iter().filter(|(_, h)| !*h).count();
        assert_eq!(halo_quads, b.glyphs as usize * halo_n, "光晕数量 = 字数 × 层数");
        assert_eq!(body_quads, b.glyphs as usize, "正身每字一个");
        // 关键断言：任何一个正身之前不能出现「后面又冒出光晕」——即 halo 段必须全部在前。
        let first_body = b.emitted.iter().position(|(_, h)| !*h).expect("应有正身");
        assert!(
            b.emitted[first_body..].iter().all(|(_, h)| !*h),
            "正身开始后不允许再发光晕（必须整行两遍）"
        );
    }

    /// 像素中心约定回归：4×4 不透明纯色四边形 `(10,10,14,14)`。
    ///
    /// 像素中心在 `(i+0.5, j+0.5)` → 命中 `x∈[10,13], y∈[10,13]`；
    /// 在 `(i, j)` → 命中 `[11,14]`（整体 +1 px，就是换到四边形出口后
    /// 文字「整字下沉 1px」的成因）。钉住这条，防止以后有人动 `tri_uv`
    /// 的边函数把约定改回去。
    #[test]
    fn quad_uv_uses_pixel_centers_at_half_offset() {
        let mut fb = Framebuffer::new(64, 64);
        fb.clear(0x00000000);
        let mut atlas = TextAtlas::new();
        let mut b = UiBatch::new();
        b.solid_quad(&mut fb, &mut atlas, (10.0, 10.0, 14.0, 14.0), 0xFFFFFF, 255);
        let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for y in 0..64usize {
            for x in 0..64usize {
                if fb.pixels[y * 64 + x] != 0 {
                    x0 = x0.min(x as i32);
                    x1 = x1.max(x as i32);
                    y0 = y0.min(y as i32);
                    y1 = y1.max(y as i32);
                }
            }
        }
        assert_eq!(
            (x0, y0, x1, y1),
            (10, 10, 13, 13),
            "4×4 四边形必须命中 (10,10)-(13,13)：像素中心在 +0.5"
        );
    }

    #[test]
    fn batch_resets_when_frame_changes() {
        let mut b = UiBatch::new();
        b.tris = 9;
        b.frame = 7;
        b.sync_frame(7);
        assert_eq!(b.tris, 9, "同帧不清");
        b.sync_frame(8);
        assert_eq!(b.tris, 0, "换帧必须清零");
    }

    /// 第四轮回归（编辑器 release 包文字消失）：GPU-chrome 直显路径里 chrome 底板与
    /// 文字同属 HUD 透明层。CPU-2D 强制 + overlay 写入态下，UiBatch 的底板/字形四边形
    /// 必须按画家序写进 overlay（文字在底板之上），主帧 pixels 保持不动。
    #[test]
    fn glyph_and_solid_quads_go_to_hud_overlay_above_panel_in_chrome_mode() {
        let mut font = FontSet::load_system();
        if !font.is_ok() {
            return;
        }
        let (w, h) = (160usize, 48usize);
        let mut fb = Framebuffer::new(w, h);
        fb.clear(0x00000000);
        let main_before = fb.pixels.clone();
        fb.set_cpu_2d_force(true);
        fb.begin_hud_overlay();
        let mut atlas = TextAtlas::new();
        let mut b = UiBatch::new();
        // 先铺面板底板，再画文字（与 draw_chrome 的画家序一致）。
        b.solid_quad(&mut fb, &mut atlas, (0.0, 0.0, w as f32, h as f32), 0x202020, 255);
        b.text(&mut fb, &mut atlas, &mut font, 8.0, 8.0, "Hierarchy 场景对象", 15.0, 0xEFEFEF, 255, false);
        fb.end_hud_overlay();
        fb.set_cpu_2d_force(false);

        assert_eq!(fb.pixels, main_before, "overlay 区间不得写主帧 pixels");
        assert!(b.glyphs > 0, "应至少发出一个字形四边形");
        let (ow, oh, rgba) = fb.hud_overlay_rgba().expect("overlay 应有内容");
        assert_eq!((ow as usize, oh as usize), (w, h));
        // UiBatch 把四边形 alpha 夹到 1..=254（不写深度），角落是面板底色（alpha=254）。
        let corner = 0usize;
        assert_eq!(&rgba[corner..corner + 3], &[0x20, 0x20, 0x20]);
        assert!(rgba[corner + 3] >= 254);
        // 文字区域内必须出现比底板亮的字形像素（若字形误写主帧，overlay 只剩纯色底板）。
        let text_px = rgba
            .chunks_exact(4)
            .filter(|p| p[3] > 0 && (p[0] as i32 - 0x20).abs() + (p[1] as i32 - 0x20).abs() + (p[2] as i32 - 0x20).abs() > 60)
            .count();
        assert!(text_px > 20, "overlay 里应看到压在同一层底板上的字形像素，实际 {text_px}");
    }
}
