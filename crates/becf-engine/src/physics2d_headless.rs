//! 2D 物理的无头回归（不碰 GPU / 不开窗）。
//!
//! 两条用例钉死"改求解器不许悄悄改行为"：
//! 1. [`headless_play_regression_lands_grounds_and_does_not_tunnel`]：走真实
//!    [`crate::headless_play::run_file`]（场景加载 → 逐帧 `rt.update` + 物理步进 N 帧），
//!    断言落点、接地写盘、子弹不穿薄墙；
//! 2. [`headless_trigger_counts_over_frames`]：同一套求解器循环上直接数
//!    enter/stay/exit，断言"进一次、停若干帧、出一次"。
//!
//! 两者都只依赖 CPU 物理与脚本宿主，可在 CI 无显卡环境跑。

#[cfg(test)]
mod tests {
    use crate::entity::{BodyType2D, Collider2DComp, Collider2DShape, EntityKind, EntityWorld, Rigidbody2DComp};
    use crate::physics2d::{self, Physics2DState, TriggerEventKind, FIXED_DT};

    /// 临时目录固定落 E 盘（C 盘可能已满；引擎硬约束也是优先 E 盘）。
    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let root = std::path::Path::new("E:/becf/target/tmp");
        let _ = std::fs::create_dir_all(root);
        let d = root.join(format!(
            "becf_phys2d_headless_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 验收场景：地面 + 静态墙 + 动态箱 + 薄墙 + 高速子弹。
    const SCENE: &str = r#"# becf scene v1
scene 物理无头回归
sky mode solid top 0x282c33 horizon 0x282c33 bottom 0x282c33 exposure 1 sun 0.3498426,0.71967626,-0.5997302 0xfff2d0 0
phys2d matrix=ff,ff,ff,ff,ff,ff,ff,ff

# becf prefab v1
prefab Ground
node 0 Ground kind Group parent -
component 0 Transform pos 0,-0.5,0
component 0 Collider2D size_x 40 size_y 1

# becf prefab v1
prefab Box
node 0 Box kind Group parent -
component 0 Transform pos 0,4,0
component 0 Collider2D size_x 1 size_y 1
component 0 Rigidbody2D gravity_scale 1 velocity_x 0 velocity_y 0 mass 1 drag 0

# becf prefab v1
prefab ThinWall
node 0 ThinWall kind Group parent -
component 0 Transform pos 8,0,0
component 0 Collider2D size_x 0.25 size_y 4

# becf prefab v1
prefab Bullet
node 0 Bullet kind Group parent -
component 0 Transform pos 4,0,0
component 0 Collider2D size_x 0.4 size_y 0.4
component 0 Rigidbody2D gravity_scale 0 velocity_x 37.5 velocity_y 0 mass 1 drag 0
"#;

    #[test]
    fn headless_play_regression_lands_grounds_and_does_not_tunnel() {
        let dir = tmpdir("play");
        let scene = dir.join("reg.bscene");
        std::fs::write(&scene, SCENE).unwrap();
        let out = dir.join("after.bscene");
        let cmd = dir.join("cmd.json");
        std::fs::write(
            &cmd,
            format!(
                r#"{{"name":"reg","scene":"reg.bscene","frames":180,"save":"{}"}}"#,
                out.display().to_string().replace('\\', "/")
            ),
        )
        .unwrap();

        let report = crate::headless_play::run_file(&cmd).expect("无头回放应成功");
        assert_eq!(report.frames, 180, "应真跑 180 帧");
        assert!(report.failed.is_empty(), "脚本失败：{:?}", report.failed);

        let pos = |n: &str| -> [f32; 3] {
            report
                .final_positions
                .iter()
                .find(|(name, _)| name == n)
                .map(|(_, p)| *p)
                .unwrap_or_else(|| panic!("场景里找不到实体 {n}"))
        };

        // 落点：地面 pos.y=-0.5、size_y=1 → 顶面 y=0；1×1 箱子中心应停在 y≈0.5。
        let box_y = pos("Box")[1];
        assert!(
            (box_y - 0.5).abs() < 0.05,
            "箱子落点应≈0.5（底面贴 y=0），实际 {box_y}"
        );
        // 子弹：薄墙在 x=8、厚 0.25 → 左边界 7.875；子弹半宽 0.2 → 应停在 ≤7.675。
        let bullet_x = pos("Bullet")[0];
        assert!(
            bullet_x <= 7.7,
            "子弹穿透了薄墙：x={bullet_x}（应 ≤7.7）"
        );
        assert!(bullet_x > 6.0, "子弹应确实撞到墙：x={bullet_x}；全部终点={:?}", report.final_positions);

        // 接地写盘：grounded=true 是非默认值，必然出现在存盘文本里。
        let saved = std::fs::read_to_string(&out).expect("应写出终态场景");
        assert!(
            saved.contains("phys2d matrix="),
            "存盘必须带 phys2d 矩阵行"
        );
        let box_chunk = saved
            .split("# becf prefab v1")
            .find(|c| c.contains("prefab Box"))
            .expect("终态场景里应有 Box");
        assert!(
            box_chunk.contains("Rigidbody2D") && box_chunk.contains("grounded true"),
            "落地后 grounded 应写盘为 true，实际段落：\n{box_chunk}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一套求解器循环上数事件：跑 180 帧，动态体穿过触发区一次。
    #[test]
    fn headless_trigger_counts_over_frames() {
        let mut w = EntityWorld::new("trig_counts");
        // 触发器
        let tid = w.insert("zone", "Zone", EntityKind::Other);
        {
            let e = w.get_mut(tid).unwrap();
            e.transform.pos = [0.0, 0.0, 0.0];
            e.colliders2d.push(Collider2DComp {
                size_x: 1.0,
                size_y: 1.0,
                is_trigger: true,
                ..Collider2DComp::default()
            });
        }
        // 动态体：从 -3 匀速 +X 穿过
        let bid = w.insert("runner", "Runner", EntityKind::Other);
        {
            let e = w.get_mut(bid).unwrap();
            e.transform.pos = [-3.0, 0.0, 0.0];
            e.colliders2d.push(Collider2DComp {
                size_x: 1.0,
                size_y: 1.0,
                ..Collider2DComp::default()
            });
            e.bodies2d.push(Rigidbody2DComp {
                gravity_scale: 0.0,
                velocity_x: 6.0,
                ..Rigidbody2DComp::default()
            });
        }

        let mut state = Physics2DState::default();
        let (mut enters, mut stays, mut exits) = (0, 0, 0);
        for _ in 0..180 {
            let (_s, ev) = physics2d::step_world_tracked(&mut w, FIXED_DT, &mut state);
            for tr in &ev.transitions {
                if tr.pair != (bid, tid) {
                    continue;
                }
                match tr.kind {
                    TriggerEventKind::Enter => enters += 1,
                    TriggerEventKind::Stay => stays += 1,
                    TriggerEventKind::Exit => exits += 1,
                }
            }
            stays += ev.stayed.iter().filter(|p| **p == (bid, tid)).count();
        }
        assert_eq!(enters, 1, "穿过一次应只有 1 次 enter");
        assert_eq!(exits, 1, "穿过一次应只有 1 次 exit");
        assert!(stays > 0, "停留期间应有 stay（帧级）");
        assert!(
            state.last.is_empty(),
            "离开后接触记忆应清空，实际 {:?}",
            state.last
        );
    }

    /// 三种 body_type 在同一场景里各走各的路（求解器分流的总闸）。
    #[test]
    fn body_types_split_within_one_world() {
        let mut w = EntityWorld::new("types");
        let ground = w.insert("ground", "Ground", EntityKind::Other);
        {
            let e = w.get_mut(ground).unwrap();
            e.transform.pos = [0.0, -0.5, 0.0];
            e.colliders2d.push(Collider2DComp {
                size_x: 40.0,
                size_y: 1.0,
                ..Collider2DComp::default()
            });
        }
        let mut add = |name: &str, ty: BodyType2D, x: f32, y: f32, vx: f32| {
            let id = w.insert(name, name, EntityKind::Other);
            let e = w.get_mut(id).unwrap();
            e.transform.pos = [x, y, 0.0];
            e.colliders2d.push(Collider2DComp {
                size_x: 1.0,
                size_y: 1.0,
                ..Collider2DComp::default()
            });
            e.bodies2d.push(Rigidbody2DComp {
                body_type: ty,
                gravity_scale: 0.0,
                velocity_x: vx,
                ..Rigidbody2DComp::default()
            });
            id
        };
        let s = add("static1", BodyType2D::Static, -6.0, 2.0, 5.0);
        let k = add("kin1", BodyType2D::Kinematic, -3.0, 2.0, 5.0);
        let d = add("dyn1", BodyType2D::Dynamic, 0.0, 2.0, 5.0);

        for _ in 0..60 {
            physics2d::step_world(&mut w, FIXED_DT);
        }
        let x = |id| w.get(id).unwrap().transform.pos[0];
        assert_eq!(x(s), -6.0, "static 不该被积分");
        assert!((x(k) - 2.0).abs() < 0.2, "kinematic 应按速度移动：{}", x(k));
        assert!((x(d) - 5.0).abs() < 0.2, "dynamic 应按速度移动：{}", x(d));
        assert_eq!(w.get(s).unwrap().bodies2d[0].velocity_x, 5.0, "static 速度不该被改");
    }

    /// 圆碰撞体：能查、能命中；`from_entity` 仍是"AABB 专用访问器"（返回 None），
    /// 但求解器现在通过 `ColliderGeom` 让圆真正参与推出与触发。
    #[test]
    fn circle_colliders_are_queryable_and_depenetrated() {
        let mut w = EntityWorld::new("circle");
        let id = w.insert("ball", "Ball", EntityKind::Other);
        {
            let e = w.get_mut(id).unwrap();
            e.transform.pos = [0.0, 0.0, 0.0];
            e.colliders2d.push(Collider2DComp {
                shape: Collider2DShape::Circle,
                size_x: 2.0,
                size_y: 2.0,
                ..Collider2DComp::default()
            });
        }
        // AABB 专用访问器仍不为圆返回 Aabb2（编辑器/旧脚本口径不变）。
        assert!(physics2d::from_entity(w.get(id).unwrap()).is_none());
        assert_eq!(physics2d::overlap_circle2d(&w, 0.0, 0.0, 0.5, 0xFF), vec![id]);
        assert!(physics2d::raycast2d(&w, -5.0, 0.0, 1.0, 0.0, 10.0, 0xFF).is_some());

        // 圆动态体落到静态地面上应被托住（半径 1，地面顶面 y=0）。
        let ground = w.insert("ground", "Ground", EntityKind::Other);
        {
            let e = w.get_mut(ground).unwrap();
            e.transform.pos = [0.0, -0.5, 0.0];
            e.colliders2d.push(Collider2DComp {
                size_x: 10.0,
                size_y: 1.0,
                ..Collider2DComp::default()
            });
        }
        {
            let e = w.get_mut(id).unwrap();
            e.transform.pos = [0.0, 3.0, 0.0];
            e.bodies2d.push(Rigidbody2DComp {
                gravity_scale: 1.0,
                ..Rigidbody2DComp::default()
            });
        }
        for _ in 0..180 {
            physics2d::step_world(&mut w, FIXED_DT);
        }
        let y = w.get(id).unwrap().transform.pos[1];
        assert!((y - 1.0).abs() < 0.05, "圆应停在地面上 y≈1.0，实际 {y}");
    }

    /// 「能存」验收：`body_type` / `friction` / `restitution` / `layer` / `mask`
    /// 写 `.bscene` 再读回，**逐字段相等**；同时验证老场景（缺这些字段）走默认值不报错。
    #[test]
    fn new_collider_and_body_fields_roundtrip_through_bscene() {
        use crate::component::{self, ComponentKind, FieldValue};

        let mut w = EntityWorld::new("phys2d_fields_roundtrip");
        let id = w.insert("probe", "Probe", EntityKind::Other);
        component::add_default(w.get_mut(id).unwrap(), ComponentKind::Collider2D).unwrap();
        component::add_default(w.get_mut(id).unwrap(), ComponentKind::Rigidbody2D).unwrap();

        let e = w.get_mut(id).unwrap();
        component::set_field(e, ComponentKind::Collider2D, 0, "layer", FieldValue::U32(5)).unwrap();
        component::set_field(e, ComponentKind::Collider2D, 0, "mask", FieldValue::U32(0b1010_0101)).unwrap();
        component::set_field(e, ComponentKind::Collider2D, 0, "friction", FieldValue::F32(0.85)).unwrap();
        component::set_field(e, ComponentKind::Collider2D, 0, "restitution", FieldValue::F32(0.35)).unwrap();
        component::set_field(e, ComponentKind::Rigidbody2D, 0, "body_type", FieldValue::Choice(1)).unwrap();
        // 场景级矩阵也改一处，确认随场景存一行。
        w.phys2d.forbid(1, 6);

        let dir = tmpdir("fields");
        let path = dir.join("fields.bscene");
        crate::scene_io::save_world_to_path(&w, &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("phys2d matrix="), "必须写 phys2d 行");
        assert!(text.contains("layer 5"), "layer 应写盘：\n{text}");
        assert!(text.contains("restitution 0.35"), "restitution 应写盘：\n{text}");
        assert!(text.contains("body_type kinematic"), "body_type 应按名字写盘：\n{text}");

        let back = crate::scene_io::load_world_from_path(&path).unwrap();
        let e = back.get(id).expect("读回应有同一实体");
        let c = &e.colliders2d[0];
        let dump = format!("layer={:?} mask={:?} fric={:?} rest={:?}", component::get_field(e, ComponentKind::Collider2D, 0, "layer"), component::get_field(e, ComponentKind::Collider2D, 0, "mask"), component::get_field(e, ComponentKind::Collider2D, 0, "friction"), component::get_field(e, ComponentKind::Collider2D, 0, "restitution"));
        assert_eq!(c.layer, 5, "layer 往返；dump={dump}");
        assert_eq!(c.mask, 0b1010_0101, "mask 往返；{dump}");
        assert!((c.friction - 0.85).abs() < 1e-4, "friction 往返：{}", c.friction);
        assert!((c.restitution - 0.35).abs() < 1e-4, "restitution 往返：{}", c.restitution);
        assert_eq!(e.bodies2d[0].body_type, BodyType2D::Kinematic, "body_type 往返");
        assert_eq!(back.phys2d, w.phys2d, "矩阵往返");

        // 老场景：整段没有这些字段 → 默认值，不报错。
        let legacy = "# becf scene v1\nscene legacy\n\n# becf prefab v1\nprefab Old\nnode 0 Old kind Group parent -\ncomponent 0 Transform pos 0,0,0\ncomponent 0 Collider2D size_x 2 size_y 2\ncomponent 0 Rigidbody2D gravity_scale 1\n";
        let lw = crate::scene_io::load_world_from_text(legacy, "legacy").expect("老场景必须能读");
        let le = lw.entities.iter().find(|e| e.name == "Old").expect("应有 Old");
        let lc = &le.colliders2d[0];
        assert_eq!((lc.layer, lc.mask), (0, 0xFF), "老场景 layer/mask 走默认");
        assert!((lc.friction - 0.5).abs() < 1e-6 && lc.restitution.abs() < 1e-6);
        assert_eq!(le.bodies2d[0].body_type, BodyType2D::Dynamic, "老场景 body_type 默认 dynamic");
        assert_eq!(lw.phys2d, crate::physics2d::Physics2DWorld::default(), "老场景矩阵全开");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 老场景兼容：`.bscene` 里既没有 `phys2d` 行，也没有 `layer/mask/friction/restitution/body_type`
    /// 时，读回必须**不报错**并走默认值（否则升级引擎等于让老工程全部打不开）。
    #[test]
    fn legacy_scene_without_new_fields_falls_back_to_defaults() {
        use crate::component::{self, ComponentKind};

        let text = "# becf scene v1\nscene legacy\n# becf prefab v1\nprefab 旧箱\nnode 0 旧箱 kind Sprite parent -\ncomponent 0 Collider2D size_x 2 size_y 2\ncomponent 0 Rigidbody2D mass 1\n";
        let w = crate::scene_io::load_world_from_text(text, "legacy").expect("老场景必须能读回");
        let e = w
            .iter()
            .map(|(_, e)| e)
            .find(|e| e.name == "旧箱")
            .expect("旧箱 应存在");
        let c = e.colliders2d.first().expect("Collider2D 应读回");
        assert_eq!(c.size_x, 2.0);
        assert_eq!(c.layer, 0, "缺 layer 走默认 0");
        assert_eq!(c.mask, 255, "缺 mask 走默认 0xFF");
        assert_eq!(c.friction, 0.5, "缺 friction 走默认 0.5");
        assert_eq!(c.restitution, 0.0, "缺 restitution 走默认 0");
        let rb = e.bodies2d.first().expect("Rigidbody2D 应读回");
        assert_eq!(
            rb.body_type,
            crate::entity::BodyType2D::Dynamic,
            "缺 body_type 走默认 Dynamic"
        );
        // 缺 phys2d 行 → 8×8 全通矩阵
        for a in 0..crate::physics2d::LAYER_COUNT {
            for b in 0..crate::physics2d::LAYER_COUNT {
                assert!(
                    w.phys2d.allows(a as u8, b as u8),
                    "缺 phys2d 行时第 {a}/{b} 层应互通"
                );
            }
        }
        // 组件系统侧读到的也应是默认值（Inspector 显示一致）
        assert_eq!(
            component::get_field(e, ComponentKind::Collider2D, 0, "mask"),
            Some(component::FieldValue::U32(255))
        );
    }}
