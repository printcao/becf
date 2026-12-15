//! 多实例组件序列化 round-trip（跨组阻断第 1 项）。
//!
//! 口径：
//! - `.bscene` / prefab 文本里 **一行 `component` = 一个实例**，按出现顺序读回；不引入 `Script[1]` 语法；
//! - 一个实体多个 Script + Collider 必须逐条保住（旧实现：同 kind 只读第一条，`snake_head`
//!   的第二个 Script 在拖拽保存后丢失）；
//! - Collider 在组件注册表里是 `unique_per_entity`（GAP-COL-01：Unity 允许一个对象多个碰撞体，
//!   本引擎暂不支持），所以第 2 条 Collider 必须**明确报错**，绝不能像旧实现那样被静默合并。

use becf_engine::component::{self, ComponentKind};
use becf_engine::entity::{EntityKind, EntityWorld};
use becf_engine::prefab::Prefab;

fn script_paths(e: &becf_engine::entity::Entity) -> Vec<String> {
    e.scripts.iter().map(|s| s.path.clone()).collect()
}

#[test]
fn multi_script_plus_collider_roundtrips_in_order() {
    let text = r#"# becf prefab v1
prefab 蛇头
node 0 蛇头 kind Mesh parent -
component 0 Mesh segment snake_head
component 0 Script event start path scripts/snake_head.becf
component 0 Script event update path scripts/move.becf
component 0 Collider shape box size 1,1,1
"#;
    let p = Prefab::from_text(text).expect("解析文本");
    assert_eq!(p.nodes[0].components.len(), 4, "Mesh + 2×Script + Collider = 4 个实例");

    let mut world = EntityWorld::new("test");
    let root = p.instantiate(&mut world, None).expect("实例化");
    let e = world.get(root).unwrap();

    assert_eq!(
        script_paths(e),
        vec!["scripts/snake_head.becf", "scripts/move.becf"],
        "两个 Script 按文本出现顺序"
    );
    assert_eq!(e.colliders.len(), 1);

    // `component::list` 必须逐实例返回（检查器与存盘都靠它）。
    let listed = component::list(e);
    assert_eq!(listed.iter().filter(|c| c.kind == ComponentKind::Script).count(), 2);
    assert_eq!(listed.iter().filter(|c| c.kind == ComponentKind::Collider).count(), 1);
}

#[test]
fn world_to_text_to_world_keeps_all_instances() {
    let mut world = EntityWorld::new("test");
    let id = world.insert("snake_head", "蛇头", EntityKind::Mesh);
    {
        let e = world.get_mut(id).unwrap();
        e.mesh = Some(becf_engine::entity::MeshRef {
            segment: "snake_head".into(),
            ..Default::default()
        });
        e.scripts.push(becf_engine::entity::ScriptComp {
            path: "scripts/snake_head.becf".into(),
            event: "start".into(),
            ..Default::default()
        });
        e.scripts.push(becf_engine::entity::ScriptComp {
            path: "scripts/move.becf".into(),
            event: "update".into(),
            enabled: false,
            ..Default::default()
        });
    }

    let p = Prefab::from_world(&world, id).expect("导出 prefab");
    let text = p.to_text();
    assert_eq!(text.matches(" Script ").count(), 2, "两个 Script 各写一行：\n{text}");
    assert!(!text.contains("Script["), "不许用 Script[1] 新语法");

    let back = Prefab::from_text(&text).expect("读回");
    let mut world2 = EntityWorld::new("test");
    let root = back.instantiate(&mut world2, None).expect("实例化");
    let e2 = world2.get(root).unwrap();
    assert_eq!(script_paths(e2), vec!["scripts/snake_head.becf", "scripts/move.becf"]);
    assert!(!e2.scripts[1].enabled, "enabled=false 也要保住");
}

#[test]
fn multi_collider_rows_become_separate_instances_and_survive_save() {
    // Collider 已取消 unique 约束（GAP-COL-01 收口）：两条 Collider 行 = 两个实例，
    // 形状互不覆盖，并且要能存盘/读回（不是只活在内存里）。
    let text = r#"# becf prefab v1
prefab 双碰撞
node 0 身体 kind Mesh parent -
component 0 Mesh segment body
component 0 Collider shape box size 2,2,2
component 0 Collider shape sphere radius 0.35
"#;
    let p = Prefab::from_text(text).expect("解析阶段保留两条实例");
    assert_eq!(p.nodes[0].components.len(), 3, "Mesh + 2×Collider 在文本层保真");

    let mut world = EntityWorld::new("test");
    let root = p
        .instantiate(&mut world, None)
        .expect("两条 Collider 都应实例化成功");
    let e = world.get(root).expect("实体存在");
    assert_eq!(e.colliders.len(), 2, "必须是两个碰撞体实例");
    let shapes: Vec<String> = (0..2)
        .map(|i| {
            becf_engine::component::get_field(e, ComponentKind::Collider, i, "shape")
                .map(|v| v.display())
                .unwrap_or_default()
        })
        .collect();
    assert_ne!(shapes[0], shapes[1], "第二个碰撞体的 shape 不能串到第 0 个：{shapes:?}");
    assert_eq!(shapes, vec!["#0".to_string(), "#1".to_string()], "第 0 个=box(0)、第 1 个=sphere(1)");

    // 写盘 → 读回：两条碰撞体都要在
    let dir = std::env::temp_dir().join(format!("becf_multicol_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("multi_collider.bscene");
    becf_engine::scene_io::save_world_to_path(&world, &path).expect("存盘");
    let back = becf_engine::scene_io::load_world_from_path(&path).expect("读回");
    let e2 = back
        .entities
        .iter()
        .find(|x| x.name == "身体")
        .expect("实体读回");
    assert_eq!(e2.colliders.len(), 2, "读回后仍是两个碰撞体");
    let shapes2: Vec<String> = (0..2)
        .map(|i| {
            becf_engine::component::get_field(e2, ComponentKind::Collider, i, "shape")
                .map(|v| v.display())
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(shapes2, shapes, "读回后的形状顺序与存盘前一致");
    let _ = std::fs::remove_dir_all(&dir);
}