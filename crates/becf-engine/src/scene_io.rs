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

/// 存盘选项（P0-E）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaveOptions {
    /// 是否把运行时对象（`Entity::runtime_only`，脚本 spawn 出来的）一起写盘。
    ///
    /// 默认 `false`：运行时对象只在内存里，Play 结束按快照恢复；
    /// 编辑器显式"保存场景（含运行时对象）"时传 `true`。
    pub include_runtime: bool,
}

/// 把整个世界写成 `# becf scene v1` 文本（**不含**运行时对象）。
pub fn save_world_to_path(world: &EntityWorld, path: &Path) -> Result<(), String> {
    save_world_to_path_with(world, path, SaveOptions::default())
}

/// 带选项存盘。
///
/// `include_runtime=false`（默认）时，`runtime_only` 实体及其子树不写盘；
/// 根实体本身是运行时对象时整棵跳过。
pub fn save_world_to_path_with(
    world: &EntityWorld,
    path: &Path,
    opts: SaveOptions,
) -> Result<(), String> {
    let mut out = String::new();
    out.push_str(SCENE_HEADER);
    out.push('\n');
    out.push_str(&format!(
        "scene {}\n",
        crate::component::quote_if_needed(&world.scene_name)
    ));
    // P0-SKY：场景级天空设置（v1 向后兼容：老文件没有这一行 → 读侧补默认）。
    out.push_str(&world.sky.to_scene_line());
    out.push('\n');
    // P0-5：场景级 2D 层碰撞矩阵（老文件没有这一行 → 读侧补全开）。
    out.push_str(&world.phys2d.to_scene_line());
    out.push('\n');
    let mut roots = 0;
    for e in &world.entities {
        if e.parent.is_some() {
            continue;
        }
        // 墓碑（运行期销毁后的槽位）不是真实对象，不写进场景。
        if e.scene_id == crate::entity::EntityWorld::RETIRED_SCENE_ID {
            continue;
        }
        if e.runtime_only && !opts.include_runtime {
            continue;
        }
        let p = Prefab::from_world_opts(world, e.id, opts.include_runtime)?;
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
    load_world_from_text(&text, &path.display().to_string())
}

/// 从场景文本解析世界（`.level` 内嵌 `scene/<stem>` 段走这里；
/// `label` 仅用于错误信息，通常传关卡路径或段名）。
pub fn load_world_from_text(text: &str, label: &str) -> Result<EntityWorld, String> {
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
    // P0-SKY：`sky …` 行（可缺省 = 默认 procedural，加载旧场景自动补）。
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("sky ") {
            world.sky = crate::skybox::SkyboxSettings::from_scene_line(t)
                .map_err(|e| format!("{label}: {e}"))?;
            continue;
        }
        // P0-5：`phys2d matrix=…` 行（可缺省 = 全层允许）。
        if t.starts_with("phys2d ") {
            world.phys2d = crate::physics2d::Physics2DWorld::from_scene_line(t)
                .map_err(|e| format!("{label}: {e}"))?;
            continue;
        }
        if t.starts_with("# becf prefab v1") {
            break;
        }
    }
    for chunk in split_prefab_chunks(text) {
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

    /// 组一个 Canvas + Text/Image/Button + 两个 Script 的 UI 子树（不复用编辑器命令，直接建实体）。
    fn build_ui_world() -> (crate::entity::EntityWorld, crate::entity::EntityId) {
        use crate::entity::{CanvasMode, EntityKind, EntityWorld, ScriptComp, UiComp, UiWidget};

        let mut w = EntityWorld::new("ui_roundtrip");
        let canvas = w.insert("HUD", "HUD", EntityKind::Group);
        {
            let e = w.get_mut(canvas).unwrap();
            let mut u = UiComp::default();
            u.widget = UiWidget::Canvas;
            u.render_mode = CanvasMode::Camera;
            u.camera = "Main_Camera".into();
            u.sorting_order = 10;
            u.anchor = [0.0, 0.0];
            u.anchor_max = [1.0, 1.0];
            e.uis.push(u);
            // 多实例：两个脚本同时挂在 UI 实体上。
            e.scripts.push(ScriptComp {
                path: "scripts/hud_a.lua".into(),
                event: "tick".into(),
                ..ScriptComp::default()
            });
            e.scripts.push(ScriptComp {
                path: "scripts/hud_b.becf".into(),
                event: "start".into(),
                ..ScriptComp::default()
            });
        }

        let specs = [
            ("Title", UiWidget::Text, "分数 0", [0.0, 1.0]),
            ("Panel", UiWidget::Image, "", [1.0, 1.0]),
            ("Go", UiWidget::Button, "+10 分", [0.5, 0.5]),
        ];
        for (name, widget, text, pivot) in specs {
            let id = w.insert(name, name, EntityKind::Group);
            {
                let e = w.get_mut(id).unwrap();
                let mut u = UiComp::default();
                u.widget = widget;
                u.text = text.into();
                u.pivot = pivot;
                u.pos = [24.0, -20.0];
                u.size = [200.0, 40.0];
                u.color = 0x33AAFF;
                u.font_size = 22.0;
                u.layer = 2;
                if widget == UiWidget::Button {
                    u.interactable = false;
                }
                e.uis.push(u);
            }
            w.set_parent(id, Some(canvas));
        }
        (w, canvas)
    }

    /// UI 组件（Canvas/Text/Image/Button）+ 多个 Script 共存时存盘重开：
    /// UI 字段必须逐项保留（本组负责的部分）。
    #[test]
    fn roundtrip_keeps_ui_fields_with_scripts_present() {
        use crate::entity::{CanvasMode, UiWidget};

        let (w, _) = build_ui_world();
        let p = tmp("ui_fields");
        save_world_to_path(&w, &p).expect("保存应成功");
        let back = load_world_from_path(&p).expect("加载应成功");
        let _ = std::fs::remove_file(&p);

        let canvas = back
            .entities
            .iter()
            .find(|e| e.name == "HUD")
            .expect("HUD 应存在");
        assert_eq!(canvas.uis.len(), 1, "Canvas 组件应保留");
        let c = &canvas.uis[0];
        assert_eq!(c.widget, UiWidget::Canvas);
        assert_eq!(c.render_mode, CanvasMode::Camera);
        assert_eq!(c.camera, "Main_Camera");
        assert_eq!(c.sorting_order, 10);
        assert_eq!(c.anchor_max, [1.0, 1.0]);

        for (name, widget, pivot) in [
            ("Title", UiWidget::Text, [0.0, 1.0]),
            ("Panel", UiWidget::Image, [1.0, 1.0]),
            ("Go", UiWidget::Button, [0.5, 0.5]),
        ] {
            let e = back
                .entities
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("{name} 应存在"));
            assert_eq!(e.uis.len(), 1, "{name} 的 UI 组件应保留");
            let u = &e.uis[0];
            assert_eq!(u.widget, widget, "{name} widget");
            assert_eq!(u.pivot, pivot, "{name} pivot");
            assert_eq!(u.pos, [24.0, -20.0], "{name} pos");
            assert_eq!(u.size, [200.0, 40.0], "{name} size");
            assert_eq!(u.color, 0x33AAFF, "{name} color");
            assert!((u.font_size - 22.0).abs() < 1e-6, "{name} font_size");
            assert_eq!(u.layer, 2, "{name} layer");
        }
        let go = back.entities.iter().find(|e| e.name == "Go").unwrap();
        assert!(!go.uis[0].interactable, "Button interactable=false 应保留");
        assert_eq!(go.parent.map(|p| p.as_u64()), canvas.id.as_u64().into());
        // 脚本至少不能把 UI 行带丢（数量见下一项 GAP 验证）。
        assert!(!canvas.scripts.is_empty());
    }

    /// 同一实体上 **多个同类组件实例**（2 个 Script）+ UI 组件一起往返：
    /// 实例数、顺序、逐字段值都不能丢（`component::list` 的多实例语义由引擎组负责，
    /// 本用例只做回归守护）。
    #[test]
    fn roundtrip_keeps_two_scripts() {
        let (w, _) = build_ui_world();
        let p = tmp("ui_multi_script");
        let p2 = tmp("ui_multi_script_again");
        save_world_to_path(&w, &p).expect("保存应成功");
        let back = load_world_from_path(&p).expect("加载应成功");

        let canvas = back.entities.iter().find(|e| e.name == "HUD").unwrap();
        let got: Vec<(&str, &str, bool)> = canvas
            .scripts
            .iter()
            .map(|s| (s.path.as_str(), s.event.as_str(), s.enabled))
            .collect();
        assert_eq!(
            got,
            vec![
                ("scripts/hud_a.lua", "tick", true),
                ("scripts/hud_b.becf", "start", true),
            ],
            "多 Script 实例/顺序/字段应原样保留"
        );

        // 再存一次：文本层面幂等（第二次落盘与第一次一致），证明没有字段在往返中被静默改写。
        save_world_to_path(&back, &p2).expect("二次保存应成功");
        let a = std::fs::read_to_string(&p).unwrap();
        let b = std::fs::read_to_string(&p2).unwrap();
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&p2);
        assert_eq!(a, b, "存→读→存 应幂等");
    }

    /// Collider2D + Rigidbody2D 存盘→读回→再存盘：字段逐项一致，文本幂等。
    #[test]
    fn roundtrip_keeps_collider2d_and_rigidbody2d() {
        use crate::entity::{Collider2DComp, Collider2DShape, EntityKind, Rigidbody2DComp};

        let mut w = EntityWorld::new("phys2d_roundtrip");
        let id = w.insert("PhysBox", "PhysBox", EntityKind::Group);
        {
            let e = w.get_mut(id).unwrap();
            e.transform.pos = [1.5, -2.25, 0.0];
            e.colliders2d.push(Collider2DComp {
                shape: Collider2DShape::Aabb,
                size_x: 2.0,
                size_y: 3.0,
                offset_x: 0.25,
                offset_y: -0.5,
                is_trigger: true,
                ..Collider2DComp::default()
            });
            e.bodies2d.push(Rigidbody2DComp {
                gravity_scale: 0.5,
                velocity_x: 1.25,
                velocity_y: -3.5,
                mass: 2.5,
                drag: 0.1,
                grounded: true,
                ..Rigidbody2DComp::default()
            });
        }

        let p = tmp("phys2d_a");
        let p2 = tmp("phys2d_b");
        save_world_to_path(&w, &p).expect("首次保存应成功");
        let back = load_world_from_path(&p).expect("读回应成功");

        let e = back
            .entities
            .iter()
            .find(|e| e.name == "PhysBox")
            .expect("PhysBox 应存在");
        assert_eq!(e.colliders2d.len(), 1, "Collider2D 应保留");
        assert_eq!(e.bodies2d.len(), 1, "Rigidbody2D 应保留");
        let c = &e.colliders2d[0];
        assert_eq!(c.shape, Collider2DShape::Aabb);
        assert!((c.size_x - 2.0).abs() < 1e-6);
        assert!((c.size_y - 3.0).abs() < 1e-6);
        assert!((c.offset_x - 0.25).abs() < 1e-6);
        assert!((c.offset_y + 0.5).abs() < 1e-6);
        assert!(c.is_trigger);
        assert!(c.enabled);
        let b = &e.bodies2d[0];
        assert!((b.gravity_scale - 0.5).abs() < 1e-6);
        assert!((b.velocity_x - 1.25).abs() < 1e-6);
        assert!((b.velocity_y + 3.5).abs() < 1e-6);
        assert!((b.mass - 2.5).abs() < 1e-6);
        assert!((b.drag - 0.1).abs() < 1e-6);
        assert!(b.grounded, "grounded 运行期字段也应可写盘");
        assert!(b.enabled);

        // 再存一次：文本幂等。
        save_world_to_path(&back, &p2).expect("二次保存应成功");
        let a = std::fs::read_to_string(&p).unwrap();
        let btext = std::fs::read_to_string(&p2).unwrap();
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&p2);
        assert_eq!(a, btext, "Collider2D/Rigidbody2D 存→读→存 文本应幂等");
    }

    /// `SpriteMask` 存盘→读回→再存盘：字段逐项一致，文本幂等。
    ///
    /// 2026-12-16 收口：此前 `masks2d` 只在内存里，编辑器挂上遮罩存盘后直接消失
    /// （渲染裁切已实现，但 `ComponentKind::all()` 驱动的 prefab 序列化必须真的
    /// 把 `mode` 这类 Choice 字段写成名字而不是索引）。
    #[test]
    fn roundtrip_keeps_sprite_mask() {
        use crate::entity::{EntityKind, SpriteMaskComp, SpriteMaskMode};

        let mut w = EntityWorld::new("mask_roundtrip");
        let id = w.insert("Masked", "Masked", EntityKind::Group);
        {
            let e = w.get_mut(id).unwrap();
            e.transform.pos = [2.0, -0.5, 0.0];
            e.masks2d.push(SpriteMaskComp {
                size_x: 3.0,
                size_y: 1.5,
                offset_x: 0.25,
                offset_y: -0.75,
                mode: SpriteMaskMode::Outside,
                sorting_layer: "Foreground".to_string(),
                enabled: true,
            });
        }

        let p = tmp("mask_a");
        let p2 = tmp("mask_b");
        save_world_to_path(&w, &p).expect("首次保存应成功");
        let back = load_world_from_path(&p).expect("读回应成功");

        let e = back
            .entities
            .iter()
            .find(|e| e.name == "Masked")
            .expect("Masked 应存在");
        assert_eq!(e.masks2d.len(), 1, "SpriteMask 应保留（此前会整段丢失）");
        let m = &e.masks2d[0];
        assert!((m.size_x - 3.0).abs() < 1e-6, "size_x {}", m.size_x);
        assert!((m.size_y - 1.5).abs() < 1e-6, "size_y {}", m.size_y);
        assert!((m.offset_x - 0.25).abs() < 1e-6, "offset_x {}", m.offset_x);
        assert!((m.offset_y + 0.75).abs() < 1e-6, "offset_y {}", m.offset_y);
        assert_eq!(m.mode, SpriteMaskMode::Outside, "mode 应写名字并可读回");
        assert_eq!(m.sorting_layer, "Foreground");
        assert!(m.enabled);

        // 再存一次：文本幂等。
        save_world_to_path(&back, &p2).expect("二次保存应成功");
        let a = std::fs::read_to_string(&p).unwrap();
        let btext = std::fs::read_to_string(&p2).unwrap();
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&p2);
        assert_eq!(a, btext, "SpriteMask 存→读→存 文本应幂等");
    }

    /// 手动生成 2D 缺口验收场（`projects/物理验收2D/scenes/gap2d.bscene`）。
    ///
    /// 为什么用测试写而不是手写 `.bscene`：手写场景容易把字段名/引号写错，
    /// 而这里直接调 `save_world_to_path`，落盘就是**引擎自己的 writer**，
    /// 语法必然合法；顺带证明了「这套组件组合能存盘」。
    ///
    /// 跑法：`cargo +nightly test -p becf-engine --lib gen_gap2d -- --ignored --nocapture`
    #[test]
    #[ignore = "手动出场景：cargo test -p becf-engine --lib gen_gap2d -- --ignored"]
    fn gen_gap2d_acceptance_scene() {
        use crate::entity::{
            CameraComp, Collider2DComp, EntityKind, Rigidbody2DComp, ScriptComp, SpriteComp,
            SpriteMaskComp, SpriteMaskMode, TilemapComp,
        };

        let mut w = EntityWorld::new("物理验收2D");

        // 主相机：正交（半高 5），硬跟随落箱 → 同时验收 camera2d 跟随。
        let cam = w.insert("Main Camera", "Main Camera", EntityKind::Group);
        {
            let e = w.get_mut(cam).unwrap();
            e.transform.pos = [0.0, 0.0, -10.0];
            e.cameras.push(CameraComp {
                main: true,
                projection: 1,
                ortho_size: 5.0,
                follow: "TileFaller".to_string(),
                follow_smooth: 0.0,
                ..CameraComp::default()
            });
        }

        // ① 非 PNG：BMP 贴图（64×16，ppu 32 → 2u × 0.5u）。
        let bmp = w.insert("BmpBar", "BmpBar", EntityKind::Sprite);
        {
            let e = w.get_mut(bmp).unwrap();
            e.transform.pos = [-4.0, 1.5, 0.0];
            e.sprites.push(SpriteComp {
                texture: "assets/textures/gap2d_wide.bmp".to_string(),
                pixels_per_unit: 32.0,
                ..SpriteComp::default()
            });
        }

        // ② SpriteMask：同一张 BMP + inside 遮罩 0.6×0.5 → 只显示中间 0.6u。
        //    与上面的 BmpBar 同屏对照，肉眼/像素都能看出裁掉了左右两边。
        let masked = w.insert("MaskedBar", "MaskedBar", EntityKind::Sprite);
        {
            let e = w.get_mut(masked).unwrap();
            e.transform.pos = [-0.5, 1.5, 0.0];
            e.sprites.push(SpriteComp {
                texture: "assets/textures/gap2d_wide.bmp".to_string(),
                pixels_per_unit: 32.0,
                ..SpriteComp::default()
            });
            e.masks2d.push(SpriteMaskComp {
                size_x: 0.6,
                size_y: 0.5,
                mode: SpriteMaskMode::Inside,
                ..SpriteMaskComp::default()
            });
        }

        // ③ 非 PNG：TGA 贴图（32×32 带 alpha，ppu 32 → 1u × 1u）。
        let tga = w.insert("TgaStar", "TgaStar", EntityKind::Sprite);
        {
            let e = w.get_mut(tga).unwrap();
            e.transform.pos = [3.0, 1.5, 0.0];
            e.sprites.push(SpriteComp {
                texture: "assets/textures/gap2d_star.tga".to_string(),
                pixels_per_unit: 32.0,
                ..SpriteComp::default()
            });
        }

        // ④ 瓦片碰撞：8 格 × 0.5u 的瓦片地面（y ∈ [-2.5, -2.0]）。
        let tiles = w.insert("TileGround", "TileGround", EntityKind::Group);
        {
            let e = w.get_mut(tiles).unwrap();
            e.transform.pos = [0.0, -2.5, 0.0];
            e.tilemaps.push(TilemapComp {
                texture: "assets/textures/ground.png".to_string(),
                tile_w: 16,
                tile_h: 16,
                columns: 1,
                rows: 1,
                tiles: "0,0,0,0,0,0,0,0".to_string(),
                pixels_per_unit: 32.0,
                // 8 格 × 0.5u 从 x=0 起算会把落箱卡在边缘；左移 2u 让箱体居中落在瓦片上。
                origin_x: -2.0,
                ..TilemapComp::default()
            });
        }

        // ⑤ 触发区：静态 trigger，落箱会穿过它 → enter 再 exit。
        let zone = w.insert("TileTriggerZone", "TileTriggerZone", EntityKind::Other);
        {
            let e = w.get_mut(zone).unwrap();
            e.transform.pos = [0.25, -1.0, 0.0];
            e.scene_id = "tile_trigger_zone".to_string();
            e.colliders2d.push(Collider2DComp {
                size_x: 0.8,
                size_y: 0.8,
                is_trigger: true,
                ..Collider2DComp::default()
            });
        }

        // ⑥ 落箱：动态体 + 脚本，脚本轮询 trigger_enter/exit 并把结果写日志。
        let faller = w.insert("TileFaller", "TileFaller", EntityKind::Sprite);
        {
            let e = w.get_mut(faller).unwrap();
            e.transform.pos = [0.25, 0.6, 0.0];
            e.sprites.push(SpriteComp {
                texture: "assets/textures/box1.png".to_string(),
                pixels_per_unit: 32.0,
                ..SpriteComp::default()
            });
            e.colliders2d.push(Collider2DComp {
                size_x: 0.5,
                size_y: 0.5,
                ..Collider2DComp::default()
            });
            e.bodies2d.push(Rigidbody2DComp {
                gravity_scale: 1.0,
                mass: 1.0,
                ..Rigidbody2DComp::default()
            });
            e.scripts.push(ScriptComp {
                event: "tick".to_string(),
                path: "scripts/gap2d_trigger.becf".to_string(),
                line: 1,
                enabled: true,
            });
        }

        // cargo test 的 cwd 是**crate 根**（`crates/becf-engine`），所以路径必须
        // 从 `CARGO_MANIFEST_DIR` 往上两级定位仓库根，否则会写到
        // `crates/becf-engine/projects/...` 这种没人看的地方。
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("仓库根应存在")
            .to_path_buf();
        let out = root.join("projects/物理验收2D/scenes/gap2d.bscene");
        save_world_to_path(&w, &out).expect("写 gap2d.bscene 应成功");
        let back = load_world_from_path(&out).expect("读回 gap2d.bscene 应成功");
        assert_eq!(back.entities.len(), w.entities.len(), "往返实体数应一致");
        // 往返后遮罩/瓦片/脚本都还在（否则验收场本身就是假的）。
        let m = back.entities.iter().find(|e| e.name == "MaskedBar").unwrap();
        assert_eq!(m.masks2d.len(), 1, "MaskedBar 的 SpriteMask 必须存盘");
        let t = back.entities.iter().find(|e| e.name == "TileGround").unwrap();
        assert_eq!(t.tilemaps.len(), 1, "TileGround 的 Tilemap 必须存盘");
        let f = back.entities.iter().find(|e| e.name == "TileFaller").unwrap();
        assert_eq!(f.scripts.len(), 1, "TileFaller 的脚本绑定必须存盘");
        eprintln!("[gen_gap2d] wrote {}", out.display());
    }
}
