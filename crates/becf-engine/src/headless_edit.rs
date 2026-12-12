//! 无头编辑：不开窗口，按 JSON 命令脚本建/改场景并存盘。
//!
//! 设计口径与 Unity 一致：场景 = 实体树 + 组件（Mesh / Camera / Light / Script），
//! 所有修改都走 [`EntityCommand`]，与 GUI 编辑器完全同一条命令链。
//!
//! 命令脚本（UTF-8 JSON）：
//!
//! ```json
//! {
//!   "name": "sample_scene",
//!   "scene": "scenes/sample_scene.bscene",   // 可选：先加载已有场景
//!   "save":  "scenes/sample_scene.bscene",   // 必填：保存到哪
//!   "commands": [
//!     {"op":"create","name":"Board","kind":"mesh"},
//!     {"op":"transform","entity":"Board","pos":[0,0,0],"scale":[12,0.2,12]},
//!     {"op":"bind","entity":"Board","path":"scripts/sample_scene.becf","event":"tick"},
//!     {"op":"create","name":"Main Camera","kind":"empty"},
//!     {"op":"component","entity":"Main Camera","kind":"camera"},
//!     {"op":"transform","entity":"Main Camera","pos":[0,9.5,13],"yaw":3.1416},
//!     {"op":"main_camera","entity":"Main Camera"}
//!   ]
//! }
//! ```
//!
//! 相对路径（`scene`/`save`/`bind.path`）按命令脚本所在目录解析。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use becf_json::{parse, Json};

use crate::component::{ComponentKind, FieldValue};
use crate::entity::{EntityId, EntityKind};
use crate::entity_ui::{EditorModel, EntityCommand};

/// 一次无头编辑的结果。
#[derive(Clone, Debug)]
pub struct EditReport {
    /// 场景最终保存路径。
    pub save_path: PathBuf,
    /// 执行完的实体数。
    pub entities: usize,
    /// 逐条命令的执行日志（按序）。
    pub log: Vec<String>,
    /// 实体树文本（Unity Hierarchy 风格缩进）。
    pub tree: String,
}

/// 执行一个命令脚本文件。
pub fn run_script_file(path: &Path) -> Result<EditReport, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读命令脚本失败 {}：{e}", path.display()))?;
    let root = parse(&text).map_err(|e| format!("命令脚本 JSON 解析失败：{e}"))?;
    run(&root, path)
}

fn run(root: &Json, script_path: &Path) -> Result<EditReport, String> {
    let base = script_path.parent().unwrap_or_else(|| Path::new("."));
    let mut log: Vec<String> = Vec::new();
    let scene_name = str_of(root, "name").unwrap_or_else(|| "scene".to_string());

    let mut model = match str_of(root, "scene") {
        Some(rel) => {
            let p = resolve(base, &rel);
            let world = crate::scene_io::load_world_from_path(&p)?;
            log.push(format!("加载场景 {}", p.display()));
            let mut m = EditorModel::new(world.scene_name.clone());
            m.world = world;
            m
        }
        None => {
            log.push(format!("新建场景「{}」", scene_name));
            EditorModel::new(scene_name)
        }
    };

    let cmds = root
        .get("commands")
        .and_then(Json::as_arr)
        .ok_or("命令脚本缺少 commands 数组")?;

    for (i, cmd) in cmds.iter().enumerate() {
        let op = str_of(cmd, "op").ok_or_else(|| format!("第 {} 条命令缺少 op", i + 1))?;
        let desc = exec_one(&mut model, base, &op, cmd)
            .map_err(|e| format!("第 {} 条命令（{op}）失败：{e}", i + 1))?;
        log.push(format!("#{} {op}: {desc}", i + 1));
    }

    let save_rel = str_of(root, "save").ok_or("命令脚本缺少 save")?;
    let save_path = resolve(base, &save_rel);
    crate::scene_io::save_world_to_path(&model.world, &save_path)?;
    log.push(format!("已保存 {}", save_path.display()));

    Ok(EditReport {
        save_path,
        entities: model.world.entities.len(),
        log,
        tree: tree_text(&model.world),
    })
}

fn exec_one(
    model: &mut EditorModel,
    _base: &Path,
    op: &str,
    cmd: &Json,
) -> Result<String, String> {
    match op {
        "create" => {
            let name = str_of(cmd, "name").ok_or("create 缺少 name")?;
            let parent = match str_of(cmd, "parent") {
                Some(p) => Some(lookup(model, &p)?),
                None => None,
            };
            let id = apply(model, EntityCommand::CreateEntity {
                name: name.clone(),
                parent,
            })?;
            // CreateEntity 默认 Group；要 mesh/sprite 等在这里落地（与 GUI 新建后加组件等价）。
            if let Some(k) = str_of(cmd, "kind") {
                let kind = match k.to_ascii_lowercase().as_str() {
                    "group" | "empty" => EntityKind::Group,
                    "mesh" => EntityKind::Mesh,
                    "sprite" => EntityKind::Sprite,
                    "light" => EntityKind::Light,
                    "root" => EntityKind::Root,
                    other => return Err(format!("未知实体类型：{other}")),
                };
                if let Some(e) = model.world.get_mut(id) {
                    e.kind = kind;
                }
                // Unity 语义：建 Mesh 物体 = 带 MeshFilter/Renderer（这里对应 Mesh 组件），
                // 否则实体在渲染与检查器里都是"空"的。
                match kind {
                    EntityKind::Mesh => {
                        apply(model, EntityCommand::AddComponent {
                            entity: id,
                            kind: ComponentKind::Mesh,
                        })?;
                    }
                    EntityKind::Light => {
                        apply(model, EntityCommand::AddComponent {
                            entity: id,
                            kind: ComponentKind::Light,
                        })?;
                    }
                    _ => {}
                }
            }
            Ok(format!("创建「{name}」#{id:?}"))
        }
        "mesh" => {
            // 指定模型：逻辑卷 + 段名（OBJ 模型统一放在 `obj` 卷里，段名=模型名）。
            let id = entity_ref(model, cmd)?;
            let volume = str_of(cmd, "volume").unwrap_or_else(|| "obj".to_string());
            let segment = str_of(cmd, "segment").ok_or("mesh 缺少 segment（模型名）")?;
            if model
                .world
                .get(id)
                .map(|e| e.mesh.is_none())
                .unwrap_or(true)
            {
                apply(model, EntityCommand::AddComponent {
                    entity: id,
                    kind: ComponentKind::Mesh,
                })?;
            }
            apply(model, EntityCommand::SetComponentProp {
                entity: id,
                kind: ComponentKind::Mesh,
                index: 0,
                field: "volume".to_string(),
                value: FieldValue::Text(volume.clone()),
            })?;
            apply(model, EntityCommand::SetComponentProp {
                entity: id,
                kind: ComponentKind::Mesh,
                index: 0,
                field: "segment".to_string(),
                value: FieldValue::Text(segment.clone()),
            })?;
            Ok(format!("#{id:?} 模型 {volume}#{segment}"))
        }
        "collider" => {
            // 体积碰撞：没有就补一个 Collider，再写尺寸（Unity 的 BoxCollider size）。
            let id = entity_ref(model, cmd)?;
            let size = vec3_of(cmd, "size").ok_or("collider 缺少 size [x,y,z]")?;
            let has = model
                .world
                .get(id)
                .map(|e| !e.colliders.is_empty())
                .unwrap_or(false);
            if !has {
                apply(model, EntityCommand::AddComponent {
                    entity: id,
                    kind: ComponentKind::Collider,
                })?;
            }
            apply(model, EntityCommand::SetComponentProp {
                entity: id,
                kind: ComponentKind::Collider,
                index: 0,
                field: "size".to_string(),
                value: FieldValue::Vec3(size),
            })?;
            if let Some(f) = bool_of(cmd, "trigger") {
                apply(model, EntityCommand::SetComponentProp {
                    entity: id,
                    kind: ComponentKind::Collider,
                    index: 0,
                    field: "trigger".to_string(),
                    value: FieldValue::Bool(f),
                })?;
            }
            Ok(format!(
                "#{id:?} Collider size=({:.2},{:.2},{:.2})",
                size[0], size[1], size[2]
            ))
        }
        "component" => {            let id = entity_ref(model, cmd)?;
            let kind = component_kind(&str_of(cmd, "kind").ok_or("component 缺少 kind")?)?;
            apply(model, EntityCommand::AddComponent { entity: id, kind })?;
            Ok(format!("#{id:?} 添加 {}", kind.as_str()))
        }
        "remove_component" => {
            let id = entity_ref(model, cmd)?;
            let kind = component_kind(&str_of(cmd, "kind").ok_or("remove_component 缺少 kind")?)?;
            apply(model, EntityCommand::RemoveComponent { entity: id, kind })?;
            Ok(format!("#{id:?} 移除 {}", kind.as_str()))
        }
        "transform" => {
            let id = entity_ref(model, cmd)?;
            let cur = model
                .world
                .get(id)
                .ok_or_else(|| format!("实体 {id:?} 不存在"))?
                .transform
                .clone();
            let pos = vec3_of(cmd, "pos").unwrap_or([cur.pos[0], cur.pos[1], cur.pos[2]]);
            let yaw = num_of(cmd, "yaw").unwrap_or(cur.yaw);
            let scale = vec3_of(cmd, "scale").unwrap_or([cur.scale[0], cur.scale[1], cur.scale[2]]);
            apply(model, EntityCommand::SetTransform { entity: id, pos, yaw, scale })?;
            Ok(format!(
                "#{id:?} pos=({:.2},{:.2},{:.2}) yaw={:.3} scale=({:.2},{:.2},{:.2})",
                pos[0], pos[1], pos[2], yaw, scale[0], scale[1], scale[2]
            ))
        }
        "bind" => {
            let id = entity_ref(model, cmd)?;
            let raw = str_of(cmd, "path").ok_or("bind 缺少 path")?;
            // 绑定的脚本路径写进场景时用相对项目根的形式（Unity 里也是资产相对路径）。
            let path = normalize_rel(&raw);
            let event = str_of(cmd, "event").unwrap_or_else(|| "tick".to_string());
            apply(model, EntityCommand::BindScript {
                entity: id,
                path: path.clone(),
                event: event.clone(),
            })?;
            Ok(format!("#{id:?} 绑定 {path} @{event}"))
        }
        "unbind" => {
            let id = entity_ref(model, cmd)?;
            let idx = num_of(cmd, "index").unwrap_or(0.0).max(0.0) as usize;
            apply(model, EntityCommand::UnbindScript { entity: id, index: idx })?;
            Ok(format!("#{id:?} 解绑第 {idx} 个脚本"))
        }
        "main_camera" | "set_main_camera" => {
            let id = entity_ref(model, cmd)?;
            let idx = num_of(cmd, "index").unwrap_or(0.0).max(0.0) as usize;
            apply(model, EntityCommand::SetMainCameraAt { entity: id, index: idx })?;
            Ok(format!("#{id:?} 设为主相机"))
        }
        "rename" => {
            let id = entity_ref(model, cmd)?;
            let name = str_of(cmd, "name").ok_or("rename 缺少 name")?;
            apply(model, EntityCommand::RenameEntity { entity: id, name: name.clone() })?;
            Ok(format!("#{id:?} 改名「{name}」"))
        }
        "delete" => {
            let id = entity_ref(model, cmd)?;
            apply(model, EntityCommand::DeleteEntity { entity: id })?;
            Ok(format!("#{id:?} 删除"))
        }
        "flags" => {
            let id = entity_ref(model, cmd)?;
            let visible = bool_of(cmd, "visible");
            let locked = bool_of(cmd, "locked");
            let active = bool_of(cmd, "active");
            apply(model, EntityCommand::SetEntityFlags { entity: id, visible, locked, active })?;
            Ok(format!("#{id:?} flags visible={visible:?} locked={locked:?} active={active:?}"))
        }
        other => Err(format!("未知操作：{other}")),
    }
}

fn apply(model: &mut EditorModel, cmd: EntityCommand) -> Result<EntityId, String> {
    cmd.apply(model)?;
    model
        .last_created
        .ok_or_else(|| "命令执行后没有记录目标实体".to_string())
}

fn entity_ref(model: &EditorModel, cmd: &Json) -> Result<EntityId, String> {
    let key = str_of(cmd, "entity").ok_or("缺少 entity（实体名或 #id）")?;
    lookup(model, &key)
}

fn lookup(model: &EditorModel, key: &str) -> Result<EntityId, String> {
    if let Some(rest) = key.strip_prefix('#') {
        if let Ok(n) = rest.parse::<u64>() {
            let id = EntityId::from_u64(n);
            if model.world.get(id).is_some() {
                return Ok(id);
            }
        }
    }
    // 先按显示名，再按 scene_id（两者都允许重名时取第一个，与 GUI 大纲一致）。
    model
        .world
        .entities
        .iter()
        .find(|e| e.name == key)
        .or_else(|| model.world.entities.iter().find(|e| e.scene_id == key))
        .map(|e| e.id)
        .ok_or_else(|| format!("找不到实体「{key}」（可用名字、scene_id 或 #数字）"))
}

fn component_kind(s: &str) -> Result<ComponentKind, String> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "mesh" => ComponentKind::Mesh,
        "camera" => ComponentKind::Camera,
        "light" => ComponentKind::Light,
        "script" => ComponentKind::Script,
        "ui" => ComponentKind::Ui,
        "collider" => ComponentKind::Collider,
        "audio" => ComponentKind::Audio,
        "terrain" => ComponentKind::Terrain,
        "particle" => ComponentKind::Particle,
        other => return Err(format!("未知组件类型：{other}")),
    })
}

fn resolve(base: &Path, rel: &str) -> PathBuf {
    let p = PathBuf::from(rel);
    if p.is_absolute() {
        p
    } else {
        base.join(p)
    }
}

fn normalize_rel(p: &str) -> String {
    p.replace('\\', "/")
}

fn str_of(v: &Json, key: &str) -> Option<String> {
    v.get(key).and_then(Json::as_str).map(str::to_string)
}

fn num_of(v: &Json, key: &str) -> Option<f32> {
    v.get(key).and_then(Json::as_f64).map(|x| x as f32)
}

fn bool_of(v: &Json, key: &str) -> Option<bool> {
    v.get(key).and_then(Json::as_bool)
}

fn vec3_of(v: &Json, key: &str) -> Option<[f32; 3]> {
    let a = v.get(key)?.as_arr()?;
    if a.len() != 3 {
        return None;
    }
    Some([
        a[0].as_f64()? as f32,
        a[1].as_f64()? as f32,
        a[2].as_f64()? as f32,
    ])
}

/// 实体树文本：`名字  [组件...]`，子节点按层级缩进。
pub fn tree_text(world: &crate::entity::EntityWorld) -> String {
    let mut out = String::new();
    let mut by_parent: HashMap<Option<EntityId>, Vec<&crate::entity::Entity>> = HashMap::new();
    for e in &world.entities {
        by_parent.entry(e.parent).or_default().push(e);
    }
    fn walk(
        parent: Option<EntityId>,
        depth: usize,
        map: &HashMap<Option<EntityId>, Vec<&crate::entity::Entity>>,
        out: &mut String,
    ) {
        if let Some(list) = map.get(&parent) {
            for e in list {
                let mut comps: Vec<&str> = Vec::new();
                if e.mesh.is_some() {
                    comps.push("Mesh");
                }
                if !e.cameras.is_empty() {
                    comps.push(if e.cameras.iter().any(|c| c.main) {
                        "Camera(主)"
                    } else {
                        "Camera"
                    });
                }
                if !e.scripts.is_empty() {
                    comps.push("Script");
                }
                if !e.lights.is_empty() {
                    comps.push("Light");
                }
                out.push_str(&"  ".repeat(depth));
                out.push_str(&e.name);
                if !comps.is_empty() {
                    out.push_str("  [");
                    out.push_str(&comps.join(", "));
                    out.push(']');
                }
                out.push('\n');
                walk(Some(e.id), depth + 1, map, out);
            }
        }
    }
    walk(None, 0, &by_parent, &mut out);
    out
}
