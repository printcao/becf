//! P0-E / P0-F / P0-G 集成验收：脚本动态生成、场景元数据与拾取、父子层级与主相机。

use std::path::{Path, PathBuf};

use becf_engine::component::ComponentKind;
use becf_engine::entity::{EntityId, EntityWorld};
use becf_engine::scene_runtime::SceneRuntime;

fn tmp_dir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("becf_p0efg_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn write_script(dir: &Path, rel: &str, body: &str) -> String {
    let full = dir.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&full, body).unwrap();
    rel.to_string()
}

const BUILDER: &str = r#"
var ticks = 0;

on start() {
  log("builder:start");
  var t = spawn_terrain("地形", 0.0, 0.0, 0.0, 60.0, 60.0, 24, 3.0, 1337);
  var c = spawn_cloud("体积云", 0.0, 18.0, 0.0, 60.0, 20.0, 60.0, 0.6, 16777215, 7);
  var cam = spawn_camera("玩家相机", 0.0, 3.0, -8.0, 0.0, 55.0);
  log("spawned");
}

on update(dt) {
  ticks = ticks + 1;
}
"#;

#[test]
fn script_spawns_terrain_camera_cloud_and_they_are_runtime_only() {
    let dir = tmp_dir("spawn");
    let rel = write_script(&dir, "scripts/builder.becf", BUILDER);

    let mut rt = SceneRuntime::new("p0e");
    rt.set_script_base(&dir);
    let host = rt.new_game_object("空对象", None).unwrap();
    rt.bind_script(host, &rel, "update").unwrap();

    let report = rt.play().unwrap();
    assert_eq!(report.scripts, 1);
    assert_eq!(report.started, 1, "start 应执行: {:?}", report.failed);
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(rt.update(1.0 / 60.0).unwrap(), 1);

    // 生成顺序 = 调用顺序（地形 → 云 → 相机）。
    let kinds: Vec<&str> = rt.spawns.records.iter().map(|r| r.kind.as_str()).collect();
    assert_eq!(kinds, vec!["terrain", "volume_cloud", "camera"], "{:?}", rt.log);
    let ids: Vec<u64> = rt.spawns.records.iter().map(|r| r.entity.0).collect();
    assert_eq!(ids.len(), 3);
    for r in &rt.spawns.records {
        let e = rt.model.world.get(r.entity).expect("生成实体存在");
        assert!(e.runtime_only, "脚本生成对象必须 runtime_only: {}", r.name);
        assert_eq!(e.parent, None);
    }
    assert_eq!(rt.model.world.entities.len(), 4, "空对象 + 3 个生成对象");

    // 默认存盘：运行时对象不写回。
    let plain = dir.join("scene_plain.bscene");
    rt.save_scene(&plain).unwrap();
    let text = std::fs::read_to_string(&plain).unwrap();
    assert!(text.contains("空对象"), "{text}");
    assert!(!text.contains("Terrain"), "默认不写运行时对象:\n{text}");
    assert!(!text.contains("VolumeCloud"), "{text}");
    assert!(!text.contains("Camera"), "{text}");

    // 显式 save_runtime：写出全部对象与组件。
    let full = dir.join("scene_runtime.bscene");
    rt.save_runtime_scene(&full).unwrap();
    let text = std::fs::read_to_string(&full).unwrap();
    for want in ["Terrain", "VolumeCloud", "Camera"] {
        assert!(text.contains(want), "运行期场景应包含 {want}:\n{text}");
    }

    // Stop：恢复快照（运行时对象消失）。
    rt.stop();
    assert_eq!(rt.model.world.entities.len(), 1, "stop 后应回滚到 1 个实体");
    assert!(rt.spawns.records.is_empty(), "运行期清单回退");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn runtime_scene_roundtrip_keeps_components_and_metas() {
    let dir = tmp_dir("roundtrip");
    let rel = write_script(&dir, "scripts/builder.becf", BUILDER);
    let mut rt = SceneRuntime::new("p0e-rt");
    rt.set_script_base(&dir);
    let host = rt.new_game_object("空对象", None).unwrap();
    rt.bind_script(host, &rel, "update").unwrap();
    rt.play().unwrap();
    let full = dir.join("rt.bscene");
    rt.save_runtime_scene(&full).unwrap();

    let mut back = SceneRuntime::new("reload");
    back.load_scene(&full).unwrap();
    assert_eq!(back.model.world.entities.len(), 4, "4 个对象都要保留");
    let terrain = back
        .model
        .world
        .entities
        .iter()
        .find(|e| !e.terrains.is_empty())
        .expect("Terrain 组件");
    let cloud = back
        .model
        .world
        .entities
        .iter()
        .find(|e| !e.clouds.is_empty())
        .expect("VolumeCloud 组件");
    let cam = back
        .model
        .world
        .entities
        .iter()
        .find(|e| !e.cameras.is_empty())
        .expect("Camera 组件");
    assert_eq!(terrain.terrains[0].height_seed, 1337);
    assert!((cloud.clouds[0].density - 0.6).abs() < 1e-3);
    assert!((cam.cameras[0].fov_y.to_degrees() - 55.0).abs() < 1e-2);
    // 重开后元数据仍可用（图标/包围）。
    for e in [terrain.id, cloud.id, cam.id] {
        let m = back.scene_meta(e).expect("元数据");
        assert!(!m.bounds.is_empty() || m.icon == becf_engine::scene_meta::IconType::Camera);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parent_model_drives_child_camera_world_pose() {
    let mut rt = SceneRuntime::new("p0g");
    let model = rt.new_game_object("模型", None).unwrap();
    let cam = rt.new_game_object("相机", Some(model)).unwrap();
    rt.add_component(cam, ComponentKind::Camera).unwrap();

    // 子相机局部位姿 = (0,2,-5)，父在原点。
    rt.set_local_transform(cam, [0.0, 2.0, -5.0], 0.0, [1.0; 3])
        .unwrap();
    let c0 = rt.camera_view(cam).expect("相机视图");
    assert!((c0.eye[2] + 5.0).abs() < 1e-5, "eye 应在父前方: {:?}", c0.eye);

    // 移动父 → 子相机世界位姿跟着变（不是每帧手动同步）。
    rt.set_local_transform(model, [10.0, 0.0, 0.0], 0.0, [1.0; 3])
        .unwrap();
    let c1 = rt.camera_view(cam).unwrap();
    assert!((c1.eye[0] - 10.0).abs() < 1e-5, "子相机应随父移动: {:?}", c1.eye);
    assert!((c1.eye[2] + 5.0).abs() < 1e-5);

    // 旋转父 90° → 子相机世界位置绕父旋转，朝向也转。
    rt.set_local_transform(model, [10.0, 0.0, 0.0], std::f32::consts::FRAC_PI_2, [1.0; 3])
        .unwrap();
    let c2 = rt.camera_view(cam).unwrap();
    // 引擎 yaw 约定：R(yaw)·v = (c·x + s·z, y, -s·x + c·z)，yaw=90° 时 (0,2,-5) → (-5,2,0)。
    assert!(
        (c2.eye[0] - 5.0).abs() < 1e-4 && c2.eye[2].abs() < 1e-4,
        "yaw=90° 后局部 (0,2,-5) 应转到 (5,2,0): {:?}",
        c2.eye
    );
    let (f1, f2) = (c1.forward(), c2.forward());
    assert!((f1[0] - f2[0]).abs() > 0.5, "朝向应随父旋转: {f1:?} → {f2:?}");

    // 世界变换写入：保持世界位姿的重父。
    let other = rt.new_game_object("新父", None).unwrap();
    rt.set_local_transform(other, [0.0, 0.0, 20.0], 0.0, [2.0, 2.0, 2.0])
        .unwrap();
    let before = rt.world_transform(cam).unwrap();
    rt.reparent(cam, Some(other), true).unwrap();
    let after = rt.world_transform(cam).unwrap();
    assert!((before.0[0] - after.0[0]).abs() < 1e-3, "{before:?} → {after:?}");
    assert!((before.0[2] - after.0[2]).abs() < 1e-3);
    assert!((before.1 - after.1).abs() < 1e-4);
    assert_eq!(rt.model.world.get(cam).unwrap().parent, Some(other));

    // 成环拒绝。
    let err = rt.reparent(other, Some(cam), true).expect_err("成环必须拒绝");
    assert!(err.contains("成环"), "{err}");
    assert_eq!(rt.model.world.get(other).unwrap().parent, None, "拒绝后不得改结构");
}

#[test]
fn main_camera_is_unique_and_saved_with_hierarchy() {
    let dir = tmp_dir("maincam");
    let mut rt = SceneRuntime::new("p0g-cam");
    let model = rt.new_game_object("模型", None).unwrap();
    let cam = rt.new_game_object("子相机", Some(model)).unwrap();
    rt.add_component(cam, ComponentKind::Camera).unwrap();
    rt.set_local_transform(cam, [0.0, 3.0, -6.0], 0.2, [1.0; 3])
        .unwrap();
    let second = rt.new_game_object("第二相机", None).unwrap();
    rt.add_component(second, ComponentKind::Camera).unwrap();

    rt.set_main_camera(cam, 0).unwrap();
    let main = rt.main_camera().expect("主相机");
    assert_eq!(main.entity, cam);
    // 换主相机：旧的 main 清零。
    rt.set_main_camera(second, 0).unwrap();
    assert!(rt.main_camera().unwrap().entity == second);
    assert!(!rt.model.world.get(cam).unwrap().cameras[0].main);
    rt.set_main_camera(cam, 0).unwrap();

    // 存盘/重开：父子与 main 标记都在。
    let p = dir.join("hier.bscene");
    rt.save_scene(&p).unwrap();
    let text = std::fs::read_to_string(&p).unwrap();
    assert!(text.contains("parent 0"), "子节点应记父 local_id:\n{text}");
    assert!(text.contains("main true"), "主相机标记应写盘:\n{text}");

    let mut back = SceneRuntime::new("reload");
    back.load_scene(&p).unwrap();
    let cam_back = back
        .model
        .world
        .entities
        .iter()
        .find(|e| e.name == "子相机")
        .unwrap()
        .id;
    let parent_back = back.model.world.get(cam_back).unwrap().parent.expect("父级保留");
    assert_eq!(back.model.world.get(parent_back).unwrap().name, "模型");
    assert_eq!(back.main_camera().unwrap().entity, cam_back);
    let v = back.camera_view(cam_back).unwrap();
    assert!((v.eye[1] - 3.0).abs() < 1e-4 && (v.eye[2] + 6.0).abs() < 1e-4, "{:?}", v.eye);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_entity_kind_is_pickable_and_has_meta() {
    let mut rt = SceneRuntime::new("p0f");
    let empty = rt.new_game_object("空对象", None).unwrap();
    let cam = rt.new_game_object("相机", None).unwrap();
    rt.add_component(cam, ComponentKind::Camera).unwrap();
    rt.set_local_transform(cam, [30.0, 0.0, 0.0], 0.0, [1.0; 3]).unwrap();
    let terrain = rt.new_game_object("地形", None).unwrap();
    rt.add_component(terrain, ComponentKind::Terrain).unwrap();
    rt.set_local_transform(terrain, [0.0, 0.0, 200.0], 0.0, [1.0; 3]).unwrap();
    let cloud = rt.new_game_object("云", None).unwrap();
    rt.add_component(cloud, ComponentKind::VolumeCloud).unwrap();
    rt.set_local_transform(cloud, [0.0, 300.0, 0.0], 0.0, [1.0; 3]).unwrap();

    for id in [empty, cam, terrain, cloud] {
        let m = rt.scene_meta(id).expect("任意实体都有元数据");
        assert!(!m.icon_str().is_empty());
    }
    // 在相机正前方打一条射线，应命中相机图标。
    let pos = rt.world_transform(cam).unwrap().0;
    let hit = rt
        .pick([pos[0], pos[1], pos[2] - 5.0], [0.0, 0.0, 1.0])
        .expect("相机图标可点");
    assert_eq!(hit.entity, cam);
    assert_eq!(hit.via, "icon");
    // 空对象也能点中（图标球，不是零尺寸点）。
    let hit_empty = rt
        .pick([0.0, 0.0, -5.0], [0.0, 0.0, 1.0])
        .expect("空对象可点");
    assert_eq!(hit_empty.entity, empty);

    // 组件级列表：对象状态与组件状态分离。
    let comps = rt.components_of(cloud);
    assert!(comps.iter().any(|c| c.kind == ComponentKind::Transform));
    let vc = comps
        .iter()
        .find(|c| c.kind == ComponentKind::VolumeCloud)
        .expect("VolumeCloud 组件条目");
    assert_eq!(vc.enabled, Some(true));
    rt.set_component_enabled(cloud, ComponentKind::VolumeCloud, 0, false)
        .unwrap();
    let off = rt
        .components_of(cloud)
        .into_iter()
        .find(|c| c.kind == ComponentKind::VolumeCloud)
        .unwrap();
    assert_eq!(off.enabled, Some(false));
    assert!(rt.model.world.get(cloud).unwrap().active, "组件禁用不改对象 active");

    // 地形网格是真实三角形。
    let t = rt.model.world.get(terrain).unwrap().terrains[0].clone();
    let mesh = becf_engine::terrain_mesh::build(&t);
    assert!(mesh.tri_count() > 100, "默认 32 段应为 2048 三角: {}", mesh.tri_count());
    let _: EntityWorld = EntityWorld::new("x");
    let _: EntityId = empty;
}
