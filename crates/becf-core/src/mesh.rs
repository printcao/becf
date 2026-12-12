//! 极简 3D 网格与相机。三角形 + 平面/Gouraud 着色，足以构建基础 3D 场景与物体。
//! 后期接 GPU 后端时，Mesh 就是上传给 `Renderer::create_mesh` 的数据源。

use crate::color::{shade, Color};
use crate::framebuffer::Framebuffer;
use crate::math::{Mat4, Vec3};

#[derive(Clone, Copy, Debug)]
pub struct Tri {
    pub a: Vec3,
    pub b: Vec3,
    pub c: Vec3,
    pub color: Color,
}

#[derive(Clone, Debug, Default)]
pub struct Mesh {
    pub tris: Vec<Tri>,
}

impl Mesh {
    pub fn new() -> Self {
        Mesh { tris: Vec::new() }
    }

    pub fn push(&mut self, a: Vec3, b: Vec3, c: Vec3, color: Color) {
        self.tris.push(Tri { a, b, c, color });
    }

    /// 四点四边形，按 a→b→c→d 顺序绕行；自动拆两个三角形。
    pub fn quad(&mut self, a: Vec3, b: Vec3, c: Vec3, d: Vec3, color: Color) {
        self.push(a, b, c, color);
        self.push(a, c, d, color);
    }

    pub fn transform(&mut self, m: &Mat4) {
        for t in &mut self.tris {
            t.a = m.transform_point(t.a);
            t.b = m.transform_point(t.b);
            t.c = m.transform_point(t.c);
        }
    }

    /// 轴对齐盒子：六个面按法线方向预打光，形成体积感。
    /// pivot 在盒子中心，half 为半边长。
    pub fn cube(center: Vec3, half: Vec3, color: Color) -> Mesh {
        let mut m = Mesh::new();
        m.push_cube(center, half, color, 1.0);
        m
    }

    pub fn push_cube(&mut self, center: Vec3, half: Vec3, color: Color, tint: f32) {
        let c = center;
        let h = half;
        let p = |x: f32, y: f32, z: f32| Vec3::new(c.x + x * h.x, c.y + y * h.y, c.z + z * h.z);
        // 顶面最亮，前面次之，侧面再暗，底面最暗
        let top = shade(color, 1.15 * tint);
        let front = shade(color, 1.0 * tint);
        let back = shade(color, 0.62 * tint);
        let left = shade(color, 0.8 * tint);
        let right = shade(color, 0.9 * tint);
        let bottom = shade(color, 0.45 * tint);

        // +Y
        self.quad(p(-1., 1., -1.), p(-1., 1., 1.), p(1., 1., 1.), p(1., 1., -1.), top);
        // -Y
        self.quad(p(-1., -1., 1.), p(-1., -1., -1.), p(1., -1., -1.), p(1., -1., 1.), bottom);
        // +Z (正面)
        self.quad(p(-1., -1., 1.), p(1., -1., 1.), p(1., 1., 1.), p(-1., 1., 1.), front);
        // -Z
        self.quad(p(1., -1., -1.), p(-1., -1., -1.), p(-1., 1., -1.), p(1., 1., -1.), back);
        // -X
        self.quad(p(-1., -1., -1.), p(-1., -1., 1.), p(-1., 1., 1.), p(-1., 1., -1.), left);
        // +X
        self.quad(p(1., -1., 1.), p(1., -1., -1.), p(1., 1., -1.), p(1., 1., 1.), right);
    }

    /// 变换到世界空间后绘制，带背面剔除（需相机位置用于判定朝向）。
    pub fn draw(&self, fb: &mut Framebuffer, vp: &Mat4, model: &Mat4, eye: Vec3) {
        for t in &self.tris {
            let a = model.transform_point(t.a);
            let b = model.transform_point(t.b);
            let c = model.transform_point(t.c);
            // 世界空间背面剔除
            let n = (b - a).cross(c - a);
            if n.dot(eye - a) <= 0.0 {
                continue;
            }
            fb.tri_world(vp, a, b, c, t.color);
        }
    }
}

/// 轨道相机：绕目标点环绕，适合 3D 场景俯视。
#[derive(Clone, Debug)]
pub struct Camera {
    pub eye: Vec3,
    pub target: Vec3,
    pub up: Vec3,
    pub fov_deg: f32,
    pub near: f32,
    pub far: f32,
}

impl Camera {
    pub fn new(eye: Vec3, target: Vec3) -> Self {
        Camera {
            eye,
            target,
            up: Vec3::UP,
            fov_deg: 55.0,
            near: 0.1,
            far: 200.0,
        }
    }

    pub fn view_proj(&self, aspect: f32) -> Mat4 {
        let view = Mat4::look_at(self.eye, self.target, self.up);
        let proj = Mat4::perspective(self.fov_deg.to_radians(), aspect, self.near, self.far);
        proj.mul(&view)
    }
}
