//! 屏幕 ↔ 世界坐标的双向换算：`world_to_screen` / `screen_to_world` 的**唯一实现**。
//!
//! 为什么单开一个模块而不是塞进 `script_host`：
//! * 投影口径必须与**画面**一致 —— 唯一权威是渲染时真正喂给 GPU 的那张 MVP
//!   （`EditorRender::draw_with_projection` 里算出来、已经烘入 `viewport_matrix`
//!   的那张，含 letterbox 偏移）。所以渲染端每帧 [`publish`] 一次快照，宿主函数
//!   只读快照，绝不另拼一套矩阵（另拼必然与大黑边/不等比视口漂移）。
//! * 2D 与 3D 共用同一条路径：`dim=2` 时 MVP 是正交，反算时取对 z 不敏感的那条；
//!   `dim=3` 时按"近裁面 → 远裁面"取射线再按 `depth` 插值。
//!
//! 没布景（还没渲染过一帧 / 无相机）时快照为空，两个方向都返回全 0 —— 与
//! `world_to_screen` 的 `visible=0` 同义，**不伪造**一个看起来合理的坐标。

use becf_core::math::{Mat4, Rect};
use std::sync::Mutex;

/// 一帧的视图快照：渲染端发布，脚本端只读。
#[derive(Clone, Copy, Debug)]
pub struct ViewSnapshot {
    /// 已烘入 viewport 变换的 MVP（像素口径，见 `editor_render::viewport_matrix`）。
    pub mvp: Mat4,
    /// 真实视口矩形（编辑器里是中心视口，可能远小于窗口；打包后通常=整窗）。
    pub vp: Rect,
    pub fb_w: f32,
    pub fb_h: f32,
    /// 2 = 2D 正交，3 = 3D 透视。
    pub dim: u8,
    pub near: f32,
    pub far: f32,
}

impl ViewSnapshot {
    pub fn new(mvp: Mat4, vp: Rect, fb_w: f32, fb_h: f32, dim: u8, near: f32, far: f32) -> Self {
        Self {
            mvp,
            vp,
            fb_w,
            fb_h,
            dim,
            near,
            far,
        }
    }

    /// 视口宽高比（`vp` 非法时退化 1）。
    pub fn aspect(&self) -> f32 {
        if self.vp.h.abs() > 1e-6 {
            self.vp.w / self.vp.h
        } else {
            1.0
        }
    }
}

static CURRENT: Mutex<Option<ViewSnapshot>> = Mutex::new(None);

/// 测试互斥：快照是**进程级**状态，多个用例并行 publish/clear 会互相踩。
/// 所有碰快照的用例都先拿这把锁（生产路径不需要）。
#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

/// 渲染端每帧发布一次（后写的覆盖前面的：只有"最后一帧真正画出去的那套矩阵"有意义）。
pub fn publish(mvp: Mat4, vp: Rect, fb_w: f32, fb_h: f32, dim: u8, near: f32, far: f32) {
    if let Ok(mut g) = CURRENT.lock() {
        *g = Some(ViewSnapshot::new(mvp, vp, fb_w, fb_h, dim, near, far));
    }
}

/// 取当前快照（None = 还没渲染过 / 无相机）。
pub fn current() -> Option<ViewSnapshot> {
    CURRENT.lock().ok().and_then(|g| *g)
}

/// 清空快照（测试用；生产路径不需要）。
pub fn clear() {
    if let Ok(mut g) = CURRENT.lock() {
        *g = None;
    }
}

/// 世界点 → `(clip.x, clip.y, clip.z, clip.w)`。
fn clip_of(mvp: &Mat4, p: [f32; 3]) -> [f32; 4] {
    let m = &mvp.m;
    [
        m[0][0] * p[0] + m[1][0] * p[1] + m[2][0] * p[2] + m[3][0],
        m[0][1] * p[0] + m[1][1] * p[1] + m[2][1] * p[2] + m[3][1],
        m[0][2] * p[0] + m[1][2] * p[1] + m[2][2] * p[2] + m[3][2],
        m[0][3] * p[0] + m[1][3] * p[1] + m[2][3] * p[2] + m[3][3],
    ]
}

/// 世界 → 屏幕：`[sx, sy, visible]`（像素；visible=1 在裁剪体内）。
///
/// 与 `EditorRender::screen_of` 同口径：屏幕 y 轴向下。`visible` 要求 `w>0`
/// 且 `x/y/z` 的 NDC 都在 `[-1,1]`（即在视锥内），与 2D/3D 无关。
pub fn world_to_screen(v: &ViewSnapshot, p: [f32; 3]) -> [f64; 3] {
    let c = clip_of(&v.mvp, p);
    if c[3] <= 1e-6 {
        return [0.0, 0.0, 0.0];
    }
    let iw = 1.0 / c[3];
    let ndc = [c[0] * iw, c[1] * iw, c[2] * iw];
    // MVP 已烘入 viewport：`(ndc*0.5+0.5)*W` 直接落到 `vp` 内部（含 letterbox 偏移）。
    let sx = (ndc[0] * 0.5 + 0.5) * v.fb_w;
    let sy = (1.0 - (ndc[1] * 0.5 + 0.5)) * v.fb_h;
    let inside = ndc
        .iter()
        .all(|n| n.is_finite() && *n >= -1.0 && *n <= 1.0);
    [sx as f64, sy as f64, if inside { 1.0 } else { 0.0 }]
}

/// 屏幕 → 世界：`[wx, wy, wz]`。
///
/// * 2D（`dim=2`，正交）：xy 与 z 无关，直接反算到 `z=0` 平面上的对应点；
///   返回 `[wx, wy, 0]`。
/// * 3D（`dim=3`，透视）：沿该像素的视线射线取 `depth` 处；`depth` 缺省 =
///   **相机近平面**（等价于贴着近裁面的那个点）。`depth` 超出 `[near, far]` 会被
///   夹到区间内，不返回"相机背后的点"。
/// * 没有快照 / 矩阵不可逆 → 返回 `[0,0,0]`（调用方按 `world_to_screen` 的
///   `visible=0` 对称理解）。
pub fn screen_to_world(v: &ViewSnapshot, sx: f32, sy: f32, depth: Option<f32>) -> [f64; 3] {
    if v.fb_w <= 1.0 || v.fb_h <= 1.0 {
        return [0.0; 3];
    }
    // 像素 → NDC。**注意口径**：快照里的 MVP 已经烘入 `viewport_matrix`，
    // 它把 NDC 直接映射到**视口矩形**；反算时用的是同一张矩阵，所以这里必须用
    // 整帧缓冲的归一化坐标（`sx/W*2-1`），而不是视口内的归一化坐标 —— 后者等于
    // 把 letterbox 偏移又算了一遍（实测会让 2D 往返误差 20+ px）。
    let ndc_x = (sx / v.fb_w) * 2.0 - 1.0;
    let ndc_y = 1.0 - (sy / v.fb_h) * 2.0;
    let Some(inv) = invert(&v.mvp) else {
        return [0.0; 3];
    };
    let unproject = |nx: f32, ny: f32, nz: f32| -> Option<[f32; 3]> {
        let m = &inv.m;
        let x = m[0][0] * nx + m[1][0] * ny + m[2][0] * nz + m[3][0];
        let y = m[0][1] * nx + m[1][1] * ny + m[2][1] * nz + m[3][1];
        let z = m[0][2] * nx + m[1][2] * ny + m[2][2] * nz + m[3][2];
        let w = m[0][3] * nx + m[1][3] * ny + m[2][3] * nz + m[3][3];
        if w.abs() < 1e-9 {
            return None;
        }
        Some([x / w, y / w, z / w])
    };

    if v.dim != 3 {
        // 正交：z 取 0（中点）不影响 xy 解 —— 正交矩阵的 xy 行没有 z 分量。
        return match unproject(ndc_x, ndc_y, 0.0) {
            Some(p) => [p[0] as f64, p[1] as f64, 0.0],
            None => [0.0; 3],
        };
    }

    let (Some(pn), Some(pf)) = (
        unproject(ndc_x, ndc_y, -1.0),
        unproject(ndc_x, ndc_y, 1.0),
    ) else {
        return [0.0; 3];
    };
    let dir = [pf[0] - pn[0], pf[1] - pn[1], pf[2] - pn[2]];
    let span = (v.far - v.near).abs().max(1e-6);
    let depth = depth.unwrap_or(v.near).clamp(v.near.min(v.far), v.near.max(v.far));
    let t = ((depth - v.near) / span).clamp(0.0, 1.0);
    [
        (pn[0] + dir[0] * t) as f64,
        (pn[1] + dir[1] * t) as f64,
        (pn[2] + dir[2] * t) as f64,
    ]
}

/// 用**当前快照**做世界→屏幕（宿主函数用；无快照 = 全 0）。
pub fn world_to_screen_current(p: [f32; 3]) -> [f64; 3] {
    match current() {
        Some(v) => world_to_screen(&v, p),
        None => [0.0; 3],
    }
}

/// 用**当前快照**做屏幕→世界（宿主函数用；无快照 = 全 0）。
pub fn screen_to_world_current(sx: f32, sy: f32, depth: Option<f32>) -> [f64; 3] {
    match current() {
        Some(v) => screen_to_world(&v, sx, sy, depth),
        None => [0.0; 3],
    }
}

/// 4×4 求逆（高斯—约当，列主序；奇异返回 None）。
///
/// 自己实现而不是改 `becf-core`：`Mat4` 是渲染热路径上的公共类型，加一个
/// 不会用到的求逆会让所有 crate 重新编译，而这里只需要"够准"（f64 累加）。
fn invert(m: &Mat4) -> Option<Mat4> {
    // 展成行主序的 f64 增广矩阵，避免在列主序上纠结下标。
    let mut a = [[0.0f64; 8]; 4];
    for r in 0..4 {
        for c in 0..4 {
            a[r][c] = m.m[c][r] as f64;
        }
        a[r][4 + r] = 1.0;
    }
    for col in 0..4 {
        // 部分主元：取绝对值最大的行，避免近正交矩阵的数值塌陷。
        let mut piv = col;
        for r in col + 1..4 {
            if a[r][col].abs() > a[piv][col].abs() {
                piv = r;
            }
        }
        if a[piv][col].abs() < 1e-12 {
            return None;
        }
        if piv != col {
            a.swap(piv, col);
        }
        let d = a[col][col];
        for c in 0..8 {
            a[col][c] /= d;
        }
        for r in 0..4 {
            if r == col {
                continue;
            }
            let f = a[r][col];
            if f == 0.0 {
                continue;
            }
            for c in 0..8 {
                a[r][c] -= f * a[col][c];
            }
        }
    }
    let mut out = Mat4::identity();
    for r in 0..4 {
        for c in 0..4 {
            out.m[c][r] = a[r][4 + c] as f32;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use becf_core::math::Vec3;
    use std::f32::consts::FRAC_PI_3;

    /// 2D：正交 + 正对 z 轴（2D 场景主相机就是这套：eye=(x,y,-10) 朝 +Z）。
    fn view_2d(cam: [f32; 3], half_h: f32, vp: Rect, fb: (f32, f32)) -> ViewSnapshot {
        let proj = Mat4::orthographic(half_h * (vp.w / vp.h), half_h, 0.05, 12000.0);
        let view = Mat4::look_at(
            Vec3::new(cam[0], cam[1], cam[2]),
            Vec3::new(cam[0], cam[1], cam[2] + 1.0),
            Vec3::new(0.0, 1.0, 0.0),
        );
        let mut mvp = proj.mul(&view);
        crate::editor_render::viewport_matrix(&mut mvp, vp, fb.0, fb.1);
        ViewSnapshot::new(mvp, vp, fb.0, fb.1, 2, 0.05, 12000.0)
    }

    /// 3D：透视，eye 在 +Z 上看向原点。
    fn view_3d(eye: [f32; 3], target: [f32; 3], vp: Rect, fb: (f32, f32)) -> ViewSnapshot {
        let proj = Mat4::perspective(FRAC_PI_3, vp.w / vp.h, 0.1, 1000.0);
        let view = Mat4::look_at(
            Vec3::new(eye[0], eye[1], eye[2]),
            Vec3::new(target[0], target[1], target[2]),
            Vec3::new(0.0, 1.0, 0.0),
        );
        let mut mvp = proj.mul(&view);
        crate::editor_render::viewport_matrix(&mut mvp, vp, fb.0, fb.1);
        ViewSnapshot::new(mvp, vp, fb.0, fb.1, 3, 0.1, 1000.0)
    }

    #[test]
    fn world_to_screen_matches_center_for_2d() {
        let vp = Rect::new(0.0, 0.0, 800.0, 600.0);
        let v = view_2d([100.0, 50.0, -10.0], 12.0, vp, (800.0, 600.0));
        let c = world_to_screen(&v, [100.0, 50.0, 0.0]);
        assert!((c[0] - 400.0).abs() < 0.5, "相机正前方应落在视口中心：{c:?}");
        assert!((c[1] - 300.0).abs() < 0.5, "相机正前方应落在视口中心：{c:?}");
        assert_eq!(c[2], 1.0);

        // 世界 +1 单位 → 屏幕 +半高的一半（half_h=12 → 12 单位铺满 300 px）。
        let up = world_to_screen(&v, [100.0, 51.0, 0.0]);
        assert!((up[1] - (300.0 - 300.0 / 12.0)).abs() < 0.5, "y 向上应是屏幕 y 变小：{up:?}");
    }

    #[test]
    fn screen_to_world_roundtrip_2d_ortho() {
        let vp = Rect::new(40.0, 70.0, 1180.0, 800.0);
        let v = view_2d([118.5, 90.5, -10.0], 12.0, vp, (1600.0, 900.0));
        for (sx, sy) in [
            (vp.x + 12.0, vp.y + 8.0),
            (vp.x + vp.w * 0.5, vp.y + vp.h * 0.5),
            (vp.x + vp.w - 3.0, vp.y + vp.h - 5.0),
        ] {
            let w = screen_to_world(&v, sx, sy, None);
            let back = world_to_screen(&v, [w[0] as f32, w[1] as f32, 0.0]);
            assert!(
                (back[0] - sx as f64).abs() <= 0.5 && (back[1] - sy as f64).abs() <= 0.5,
                "2D 往返超差：in=({sx},{sy}) w={w:?} back={back:?}"
            );
            assert_eq!(w[2], 0.0, "2D 必须返回 z=0");
        }
    }

    #[test]
    fn screen_to_world_roundtrip_3d_perspective() {
        let vp = Rect::new(0.0, 0.0, 1280.0, 720.0);
        let v = view_3d([0.0, 2.0, 8.0], [0.0, 1.0, 0.0], vp, (1280.0, 720.0));
        for p in [[0.0f32, 1.0, 0.0], [1.5, 0.5, -2.0], [-3.0, 3.0, 1.0]] {
            let s = world_to_screen(&v, p);
            assert_eq!(s[2], 1.0, "点应在视锥内：{p:?} → {s:?}");
            // 用该点的真实深度反算，才回到同一个世界点。
            let depth = dist(
                [0.0, 2.0, 8.0],
                p,
            );
            let w = screen_to_world(&v, s[0] as f32, s[1] as f32, Some(depth));
            let back = world_to_screen(&v, [w[0] as f32, w[1] as f32, w[2] as f32]);
            assert!(
                (back[0] - s[0]).abs() <= 0.5 && (back[1] - s[1]).abs() <= 0.5,
                "3D 往返超差：p={p:?} s={s:?} w={w:?} back={back:?}"
            );
        }
    }

    fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
        ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    }

    #[test]
    fn screen_to_world_defaults_to_near_plane() {
        let vp = Rect::new(0.0, 0.0, 800.0, 600.0);
        let v = view_3d([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], vp, (800.0, 600.0));
        let near_pt = screen_to_world(&v, 400.0, 300.0, None);
        // 正前方 + 近裁面 0.1 → (0,0, 5-0.1)
        assert!((near_pt[0]).abs() < 0.05, "{near_pt:?}");
        assert!((near_pt[1]).abs() < 0.05, "{near_pt:?}");
        assert!((near_pt[2] - 4.9).abs() < 0.05, "缺省 depth 应取近平面：{near_pt:?}");
    }

    #[test]
    fn letterbox_uses_viewport_rect_not_window() {
        // 窗口 1600×900，视口只占中间一块（宽高比与窗口不同）：
        // 视口中心 → 世界相机中心；视口左右边缘 → ±half_w；窗口边缘（letterbox 黑边）
        // → 已经跑出可视半宽。若按窗口矩形换算，视口边缘就会被算成更小的偏移。
        let vp = Rect::new(410.0, 50.0, 780.0, 800.0);
        let v = view_2d([0.0, 0.0, -10.0], 12.0, vp, (1600.0, 900.0));
        let half_w = 12.0 * (vp.w / vp.h);

        let center = screen_to_world(&v, vp.x + vp.w * 0.5, vp.y + vp.h * 0.5, None);
        assert!(
            center[0].abs() < 0.5 && center[1].abs() < 0.5,
            "视口中心=相机中心：{center:?}"
        );

        // 视口左右边缘 = ±half_w（x 的正负取决于相机朝向，这里只校验量级）。
        let left = screen_to_world(&v, vp.x, vp.y + vp.h * 0.5, None);
        let right = screen_to_world(&v, vp.x + vp.w, vp.y + vp.h * 0.5, None);
        assert!(
            (left[0].abs() as f32 - half_w).abs() < 0.5,
            "视口左边缘应在 ±half_w={half_w}：{left:?}"
        );
        assert!(
            (right[0].abs() as f32 - half_w).abs() < 0.5,
            "视口右边缘应在 ±half_w={half_w}：{right:?}"
        );

        // 窗口左边缘落在 letterbox 黑边里 → 世界坐标已超出可视半宽 1 单位以上。
        let band = screen_to_world(&v, 0.0, vp.y + vp.h * 0.5, None);
        assert!(
            band[0].abs() as f32 > half_w + 1.0,
            "窗口边缘应落在视口之外（否则就是按窗口矩形换算了）：{band:?}"
        );

        // 上下同理：视口下边缘 = ±half_h。
        let bottom = screen_to_world(&v, vp.x + vp.w * 0.5, vp.y + vp.h, None);
        assert!(
            (bottom[1].abs() as f32 - 12.0).abs() < 0.5,
            "视口下边缘应解析到 ±half_h：{bottom:?}"
        );
    }

    #[test]
    fn no_snapshot_returns_zeros() {
        let _g = TEST_LOCK.lock().unwrap();
        clear();
        assert_eq!(world_to_screen_current([1.0, 2.0, 3.0]), [0.0, 0.0, 0.0]);
        assert_eq!(screen_to_world_current(10.0, 20.0, None), [0.0, 0.0, 0.0]);
    }

    #[test]
    fn behind_camera_is_not_visible() {
        let vp = Rect::new(0.0, 0.0, 800.0, 600.0);
        // 相机在 (0,0,5) 看向原点：z=6 的点在相机背后。
        let v = view_3d([0.0, 0.0, 5.0], [0.0, 0.0, 0.0], vp, (800.0, 600.0));
        let s = world_to_screen(&v, [0.0, 0.0, 6.0]);
        assert_eq!(s[2], 0.0, "相机背后的点 visible 必须是 0：{s:?}");
    }

    /// 编辑器拾取验收（2026-12-15 收窄）：像素 → 世界 → 像素 **往返 ≤0.5 px**，
    /// 覆盖 1280×720 / 1920×1080 两种窗口，以及 4:3 视口落在 1920×1080 里的
    /// letterbox 情况；2D 正交与 3D 透视各扫 9×9 像素网格。
    ///
    /// 编辑器拖碰撞体手柄走的就是这一条（`projection::current()` 同一快照），
    /// 所以这条用例同时是"拖 10 px 偏 2 px"那类问题的守门人。
    #[test]
    fn editor_pick_roundtrip_across_windows_and_letterbox() {
        let cases: [(f32, f32, Rect); 3] = [
            (1280.0, 720.0, Rect::new(0.0, 0.0, 1280.0, 720.0)),
            (1920.0, 1080.0, Rect::new(0.0, 0.0, 1920.0, 1080.0)),
            // 4:3 视口（1440×1080）居中落在 1920×1080 里 → 左右各 240 px 黑边。
            (1920.0, 1080.0, Rect::new(240.0, 0.0, 1440.0, 1080.0)),
        ];
        for (w, h, vp) in cases {
            let v2 = view_2d([3.5, -1.5, -10.0], 8.0, vp, (w, h));
            let v3 = view_3d([0.0, 2.0, 8.0], [0.0, 1.0, 0.0], vp, (w, h));
            let mut worst2 = 0.0f64;
            let mut worst3 = 0.0f64;
            for i in 0..9 {
                for j in 0..9 {
                    let sx = vp.x + vp.w * (i as f32 + 0.5) / 9.0;
                    let sy = vp.y + vp.h * (j as f32 + 0.5) / 9.0;

                    let w2 = screen_to_world(&v2, sx, sy, None);
                    let b2 = world_to_screen(&v2, [w2[0] as f32, w2[1] as f32, 0.0]);
                    let e2 = (b2[0] - sx as f64).abs().max((b2[1] - sy as f64).abs());
                    worst2 = worst2.max(e2);

                    // 3D：该像素在近裁面上的点，应当回到同一像素。
                    let w3 = screen_to_world(&v3, sx, sy, None);
                    let b3 = world_to_screen(&v3, [w3[0] as f32, w3[1] as f32, w3[2] as f32]);
                    let e3 = (b3[0] - sx as f64).abs().max((b3[1] - sy as f64).abs());
                    worst3 = worst3.max(e3);

                    assert!(
                        e2 <= 0.5,
                        "2D 往返超差 {e2:.3} px（窗口 {w}×{h}，vp={vp:?}，像素 ({sx},{sy})）"
                    );
                    assert!(
                        e3 <= 0.5,
                        "3D 往返超差 {e3:.3} px（窗口 {w}×{h}，vp={vp:?}，像素 ({sx},{sy})）"
                    );
                }
            }
            println!(
                "[pick-roundtrip] 窗口 {w}x{h} vp=({}, {}, {}, {}) → 2D 最大误差 {worst2:.4} px / 3D 最大误差 {worst3:.4} px（9x9=81 像素网格）",
                vp.x, vp.y, vp.w, vp.h
            );
            assert!(worst2 <= 0.5 && worst3 <= 0.5);
        }
    }
}
