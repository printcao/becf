//! 场景元数据（P0-E/P0-F）：**每个实体**的图标类型、包围信息、可选/可拾取性。
//!
//! 口径（Unity 2022 LTS Scene 视图语义）：
//! * 所有实体都必有 `Transform`，因此都**可选、可移动/旋转/缩放、可序列化**；
//!   编辑器不得再按"有 Mesh 才可操作"分支——本模块的 `entity_meta` 对任意实体
//!   都返回非空结果（`Empty` 用原点/零尺寸，不是"没有"）。
//! * 图标类型由组件推导：`Camera` > `VolumeCloud` > `ProceduralMesh` > `Water`
//!   > `Terrain` > `Light` > `Sky` > `Mesh` > `Empty`；`Script` 作为**角标**
//!   （overlay），不覆盖主图标。
//! * 包围盒：
//!   - Empty：零尺寸点；
//!   - Mesh：真实网格 AABB（`scene_bounds`）；
//!   - Camera：图标点 ∪ 视锥 8 角（视锥 corners 也在 `CameraView.frustum` 暴露）；
//!   - Terrain：高度场网格的世界 AABB（`terrain_mesh`）；
//!   - VolumeCloud：`pos ± size/2` 的体积 AABB；
//!   - Collider：碰撞体 AABB（与 mesh 取并集）。
//! * 拾取（`pick`）：射线 vs 包围形状，近者优先；相机图标用半径 0.6 的球，
//!   空对象用 0.25 球（Unity 图标可点），因此"没有 Mesh 也不是点不到"。

use crate::entity::{Entity, EntityId, EntityKind, EntityWorld};
use crate::scene_bounds::{node_bounds, BoundsSource, NodeBounds};

/// 场景图标类型（与 `editor_render::IconKind` 一一对应）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconType {
    Empty,
    Camera,
    Light,
    Terrain,
    VolumeCloud,
    Mesh,
    Script,
    Sprite,
    Trigger,
    Dialogue,
    /// P0-FX 天空（渐变/太阳）。
    Sky,
    /// P0-FX 水面。
    Water,
    /// P0-FX 程序化网格（岩石/棕榈）。
    ProceduralMesh,
}

impl IconType {
    pub fn as_str(self) -> &'static str {
        match self {
            IconType::Empty => "Empty",
            IconType::Camera => "Camera",
            IconType::Light => "Light",
            IconType::Terrain => "Terrain",
            IconType::VolumeCloud => "VolumeCloud",
            IconType::Mesh => "Mesh",
            IconType::Script => "Script",
            IconType::Sprite => "Sprite",
            IconType::Trigger => "Trigger",
            IconType::Dialogue => "Dialogue",
            IconType::Sky => "Sky",
            IconType::Water => "Water",
            IconType::ProceduralMesh => "ProceduralMesh",
        }
    }
}

/// 相机视图（世界坐标；一律由实体 `Transform` 推导，见 `CameraView::from_entity`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraView {
    pub entity: EntityId,
    pub index: usize,
    pub main: bool,
    pub depth: i32,
    pub eye: [f32; 3],
    pub target: [f32; 3],
    pub up: [f32; 3],
    /// 垂直视场角（弧度）。
    pub fov_y: f32,
    pub near: f32,
    pub far: f32,
    /// 视锥 8 角（近平面 4 → 远平面 4，世界坐标）。
    pub frustum: [[f32; 3]; 8],
}

impl CameraView {
    /// 由实体世界变换 + 相机组件推导。`aspect` 用于视锥（视口宽高比）。
    ///
    /// Unity 语义：相机位置/朝向来自 `Transform`（只有 yaw）+ `CameraComp.pitch`；
    /// `CameraComp.eye/target` 是旧版瞄准覆盖，P0-F 起**不再参与**视图推导
    /// （见 GAP-CAM-01）。M-B 起 pitch 进入前向与前四角，pitch=0 与旧结果一致。
    pub fn from_entity(
        e: &Entity,
        index: usize,
        world_pos: [f32; 3],
        yaw: f32,
        aspect: f32,
    ) -> Option<Self> {
        let c = e.cameras.get(index)?;
        let p = crate::entity::CameraComp::clamp_pitch(c.pitch);
        let (sp, cp) = (p.sin(), p.cos());
        // 俯仰符号与编辑器自由相机/Unity 对齐：pitch 正 = 低头（前方 y 分量为负）。
        // 旧实现是 `+sp`（pitch 正 = 抬头），与 `yaw_pitch_from_look` 反解口径相反，
        // 导致"相机在平台上方、看向原点"的场景实际朝天空看（Game 视图一片天空）。
        let fwd = [yaw.sin() * cp, -sp, yaw.cos() * cp];
        let eye = world_pos;
        let target = [
            world_pos[0] + fwd[0],
            world_pos[1] + fwd[1],
            world_pos[2] + fwd[2],
        ];
        Some(Self {
            entity: e.id,
            index,
            main: c.main,
            depth: c.depth,
            eye,
            target,
            up: c.up,
            fov_y: c.fov_y,
            near: c.near.max(1e-3),
            far: c.far.max(c.near + 1e-3),
            frustum: frustum_corners(eye, fwd, c.up, c.fov_y, aspect, c.near, c.far),
        })
    }

    /// 视线方向（单位向量）。
    pub fn forward(&self) -> [f32; 3] {
        let d = [
            self.target[0] - self.eye[0],
            self.target[1] - self.eye[1],
            self.target[2] - self.eye[2],
        ];
        let l = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-6);
        [d[0] / l, d[1] / l, d[2] / l]
    }
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn norm(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-6);
    [v[0] / l, v[1] / l, v[2] / l]
}

/// 视锥 8 角：近平面 tl,tr,br,bl → 远平面 tl,tr,br,bl。
pub fn frustum_corners(
    eye: [f32; 3],
    fwd: [f32; 3],
    up: [f32; 3],
    fov_y: f32,
    aspect: f32,
    near: f32,
    far: f32,
) -> [[f32; 3]; 8] {
    let f = norm(fwd);
    let r = norm(cross(f, up));
    let u = norm(cross(r, f));
    let th = (fov_y * 0.5).tan();
    let tw = th * aspect.max(1e-3);
    let mut out = [[0.0; 3]; 8];
    for (i, d) in [near, far].into_iter().enumerate() {
        let hh = d * th;
        let hw = d * tw;
        let c = [
            eye[0] + f[0] * d,
            eye[1] + f[1] * d,
            eye[2] + f[2] * d,
        ];
        let corner = |sx: f32, sy: f32| -> [f32; 3] {
            [
                c[0] + r[0] * hw * sx + u[0] * hh * sy,
                c[1] + r[1] * hw * sx + u[1] * hh * sy,
                c[2] + r[2] * hw * sx + u[2] * hh * sy,
            ]
        };
        out[i * 4] = corner(-1.0, 1.0);
        out[i * 4 + 1] = corner(1.0, 1.0);
        out[i * 4 + 2] = corner(1.0, -1.0);
        out[i * 4 + 3] = corner(-1.0, -1.0);
    }
    out
}

/// 拾取形状。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PickShape {
    /// 零尺寸点（不会命中，仅用于"没有体积"的对象）。
    Point([f32; 3]),
    /// 图标球（空对象/相机等无实体几何的对象）。
    Sphere { center: [f32; 3], radius: f32 },
    /// AABB（模型/地形/体积云）。
    Aabb { min: [f32; 3], max: [f32; 3] },
}

/// 一个实体的场景元数据。
#[derive(Clone, Debug)]
pub struct SceneMeta {
    pub entity: EntityId,
    pub name: String,
    /// 主图标（脚本不是主图标，见 `overlays`）。
    pub icon: IconType,
    /// 叠加角标（`Script` / `Collider` 等）。
    pub overlays: Vec<IconType>,
    /// 世界包围盒（Empty 为零尺寸点，不是"无"）。
    pub bounds: NodeBounds,
    /// 拾取形状（由包围盒 + 图标半径推导）。
    pub pick: PickShape,
    /// 相机视图（图标 + 视锥；非相机为 None）。
    pub camera: Option<CameraView>,
    pub has_mesh: bool,
    /// 是否有可绘制几何（mesh / terrain / cloud）。
    pub drawable: bool,
}

impl SceneMeta {
    pub fn icon_str(&self) -> &'static str {
        self.icon.as_str()
    }
}

/// 主图标推导（优先级固定，便于文档与测试对齐）。
pub fn icon_of(e: &Entity) -> IconType {
    if !e.clouds.is_empty() {
        IconType::VolumeCloud
    } else if !e.procedural_meshes.is_empty() {
        IconType::ProceduralMesh
    } else if !e.waters.is_empty() {
        IconType::Water
    } else if !e.terrains.is_empty() {
        IconType::Terrain
    } else if !e.cameras.is_empty() {
        IconType::Camera
    } else if !e.lights.is_empty() {
        IconType::Light
    } else if !e.skies.is_empty() {
        IconType::Sky
    } else if e.mesh.is_some() {
        IconType::Mesh
    } else if matches!(e.kind, EntityKind::Sprite) {
        IconType::Sprite
    } else if matches!(e.kind, EntityKind::Trigger) {
        IconType::Trigger
    } else if matches!(e.kind, EntityKind::Dialogue) {
        IconType::Dialogue
    } else {
        IconType::Empty
    }
}

fn point_bounds(p: [f32; 3]) -> NodeBounds {
    NodeBounds::point(p, BoundsSource::Empty)
}

fn union_bounds(a: NodeBounds, b: NodeBounds) -> NodeBounds {
    let mut u = a;
    u.union(&b);
    // source 取更"实体"的一方：Empty 被任何真实来源覆盖。
    u.source = match (a.source, b.source) {
        (BoundsSource::Empty, s) => s,
        (s, _) => s,
    };
    u
}

fn expand(b: NodeBounds, r: f32) -> NodeBounds {
    NodeBounds {
        min: [b.min[0] - r, b.min[1] - r, b.min[2] - r],
        max: [b.max[0] + r, b.max[1] + r, b.max[2] + r],
        source: b.source,
    }
}

/// 单实体元数据（**任意实体**都返回 `Some`，只要实体存在）。
pub fn entity_meta(world: &EntityWorld, id: EntityId) -> Option<SceneMeta> {
    let e = world.get(id)?;
    let (pos, yaw, scale) = world
        .world_transform(id)
        .unwrap_or((e.transform.pos, e.transform.yaw, e.transform.scale));

    let mut bounds = node_bounds(world, id).unwrap_or_else(|| point_bounds(pos));
    let mut overlays: Vec<IconType> = Vec::new();
    if !e.scripts.is_empty() {
        overlays.push(IconType::Script);
    }
    // P0-FX：程序化网格与水面都是可绘制几何（天空是全屏渐变，不计入世界几何）。
    let drawable = e.mesh.is_some()
        || !e.terrains.is_empty()
        || !e.clouds.is_empty()
        || !e.procedural_meshes.is_empty()
        || !e.waters.is_empty();

    // 相机：图标点 + 视锥。
    let mut camera = None;
    if !e.cameras.is_empty() {
        // 选主相机优先（main=true 里 depth 最小 -> 否则第 0 个）。
        let best = e
            .cameras
            .iter()
            .enumerate()
            .filter(|(_, c)| c.enabled)
            .min_by_key(|(i, c)| (u8::from(!c.main), c.depth, *i as i32))
            .map(|(i, _)| i)
            .unwrap_or(0);
        if let Some(v) = CameraView::from_entity(e, best, pos, yaw, 16.0 / 9.0) {
            // 视锥包围盒用于"选中/聚焦/拾取"，按可视距离截断到 200m：
            // far 常见 4000，直接取会得到一个罩住整个场景的盒子（Unity 的相机
            // 选中框也不是整根视锥）。`CameraView.frustum` 仍保留真实 far。
            let bounds_far = v.far.min(200.0);
            let corners = frustum_corners(
                v.eye,
                v.forward(),
                v.up,
                v.fov_y,
                16.0 / 9.0,
                v.near,
                bounds_far,
            );
            let mut fb = point_bounds(v.eye);
            for c in &corners {
                fb.union(&point_bounds(*c));
            }
            bounds = union_bounds(bounds, fb);
            camera = Some(v);
        }
    }

    // 地形：真实高度场网格 AABB。
    if let Some(t) = e.terrains.iter().find(|t| t.enabled) {
        let m = crate::terrain_mesh::build_cached(t);
        let (lo, hi) = m.world_bounds(pos, yaw, scale);
        bounds = union_bounds(
            bounds,
            NodeBounds {
                min: lo,
                max: hi,
                source: BoundsSource::Mesh,
            },
        );
    }

    // 体积云：pos ± size/2（按 yaw 取保守包围）。
    for c in &e.clouds {
        let half = [c.size[0] * 0.5, c.size[1] * 0.5, c.size[2] * 0.5];
        let r = (half[0] * half[0] + half[2] * half[2]).sqrt().abs();
        bounds = union_bounds(
            bounds,
            NodeBounds {
                min: [pos[0] - r, pos[1] - half[1], pos[2] - r],
                max: [pos[0] + r, pos[1] + half[1], pos[2] + r],
                source: BoundsSource::Mesh,
            },
        );
    }

    let pick = pick_shape_of(&bounds, icon_of(e), pos);
    Some(SceneMeta {
        entity: id,
        name: e.name.clone(),
        icon: icon_of(e),
        overlays,
        bounds,
        pick,
        camera,
        has_mesh: e.mesh.is_some(),
        drawable,
    })
}

fn pick_shape_of(b: &NodeBounds, icon: IconType, pos: [f32; 3]) -> PickShape {
    let size = [
        b.max[0] - b.min[0],
        b.max[1] - b.min[1],
        b.max[2] - b.min[2],
    ];
    let max_dim = size[0].max(size[1]).max(size[2]);
    if max_dim <= 1e-4 {
        // 零尺寸：用图标球保证可点（Unity 图标同理）。
        let r = match icon {
            IconType::Camera => 0.6,
            IconType::Light => 0.5,
            _ => 0.25,
        };
        return PickShape::Sphere {
            center: [pos[0], pos[1], pos[2]],
            radius: r,
        };
    }
    // 相机有视锥包围：拾取仍以图标球为主（视锥大盒子会挡住别的物体）。
    if icon == IconType::Camera {
        return PickShape::Sphere {
            center: [pos[0], pos[1], pos[2]],
            radius: 0.6,
        };
    }
    PickShape::Aabb {
        min: b.min,
        max: b.max,
    }
}

/// 全场景元数据（编辑器大纲/拾取/包围更新的统一入口）。
pub fn scene_metas(world: &EntityWorld) -> Vec<SceneMeta> {
    world
        .entities
        .iter()
        .filter_map(|e| entity_meta(world, e.id))
        .collect()
}

/// 主相机选择（Play 绑定的"实体相机优先"规则）。
///
/// 规则：`enabled && main` 里 `depth` 最小者；没有 main 则取第一个 `enabled`；
/// 都没有返回 `None`（宿主按 Missing 规则处理，不改编辑器相机）。
pub fn active_scene_camera(world: &EntityWorld) -> Option<CameraView> {
    let mut best: Option<CameraView> = None;
    for e in &world.entities {
        if !e.active {
            continue;
        }
        let (pos, yaw, _) = world
            .world_transform(e.id)
            .unwrap_or((e.transform.pos, e.transform.yaw, e.transform.scale));
        for (i, c) in e.cameras.iter().enumerate() {
            if !c.enabled {
                continue;
            }
            let Some(v) = CameraView::from_entity(e, i, pos, yaw, 16.0 / 9.0) else {
                continue;
            };
            let better = match &best {
                None => true,
                Some(b) => {
                    let key = |m: bool, d: i32| (u8::from(!m), d);
                    key(v.main, v.depth) < key(b.main, b.depth)
                }
            };
            if better {
                best = Some(v);
            }
        }
    }
    best
}

/// 指定实体的全部相机视图（Inspector 多相机）。
pub fn entity_camera_views(world: &EntityWorld, id: EntityId) -> Vec<CameraView> {
    let Some(e) = world.get(id) else {
        return Vec::new();
    };
    let (pos, yaw, _) = world
        .world_transform(id)
        .unwrap_or((e.transform.pos, e.transform.yaw, e.transform.scale));
    (0..e.cameras.len())
        .filter_map(|i| CameraView::from_entity(e, i, pos, yaw, 16.0 / 9.0))
        .collect()
}

// ── 拾取 ─────────────────────────────────────────────────────────────────

/// 一次拾取命中。
#[derive(Clone, Debug)]
pub struct PickHit {
    pub entity: EntityId,
    pub distance: f32,
    pub point: [f32; 3],
    /// `icon` / `aabb`
    pub via: &'static str,
}

fn ray_sphere(o: [f32; 3], d: [f32; 3], c: [f32; 3], r: f32) -> Option<f32> {
    let oc = [o[0] - c[0], o[1] - c[1], o[2] - c[2]];
    let b = oc[0] * d[0] + oc[1] * d[1] + oc[2] * d[2];
    let cc = oc[0] * oc[0] + oc[1] * oc[1] + oc[2] * oc[2] - r * r;
    let disc = b * b - cc;
    if disc < 0.0 {
        return None;
    }
    let sq = disc.sqrt();
    let t0 = -b - sq;
    let t1 = -b + sq;
    if t0 > 1e-4 {
        Some(t0)
    } else if t1 > 1e-4 {
        Some(t1)
    } else {
        None
    }
}

fn ray_aabb(o: [f32; 3], d: [f32; 3], lo: [f32; 3], hi: [f32; 3]) -> Option<f32> {
    let mut tmin = 0.0f32;
    let mut tmax = f32::INFINITY;
    for k in 0..3 {
        let inv = if d[k].abs() < 1e-8 { f32::INFINITY } else { 1.0 / d[k] };
        let mut t1 = (lo[k] - o[k]) * inv;
        let mut t2 = (hi[k] - o[k]) * inv;
        if t1 > t2 {
            std::mem::swap(&mut t1, &mut t2);
        }
        tmin = tmin.max(t1);
        tmax = tmax.min(t2);
        if tmin > tmax {
            return None;
        }
    }
    Some(tmin).filter(|t| *t > 1e-4).or(Some(tmax).filter(|t| *t > 1e-4))
}

/// 射线拾取最近实体（任意实体类型都可命中）。
pub fn pick(world: &EntityWorld, origin: [f32; 3], dir: [f32; 3]) -> Option<PickHit> {
    let d = norm(dir);
    let mut best: Option<PickHit> = None;
    for e in &world.entities {
        if !e.visible {
            continue;
        }
        let Some(meta) = entity_meta(world, e.id) else { continue };
        let hit = match meta.pick {
            PickShape::Point(_) => None,
            PickShape::Sphere { center, radius } => {
                ray_sphere(origin, d, center, radius).map(|t| (t, "icon"))
            }
            PickShape::Aabb { min, max } => ray_aabb(origin, d, min, max).map(|t| (t, "aabb")),
        };
        let Some((t, via)) = hit else { continue };
        if best.as_ref().map(|b| t < b.distance).unwrap_or(true) {
            best = Some(PickHit {
                entity: e.id,
                distance: t,
                point: [
                    origin[0] + d[0] * t,
                    origin[1] + d[1] * t,
                    origin[2] + d[2] * t,
                ],
                via,
            });
        }
    }
    best
}

/// 调试/日志用：一行摘要。
pub fn meta_line(m: &SceneMeta) -> String {
    let s = [
        m.bounds.max[0] - m.bounds.min[0],
        m.bounds.max[1] - m.bounds.min[1],
        m.bounds.max[2] - m.bounds.min[2],
    ];
    let cam = match &m.camera {
        Some(c) => format!(
            " cam_eye={:.2},{:.2},{:.2} fwd={:.2},{:.2},{:.2} fov={:.1} near={:.2} far={:.1}",
            c.eye[0],
            c.eye[1],
            c.eye[2],
            c.forward()[0],
            c.forward()[1],
            c.forward()[2],
            c.fov_y.to_degrees(),
            c.near,
            c.far
        ),
        None => String::new(),
    };
    format!(
        "#{} {} icon={} overlays={} bounds=({:.2},{:.2},{:.2})..({:.2},{:.2},{:.2}) size=({:.2},{:.2},{:.2}) src={:?} pick={}{}",
        m.entity.as_u64(),
        m.name,
        m.icon.as_str(),
        if m.overlays.is_empty() {
            "-".to_string()
        } else {
            m.overlays
                .iter()
                .map(|o| o.as_str())
                .collect::<Vec<_>>()
                .join("+")
        },
        m.bounds.min[0],
        m.bounds.min[1],
        m.bounds.min[2],
        m.bounds.max[0],
        m.bounds.max[1],
        m.bounds.max[2],
        s[0],
        s[1],
        s[2],
        m.bounds.source,
        match m.pick {
            PickShape::Point(_) => "point",
            PickShape::Sphere { .. } => "icon-sphere",
            PickShape::Aabb { .. } => "aabb",
        },
        cam
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::CameraComp;
    use crate::scene_runtime::SceneRuntime;

    fn rt() -> SceneRuntime {
        let mut rt = SceneRuntime::new("meta");
        let _ = &mut rt;
        rt
    }

    #[test]
    fn empty_object_is_selectable_with_zero_size_bounds() {
        let mut rt = rt();
        let id = rt.new_game_object("空对象", None).unwrap();
        let m = entity_meta(&rt.model.world, id).expect("任意实体都应有元数据");
        assert_eq!(m.icon, IconType::Empty);
        assert!(m.bounds.is_empty(), "空对象包围盒零尺寸");
        assert!(matches!(m.pick, PickShape::Sphere { .. }), "空对象图标可点");
        // 射线正对原点应命中。
        let hit = pick(&rt.model.world, [0.0, 0.0, -5.0], [0.0, 0.0, 1.0]).expect("应命中空对象");
        assert_eq!(hit.entity, id);
    }

    #[test]
    fn camera_bounds_include_icon_and_frustum_and_follow_transform() {
        let mut rt = rt();
        let id = rt.new_game_object("Cam", None).unwrap();
        rt.add_component(id, crate::component::ComponentKind::Camera)
            .unwrap();
        let before = entity_meta(&rt.model.world, id).unwrap();
        let cam0 = before.camera.clone().expect("相机视图");
        assert_eq!(before.icon, IconType::Camera);
        assert!(before.bounds.size()[2] > 100.0, "视锥应撑开包围盒");
        // 口径：bounds 的 far 截断到 200（避免一个相机框住整场），frustum 保留真实 far。
        assert!(
            before.bounds.size()[2] <= 200.0 + 1.0,
            "bounds 的视锥深度按 far=200 截断，实际 {}",
            before.bounds.size()[2]
        );
        let fwd = cam0.forward();
        let far_depth = cam0
            .frustum
            .iter()
            .map(|c| {
                let d = [c[0] - cam0.eye[0], c[1] - cam0.eye[1], c[2] - cam0.eye[2]];
                d[0] * fwd[0] + d[1] * fwd[1] + d[2] * fwd[2]
            })
            .fold(0.0f32, f32::max);
        assert!(
            (far_depth - cam0.far).abs() <= cam0.far * 0.02 + 1e-3,
            "frustum 8 角点应保留真实 far（沿视线的 far 深度 {far_depth} vs far {}）",
            cam0.far
        );

        rt.set_entity_position(id, [10.0, 2.0, -3.0]).unwrap();
        let after = entity_meta(&rt.model.world, id).unwrap();
        let cam1 = after.camera.clone().unwrap();
        assert!((cam1.eye[0] - 10.0).abs() < 1e-5, "相机位置跟 Transform");
        assert_ne!(cam0.eye, cam1.eye);

        // yaw 改变 → 朝向变化。
        let yaw = rt.model.world.get(id).unwrap().transform.yaw;
        rt.model
            .apply(&crate::entity_ui::EntityCommand::SetTransform {
                entity: id,
                pos: [10.0, 2.0, -3.0],
                yaw: yaw + 1.0,
                scale: [1.0, 1.0, 1.0],
            })
            .unwrap();
        let cam2 = entity_meta(&rt.model.world, id).unwrap().camera.unwrap();
        let f1 = cam1.forward();
        let f2 = cam2.forward();
        assert!((f1[0] - f2[0]).abs() > 1e-3 || (f1[2] - f2[2]).abs() > 1e-3, "yaw 改朝向");
    }

    #[test]
    fn terrain_and_cloud_use_volume_bounds() {
        let mut rt = rt();
        let t = rt.new_game_object("地形", None).unwrap();
        rt.add_component(t, crate::component::ComponentKind::Terrain)
            .unwrap();
        let mt = entity_meta(&rt.model.world, t).unwrap();
        assert_eq!(mt.icon, IconType::Terrain);
        assert!(mt.drawable, "地形应可绘制");
        let s = mt.bounds.size();
        assert!((s[0] - 100.0).abs() < 1.0 && (s[2] - 100.0).abs() < 1.0, "默认 100×100: {s:?}");

        let c = rt.new_game_object("云", None).unwrap();
        rt.add_component(c, crate::component::ComponentKind::VolumeCloud)
            .unwrap();
        let mc = entity_meta(&rt.model.world, c).unwrap();
        assert_eq!(mc.icon, IconType::VolumeCloud);
        let s = mc.bounds.size();
        assert!((s[1] - 16.0).abs() < 1e-3, "云高度 = size.y: {s:?}");
    }

    #[test]
    fn script_component_is_an_overlay_not_the_main_icon() {
        let mut rt = rt();
        let id = rt.new_game_object("带脚本", None).unwrap();
        rt.bind_script(id, "noop.becf", "update").unwrap();
        let m = entity_meta(&rt.model.world, id).unwrap();
        assert_eq!(m.icon, IconType::Empty, "脚本不抢主图标");
        assert!(m.overlays.contains(&IconType::Script));
    }

    #[test]
    fn active_scene_camera_prefers_main_then_first() {
        let mut rt = rt();
        let a = rt.new_game_object("A", None).unwrap();
        rt.add_component(a, crate::component::ComponentKind::Camera)
            .unwrap();
        let b = rt.new_game_object("B", None).unwrap();
        rt.add_component(b, crate::component::ComponentKind::Camera)
            .unwrap();
        // 默认两者 main=false → 取第一个 enabled（A）。
        assert_eq!(active_scene_camera(&rt.model.world).unwrap().entity, a);
        // 把 B 设成 main → B 胜出。
        rt.model
            .apply(&crate::entity_ui::EntityCommand::SetComponentProp {
                entity: b,
                kind: crate::component::ComponentKind::Camera,
                index: 0,
                field: "main".into(),
                value: crate::component::FieldValue::Bool(true),
            })
            .unwrap();
        assert_eq!(active_scene_camera(&rt.model.world).unwrap().entity, b);
    }
}
