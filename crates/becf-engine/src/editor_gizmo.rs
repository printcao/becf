//! 编辑器变换 gizmo 的纯数学模块：屏幕射线、AABB 求交、手柄布局与命中、拖拽增量、吸附。
//!
//! 本模块**不做绘制、不持有编辑器状态、不读文件、不碰 UI**；所有函数都是无全局状态的纯函数。
//! 对外统一使用 `[f32; 2]` / `[f32; 3]` 数组（与 `EntityWorld::collect_lights` 等接口一致），
//! 内部再转 `becf_core::math` 的向量类型。
//!
//! 坐标系与 `becf_core::math` 一致：右手系、Y 轴向上、深度范围 `[-1, 1]`；
//! 屏幕坐标 y 向下，`viewport = [x, y, w, h]` 为屏幕像素矩形，`fov_y` 为垂直视场角（弧度），
//! `aspect = w / h`。

use becf_core::math::{Mat4, Vec3};

/// 轴线段命中容差（像素）：点到轴线段的距离不超过该值即视为命中轴线。
const LINE_TOL_PX: f32 = 6.0;
/// 轴端点方块手柄的半边长（像素）。规格中的“8px 方块”指边长 8px，故半边长为 4px。
const END_HANDLE_HALF_PX: f32 = 4.0;
/// 平移箭头锥头长度（屏幕像素，Unity 参考比例）。
pub const ARROW_HEAD_LEN_PX: f32 = 15.0;
/// 平移箭头锥头半宽（屏幕像素）。
pub const ARROW_HEAD_HALF_PX: f32 = 7.0;
/// 旋转圆环带的命中容差（像素）：点到原点的径向距离与环半径之差不超过该值即命中。
const RING_TOL_PX: f32 = 5.0;
/// 投影用近裁剪面（与 `game.rs` 的 `project_aabb_screen` 保持一致）。
const NEAR_PLANE: f32 = 0.1;
/// 投影用远裁剪面（与 `game.rs` 的 `project_aabb_screen` 保持一致）。
const FAR_PLANE: f32 = 1000.0;
/// 缩放分量的最小允许值，避免缩到 0 或负数。
const MIN_SCALE: f32 = 0.01;

/// 变换 gizmo 的操作模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GizmoMode {
    /// 平移（快捷键 W）。
    Translate,
    /// 旋转（快捷键 E）。
    Rotate,
    /// 缩放（快捷键 R）。
    Scale,
}

impl GizmoMode {
    /// 由快捷键字母得到模式：`w/W` → [`GizmoMode::Translate`]，
    /// `e/E` → [`GizmoMode::Rotate`]，`r/R` → [`GizmoMode::Scale`]；其它字符返回 `None`。
    pub fn from_letter(c: char) -> Option<GizmoMode> {
        match c {
            'w' | 'W' => Some(GizmoMode::Translate),
            'e' | 'E' => Some(GizmoMode::Rotate),
            'r' | 'R' => Some(GizmoMode::Scale),
            _ => None,
        }
    }
}

/// GAP 3.3：gizmo 坐标系（Unity Scene 视图工具栏 Local/Global 口径）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoordMode {
    /// 世界坐标轴（X/Y/Z 平行于世界轴）。
    Global,
    /// 实体局部轴：X/Z 绕 Y 按实体 yaw 旋转，Y 始终竖直。
    Local,
}

/// GAP 3.4：gizmo 枢轴参考点（Unity Scene 视图 Pivot/Center 口径）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PivotMode {
    /// 实体自身枢轴（transform 位置）。
    Pivot,
    /// 选中包围盒中心（单选＝实体中心；多选中心后续接入）。
    Center,
}

/// 按坐标系模式返回 X/Y/Z 三个局部轴在世界空间的单位基向量。
///
/// yaw 约定与 `EntityWorld::world_transform` / 实体前向
/// `(sin yaw, 0, cos yaw)` 一致：Local 下局部 +Z 朝实体前向，局部 +X 为其右向。
pub fn transform_basis(coord: CoordMode, yaw: f32) -> [[f32; 3]; 3] {
    match coord {
        CoordMode::Global => [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        CoordMode::Local => {
            let c = yaw.cos();
            let s = yaw.sin();
            // R(yaw) 列：X=(c,0,-s)，Y=(0,1,0)，Z=(s,0,c)。
            [[c, 0.0, -s], [0.0, 1.0, 0.0], [s, 0.0, c]]
        }
    }
}

/// 绕 Y 轴把世界位移向量旋转 `yaw` 弧度（矩阵约定与 [`world_transform`] 一致：
/// `R(yaw)·v = (c·vx + s·vz, vy, -s·vx + c·vz)`）。
pub fn rotate_yaw_vec(yaw: f32, v: [f32; 3]) -> [f32; 3] {
    let c = yaw.cos();
    let s = yaw.sin();
    [c * v[0] + s * v[2], v[1], -s * v[0] + c * v[2]]
}

/// GAP 3.4：绕枢轴点 `pivot` 旋转后的世界位置。
///
/// 物体朝向由 `start_yaw` 转到 `new_yaw`（增量绕 Y）；枢轴在世界空间保持不动：
/// `p' = pivot + R(new_yaw − start_yaw)·(p − pivot)`。
pub fn rotate_about_pivot(
    start_pos: [f32; 3],
    start_yaw: f32,
    new_yaw: f32,
    pivot: [f32; 3],
) -> [f32; 3] {
    let off = [
        start_pos[0] - pivot[0],
        start_pos[1] - pivot[1],
        start_pos[2] - pivot[2],
    ];
    let roff = rotate_yaw_vec(new_yaw - start_yaw, off);
    [
        pivot[0] + roff[0],
        pivot[1] + roff[1],
        pivot[2] + roff[2],
    ]
}

/// GAP 3.4：绕枢轴点 `pivot` 缩放后的世界位置。
///
/// 逐轴缩放比 `k = new_scale / start_scale`；枢轴在世界空间保持不动：
/// `p' = pivot + k ⊙ (p − pivot)`。
pub fn scale_about_pivot(
    start_pos: [f32; 3],
    start_scale: [f32; 3],
    new_scale: [f32; 3],
    pivot: [f32; 3],
) -> [f32; 3] {
    let k = [
        new_scale[0] / start_scale[0].max(f32::MIN_POSITIVE),
        new_scale[1] / start_scale[1].max(f32::MIN_POSITIVE),
        new_scale[2] / start_scale[2].max(f32::MIN_POSITIVE),
    ];
    let off = [
        start_pos[0] - pivot[0],
        start_pos[1] - pivot[1],
        start_pos[2] - pivot[2],
    ];
    [
        pivot[0] + off[0] * k[0],
        pivot[1] + off[1] * k[1],
        pivot[2] + off[2] * k[2],
    ]
}

/// gizmo 的轴 / 中心手柄。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GizmoAxis {
    /// X 轴。
    X,
    /// Y 轴。
    Y,
    /// Z 轴。
    Z,
    /// 中心平面手柄（仅平移 / 缩放存在，旋转没有）。
    Center,
}

/// 调用方把世界原点与三轴 1m 端点投影到屏幕后得到的 gizmo 几何描述。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GizmoGeometry {
    /// 原点的屏幕坐标。
    pub origin: [f32; 2],
    /// 原点 + X 轴 1m 处的屏幕坐标。
    pub axis_x: [f32; 2],
    /// 原点 + Y 轴 1m 处的屏幕坐标。
    pub axis_y: [f32; 2],
    /// 原点 + Z 轴 1m 处的屏幕坐标。
    pub axis_z: [f32; 2],
    /// 中心平面手柄的半边长（像素，建议 7.0）。
    pub center_size: f32,
}

/// 数组转 [`Vec3`]。
fn v3(a: [f32; 3]) -> Vec3 {
    Vec3::new(a[0], a[1], a[2])
}

/// 点到线段 `a-b` 的最短距离（屏幕像素）。
fn point_segment_distance(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let abx = b[0] - a[0];
    let aby = b[1] - a[1];
    let len2 = abx * abx + aby * aby;
    if len2 <= 1e-12 {
        let dx = p[0] - a[0];
        let dy = p[1] - a[1];
        return (dx * dx + dy * dy).sqrt();
    }
    let t = (((p[0] - a[0]) * abx + (p[1] - a[1]) * aby) / len2).clamp(0.0, 1.0);
    let cx = a[0] + abx * t;
    let cy = a[1] + aby * t;
    let dx = p[0] - cx;
    let dy = p[1] - cy;
    (dx * dx + dy * dy).sqrt()
}

/// 平移箭头的屏幕几何：杆终点（锥底中心）、锥尖、锥底两角。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArrowShape {
    /// 锥尖（= 轴端点）。
    pub tip: [f32; 2],
    /// 杆的终点（锥底中心）。
    pub shaft_end: [f32; 2],
    /// 锥底一侧角点。
    pub base_a: [f32; 2],
    /// 锥底另一侧角点。
    pub base_b: [f32; 2],
}

/// 由原点与轴端点（锥尖）构造箭头几何。
///
/// 锥头固定屏幕像素尺寸；当轴在屏幕上投影过短（< 锥长的约 2.2 倍）时按比例缩短，
/// 避免锥头反向越过原点。
pub fn arrow_shape(origin: [f32; 2], tip: [f32; 2]) -> ArrowShape {
    let dx = tip[0] - origin[0];
    let dy = tip[1] - origin[1];
    let len = (dx * dx + dy * dy).sqrt().max(1e-6);
    let ux = dx / len;
    let uy = dy / len;
    let head_len = ARROW_HEAD_LEN_PX.min(len * 0.45);
    let head_half = ARROW_HEAD_HALF_PX.min(head_len * 0.55);
    let bx = tip[0] - ux * head_len;
    let by = tip[1] - uy * head_len;
    // 垂直于轴的屏幕方向。
    let px = -uy;
    let py = ux;
    ArrowShape {
        tip,
        shaft_end: [bx, by],
        base_a: [bx + px * head_half, by + py * head_half],
        base_b: [bx - px * head_half, by - py * head_half],
    }
}

/// 点是否在三角形内（含边界）。用于箭头锥头命中。
fn point_in_triangle(p: [f32; 2], a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> bool {
    let d1 = (p[0] - b[0]) * (a[1] - b[1]) - (a[0] - b[0]) * (p[1] - b[1]);
    let d2 = (p[0] - c[0]) * (b[1] - c[1]) - (b[0] - c[0]) * (p[1] - c[1]);
    let d3 = (p[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (p[1] - a[1]);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

/// 平移箭头命中：杆（原点→锥底）±[`LINE_TOL_PX`]，或锥头三角形内部/三边容差带。
/// 锥头的“杆+锥”包围体都可点，不再只判定端点小方块。
pub fn arrow_hit(p: [f32; 2], origin: [f32; 2], tip: [f32; 2]) -> bool {
    let shape = arrow_shape(origin, tip);
    if point_in_triangle(p, shape.base_a, shape.base_b, shape.tip) {
        return true;
    }
    for (a, b) in [
        (shape.base_a, shape.base_b),
        (shape.base_b, shape.tip),
        (shape.tip, shape.base_a),
    ] {
        if point_segment_distance(p, a, b) <= LINE_TOL_PX {
            return true;
        }
    }
    point_segment_distance(p, origin, shape.shaft_end) <= LINE_TOL_PX
}

/// 命中测试：返回鼠标点 `p` 命中的手柄轴；未命中返回 `None`。
///
/// 容差与优先级：
/// - 轴线段 ±6px；平移 / 缩放的轴端点另有边长 8px（半边长 4px）的方块手柄。
/// - 旋转用“原点到轴向端点的半径圆环带”±5px 近似命中。
/// - `Center` 手柄是 origin 周围 ±`center_size` 的方块，平移 / 缩放都有，旋转没有。
/// - **命中优先级**：`Center` 优先；其余候选按“点到线段距离”最小者选取，
///   同距按 X → Y → Z 的顺序（先遍历到的 X 保留）。
pub fn hit_test(g: &GizmoGeometry, p: [f32; 2], mode: GizmoMode) -> Option<GizmoAxis> {
    // Center 优先：仅平移 / 缩放提供中心平面手柄。
    if mode != GizmoMode::Rotate
        && g.center_size > 0.0
        && (p[0] - g.origin[0]).abs() <= g.center_size
        && (p[1] - g.origin[1]).abs() <= g.center_size
    {
        return Some(GizmoAxis::Center);
    }

    let axes = [
        (GizmoAxis::X, g.axis_x),
        (GizmoAxis::Y, g.axis_y),
        (GizmoAxis::Z, g.axis_z),
    ];

    let mut best: Option<(GizmoAxis, f32)> = None;
    for (axis, end) in axes {
        let seg_dist = point_segment_distance(p, g.origin, end);

        let hit = match mode {
            GizmoMode::Translate => {
                // 平移：杆 + 锥头箭头包围体（锥内或锥边/杆容差带）。
                arrow_hit(p, g.origin, end)
            }
            GizmoMode::Scale => {
                // 缩放：轴线段容差，或轴端点的 8px 方块手柄（半边长 4px）。
                let in_end_box = (p[0] - end[0]).abs() <= END_HANDLE_HALF_PX
                    && (p[1] - end[1]).abs() <= END_HANDLE_HALF_PX;
                seg_dist <= LINE_TOL_PX || in_end_box
            }
            GizmoMode::Rotate => {
                // 圆环带：屏幕上原点到轴端点的半径，径向误差不超过 ±5px。
                let radius = {
                    let dx = end[0] - g.origin[0];
                    let dy = end[1] - g.origin[1];
                    (dx * dx + dy * dy).sqrt()
                };
                let radial = {
                    let dx = p[0] - g.origin[0];
                    let dy = p[1] - g.origin[1];
                    (dx * dx + dy * dy).sqrt()
                };
                (radial - radius).abs() <= RING_TOL_PX
            }
        };

        if hit && best.map_or(true, |(_, d)| seg_dist < d) {
            best = Some((axis, seg_dist));
        }
    }

    best.map(|(axis, _)| axis)
}

/// 屏幕点反投影为世界射线 `(origin, dir)`，`dir` 已归一化。
///
/// - `eye` / `target` / `up`：相机眼点、注视点、上方向（右手、Y 上）。
/// - `fov_y`：垂直视场角（弧度）；`viewport = [x, y, w, h]` 为屏幕像素矩形。
/// - `point`：与视口同一坐标系的屏幕点（y 向下）。
///
/// 反投影只依赖相机基向量，与 [`project_point`] 互为逆变换。
pub fn ray_from_screen(
    eye: [f32; 3],
    target: [f32; 3],
    up: [f32; 3],
    fov_y: f32,
    viewport: [f32; 4],
    point: [f32; 2],
) -> ([f32; 3], [f32; 3]) {
    let e = v3(eye);
    let forward = (v3(target) - e).normalized();
    let right = forward.cross(v3(up)).normalized();
    let cam_up = right.cross(forward);

    let aspect = if viewport[3] > 1e-6 {
        viewport[2] / viewport[3]
    } else {
        1.0
    };
    let tan_half = (fov_y * 0.5).tan();

    let ndc_x = if viewport[2] > 1e-6 {
        ((point[0] - viewport[0]) / viewport[2]) * 2.0 - 1.0
    } else {
        0.0
    };
    // 屏幕 y 向下，NDC y 向上，故取反。
    let ndc_y = if viewport[3] > 1e-6 {
        1.0 - ((point[1] - viewport[1]) / viewport[3]) * 2.0
    } else {
        0.0
    };

    let dir = (forward
        + right * (ndc_x * tan_half * aspect)
        + cam_up * (ndc_y * tan_half))
        .normalized();

    (eye, [dir.x, dir.y, dir.z])
}

/// 射线与世界 AABB 的 slab 求交，返回最近的非负参数 `t`（交点 = origin + dir * t）。
///
/// 射线与盒不相交（含平行且在盒外、盒整体位于射线后方）时返回 `None`；
/// 原点在盒内时返回 `Some(0.0)`。
pub fn ray_aabb_hit(
    origin: [f32; 3],
    dir: [f32; 3],
    min: [f32; 3],
    max: [f32; 3],
) -> Option<f32> {
    let mut t_min = 0.0f32;
    let mut t_max = f32::INFINITY;

    for i in 0..3 {
        if dir[i].abs() < 1e-9 {
            // 平行于该轴的 slab：原点必须在区间内，否则永远不相交。
            if origin[i] < min[i] || origin[i] > max[i] {
                return None;
            }
        } else {
            let mut t1 = (min[i] - origin[i]) / dir[i];
            let mut t2 = (max[i] - origin[i]) / dir[i];
            if t1 > t2 {
                std::mem::swap(&mut t1, &mut t2);
            }
            t_min = t_min.max(t1);
            t_max = t_max.min(t2);
            if t_min > t_max {
                return None;
            }
        }
    }

    if t_max < 0.0 {
        None
    } else {
        Some(t_min.max(0.0))
    }
}

/// 世界点投影到屏幕坐标。
///
/// 相机后方（裁剪空间 `w <= 0`，含恰在相机位置）返回 `None`；
/// 投影结果为视口像素坐标（y 向下）。与 [`ray_from_screen`] 互为逆变换。
pub fn project_point(
    eye: [f32; 3],
    target: [f32; 3],
    up: [f32; 3],
    fov_y: f32,
    viewport: [f32; 4],
    p: [f32; 3],
) -> Option<[f32; 2]> {
    let view = Mat4::look_at(v3(eye), v3(target), v3(up));
    let aspect = if viewport[3] > 1e-6 {
        viewport[2] / viewport[3]
    } else {
        1.0
    };
    let proj = Mat4::perspective(fov_y, aspect, NEAR_PLANE, FAR_PLANE);
    let vp = proj.mul(&view);

    let x = vp.m[0][0] * p[0] + vp.m[1][0] * p[1] + vp.m[2][0] * p[2] + vp.m[3][0];
    let y = vp.m[0][1] * p[0] + vp.m[1][1] * p[1] + vp.m[2][1] * p[2] + vp.m[3][1];
    let w = vp.m[0][3] * p[0] + vp.m[1][3] * p[1] + vp.m[2][3] * p[2] + vp.m[3][3];

    // w <= 0 表示点在相机后方（或恰在相机平面上），投影无意义。
    if w <= 1e-6 {
        return None;
    }

    let ndc_x = x / w;
    let ndc_y = y / w;
    let sx = viewport[0] + (ndc_x * 0.5 + 0.5) * viewport[2];
    let sy = viewport[1] + (1.0 - (ndc_y * 0.5 + 0.5)) * viewport[3];
    Some([sx, sy])
}

/// 把屏幕位移投影到轴的屏幕方向单位向量上，返回世界单位的轴向增量。
///
/// `axis_screen_dir` 未归一化时内部归一化；零向量（轴正对相机、投影长度为 0）时返回 0。
fn project_screen_delta(
    screen_delta: [f32; 2],
    axis_screen_dir: [f32; 2],
    world_per_px: f32,
) -> f32 {
    let len2 = axis_screen_dir[0] * axis_screen_dir[0]
        + axis_screen_dir[1] * axis_screen_dir[1];
    if len2 <= 1e-12 {
        return 0.0;
    }
    let inv_len = 1.0 / len2.sqrt();
    let ux = axis_screen_dir[0] * inv_len;
    let uy = axis_screen_dir[1] * inv_len;
    (screen_delta[0] * ux + screen_delta[1] * uy) * world_per_px
}

/// 按可选步长吸附；`step <= 0` 或未提供时原样返回。
fn snap_optional(v: f32, step: Option<f32>) -> f32 {
    match step {
        Some(s) if s > 0.0 => snap_value(v, s),
        _ => v,
    }
}

/// 平移拖拽：从 `start_world` 出发，把屏幕位移投影到所拖轴的屏幕方向上，
/// 再沿 `basis`（Local 为实体局部轴、Global 为世界轴）分解成世界空间位移。
///
/// - `basis` 为 X/Y/Z 三个轴在世界空间的单位基向量（见 [`transform_basis`]）。
/// - `axis_screen_dir` 为该轴在屏幕上的方向向量（未归一化会内部归一化）。
/// - `world_per_px`：每像素对应的世界单位。
/// - `snap = Some(0.25)` 时，轴向位移按 0.25 世界单位吸附；`None` 不吸附。
/// - `Center` 时按屏幕位移的 x/y 沿 basis 的 X/Y 平面手柄同时分解。
pub fn drag_translate(
    start_world: [f32; 3],
    basis: [[f32; 3]; 3],
    axis: GizmoAxis,
    screen_delta: [f32; 2],
    axis_screen_dir: [f32; 2],
    world_per_px: f32,
    snap: Option<f32>,
) -> [f32; 3] {
    let add = |p: [f32; 3], b: [f32; 3], d: f32| -> [f32; 3] {
        [p[0] + b[0] * d, p[1] + b[1] * d, p[2] + b[2] * d]
    };
    let mut out = start_world;
    match axis {
        GizmoAxis::X => {
            let d = snap_optional(
                project_screen_delta(screen_delta, axis_screen_dir, world_per_px),
                snap,
            );
            out = add(out, basis[0], d);
        }
        GizmoAxis::Y => {
            let d = snap_optional(
                project_screen_delta(screen_delta, axis_screen_dir, world_per_px),
                snap,
            );
            out = add(out, basis[1], d);
        }
        GizmoAxis::Z => {
            let d = snap_optional(
                project_screen_delta(screen_delta, axis_screen_dir, world_per_px),
                snap,
            );
            out = add(out, basis[2], d);
        }
        GizmoAxis::Center => {
            let dx = snap_optional(screen_delta[0] * world_per_px, snap);
            let dy = snap_optional(screen_delta[1] * world_per_px, snap);
            out = add(add(out, basis[0], dx), basis[1], dy);
        }
    }
    out
}

/// 旋转拖拽：水平屏幕位移按 `world_per_px_rad`（弧度/像素）累加到起始偏航角。
///
/// `snap_deg = Some(15.0)` 时，结果按 15° 吸附（内部换算为弧度）；`None` 不吸附。
pub fn drag_rotate_yaw(
    start_yaw: f32,
    screen_dx: f32,
    world_per_px_rad: f32,
    snap_deg: Option<f32>,
) -> f32 {
    let yaw = start_yaw + screen_dx * world_per_px_rad;
    match snap_deg {
        Some(deg) if deg > 0.0 => snap_value(yaw, deg.to_radians()),
        _ => yaw,
    }
}

/// 缩放拖拽：投影方式与 [`drag_translate`] 相同，结果为 `start[axis] + delta`，
/// 每个被修改的分量都 clamp 到不小于 [`MIN_SCALE`]（0.01）。
///
/// `snap = Some(0.05)` 时先按 0.05 吸附再做下限 clamp（吸附可能产生 0，需重新夹到 0.01）。
/// `Center` 时按屏幕位移的 x/y 同时缩放 X/Y 分量。
pub fn drag_scale(
    start: [f32; 3],
    axis: GizmoAxis,
    screen_delta: [f32; 2],
    axis_screen_dir: [f32; 2],
    world_per_px: f32,
    snap: Option<f32>,
) -> [f32; 3] {
    let mut out = start;
    let apply = |cur: f32, d: f32| -> f32 {
        snap_optional(cur + d, snap).max(MIN_SCALE)
    };

    match axis {
        GizmoAxis::X => {
            let d = project_screen_delta(screen_delta, axis_screen_dir, world_per_px);
            out[0] = apply(start[0], d);
        }
        GizmoAxis::Y => {
            let d = project_screen_delta(screen_delta, axis_screen_dir, world_per_px);
            out[1] = apply(start[1], d);
        }
        GizmoAxis::Z => {
            let d = project_screen_delta(screen_delta, axis_screen_dir, world_per_px);
            out[2] = apply(start[2], d);
        }
        GizmoAxis::Center => {
            out[0] = apply(start[0], screen_delta[0] * world_per_px);
            out[1] = apply(start[1], screen_delta[1] * world_per_px);
        }
    }
    out
}

/// 把 `v` 吸附到最近的 `step` 整数倍；`step <= 0` 时原样返回。
pub fn snap_value(v: f32, step: f32) -> f32 {
    if step <= 0.0 {
        return v;
    }
    (v / step).round() * step
}

/// 从场景实体世界做视口点选。
///
/// 只遍历 `active && visible` 的实体；用实体 yaw 把射线变到局部空间后做 AABB slab。
/// 这是编辑器场景文件的选择路径，不依赖运行期游戏世界。
pub fn pick_entity_world(
    world: &crate::entity::EntityWorld,
    eye: [f32; 3],
    target: [f32; 3],
    up: [f32; 3],
    fov_y: f32,
    viewport: [f32; 4],
    point: [f32; 2],
) -> Option<crate::entity::EntityId> {
    let (origin, dir) = ray_from_screen(eye, target, up, fov_y, viewport, point);
    let mut best: Option<(crate::entity::EntityId, f32)> = None;
    for e in &world.entities {
        if !e.active || !e.visible {
            continue;
        }
        // 相机/灯光是编辑器辅助对象：相机射线原点通常就在自身 AABB 内，
        // 若参与最近命中会永远挡住角色/物理体。它们仍可在左栏列表中选择。
        if matches!(
            e.kind,
            crate::entity::EntityKind::Camera | crate::entity::EntityKind::Light
        ) {
            continue;
        }
        let c = e.transform.yaw.cos();
        let s = e.transform.yaw.sin();
        let rx = origin[0] - e.transform.pos[0];
        let ry = origin[1] - e.transform.pos[1];
        let rz = origin[2] - e.transform.pos[2];
        let local_o = [c * rx - s * rz, ry, s * rx + c * rz];
        let local_d = [
            c * dir[0] - s * dir[2],
            dir[1],
            s * dir[0] + c * dir[2],
        ];
        let hx = e.size[0] * 0.5;
        let hy = e.size[1] * 0.5;
        let hz = e.size[2] * 0.5;
        if let Some(t) = ray_aabb_hit(
            local_o,
            local_d,
            [-hx, -hy, -hz],
            [hx, hy, hz],
        ) {
            if best.map_or(true, |(_, bt)| t < bt) {
                best = Some((e.id, t));
            }
        }
    }
    best.map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个三轴互相垂直、端点距离原点 100px 的几何（屏幕上）。
    fn sample_geometry() -> GizmoGeometry {
        GizmoGeometry {
            origin: [100.0, 100.0],
            axis_x: [200.0, 100.0],
            axis_y: [100.0, 200.0],
            axis_z: [150.0, 150.0],
            center_size: 7.0,
        }
    }

    #[test]
    fn from_letter_maps_w_e_r_and_case_insensitive() {
        assert_eq!(GizmoMode::from_letter('w'), Some(GizmoMode::Translate));
        assert_eq!(GizmoMode::from_letter('W'), Some(GizmoMode::Translate));
        assert_eq!(GizmoMode::from_letter('e'), Some(GizmoMode::Rotate));
        assert_eq!(GizmoMode::from_letter('E'), Some(GizmoMode::Rotate));
        assert_eq!(GizmoMode::from_letter('r'), Some(GizmoMode::Scale));
        assert_eq!(GizmoMode::from_letter('R'), Some(GizmoMode::Scale));
        assert_eq!(GizmoMode::from_letter('q'), None);
    }

    #[test]
    fn hit_test_finds_each_axis_near_segment() {
        let g = sample_geometry();
        // X 轴中点附近（y 偏 3px）。
        assert_eq!(
            hit_test(&g, [150.0, 103.0], GizmoMode::Translate),
            Some(GizmoAxis::X)
        );
        // Y 轴中点附近（x 偏 3px）。
        assert_eq!(
            hit_test(&g, [103.0, 150.0], GizmoMode::Translate),
            Some(GizmoAxis::Y)
        );
        // Z 轴中点 (125,125) 附近。
        assert_eq!(
            hit_test(&g, [127.0, 124.0], GizmoMode::Translate),
            Some(GizmoAxis::Z)
        );
        // 远离所有轴：不命中。
        assert_eq!(
            hit_test(&g, [300.0, 300.0], GizmoMode::Translate),
            None
        );
    }

    #[test]
    fn translate_arrow_cone_and_shaft_are_hit() {
        let g = sample_geometry();
        // X 轴端点 (200,100)：锥尖正中。
        assert_eq!(
            hit_test(&g, [200.0, 100.0], GizmoMode::Translate),
            Some(GizmoAxis::X)
        );
        // 锥头内部（约在锥底与锥尖之间，横向偏 3px）。
        assert_eq!(
            hit_test(&g, [192.0, 103.0], GizmoMode::Translate),
            Some(GizmoAxis::X)
        );
        // 杆中点。
        assert_eq!(
            hit_test(&g, [150.0, 100.0], GizmoMode::Translate),
            Some(GizmoAxis::X)
        );
        // 远离箭头（锥头外侧 30px）不命中 X。
        assert_ne!(
            hit_test(&g, [230.0, 100.0], GizmoMode::Translate),
            Some(GizmoAxis::X)
        );
    }

    #[test]
    fn arrow_shape_head_points_along_axis_and_clamps_short_axis() {
        // 水平向右 100px：锥尖在右端，锥底在左 15px，半宽 7。
        let a = arrow_shape([0.0, 0.0], [100.0, 0.0]);
        assert!((a.tip[0] - 100.0).abs() < 1e-5);
        assert!((a.shaft_end[0] - 85.0).abs() < 1e-5);
        assert!((a.base_a[1] - 7.0).abs() < 1e-5);
        assert!((a.base_b[1] + 7.0).abs() < 1e-5);
        // 极短轴（5px）：锥长被压到 45%，不会反向。
        let b = arrow_shape([0.0, 0.0], [5.0, 0.0]);
        assert!(b.shaft_end[0] >= 0.0 && b.shaft_end[0] <= 5.0);
    }

    #[test]
    fn center_handle_has_priority_and_absent_in_rotate() {
        let g = sample_geometry();
        // 原点同时落在 X/Y/Z 线段上，但中心方块优先。
        assert_eq!(
            hit_test(&g, [102.0, 98.0], GizmoMode::Translate),
            Some(GizmoAxis::Center)
        );
        assert_eq!(
            hit_test(&g, [102.0, 98.0], GizmoMode::Scale),
            Some(GizmoAxis::Center)
        );
        // 旋转模式没有中心手柄：原点不在任何圆环带上，返回 None。
        assert_eq!(
            hit_test(&g, [102.0, 98.0], GizmoMode::Rotate),
            None
        );
    }

    #[test]
    fn tie_break_prefers_x_then_y_then_z() {
        // X/Y/Z 端点完全重合，点在公共线段上：同距时 X 胜出。
        let g = GizmoGeometry {
            origin: [0.0, 0.0],
            axis_x: [100.0, 0.0],
            axis_y: [100.0, 0.0],
            axis_z: [100.0, 0.0],
            center_size: 0.0,
        };
        assert_eq!(
            hit_test(&g, [50.0, 0.0], GizmoMode::Translate),
            Some(GizmoAxis::X)
        );

        // X 轴更短，点在 X 端点之外、但仍在 Y/Z 线段上：Y 优先于 Z。
        let g2 = GizmoGeometry {
            origin: [0.0, 0.0],
            axis_x: [20.0, 0.0],
            axis_y: [100.0, 0.0],
            axis_z: [100.0, 0.0],
            center_size: 0.0,
        };
        assert_eq!(
            hit_test(&g2, [50.0, 0.0], GizmoMode::Translate),
            Some(GizmoAxis::Y)
        );
    }

    #[test]
    fn rotate_ring_band_hits_and_misses() {
        let g = sample_geometry();
        // X 环半径 100：端点 (200,100) 在环上。
        assert_eq!(
            hit_test(&g, [200.0, 100.0], GizmoMode::Rotate),
            Some(GizmoAxis::X)
        );
        // Y 环半径 100：端点 (100,200) 在环上。
        assert_eq!(
            hit_test(&g, [100.0, 200.0], GizmoMode::Rotate),
            Some(GizmoAxis::Y)
        );
        // 径向 50px，离 X/Y 环（100）与 Z 环（约 70.7）都超过 ±5px。
        assert_eq!(
            hit_test(&g, [150.0, 100.0], GizmoMode::Rotate),
            None
        );
        // 旋转模式不提供中心手柄。
        assert_eq!(
            hit_test(&g, [100.0, 100.0], GizmoMode::Rotate),
            None
        );
    }

    #[test]
    fn translate_snaps_to_quarter_unit() {
        let start = [0.0, 0.0, 0.0];
        let dir = [1.0, 0.0];
        let out = drag_translate(
            start,
            transform_basis(CoordMode::Global, 0.0),
            GizmoAxis::X,
            [0.3, 0.0],
            dir,
            1.0,
            Some(0.25),
        );
        assert!((out[0] - 0.25).abs() < 1e-6, "实际 {:?}", out);
        assert_eq!(out[1], 0.0);
        assert_eq!(out[2], 0.0);

        // 不给吸附时保持原始增量。
        let raw = drag_translate(
            start,
            transform_basis(CoordMode::Global, 0.0),
            GizmoAxis::X,
            [0.3, 0.0],
            dir,
            1.0,
            None,
        );
        assert!((raw[0] - 0.3).abs() < 1e-6);
    }

    #[test]
    fn translate_center_moves_x_and_y_and_snaps() {
        let out = drag_translate(
            [1.0, 2.0, 3.0],
            transform_basis(CoordMode::Global, 0.0),
            GizmoAxis::Center,
            [0.3, 0.3],
            [0.0, 0.0], // Center 不使用轴方向
            1.0,
            Some(0.25),
        );
        assert!((out[0] - 1.25).abs() < 1e-6, "实际 {:?}", out);
        assert!((out[1] - 2.25).abs() < 1e-6, "实际 {:?}", out);
        assert_eq!(out[2], 3.0);
    }

    #[test]
    fn drag_normalizes_unnormalized_axis_dir() {
        // [2,0] 未归一化，投影结果应与 [1,0] 相同。
        let a = drag_translate(
            [0.0, 0.0, 0.0],
            transform_basis(CoordMode::Global, 0.0),
            GizmoAxis::X,
            [0.3, 0.0],
            [2.0, 0.0],
            1.0,
            None,
        );
        let b = drag_translate(
            [0.0, 0.0, 0.0],
            transform_basis(CoordMode::Global, 0.0),
            GizmoAxis::X,
            [0.3, 0.0],
            [1.0, 0.0],
            1.0,
            None,
        );
        assert!((a[0] - b[0]).abs() < 1e-6);
        assert!((a[0] - 0.3).abs() < 1e-6);

        // 零方向（轴正对相机）时增量为 0，不产生 NaN。
        let z = drag_translate(
            [1.0, 1.0, 1.0],
            transform_basis(CoordMode::Global, 0.0),
            GizmoAxis::Z,
            [100.0, 100.0],
            [0.0, 0.0],
            1.0,
            None,
        );
        assert_eq!(z, [1.0, 1.0, 1.0]);
    }

    #[test]
    fn rotate_yaw_snaps_to_15_degrees() {
        // 0.3rad ≈ 17.19°，吸附到 15°。
        let yaw = drag_rotate_yaw(0.0, 0.3, 1.0, Some(15.0));
        assert!(
            (yaw - 15.0_f32.to_radians()).abs() < 1e-5,
            "实际 {} rad",
            yaw
        );

        // 不吸附时原样累加。
        let raw = drag_rotate_yaw(0.0, 0.3, 1.0, None);
        assert!((raw - 0.3).abs() < 1e-6);

        // 起始角非 0 时同样按绝对角度吸附。
        let from_start = drag_rotate_yaw(30.0_f32.to_radians(), 0.01, 1.0, Some(15.0));
        assert!(
            (from_start - 30.0_f32.to_radians()).abs() < 1e-5,
            "实际 {} rad",
            from_start
        );
    }

    #[test]
    fn scale_clamps_to_minimum_and_snaps() {
        // 大幅负向拖拽：X 分量被夹到 0.01，其它分量不变。
        let out = drag_scale(
            [0.5, 0.5, 0.5],
            GizmoAxis::X,
            [-100.0, 0.0],
            [1.0, 0.0],
            1.0,
            None,
        );
        assert!((out[0] - 0.01).abs() < 1e-6, "实际 {:?}", out);
        assert!((out[1] - 0.5).abs() < 1e-6);
        assert!((out[2] - 0.5).abs() < 1e-6);

        // 吸附 0.05 时，0.01 先被吸附成 0，再由下限夹回 0.01。
        let snapped = drag_scale(
            [0.02, 0.5, 0.5],
            GizmoAxis::X,
            [0.0, 0.0],
            [1.0, 0.0],
            1.0,
            Some(0.05),
        );
        assert!((snapped[0] - 0.01).abs() < 1e-6, "实际 {:?}", snapped);

        // 正常正向缩放（Y 轴屏幕方向为 [0,1]，屏幕 y 位移 0.5）。
        let up = drag_scale(
            [1.0, 1.0, 1.0],
            GizmoAxis::Y,
            [0.0, 0.5],
            [0.0, 1.0],
            1.0,
            None,
        );
        assert!((up[1] - 1.5).abs() < 1e-6);
    }

    #[test]
    fn scale_center_changes_x_and_y() {
        let out = drag_scale(
            [1.0, 1.0, 1.0],
            GizmoAxis::Center,
            [-100.0, -100.0],
            [0.0, 0.0],
            1.0,
            None,
        );
        assert!((out[0] - 0.01).abs() < 1e-6);
        assert!((out[1] - 0.01).abs() < 1e-6);
        assert!((out[2] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn local_translate_decomposes_along_local_basis() {
        use std::f32::consts::FRAC_PI_2;
        let basis = transform_basis(CoordMode::Local, FRAC_PI_2);
        // yaw=90° 时 Local X 的世界方向 = (0, 0, -1)，沿 X 拖 1m 不得落到世界 X。
        let out = drag_translate(
            [0.0; 3],
            basis,
            GizmoAxis::X,
            [1.0, 0.0],
            [1.0, 0.0],
            1.0,
            None,
        );
        assert!(out[0].abs() < 1e-6, "Local X 分量应沿局部轴：{out:?}");
        assert!(out[1].abs() < 1e-6, "{out:?}");
        assert!((out[2] + 1.0).abs() < 1e-6, "{out:?}");

        // Center 平面手柄沿局部 X/Y 分解（Z 不参与）。
        let c = drag_translate(
            [0.0; 3],
            basis,
            GizmoAxis::Center,
            [1.0, 1.0],
            [0.0, 0.0],
            1.0,
            None,
        );
        assert!(c[0].abs() < 1e-6, "{c:?}");
        assert!((c[1] - 1.0).abs() < 1e-6, "{c:?}");
        assert!((c[2] + 1.0).abs() < 1e-6, "{c:?}");
    }

    #[test]
    fn rotate_about_pivot_keeps_pivot_fixed() {
        use std::f32::consts::FRAC_PI_2;
        let start = [2.0, 1.0, 0.0];
        let pivot = [0.0, 1.0, 0.0];
        let end = rotate_about_pivot(start, 0.0, FRAC_PI_2, pivot);
        // 偏移 (2,0,0) 绕 Y 转 90° → (0,0,-2)，再加枢轴。
        assert!(end[0].abs() < 1e-6, "{end:?}");
        assert!((end[1] - 1.0).abs() < 1e-6, "{end:?}");
        assert!((end[2] + 2.0).abs() < 1e-6, "{end:?}");
        // 枢轴点本身在旋转中保持不动。
        let on = rotate_about_pivot(pivot, 0.0, FRAC_PI_2, pivot);
        assert_eq!(on, pivot);
    }

    #[test]
    fn scale_about_pivot_keeps_pivot_fixed() {
        let end = scale_about_pivot(
            [2.0, 1.0, 0.0],
            [1.0, 1.0, 1.0],
            [2.0, 1.0, 1.0],
            [0.0, 1.0, 0.0],
        );
        // X 偏移 2 放大 2 倍 → 4；Y/Z 偏移不变。
        assert!((end[0] - 4.0).abs() < 1e-6, "{end:?}");
        assert!((end[1] - 1.0).abs() < 1e-6, "{end:?}");
        assert!(end[2].abs() < 1e-6, "{end:?}");
        let on = scale_about_pivot(
            [0.0, 1.0, 0.0],
            [1.0; 3],
            [2.0; 3],
            [0.0, 1.0, 0.0],
        );
        assert_eq!(on, [0.0, 1.0, 0.0]);
    }

    #[test]
    fn screen_world_roundtrip() {
        let eye = [0.0, 0.0, 5.0];
        let target = [0.0, 0.0, 0.0];
        let up = [0.0, 1.0, 0.0];
        let fov = 60.0_f32.to_radians();
        // 带偏移的视口，验证 x/y 偏移也参与换算。
        let viewport = [100.0, 50.0, 400.0, 300.0];

        let points = [
            [0.0, 0.0, 0.0],
            [1.0, 0.5, -1.0],
            [-2.0, 1.0, 2.0],
            [0.3, -0.7, 3.0],
        ];

        for p in points {
            let screen = project_point(eye, target, up, fov, viewport, p)
                .unwrap_or_else(|| panic!("前方点应可投影: {:?}", p));
            let (origin, dir) =
                ray_from_screen(eye, target, up, fov, viewport, screen);
            assert_eq!(origin, eye);
            assert!((dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2] - 1.0).abs() < 1e-5);

            // 原世界点应落在射线上：求最近点并比较距离。
            let v = [p[0] - eye[0], p[1] - eye[1], p[2] - eye[2]];
            let t = v[0] * dir[0] + v[1] * dir[1] + v[2] * dir[2];
            assert!(t > 0.0, "点应在射线前方: {:?}", p);
            let closest = [
                eye[0] + dir[0] * t,
                eye[1] + dir[1] * t,
                eye[2] + dir[2] * t,
            ];
            let err = ((p[0] - closest[0]).powi(2)
                + (p[1] - closest[1]).powi(2)
                + (p[2] - closest[2]).powi(2))
            .sqrt();
            assert!(err < 1e-3, "往返误差 {} for {:?}", err, p);
        }

        // 视口中心射线应朝向 -Z。
        let center = [
            viewport[0] + viewport[2] * 0.5,
            viewport[1] + viewport[3] * 0.5,
        ];
        let (_, dir) = ray_from_screen(eye, target, up, fov, viewport, center);
        assert!(dir[0].abs() < 1e-5 && dir[1].abs() < 1e-5);
        assert!((dir[2] + 1.0).abs() < 1e-5);
    }

    #[test]
    fn project_behind_camera_returns_none() {
        let eye = [0.0, 0.0, 5.0];
        let target = [0.0, 0.0, 0.0];
        let up = [0.0, 1.0, 0.0];
        let fov = 60.0_f32.to_radians();
        let viewport = [0.0, 0.0, 800.0, 600.0];

        // 相机后方（z > 5）与恰在相机位置。
        assert_eq!(
            project_point(eye, target, up, fov, viewport, [0.0, 0.0, 6.0]),
            None
        );
        assert_eq!(
            project_point(eye, target, up, fov, viewport, eye),
            None
        );
        // 前方点正常。
        assert!(project_point(
            eye,
            target,
            up,
            fov,
            viewport,
            [0.0, 0.0, 0.0]
        )
        .is_some());
    }

    #[test]
    fn ray_aabb_hits_misses_and_inside() {
        let min = [-1.0, -1.0, -1.0];
        let max = [1.0, 1.0, 1.0];

        // 从 z=5 朝 -z 打中心：近面 t=4。
        let t = ray_aabb_hit([0.0, 0.0, 5.0], [0.0, 0.0, -1.0], min, max);
        assert!(t.is_some());
        assert!((t.unwrap() - 4.0).abs() < 1e-5, "实际 {:?}", t);

        // 朝远离盒子的方向：None。
        assert_eq!(
            ray_aabb_hit([0.0, 0.0, 5.0], [0.0, 0.0, 1.0], min, max),
            None
        );

        // 原点在盒内：t=0。
        assert_eq!(
            ray_aabb_hit([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], min, max),
            Some(0.0)
        );

        // 平行于某轴且在 slab 外：None。
        assert_eq!(
            ray_aabb_hit([2.0, 0.0, 5.0], [0.0, 0.0, -1.0], min, max),
            None
        );
    }

    /// GAP 3.3 回归：Global 基向量恒为世界轴；Local 下 X/Z 绕 Y 按实体 yaw 旋转，Y 保持竖直。
    #[test]
    fn local_basis_rotates_xz_by_entity_yaw() {
        let yaw = std::f32::consts::FRAC_PI_2;
        let local = transform_basis(CoordMode::Local, yaw);
        let close = |a: [f32; 3], b: [f32; 3]| {
            a.iter().zip(b.iter()).all(|(x, y)| (x - y).abs() < 1e-5)
        };
        // yaw=90°：局部 X=(cos,0,-sin)=(0,0,-1)，局部 Z=(sin,0,cos)=(1,0,0)。
        assert!(close(local[0], [0.0, 0.0, -1.0]));
        assert!(close(local[1], [0.0, 1.0, 0.0]));
        assert!(close(local[2], [1.0, 0.0, 0.0]));

        let global = transform_basis(CoordMode::Global, yaw);
        assert!(close(global[0], [1.0, 0.0, 0.0]));
        assert!(close(global[1], [0.0, 1.0, 0.0]));
        assert!(close(global[2], [0.0, 0.0, 1.0]));
    }

    #[test]
    fn snap_value_rounds_to_step_and_passthrough_nonpositive() {
        assert!((snap_value(0.3, 0.25) - 0.25).abs() < 1e-6);
        assert!((snap_value(0.3, 0.0) - 0.3).abs() < 1e-6);
        assert!((snap_value(0.3, -1.0) - 0.3).abs() < 1e-6);
        assert!((snap_value(15.0, 15.0) - 15.0).abs() < 1e-6);
    }

    #[test]
    fn b21_viewport_pick_skips_camera_whose_origin_is_inside_its_box() {
        use crate::entity::{EntityKind, EntityWorld};

        let mut world = EntityWorld::new("b21-pick");
        let camera = world.insert("camera", "主相机", EntityKind::Camera);
        let mesh = world.insert("elaina", "主角", EntityKind::Mesh);
        world.get_mut(camera).unwrap().transform.pos = [0.0, 1.45, -2.2];
        world.get_mut(camera).unwrap().size = [0.1, 0.1, 0.1];
        world.get_mut(mesh).unwrap().transform.pos = [0.0, 0.95, 0.15];
        world.get_mut(mesh).unwrap().size = [1.0, 1.0, 1.0];

        let picked = pick_entity_world(
            &world,
            [0.0, 1.45, -2.2],
            [0.0, 0.95, 0.15],
            [0.0, 1.0, 0.0],
            60.0_f32.to_radians(),
            [0.0, 0.0, 100.0, 100.0],
            [50.0, 50.0],
        );
        assert_eq!(picked, Some(mesh));
    }
}
