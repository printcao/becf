//! becf 基础数学：向量、矩阵、矩形、随机数。

use std::ops::{Add, AddAssign, Mul, Neg, Sub, SubAssign};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec2 {
    pub x: f32,
    pub y: f32,
}

impl Vec2 {
    pub const ZERO: Vec2 = Vec2 { x: 0.0, y: 0.0 };
    pub const ONE: Vec2 = Vec2 { x: 1.0, y: 1.0 };

    pub const fn new(x: f32, y: f32) -> Self {
        Vec2 { x, y }
    }
    pub fn splat(v: f32) -> Self {
        Vec2 { x: v, y: v }
    }
    pub fn dot(self, o: Vec2) -> f32 {
        self.x * o.x + self.y * o.y
    }
    pub fn len(self) -> f32 {
        self.dot(self).sqrt()
    }
    pub fn normalized(self) -> Vec2 {
        let l = self.len();
        if l > 1e-6 {
            Vec2::new(self.x / l, self.y / l)
        } else {
            Vec2::ZERO
        }
    }
    pub fn rotate(self, rad: f32) -> Vec2 {
        let (s, c) = rad.sin_cos();
        Vec2::new(self.x * c - self.y * s, self.x * s + self.y * c)
    }
    pub fn perp(self) -> Vec2 {
        Vec2::new(-self.y, self.x)
    }
    pub fn lerp(self, o: Vec2, t: f32) -> Vec2 {
        Vec2::new(self.x + (o.x - self.x) * t, self.y + (o.y - self.y) * t)
    }
    pub fn length_sq(self) -> f32 {
        self.dot(self)
    }
}

impl Add for Vec2 {
    type Output = Vec2;
    fn add(self, o: Vec2) -> Vec2 {
        Vec2::new(self.x + o.x, self.y + o.y)
    }
}
impl Sub for Vec2 {
    type Output = Vec2;
    fn sub(self, o: Vec2) -> Vec2 {
        Vec2::new(self.x - o.x, self.y - o.y)
    }
}
impl Mul<f32> for Vec2 {
    type Output = Vec2;
    fn mul(self, s: f32) -> Vec2 {
        Vec2::new(self.x * s, self.y * s)
    }
}
impl Neg for Vec2 {
    type Output = Vec2;
    fn neg(self) -> Vec2 {
        Vec2::new(-self.x, -self.y)
    }
}
impl AddAssign for Vec2 {
    fn add_assign(&mut self, o: Vec2) {
        self.x += o.x;
        self.y += o.y;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl Vec3 {
    pub const ZERO: Vec3 = Vec3 { x: 0.0, y: 0.0, z: 0.0 };
    pub const ONE: Vec3 = Vec3 { x: 1.0, y: 1.0, z: 1.0 };
    pub const UP: Vec3 = Vec3 { x: 0.0, y: 1.0, z: 0.0 };

    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Vec3 { x, y, z }
    }
    pub fn splat(v: f32) -> Self {
        Vec3::new(v, v, v)
    }
    pub fn dot(self, o: Vec3) -> f32 {
        self.x * o.x + self.y * o.y + self.z * o.z
    }
    pub fn cross(self, o: Vec3) -> Vec3 {
        Vec3::new(
            self.y * o.z - self.z * o.y,
            self.z * o.x - self.x * o.z,
            self.x * o.y - self.y * o.x,
        )
    }
    pub fn len(self) -> f32 {
        self.dot(self).sqrt()
    }
    pub fn normalized(self) -> Vec3 {
        let l = self.len();
        if l > 1e-6 {
            Vec3::new(self.x / l, self.y / l, self.z / l)
        } else {
            Vec3::ZERO
        }
    }
    pub fn lerp(self, o: Vec3, t: f32) -> Vec3 {
        Vec3::new(
            self.x + (o.x - self.x) * t,
            self.y + (o.y - self.y) * t,
            self.z + (o.z - self.z) * t,
        )
    }
    pub fn xy(self) -> Vec2 {
        Vec2::new(self.x, self.y)
    }
}

impl Add for Vec3 {
    type Output = Vec3;
    fn add(self, o: Vec3) -> Vec3 {
        Vec3::new(self.x + o.x, self.y + o.y, self.z + o.z)
    }
}
impl Sub for Vec3 {
    type Output = Vec3;
    fn sub(self, o: Vec3) -> Vec3 {
        Vec3::new(self.x - o.x, self.y - o.y, self.z - o.z)
    }
}
impl Mul<f32> for Vec3 {
    type Output = Vec3;
    fn mul(self, s: f32) -> Vec3 {
        Vec3::new(self.x * s, self.y * s, self.z * s)
    }
}
impl Neg for Vec3 {
    type Output = Vec3;
    fn neg(self) -> Vec3 {
        Vec3::new(-self.x, -self.y, -self.z)
    }
}
// 编辑器相机的累加式写法（`v += dv` 速度积分）需要复合赋值；Vec2 早就有，Vec3 补齐。
impl AddAssign for Vec3 {
    fn add_assign(&mut self, o: Vec3) {
        self.x += o.x;
        self.y += o.y;
        self.z += o.z;
    }
}
impl SubAssign for Vec3 {
    fn sub_assign(&mut self, o: Vec3) {
        self.x -= o.x;
        self.y -= o.y;
        self.z -= o.z;
    }
}

/// 列主序 4x4 矩阵，右手坐标系，深度范围 [-1, 1]。
#[derive(Clone, Copy, Debug)]
pub struct Mat4 {
    pub m: [[f32; 4]; 4],
}

impl Default for Mat4 {
    fn default() -> Self {
        Mat4::identity()
    }
}

impl Mat4 {
    pub const fn identity() -> Self {
        Mat4 {
            m: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
        }
    }

    pub fn translation(t: Vec3) -> Self {
        let mut r = Mat4::identity();
        r.m[3][0] = t.x;
        r.m[3][1] = t.y;
        r.m[3][2] = t.z;
        r
    }

    pub fn scale(s: Vec3) -> Self {
        let mut r = Mat4::identity();
        r.m[0][0] = s.x;
        r.m[1][1] = s.y;
        r.m[2][2] = s.z;
        r
    }

    pub fn rotation_y(rad: f32) -> Self {
        let (s, c) = rad.sin_cos();
        let mut r = Mat4::identity();
        r.m[0][0] = c;
        r.m[0][2] = s;
        r.m[2][0] = -s;
        r.m[2][2] = c;
        r
    }

    pub fn rotation_x(rad: f32) -> Self {
        let (s, c) = rad.sin_cos();
        let mut r = Mat4::identity();
        r.m[1][1] = c;
        r.m[1][2] = s;
        r.m[2][1] = -s;
        r.m[2][2] = c;
        r
    }

    pub fn mul(&self, o: &Mat4) -> Mat4 {
        let mut r = [[0.0f32; 4]; 4];
        for c in 0..4 {
            for row in 0..4 {
                let mut sum = 0.0;
                for k in 0..4 {
                    sum += self.m[k][row] * o.m[c][k];
                }
                r[c][row] = sum;
            }
        }
        Mat4 { m: r }
    }

    pub fn transform_point(&self, p: Vec3) -> Vec3 {
        let x = self.m[0][0] * p.x + self.m[1][0] * p.y + self.m[2][0] * p.z + self.m[3][0];
        let y = self.m[0][1] * p.x + self.m[1][1] * p.y + self.m[2][1] * p.z + self.m[3][1];
        let z = self.m[0][2] * p.x + self.m[1][2] * p.y + self.m[2][2] * p.z + self.m[3][2];
        let w = self.m[0][3] * p.x + self.m[1][3] * p.y + self.m[2][3] * p.z + self.m[3][3];
        if w.abs() > 1e-6 {
            Vec3::new(x / w, y / w, z / w)
        } else {
            Vec3::ZERO
        }
    }

    /// 只做线性部分（3×3）变换并归一化：法线用这个，避免平移分量污染方向。
    pub fn transform_normal(&self, n: Vec3) -> Vec3 {
        let x = self.m[0][0] * n.x + self.m[1][0] * n.y + self.m[2][0] * n.z;
        let y = self.m[0][1] * n.x + self.m[1][1] * n.y + self.m[2][1] * n.z;
        let z = self.m[0][2] * n.x + self.m[1][2] * n.y + self.m[2][2] * n.z;
        Vec3::new(x, y, z).normalized()
    }

    /// 透视投影。fov_y 为弧度，aspect = w/h。
    pub fn perspective(fov_y: f32, aspect: f32, near: f32, far: f32) -> Self {
        let f = 1.0 / (fov_y * 0.5).tan();
        let mut r = [[0.0f32; 4]; 4];
        r[0][0] = f / aspect;
        r[1][1] = f;
        r[2][2] = (far + near) / (near - far);
        r[2][3] = -1.0;
        r[3][2] = (2.0 * far * near) / (near - far);
        Mat4 { m: r }
    }

    /// 正交投影（2D 相机）。`half_w/half_h` 为可见半宽/半高（世界单位），
    /// `near/far` 为沿视线方向的深度范围（相机朝 -Z；允许负 near）。
    ///
    /// 与 [`Self::perspective`] 同口径：近裁面映射到 `-1`、远裁面映射到 `+1`，
    /// `w=1`。引擎深度比较是“越大越近”（`GL_GREATER`，深度初值 0），因此位于
    /// `z=0` 的平面会与初值相等而**测不过深度**；2D 精灵应沿视线方向轻微前移
    /// （见 `becf_engine::sprite2d`），不要靠本函数去补偿。
    pub fn orthographic(half_w: f32, half_h: f32, near: f32, far: f32) -> Self {
        let hw = if half_w.abs() < 1e-6 { 1.0 } else { half_w };
        let hh = if half_h.abs() < 1e-6 { 1.0 } else { half_h };
        let (n, f) = if (far - near).abs() < 1e-6 {
            (near, near + 1.0)
        } else {
            (near, far)
        };
        let mut r = [[0.0f32; 4]; 4];
        r[0][0] = 1.0 / hw;
        r[1][1] = 1.0 / hh;
        // 与 [`Self::perspective`] 严格同口径：近裁面 → -1，远裁面 → +1（相机朝 -Z）。
        // 反号写成 `-2/(f-n)` / `-(f+n)/(f-n)`：若写成 `+`，近裁面会变 +1，
        // 与透视相机/深度初值口径相反，2D 场景会被深度测试整块剔掉。
        r[2][2] = -2.0 / (f - n);
        r[3][2] = -(f + n) / (f - n);
        r[3][3] = 1.0;
        Mat4 { m: r }
    }

    pub fn look_at(eye: Vec3, center: Vec3, up: Vec3) -> Self {
        let f = (center - eye).normalized();
        let s = f.cross(up).normalized();
        let u = s.cross(f);
        Mat4 {
            m: [
                [s.x, u.x, -f.x, 0.0],
                [s.y, u.y, -f.y, 0.0],
                [s.z, u.z, -f.z, 0.0],
                [-s.dot(eye), -u.dot(eye), f.dot(eye), 1.0],
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Rect { x, y, w, h }
    }
    pub fn from_center(c: Vec2, w: f32, h: f32) -> Self {
        Rect::new(c.x - w * 0.5, c.y - h * 0.5, w, h)
    }
    pub fn center(&self) -> Vec2 {
        Vec2::new(self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, p: Vec2) -> bool {
        p.x >= self.x && p.x < self.right() && p.y >= self.y && p.y < self.bottom()
    }
    pub fn overlaps(&self, o: &Rect) -> bool {
        self.x < o.right() && self.right() > o.x && self.y < o.bottom() && self.bottom() > o.y
    }
    pub fn inset(&self, d: f32) -> Rect {
        Rect::new(self.x + d, self.y + d, (self.w - d * 2.0).max(0.0), (self.h - d * 2.0).max(0.0))
    }
    pub fn shrink_to_fit(&self, inner: Vec2, size: Vec2) -> Rect {
        Rect::new(inner.x, inner.y, size.x, size.y)
    }
}

/// 轻量 PCG32：不引第三方 rand，热重载/回放时可复现。
#[derive(Clone, Debug)]
pub struct Rng {
    state: u64,
    inc: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        let mut r = Rng {
            state: 0,
            inc: (seed << 1) | 1,
        };
        r.next_u32();
        r.state = r.state.wrapping_add(seed);
        r.next_u32();
        r
    }

    pub fn next_u32(&mut self) -> u32 {
        let old = self.state;
        self.state = old.wrapping_mul(6364136223846793005).wrapping_add(self.inc);
        let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
        let rot = (old >> 59) as u32;
        xorshifted.rotate_right(rot)
    }

    /// [0, 1)
    pub fn f32(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / (1u32 << 24) as f32
    }

    pub fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.f32()
    }

    /// [lo, hi] 闭区间整数
    pub fn int(&mut self, lo: i32, hi: i32) -> i32 {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u32() % ((hi - lo + 1) as u32)) as i32
    }

    pub fn chance(&mut self, p: f32) -> bool {
        self.f32() < p
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.next_u32() as usize) % items.len()]
    }
}

pub fn clamp(v: f32, lo: f32, hi: f32) -> f32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

pub fn approach(cur: f32, target: f32, delta: f32) -> f32 {
    if cur < target {
        (cur + delta).min(target)
    } else {
        (cur - delta).max(target)
    }
}

/// 帧率无关的指数趋近。
pub fn damp(cur: f32, target: f32, rate: f32, dt: f32) -> f32 {
    target + (cur - target) * (-rate * dt).exp()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 正交与透视必须同口径：相机朝 -Z 时，`z = -near` 映射到 -1、`z = -far` 映射到 +1。
    ///
    /// 两者反号会让 2D 场景（正交相机）的深度与引擎「越大越近 + 深度初值 0」相反，
    /// 整块被深度测试剔掉——精灵四边形全部提交却一个像素都不落。
    #[test]
    fn orthographic_matches_perspective_depth_convention() {
        let (near, far) = (0.1f32, 100.0f32);
        let o = Mat4::orthographic(5.0, 5.0, near, far);
        let p = Mat4::perspective(60f32.to_radians(), 16.0 / 9.0, near, far);

        let at_near = o.transform_point(Vec3::new(0.0, 0.0, -near));
        let at_far = o.transform_point(Vec3::new(0.0, 0.0, -far));
        assert!((at_near.z + 1.0).abs() < 1e-3, "正交近裁面应到 -1，实得 {}", at_near.z);
        assert!((at_far.z - 1.0).abs() < 1e-3, "正交远裁面应到 +1，实得 {}", at_far.z);

        let pn = p.transform_point(Vec3::new(0.0, 0.0, -near));
        let pf = p.transform_point(Vec3::new(0.0, 0.0, -far));
        assert!(pn.z < 0.0, "透视近裁面应在负半区，实得 {}", pn.z);
        assert!(pf.z > 0.0, "透视远裁面应在正半区，实得 {}", pf.z);

        // 单调：越远越大（与「越大越近」相反，正是引擎的反向深度口径）。
        let mid = o.transform_point(Vec3::new(0.0, 0.0, -10.0));
        assert!(mid.z > at_near.z && mid.z < at_far.z);
    }

    /// 正交投影不随视口宽高比缩放深度，半宽半高只影响 x/y。
    #[test]
    fn orthographic_maps_half_extent_to_unit_square() {
        let m = Mat4::orthographic(4.0, 2.0, 0.1, 100.0);
        let right = m.transform_point(Vec3::new(4.0, 0.0, -1.0));
        let top = m.transform_point(Vec3::new(0.0, 2.0, -1.0));
        assert!((right.x - 1.0).abs() < 1e-4);
        assert!((top.y - 1.0).abs() < 1e-4);
    }
}
