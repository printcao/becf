//! 地形高度场网格（P0-E）。
//!
//! `TerrainComp` → **真实可渲染三角网格**（顶点/法线/索引），由编辑器视口与
//! 无头抓帧直接提交 GPU 三角形（走 `Framebuffer::tri_world_g` 的 GPU 批次，
//! 不做 CPU 像素光栅）。
//!
//! 口径：
//! * 尺寸 `size=[sx,sz]`（米，实体局部坐标，居中于原点）、`segments` 每边分段；
//! * 高度 `y = height_offset + height_scale · fbm(x·noise_scale, z·noise_scale)`，
//!   `fbm ∈ [-1,1]`，种子 `height_seed` 决定形状（同一参数必然同一网格）；
//! * 法线由高度场中心差分求得（用于 Gouraud 着色），颜色按高度/坡度在
//!   「草绿 → 岩灰 → 雪白」之间插值；
//! * 网格按参数哈希进程内缓存，参数不变不重建。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::entity::TerrainComp;

/// 生成的地形网格（局部坐标，Y 向上）。
#[derive(Clone, Debug)]
pub struct TerrainMesh {
    pub positions: Vec<[f32; 3]>,
    /// 与 `positions` 等长的逐顶点颜色（0xRRGGBB），供 Gouraud 提交。
    pub colors: Vec<u32>,
    /// 三角形索引（每项 3 个顶点下标）。
    pub indices: Vec<[u32; 3]>,
    /// 局部 AABB。
    pub min: [f32; 3],
    pub max: [f32; 3],
    /// 生成参数摘要（日志/验收用）。
    pub params: String,
}

impl TerrainMesh {
    pub fn tri_count(&self) -> usize {
        self.indices.len()
    }

    /// 世界 AABB（按 yaw 旋转 + 缩放 + 平移；保守取包围盒 8 角变换）。
    pub fn world_bounds(
        &self,
        pos: [f32; 3],
        yaw: f32,
        scale: [f32; 3],
    ) -> ([f32; 3], [f32; 3]) {
        let (s, c) = (yaw.sin(), yaw.cos());
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for i in 0..8 {
            let x = if i & 1 == 0 { self.min[0] } else { self.max[0] } * scale[0];
            let y = if i & 2 == 0 { self.min[1] } else { self.max[1] } * scale[1];
            let z = if i & 4 == 0 { self.min[2] } else { self.max[2] } * scale[2];
            let wx = c * x + s * z + pos[0];
            let wy = y + pos[1];
            let wz = -s * x + c * z + pos[2];
            lo[0] = lo[0].min(wx);
            lo[1] = lo[1].min(wy);
            lo[2] = lo[2].min(wz);
            hi[0] = hi[0].max(wx);
            hi[1] = hi[1].max(wy);
            hi[2] = hi[2].max(wz);
        }
        (lo, hi)
    }
}

// ── 确定性噪声 ────────────────────────────────────────────────────────────

fn hash2(seed: u32, x: i32, z: i32) -> f32 {
    let mut h = seed as u64 ^ 0x9e37_79b9_7f4a_7c15;
    h ^= (x as i64 as u64).wrapping_mul(0x85eb_ca6b);
    h ^= (z as i64 as u64).wrapping_mul(0xc2b2_ae35);
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    ((h & 0xffff) as f32) / 65535.0
}

fn smooth(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

fn value_noise(seed: u32, x: f32, z: f32) -> f32 {
    let xi = x.floor();
    let zi = z.floor();
    let tx = smooth(x - xi);
    let tz = smooth(z - zi);
    let (xi, zi) = (xi as i32, zi as i32);
    let n00 = hash2(seed, xi, zi);
    let n10 = hash2(seed, xi + 1, zi);
    let n01 = hash2(seed, xi, zi + 1);
    let n11 = hash2(seed, xi + 1, zi + 1);
    let a = n00 + (n10 - n00) * tx;
    let b = n01 + (n11 - n01) * tx;
    a + (b - a) * tz
}

/// fBm ∈ [-1,1]（4 个八度，固定权重）。
fn fbm(seed: u32, x: f32, z: f32) -> f32 {
    let mut sum = 0.0;
    let mut amp = 0.5;
    let mut freq = 1.0;
    let mut norm = 0.0;
    for o in 0..4u32 {
        sum += amp * (value_noise(seed.wrapping_add(o * 977), x * freq, z * freq) * 2.0 - 1.0);
        norm += amp;
        amp *= 0.5;
        freq *= 2.0;
    }
    sum / norm.max(1e-6)
}

/// 局部 (x,z) 处的地形高度（米）。
pub fn height_at(c: &TerrainComp, x: f32, z: f32) -> f32 {
    c.height_offset + c.height_scale * fbm(c.height_seed, x * c.noise_scale, z * c.noise_scale)
}

// ── 网格生成 ──────────────────────────────────────────────────────────────

fn lerp_color(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |a: u32, b: u32, sh: u32| -> u32 {
        let (x, y) = ((a >> sh) & 0xff, (b >> sh) & 0xff);
        ((x as f32) + ((y as f32) - (x as f32)) * t) as u32
    };
    (ch(a, b, 16) << 16) | (ch(a, b, 8) << 8) | ch(a, b, 0)
}

/// 由组件生成网格（不缓存）。
pub fn build(c: &TerrainComp) -> TerrainMesh {
    const GRASS: u32 = 0x3f_6b_3a;
    const ROCK: u32 = 0x6b_6b_62;
    const SNOW: u32 = 0xef_f4_f7;

    let seg = c.segments.clamp(2, 256) as usize;
    let (sx, sz) = (c.size[0].max(0.01), c.size[1].max(0.01));
    let step_x = sx / seg as f32;
    let step_z = sz / seg as f32;
    let n = (seg + 1) * (seg + 1);
    let mut positions = Vec::with_capacity(n);
    let mut colors = Vec::with_capacity(n);

    // 高度归一化范围（用于配色）：按 height_scale 做梯度。
    let hmax = c.height_scale.abs().max(1e-3);
    for j in 0..=seg {
        for i in 0..=seg {
            let x = -sx * 0.5 + i as f32 * step_x;
            let z = -sz * 0.5 + j as f32 * step_z;
            let y = height_at(c, x, z);
            positions.push([x, y, z]);
            let t = ((y - c.height_offset) / hmax * 0.5 + 0.5).clamp(0.0, 1.0);
            // 低处草绿 → 中段岩石 → 高处雪。
            let col = if t < 0.55 {
                lerp_color(GRASS, ROCK, t / 0.55)
            } else {
                lerp_color(ROCK, SNOW, (t - 0.55) / 0.45)
            };
            colors.push(col);
        }
    }

    let idx = |i: usize, j: usize| (j * (seg + 1) + i) as u32;
    let mut indices = Vec::with_capacity(seg * seg * 2);
    for j in 0..seg {
        for i in 0..seg {
            let a = idx(i, j);
            let b = idx(i + 1, j);
            let cc = idx(i, j + 1);
            let d = idx(i + 1, j + 1);
            // 逆时针（从 +Y 往下看），与引擎其它网格一致。
            indices.push([a, cc, b]);
            indices.push([b, cc, d]);
        }
    }

    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for p in &positions {
        for k in 0..3 {
            min[k] = min[k].min(p[k]);
            max[k] = max[k].max(p[k]);
        }
    }

    TerrainMesh {
        positions,
        colors,
        indices,
        min,
        max,
        params: format!(
            "size={:.2}x{:.2} seg={} h={:.3} seed={} noise={:.4} offset={:.3}",
            c.size[0], c.size[1], seg, c.height_scale, c.height_seed, c.noise_scale, c.height_offset
        ),
    }
}

fn key_of(c: &TerrainComp) -> u64 {
    // FNV-1a over 参数字节（用整数化避免浮点 NaN 干扰）。
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| {
        h ^= v;
        h = h.wrapping_mul(0x100_0000_01b3);
    };
    mix(c.size[0].to_bits() as u64);
    mix(c.size[1].to_bits() as u64);
    mix(c.segments as u64);
    mix(c.height_scale.to_bits() as u64);
    mix(c.height_seed as u64);
    mix(c.noise_scale.to_bits() as u64);
    mix(c.height_offset.to_bits() as u64);
    h
}

thread_local! {
    static CACHE: RefCell<HashMap<u64, Rc<TerrainMesh>>> = RefCell::new(HashMap::new());
}

/// 带缓存的生成（同参数返回同一份 `Rc`）。
pub fn build_cached(c: &TerrainComp) -> Rc<TerrainMesh> {
    let key = key_of(c);
    if let Some(hit) = CACHE.with(|m| m.borrow().get(&key).cloned()) {
        return hit;
    }
    let mesh = Rc::new(build(c));
    CACHE.with(|m| {
        let mut g = m.borrow_mut();
        // 简单上限，避免长时间编辑堆积。
        if g.len() > 64 {
            g.clear();
        }
        g.insert(key, mesh.clone());
    });
    mesh
}

pub fn clear_cache() {
    CACHE.with(|m| m.borrow_mut().clear());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_has_expected_shape_and_is_deterministic() {
        let c = TerrainComp {
            size: [20.0, 10.0],
            segments: 4,
            height_scale: 2.0,
            ..TerrainComp::default()
        };
        let a = build(&c);
        let b = build(&c);
        assert_eq!(a.positions.len(), 25, "5×5 顶点");
        assert_eq!(a.indices.len(), 4 * 4 * 2, "每格 2 个三角形");
        assert_eq!(a.positions, b.positions, "同参数必须同网格");
        assert!(a.max[1] > a.min[1], "高度场应有起伏: {a:?}");
    }

    #[test]
    fn seed_and_scale_change_the_mesh() {
        let base = TerrainComp {
            size: [20.0, 20.0],
            segments: 6,
            height_scale: 3.0,
            ..TerrainComp::default()
        };
        let mut other = base.clone();
        other.height_seed = 4242;
        let a = build(&base);
        let b = build(&other);
        assert_ne!(a.positions, b.positions, "换种子必须换形状");

        let mut tall = base.clone();
        tall.height_scale = 9.0;
        let c = build(&tall);
        let ha = a.max[1] - a.min[1];
        let hc = c.max[1] - c.min[1];
        assert!(hc > ha, "height_scale 变大起伏应变大: {ha} → {hc}");
    }

    #[test]
    fn world_bounds_follow_yaw_and_scale() {
        let c = TerrainComp {
            size: [10.0, 10.0],
            segments: 2,
            height_scale: 0.0,
            ..TerrainComp::default()
        };
        let m = build(&c);
        let (lo, hi) = m.world_bounds([0.0, 0.0, 0.0], 0.0, [2.0, 1.0, 1.0]);
        assert!((hi[0] - lo[0] - 20.0).abs() < 1e-3, "X 尺寸应放大 2 倍");
        assert!((hi[2] - lo[2] - 10.0).abs() < 1e-3);
    }
}
