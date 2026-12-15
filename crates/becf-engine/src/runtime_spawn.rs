//! 运行期程序化生成（P0-E）：脚本通过宿主 API 生成**空对象 / 摄像机 / 地形 / 体积云**。
//!
//! 口径：
//! * 生成对象是**真实实体**（`EntityWorld` 一份数据，与编辑器同类型），带
//!   `Transform` + 对应组件；脚本拿到的返回值就是 `EntityId`（`Value::Num`，`f64`），
//!   可继续 `set_pos/set_yaw/set_scale/add_component/bind_script`。
//! * 地形：只写 `TerrainComp`（尺寸/分段/高度/种子/频率），网格由
//!   [`crate::terrain_mesh`] 按参数确定性生成——**真实三角网格**，不需要磁盘资产。
//! * 体积云：只写 `VolumeCloudComp`（范围/密度/颜色/风/种子），渲染由
//!   [`crate::cloud_volume`] 走 GPU 片层加法积分（质量档 L0，无 CPU 兜底）。
//! * 生成对象 `runtime_only=true`：默认**不写回** `.bscene`（`scene_io::SaveOptions`），
//!   Play 结束由 `SceneRuntime::stop` 按快照恢复。
//! * 每次生成都写一行 `t=spawn` 运行日志：顺序 / 脚本 / 类型 / 名字 / EntityId /
//!   组件 / 世界坐标 / 参数。

use std::path::{Path, PathBuf};

use crate::entity::{CameraComp, EntityId, EntityKind, EntityWorld, TerrainComp, VolumeCloudComp};

/// 一条生成记录（运行期清单；不参与初始场景序列化）。
#[derive(Clone, Debug)]
pub struct SpawnRecord {
    pub order: u32,
    pub script: String,
    pub name: String,
    /// `empty` / `camera` / `terrain` / `volume_cloud`
    pub kind: String,
    pub entity: EntityId,
    pub components: Vec<String>,
    pub pos: [f32; 3],
    pub yaw: f32,
    pub params: Vec<(String, String)>,
}

/// 运行期生成登记簿。
#[derive(Clone, Debug, Default)]
pub struct SpawnLog {
    pub records: Vec<SpawnRecord>,
}

impl SpawnLog {
    pub fn push(&mut self, mut r: SpawnRecord) -> u32 {
        r.order = self.records.len() as u32 + 1;
        let order = r.order;
        crate::runlog::event(
            "spawn",
            &[
                ("order", order.to_string()),
                ("script", r.script.clone()),
                ("name", r.name.clone()),
                ("type", r.kind.clone()),
                ("entity", format!("#{}", r.entity.0)),
                ("components", r.components.join(",")),
                (
                    "pos",
                    format!("{:.3},{:.3},{:.3}", r.pos[0], r.pos[1], r.pos[2]),
                ),
                ("yaw", format!("{:.4}", r.yaw)),
                (
                    "params",
                    r.params
                        .iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
            ],
        );
        self.records.push(r);
        order
    }

    /// 只保留前 `n` 条（Play 快照恢复时回退运行期清单）。
    pub fn truncate(&mut self, n: usize) {
        self.records.truncate(n);
    }

    pub fn count_of(&self, kind: &str) -> usize {
        self.records.iter().filter(|r| r.kind == kind).count()
    }
}

/// 实体名 → 唯一 scene_id（运行时对象不会进 `.bscene`，但仍需唯一身份）。
fn scene_id_of(world: &EntityWorld, name: &str, kind: &str) -> String {
    let base = format!("rt_{kind}_{}", slug(name));
    if world.by_scene_id(&base).is_none() {
        return base;
    }
    for n in 2..10_000 {
        let cand = format!("{base}_{n}");
        if world.by_scene_id(&cand).is_none() {
            return cand;
        }
    }
    base
}

pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else if (c as u32) > 0x2E80 {
            out.push(c);
        }
    }
    if out.is_empty() {
        "gen".to_string()
    } else {
        out
    }
}

/// 生成空对象（只有 Transform，可继续挂组件/脚本）。
pub fn spawn_empty(
    world: &mut EntityWorld,
    script: &str,
    spawns: &mut SpawnLog,
    name: &str,
    pos: [f32; 3],
) -> EntityId {
    let sid = scene_id_of(world, name, "empty");
    let eid = world.alloc(&sid, name, EntityKind::Group);
    if let Some(e) = world.get_mut(eid) {
        e.transform.pos = pos;
        e.runtime_only = true;
    }
    spawns.push(SpawnRecord {
        order: 0,
        script: script.to_string(),
        name: name.to_string(),
        kind: "empty".into(),
        entity: eid,
        components: vec!["Transform".into()],
        pos,
        yaw: 0.0,
        params: Vec::new(),
    });
    eid
}

/// 生成地形实体（`Transform` + `Terrain`，网格由 `terrain_mesh` 生成）。
pub fn spawn_terrain(
    world: &mut EntityWorld,
    script: &str,
    spawns: &mut SpawnLog,
    name: &str,
    pos: [f32; 3],
    size: [f32; 2],
    segments: i32,
    height_scale: f32,
    seed: u32,
) -> EntityId {
    let seg = segments.clamp(4, 256);
    let sid = scene_id_of(world, name, "terrain");
    let eid = world.alloc(&sid, name, EntityKind::Mesh);
    let comp = TerrainComp {
        size: [size[0].max(0.1), size[1].max(0.1)],
        segments: seg,
        height_scale,
        texture: String::new(),
        height_seed: seed,
        noise_scale: TerrainComp::default().noise_scale,
        height_offset: 0.0,
        enabled: true,
    };
    if let Some(e) = world.get_mut(eid) {
        e.transform.pos = pos;
        e.runtime_only = true;
        e.terrains.push(comp.clone());
        e.size = [comp.size[0], height_scale.abs().max(0.1), comp.size[1]];
    }
    let mesh = crate::terrain_mesh::build_cached(&comp);
    spawns.push(SpawnRecord {
        order: 0,
        script: script.to_string(),
        name: name.to_string(),
        kind: "terrain".into(),
        entity: eid,
        components: vec!["Transform".into(), "Terrain".into()],
        pos,
        yaw: 0.0,
        params: vec![
            ("size".into(), format!("{},{}", comp.size[0], comp.size[1])),
            ("segments".into(), seg.to_string()),
            ("height_scale".into(), format!("{height_scale}")),
            ("seed".into(), seed.to_string()),
            (
                "mesh".into(),
                format!(
                    "procedural verts={} tris={}",
                    mesh.positions.len(),
                    mesh.tri_count()
                ),
            ),
        ],
    });
    eid
}

/// 生成摄像机实体（`Transform` + `Camera`；`main` 默认 false，不抢编辑器相机）。
pub fn spawn_camera(
    world: &mut EntityWorld,
    script: &str,
    spawns: &mut SpawnLog,
    name: &str,
    pos: [f32; 3],
    yaw: f32,
    fov_deg: f32,
) -> EntityId {
    let sid = scene_id_of(world, name, "camera");
    let eid = world.alloc(&sid, name, EntityKind::Camera);
    let fov = fov_deg.clamp(1.0, 179.0).to_radians();
    if let Some(e) = world.get_mut(eid) {
        e.transform.pos = pos;
        e.transform.yaw = yaw;
        e.runtime_only = true;
        e.cameras.push(CameraComp {
            main: false,
            fov_y: fov,
            // P0-F：视图由 Transform 推导，这里不写 eye/target 覆盖。
            eye: None,
            target: None,
            ..CameraComp::default()
        });
    }
    let c = world
        .get(eid)
        .and_then(|e| e.cameras.first().cloned())
        .unwrap_or_default();
    spawns.push(SpawnRecord {
        order: 0,
        script: script.to_string(),
        name: name.to_string(),
        kind: "camera".into(),
        entity: eid,
        components: vec!["Transform".into(), "Camera".into()],
        pos,
        yaw,
        params: vec![
            ("fov".into(), format!("{fov_deg}")),
            ("near".into(), format!("{}", c.near)),
            ("far".into(), format!("{}", c.far)),
            ("main".into(), "false".into()),
        ],
    });
    eid
}

/// 生成体积云实体（`Transform` + `VolumeCloud`；GPU 片层积分，L0 档）。
#[allow(clippy::too_many_arguments)]
pub fn spawn_volume_cloud(
    world: &mut EntityWorld,
    script: &str,
    spawns: &mut SpawnLog,
    name: &str,
    center: [f32; 3],
    size: [f32; 3],
    density: f32,
    color: u32,
    wind: [f32; 3],
    seed: u32,
) -> EntityId {
    let sid = scene_id_of(world, name, "cloud");
    let eid = world.alloc(&sid, name, EntityKind::Mesh);
    let comp = VolumeCloudComp {
        size: [size[0].max(0.1), size[1].max(0.1), size[2].max(0.1)],
        density: density.clamp(0.0, 1.0),
        color,
        wind,
        seed,
        enabled: true,
    };
    if let Some(e) = world.get_mut(eid) {
        e.transform.pos = center;
        e.runtime_only = true;
        e.clouds.push(comp.clone());
        e.size = comp.size;
    }
    spawns.push(SpawnRecord {
        order: 0,
        script: script.to_string(),
        name: name.to_string(),
        kind: "volume_cloud".into(),
        entity: eid,
        components: vec!["Transform".into(), "VolumeCloud".into()],
        pos: center,
        yaw: 0.0,
        params: vec![
            (
                "size".into(),
                format!(
                    "{:.2},{:.2},{:.2}",
                    comp.size[0], comp.size[1], comp.size[2]
                ),
            ),
            ("density".into(), format!("{:.2}", comp.density)),
            ("color".into(), format!("{:06x}", comp.color)),
            (
                "wind".into(),
                format!("{:.2},{:.2},{:.2}", comp.wind[0], comp.wind[1], comp.wind[2]),
            ),
            ("seed".into(), seed.to_string()),
            ("tier".into(), crate::cloud_volume::QUALITY_TIER.into()),
        ],
    });
    eid
}

/// 以场景中已有实体为模板实例化一棵子树（管道/子弹/敌人对象池的“新建”路径）。
///
/// * 模板可以是编辑期实体，也可以是运行期 `spawn_empty` 建的原型（`include_runtime`）；
/// * 实例根与整棵子树都标 `runtime_only`（默认不写回 `.bscene`，Stop 随快照回滚）；
/// * 根位置设为 `pos`，返回根 `EntityId`；模板不存在/实例化失败返回 `Err`。
pub fn spawn_template(
    world: &mut EntityWorld,
    script: &str,
    spawns: &mut SpawnLog,
    template: EntityId,
    name: &str,
    pos: [f32; 3],
) -> Result<EntityId, String> {
    let prefab = crate::prefab::Prefab::from_world_opts(world, template, true)?;
    let root = prefab.instantiate(world, None)?;
    // 标记整棵子树为运行期对象（存盘时逐实体跳过）。
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if let Some(e) = world.get_mut(id) {
            e.runtime_only = true;
            if id == root {
                e.transform.pos = pos;
                if !name.trim().is_empty() {
                    e.name = name.trim().to_string();
                }
            }
            for child in &world.entities {
                if child.parent == Some(id) {
                    stack.push(child.id);
                }
            }
        }
    }
    let display = if name.trim().is_empty() {
        prefab.name.clone()
    } else {
        name.trim().to_string()
    };
    let comps = world
        .get(root)
        .map(|e| {
            crate::component::list(e)
                .iter()
                .map(|c| c.kind.as_str().to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    spawns.push(SpawnRecord {
        order: 0,
        script: script.to_string(),
        name: display,
        kind: "template".into(),
        entity: root,
        components: comps,
        pos,
        yaw: 0.0,
        params: vec![("template".into(), format!("#{}", template.0))],
    });
    Ok(root)
}

/// 由 look-at 反解 (yaw, pitch)：yaw = atan2(dx, dz)，pitch = asin(dy/len)。
///
/// 保留该 API 供无头 op/运行日志复用（P0-F 之后相机视图本身只由 Transform 推导）。
pub fn yaw_pitch_from_look(eye: [f32; 3], target: [f32; 3]) -> (f32, f32) {
    let d = [target[0] - eye[0], target[1] - eye[1], target[2] - eye[2]];
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-6);
    if d[0].abs() < 1e-6 && d[2].abs() < 1e-6 && d[1].abs() < 1e-6 {
        return (0.0, 0.0);
    }
    // 与 `CameraView::from_entity` 同一口径：pitch 正 = 低头 ⇒ pitch = asin(-dy)。
    (d[0].atan2(d[2]), (-d[1] / len).clamp(-1.0, 1.0).asin())
}

/// 由 look-at 反解 yaw（与编辑器相机同公式：yaw = atan2(dx, dz)，看向 target）。
pub fn yaw_from_look(eye: [f32; 3], target: [f32; 3]) -> f32 {
    let dx = target[0] - eye[0];
    let dz = target[2] - eye[2];
    if dx.abs() < 1e-6 && dz.abs() < 1e-6 {
        return 0.0;
    }
    dx.atan2(dz)
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 运行期清单落盘（JSON：EntityId/类型/组件/世界坐标/参数；含场景全部实体）。
pub fn dump_inventory(path: &Path, world: &EntityWorld, spawns: &SpawnLog) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建 {} 失败：{e}", parent.display()))?;
        }
    }
    let mut s = String::from("{\n  \"schema\": \"becf.runtime.inventory/v1\",\n  \"scene\": \"");
    s.push_str(&esc(&world.scene_name));
    s.push_str("\",\n  \"spawns\": [\n");
    for (i, r) in spawns.records.iter().enumerate() {
        s.push_str("    {\n");
        s.push_str(&format!("      \"order\": {},\n", r.order));
        s.push_str(&format!("      \"script\": \"{}\",\n", esc(&r.script)));
        s.push_str(&format!("      \"name\": \"{}\",\n", esc(&r.name)));
        s.push_str(&format!("      \"kind\": \"{}\",\n", r.kind));
        s.push_str(&format!("      \"entity_id\": {},\n", r.entity.0));
        s.push_str(&format!(
            "      \"components\": [{}],\n",
            r.components
                .iter()
                .map(|c| format!("\"{}\"", esc(c)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        s.push_str(&format!(
            "      \"pos\": [{:.4}, {:.4}, {:.4}],\n",
            r.pos[0], r.pos[1], r.pos[2]
        ));
        s.push_str(&format!("      \"yaw\": {:.5},\n", r.yaw));
        s.push_str(&format!(
            "      \"params\": {{{}}}\n",
            r.params
                .iter()
                .map(|(k, v)| format!("\"{}\": \"{}\"", esc(k), esc(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        s.push_str(if i + 1 == spawns.records.len() {
            "    }\n"
        } else {
            "    },\n"
        });
    }
    s.push_str("  ],\n  \"entities\": [\n");
    for (i, e) in world.entities.iter().enumerate() {
        let (pos, yaw, scale) = world
            .world_transform(e.id)
            .unwrap_or((e.transform.pos, e.transform.yaw, e.transform.scale));
        let comps = crate::component::list(e)
            .iter()
            .map(|c| format!("\"{}\"", c.kind.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        s.push_str("    {\n");
        s.push_str(&format!("      \"id\": {},\n", e.id.0));
        s.push_str(&format!("      \"scene_id\": \"{}\",\n", esc(&e.scene_id)));
        s.push_str(&format!("      \"name\": \"{}\",\n", esc(&e.name)));
        s.push_str(&format!("      \"runtime_only\": {},\n", e.runtime_only));
        s.push_str(&format!("      \"components\": [{comps}],\n"));
        s.push_str(&format!(
            "      \"pos\": [{:.4}, {:.4}, {:.4}],\n      \"yaw\": {:.5},\n      \"scale\": [{:.4}, {:.4}, {:.4}]\n",
            pos[0], pos[1], pos[2], yaw, scale[0], scale[1], scale[2]
        ));
        s.push_str(if i + 1 == world.entities.len() {
            "    }\n"
        } else {
            "    },\n"
        });
    }
    s.push_str("  ]\n}\n");
    std::fs::write(path, s).map_err(|e| format!("写 {} 失败：{e}", path.display()))?;
    Ok(())
}

/// 项目根下 `logs/runtime_inventory.json`。
pub fn default_inventory_path(base: &Path) -> PathBuf {
    base.join("logs").join("runtime_inventory.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawns_are_runtime_only_and_have_components() {
        let mut w = EntityWorld::new("spawn");
        let mut log = SpawnLog::default();
        let empty = spawn_empty(&mut w, "s.becf", &mut log, "空", [0.0; 3]);
        let cam = spawn_camera(&mut w, "s.becf", &mut log, "相机", [1.0, 2.0, 3.0], 0.5, 60.0);
        let ter = spawn_terrain(
            &mut w,
            "s.becf",
            &mut log,
            "地形",
            [0.0; 3],
            [40.0, 40.0],
            16,
            3.0,
            99,
        );
        let cloud = spawn_volume_cloud(
            &mut w,
            "s.becf",
            &mut log,
            "云",
            [0.0, 20.0, 0.0],
            [60.0, 20.0, 60.0],
            0.6,
            0xffffff,
            [1.0, 0.0, 0.0],
            7,
        );

        for id in [empty, cam, ter, cloud] {
            let e = w.get(id).expect("实体存在");
            assert!(e.runtime_only, "运行期对象必须标 runtime_only");
        }
        assert_eq!(w.get(cam).unwrap().cameras.len(), 1);
        assert_eq!(w.get(ter).unwrap().terrains.len(), 1);
        assert_eq!(w.get(cloud).unwrap().clouds.len(), 1);
        assert_eq!(log.records.len(), 4);
        assert_eq!(log.count_of("terrain"), 1);
        let orders: Vec<u32> = log.records.iter().map(|r| r.order).collect();
        assert_eq!(orders, vec![1, 2, 3, 4]);
        let dup = spawn_empty(&mut w, "s.becf", &mut log, "空", [0.0; 3]);
        assert_ne!(w.get(dup).unwrap().scene_id, w.get(empty).unwrap().scene_id);
    }
}
