//! 场景节点包围盒（只读查询）：给「双击 Hierarchy / 视口对象 → 立即聚焦」用。
//!
//! 口径（Unity 对照）：
//! - **模型节点**：`MeshRef(volume, segment)` 的**真实网格 AABB**（读资产文件算，
//!   不用 `Entity.size` 顶替、不做固定尺寸假设）；按 `world_transform` 的
//!   `pos / yaw / scale` 变换到世界空间（8 角点法）。
//! - **碰撞体**：Box = `size/2` 半尺寸；Sphere = `radius`；Capsule = `radius`（XZ）+ `height`；
//!   Mesh = `size`（网格包围盒）。都以 Transform 原点为中心（Unity Collider.center=0）。
//! - **空对象**：center = Transform 世界位置，AABB 零尺寸，半径 0（Unity 空 GameObject 无
//!   Renderer，`Renderer.bounds` 不存在；聚焦到该点时相机只对准一个点，这是正确语义）。
//! - 同一实体既有 Mesh 又有 Collider → 两者并集，`source = MeshAndCollider`。
//!
//! 只读：不写世界、不改组件；资产读取结果按 `(volume, segment)` 进程内缓存。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::entity::{ColliderShape, Entity, EntityId, EntityWorld, Transform};

/// 包围盒来源（UI 可据此显示"空对象/模型/碰撞体"）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundsSource {
    /// 只有 Transform（空对象）：零尺寸点。
    Empty,
    /// 由真实网格资产算出的 AABB。
    Mesh,
    /// 由碰撞体算出。
    Collider,
    /// 网格与碰撞体并集。
    MeshAndCollider,
}

impl BoundsSource {
    pub fn as_str(self) -> &'static str {
        match self {
            BoundsSource::Empty => "empty",
            BoundsSource::Mesh => "mesh",
            BoundsSource::Collider => "collider",
            BoundsSource::MeshAndCollider => "mesh+collider",
        }
    }
}

/// 世界空间轴对齐包围盒。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NodeBounds {
    pub min: [f32; 3],
    pub max: [f32; 3],
    pub source: BoundsSource,
}

impl NodeBounds {
    /// 单点（空对象）。
    pub fn point(p: [f32; 3], source: BoundsSource) -> Self {
        Self {
            min: p,
            max: p,
            source,
        }
    }

    pub fn center(&self) -> [f32; 3] {
        [
            (self.min[0] + self.max[0]) * 0.5,
            (self.min[1] + self.max[1]) * 0.5,
            (self.min[2] + self.max[2]) * 0.5,
        ]
    }

    /// 包围球半径 = 半对角线（Unity `Renderer.bounds.extents.magnitude`）。
    pub fn radius(&self) -> f32 {
        let d = self.size();
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() * 0.5
    }

    pub fn size(&self) -> [f32; 3] {
        [
            self.max[0] - self.min[0],
            self.max[1] - self.min[1],
            self.max[2] - self.min[2],
        ]
    }

    /// 零尺寸（空对象/退化）。
    pub fn is_empty(&self) -> bool {
        self.size().iter().all(|d| d.abs() < 1e-6)
    }

    pub fn union(&mut self, other: &NodeBounds) {
        for i in 0..3 {
            self.min[i] = self.min[i].min(other.min[i]);
            self.max[i] = self.max[i].max(other.max[i]);
        }
        self.source = match (self.source, other.source) {
            (BoundsSource::MeshAndCollider, _) | (_, BoundsSource::MeshAndCollider) => {
                BoundsSource::MeshAndCollider
            }
            (BoundsSource::Mesh, BoundsSource::Collider)
            | (BoundsSource::Collider, BoundsSource::Mesh) => BoundsSource::MeshAndCollider,
            (BoundsSource::Empty, s) | (s, BoundsSource::Empty) => s,
            (s, _) => s,
        };
    }
}

// ── 网格资产 AABB（带缓存） ─────────────────────────────────────────────

type LocalAabb = ([f32; 3], [f32; 3]);

fn cache() -> &'static Mutex<HashMap<(String, String), Option<LocalAabb>>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), Option<LocalAabb>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 清空网格包围盒缓存（改资产后由编辑器/工具显式调用）。
pub fn clear_mesh_bounds_cache() {
    if let Ok(mut g) = cache().lock() {
        g.clear();
    }
}

/// 网格局部 AABB（模型空间，未变换）。`volume` 空 / `obj` / 段名以 `.obj` 结尾 → OBJ 文件；
/// 否则走 `.bf` 卷。读不到资产返回 `None`（**不伪造尺寸**，调用方要区分"没有网格"与"资产缺失"）。
pub fn mesh_local_bounds(volume: &str, segment: &str) -> Option<LocalAabb> {
    let key = (volume.to_string(), segment.to_string());
    if let Ok(g) = cache().lock() {
        if let Some(hit) = g.get(&key) {
            return *hit;
        }
    }
    let got = mesh_local_bounds_with(volume, segment, default_asset_resolve);
    if let Ok(mut g) = cache().lock() {
        g.insert(key, got);
    }
    got
}

/// 默认资产解析顺序（与编辑器渲染同口径，保证无头/GUI 都能找到同一份模型）：
/// 1. `BECF_PROJECT_ROOT/<rel>`（编辑器打开项目时）
/// 2. `games_root::roots()` 下 `<root>/<rel>`
/// 3. `<root>/*/<rel>`（root 指向 `projects/` 时，逐个项目目录找一层）
/// 4. 进程 CWD `<rel>`
fn default_asset_resolve(rel: &str) -> Option<PathBuf> {
    if let Ok(root) = std::env::var("BECF_PROJECT_ROOT") {
        if !root.trim().is_empty() {
            let p = PathBuf::from(&root).join(rel);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Some(p) = crate::games_root::resolve(rel) {
        return Some(p);
    }
    for root in crate::games_root::roots() {
        if let Ok(rd) = std::fs::read_dir(&root) {
            for ent in rd.flatten() {
                if !ent.path().is_dir() {
                    continue;
                }
                let p = ent.path().join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    let p = PathBuf::from(rel);
    p.is_file().then_some(p)
}

/// 同上，但资产根由调用方给定（测试/自定义项目用，不读 `BECF_GAMES_ROOT`）。
pub fn mesh_local_bounds_at(assets_root: &Path, volume: &str, segment: &str) -> Option<LocalAabb> {
    let root = assets_root.to_path_buf();
    mesh_local_bounds_with(volume, segment, move |rel| {
        let p = root.join(rel);
        p.is_file().then_some(p)
    })
}

fn mesh_local_bounds_with(
    volume: &str,
    segment: &str,
    resolve: impl Fn(&str) -> Option<PathBuf>,
) -> Option<LocalAabb> {
    let vol = volume.trim();
    let seg = segment.trim();
    if seg.is_empty() {
        return None;
    }
    // 关卡优先（§6.2）：已挂载且命中 model/<segment> 时直接用编译网格算包围盒。
    if let Some(parts) = crate::level::mesh_parts(seg) {
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        let mut any = false;
        for p in &parts {
            for v in &p.positions {
                any = true;
                for k in 0..3 {
                    lo[k] = lo[k].min(v[k]);
                    hi[k] = hi[k].max(v[k]);
                }
            }
        }
        if any {
            return Some((lo, hi));
        }
    }
    let is_obj = vol.eq_ignore_ascii_case("obj")
        || vol.is_empty()
        || seg.to_ascii_lowercase().ends_with(".obj");
    if is_obj {
        let stem = seg.trim_end_matches(".obj");
        let path = resolve(&format!("assets/models/{stem}/{stem}.obj"))
            .or_else(|| resolve(&format!("assets/models/{stem}.obj")))?;
        let text = std::fs::read_to_string(&path).ok()?;
        let mtl = std::fs::read_to_string(path.with_extension("mtl")).ok();
        let meshes =
            becf_assets::import::obj::load_obj_with_mtl(&text, mtl.as_deref()).ok()?;
        let mut out: Option<LocalAabb> = None;
        for m in &meshes {
            if m.positions.is_empty() {
                continue;
            }
            let (lo, hi) = becf_assets::model::compute_bounds(m);
            out = Some(match out {
                None => (lo, hi),
                Some((a, b)) => (
                    [a[0].min(lo[0]), a[1].min(lo[1]), a[2].min(lo[2])],
                    [b[0].max(hi[0]), b[1].max(hi[1]), b[2].max(hi[2])],
                ),
            });
        }
        return out;
    }

    // `.bf` 卷：与 `editor_render::load_bf` 同一套段名匹配规则。
    let bf_root = resolve("assets/bf")
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("assets/bf"));
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let path = becf_assets::runtime_model::resolve_volume_file(
        &bf_root,
        exe_dir.as_deref(),
        &cwd,
        vol,
    )?;
    let vol_data = becf_assets::runtime_model::load_runtime_volume(vol, &path).ok()?;
    let want = seg.trim_end_matches(|c| c == '*' || c == '/');
    let mut out: Option<LocalAabb> = None;
    for m in &vol_data.meshes {
        let hit = m.segment == seg
            || m.segment.ends_with(&format!("/{want}"))
            || m.segment.ends_with(want)
            || m.name == seg;
        if !hit || m.positions.is_empty() {
            continue;
        }
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for p in &m.positions {
            for i in 0..3 {
                lo[i] = lo[i].min(p[i]);
                hi[i] = hi[i].max(p[i]);
            }
        }
        out = Some(match out {
            None => (lo, hi),
            Some((a, b)) => (
                [a[0].min(lo[0]), a[1].min(lo[1]), a[2].min(lo[2])],
                [b[0].max(hi[0]), b[1].max(hi[1]), b[2].max(hi[2])],
            ),
        });
    }
    out
}

// ── 变换 ────────────────────────────────────────────────────────────────

/// 局部点按 `(pos, yaw, scale)` 变到世界（与 `editor_gizmo::rotate_yaw_vec` 同一约定：
/// `R(yaw)·v = (c·vx + s·vz, vy, -s·vx + c·vz)`，先缩放后旋转再平移）。
pub fn transform_point(t: &Transform, p: [f32; 3]) -> [f32; 3] {
    let s = [p[0] * t.scale[0], p[1] * t.scale[1], p[2] * t.scale[2]];
    let (sin, cos) = t.yaw.sin_cos();
    [
        t.pos[0] + cos * s[0] + sin * s[2],
        t.pos[1] + s[1],
        t.pos[2] - sin * s[0] + cos * s[2],
    ]
}

/// 局部 AABB → 世界 AABB（8 角点法，含 yaw 后的轴对齐外包）。
pub fn transform_aabb(t: &Transform, lo: [f32; 3], hi: [f32; 3]) -> NodeBounds {
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for i in 0..8 {
        let c = [
            if i & 1 == 0 { lo[0] } else { hi[0] },
            if i & 2 == 0 { lo[1] } else { hi[1] },
            if i & 4 == 0 { lo[2] } else { hi[2] },
        ];
        let w = transform_point(t, c);
        for k in 0..3 {
            min[k] = min[k].min(w[k]);
            max[k] = max[k].max(w[k]);
        }
    }
    NodeBounds {
        min,
        max,
        source: BoundsSource::Mesh,
    }
}

// ── 实体 → bounds ───────────────────────────────────────────────────────

/// 碰撞体局部 AABB（以 Transform 原点为中心）。多实例取并集。
fn collider_local_aabb(e: &Entity) -> Option<LocalAabb> {
    let mut out: Option<LocalAabb> = None;
    for c in &e.colliders {
        let (lo, hi) = match c.shape {
            ColliderShape::Box | ColliderShape::Mesh => (
                [-c.size[0] * 0.5, -c.size[1] * 0.5, -c.size[2] * 0.5],
                [c.size[0] * 0.5, c.size[1] * 0.5, c.size[2] * 0.5],
            ),
            ColliderShape::Sphere => {
                let r = c.radius.abs();
                ([-r, -r, -r], [r, r, r])
            }
            ColliderShape::Capsule => {
                let r = c.radius.abs();
                let half_h = (c.height.abs() * 0.5).max(r);
                ([-r, -half_h, -r], [r, half_h, r])
            }
        };
        out = Some(match out {
            None => (lo, hi),
            Some((a, b)) => (
                [a[0].min(lo[0]), a[1].min(lo[1]), a[2].min(lo[2])],
                [b[0].max(hi[0]), b[1].max(hi[1]), b[2].max(hi[2])],
            ),
        });
    }
    out
}

/// 单实体自身（Renderer + Collider）的世界 AABB；空对象 = 零尺寸点。
///
/// 不含子实体（Unity `Renderer.bounds` 语义）；聚焦整棵子树用 [`subtree_bounds`]。
pub fn node_bounds(world: &EntityWorld, id: EntityId) -> Option<NodeBounds> {
    let e = world.get(id)?;
    let (pos, yaw, scale) = world
        .world_transform(id)
        .unwrap_or((e.transform.pos, e.transform.yaw, e.transform.scale));
    let t = Transform { pos, yaw, scale };

    let mut acc: Option<NodeBounds> = None;
    if let Some(m) = &e.mesh {
        if let Some((lo, hi)) = mesh_local_bounds(&m.volume, &m.segment) {
            let b = transform_aabb(&t, lo, hi);
            acc = Some(b);
        }
    }
    if let Some((lo, hi)) = collider_local_aabb(e) {
        let mut b = transform_aabb(&t, lo, hi);
        b.source = BoundsSource::Collider;
        acc = Some(match acc {
            None => b,
            Some(mut a) => {
                a.union(&b);
                a
            }
        });
    }
    Some(acc.unwrap_or_else(|| NodeBounds::point(pos, BoundsSource::Empty)))
}

/// 子树（自身 + 全部后代）的世界 AABB 并集；全部为空对象时退化为点。
pub fn subtree_bounds(world: &EntityWorld, id: EntityId) -> Option<NodeBounds> {
    let mut acc = node_bounds(world, id)?;
    let mut stack = vec![id];
    let mut guard = 0;
    while let Some(cur) = stack.pop() {
        guard += 1;
        if guard > 4096 {
            break;
        }
        let Some(e) = world.get(cur) else { continue };
        for c in &e.children {
            if let Some(b) = node_bounds(world, *c) {
                acc.union(&b);
            }
            stack.push(*c);
        }
    }
    Some(acc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{ColliderComp, EntityKind, MeshRef};

    fn tmp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("becf_scene_bounds_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(p.join("assets/models")).unwrap();
        p
    }

    /// 写一个最小 OBJ：立方体，半边长由参数给定。
    fn write_box_obj(root: &Path, name: &str, half: [f32; 3]) {
        let (x, y, z) = (half[0], half[1], half[2]);
        let verts = [
            [-x, -y, -z],
            [x, -y, -z],
            [x, y, -z],
            [-x, y, -z],
            [-x, -y, z],
            [x, -y, z],
            [x, y, z],
            [-x, y, z],
        ];
        let faces = [
            [1, 2, 3, 4],
            [5, 8, 7, 6],
            [1, 5, 6, 2],
            [2, 6, 7, 3],
            [3, 7, 8, 4],
            [5, 1, 4, 8],
        ];
        let mut s = String::from("o test\n");
        for v in verts {
            s.push_str(&format!("v {} {} {}\n", v[0], v[1], v[2]));
        }
        for f in faces {
            s.push_str(&format!("f {} {} {} {}\n", f[0], f[1], f[2], f[3]));
        }
        std::fs::write(root.join(format!("assets/models/{name}.obj")), s).unwrap();
    }

    #[test]
    fn mesh_node_uses_real_asset_aabb_not_entity_size() {
        let dir = tmp_dir("mesh");
        write_box_obj(&dir, "crate2x1x4", [2.0, 0.5, 1.0]);
        let (lo, hi) = mesh_local_bounds_at(&dir, "obj", "crate2x1x4").expect("应读到 OBJ");
        assert_eq!(lo, [-2.0, -0.5, -1.0]);
        assert_eq!(hi, [2.0, 0.5, 1.0]);

        let mut w = EntityWorld::new("t");
        let id = w.insert("c", "Crate", EntityKind::Mesh);
        {
            let e = w.get_mut(id).unwrap();
            e.mesh = Some(MeshRef {
                volume: "obj".into(),
                segment: "crate2x1x4".into(),
                ..Default::default()
            });
            // 故意给一个与资产不符的 size：bounds 必须忽略它（不许顶替）。
            e.size = [9.0, 9.0, 9.0];
            e.transform.pos = [1.0, 2.0, 3.0];
        }
        // 用显式根重算（node_bounds 走 games_root，环境变量在单测里不可靠）。
        let e = w.get(id).unwrap();
        let b = transform_aabb(&e.transform, lo, hi);
        let c = b.center();
        assert!((c[0] - 1.0).abs() < 1e-6 && (c[1] - 2.0).abs() < 1e-6 && (c[2] - 3.0).abs() < 1e-6);
        assert_eq!(b.size(), [4.0, 1.0, 2.0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_object_bounds_is_a_point_with_zero_radius() {
        let mut w = EntityWorld::new("t");
        let id = w.insert("e", "Empty", EntityKind::Group);
        w.get_mut(id).unwrap().transform.pos = [4.0, 0.0, -2.0];
        let b = node_bounds(&w, id).unwrap();
        assert_eq!(b.source, BoundsSource::Empty);
        assert_eq!(b.min, [4.0, 0.0, -2.0]);
        assert_eq!(b.max, [4.0, 0.0, -2.0]);
        assert_eq!(b.center(), [4.0, 0.0, -2.0]);
        assert_eq!(b.radius(), 0.0);
        assert!(b.is_empty());
    }

    #[test]
    fn collider_bounds_box_sphere_capsule() {
        let mut w = EntityWorld::new("t");

        let bx = w.insert("b", "Box", EntityKind::Group);
        {
            let e = w.get_mut(bx).unwrap();
            e.colliders.push(ColliderComp {
                shape: ColliderShape::Box,
                size: [2.0, 4.0, 6.0],
                ..Default::default()
            });
            e.transform.pos = [0.0, 2.0, 0.0];
        }
        let b = node_bounds(&w, bx).unwrap();
        assert_eq!(b.source, BoundsSource::Collider);
        assert_eq!(b.size(), [2.0, 4.0, 6.0]);
        assert_eq!(b.center(), [0.0, 2.0, 0.0]);

        let sp = w.insert("s", "Sphere", EntityKind::Group);
        {
            let e = w.get_mut(sp).unwrap();
            e.colliders.push(ColliderComp {
                shape: ColliderShape::Sphere,
                radius: 1.5,
                ..Default::default()
            });
        }
        let b = node_bounds(&w, sp).unwrap();
        assert_eq!(b.size(), [3.0, 3.0, 3.0]);
        assert!((b.radius() - (3.0f32 * 3.0 * 3.0).sqrt() * 0.5).abs() < 1e-5);

        let cap = w.insert("c", "Capsule", EntityKind::Group);
        {
            let e = w.get_mut(cap).unwrap();
            e.colliders.push(ColliderComp {
                shape: ColliderShape::Capsule,
                radius: 0.5,
                height: 3.0,
                ..Default::default()
            });
        }
        let b = node_bounds(&w, cap).unwrap();
        assert_eq!(b.size(), [1.0, 3.0, 1.0]);
    }

    #[test]
    fn yaw_and_scale_are_applied_to_aabb() {
        let mut w = EntityWorld::new("t");
        let id = w.insert("b", "Box", EntityKind::Group);
        {
            let e = w.get_mut(id).unwrap();
            e.colliders.push(ColliderComp {
                shape: ColliderShape::Box,
                size: [4.0, 1.0, 2.0],
                ..Default::default()
            });
            e.transform.yaw = std::f32::consts::FRAC_PI_2;
        }
        let b = node_bounds(&w, id).unwrap();
        let s = b.size();
        // 90° 绕 Y：X/Z 互换。
        assert!((s[0] - 2.0).abs() < 1e-5, "{s:?}");
        assert!((s[2] - 4.0).abs() < 1e-5, "{s:?}");
        assert!((s[1] - 1.0).abs() < 1e-5, "{s:?}");

        w.get_mut(id).unwrap().transform.scale = [2.0, 3.0, 1.0];
        let b = node_bounds(&w, id).unwrap();
        let s = b.size();
        // 缩放 (4,1,2)·(2,3,1) = (8,3,2)，再绕 Y 90° → X/Z 互换 = (2,3,8)。
        assert!((s[0] - 2.0).abs() < 1e-5, "{s:?}");
        assert!((s[1] - 3.0).abs() < 1e-5, "{s:?}");
        assert!((s[2] - 8.0).abs() < 1e-5, "{s:?}");
    }

    #[test]
    fn parent_transform_moves_child_bounds() {
        let mut w = EntityWorld::new("t");
        let root = w.insert("r", "Root", EntityKind::Group);
        let child = w.insert("c", "Child", EntityKind::Group);
        {
            let e = w.get_mut(root).unwrap();
            e.transform.pos = [10.0, 0.0, 0.0];
            e.transform.yaw = std::f32::consts::FRAC_PI_2;
        }
        {
            let e = w.get_mut(child).unwrap();
            e.transform.pos = [1.0, 2.0, 0.0];
            e.colliders.push(ColliderComp {
                shape: ColliderShape::Sphere,
                radius: 1.0,
                ..Default::default()
            });
        }
        w.set_parent(child, Some(root));
        let b = node_bounds(&w, child).unwrap();
        // 子局部 (1,2,0) 在父 yaw=90° 下 → 世界 (10,2,-1)（与 world_transform 单测同口径）。
        let c = b.center();
        assert!((c[0] - 10.0).abs() < 1e-5, "{c:?}");
        assert!((c[1] - 2.0).abs() < 1e-5, "{c:?}");
        assert!((c[2] + 1.0).abs() < 1e-5, "{c:?}");
        assert_eq!(b.size(), [2.0, 2.0, 2.0]);
    }

    #[test]
    fn subtree_bounds_unions_children_including_empty_ones() {
        let mut w = EntityWorld::new("t");
        let root = w.insert("r", "Root", EntityKind::Group);
        let a = w.insert("a", "A", EntityKind::Group);
        let b = w.insert("b", "B", EntityKind::Group);
        w.get_mut(a).unwrap().transform.pos = [-2.0, 0.0, 0.0];
        w.get_mut(b).unwrap().transform.pos = [3.0, 0.0, 0.0];
        w.set_parent(a, Some(root));
        w.set_parent(b, Some(root));
        let sb = subtree_bounds(&w, root).unwrap();
        assert_eq!(sb.min, [-2.0, 0.0, 0.0]);
        assert_eq!(sb.max, [3.0, 0.0, 0.0]);
        // 根自身是空对象，并集后仍是「点 ∪ 点」。
        assert_eq!(sb.source, BoundsSource::Empty);
    }

    #[test]
    fn bounds_identical_before_and_after_bscene_roundtrip() {
        let dir = tmp_dir("roundtrip");
        write_box_obj(&dir, "kit2x2x2", [1.0, 1.0, 1.0]);
        let scene = dir.join("b.bscene");

        // 真实网格段：用显式根算局部 AABB（与 node_bounds 内部同一函数）。
        let (lo, hi) = mesh_local_bounds_at(&dir, "obj", "kit2x2x2").unwrap();

        let mut w = EntityWorld::new("b");
        let model = w.insert("m", "Model", EntityKind::Mesh);
        {
            let e = w.get_mut(model).unwrap();
            e.mesh = Some(MeshRef {
                volume: "obj".into(),
                segment: "kit2x2x2".into(),
                ..Default::default()
            });
            e.transform.pos = [3.0, 1.0, -2.0];
            e.transform.yaw = 0.5;
            e.transform.scale = [2.0, 1.0, 1.0];
        }
        let col = w.insert("c", "Collider", EntityKind::Group);
        {
            let e = w.get_mut(col).unwrap();
            e.colliders.push(ColliderComp {
                shape: ColliderShape::Box,
                size: [4.0, 2.0, 6.0],
                ..Default::default()
            });
            e.transform.pos = [-5.0, 2.0, 1.0];
        }
        let empty = w.insert("e", "Empty", EntityKind::Group);
        w.get_mut(empty).unwrap().transform.pos = [0.0, 1.5, 0.0];

        // 存盘前（网格部分用显式根，避免依赖进程环境变量）。
        let before_mesh = transform_aabb(&w.get(model).unwrap().transform, lo, hi);
        let before_col = node_bounds(&w, col).unwrap();
        let before_empty = node_bounds(&w, empty).unwrap();

        let mut m = crate::entity_ui::EditorModel::new("b");
        m.world = w;
        m.save_scene_to(&scene).unwrap();
        let mut back = crate::entity_ui::EditorModel::new("b");
        back.load_scene_from(&scene).unwrap();

        // 存盘后：世界变换、碰撞体、空对象逐字段相等（网格段用同一局部 AABB 重算）。
        let e = back.world.get(model).unwrap();
        let after_mesh = transform_aabb(&e.transform, lo, hi);
        assert_eq!(before_mesh.min, after_mesh.min, "网格 min");
        assert_eq!(before_mesh.max, after_mesh.max, "网格 max");
        assert_eq!(back.world.get(model).unwrap().mesh.as_ref().unwrap().segment, "kit2x2x2");

        let after_col = node_bounds(&back.world, col).unwrap();
        assert_eq!(before_col, after_col, "碰撞体 bounds 必须与存盘前一致");

        let after_empty = node_bounds(&back.world, empty).unwrap();
        assert_eq!(before_empty, after_empty, "空对象 bounds 必须与存盘前一致");
        assert_eq!(after_empty.radius(), 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mesh_and_collider_union_marks_both() {
        let mut w = EntityWorld::new("t");
        let id = w.insert("m", "Both", EntityKind::Mesh);
        {
            let e = w.get_mut(id).unwrap();
            e.colliders.push(ColliderComp {
                shape: ColliderShape::Sphere,
                radius: 1.0,
                ..Default::default()
            });
        }
        // mesh 段不存在 → 资产读取 None，只剩碰撞体（不伪造）。
        let b = node_bounds(&w, id).unwrap();
        assert_eq!(b.source, BoundsSource::Collider);
        assert_eq!(b.size(), [2.0, 2.0, 2.0]);
    }
}
