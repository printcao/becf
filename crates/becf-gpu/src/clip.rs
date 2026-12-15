//! 近平面裁剪（clip-space `w >= eps`）：**纯函数**，无 GL 依赖，可单测。
//!
//! 背景：`gl_fixed` 原来对 `tri_flat3/tri_uv/tri_uv3` 是"任一顶点 `w < eps` 就整颗三角形
//! return"。20×20 地面（2 个大三角）在相机站上去时只要有一个顶点跑到背后，整块地面
//! 就消失——这不是"看不见"，是**整颗丢**。这里做标准 Sutherland–Hodgman：
//!
//! 1. 拿三角形当多边形，对 `w >= eps` 这个半空间做一次裁剪，得到 0/3/4 个顶点；
//! 2. 扇形三角化：多边形 n 个顶点 → n-2 个三角形（最多 2 个）；
//! 3. 属性（裁剪空间 x,y,z,w、UV、顶点色）沿边按 `w` 线性插值。
//!
//! 红线：这是**顶点级**几何裁剪（每三角形常数次运算），不是 CPU 逐像素光栅；
//! 真正的扫描转换/深度/纹理采样仍然全在 GPU。

/// 近平面阈值：与 `gl_fixed::tri_*` 原有 `eps` 同值，保证行为连续。
pub const NEAR_EPS: f32 = 1e-4;

/// 一个待裁剪顶点：裁剪空间位置 + UV + 顶点色（0..255 浮点，便于插值）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipVtx {
    pub pos: [f32; 4],
    pub uv: [f32; 2],
    pub col: [f32; 4],
}

impl ClipVtx {
    pub fn new(pos: [f32; 4], uv: [f32; 2], col: [f32; 4]) -> Self {
        Self { pos, uv, col }
    }

    /// 只有位置、无 UV/色（`tri_flat3` 的默认形态）。
    pub fn with_pos(pos: [f32; 4]) -> Self {
        Self {
            pos,
            uv: [0.0, 0.0],
            col: [255.0, 255.0, 255.0, 255.0],
        }
    }

    /// 沿 `a→b` 插值到参数 `t`（`t=0` 得 a，`t=1` 得 b）。
    pub fn lerp(a: &ClipVtx, b: &ClipVtx, t: f32) -> ClipVtx {
        let mut out = ClipVtx {
            pos: [0.0; 4],
            uv: [0.0; 2],
            col: [0.0; 4],
        };
        for i in 0..4 {
            out.pos[i] = a.pos[i] + (b.pos[i] - a.pos[i]) * t;
        }
        for i in 0..2 {
            out.uv[i] = a.uv[i] + (b.uv[i] - a.uv[i]) * t;
        }
        for i in 0..4 {
            out.col[i] = a.col[i] + (b.col[i] - a.col[i]) * t;
        }
        out
    }
}

/// 裁剪结果：最多两个三角形；`len` 为有效个数。
#[derive(Clone, Copy, Debug)]
pub struct ClippedTris {
    pub tris: [[ClipVtx; 3]; 2],
    pub len: usize,
}

impl Default for ClippedTris {
    fn default() -> Self {
        Self {
            tris: [[
                ClipVtx::with_pos([0.0; 4]),
                ClipVtx::with_pos([0.0; 4]),
                ClipVtx::with_pos([0.0; 4]),
            ]; 2],
            len: 0,
        }
    }
}

impl ClippedTris {
    pub fn iter(&self) -> impl Iterator<Item = &[ClipVtx; 3]> {
        self.tris[..self.len].iter()
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// 对三角形做 `w >= NEAR_EPS` 裁剪并扇形三角化。
///
/// * 三个顶点都在前 → 原三角形原样返回（不插值，保证像素级不漂移）；
/// * 一个/两个顶点在背后 → 裁出 3 或 4 个顶点的多边形，输出 1 或 2 个三角形；
/// * 全在背后 → `len == 0`。
pub fn clip_near(tri: [ClipVtx; 3]) -> ClippedTris {
    let inside = |v: &ClipVtx| v.pos[3] >= NEAR_EPS;
    let n_in = tri.iter().filter(|v| inside(v)).count();

    // 快速路径：整颗在前，逐位原样输出（避免无谓插值带来的浮点抖动）。
    if n_in == 3 {
        let mut out = ClippedTris::default();
        out.tris[0] = tri;
        out.len = 1;
        return out;
    }
    if n_in == 0 {
        return ClippedTris::default();
    }

    // Sutherland–Hodgman：按边遍历，保留"里→里"与"外→里"（含交点）。
    let mut poly: Vec<ClipVtx> = Vec::with_capacity(4);
    for i in 0..3 {
        let cur = tri[i];
        let nxt = tri[(i + 1) % 3];
        let (cur_in, nxt_in) = (inside(&cur), inside(&nxt));
        if cur_in {
            poly.push(cur);
        }
        if cur_in != nxt_in {
            // 交点在 w == NEAR_EPS 上：t = (eps - w_cur) / (w_nxt - w_cur)。
            let denom = nxt.pos[3] - cur.pos[3];
            let t = if denom.abs() < f32::MIN_POSITIVE {
                0.0
            } else {
                (NEAR_EPS - cur.pos[3]) / denom
            };
            let t = t.clamp(0.0, 1.0);
            let mut v = ClipVtx::lerp(&cur, &nxt, t);
            // 数值上把交点钉在平面上，避免 t 抖动导致再次被判到外面。
            v.pos[3] = NEAR_EPS;
            poly.push(v);
        }
    }

    let mut out = ClippedTris::default();
    if poly.len() < 3 {
        return out;
    }
    out.tris[0] = [poly[0], poly[1], poly[2]];
    out.len = 1;
    if poly.len() == 4 {
        out.tris[1] = [poly[0], poly[2], poly[3]];
        out.len = 2;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(x: f32, y: f32, z: f32, w: f32) -> ClipVtx {
        ClipVtx::with_pos([x, y, z, w])
    }

    /// 透视矩阵（与 becf_core 同口径：相机朝 -Z，近裁面 w = -z）。
    fn perspective(fov_y: f32, aspect: f32, near: f32, far: f32) -> [[f32; 4]; 4] {
        let f = 1.0 / (fov_y * 0.5).tan();
        let mut m = [[0.0f32; 4]; 4];
        m[0][0] = f / aspect;
        m[1][1] = f;
        m[2][2] = (far + near) / (near - far);
        m[2][3] = -1.0;
        m[3][2] = (2.0 * far * near) / (near - far);
        m
    }

    /// 列主序 view 矩阵（只用 yaw/平移，够本测试用）。
    fn view(eye: [f32; 3], yaw: f32) -> [[f32; 4]; 4] {
        let (s, c) = yaw.sin_cos();
        // forward = (sin yaw, 0, cos yaw)（becf 约定），right = (-cos yaw, 0, sin yaw)
        let f = [s, 0.0, c];
        let r = [-c, 0.0, s];
        let u = [0.0, 1.0, 0.0];
        [
            [r[0], u[0], -f[0], 0.0],
            [r[1], u[1], -f[1], 0.0],
            [r[2], u[2], -f[2], 0.0],
            [
                -(r[0] * eye[0] + r[1] * eye[1] + r[2] * eye[2]),
                -(u[0] * eye[0] + u[1] * eye[1] + u[2] * eye[2]),
                f[0] * eye[0] + f[1] * eye[1] + f[2] * eye[2],
                1.0,
            ],
        ]
    }

    fn mul(m: &[[f32; 4]; 4], v: [f32; 4]) -> [f32; 4] {
        let mut out = [0.0f32; 4];
        for (col, o) in out.iter_mut().enumerate() {
            *o = m[0][col] * v[0] + m[1][col] * v[1] + m[2][col] * v[2] + m[3][col] * v[3];
        }
        out
    }

    fn mul_mat(a: &[[f32; 4]; 4], b: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
        let mut r = [[0.0f32; 4]; 4];
        for c in 0..4 {
            for row in 0..4 {
                let mut s = 0.0;
                for k in 0..4 {
                    s += a[k][row] * b[c][k];
                }
                r[c][row] = s;
            }
        }
        r
    }

    fn clip_world(m: &[[f32; 4]; 4], p: [f32; 3]) -> ClipVtx {
        ClipVtx::with_pos(mul(m, [p[0], p[1], p[2], 1.0]))
    }

    #[test]
    fn all_inside_returns_same_triangle() {
        let tri = [v(0.0, 0.0, 0.5, 1.0), v(1.0, 0.0, 0.5, 1.0), v(0.0, 1.0, 0.5, 1.0)];
        let c = clip_near(tri);
        assert_eq!(c.len, 1);
        assert_eq!(c.tris[0], tri, "全在前的三角形必须逐位不变");
    }

    #[test]
    fn all_behind_is_dropped() {
        let tri = [v(0.0, 0.0, 0.5, -1.0), v(1.0, 0.0, 0.5, -2.0), v(0.0, 1.0, 0.5, -3.0)];
        let c = clip_near(tri);
        assert!(c.is_empty(), "整颗在相机背后应当丢弃");
    }

    #[test]
    fn one_vertex_behind_yields_two_triangles() {
        // 一个顶点在背后 → 多边形是"2 个内部顶点 + 2 个交点"= 4 顶点 → 扇形 2 个三角形。
        let tri = [v(0.0, 0.0, 0.0, 1.0), v(1.0, 0.0, 0.0, 1.0), v(0.0, 1.0, 0.0, -1.0)];
        let c = clip_near(tri);
        assert_eq!(c.len, 2, "一个顶点在背后：裁成 2 个三角形（4 顶点扇形）");
        for t in c.iter() {
            for p in t {
                assert!(p.pos[3] >= NEAR_EPS - 1e-9, "输出顶点必须 w>=eps: {:?}", p.pos);
            }
        }
    }

    #[test]
    fn two_vertices_behind_yields_one_triangle() {
        // 两个顶点在背后 → 多边形是"1 个内部顶点 + 2 个交点"= 3 顶点 → 1 个三角形。
        let tri = [v(0.0, 0.0, 0.0, 1.0), v(1.0, 0.0, 0.0, -1.0), v(0.0, 1.0, 0.0, -1.0)];
        let c = clip_near(tri);
        assert_eq!(c.len, 1, "两个顶点在背后：裁成 1 个三角形");
        for t in c.iter() {
            for p in t {
                assert!(p.pos[3] >= NEAR_EPS - 1e-9);
            }
        }
    }

    #[test]
    fn uv_and_color_are_interpolated_at_the_plane() {
        // a 在前 (w=1, uv=0)，b 在背后 (w=-1, uv=1)：交点应在 w=eps、uv≈0.5。
        let mut a = v(0.0, 0.0, 0.0, 1.0);
        a.uv = [0.0, 0.0];
        a.col = [0.0, 0.0, 0.0, 255.0];
        let mut b = v(1.0, 0.0, 0.0, -1.0);
        b.uv = [1.0, 1.0];
        b.col = [255.0, 255.0, 255.0, 255.0];
        let c0 = v(0.0, 1.0, 0.0, 1.0);
        let out = clip_near([a, b, c0]);
        assert_eq!(out.len, 2, "一前一后两个顶点 → 4 顶点扇形裁成 2 个三角形");
        let hit = out
            .iter()
            .flatten()
            .find(|p| (p.pos[3] - NEAR_EPS).abs() < 1e-6)
            .expect("应有交点顶点落在 w=eps");
        assert!((hit.uv[0] - 0.5).abs() < 1e-3, "u 应插值到 0.5：{}", hit.uv[0]);
        assert!((hit.col[0] - 127.5).abs() < 1.0, "颜色应插值：{}", hit.col[0]);
    }

    /// 复现枪战现场：20×20 地面（2 个大三角），相机站在地面上方 1.6m 处平视，
    /// 部分顶点落在近平面之后 —— 未裁剪时整块地面消失。
    #[test]
    fn big_ground_plane_survives_when_camera_stands_on_it() {
        let mvp = mul_mat(
            &perspective(70f32.to_radians(), 16.0 / 9.0, 0.1, 200.0),
            &view([0.0, 0.1, 0.0], std::f32::consts::PI),
        );
        // 20×20 地面以原点为中心，y=0。
        let quad = [
            [-10.0f32, 0.0, -10.0],
            [10.0, 0.0, -10.0],
            [10.0, 0.0, 10.0],
            [-10.0, 0.0, 10.0],
        ];
        let tri_a = [
            clip_world(&mvp, quad[0]),
            clip_world(&mvp, quad[1]),
            clip_world(&mvp, quad[2]),
        ];
        let tri_b = [
            clip_world(&mvp, quad[0]),
            clip_world(&mvp, quad[2]),
            clip_world(&mvp, quad[3]),
        ];
        // 相机贴近地面：一定有顶点 w<0（在近平面之后）。
        let behind = tri_a.iter().chain(tri_b.iter()).filter(|p| p.pos[3] < 0.0).count();
        assert!(behind > 0, "测试前提：贴地相机下必有顶点落在近平面之后");

        let ca = clip_near(tri_a);
        let cb = clip_near(tri_b);
        let total = ca.len + cb.len;
        assert!(total >= 1, "地面不能整块丢：裁剪后至少要有 1 个三角形");
        // 且裁剪后至少有一个顶点投影在屏幕内（否则就是"没消失但全出屏"，另说）。
        let in_screen = |t: &[ClipVtx; 3]| {
            t.iter().any(|p| {
                let iw = 1.0 / p.pos[3];
                let x = p.pos[0] * iw;
                let y = p.pos[1] * iw;
                x.abs() <= 1.5 && y.abs() <= 1.5
            })
        };
        assert!(
            ca.iter().any(in_screen) || cb.iter().any(in_screen),
            "裁剪后的地面三角形应至少有一部分落在屏幕范围内"
        );
    }

    /// 极端：相机精确站在平面内（顶点 w 跨 0 两侧）时也不能整块丢。
    #[test]
    fn camera_inside_the_plane_keeps_coverage() {
        let mvp = mul_mat(
            &perspective(70f32.to_radians(), 1.0, 0.1, 100.0),
            &view([0.0, 0.0, 0.0], std::f32::consts::PI),
        );
        let tri = [
            clip_world(&mvp, [-5.0, 0.0, -5.0]),
            clip_world(&mvp, [5.0, 0.0, -5.0]),
            clip_world(&mvp, [0.0, 0.0, 5.0]),
        ];
        let c = clip_near(tri);
        assert!(!c.is_empty(), "相机位于平面内时仍必须有可见覆盖");
        for t in c.iter() {
            for p in t {
                assert!(p.pos[3] >= NEAR_EPS - 1e-9);
            }
        }
    }
}
