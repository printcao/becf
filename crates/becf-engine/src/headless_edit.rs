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

/// 无头物理运行期：**直接复用引擎** [`crate::physics_runtime::PhysicsRuntime`]
/// （与编辑器 Play / 脚本宿主同一套），速度与着地状态只活在本次命令脚本里，不写盘。
fn with_phys<R>(f: impl FnOnce(&mut crate::runtime_api::RuntimeApi) -> R) -> R {
    PHYS.with(|p| f(&mut p.borrow_mut()))
}

fn reset_phys() {
    with_phys(|p| *p = crate::runtime_api::RuntimeApi::new());
}

thread_local! {
    static PHYS: std::cell::RefCell<crate::runtime_api::RuntimeApi> =
        std::cell::RefCell::new(crate::runtime_api::RuntimeApi::new());
}

// ── 音频：一律走共享 host `RuntimeApi`（audio_* / audio_mix_offline / audio_export_wav），
//    这里只做统计与场景监听器定位，不另建一套混音器。
thread_local! {
    static AUDIO_HOST: std::cell::RefCell<Option<crate::runtime_api::RuntimeApi>> =
        const { std::cell::RefCell::new(None) };
}

/// 音频 host 单独一份：避免与物理步进互相借走同一个 `RefCell`。
fn with_audio_host<R>(f: impl FnOnce(&mut crate::runtime_api::RuntimeApi) -> R) -> R {
    AUDIO_HOST.with(|h| {
        let mut slot = h.borrow_mut();
        if slot.is_none() {
            *slot = Some(crate::runtime_api::RuntimeApi::new());
        }
        f(slot.as_mut().expect("刚填入"))
    })
}

fn reset_audio() {
    AUDIO_HOST.with(|h| *h.borrow_mut() = None);
}

/// 场景里 AudioListener 组件（enabled）的世界位置；没有则退回全局 listener。
fn scene_listener(model: &EditorModel) -> [f32; 3] {
    let mut out = crate::audio::listener();
    for e in &model.world.entities {
        if let Some(l) = &e.listener {
            if l.enabled {
                out = e.transform.pos;
                break;
            }
        }
    }
    out
}

fn peak_rms(buf: &[f32]) -> (f32, f32) {
    if buf.is_empty() {
        return (0.0, 0.0);
    }
    let peak = buf.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let rms = (buf.iter().map(|s| s * s).sum::<f32>() / buf.len() as f32).sqrt();
    (peak, rms)
}
/// 执行一个命令脚本文件。
pub fn run_script_file(path: &Path) -> Result<EditReport, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读命令脚本失败 {}：{e}", path.display()))?;
    let root = parse(&text).map_err(|e| format!("命令脚本 JSON 解析失败：{e}"))?;
    run(&root, path)
}

fn run(root: &Json, script_path: &Path) -> Result<EditReport, String> {
    reset_phys();
    reset_audio();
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

/// 执行一条命令（`--edit-script` 与 `--play-script` 共用同一条命令链）。
pub(crate) fn exec_command(
    model: &mut EditorModel,
    base: &Path,
    op: &str,
    cmd: &Json,
) -> Result<String, String> {
    exec_one(model, base, op, cmd)
}

fn exec_one(
    model: &mut EditorModel,
    _base: &Path,
    op: &str,
    cmd: &Json,
) -> Result<String, String> {
    match op {
        // 与编辑器 Hierarchy（新建空对象 / 新建立方体）同一套语义，并补齐 Camera/Light/Terrain/
        // VolumeCloud/Canvas：创建的是**正常场景对象**（非 runtime_only），组件走 EntityCommand
        // （即编辑器同一条命令路径），不另建一套数据。
        "create" => {
            let name = str_of(cmd, "name").ok_or("create 缺少 name")?;
            let parent = match str_of(cmd, "parent") {
                Some(p) => Some(lookup(model, &p)?),
                None => None,
            };
            let kind_raw = str_of(cmd, "kind").unwrap_or_else(|| "empty".to_string());
            let k = kind_raw.to_ascii_lowercase();
            let k = k.trim();
            // P0-FX：Sky/Water/ProceduralMesh 是纯数据组件，走通用建实体 + AddComponent，
            // 不经过 runtime_spawn（那是运行时生成对象的路径）。
            let fx_kind = ComponentKind::parse(k).filter(|c| {
                matches!(
                    c,
                    ComponentKind::Sky | ComponentKind::Water | ComponentKind::ProceduralMesh
                )
            });
            // Terrain/Cloud 走 runtime_spawn 的同一份生成器（编辑器生成同样是正常对象）。
            if matches!(k, "terrain" | "地形" | "cloud" | "volume_cloud" | "volumecloud" | "体积云") {
                let size = vec3_of(cmd, "size").unwrap_or(if k.contains("terr") || k == "地形" {
                    [100.0, 4.0, 100.0]
                } else {
                    [40.0, 16.0, 40.0]
                });
                let pos = vec3_of(cmd, "pos").unwrap_or([0.0, 0.0, 0.0]);
                let mut scratch = crate::runtime_spawn::SpawnLog::default();
                let id = if k.contains("terr") || k == "地形" {
                    crate::runtime_spawn::spawn_terrain(
                        &mut model.world,
                        "<edit>",
                        &mut scratch,
                        &name,
                        pos,
                        [size[0], size[2]],
                        num_of(cmd, "segments").unwrap_or(32.0) as i32,
                        num_of(cmd, "height").unwrap_or(4.0),
                        num_of(cmd, "seed").unwrap_or(1337.0) as u32,
                    )
                } else {
                    crate::runtime_spawn::spawn_volume_cloud(
                        &mut model.world,
                        "<edit>",
                        &mut scratch,
                        &name,
                        pos,
                        size,
                        num_of(cmd, "density").unwrap_or(0.55),
                        num_of(cmd, "color").unwrap_or(0x00f2_f6ff as f32) as u32,
                        [0.6, 0.0, 0.2],
                        num_of(cmd, "seed").unwrap_or(7.0) as u32,
                    )
                };
                if let Some(e) = model.world.get_mut(id) {
                    e.runtime_only = false;
                    if let Some(p) = parent {
                        e.parent = Some(p);
                    }
                }
                model.last_created = Some(id);
                return Ok(format!("创建 {kind_raw}「{name}」#{id:?}（场景对象，可写盘）"));
            }
            let id = apply_new(model, EntityCommand::CreateEntity {
                name: name.clone(),
                parent,
            })?;
            let kind = match k {
                "group" | "empty" | "空对象" => EntityKind::Group,
                "mesh" | "cube" | "box" | "立方体" => EntityKind::Mesh,
                "sprite" => EntityKind::Sprite,
                "light" | "灯" | "灯光" => EntityKind::Light,
                "root" => EntityKind::Root,
                "camera" | "相机" => EntityKind::Group,
                "canvas" | "ui" | "ui_canvas" | "画布" => EntityKind::Group,
                // P0-FX：环境/程序化组件挂在普通 Group 实体上。
                "sky" | "天空" | "water" | "水面" | "水体" | "proceduralmesh"
                | "procedural_mesh" | "proc_mesh" | "程序化网格" | "程序化模型" => {
                    EntityKind::Group
                }
                other => {
                    return Err(format!(
                        "未知实体类型：{other}（empty|cube|mesh|sprite|light|camera|terrain|cloud|sky|water|proceduralmesh|canvas）"
                    ))
                }
            };
            if let Some(e) = model.world.get_mut(id) {
                e.kind = kind;
            }
            // Unity 语义：建 Cube = MeshFilter+MeshRenderer（这里对应 Mesh 组件）。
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
                // Unity：建 Sprite = SpriteRenderer（这里对应 Sprite 组件）。
                EntityKind::Sprite => {
                    apply(model, EntityCommand::AddComponent {
                        entity: id,
                        kind: ComponentKind::Sprite,
                    })?;
                }
                _ => {}
            }
            // Camera / Canvas 与组件 op 同语义（相机还要能当主相机）。
            if k == "camera" || k == "相机" {
                apply(model, EntityCommand::AddComponent {
                    entity: id,
                    kind: ComponentKind::Camera,
                })?;
            }
            if matches!(k, "canvas" | "ui" | "ui_canvas" | "画布") {
                ui_component_of(model, id)?;
                set_ui(
                    model,
                    id,
                    "widget",
                    crate::component::FieldValue::Choice(crate::entity::UiWidget::Canvas.index()),
                )?;
                let mode_s = str_of(cmd, "mode").unwrap_or_else(|| "overlay".to_string());
                let mode = crate::entity::CanvasMode::parse(&mode_s).ok_or_else(|| {
                    format!("未知 Canvas 模式：{mode_s}（overlay/screen_space_camera/world_space）")
                })?;
                set_ui(
                    model,
                    id,
                    "render_mode",
                    crate::component::FieldValue::Choice(mode.index()),
                )?;
            }
            // P0-FX：创建即挂载对应组件（默认值来自各组件的 Default，可随后 set_component 改）。
            if let Some(fx) = fx_kind {
                apply(
                    model,
                    EntityCommand::AddComponent {
                        entity: id,
                        kind: fx,
                    },
                )?;
            }
            // 位置：CreateEntity 后统一落（与 GUI 新建后拖位等价）。
            if let Some(p) = vec3_of(cmd, "pos") {
                if let Some(e) = model.world.get_mut(id) {
                    e.transform.pos = p;
                }
            }
            Ok(format!("创建 {kind_raw}「{name}」#{id:?}"))
        }        "mesh" => {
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
        "camera" => {
            // 相机实体：Transform（pos）+ Camera 组件（fov/near/far/main/enabled/up），
            // 可选 eye/target（look-at；缺省用 Transform.pos + yaw 推导）。
            let id = entity_ref(model, cmd)?;
            let has = model
                .world
                .get(id)
                .map(|e| !e.cameras.is_empty())
                .unwrap_or(false);
            if !has {
                apply(model, EntityCommand::AddComponent {
                    entity: id,
                    kind: ComponentKind::Camera,
                })?;
            }
            if let Some(p) = vec3_of(cmd, "pos") {
                let yaw = model
                    .world
                    .get(id)
                    .map(|e| e.transform.yaw)
                    .unwrap_or(0.0);
                let scale = model
                    .world
                    .get(id)
                    .map(|e| e.transform.scale)
                    .unwrap_or([1.0; 3]);
                apply(model, EntityCommand::SetTransform {
                    entity: id,
                    pos: p,
                    yaw,
                    scale,
                })?;
            }
            for (field, key) in [("fov", "fov"), ("near", "near"), ("far", "far")] {
                if let Some(v) = num_of(cmd, key) {
                    apply(model, EntityCommand::SetComponentProp {
                        entity: id,
                        kind: ComponentKind::Camera,
                        index: 0,
                        field: field.to_string(),
                        value: FieldValue::F32(v),
                    })?;
                }
            }
            for (field, key) in [("main", "main"), ("enabled", "enabled")] {
                if let Some(v) = bool_of(cmd, key) {
                    apply(model, EntityCommand::SetComponentProp {
                        entity: id,
                        kind: ComponentKind::Camera,
                        index: 0,
                        field: field.to_string(),
                        value: FieldValue::Bool(v),
                    })?;
                }
            }
            let eye = vec3_of(cmd, "eye");
            let target = vec3_of(cmd, "target");
            let mut desc = String::new();
            if let Some(e) = model.world.get_mut(id) {
                if e.kind != EntityKind::Camera {
                    e.kind = EntityKind::Camera;
                }
                if let Some(c) = e.cameras.first_mut() {
                    if eye.is_some() {
                        c.eye = eye;
                    }
                    if target.is_some() {
                        c.target = target;
                    }
                    // 显式 `pitch`（度，正=抬头）优先；缺省不动。
                    if let Some(p) = num_of(cmd, "pitch") {
                        c.pitch = crate::entity::CameraComp::clamp_pitch((p as f32).to_radians());
                    }
                    if let Some(eye) = eye {
                        if let Some(t) = target {
                            let (yaw, pitch) = yaw_pitch_from_look(eye, t);
                            e.transform.pos = eye;
                            e.transform.yaw = yaw;
                            // M-B：eye/target 反解的 pitch 必须落库，否则抬头目标被压平。
                            c.pitch = crate::entity::CameraComp::clamp_pitch(pitch);
                            desc = format!(
                                " rot=({:.2}°,{:.2}°)",
                                yaw.to_degrees(),
                                c.pitch.to_degrees()
                            );
                        }
                    }
                    desc = format!(
                        "camera {}#{:?} pos=({:.2},{:.2},{:.2}) fov={:.1} near={:.3} far={:.1} \
                         main={} enabled={}{desc}",
                        e.name,
                        id,
                        e.transform.pos[0],
                        e.transform.pos[1],
                        e.transform.pos[2],
                        c.fov_y.to_degrees(),
                        c.near,
                        c.far,
                        c.main,
                        c.enabled
                    );
                    let (yaw, _) = yaw_pitch_from_look(
                        e.transform.pos,
                        c.target.unwrap_or([
                            e.transform.pos[0] - e.transform.yaw.sin(),
                            e.transform.pos[1],
                            e.transform.pos[2] - e.transform.yaw.cos(),
                        ]),
                    );
                    crate::runlog::camera(
                        e.id.0,
                        &e.name,
                        e.transform.pos,
                        yaw.to_degrees(),
                        c.pitch.to_degrees(),
                        c.fov_y.to_degrees(),
                        c.near,
                        c.far,
                        c.main,
                        c.eye,
                        c.target,
                    );
                }
            }
            Ok(desc)
        }
        "collider" => {
            // 碰撞体：没有就补一个 Collider，再写形状/尺寸（Unity 的 Box/Sphere/MeshCollider）。
            let id = entity_ref(model, cmd)?;
            let shape = match str_of(cmd, "shape") {
                Some(s) => match s.to_ascii_lowercase().as_str() {
                    "box" => 0u8,
                    "sphere" => 1,
                    "capsule" => 2,
                    "mesh" => 3,
                    other => return Err(format!("未知碰撞体形状：{other}（box|sphere|capsule|mesh）")),
                },
                None => 0,
            };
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
                field: "shape".to_string(),
                value: FieldValue::Choice(shape),
            })?;
            if let Some(size) = vec3_of(cmd, "size") {
                apply(model, EntityCommand::SetComponentProp {
                    entity: id,
                    kind: ComponentKind::Collider,
                    index: 0,
                    field: "size".to_string(),
                    value: FieldValue::Vec3(size),
                })?;
            }
            if let Some(r) = num_of(cmd, "radius") {
                apply(model, EntityCommand::SetComponentProp {
                    entity: id,
                    kind: ComponentKind::Collider,
                    index: 0,
                    field: "radius".to_string(),
                    value: FieldValue::F32(r),
                })?;
            }
            if let Some(f) = bool_of(cmd, "trigger") {
                apply(model, EntityCommand::SetComponentProp {
                    entity: id,
                    kind: ComponentKind::Collider,
                    index: 0,
                    field: "trigger".to_string(),
                    value: FieldValue::Bool(f),
                })?;
            }
            let (sz, rad) = model
                .world
                .get(id)
                .and_then(|e| e.colliders.first().copied())
                .map(|c| (c.size, c.radius))
                .unwrap_or(([0.0; 3], 0.0));
            Ok(format!(
                "#{id:?} Collider shape={shape} size=({:.2},{:.2},{:.2}) radius={:.2}",
                sz[0], sz[1], sz[2], rad
            ))
        }
        // ── P0-E：编辑器侧程序化生成（写盘对象；Play 脚本生成走宿主 API） ──
        "spawn" => {
            let kind = str_of(cmd, "kind").unwrap_or_else(|| "empty".to_string());
            let name = str_of(cmd, "name").unwrap_or_else(|| "Spawned".to_string());
            let pos = vec3_of(cmd, "pos").unwrap_or([0.0; 3]);
            let mut scratch = crate::runtime_spawn::SpawnLog::default();
            let id = match kind.as_str() {
                "empty" => crate::runtime_spawn::spawn_empty(
                    &mut model.world,
                    "<edit>",
                    &mut scratch,
                    &name,
                    pos,
                ),
                "camera" => crate::runtime_spawn::spawn_camera(
                    &mut model.world,
                    "<edit>",
                    &mut scratch,
                    &name,
                    pos,
                    num_of(cmd, "yaw").unwrap_or(0.0),
                    num_of(cmd, "fov").unwrap_or(60.0),
                ),
                "terrain" => {
                    let size = vec3_of(cmd, "size").unwrap_or([100.0, 4.0, 100.0]);
                    crate::runtime_spawn::spawn_terrain(
                        &mut model.world,
                        "<edit>",
                        &mut scratch,
                        &name,
                        pos,
                        [size[0], size[2]],
                        num_of(cmd, "segments").unwrap_or(32.0) as i32,
                        num_of(cmd, "height").unwrap_or(4.0),
                        num_of(cmd, "seed").unwrap_or(1337.0) as u32,
                    )
                }
                "cloud" | "volume_cloud" => {
                    let size = vec3_of(cmd, "size").unwrap_or([40.0, 16.0, 40.0]);
                    crate::runtime_spawn::spawn_volume_cloud(
                        &mut model.world,
                        "<edit>",
                        &mut scratch,
                        &name,
                        pos,
                        size,
                        num_of(cmd, "density").unwrap_or(0.55),
                        num_of(cmd, "color").unwrap_or(0x00f2_f6ff as f32) as u32,
                        [0.6, 0.0, 0.2],
                        num_of(cmd, "seed").unwrap_or(7.0) as u32,
                    )
                }
                other => return Err(format!("未知 spawn 类型：{other}（empty|camera|terrain|cloud）")),
            };
            // 编辑器侧生成 = 正常场景对象（写盘），不是运行时对象。
            if let Some(e) = model.world.get_mut(id) {
                e.runtime_only = false;
            }
            model.last_created = Some(id);
            Ok(format!(
                "spawn {kind} {name} → #{id:?} pos={:.2},{:.2},{:.2}",
                pos[0], pos[1], pos[2]
            ))
        }
        // ── P0-G：父子层级（keep_world 默认 true，成环拒绝） ─────────────
        "parent" | "reparent" => {
            let id = entity_ref(model, cmd)?;
            let parent = match str_of(cmd, "parent") {
                Some(p) if p != "-" && !p.is_empty() => Some(lookup(model, &p)?),
                _ => None,
            };
            let keep = bool_of(cmd, "keep_world").unwrap_or(true);
            // 与 SceneRuntime::reparent 同一算法（无运行时依赖）。
            let world = model.world.world_transform(id);
            apply(
                model,
                EntityCommand::Reparent {
                    entity: id,
                    new_parent: parent,
                },
            )?;
            if keep {
                if let (Some((wp, wy, ws)), Some(_)) = (world, parent) {
                    let (pp, py, ps) = model
                        .world
                        .world_transform(parent.unwrap())
                        .ok_or("父级世界变换解析失败")?;
                    let (sy, cy) = py.sin_cos();
                    let d = [wp[0] - pp[0], wp[1] - pp[1], wp[2] - pp[2]];
                    let inv = |k: usize, d: [f32; 3]| -> f32 {
                        let sc = if ps[k].abs() < 1e-6 { 1e-6 } else { ps[k] };
                        match k {
                            1 => d[1] / sc,
                            0 => (cy * d[0] - sy * d[2]) / sc,
                            _ => (sy * d[0] + cy * d[2]) / sc,
                        }
                    };
                    let lp = [inv(0, d), inv(1, d), inv(2, d)];
                    apply(
                        model,
                        EntityCommand::SetTransform {
                            entity: id,
                            pos: lp,
                            yaw: wy - py,
                            scale: ws,
                        },
                    )?;
                }
            }
            let now = model
                .world
                .world_transform(id)
                .map(|(p, y, _)| (p, y))
                .unwrap_or(([0.0; 3], 0.0));
            Ok(format!(
                "parent #{id:?} → {:?} keep_world={keep} world={:.3},{:.3},{:.3} yaw={:.4}",
                parent.map(|p| p.as_u64()),
                now.0[0],
                now.0[1],
                now.0[2],
                now.1
            ))
        }
        // ── P0-F：场景图标/包围元数据（任意实体；不含 Mesh 也有） ────────
        "meta" => {
            let want = str_of(cmd, "entity").unwrap_or_else(|| "*".to_string());
            let metas = if want == "*" {
                crate::scene_meta::scene_metas(&model.world)
            } else {
                let id = entity_ref(model, cmd)?;
                crate::scene_meta::entity_meta(&model.world, id)
                    .into_iter()
                    .collect()
            };
            let mut lines = Vec::new();
            for m in &metas {
                lines.push(crate::scene_meta::meta_line(m));
            }
            Ok(lines.join("\n"))
        }
        // ── P0-F：射线拾取（空对象/相机图标也能命中） ────────────────────
        "pick" => {
            let origin = vec3_of(cmd, "origin").ok_or("pick 缺少 origin [x,y,z]")?;
            let dir = vec3_of(cmd, "dir").ok_or("pick 缺少 dir [x,y,z]")?;
            match crate::scene_meta::pick(&model.world, origin, dir) {
                Some(h) => Ok(format!(
                    "pick hit=#{} name={} distance={:.3} point=({:.3},{:.3},{:.3}) via={}",
                    h.entity.as_u64(),
                    model
                        .world
                        .get(h.entity)
                        .map(|e| e.name.clone())
                        .unwrap_or_default(),
                    h.distance,
                    h.point[0],
                    h.point[1],
                    h.point[2],
                    h.via
                )),
                None => Ok("pick hit=none".to_string()),
            }
        }
        // ── P0-G：相机视图向量（Transform 驱动；含视锥角） ───────────────
        "camera_view" => {
            let id = entity_ref(model, cmd)?;
            let v = crate::scene_meta::entity_camera_views(&model.world, id)
                .into_iter()
                .next()
                .ok_or_else(|| format!("实体 #{id:?} 没有相机"))?;
            let f = v.forward();
            Ok(format!(
                "camera_view #{} eye=({:.3},{:.3},{:.3}) target=({:.3},{:.3},{:.3}) fwd=({:.4},{:.4},{:.4}) fov={:.2} near={:.3} far={:.1} main={} corners={}",
                id.as_u64(),
                v.eye[0],
                v.eye[1],
                v.eye[2],
                v.target[0],
                v.target[1],
                v.target[2],
                f[0],
                f[1],
                f[2],
                v.fov_y.to_degrees(),
                v.near,
                v.far,
                v.main,
                v.frustum.len()
            ))
        }
        // ── P0-G：主相机（全场景唯一） ──────────────────────────────────
        "set_main_camera" => {
            let id = entity_ref(model, cmd)?;
            let index = num_of(cmd, "index").unwrap_or(0.0).max(0.0) as usize;
            let n = model.world.get(id).map(|e| e.cameras.len()).unwrap_or(0);
            if index >= n {
                return Err(format!("实体 #{id:?} 没有第 {index} 个相机（共 {n} 个）"));
            }
            let others: Vec<(EntityId, usize)> = model
                .world
                .entities
                .iter()
                .flat_map(|e| {
                    e.cameras
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.main)
                        .map(move |(i, _)| (e.id, i))
                })
                .collect();
            for (eid, i) in others {
                if eid == id && i == index {
                    continue;
                }
                apply(
                    model,
                    EntityCommand::SetComponentProp {
                        entity: eid,
                        kind: ComponentKind::Camera,
                        index: i,
                        field: "main".into(),
                        value: crate::component::FieldValue::Bool(false),
                    },
                )?;
            }
            apply(
                model,
                EntityCommand::SetComponentProp {
                    entity: id,
                    kind: ComponentKind::Camera,
                    index,
                    field: "main".into(),
                    value: crate::component::FieldValue::Bool(true),
                },
            )?;
            Ok(format!("set_main_camera #{id:?} index={index}"))
        }
        // ── P0-H：UI（Canvas + Graphic；字段=官方 `UiComp`，无平行组件）──
        // `ui_canvas`：建/改 Canvas 根（widget=canvas + render_mode + 绑定相机 + 排序）。
        "ui_canvas" => {
            let name = str_of(cmd, "name").ok_or("ui_canvas 缺少 name")?;
            let id = match lookup(model, &name) {
                Ok(id) => id,
                Err(_) => apply_new(
                    model,
                    EntityCommand::CreateEntity {
                        name: name.clone(),
                        parent: None,
                    },
                )?,
            };
            ui_component_of(model, id)?;
            let mode_s = str_of(cmd, "mode").unwrap_or_else(|| "overlay".to_string());
            let mode = crate::entity::CanvasMode::parse(&mode_s)
                .ok_or_else(|| format!("未知 Canvas 模式：{mode_s}（overlay/screen_space_camera/world_space）"))?;
            set_ui(model, id, "widget", crate::component::FieldValue::Choice(crate::entity::UiWidget::Canvas.index()))?;
            set_ui(model, id, "render_mode", crate::component::FieldValue::Choice(mode.index()))?;
            let cam = str_of(cmd, "camera").unwrap_or_default();
            set_ui(model, id, "camera", crate::component::FieldValue::Text(cam.clone()))?;
            if let Some(s) = num_of(cmd, "sorting_order") {
                set_ui(model, id, "sorting_order", crate::component::FieldValue::I32(s as i32))?;
            }
            if let Some(sz) = vec2_of(cmd, "size") {
                set_ui(model, id, "size", crate::component::FieldValue::Vec2(sz))?;
            }
            if let Some(p) = vec2_of(cmd, "pos") {
                set_ui(model, id, "pos", crate::component::FieldValue::Vec2(p))?;
            }
            if mode == crate::entity::CanvasMode::Camera && cam.is_empty() {
                eprintln!("[edit] 提示：Canvas「{name}」mode=screen_space_camera 未给 camera，绑定将落到场景主相机");
            }
            Ok(format!(
                "Canvas「{name}」#{id:?} mode={} camera={} sorting_order={}",
                mode.as_str(),
                if cam.is_empty() { "(main)" } else { cam.as_str() },
                model
                    .world
                    .get(id)
                    .map(|e| e.uis.first().map(|u| u.sorting_order).unwrap_or(0))
                    .unwrap_or(0)
            ))
        }
        // `ui_element`：建/改 Graphic（text/panel/image/button），RectTransform 全字段。
        "ui_element" => {
            let widget_s = str_of(cmd, "widget").unwrap_or_else(|| "text".to_string());
            let widget = crate::entity::UiWidget::parse(&widget_s)
                .ok_or_else(|| format!("未知 UI 控件：{widget_s}（text/panel/image/button）"))?;
            if widget == crate::entity::UiWidget::Canvas {
                return Err("ui_element 不接受 widget=canvas，请用 ui_canvas".into());
            }
            // 已有实体（按 entity 引用）→ 就地改；否则按 name 新建并挂到 canvas 下。
            let (id, created) = match str_of(cmd, "entity") {
                Some(k) => (lookup(model, &k)?, false),
                None => {
                    let name = str_of(cmd, "name").ok_or("ui_element 缺少 name（或 entity）")?;
                    let parent = match str_of(cmd, "canvas") {
                        Some(c) => Some(lookup(model, &c)?),
                        None => None,
                    };
                    (
                        apply_new(
                            model,
                            EntityCommand::CreateEntity {
                                name: name.clone(),
                                parent,
                            },
                        )?,
                        true,
                    )
                }
            };
            ui_component_of(model, id)?;
            set_ui(model, id, "widget", crate::component::FieldValue::Choice(widget.index()))?;
            if let Some(v) = vec2_of(cmd, "anchor") {
                set_ui(model, id, "anchor", crate::component::FieldValue::Vec2(v))?;
            }
            if let Some(v) = vec2_of(cmd, "anchor_max") {
                set_ui(model, id, "anchor_max", crate::component::FieldValue::Vec2(v))?;
            }
            if let Some(v) = vec2_of(cmd, "pivot") {
                set_ui(model, id, "pivot", crate::component::FieldValue::Vec2(v))?;
            }
            if let Some(v) = vec2_of(cmd, "pos") {
                set_ui(model, id, "pos", crate::component::FieldValue::Vec2(v))?;
            }
            if let Some(v) = vec2_of(cmd, "size") {
                set_ui(model, id, "size", crate::component::FieldValue::Vec2(v))?;
            }
            if let Some(t) = str_of(cmd, "text") {
                set_ui(model, id, "text", crate::component::FieldValue::Text(t))?;
            }
            if let Some(c) = color_of(cmd, "color") {
                set_ui(model, id, "color", crate::component::FieldValue::Color(c))?;
            }
            if let Some(f) = num_of(cmd, "font_size") {
                set_ui(model, id, "font_size", crate::component::FieldValue::F32(f))?;
            }
            if let Some(l) = num_of(cmd, "layer") {
                set_ui(model, id, "layer", crate::component::FieldValue::I32(l as i32))?;
            }
            for (field, key) in [("visible", "visible"), ("interactable", "interactable")] {
                if let Some(b) = bool_of(cmd, key) {
                    set_ui(model, id, field, crate::component::FieldValue::Bool(b))?;
                }
            }
            let (nm, text, size) = model
                .world
                .get(id)
                .map(|e| {
                    let u = e.uis.first();
                    (
                        e.name.clone(),
                        u.map(|u| u.text.clone()).unwrap_or_default(),
                        u.map(|u| u.size).unwrap_or([0.0, 0.0]),
                    )
                })
                .unwrap_or((String::new(), String::new(), [0.0, 0.0]));
            Ok(format!(
                "{}「{nm}」#{id:?} widget={} text={text:?} size={:.0}x{:.0}",
                if created { "新建 UI" } else { "更新 UI" },
                widget.as_str(),
                size[0],
                size[1]
            ))
        }
        // `ui_prefab`：Project 面板拖放 UI 预制体的无头等价入口。
        // 契约见 `docs/port/编辑器-Project面板拖放契约-20261213.md` §2.3。
        "ui_prefab" => {
            let rel_raw = str_of(cmd, "prefab").ok_or("ui_prefab 缺少 prefab（项目相对路径）")?;
            let rel = normalize_rel(&rel_raw);
            // 预制体路径按**项目根**解析（与拖放契约一致：payload 只存项目相对路径）。
            let project = match str_of(cmd, "project") {
                Some(p) => resolve(_base, &p),
                None => std::env::var_os("BECF_PROJECT_ROOT")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| project_root_from(_base)),
            };
            let path = resolve(&project, &rel);
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("读 UI 预制体失败 {rel}：{e}"))?;
            let prefab = crate::prefab::Prefab::from_text(&text)
                .map_err(|e| format!("解析 UI 预制体失败 {rel}：{e}"))?;
            // 根必须是 Canvas：避免拖出"半套 UI"。
            let widget_at = crate::component::schema(ComponentKind::Ui).field_index("widget");
            let root_is_canvas = prefab
                .nodes
                .iter()
                .find(|n| n.parent.is_none())
                .and_then(|n| n.components.iter().find(|c| c.kind == ComponentKind::Ui))
                .and_then(|c| widget_at.and_then(|i| c.values.get(i)).cloned())
                .map(|v| {
                    v == crate::component::FieldValue::Choice(crate::entity::UiWidget::Canvas.index())
                })
                .unwrap_or(false);
            if !root_is_canvas {
                return Err(format!("UI 预制体 {rel} 的根节点不是 Canvas"));
            }
            let parent = match str_of(cmd, "parent") {
                Some(p) if p != "-" => Some(lookup(model, &p)?),
                _ => None,
            };
            let id = apply_new(
                model,
                EntityCommand::InstantiatePrefab {
                    prefab,
                    parent,
                },
            )?;
            // 可选覆盖：render_mode / camera / sorting_order（拖放契约 §2.3 步骤 3–5）。
            let mode_s = str_of(cmd, "mode");
            let mode = match &mode_s {
                Some(m) => Some(crate::entity::CanvasMode::parse(m).ok_or_else(|| {
                    format!("未知 Canvas 模式：{m}（overlay/screen_space_camera/world_space）")
                })?),
                None => None,
            };
            let cam = str_of(cmd, "camera").unwrap_or_default();
            let mut applied = Vec::new();
            if let Some(m) = mode {
                set_ui(model, id, "render_mode", crate::component::FieldValue::Choice(m.index()))?;
                applied.push(format!("mode={}", m.as_str()));
            }
            if !cam.is_empty() {
                set_ui(model, id, "camera", crate::component::FieldValue::Text(cam.clone()))?;
                applied.push(format!("camera={cam}"));
            }
            if let Some(s) = num_of(cmd, "sorting_order") {
                set_ui(model, id, "sorting_order", crate::component::FieldValue::I32(s as i32))?;
                applied.push(format!("sorting_order={}", s as i32));
            }
            let name = model.world.get(id).map(|e| e.name.clone()).unwrap_or_default();
            Ok(format!(
                "实例化 UI 预制体 {rel} → 「{name}」#{id:?}{}",
                if applied.is_empty() {
                    String::new()
                } else {
                    format!(" {}", applied.join(" "))
                }
            ))
        }
        // ── P0-I：导入外部模型 → 项目资产 → 场景实例 → 挂脚本（一条命令） ──
        // 编辑器拖放走同一个 `asset_import::import_model`；这里的命令只是"导入 + 实例化"的组合。
        "import_model" => {
            let base_dir = _base;
            let project = match str_of(cmd, "project") {
                Some(p) => resolve(base_dir, &p),
                None => std::env::var_os("BECF_PROJECT_ROOT")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| project_root_from(base_dir)),
            };
            let source_raw = str_of(cmd, "source").ok_or("import_model 缺少 source")?;
            // 源路径：绝对路径原样；相对路径依次在「项目根 → 命令基准目录 → 进程 cwd」下试，
            // 取第一个存在的（拖放/无头两条入口都只给项目相对或工作区相对的路径）。
            let source = {
                let p = std::path::PathBuf::from(&source_raw);
                if p.is_absolute() {
                    p
                } else {
                    let mut cands = vec![project.join(&source_raw), base_dir.join(&source_raw)];
                    if let Ok(cwd) = std::env::current_dir() {
                        cands.push(cwd.join(&source_raw));
                    }
                    cands
                        .iter()
                        .find(|c| c.is_file())
                        .cloned()
                        .unwrap_or_else(|| project.join(&source_raw))
                }
            };
            let asset_raw = str_of(cmd, "asset").unwrap_or_else(|| {
                source
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("asset")
                    .to_string()
            });
            let mut req = crate::asset_import::ImportRequest::new(
                project.clone(),
                source.clone(),
                asset_raw.clone(),
            );
            req.overwrite = bool_of(cmd, "overwrite").unwrap_or(false);
            if let Some(d) = str_of(cmd, "display_name") {
                req.display_name = d;
            }
            req.test_only = bool_of(cmd, "test_only").unwrap_or(false);
            // Unity 语义导入设置：`settings:{scale_factor,up_axis,forward_axis,generate_colliders,
            // import_materials,import_textures}`；另给 `scale:2.0` 这类单值快捷方式。
            if let Some(s) = cmd.get("settings") {
                let mut st = crate::asset_import::ImportSettings::default();
                if let Some(n) = num_of(s, "scale_factor") {
                    st.scale_factor = n;
                }
                if let Some(n) = num_of(s, "global_scale") {
                    st.global_scale = n;
                }
                if let Some(x) = str_of(s, "up_axis") {
                    st.up_axis = x;
                }
                if let Some(x) = str_of(s, "forward_axis") {
                    st.forward_axis = x;
                }
                if let Some(x) = str_of(s, "generate_colliders") {
                    st.generate_colliders = x;
                }
                if let Some(b) = bool_of(s, "import_materials") {
                    st.import_materials = b;
                }
                if let Some(b) = bool_of(s, "import_textures") {
                    st.import_textures = b;
                }
                req.settings = st;
            }
            if let Some(n) = num_of(cmd, "scale") {
                req.settings.scale_factor = n;
            }
            if let Some(s) = str_of(cmd, "up_axis") {
                req.settings.up_axis = s;
            }
            if let Some(s) = str_of(cmd, "forward_axis") {
                req.settings.forward_axis = s;
            }
            if let Some(s) = str_of(cmd, "generate_colliders") {
                req.settings.generate_colliders = s;
            }
            let rec = crate::asset_import::import_model(&req)
                .map_err(|e| format!("导入资产失败：{e}"))?;
            eprintln!("[import] {}", rec.line());
            if bool_of(cmd, "import_only").unwrap_or(false) {
                return Ok(format!("导入资产 {}", rec.asset_id));
            }

            // 实例化：Mesh 实体 + Mesh 组件（volume=obj, segment=<asset_id>）。
            let ent_name = str_of(cmd, "name").unwrap_or_else(|| rec.asset_id.clone());
            let parent = match str_of(cmd, "parent") {
                Some(p) => Some(lookup(model, &p)?),
                None => None,
            };
            let id = apply_new(
                model,
                EntityCommand::CreateEntity {
                    name: ent_name.clone(),
                    parent,
                },
            )?;
            if let Some(e) = model.world.get_mut(id) {
                e.kind = EntityKind::Mesh;
            }
            apply(
                model,
                EntityCommand::AddComponent {
                    entity: id,
                    kind: ComponentKind::Mesh,
                },
            )?;
            for (field, value) in [
                ("volume", "obj".to_string()),
                ("segment", rec.asset_id.clone()),
            ] {
                apply(
                    model,
                    EntityCommand::SetComponentProp {
                        entity: id,
                        kind: ComponentKind::Mesh,
                        index: 0,
                        field: field.to_string(),
                        value: crate::component::FieldValue::Text(value),
                    },
                )?;
            }
            let pos = vec3_of(cmd, "pos").unwrap_or([0.0, 0.0, 0.0]);
            let yaw = num_of(cmd, "yaw").unwrap_or(0.0);
            let scale = vec3_of(cmd, "scale").unwrap_or([1.0, 1.0, 1.0]);
            apply(
                model,
                EntityCommand::SetTransform {
                    entity: id,
                    pos,
                    yaw,
                    scale,
                },
            )?;
            // 可选：挂脚本（路径按项目相对写进场景；与独立 bind 命令同一校验）。
            let mut script_rel: Option<String> = None;
            if let Some(raw) = str_of(cmd, "script") {
                let (path, _lang) = crate::editor_assetdb::resolve_script(&project, &raw)
                    .map_err(|e| format!("import_model 脚本校验失败：{e}"))?;
                let event = str_of(cmd, "event").unwrap_or_else(|| "tick".to_string());
                apply(
                    model,
                    EntityCommand::BindScript {
                        entity: id,
                        path: path.clone(),
                        event,
                    },
                )?;
                script_rel = Some(path);
            }
            // 导入设置里要求生成碰撞体 → 这里就挂上（Unity 勾 "Generate Colliders" 的效果）。
            if rec.settings.generate_colliders != "none" && bool_of(cmd, "collider").unwrap_or(true) {
                let shape = if rec.settings.generate_colliders == "mesh" { 3u8 } else { 0u8 };
                let b = rec.bounds.size();
                let size = [
                    (b[0] * scale[0]).max(0.01),
                    (b[1] * scale[1]).max(0.01),
                    (b[2] * scale[2]).max(0.01),
                ];
                if model.world.get(id).map(|e| e.colliders.is_empty()).unwrap_or(true) {
                    apply(
                        model,
                        EntityCommand::AddComponent {
                            entity: id,
                            kind: ComponentKind::Collider,
                        },
                    )?;
                }
                for (field, value) in [
                    ("shape", crate::component::FieldValue::Choice(shape)),
                    ("size", crate::component::FieldValue::Vec3(size)),
                ] {
                    apply(
                        model,
                        EntityCommand::SetComponentProp {
                            entity: id,
                            kind: ComponentKind::Collider,
                            index: 0,
                            field: field.to_string(),
                            value,
                        },
                    )?;
                }
            }
            crate::runlog::asset_instance(
                id.as_u64(),
                &ent_name,
                &rec.guid,
                &rec.asset_id,
                &rec.obj_rel,
                if script_rel.is_some() {
                    "Transform,Mesh,Script"
                } else {
                    "Transform,Mesh"
                },
                pos,
                script_rel.as_deref(),
            );
            Ok(format!(
                "导入 {} → 实例「{ent_name}」#{id:?} mesh={} components={} pos=({:.3},{:.3},{:.3}){}",
                rec.asset_id,
                rec.obj_rel,
                if script_rel.is_some() {
                    "Transform,Mesh,Script"
                } else {
                    "Transform,Mesh"
                },
                pos[0],
                pos[1],
                pos[2],
                script_rel
                    .map(|s| format!(" script={s}"))
                    .unwrap_or_default()
            ))
        }
        // `asset_instance`：把已导入的资产放进场景（不重新导入），同样记 `t=asset_instance`。
        "asset_instance" => {
            let project = match str_of(cmd, "project") {
                Some(p) => resolve(_base, &p),
                None => std::env::var_os("BECF_PROJECT_ROOT")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| project_root_from(_base)),
            };
            let asset = crate::asset_import::sanitize_id(
                &str_of(cmd, "asset").ok_or("asset_instance 缺少 asset")?,
            );
            let obj_rel = match crate::asset_import::asset_obj_path(&project, &asset) {
                Some(_) => format!("assets/models/{asset}/{asset}.obj"),
                None => {
                    return Err(format!(
                        "资产不存在：assets/models/{asset}/asset.json（先跑 import_model 或用 imports 段）"
                    ))
                }
            };
            let man = crate::asset_import::asset_manifest(&project, &asset);
            let ent_name = str_of(cmd, "name").unwrap_or_else(|| asset.clone());
            // `replace:"<实体>"`：装到已选对象上（Unity 里换 MeshFilter 的 mesh），不新建实体。
            let id = match str_of(cmd, "replace") {
                Some(target) => {
                    let id = lookup(model, &target)?;
                    let has_mesh = model
                        .world
                        .get(id)
                        .map(|e| e.mesh.is_some())
                        .unwrap_or(false);
                    if !has_mesh {
                        apply(
                            model,
                            EntityCommand::AddComponent {
                                entity: id,
                                kind: ComponentKind::Mesh,
                            },
                        )?;
                    }
                    if let Some(e) = model.world.get_mut(id) {
                        if matches!(e.kind, EntityKind::Group) {
                            e.kind = EntityKind::Mesh;
                        }
                    }
                    id
                }
                None => {
                    let parent = match str_of(cmd, "parent") {
                        Some(p) => Some(lookup(model, &p)?),
                        None => None,
                    };
                    let id = apply_new(
                        model,
                        EntityCommand::CreateEntity {
                            name: ent_name.clone(),
                            parent,
                        },
                    )?;
                    if let Some(e) = model.world.get_mut(id) {
                        e.kind = EntityKind::Mesh;
                    }
                    apply(
                        model,
                        EntityCommand::AddComponent {
                            entity: id,
                            kind: ComponentKind::Mesh,
                        },
                    )?;
                    id
                }
            };
            for (field, value) in [("volume", "obj".to_string()), ("segment", asset.clone())] {
                apply(
                    model,
                    EntityCommand::SetComponentProp {
                        entity: id,
                        kind: ComponentKind::Mesh,
                        index: 0,
                        field: field.to_string(),
                        value: crate::component::FieldValue::Text(value),
                    },
                )?;
            }
            let pos = vec3_of(cmd, "pos").unwrap_or([0.0, 0.0, 0.0]);
            let yaw = num_of(cmd, "yaw").unwrap_or(0.0);
            let scale = vec3_of(cmd, "scale").unwrap_or([1.0, 1.0, 1.0]);
            apply(
                model,
                EntityCommand::SetTransform {
                    entity: id,
                    pos,
                    yaw,
                    scale,
                },
            )?;
            let mut script_rel: Option<String> = None;
            if let Some(raw) = str_of(cmd, "script") {
                let (path, _lang) = crate::editor_assetdb::resolve_script(&project, &raw)
                    .map_err(|e| format!("asset_instance 脚本校验失败：{e}"))?;
                let event = str_of(cmd, "event").unwrap_or_else(|| "tick".to_string());
                apply(
                    model,
                    EntityCommand::BindScript {
                        entity: id,
                        path: path.clone(),
                        event,
                    },
                )?;
                script_rel = Some(path);
            }
            // 导入设置 `generate_colliders`：box → Collider.size = bounds.size × 实体缩放；
            // mesh → shape=mesh。`collider:false` 显式关掉（Mesh 组件默认会带 0 号 Collider）。
            let gen = man
                .as_ref()
                .map(|m| m.settings.generate_colliders.clone())
                .unwrap_or_else(|| "none".to_string());
            let mut collider_note = String::new();
            if bool_of(cmd, "collider").unwrap_or(true) && gen != "none" {
                let shape = if gen == "mesh" { 3u8 } else { 0u8 };
                let b = man.as_ref().map(|m| m.bounds.size()).unwrap_or([1.0, 1.0, 1.0]);
                let size = [
                    (b[0] * scale[0]).max(0.01),
                    (b[1] * scale[1]).max(0.01),
                    (b[2] * scale[2]).max(0.01),
                ];
                let has_col = model
                    .world
                    .get(id)
                    .map(|e| !e.colliders.is_empty())
                    .unwrap_or(false);
                if !has_col {
                    apply(
                        model,
                        EntityCommand::AddComponent {
                            entity: id,
                            kind: ComponentKind::Collider,
                        },
                    )?;
                }
                for (field, value) in [
                    ("shape", crate::component::FieldValue::Choice(shape)),
                    ("size", crate::component::FieldValue::Vec3(size)),
                ] {
                    apply(
                        model,
                        EntityCommand::SetComponentProp {
                            entity: id,
                            kind: ComponentKind::Collider,
                            index: 0,
                            field: field.to_string(),
                            value,
                        },
                    )?;
                }
                collider_note = format!(" collider={gen} size=({:.2},{:.2},{:.2})", size[0], size[1], size[2]);
            }
            let guid = man
                .as_ref()
                .map(|m| m.guid.clone())
                .unwrap_or_default();
            crate::runlog::asset_instance(
                id.as_u64(),
                &ent_name,
                &guid,
                &asset,
                &obj_rel,
                if script_rel.is_some() {
                    "Transform,Mesh,Script"
                } else {
                    "Transform,Mesh"
                },
                pos,
                script_rel.as_deref(),
            );
            Ok(format!(
                "实例「{ent_name}」#{id:?} asset={asset} mesh={obj_rel} pos=({:.2},{:.2},{:.2}){}{}",
                pos[0],
                pos[1],
                pos[2],
                script_rel
                    .map(|s| format!(" script={s}"))
                    .unwrap_or_default(),
                collider_note
            ))
        }
        // `reimport`：按 `asset.json` 记录的源副本重跑导入（资产热更新；不动场景，只换网格与哈希）。
        "reimport" => {
            let project = match str_of(cmd, "project") {
                Some(p) => resolve(_base, &p),
                None => std::env::var_os("BECF_PROJECT_ROOT")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| project_root_from(_base)),
            };
            let asset = str_of(cmd, "asset").ok_or("reimport 缺少 asset")?;
            let rec = crate::asset_import::reimport(&project, &asset)?;
            Ok(format!(
                "重导 {} guid={} mesh={} tris={} parts={} sha256={}",
                rec.asset_id,
                rec.guid,
                rec.obj_rel,
                rec.tris,
                rec.parts,
                &rec.source_sha256[..16.min(rec.source_sha256.len())]
            ))
        }
        // ── P0-F：组件级列表（Inspector 选择/启停） ─────────────────────
        "sky" => {
            // 场景级天空：设置/查询（不写实体，不需要天空 Mesh）。
            let mut s = model.world.sky.clone();
            if let Some(v) = str_of(cmd, "mode") {
                s.mode = crate::skybox::SkyboxMode::parse(&v)
                    .ok_or_else(|| format!("未知 sky.mode：{v}（procedural|cubemap|solid|none）"))?;
            }
            if let Some(c) = color_of(cmd, "top") { s.top = c; }
            if let Some(c) = color_of(cmd, "horizon") { s.horizon = c; }
            if let Some(c) = color_of(cmd, "bottom") { s.bottom = c; }
            if let Some(c) = color_of(cmd, "sun_color") { s.sun_color = c; }
            if let Some(x) = num_of(cmd, "exposure") { s.exposure = x; }
            if let Some(x) = num_of(cmd, "sun_size") { s.sun_size = x; }
            if let Some(d) = vec3_of(cmd, "sun_dir") { s.sun_dir = d; }
            if let Some(v) = str_of(cmd, "cubemap") { s.cubemap = v; }
            s = s.sanitized()?;
            model.world.sky = s.clone();
            Ok(format!(
                "sky mode={} top=0x{:06x} horizon=0x{:06x} bottom=0x{:06x} exposure={:.3} sun={:.3},{:.3},{:.3} sun_color=0x{:06x} sun_size={:.3} cubemap={}",
                s.mode.as_str(), s.top, s.horizon, s.bottom, s.exposure,
                s.sun_dir[0], s.sun_dir[1], s.sun_dir[2], s.sun_color, s.sun_size,
                if s.cubemap.is_empty() { "-" } else { s.cubemap.as_str() }
            ))
        }
        "components" => {
            let id = entity_ref(model, cmd)?;
            let e = model
                .world
                .get(id)
                .ok_or_else(|| format!("实体 #{id:?} 不存在"))?;
            let mut lines = Vec::new();
            for (nth, cd) in crate::component::list_with_index(e) {
                let has_enabled = crate::component::schema(cd.kind)
                    .fields
                    .iter()
                    .any(|f| f.name == "enabled");
                let enabled = if has_enabled {
                    match crate::component::get_field(e, cd.kind, nth, "enabled") {
                        Some(crate::component::FieldValue::Bool(b)) => format!("{b}"),
                        _ => "?".into(),
                    }
                } else {
                    "-".into()
                };
                lines.push(format!(
                    "component index={} kind={} label={} enabled={} summary={}",
                    nth,
                    cd.kind.as_str().to_ascii_lowercase(),
                    crate::component::schema(cd.kind).label,
                    enabled,
                    crate::component::summary(e, cd.kind, nth)
                ));
            }
            Ok(lines.join("\n"))
        }
        "bounds" => {
            // 只读包围盒查询（双击聚焦用的同一 API），给自动化/验收出数。
            let want = str_of(cmd, "entity").unwrap_or_else(|| "*".to_string());
            let targets: Vec<EntityId> = if want == "*" {
                model.world.entities.iter().map(|e| e.id).collect()
            } else {
                vec![entity_ref(model, cmd)?]
            };
            let mut lines = Vec::new();
            for id in targets {
                let name = model
                    .world
                    .get(id)
                    .map(|e| e.name.clone())
                    .unwrap_or_default();
                match crate::scene_bounds::node_bounds(&model.world, id) {
                    Some(b) => {
                        let c = b.center();
                        let s = b.size();
                        lines.push(format!(
                            "{name}: source={} center=({:.3},{:.3},{:.3}) size=({:.3},{:.3},{:.3}) \
                             radius={:.3} aabb=[{:.3},{:.3},{:.3}]-[{:.3},{:.3},{:.3}]",
                            b.source.as_str(),
                            c[0], c[1], c[2],
                            s[0], s[1], s[2],
                            b.radius(),
                            b.min[0], b.min[1], b.min[2],
                            b.max[0], b.max[1], b.max[2]
                        ));
                    }
                    None => lines.push(format!("{name}: <无包围盒>")),
                }
            }
            Ok(lines.join("\n"))
        }
        "enabled" => {
            // 组件启用/禁用（Unity 检查器卡片头部勾选）。
            let id = entity_ref(model, cmd)?;
            let kind = component_kind(&str_of(cmd, "kind").ok_or("enabled 缺少 kind")?)?;
            let idx = num_of(cmd, "index").unwrap_or(0.0).max(0.0) as usize;
            let value = bool_of(cmd, "value")
                .or_else(|| bool_of(cmd, "enabled"))
                .ok_or("enabled 缺少 value(true/false)")?;
            apply(model, EntityCommand::SetComponentProp {
                entity: id,
                kind,
                index: idx,
                field: "enabled".to_string(),
                value: FieldValue::Bool(value),
            })?;
            Ok(format!("#{id:?} {} enabled={value}", kind.as_str()))
        }
        // ── 2D：精灵 / 逐帧动画复合 op（字段口径见 docs/2d/2D-组件字段与无头op契约.md） ──
        "sprite" => {
            let id = entity_ref(model, cmd)?;
            ensure_component(model, id, ComponentKind::Sprite)?;
            let mut changed = 0usize;
            if let Some(t) = str_of(cmd, "texture") {
                set_comp(model, id, ComponentKind::Sprite, "texture", FieldValue::Text(t))?;
                changed += 1;
            }
            if let Some(c) = vec2_of(cmd, "cell") {
                set_comp(model, id, ComponentKind::Sprite, "cell_w", FieldValue::I32(c[0] as i32))?;
                set_comp(model, id, ComponentKind::Sprite, "cell_h", FieldValue::I32(c[1] as i32))?;
                changed += 2;
            }
            for (key, field) in [("columns", "columns"), ("rows", "rows"), ("frame", "frame"), ("order", "order")] {
                if let Some(v) = num_of(cmd, key) {
                    set_comp(model, id, ComponentKind::Sprite, field, FieldValue::I32(v as i32))?;
                    changed += 1;
                }
            }
            if let Some(r) = cmd.get("region").and_then(Json::as_arr) {
                if r.len() == 4 {
                    let nums: Vec<i64> = r.iter().filter_map(|x| x.as_f64().map(|f| f as i64)).collect();
                    if nums.len() == 4 {
                        set_comp(
                            model,
                            id,
                            ComponentKind::Sprite,
                            "region",
                            FieldValue::Text(format!("{},{},{},{}", nums[0], nums[1], nums[2], nums[3])),
                        )?;
                        changed += 1;
                    }
                } else if let Some(t) = str_of(cmd, "region") {
                    set_comp(model, id, ComponentKind::Sprite, "region", FieldValue::Text(t))?;
                    changed += 1;
                }
            } else if let Some(t) = str_of(cmd, "region") {
                set_comp(model, id, ComponentKind::Sprite, "region", FieldValue::Text(t))?;
                changed += 1;
            }
            if let Some(p) = vec2_of(cmd, "pivot") {
                set_comp(model, id, ComponentKind::Sprite, "pivot", FieldValue::Vec2(p))?;
                changed += 1;
            }
            if let Some(v) = num_of(cmd, "pixels_per_unit").or_else(|| num_of(cmd, "ppu")) {
                set_comp(model, id, ComponentKind::Sprite, "pixels_per_unit", FieldValue::F32(v))?;
                changed += 1;
            }
            if let Some(l) = str_of(cmd, "sorting_layer") {
                set_comp(model, id, ComponentKind::Sprite, "sorting_layer", FieldValue::Text(l))?;
                changed += 1;
            }
            if let Some(v) = num_of(cmd, "color") {
                set_comp(model, id, ComponentKind::Sprite, "color", FieldValue::Color(v as u32))?;
                changed += 1;
            }
            for key in ["flip_x", "flip_y", "visible", "enabled"] {
                if let Some(b) = bool_of(cmd, key) {
                    set_comp(model, id, ComponentKind::Sprite, key, FieldValue::Bool(b))?;
                    changed += 1;
                }
            }
            let tex = model
                .world
                .get(id)
                .and_then(|e| e.sprites.first())
                .map(|s| s.texture.clone())
                .unwrap_or_default();
            Ok(format!("#{id:?} Sprite texture={tex}（{changed} 个字段）"))
        }
        "anim" => {
            let id = entity_ref(model, cmd)?;
            ensure_component(model, id, ComponentKind::SpriteAnimation)?;
            let mut changed = 0usize;
            if let Some(c) = str_of(cmd, "clip") {
                set_comp(model, id, ComponentKind::SpriteAnimation, "clip", FieldValue::Text(c))?;
                changed += 1;
            }
            if let Some(v) = num_of(cmd, "row") {
                set_comp(model, id, ComponentKind::SpriteAnimation, "row", FieldValue::I32(v as i32))?;
                changed += 1;
            }
            if let Some(seq) = cmd.get("sequence").and_then(Json::as_arr) {
                let items: Vec<String> = seq
                    .iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect();
                if !items.is_empty() {
                    set_comp(
                        model,
                        id,
                        ComponentKind::SpriteAnimation,
                        "sequence",
                        FieldValue::Text(items.join(",")),
                    )?;
                    // 首帧纹理同步到 Sprite，避免"有动画没图"。
                    set_comp(model, id, ComponentKind::Sprite, "texture", FieldValue::Text(items[0].clone()))?;
                    changed += 1;
                }
            } else if let Some(t) = str_of(cmd, "sequence") {
                set_comp(model, id, ComponentKind::SpriteAnimation, "sequence", FieldValue::Text(t))?;
                changed += 1;
            }
            if let Some(fr) = cmd.get("frames").and_then(Json::as_arr) {
                let nums: Vec<String> = fr
                    .iter()
                    .filter_map(|x| x.as_f64().map(|f| (f as i64).to_string()))
                    .collect();
                if !nums.is_empty() {
                    set_comp(
                        model,
                        id,
                        ComponentKind::SpriteAnimation,
                        "frames",
                        FieldValue::Text(nums.join(",")),
                    )?;
                    changed += 1;
                }
            } else if let Some(t) = str_of(cmd, "frames") {
                set_comp(model, id, ComponentKind::SpriteAnimation, "frames", FieldValue::Text(t))?;
                changed += 1;
            }
            if let Some(v) = num_of(cmd, "fps") {
                set_comp(model, id, ComponentKind::SpriteAnimation, "fps", FieldValue::F32(v))?;
                changed += 1;
            }
            if let Some(v) = num_of(cmd, "speed") {
                set_comp(model, id, ComponentKind::SpriteAnimation, "speed", FieldValue::F32(v))?;
                changed += 1;
            }
            for key in ["loop", "playing", "autoplay", "enabled"] {
                if let Some(b) = bool_of(cmd, key) {
                    set_comp(model, id, ComponentKind::SpriteAnimation, key, FieldValue::Bool(b))?;
                    changed += 1;
                }
            }
            if let Some(ev) = cmd.get("events") {
                if let Some(obj) = obj_pairs(ev) {
                    let text = obj
                        .iter()
                        .map(|(k, v)| format!("{k}:{v}"))
                        .collect::<Vec<_>>()
                        .join(",");
                    set_comp(model, id, ComponentKind::SpriteAnimation, "events", FieldValue::Text(text))?;
                    changed += 1;
                } else if let Some(t) = ev.as_str() {
                    set_comp(model, id, ComponentKind::SpriteAnimation, "events", FieldValue::Text(t.to_string()))?;
                    changed += 1;
                }
            }
            let clip = model
                .world
                .get(id)
                .and_then(|e| e.sprite_anims.first())
                .map(|a| a.clip.clone())
                .unwrap_or_default();
            Ok(format!("#{id:?} SpriteAnimation clip={clip}（{changed} 个字段）"))
        }
        "component" => {            let id = entity_ref(model, cmd)?;
            let kind = component_kind(&str_of(cmd, "kind").ok_or("component 缺少 kind")?)?;
            apply(model, EntityCommand::AddComponent { entity: id, kind })?;
            Ok(format!("#{id:?} 添加 {}", kind.as_str()))
        }
        // 通用组件读写：任何进了组件注册表（schema）的 kind 都能用，字段名/类型都查 schema，
        // 不在这里另抄一份字段表 —— 加新组件只要注册即有无头能力。
        "set_component" => {
            let id = entity_ref(model, cmd)?;
            let kind = op_component_kind(&str_of(cmd, "kind").ok_or("set_component 缺少 kind")?)?;
            let index = num_of(cmd, "index").unwrap_or(0.0).max(0.0) as usize;
            let field = str_of(cmd, "field").ok_or("set_component 缺少 field")?;
            let raw = cmd.get("value").ok_or("set_component 缺少 value")?;
            // 粒子：`emitting` 与老字段名（rate/lifetime/speed/size/color）映射到 Unity 点号字段；
            // 其余组件统一过 Unity→注册表字段名（useGravity → gravity 等）。
            let canon = canon_field(kind, &field);
            let look_field: &str = if kind == ComponentKind::Particle {
                if crate::particles::is_runtime_field(&field) {
                    "main.play_on_awake"
                } else {
                    crate::particles::legacy_alias(&canon)
                }
            } else {
                canon.as_str()
            };
            let def = crate::component::schema(kind).field(look_field).copied();
            // 字段不在 schema 里也可能是运行时字段/别名：交给 `component::set_field` 判定，
            // 它会给「可用字段」清单；这里只按 JSON 形状推断值类型。
            let value = match &def {
                Some(d) => field_value_of(raw, d)?,
                None => infer_field_value(raw)?,
            };
            let before = crate::component::get_field(
                model.world.get(id).ok_or("实体不存在")?,
                kind,
                index,
                &canon,
            )
            .map(|v| v.display())
            .unwrap_or_else(|| "-".into());
            apply(
                model,
                EntityCommand::SetComponentProp {
                    entity: id,
                    kind,
                    index,
                    field: canon.clone(),
                    value: value.clone(),
                },
            )?;
            Ok(format!(
                "#{id:?} {}[{index}].{field}: {before} -> {}",
                kind.as_str(),
                value.display()
            ))
        }
        "get_component" => {
            let id = entity_ref(model, cmd)?;
            let kind = op_component_kind(&str_of(cmd, "kind").ok_or("get_component 缺少 kind")?)?;
            let index = num_of(cmd, "index").unwrap_or(0.0).max(0.0) as usize;
            let e = model.world.get(id).ok_or("实体不存在")?;
            let sch = crate::component::schema(kind);
            let want_raw = str_of(cmd, "field");
            let want = want_raw.clone().map(|w| {
                if kind == ComponentKind::Particle && !crate::particles::is_runtime_field(&w) {
                    crate::particles::legacy_alias(&w).to_string()
                } else {
                    w
                }
            });
            let mut lines = Vec::new();
            for f in sch.fields {
                if let Some(w) = &want {
                    if f.name != w {
                        continue;
                    }
                }
                let lookup = want_raw.as_deref().unwrap_or(f.name);
                match crate::component::get_field(e, kind, index, lookup) {
                    Some(v) => lines.push(format!(
                        "{}[{index}].{}={}",
                        kind.as_str(),
                        f.name,
                        v.display()
                    )),
                    None => lines.push(format!(
                        "{}[{index}].{}=<缺失>",
                        kind.as_str(),
                        f.name
                    )),
                }
            }
            if lines.is_empty() {
                return Err(format!(
                    "组件 {} 没有字段 {}（或该实例不存在）",
                    kind.as_str(),
                    want.unwrap_or_default()
                ));
            }
            Ok(lines.join("\n"))
        }
        // 粒子播放控制：只改组件真实状态（emitting），运行时按该状态推进。
        "particle_play" | "particle_stop" | "particle_emit" => {
            let id = entity_ref(model, cmd)?;
            let index = num_of(cmd, "index").unwrap_or(0.0).max(0.0) as usize;
            let on = op != "particle_stop";
            apply(
                model,
                EntityCommand::SetComponentProp {
                    entity: id,
                    kind: ComponentKind::Particle,
                    index,
                    field: "emitting".to_string(),
                    value: FieldValue::Bool(on),
                },
            )?;
            let n = model
                .world
                .get(id)
                .map(|e| e.particles.get(index).map(|p| p.sys.emission.rate_over_time).unwrap_or(0.0))
                .unwrap_or(0.0);
            Ok(format!(
                "#{id:?} particle[{index}] emitting={on} rate={n:.1}"
            ))
        }
        "particle_burst" => {
            // 一次性爆发：直接调运行时 `burst`（与 Emit Module 的 Burst 同一条路径）。
            let id = entity_ref(model, cmd)?;
            let index = num_of(cmd, "index").unwrap_or(0.0).max(0.0) as usize;
            let amount = num_of(cmd, "amount").unwrap_or(10.0).max(0.0) as u32;
            let e = model.world.get_mut(id).ok_or_else(|| format!("实体 {id:?} 不存在"))?;
            let origin = e.transform.pos;
            let p = e
                .particles
                .get_mut(index)
                .ok_or_else(|| format!("实体「{}」没有第 {index} 个粒子组件", e.name))?;
            let sys = p.sys.clone();
            p.rt.burst(&sys, origin, amount);
            Ok(format!(
                "#{id:?} particle[{index}] burst={amount} alive={} sim=cpu render=gpu",
                p.rt.alive.len()
            ))
        }
        "remove_component" => {
            let id = entity_ref(model, cmd)?;
            let kind = component_kind(&str_of(cmd, "kind").ok_or("remove_component 缺少 kind")?)?;
            apply(model, EntityCommand::RemoveComponent { entity: id, kind })?;
            Ok(format!("#{id:?} 移除 {}", kind.as_str()))
        }
        // Unity 语义的别名入口：`add_component` 认 rigidbody / box_collider / sphere_collider /
        // capsule_collider，落到注册表的 Rigidbody / Collider（形状写入 Collider.shape）。
        "add_component" => {
            let id = entity_ref(model, cmd)?;
            let raw = str_of(cmd, "kind").ok_or("add_component 缺少 kind")?;
            let key = raw.trim().to_ascii_lowercase().replace([' ', '-'], "_");
            let (kind, shape) = match key.as_str() {
                "boxcollider" | "box_collider" => (ComponentKind::Collider, Some(0u8)),
                "spherecollider" | "sphere_collider" => (ComponentKind::Collider, Some(1)),
                "capsulecollider" | "capsule_collider" => (ComponentKind::Collider, Some(2)),
                "meshcollider" | "mesh_collider" => (ComponentKind::Collider, Some(3)),
                "physics" => (ComponentKind::Physics, None),
                "audiosource" | "audio_source" => (ComponentKind::Audio, None),

                _ => (component_kind(&raw)?, None),
            };
            apply(model, EntityCommand::AddComponent { entity: id, kind })?;
            if let Some(s) = shape {
                let nth = crate::component::count(model.world.get(id).ok_or("实体不存在")?, kind) - 1;
                apply(
                    model,
                    EntityCommand::SetComponentProp {
                        entity: id,
                        kind,
                        index: nth,
                        field: "shape".to_string(),
                        value: FieldValue::U32(s as u32),
                    },
                )?;
            }
            Ok(format!("#{id:?} 添加 {}（{raw}）", kind.as_str()))
        }
        // 物理运行期：全部转调引擎 [`crate::physics_runtime::PhysicsRuntime`]（与编辑器 Play、
        // 脚本宿主同一套），无头层不另写积分/速度表。
        "rigidbody_velocity" => {
            let id = entity_ref(model, cmd)?;
            let v = if let Some(a) = vec3_of(cmd, "velocity") {
                a
            } else if let Some(y) = num_of(cmd, "vy").or_else(|| num_of(cmd, "y")) {
                [0.0, y, 0.0]
            } else {
                return Err("rigidbody_velocity 缺少 velocity 或 vy".to_string());
            };
            with_phys(|p| p.set_velocity(id, v));
            Ok(format!("#{id:?} v=({:.3},{:.3},{:.3})", v[0], v[1], v[2]))
        }
        "add_force" => {
            let id = entity_ref(model, cmd)?;
            let f = if let Some(a) = vec3_of(cmd, "force") {
                a
            } else if let Some(y) = num_of(cmd, "y") {
                [0.0, y, 0.0]
            } else {
                return Err("add_force 缺少 force 或 y".to_string());
            };
            with_phys(|p| p.add_force(&model.world, id, f))?;
            let v = with_phys(|p| p.velocity(id));
            Ok(format!(
                "#{id:?} force=({:.2},{:.2},{:.2}) v=({:.3},{:.3},{:.3})",
                f[0], f[1], f[2], v[0], v[1], v[2]
            ))
        }
        "add_impulse" => {
            let id = entity_ref(model, cmd)?;
            let j = vec3_of(cmd, "impulse")
                .or_else(|| num_of(cmd, "y").map(|y| [0.0, y, 0.0]))
                .ok_or("add_impulse 缺少 impulse 或 y")?;
            with_phys(|p| p.add_impulse(&model.world, id, j))?;
            let v = with_phys(|p| p.velocity(id));
            Ok(format!(
                "#{id:?} impulse=({:.2},{:.2},{:.2}) v=({:.3},{:.3},{:.3})",
                j[0], j[1], j[2], v[0], v[1], v[2]
            ))
        }
        // Unity 的“跳跃”是脚本写的：着地才给向上速度；未着地直接报错（不静默起跳）。
        "jump" => {
            let id = entity_ref(model, cmd)?;
            let speed = num_of(cmd, "speed").unwrap_or(6.0);
            let v = with_phys(|p| p.try_jump(id, speed))?;
            Ok(format!("#{id:?} jump speed={speed:.2} v=({:.3},{:.3},{:.3})", v[0], v[1], v[2]))
        }
        // ── 离线音频（无设备可测）：一律走共享 host `RuntimeApi::audio_*`，
        //    解码/混音/写 WAV 都在引擎侧，这里只补统计与场景监听器定位。
        "audio_play" | "audio_play_one_shot" => {
            let id = entity_ref(model, cmd)?;
            let index = num_of(cmd, "index").unwrap_or(0.0).max(0.0) as usize;
            let e = model.world.get(id).ok_or("实体不存在")?;
            let src = e
                .audios
                .get(index)
                .ok_or_else(|| format!("实体「{}」没有第 {index} 个 Audio 组件", e.name))?
                .clone();
            let clip_rel = str_of(cmd, "clip").unwrap_or_else(|| src.clip.clone());
            if clip_rel.trim().is_empty() {
                return Err(format!(
                    "实体「{}」的 Audio[{index}] 没有 clip：先 set_component field=clip",
                    e.name
                ));
            }
            let project = match str_of(cmd, "project") {
                Some(p) => resolve(_base, &p),
                None => std::env::var_os("BECF_PROJECT_ROOT")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| project_root_from(_base)),
            };
            // wav 路径按项目根解析（与 clip 同口径）；绝对路径原样用。
            let wav = str_of(cmd, "wav").map(|w| {
                let p = std::path::Path::new(&w);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    project.join(p)
                }
            });
            let secs = num_of(cmd, "secs").unwrap_or(0.5).clamp(0.01, 10.0);
            let one_shot = op == "audio_play_one_shot";
            let (desc, mixed) = with_audio_host(|api| -> Result<_, String> {
                let l = scene_listener(model);
                crate::audio::set_listener(l[0], l[1], l[2]);
                // op 级覆盖：先写组件（引擎会把在播 voice 一起改），再起播。
                if let Some(v) = num_of(cmd, "volume").filter(|_| !one_shot) {
                    api.audio_set(
                        &mut model.world,
                        id,
                        index,
                        "volume",
                        crate::component::FieldValue::F32(v.clamp(0.0, 1.0)),
                    )?;
                }
                if let Some(p) = num_of(cmd, "pitch") {
                    api.audio_set(
                        &mut model.world,
                        id,
                        index,
                        "pitch",
                        crate::component::FieldValue::F32(p.clamp(0.01, 3.0)),
                    )?;
                }
                let desc = if one_shot {
                    let vol = num_of(cmd, "volume").unwrap_or(src.volume).clamp(0.0, 1.0);
                    api.audio_play_one_shot(&model.world, id, &clip_rel, vol, &project)?
                } else {
                    api.audio_play(&model.world, id, index, &project)?
                };
                // 只有显式给了 wav 才混一段导出（混音会推进游标＝真实播放；默认不偷跑）。
                let mixed = match &wav {
                    Some(w) => {
                        // 复用刚混好的缓冲写盘：再混一次会把游标多推 0.5 s，统计与 WAV 对不上。
                        let m = api.audio_mix_offline(secs);
                        crate::audio::write_wav_mono(w, &m, crate::audio::AUDIO_SR)?;
                        Some(m)
                    }
                    None => None,
                };
                Ok((desc, mixed))
            })?;
            let (peak, rms) = mixed.as_deref().map(peak_rms).unwrap_or((0.0, 0.0));
            let cur = model
                .world
                .get(id)
                .and_then(|e| e.audios.get(index).cloned())
                .unwrap_or(src.clone());
            let l = scene_listener(model);
            let p = model.world.get(id).map(|e| e.transform.pos).unwrap_or([0.0; 3]);
            let dist = ((p[0] - l[0]).powi(2) + (p[1] - l[1]).powi(2) + (p[2] - l[2]).powi(2))
                .sqrt();
            let atten = if cur.spatial {
                1.0 + (crate::audio::attenuation(dist.max(cur.min_dist)) - 1.0)
                    * cur.spatial_blend.clamp(0.0, 1.0)
            } else {
                1.0
            };
            let extra = match &mixed {
                Some(m) => format!(
                    " secs={secs:.2} peak={peak:.3} rms={rms:.4} mixed_samples={} wav={}",
                    m.len(),
                    wav.as_ref().map(|w| w.display().to_string()).unwrap_or_default()
                ),
                None => String::new(),
            };
            Ok(format!(
                "#{id:?} audio[{index}] {} {desc} vol={:.2} pitch={:.2} spatial_blend={:.2} dist={dist:.2} atten={atten:.3}{extra}",
                if one_shot { "one_shot" } else { "played" },
                cur.volume,
                cur.pitch,
                cur.spatial_blend
            ))
        }        // Play 进场（Unity 语义）：同步监听器（Listener 组件 → 主相机）并起播所有 play_on_awake。
        "audio_start_scene" => {
            let project = match str_of(cmd, "project") {
                Some(p) => resolve(_base, &p),
                None => std::env::var_os("BECF_PROJECT_ROOT")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| project_root_from(_base)),
            };
            let n = with_audio_host(|api| api.audio_start_scene(&model.world, &project));
            let l = with_audio_host(|api| api.audio_listener_volume_get());
            Ok(format!(
                "audio start_scene：起播 {n} 个 play_on_awake AudioSource，listener.volume={l:.2}"
            ))
        }
        // 当前 voice 表的离线混音：统计 +（可选）WAV。
        "audio_mix" => {
            let secs = num_of(cmd, "secs").unwrap_or(0.5).clamp(0.01, 10.0);
            let project = match str_of(cmd, "project") {
                Some(p) => resolve(_base, &p),
                None => std::env::var_os("BECF_PROJECT_ROOT")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| project_root_from(_base)),
            };
            let wav = str_of(cmd, "wav").map(|w| {
                let p = std::path::Path::new(&w);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    project.join(p)
                }
            });
            let (mixed, wrote) = with_audio_host(|api| -> Result<_, String> {
                let mixed = api.audio_mix_offline(secs);
                let wrote = match &wav {
                    Some(w) => {
                        // 同一缓冲写盘（不再混第二遍）。
                        crate::audio::write_wav_mono(w, &mixed, crate::audio::AUDIO_SR)?;
                        Some(mixed.len())
                    }
                    None => None,
                };
                Ok((mixed, wrote))
            })?;
            let (peak, rms) = peak_rms(&mixed);
            let extra = match (&wav, wrote) {
                (Some(w), Some(n)) => format!(" wav={} wav_samples={n}", w.display()),
                _ => String::new(),
            };
            Ok(format!(
                "audio mix secs={secs:.2} samples={} peak={peak:.3} rms={rms:.4}{extra}",
                mixed.len()
            ))
        }
        // 监听器位置：可直接给坐标，也可指向实体（取 Transform）。
        "set_listener" => {
            let p = if let Some(id) = cmd.get("entity").and_then(|v| v.as_str()) {
                let e = model
                    .world
                    .entities
                    .iter()
                    .find(|e| e.name == id)
                    .ok_or_else(|| format!("实体「{id}」不存在"))?;
                e.transform.pos
            } else {
                [
                    num_of(cmd, "x").unwrap_or(0.0),
                    num_of(cmd, "y").unwrap_or(0.0),
                    num_of(cmd, "z").unwrap_or(0.0),
                ]
            };
            crate::audio::set_listener(p[0], p[1], p[2]);
            Ok(format!("listener = [{:.2}, {:.2}, {:.2}]", p[0], p[1], p[2]))
        }
        "audio_stop" => {
            // 给了 entity 就只停该实体（Unity Stop()），否则整场景停。
            let n = match cmd.get("entity").and_then(|v| v.as_str()) {
                Some(name) => {
                    let id = entity_ref(model, cmd)?;
                    let _ = name;
                    with_audio_host(|api| api.audio_stop_entity(id))
                }
                None => with_audio_host(|api| api.audio_stop()),
            };
            Ok(format!("audio stop：停掉 {n} 个 voice"))
        }
        "audio_pause" => {
            let pause = cmd.get("value").and_then(|v| v.as_bool()).unwrap_or(true);
            with_audio_host(|api| {
                if pause {
                    api.audio_pause();
                } else {
                    api.audio_resume();
                }
            });
            let state = with_audio_host(|api| {
                model
                    .world
                    .entities
                    .iter()
                    .filter_map(|e| e.audios.first().map(|_| e.id))
                    .map(|id| api.audio_state(id).3)
                    .sum::<usize>()
            });
            Ok(format!("audio paused={pause} voices={state}"))
        }
        "audio_state" => {
            let id = entity_ref(model, cmd)?;
            let (playing, t, clip, n) = with_audio_host(|api| api.audio_state(id));
            Ok(format!(
                "#{id:?} playing={playing} time={t:.3}s clip={clip} voices={n}"
            ))
        }
        "audio_listener_volume" => {
            let v = match num_of(cmd, "value") {
                Some(v) => with_audio_host(|api| api.audio_listener_volume(v)),
                None => with_audio_host(|api| api.audio_listener_volume_get()),
            };
            Ok(format!("AudioListener.volume={v:.2}"))
        }        // Unity：重力是世界设置（Physics.gravity），不是组件；Rigidbody.useGravity 才是个体开关。
        "gravity" => {
            if let Some(g) = vec3_of(cmd, "value").or_else(|| vec3_of(cmd, "g")) {
                with_phys(|p| p.set_gravity(g));
                Ok(format!("gravity=({:.3},{:.3},{:.3})", g[0], g[1], g[2]))
            } else {
                let g = with_phys(|p| p.gravity());
                Ok(format!("gravity=({:.3},{:.3},{:.3})", g[0], g[1], g[2]))
            }
        }        "is_grounded" => {
            let id = entity_ref(model, cmd)?;
            let g = with_phys(|p| p.is_grounded(id));
            let y = model.world.get(id).map(|e| e.transform.pos[1]).unwrap_or(f32::NAN);
            Ok(format!("#{id:?} grounded={g} y={y:.4}"))
        }
        "physics_step" => {
            let dt = num_of(cmd, "dt").unwrap_or(1.0 / 60.0);
            let steps = num_of(cmd, "steps").unwrap_or(1.0).max(0.0) as usize;
            if steps == 0 {
                return Err("physics_step 的 steps 必须 ≥ 1".to_string());
            }
            let mut apex = (f32::MIN, 0usize);
            let mut landed: Option<usize> = None;
            let mut last = String::new();
            let mut grounded_n = 0usize;
            for i in 0..steps {
                let st = with_phys(|p| p.step(&mut model.world, dt));
                grounded_n = st.grounded;
                let ids: Vec<EntityId> = model
                    .world
                    .entities
                    .iter()
                    .filter(|e| !e.rigidbodies.is_empty() || e.physics.is_some())
                    .map(|e| e.id)
                    .collect();
                for id in ids {
                    let y = model.world.get(id).map(|e| e.transform.pos[1]).unwrap_or(0.0);
                    let grounded = with_phys(|p| p.is_grounded(id));
                    if grounded && grounded_n > 0 && landed.is_none() {
                        landed = Some(i);
                    }
                    if y > apex.0 {
                        apex = (y, i);
                    }
                    let v = with_phys(|p| p.velocity(id));
                    last = format!("  [{i}] #{} y={y:.4} vy={:.4} grounded={grounded}", id.0, v[1]);
                }
            }
            Ok(format!(
                "physics_step dt={dt:.5} steps={steps} apex_y={:.4}@{} landed_at={} grounded={grounded_n}\n{last}",
                apex.0,
                apex.1,
                landed.map(|i| i.to_string()).unwrap_or_else(|| "-".into())
            ))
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
            // 绑定前按项目根做只读校验：不存在、非法扩展名、绝对路径/越界都显式失败，
            // 不把坏路径静默写进 .bscene。命令脚本可能位于 logs/run，因此项目根解析
            // 与 import_model/asset_instance 保持同一套规则。
            let project = match str_of(cmd, "project") {
                Some(p) => resolve(_base, &p),
                None => std::env::var_os("BECF_PROJECT_ROOT")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| project_root_from(_base)),
            };
            let (path, _lang) = crate::editor_assetdb::resolve_script(&project, &raw)
                .map_err(|e| format!("bind 脚本校验失败：{e}"))?;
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
        "reparent" | "set_parent" => {
            // 改父级：目标是自己/自己的后代时命令层拒绝（防环），错误原文透传。
            let id = entity_ref(model, cmd)?;
            let parent = match str_of(cmd, "parent") {
                Some(p) if p != "-" && !p.trim().is_empty() => Some(lookup(model, &p)?),
                _ => None,
            };
            apply(model, EntityCommand::Reparent {
                entity: id,
                new_parent: parent,
            })?;
            Ok(format!("#{id:?} 父级 → {parent:?}"))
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

/// 执行一条命令（不关心是否新建实体）。
fn apply(model: &mut EditorModel, cmd: EntityCommand) -> Result<(), String> {
    cmd.apply(model)
}

/// 执行一条会新建实体的命令，返回新实体句柄。
fn apply_new(model: &mut EditorModel, cmd: EntityCommand) -> Result<EntityId, String> {
    cmd.apply(model)?;
    model
        .last_created
        .ok_or_else(|| "新建后没有记录目标实体".to_string())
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
    // 先走注册表的统一解析（含 volumecloud / volume_cloud / cloud / 体积云 / 云 等别名），
    // 保证 `component` / `remove_component` 与组件注册表口径一致。
    if let Some(k) = ComponentKind::parse(s) {
        return Ok(k);
    }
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

/// 从任意目录向上找 `project.json`，找不到就原样返回（最多上溯 5 层）。
///
/// 无头编辑的命令脚本常落在 `<项目>/logs/run/*.json`，相对路径必须以项目根为基准，
/// 否则 UI 预制体/资产这类"项目相对路径"会解析到 `logs/run/` 下面。
fn project_root_from(base: &Path) -> PathBuf {
    let mut cur = base.to_path_buf();
    for _ in 0..6 {
        if cur.join("project.json").is_file() {
            return cur;
        }
        match cur.parent() {
            Some(p) if p != cur => cur = p.to_path_buf(),
            _ => break,
        }
    }
    base.to_path_buf()
}

fn normalize_rel(p: &str) -> String {
    p.replace('\\', "/")
}

fn str_of(v: &Json, key: &str) -> Option<String> {
    v.get(key).and_then(Json::as_str).map(str::to_string)
}

/// 2D op 辅助：组件不存在就补一个默认实例（幂等）。
fn ensure_component(
    model: &mut EditorModel,
    id: EntityId,
    kind: ComponentKind,
) -> Result<(), String> {
    let has = model
        .world
        .get(id)
        .map(|e| crate::component::count(e, kind) > 0)
        .unwrap_or(false);
    if has {
        return Ok(());
    }
    apply(
        model,
        EntityCommand::AddComponent {
            entity: id,
            kind,
        },
    )
}

/// 2D op 辅助：写一个组件字段（走同一条 `SetComponentProp` 命令链，可撤销）。
fn set_comp(
    model: &mut EditorModel,
    id: EntityId,
    kind: ComponentKind,
    field: &str,
    value: FieldValue,
) -> Result<(), String> {
    apply(
        model,
        EntityCommand::SetComponentProp {
            entity: id,
            kind,
            index: 0,
            field: field.to_string(),
            value,
        },
    )
}

/// JSON 对象 → `(键, 值文本)`；值只接受字符串/数字（帧事件用）。
fn obj_pairs(v: &Json) -> Option<Vec<(String, String)>> {
    let kv = v.as_obj()?;
    let mut out = Vec::new();
    for (k, val) in kv {
        let text = if let Some(s) = val.as_str() {
            s.to_string()
        } else if let Some(n) = val.as_f64() {
            n.to_string()
        } else {
            continue;
        };
        out.push((k.clone(), text));
    }
    Some(out)
}

/// 由 look-at 反解 (yaw, pitch)（弧度，与编辑器相机同口径：yaw=atan2(dx,dz)）。
///
/// 口径与 `scene_meta::CameraView::from_entity` 一致：相机前向
/// `fwd = [sin(yaw)·cos(pitch), -sin(pitch), cos(yaw)·cos(pitch)]`。
/// 因此用 **eye→target** 的方向反解（旧实现用 target→eye，yaw 差 180°、pitch 反号，
/// 结果"相机在平台上方、看向原点"却朝天空看）。
fn yaw_pitch_from_look(eye: [f32; 3], target: [f32; 3]) -> (f32, f32) {
    let d = [target[0] - eye[0], target[1] - eye[1], target[2] - eye[2]];
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-6);
    let n = [d[0] / len, d[1] / len, d[2] / len];
    (n[0].atan2(n[2]), (-n[1]).clamp(-1.5533, 1.5533).asin())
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

fn vec2_of(v: &Json, key: &str) -> Option<[f32; 2]> {
    let a = v.get(key)?.as_arr()?;
    if a.len() != 2 {
        return None;
    }
    Some([a[0].as_f64()? as f32, a[1].as_f64()? as f32])
}

/// Unity 字段名 → 注册表字段名：camelCase 折成 snake_case，再做少量显式别名。
/// 例：`useGravity` → `gravity`（Rigidbody 的“受重力”），`freezeRotation` → `freeze_rotation`。
///
/// `pub(crate)`：脚本宿主的组件反射（`scene_runtime` 的 `EntityHost`）必须共用同一份
/// 归一化，否则 `set_component(id,"Rigidbody",0,"useGravity",true)` 在无头 op 能过、
/// 在脚本里过不了（实测 2026-12-13）。
pub(crate) fn canon_field(kind: ComponentKind, raw: &str) -> String {
    let mut snake = String::with_capacity(raw.len() + 4);
    for (i, ch) in raw.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                snake.push('_');
            }
            snake.push(ch.to_ascii_lowercase());
        } else {
            snake.push(ch);
        }
    }
    let alias = match (kind, snake.as_str()) {
        (ComponentKind::Rigidbody, "use_gravity") => "gravity",
        _ => snake.as_str(),
    };
    alias.to_string()
}

/// 无头 op 的组件名解析：`physics` 显式落到 legacy [`ComponentKind::Physics`]
/// （跑 `physics_integrator` 的那套 `e.physics`）。`component_kind` 会把 `physics`
/// 归一到 `Rigidbody`（D22 对场景文本的兼容），无头建物理体时需要这一条明确入口。
fn op_component_kind(raw: &str) -> Result<ComponentKind, String> {
    if raw.trim().eq_ignore_ascii_case("physics") {
        return Ok(ComponentKind::Physics);
    }
    component_kind(raw)
}

/// schema 里没有的字段（运行时字段/别名）按 JSON 形状推断类型，具体合法性由
/// `component::set_field` 判定（保证「同一套通用组件 API」）。
fn infer_field_value(raw: &Json) -> Result<FieldValue, String> {
    Ok(match raw {
        Json::Bool(b) => FieldValue::Bool(*b),
        Json::Num(n) => FieldValue::F32(*n as f32),
        Json::Str(s) => FieldValue::Text(s.clone()),
        Json::Arr(a) if a.len() == 3 => FieldValue::Vec3([
            a[0].as_f64().ok_or("三元数组里有非数字")? as f32,
            a[1].as_f64().ok_or("三元数组里有非数字")? as f32,
            a[2].as_f64().ok_or("三元数组里有非数字")? as f32,
        ]),
        Json::Arr(a) if a.len() == 2 => FieldValue::Vec2([
            a[0].as_f64().ok_or("二元数组里有非数字")? as f32,
            a[1].as_f64().ok_or("二元数组里有非数字")? as f32,
        ]),
        _ => return Err("value 需为 布尔/数字/字符串/二维或三维数组".to_string()),
    })
}

/// `set_component` 的 JSON → 字段值：类型完全取自组件注册表的 `FieldDef`，
/// 不在无头层另建一套字段/类型表（新组件注册进 schema 即自动可用）。
fn field_value_of(
    raw: &Json,
    def: &crate::component::FieldDef,
) -> Result<FieldValue, String> {
    use crate::component::{FieldType, FieldValue as Fv};
    let clamp = |x: f64| -> f32 {
        let mut v = x as f32;
        if def.max > def.min {
            v = v.max(def.min).min(def.max);
        }
        v
    };
    let need = |what: &str| format!("字段 {} 需要{what}", def.name);
    Ok(match def.ty {
        FieldType::F32 => Fv::F32(clamp(raw.as_f64().ok_or_else(|| need("数字"))?)),
        FieldType::I32 => Fv::I32(raw.as_f64().ok_or_else(|| need("整数"))? as i32),
        FieldType::U32 => Fv::U32(raw.as_f64().ok_or_else(|| need("整数"))? as u32),
        FieldType::Bool => Fv::Bool(match raw {
            Json::Bool(b) => *b,
            other => other.as_f64().map(|x| x != 0.0).ok_or_else(|| need("布尔"))?,
        }),
        FieldType::Color => {
            // 兼容 `"#rrggbb"` / `"rrggbb"` / 数字，与 `color_of` 同口径。
            match raw {
                Json::Str(s) => {
                    let t = s.trim().trim_start_matches('#');
                    Fv::Color(u32::from_str_radix(t, 16).map_err(|_| need("颜色 #rrggbb"))?)
                }
                other => Fv::Color(other.as_f64().ok_or_else(|| need("颜色"))? as u32 & 0x00FF_FFFF),
            }
        }
        FieldType::Vec3 => {
            let a = raw.as_arr().ok_or_else(|| need("三元数组"))?;
            if a.len() != 3 {
                return Err(need("三元数组"));
            }
            Fv::Vec3([
                a[0].as_f64().ok_or_else(|| need("三元数组"))? as f32,
                a[1].as_f64().ok_or_else(|| need("三元数组"))? as f32,
                a[2].as_f64().ok_or_else(|| need("三元数组"))? as f32,
            ])
        }
        FieldType::Vec2 => {
            let a = raw.as_arr().ok_or_else(|| need("二元数组"))?;
            if a.len() != 2 {
                return Err(need("二元数组"));
            }
            Fv::Vec2([
                a[0].as_f64().ok_or_else(|| need("二元数组"))? as f32,
                a[1].as_f64().ok_or_else(|| need("二元数组"))? as f32,
            ])
        }
        FieldType::Text => Fv::Text(raw.as_str().ok_or_else(|| need("字符串"))?.to_string()),
        FieldType::Choice(names) => match raw {
            Json::Str(s) => {
                let t = s.trim();
                let idx = names
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(t))
                    .ok_or_else(|| {
                        format!("字段 {} 的取值 {t} 不在 {:?} 里", def.name, names)
                    })?;
                Fv::Choice(idx as u8)
            }
            other => Fv::Choice(other.as_f64().ok_or_else(|| need("枚举名或下标"))? as u8),
        },
    })
}

/// 颜色：`"#rrggbb"` / `"rrggbb"` / 十进制数（兼容旧 spec）。
fn color_of(v: &Json, key: &str) -> Option<u32> {
    let j = v.get(key)?;
    if let Some(s) = j.as_str() {
        let t = s.trim().trim_start_matches('#');
        return u32::from_str_radix(t, 16).ok().map(|c| c & 0x00FF_FFFF);
    }
    j.as_f64().map(|x| (x as u32) & 0x00FF_FFFF)
}

/// 确保实体有 `Ui` 组件（官方组件注册表 add_default），返回其下标 0。
fn ui_component_of(model: &mut EditorModel, id: EntityId) -> Result<usize, String> {
    let has = model
        .world
        .get(id)
        .map(|e| !e.uis.is_empty())
        .unwrap_or(false);
    if !has {
        apply(
            model,
            EntityCommand::AddComponent {
                entity: id,
                kind: ComponentKind::Ui,
            },
        )?;
    }
    let n = model.world.get(id).map(|e| e.uis.len()).unwrap_or(0);
    if n == 0 {
        return Err(format!("实体 #{id:?} 的 Ui 组件没挂上"));
    }
    Ok(0)
}

/// 写一个 `Ui` 组件字段（走组件注册表的 `SetComponentProp`，与编辑器同一通道）。
fn set_ui(
    model: &mut EditorModel,
    id: EntityId,
    field: &str,
    value: crate::component::FieldValue,
) -> Result<(), String> {
    apply(
        model,
        EntityCommand::SetComponentProp {
            entity: id,
            kind: ComponentKind::Ui,
            index: 0,
            field: field.to_string(),
            value,
        },
    )
}

/// 实体树文本：`名字  [组件...]`，子节点按层级缩进。
pub fn tree_text(world: &crate::entity::EntityWorld) -> String {
    let mut out = String::new();
    let mut by_parent: HashMap<Option<EntityId>, Vec<&crate::entity::Entity>> = HashMap::new();
    for e in &world.entities {
        // 墓碑（运行期销毁后的槽位）不算场景对象，不进场景树。
        if e.scene_id == crate::entity::EntityWorld::RETIRED_SCENE_ID {
            continue;
        }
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



#[cfg(test)]
mod tests {
    use super::*;

    fn bind_test_project() -> &'static Path {
        static PROJECT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        PROJECT.get_or_init(|| {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("headless-bind-tests");
            let _ = std::fs::create_dir_all(dir.join("scripts"));
            let _ = std::fs::write(dir.join("scripts/a.becf"), "// test a\n");
            let _ = std::fs::write(dir.join("scripts/b.becf"), "// test b\n");
            let _ = std::fs::write(dir.join("scripts/a.txt"), "not a script\n");
            dir
        })
    }

    fn op(model: &mut EditorModel, op: &str, json: &str) -> Result<String, String> {
        let j = parse(json).expect("测试用 JSON 应合法");
        exec_command(model, bind_test_project(), op, &j)
    }

    fn holder() -> EditorModel {
        let mut m = EditorModel::new("t".to_string());
        op(&mut m, "create", r#"{"name":"Holder"}"#).expect("create");
        m
    }

    /// 多实例：两个 Script 的摘要必须各用自己的下标（历史缺陷：都读 index 0）。
    #[test]
    fn components_list_reports_per_instance_index_for_scripts() {
        let mut m = holder();
        op(
            &mut m,
            "bind",
            r#"{"entity":"Holder","path":"scripts/a.becf","event":"tick"}"#,
        )
        .expect("bind a");
        op(
            &mut m,
            "bind",
            r#"{"entity":"Holder","path":"scripts/b.becf","event":"start"}"#,
        )
        .expect("bind b");

        let text = op(&mut m, "components", r#"{"entity":"Holder"}"#).expect("components");
        let script_lines: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("kind=script"))
            .collect();
        assert_eq!(script_lines.len(), 2, "应列出两个 script 实例：{text}");
        assert!(
            script_lines.iter().any(|l| l.contains("index=0") && l.contains("scripts/a.becf")),
            "第 0 个脚本的下标应为 0 且指向 a：{text}"
        );
        assert!(
            script_lines.iter().any(|l| l.contains("index=1") && l.contains("scripts/b.becf")),
            "第 1 个脚本的下标应为 1 且指向 b（不能写成 index=0）：{text}"
        );
    }

    #[test]
    fn bind_rejects_missing_and_bad_extension_before_apply() {
        let mut m = holder();
        let missing = op(
            &mut m,
            "bind",
            r#"{"entity":"Holder","path":"scripts/missing.becf","event":"tick"}"#,
        );
        assert!(missing.is_err(), "不存在脚本必须失败：{missing:?}");
        assert!(missing.unwrap_err().contains("脚本不存在"));

        let bad_ext = op(
            &mut m,
            "bind",
            r#"{"entity":"Holder","path":"scripts/a.txt","event":"tick"}"#,
        );
        assert!(bad_ext.is_err(), "非法扩展名必须失败：{bad_ext:?}");
        assert!(bad_ext.unwrap_err().contains("不支持的脚本类型"));

        let text = op(&mut m, "components", r#"{"entity":"Holder"}"#).expect("components");
        assert!(!text.contains("kind=script"), "校验失败不得写入 Script 组件：{text}");
    }

    /// 多实例：两个 Collider 的形状摘要必须分别取 index 0 / 1。
    #[test]
    fn components_list_reports_per_instance_index_for_colliders() {
        let mut m = holder();
        let id = super::lookup(&m, "Holder").expect("lookup");
        apply(
            &mut m,
            EntityCommand::AddComponent {
                entity: id,
                kind: ComponentKind::Collider,
            },
        )
        .expect("add collider 0");
        apply(
            &mut m,
            EntityCommand::AddComponent {
                entity: id,
                kind: ComponentKind::Collider,
            },
        )
        .expect("add collider 1");
        apply(
            &mut m,
            EntityCommand::SetComponentProp {
                entity: id,
                kind: ComponentKind::Collider,
                index: 1,
                field: "shape".to_string(),
                value: FieldValue::U32(1), // sphere
            },
        )
        .expect("set shape index 1");

        let text = op(&mut m, "components", r#"{"entity":"Holder"}"#).expect("components");
        let cols: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("kind=collider"))
            .collect();
        assert_eq!(cols.len(), 2, "应列出两个 collider：{text}");
        assert!(
            cols.iter().any(|l| l.contains("index=0")),
            "应有 index=0 的 collider 行：{text}"
        );
        assert!(
            cols.iter().any(|l| l.contains("index=1")),
            "应有 index=1 的 collider 行（不能都写 index=0）：{text}"
        );
        let s0 = cols
            .iter()
            .find(|l| l.contains("index=0"))
            .map(|l| l.to_string())
            .unwrap();
        let s1 = cols
            .iter()
            .find(|l| l.contains("index=1"))
            .map(|l| l.to_string())
            .unwrap();
        assert_ne!(s0, s1, "两个 collider 的摘要必须不同：{text}");
    }
}
#[cfg(test)]
mod tests_generic {
    use super::*;

    fn op(model: &mut EditorModel, op: &str, json: &str) -> Result<String, String> {
        let j = parse(json).expect("测试用 JSON 应合法");
        exec_command(model, Path::new("."), op, &j)
    }

    fn with_particle() -> EditorModel {
        let mut m = EditorModel::new("t".to_string());
        op(&mut m, "create", r#"{"name":"Fx"}"#).expect("create");
        op(&mut m, "component", r#"{"entity":"Fx","kind":"particle"}"#).expect("add particle");
        m
    }

    /// 通用 set/get：字段表来自 schema，Particle 的 rate/color 都能读写。
    #[test]
    fn set_component_writes_through_schema() {
        let mut m = with_particle();
        let out = op(
            &mut m,
            "set_component",
            r#"{"entity":"Fx","kind":"particle","index":0,"field":"rate","value":77.5}"#,
        )
        .expect("set rate");
        assert!(
            out.contains("rate") && out.contains("-> 77.5"),
            "应回显改动前后值：{out}"
        );
        let got = op(
            &mut m,
            "get_component",
            r#"{"entity":"Fx","kind":"particle","field":"rate"}"#,
        )
        .expect("get rate");
        assert!(got.contains("77.5"), "应读回 77.5：{got}");
    }

    /// 未知字段要报错并列出可用字段（不静默写入）。
    #[test]
    fn set_component_rejects_unknown_field() {
        let mut m = with_particle();
        let e = op(
            &mut m,
            "set_component",
            r#"{"entity":"Fx","kind":"particle","field":"nope","value":1}"#,
        )
        .unwrap_err();
        assert!(e.contains("没有字段"), "应由 component::set_field 报未知字段：{e}");
        assert!(e.contains("nope"), "{e}");
        assert!(e.contains("rate"), "应列出可用字段：{e}");
    }

    /// 粒子播放/停止走运行时状态；burst 走真实运行时（不再报缺 API）。
    #[test]
    fn particle_play_stop_and_burst_real() {
        let mut m = with_particle();
        let p = op(&mut m, "particle_stop", r#"{"entity":"Fx","index":0}"#).expect("stop");
        assert!(p.contains("emitting=false"), "{p}");
        let p = op(&mut m, "particle_play", r#"{"entity":"Fx","index":0}"#).expect("play");
        assert!(p.contains("emitting=true"), "{p}");
        let p = op(&mut m, "particle_burst", r#"{"entity":"Fx","index":0,"amount":8}"#)
            .expect("burst");
        assert!(p.contains("burst=8") && p.contains("alive=8"), "{p}");
    }
    /// JSON 字符串字面量转义（测试里把 Windows 路径塞进 op JSON）。
    fn json_escape_path(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                _ => out.push(c),
            }
        }
        out.push('"');
        out
    }

    // ── 离线音频：解码 → 起播 → 混音/WAV 统计（全部走共享 host）──────────────────
    /// 造一个 0.25 s、幅度 0.5 的 48k 单声道 WAV 当夹具（无外部依赖）。
    fn tone_fixture(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("becf_audio_test");
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let p = dir.join(name);
        let samples: Vec<f32> = (0..12_000)
            .map(|i| (i as f32 / 48_000.0 * 6.283 * 440.0).sin() * 0.5)
            .collect();
        crate::audio::write_wav_mono(&p, &samples, crate::audio::AUDIO_SR).expect("写夹具 wav");
        p
    }

    #[test]
    fn audio_play_mixes_and_exports_wav() {
        let clip = tone_fixture("tone_fixture.wav");
        let out = std::env::temp_dir().join("becf_audio_test").join("mix_out.wav");
        let mut m = EditorModel::new("t".to_string());
        op(&mut m, "create", r#"{"name":"Sfx"}"#).expect("create");
        op(&mut m, "add_component", r#"{"entity":"Sfx","kind":"AudioSource"}"#).expect("audio");
        op(
            &mut m,
            "set_component",
            &format!(
                r#"{{"entity":"Sfx","kind":"Audio","field":"clip","value":{}}}"#,
                json_escape_path(&clip.display().to_string())
            ),
        )
        .expect("set clip");
        op(
            &mut m,
            "set_component",
            r#"{"entity":"Sfx","kind":"Audio","field":"spatial_blend","value":0.0}"#,
        )
        .expect("2D");
        let line = op(
            &mut m,
            "audio_play",
            &format!(
                r#"{{"entity":"Sfx","index":0,"secs":0.25,"wav":{}}}"#,
                json_escape_path(&out.display().to_string())
            ),
        )
        .expect("play");
        assert!(line.contains("played"), "{line}");
        assert!(line.contains("sr=48000"), "应回报解码采样率：{line}");
        assert!(line.contains("peak="), "{line}");
        // 幅度 0.5、2D 不衰减 → peak≈0.5、rms≈0.354。
        let peak: f32 = line
            .split("peak=")
            .nth(1)
            .and_then(|t| t.split_whitespace().next())
            .and_then(|t| t.parse().ok())
            .expect("解析 peak");
        assert!((peak - 0.5).abs() < 0.05, "peak 应≈0.5：{line}");
        let bytes = std::fs::read(&out).expect("读回导出 wav");
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]), 48_000);
        assert!(bytes.len() > 44 + 10_000, "25s@48k 应有数据：{}", bytes.len());
        // 状态查询：起播后 playing=true。
        let st = op(&mut m, "audio_state", r#"{"entity":"Sfx"}"#).expect("state");
        assert!(st.contains("voices=1"), "{st}");
        let stop = op(&mut m, "audio_stop", r#"{"entity":"Sfx"}"#).expect("stop");
        assert!(stop.contains("1"), "{stop}");
        let _ = std::fs::remove_file(&clip);
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn audio_pause_then_resume_keeps_voices() {
        reset_audio();
        let clip = tone_fixture("tone_pause.wav");
        let mut m = EditorModel::new("t".to_string());
        op(&mut m, "create", r#"{"name":"Sfx"}"#).expect("create");
        op(&mut m, "add_component", r#"{"entity":"Sfx","kind":"AudioSource"}"#).expect("audio");
        op(
            &mut m,
            "set_component",
            &format!(
                r#"{{"entity":"Sfx","kind":"Audio","field":"clip","value":{}}}"#,
                json_escape_path(&clip.display().to_string())
            ),
        )
        .expect("set clip");
        op(&mut m, "audio_play", r#"{"entity":"Sfx","secs":0.05}"#).expect("play");
        let p = op(&mut m, "audio_pause", r#"{"value":true}"#).expect("pause");
        assert!(p.contains("paused=true") && p.contains("voices=1"), "{p}");
        let r = op(&mut m, "audio_pause", r#"{"value":false}"#).expect("resume");
        assert!(r.contains("paused=false"), "{r}");
        let n = op(&mut m, "audio_stop", "{}").expect("stop all");
        assert!(n.contains("1"), "{n}");
        reset_audio();
        let _ = std::fs::remove_file(&clip);
    }

    /// 运行期新建的 AudioSource：`save_scene` 必须剔除（Stop/重开不写回场景）。
    #[test]
    fn runtime_audio_component_not_written_back() {
        use crate::entity::EntityWorld;
        let mut w = EntityWorld::new("rt_audio");
        let id = w.insert("s", "Sfx", Default::default());
        let mut api = crate::runtime_api::RuntimeApi::new();
        let idx = api
            .add_component(&mut w, id, ComponentKind::Audio)
            .expect("runtime add Audio");
        assert!(api.is_runtime_created(id, ComponentKind::Audio, idx));
        assert_eq!(w.get(id).unwrap().audios.len(), 1);
        let dir = std::env::temp_dir().join("becf_audio_test");
        std::fs::create_dir_all(&dir).expect("tmp");
        let p = dir.join("rt_audio.bscene");
        api.save_scene(&w, &p).expect("save");
        let back = crate::scene_io::load_world_from_path(&p).expect("load");
        assert!(
            back.entities.iter().all(|e| e.audios.is_empty()),
            "运行期新建的 AudioSource 不能写回场景"
        );
        // 场景里原有组件照常保留（对照：edit 期加的会写回）。
        let mut w2 = EntityWorld::new("edit_audio");
        let id2 = w2.insert("s", "Sfx", Default::default());
        let mut api2 = crate::runtime_api::RuntimeApi::new();
        let idx2 = crate::component::add_default(w2.get_mut(id2).unwrap(), ComponentKind::Audio).expect("edit add");
        assert_eq!(idx2, 0);
        api2.save_scene(&w2, &p).expect("save2");
        let back2 = crate::scene_io::load_world_from_path(&p).expect("load2");
        assert_eq!(
            back2.entities.iter().filter(|e| !e.audios.is_empty()).count(),
            1,
            "编辑期 AudioSource 应写回"
        );
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn audio_listener_component_and_volume() {
        let mut m = EditorModel::new("t".to_string());
        op(&mut m, "create", r#"{"name":"Cam"}"#).expect("create");
        let l = op(&mut m, "add_component", r#"{"entity":"Cam","kind":"AudioListener"}"#)
            .expect("add AudioListener");
        assert!(l.contains("Listener"), "{l}");
        assert!(m.world.entities.iter().any(|e| e.listener.is_some()));
        let v = op(&mut m, "audio_listener_volume", r#"{"value":0.5}"#).expect("volume");
        assert!(v.contains("0.50"), "{v}");
        op(&mut m, "audio_listener_volume", r#"{"value":1.0}"#).expect("reset volume");
    }
    /// AudioSource 能在无设备下创建（add_component 别名）并读回字段。
    #[test]
    fn audio_source_component_add_and_fields() {
        let mut m = EditorModel::new("t".to_string());
        op(&mut m, "create", r#"{"name":"Sfx"}"#).expect("create");
        let out = op(&mut m, "add_component", r#"{"entity":"Sfx","kind":"AudioSource"}"#)
            .expect("add AudioSource");
        assert!(out.contains("Audio"), "{out}");
        op(
            &mut m,
            "set_component",
            r#"{"entity":"Sfx","kind":"Audio","field":"volume","value":0.25}"#,
        )
        .expect("set volume");
        op(
            &mut m,
            "set_component",
            r#"{"entity":"Sfx","kind":"Audio","field":"pitch","value":1.5}"#,
        )
        .expect("set pitch");
        let got = op(
            &mut m,
            "get_component",
            r#"{"entity":"Sfx","kind":"Audio","field":"volume"}"#,
        )
        .expect("get volume");
        assert!(got.contains("0.25"), "{got}");
        // 没有 clip 时播放必须报原因（不能静默成功）。
        let e = op(&mut m, "audio_play", r#"{"entity":"Sfx"}"#).unwrap_err();
        assert!(e.contains("clip"), "{e}");
        // AudioListener：注册表已有该 kind，同一条通用 add_component 路径即可。
        let l = op(&mut m, "add_component", r#"{"entity":"Sfx","kind":"AudioListener"}"#)
            .expect("add AudioListener");
        assert!(l.contains("AudioListener") || l.contains("Listener"), "{l}");
        assert!(m.world.entities.iter().any(|e| e.listener.is_some()));
    }}
