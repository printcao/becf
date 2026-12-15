//! 体积云（P0-E）：**GPU 片层体积近似**（质量档 L0）。
//!
//! 当前 GPU 抽象（`becf_core::framebuffer` + `raster_ext`）只有三角/UV/加法/描边
//! 通道，**没有自定义 GLSL / FBO pass 接口**，因此这里做的是最小的"可验证体积
//! 近似"：把云的包围盒沿视线切成 N 个面向相机的半透明片层，用**加法混合**
//! （`Framebuffer::tri_world_add` → `glBlendFunc(GL_ONE, GL_ONE)`）积分起来。
//!
//! 质量档（必须照实写在文档里）：
//!
//! | 档 | 能力 | 现状 |
//! |----|------|------|
//! | **L0（本实现）** | 片层积分、密度衰减、风向随 elapsed 平移、颜色可调 | 已实现 |
//! | L1 | 真实 raymarch（需要 3D 纹理 + 自定义 fragment pass） | **未实现**（GPU 管线缺 pass） |
//! | L2 | 自阴影 / 多次散射 / 深度感知排序 | **未实现** |
//!
//! 红线：**禁止 CPU 逐像素软渲染兜底**。没有 GPU 时不画云，并把原因记为 fatal
//! （[`CloudDraw::fatal`]），由调用方上报，绝不静默降级为 CPU 像素填充。

use crate::entity::VolumeCloudComp;

/// 质量档标识（写进日志/报告/文档）。
pub const QUALITY_TIER: &str = "L0-slice-additive";

/// 一片云层（世界坐标四边形 + 颜色 + 强度）。
#[derive(Clone, Copy, Debug)]
pub struct CloudSlice {
    pub corners: [[f32; 3]; 4],
    pub color: u32,
    /// 0..1，加法混合时的颜色缩放（不是 alpha 混合）。
    pub strength: f32,
}

/// 一帧的云绘制结果。
#[derive(Clone, Debug, Default)]
pub struct CloudDraw {
    pub slices: Vec<CloudSlice>,
    /// 拒绝绘制的原因（GPU 缺失 / GL fatal）；`Some` 时必须上报，不得吞掉。
    pub fatal: Option<String>,
}

fn hash3(seed: u32, x: f32, y: f32, z: f32) -> f32 {
    let q = |v: f32| (v * 3.7).floor() as i32;
    let mut h = seed as u64 ^ 0x2545_f491_4f6c_dd1d;
    for v in [q(x), q(y), q(z)] {
        h ^= (v as i64 as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h ^= h >> 29;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 32;
    }
    ((h & 0xffff) as f32) / 65535.0
}

fn norm(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-6);
    [v[0] / l, v[1] / l, v[2] / l]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn scale_color(color: u32, k: f32) -> u32 {
    let k = k.clamp(0.0, 1.0);
    let f = |sh: u32| -> u32 {
        let c = (color >> sh) & 0xff;
        ((c as f32) * k) as u32
    };
    (f(16) << 16) | (f(8) << 8) | f(0)
}

/// 切片数（L0 档：密度越高层越多，上限 12 层，避免过度提交）。
pub fn slice_count(density: f32) -> usize {
    (4.0 + density.clamp(0.0, 1.0) * 8.0).round() as usize
}

/// 生成一帧片层。
///
/// * `center`：云体积中心（世界坐标，= 实体世界位置）；
/// * `view_dir`：相机视线方向（世界坐标，单位向量，指向场景）；
/// * `elapsed`：Play 累计秒数，用于风偏移动画（编辑器未播放时传 0）。
pub fn build_slices(
    comp: &VolumeCloudComp,
    center: [f32; 3],
    view_dir: [f32; 3],
    elapsed: f32,
) -> Vec<CloudSlice> {
    if !comp.enabled || comp.density <= 0.001 {
        return Vec::new();
    }
    let dir = norm(view_dir);
    let mut up = [0.0, 1.0, 0.0];
    if dir[1].abs() > 0.98 {
        up = [0.0, 0.0, 1.0];
    }
    let right = norm(cross(dir, up));
    let up2 = norm(cross(right, dir));

    // 风：整体平移（L0 只平移采样相位，不吹动几何）。
    let w = comp.wind;
    let wind = [w[0] * elapsed, w[1] * elapsed, w[2] * elapsed];
    let n = slice_count(comp.density);

    // 视线方向上的深度跨度：把包围盒半尺寸投影到视线轴上。
    let half = [comp.size[0] * 0.5, comp.size[1] * 0.5, comp.size[2] * 0.5];
    let depth = (half[0] * dir[0]).abs() + (half[1] * dir[1]).abs() + (half[2] * dir[2]).abs();
    let depth = depth.max(0.5);
    // 包围球半径（只用于形状抖动）。
    let r = (half[0] * half[0] + half[1] * half[1] + half[2] * half[2]).sqrt();
    // L0：片层尺寸取「包围盒在相机右/上轴上的投影」，不是包围球；否则大体积云会用
    // 巨大面片把整个视口加法涂白（p0ef_frame4 出现过）。
    let proj_right =
        (half[0] * right[0]).abs() + (half[1] * right[1]).abs() + (half[2] * right[2]).abs();
    let proj_up = (half[0] * up2[0]).abs() + (half[1] * up2[1]).abs() + (half[2] * up2[2]).abs();

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let t = (i as f32 + 0.5) / n as f32;
        // 沿视线方向从近到远铺层。
        let along = (t - 0.5) * 2.0 * depth;
        let mut c = [
            center[0] + dir[0] * along + wind[0],
            center[1] + dir[1] * along + wind[1],
            center[2] + dir[2] * along + wind[2],
        ];
        // 形状噪声：让片层中心轻微漂移，避免"千层饼"。
        let jitter = (hash3(comp.seed, t * 4.0, 0.5, 0.5) - 0.5) * r * 0.35;
        c[0] += right[0] * jitter;
        c[1] += right[1] * jitter;
        c[2] += right[2] * jitter;

        // 边缘衰减：中心亮，两端淡（体积感）。
        let edge = 1.0 - (2.0 * t - 1.0).abs();
        let dens = comp.density * edge.powf(1.4);
        // 每层亮度 = 密度 / 层数 × 固定积分系数。
        let strength = (dens * 0.55 / n as f32).clamp(0.0, 1.0);
        if strength <= 0.002 {
            continue;
        }
        // 每层略作颜色缩放，避免加法叠加过曝。
        let color = scale_color(comp.color, 0.30 + 0.22 * dens);
        // 片层截面随深度收缩：接近盒子前后端时截面变小。
        let shrink = (1.0 - along.abs() / depth).clamp(0.35, 1.0);
        let hw = proj_right * shrink;
        let hh = proj_up * shrink;
        out.push(CloudSlice {
            corners: [
                [
                    c[0] - right[0] * hw - up2[0] * hh,
                    c[1] - right[1] * hw - up2[1] * hh,
                    c[2] - right[2] * hw - up2[2] * hh,
                ],
                [
                    c[0] + right[0] * hw - up2[0] * hh,
                    c[1] + right[1] * hw - up2[1] * hh,
                    c[2] + right[2] * hw - up2[2] * hh,
                ],
                [
                    c[0] + right[0] * hw + up2[0] * hh,
                    c[1] + right[1] * hw + up2[1] * hh,
                    c[2] + right[2] * hw + up2[2] * hh,
                ],
                [
                    c[0] - right[0] * hw + up2[0] * hh,
                    c[1] - right[1] * hw + up2[1] * hh,
                    c[2] - right[2] * hw + up2[2] * hh,
                ],
            ],
            color,
            strength,
        });
    }
    out
}

/// 逐片层的三角形顶点（两枚三角形拼一个四边形）。
pub fn slice_triangles(s: &CloudSlice) -> [([[f32; 3]; 3], u32); 2] {
    [
        ([s.corners[0], s.corners[1], s.corners[2]], s.color),
        ([s.corners[0], s.corners[2], s.corners[3]], s.color),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_scale_with_density_and_respect_enabled() {
        let mut c = VolumeCloudComp::default();
        let n_low = build_slices(&c, [0.0, 10.0, 0.0], [0.0, 0.0, -1.0], 0.0).len();
        c.density = 1.0;
        let n_high = build_slices(&c, [0.0, 10.0, 0.0], [0.0, 0.0, -1.0], 0.0).len();
        assert!(n_high >= n_low, "密度越高片层不应减少: {n_low} → {n_high}");
        c.enabled = false;
        assert!(build_slices(&c, [0.0; 3], [0.0, 0.0, -1.0], 0.0).is_empty());
    }

    #[test]
    fn wind_moves_slices_over_time() {
        let c = VolumeCloudComp {
            wind: [2.0, 0.0, 0.0],
            ..VolumeCloudComp::default()
        };
        let a = build_slices(&c, [0.0; 3], [0.0, 0.0, -1.0], 0.0);
        let b = build_slices(&c, [0.0; 3], [0.0, 0.0, -1.0], 2.0);
        let ax = a[0].corners[0][0];
        let bx = b[0].corners[0][0];
        assert!((bx - ax - 4.0).abs() < 1e-3, "风 2m/s × 2s 应平移 4m: {ax} → {bx}");
    }

    #[test]
    fn tier_is_declared_l0() {
        assert!(QUALITY_TIER.starts_with("L0"));
    }
}
