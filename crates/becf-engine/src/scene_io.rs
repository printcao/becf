//! 引擎内置的场景存取：不依赖任何具体项目内容，空项目也能存盘/读盘。
//!
//! 格式（`.bscene`，纯文本、可 diff）：
//!
//! ```text
//! # becf scene v1
//! scene "名字"
//!
//! # becf prefab v1
//! prefab "..."
//! node 0 "根" kind group parent -
//! ...
//! ```
//!
//! 每个根实体存成一段 prefab，复用 `prefab` 的 world↔text 能力（组件、脚本绑定、
//! 相机是否主相机都在 `ComponentData` 里），避免再写一套序列化。

use std::path::Path;

use crate::entity::EntityWorld;
use crate::prefab::Prefab;

/// 场景文件头。
pub const SCENE_HEADER: &str = "# becf scene v1";
/// 单个根实体的段落头（与 `Prefab::to_text` 首行一致）。
const PREFAB_HEADER: &str = "# becf prefab v1";

/// 是否是引擎自带场景格式（`.bscene`）。宿主注入的方言（如 engine `.scene`）不走这里。
pub fn is_engine_scene(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("bscene"))
        .unwrap_or(false)
}

/// 把整个世界写成 `# becf scene v1` 文本。
pub fn save_world_to_path(world: &EntityWorld, path: &Path) -> Result<(), String> {
    let mut out = String::new();
    out.push_str(SCENE_HEADER);
    out.push('\n');
    out.push_str(&format!(
        "scene {}\n",
        crate::component::quote_if_needed(&world.scene_name)
    ));
    let mut roots = 0;
    for e in &world.entities {
        if e.parent.is_some() {
            continue;
        }
        let p = Prefab::from_world(world, e.id)?;
        out.push('\n');
        out.push_str(&p.to_text());
        roots += 1;
    }
    if roots == 0 {
        out.push_str("\n# 空场景\n");
    }
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("创建目录失败 {}：{e}", dir.display()))?;
        }
    }
    std::fs::write(path, out).map_err(|e| format!("写场景失败 {}：{e}", path.display()))?;
    Ok(())
}

/// 读回整个世界（空文件/只有头 = 空场景）。
pub fn load_world_from_path(path: &Path) -> Result<EntityWorld, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读场景失败 {}：{e}", path.display()))?;
    let mut name = String::from("scene");
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("scene ") {
            name = unquote(rest.trim());
            break;
        }
        if !line.starts_with('#') && !line.trim().is_empty() {
            break;
        }
    }
    let mut world = EntityWorld::new(name);
    for chunk in split_prefab_chunks(&text) {
        let p = Prefab::from_text(&chunk)?;
        p.instantiate(&mut world, None)?;
    }
    Ok(world)
}

/// 按 `# becf prefab v1` 切段；段外内容（场景头/注释）忽略。
fn split_prefab_chunks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    for line in text.lines() {
        if line.trim() == PREFAB_HEADER {
            if let Some(c) = cur.take() {
                out.push(c);
            }
            cur = Some(String::from(PREFAB_HEADER));
            cur.as_mut().unwrap().push('\n');
        } else if let Some(c) = cur.as_mut() {
            c.push_str(line);
            c.push('\n');
        }
    }
    if let Some(c) = cur {
        out.push(c);
    }
    out
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        t[1..t.len() - 1].replace("\\\"", "\"").replace("\\\\", "\\")
    } else {
        t.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentKind;
    use crate::entity_ui::{EditorModel, EntityCommand};

    fn tmp(name: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("becf_scene_io_{name}_{}.bscene", std::process::id()));
        p
    }

    #[test]
    fn roundtrip_keeps_entities_components_and_scripts() {
        let mut m = EditorModel::new("roundtrip");
        let root = match m
            .apply(&EntityCommand::CreateEntity {
                name: "Root".into(),
                parent: None,
            })
            .map(|_| m.last_created)
        {
            Ok(v) => v.expect("应记录新建实体"),
            Err(e) => panic!("创建失败: {e}"),
        };
        m.apply(&EntityCommand::AddComponent {
            entity: root,
            kind: ComponentKind::Mesh,
        })
        .unwrap();
        m.apply(&EntityCommand::BindScript {
            entity: root,
            path: "scripts/demo.becf".into(),
            event: "tick".into(),
        })
        .unwrap();
        m.apply(&EntityCommand::SetTransform {
            entity: root,
            pos: [1.0, 2.0, 3.0],
            yaw: 0.5,
            scale: [2.0, 1.0, 2.0],
        })
        .unwrap();

        let p = tmp("a");
        save_world_to_path(&m.world, &p).expect("保存应成功");
        let back = load_world_from_path(&p).expect("加载应成功");
        let _ = std::fs::remove_file(&p);

        assert_eq!(back.entities.len(), 1);
        let e = &back.entities[0];
        assert_eq!(e.name, "Root");
        assert!((e.transform.pos[0] - 1.0).abs() < 1e-6);
        assert!((e.transform.scale[2] - 2.0).abs() < 1e-6);
        assert!(e.mesh.is_some(), "Mesh 组件应保留");
        assert_eq!(e.scripts.len(), 1, "脚本绑定应保留");
        assert_eq!(e.scripts[0].path, "scripts/demo.becf");
        assert_eq!(e.scripts[0].event, "tick");
    }

    #[test]
    fn missing_file_is_a_readable_error() {
        let p = tmp("missing");
        let err = load_world_from_path(&p).expect_err("不存在应报错");
        assert!(err.contains("读场景失败"), "错误应可读: {err}");
    }
}
