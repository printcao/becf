//! 2D 相机高级行为：跟随、边界 clamp、像素对齐。
//!
//! **纯位置计算**：只改相机实体 `transform.pos` 的 xy（z 与朝向不动），不碰投影。
//! 投影仍由编辑器的 `editor_camera_descriptor()` / 游戏侧 `draw_with_projection`
//! 负责，本模块不构造矩阵。
//!
//! 边界口径（与投影 `editor_ortho_half_h()` / `scene_ortho_half_h()` 一致：
//! `ortho_size` 是**正交半高**）：`half_h = ortho_size`、
//! `half_w = ortho_size * aspect`，相机中心被 clamp 到
//! `[min+half_w, max-half_w]`（y 同理）。四个 bounds 全为 0 表示无边界；
//! 若某轴的可视半宽大于边界范围（区间反转），该轴退化为取边界中点，不 panic。
//!
//! 跟随平滑：`follow_smooth <= 0` 为硬跟随（一帧到位）；`>0` 为每秒指数系数，
//! 每帧 `cur += (target-cur)*(1-exp(-k*dt))`，单调逼近且不过冲。

use crate::entity::EntityWorld;

/// 把世界坐标量化到 `1/ppu` 的整数倍（像素对齐）。
///
/// `ppu <= 0` 或非有限值时原样返回（不产生 NaN/inf）。
pub fn snap_to_pixel(v: f32, ppu: f32) -> f32 {
    if ppu > 0.0 && v.is_finite() {
        (v * ppu).round() / ppu
    } else {
        v
    }
}

/// 正交可视半尺寸 `(half_w, half_h)`。
///
/// 口径统一为 **`ortho_size` = 正交半高**（与投影端 `editor_ortho_half_h()`、
/// `scene_ortho_half_h()` 一致）：`half_h = ortho_size`、`half_w = ortho_size * aspect`。
/// `aspect` 非有限/非正时退化为 1.0；`ortho_size` 为负时按 0 处理。
pub fn ortho_half_extents(ortho_size: f32, aspect: f32) -> (f32, f32) {
    let aspect = if aspect.is_finite() && aspect > 0.0 { aspect } else { 1.0 };
    let half_h = ortho_size.max(0.0);
    (half_h * aspect, half_h)
}

/// 推进所有启用且配置了 `follow` 的 2D 相机（aspect 退化为 1）。
pub fn update_camera_2d(world: &mut EntityWorld, dt: f32) {
    update_camera_2d_aspect(world, dt, 1.0);
}

/// 一个待更新相机的定位与目标世界坐标（第一遍不可变收集，避免与
/// `entities.iter_mut()` 同时借用 `world`）。
struct FollowReq {
    entity_idx: usize,
    cam_idx: usize,
    target: [f32; 3],
}

/// 同 [`update_camera_2d`]，但显式传入视口宽高比（用于边界半宽计算）。
pub fn update_camera_2d_aspect(world: &mut EntityWorld, dt: f32, aspect: f32) {
    let aspect = if aspect.is_finite() && aspect > 0.0 { aspect } else { 1.0 };

    // 第一遍：不可变地解析所有跟随目标的世界坐标。
    let mut reqs: Vec<FollowReq> = Vec::new();
    for (entity_idx, e) in world.entities.iter().enumerate() {
        if !e.active {
            continue;
        }
        for (cam_idx, cam) in e.cameras.iter().enumerate() {
            if !cam.enabled || cam.follow.trim().is_empty() {
                continue;
            }
            // 2026-12-15：`follow` 先按 scene_id 解析；解析不到再按实体名兜底。
            // `.bscene` 里 `node 0 Player …`（无引号 id）与编辑器里输入的名字
            // 常常不是同一个字符串，只认 scene_id 会让「跟随 Player」静默不生效。
            let target_id = world.by_scene_id(cam.follow.trim()).or_else(|| {
                let want = cam.follow.trim();
                world
                    .entities
                    .iter()
                    .find(|x| x.active && x.name == want)
                    .map(|x| x.id)
            });
            let Some(target_id) = target_id else {
                if std::env::var_os("BECF_CAM2D_LOG").is_some() {
                    eprintln!("[cam2d] follow 目标解析失败 follow={}", cam.follow.trim());
                }
                continue;
            };
            let Some((tp, _yaw, _scale)) = world.world_transform(target_id) else {
                continue;
            };
            reqs.push(FollowReq {
                entity_idx,
                cam_idx,
                target: tp,
            });
        }
    }

    // 第二遍：按索引可变写回相机位置（纯位置计算，不碰投影）。
    for req in reqs {
        let Some(e) = world.entities.get_mut(req.entity_idx) else {
            continue;
        };
        let Some(cam) = e.cameras.get_mut(req.cam_idx) else {
            continue;
        };
        let tp = req.target;
        let p = &mut e.transform.pos;
        // 1) 跟随（指数平滑；k<=0 或 dt<=0 时硬跟随/不动）。
        if cam.follow_smooth <= 0.0 || !(dt > 0.0) {
            p[0] = tp[0];
            p[1] = tp[1];
        } else {
            let k = (1.0 - (-cam.follow_smooth * dt).exp()).clamp(0.0, 1.0);
            p[0] += (tp[0] - p[0]) * k;
            p[1] += (tp[1] - p[1]) * k;
        }

        // 2) 边界 clamp（全 0 = 无边界；逐轴判定，允许只设一个轴）。
        // ortho_size 是正交半高（与投影一致），横向半宽 = 半高 × aspect。
        let (half_w, half_h) = ortho_half_extents(cam.ortho_size, aspect);
        if cam.bounds_min_x != 0.0 || cam.bounds_max_x != 0.0 {
            let lo = cam.bounds_min_x + half_w;
            let hi = cam.bounds_max_x - half_w;
            p[0] = if lo <= hi {
                p[0].clamp(lo, hi)
            } else {
                (lo + hi) * 0.5
            };
        }
        if cam.bounds_min_y != 0.0 || cam.bounds_max_y != 0.0 {
            let lo = cam.bounds_min_y + half_h;
            let hi = cam.bounds_max_y - half_h;
            p[1] = if lo <= hi {
                p[1].clamp(lo, hi)
            } else {
                (lo + hi) * 0.5
            };
        }

        // 3) 像素对齐（在边界之后量化，避免量化把相机推出边界）。
        if cam.pixel_perfect {
            p[0] = snap_to_pixel(p[0], cam.pixels_per_unit);
            p[1] = snap_to_pixel(p[1], cam.pixels_per_unit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{CameraComp, Collider2DComp, EntityKind, Rigidbody2DComp};

    fn setup(follow: &str, smooth: f32) -> (EntityWorld, crate::entity::EntityId, crate::entity::EntityId) {
        let mut w = EntityWorld::new("cam2d");
        let cam_id = w.insert("cam", "Camera", EntityKind::Camera);
        let tgt_id = w.insert("player", "Player", EntityKind::Sprite);
        {
            let e = w.get_mut(cam_id).unwrap();
            let mut c = CameraComp::default();
            c.follow = follow.to_string();
            c.follow_smooth = smooth;
            c.projection = 1;
            c.ortho_size = 10.0;
            e.cameras.push(c);
        }
        w.get_mut(tgt_id).unwrap().transform.pos = [5.0, 3.0, 0.0];
        (w, cam_id, tgt_id)
    }

    #[test]
    fn no_follow_does_not_move() {
        let (mut w, cam_id, _) = setup("", 0.0);
        w.get_mut(cam_id).unwrap().transform.pos = [1.0, 2.0, 0.0];
        update_camera_2d(&mut w, 0.1);
        assert_eq!(w.get(cam_id).unwrap().transform.pos, [1.0, 2.0, 0.0]);
    }

    #[test]
    fn follow_resolves_by_entity_name_when_scene_id_differs() {
        // 真实 `.bscene`（`node 0 Player …`）里 follow 写的是名字，而 scene_id
        // 可能不同/为空：只按 scene_id 解析会让「跟随」静默失效（本轮实测 bug）。
        let (mut w, cam_id, tgt_id) = setup("Player", 0.0);
        w.get_mut(tgt_id).unwrap().scene_id = "node_1_unnamed".to_string();
        w.get_mut(tgt_id).unwrap().name = "Player".to_string();
        w.get_mut(cam_id).unwrap().transform.pos = [0.0, 0.0, -10.0];
        update_camera_2d(&mut w, 0.016);
        let p = w.get(cam_id).unwrap().transform.pos;
        assert!((p[0] - 5.0).abs() < 1e-6, "应按名字追上：{p:?}");
        assert!((p[1] - 3.0).abs() < 1e-6, "应按名字追上：{p:?}");
        assert!((p[2] + 10.0).abs() < 1e-6, "z 不应被动：{p:?}");
    }

    #[test]
    fn hard_follow_reaches_target_in_one_frame() {
        let (mut w, cam_id, _) = setup("player", 0.0);
        update_camera_2d(&mut w, 0.016);
        let p = w.get(cam_id).unwrap().transform.pos;
        assert!((p[0] - 5.0).abs() < 1e-6);
        assert!((p[1] - 3.0).abs() < 1e-6);
    }

    #[test]
    fn smooth_follow_monotonic_and_never_overshoots() {
        let (mut w, cam_id, _) = setup("player", 5.0);
        // 目标 (5,3)，相机初始 (0,0)；多帧后单调逼近且不越过目标。
        let mut prev: [f32; 3] = [0.0; 3];
        for _ in 0..60 {
            update_camera_2d(&mut w, 0.016);
            let p = w.get(cam_id).unwrap().transform.pos;
            assert!(p[0] >= prev[0] - 1e-6 && p[0] <= 5.0 + 1e-6);
            assert!(p[1] >= prev[1] - 1e-6 && p[1] <= 3.0 + 1e-6);
            prev = p;
        }
        let p = w.get(cam_id).unwrap().transform.pos;
        assert!((p[0] - 5.0).abs() < 0.05, "60 帧后应基本到位：{p:?}");
        assert!((p[1] - 3.0).abs() < 0.05);
    }

    #[test]
    fn ortho_half_extents_use_half_height_semantics() {
        // 新口径：ortho_size 是正交半高。
        assert_eq!(ortho_half_extents(10.0, 1.0), (10.0, 10.0));
        assert_eq!(ortho_half_extents(10.0, 2.0), (20.0, 10.0));
        assert_eq!(ortho_half_extents(10.0, 0.5), (5.0, 10.0));
        // 非法 aspect 退化为 1；负 ortho 按 0。
        assert_eq!(ortho_half_extents(10.0, 0.0), (10.0, 10.0));
        assert_eq!(ortho_half_extents(10.0, f32::NAN), (10.0, 10.0));
        assert_eq!(ortho_half_extents(-3.0, 1.0), (0.0, 0.0));
    }

    #[test]
    fn bounds_clamp_center() {
        let (mut w, cam_id, _) = setup("player", 0.0);
        {
            let c = &mut w.get_mut(cam_id).unwrap().cameras[0];
            // ortho_size=10（半高）、aspect=1 → half_w=half_h=10。
            c.bounds_min_x = 0.0;
            c.bounds_max_x = 40.0;
            c.bounds_min_y = 0.0;
            c.bounds_max_y = 20.0;
        }
        // 目标 (5,3)：x 低于下界 10 → clamp 到 10；y 区间 [10,10] 退化 → 中点 10。
        update_camera_2d(&mut w, 0.016);
        let p = w.get(cam_id).unwrap().transform.pos;
        assert!((p[0] - 10.0).abs() < 1e-6, "x={}", p[0]);
        assert!((p[1] - 10.0).abs() < 1e-6, "退化 y 区间应取中点：{}", p[1]);

        // 目标移到远处，clamp 到右/上边界。
        w.get_mut(w.by_scene_id("player").unwrap())
            .unwrap()
            .transform.pos = [100.0, 100.0, 0.0];
        update_camera_2d(&mut w, 0.016);
        let p = w.get(cam_id).unwrap().transform.pos;
        assert!((p[0] - 30.0).abs() < 1e-6, "x 应 clamp 到 30：{}", p[0]);
        assert!((p[1] - 10.0).abs() < 1e-6, "y 应 clamp 到 10：{}", p[1]);
    }

    #[test]
    fn snap_to_pixel_quantizes() {
        assert_eq!(snap_to_pixel(0.01, 32.0), 0.0);
        assert_eq!(snap_to_pixel(0.5, 32.0), 0.5);
        // 0.51*32=16.32 → 16 → 0.5；0.52*32=16.64 → 17 → 0.53125。
        assert_eq!(snap_to_pixel(0.51, 32.0), 0.5);
        assert!((snap_to_pixel(0.52, 32.0) - 0.53125).abs() < 1e-9);
        // ppu<=0 原样返回；NaN 不产生 NaN 传播之外的 panic。
        assert_eq!(snap_to_pixel(1.234, 0.0), 1.234);
        assert!(snap_to_pixel(f32::NAN, 32.0).is_nan());
    }

    #[test]
    fn pixel_perfect_snaps_after_follow() {
        let (mut w, cam_id, _) = setup("player", 0.0);
        {
            let c = &mut w.get_mut(cam_id).unwrap().cameras[0];
            c.pixel_perfect = true;
            c.pixels_per_unit = 16.0;
        }
        // 目标 x=5.0 恰好对齐；把目标改成 5.03（16ppu 下量化到 5.0）。
        w.get_mut(w.by_scene_id("player").unwrap())
            .unwrap()
            .transform.pos = [5.03, 3.0, 0.0];
        update_camera_2d(&mut w, 0.016);
        let p = w.get(cam_id).unwrap().transform.pos;
        assert!((p[0] - 5.0).abs() < 1e-6, "{}", p[0]);
        assert!((p[1] - 3.0).abs() < 1e-6);
    }

    #[test]
    fn missing_follow_target_does_not_move() {
        let (mut w, cam_id, _) = setup("ghost", 0.0);
        w.get_mut(cam_id).unwrap().transform.pos = [1.0, 2.0, 0.0];
        update_camera_2d(&mut w, 0.016);
        assert_eq!(w.get(cam_id).unwrap().transform.pos, [1.0, 2.0, 0.0]);
    }

    #[test]
    fn aspect_changes_horizontal_half_width() {
        let (mut w, cam_id, _) = setup("player", 0.0);
        {
            let c = &mut w.get_mut(cam_id).unwrap().cameras[0];
            c.ortho_size = 10.0; // 半高 10
            c.bounds_min_x = 0.0;
            c.bounds_max_x = 100.0;
        }
        w.get_mut(w.by_scene_id("player").unwrap())
            .unwrap()
            .transform.pos = [100.0, 3.0, 0.0];

        // aspect=1 → half_w=10，clamp 区间 [10,90]，目标 100 → 90。
        update_camera_2d_aspect(&mut w, 0.016, 1.0);
        let p = w.get(cam_id).unwrap().transform.pos;
        assert!((p[0] - 90.0).abs() < 1e-6, "aspect=1 x={}", p[0]);

        // aspect=2 → half_w=20（横向视口更宽），区间 [20,80]，目标 100 → 80。
        update_camera_2d_aspect(&mut w, 0.016, 2.0);
        let p = w.get(cam_id).unwrap().transform.pos;
        assert!((p[0] - 80.0).abs() < 1e-6, "aspect=2 x={}", p[0]);

        // aspect=0/非法值退化为 1.0，结果与 aspect=1 相同。
        update_camera_2d_aspect(&mut w, 0.016, 0.0);
        let p = w.get(cam_id).unwrap().transform.pos;
        assert!((p[0] - 90.0).abs() < 1e-6, "非法 aspect 应退化：x={}", p[0]);
    }

    #[test]
    fn camera_follows_dynamic_body_after_physics_step() {
        // 模拟 LevelGame/headless 的调用顺序：先 step_world 推进刚体，
        // 再 update_camera_2d_aspect；硬跟随相机必须追到物理后的玩家位置。
        let mut w = EntityWorld::new("cam_phys");
        let cam_id = w.insert("cam", "Camera", EntityKind::Camera);
        let player = w.insert("player", "Player", EntityKind::Sprite);
        {
            let e = w.get_mut(cam_id).unwrap();
            let mut c = CameraComp::default();
            c.follow = "player".to_string();
            c.follow_smooth = 0.0;
            c.projection = 1;
            c.ortho_size = 10.0;
            e.cameras.push(c);
            e.transform.pos = [0.0, 5.0, 0.0];
        }
        {
            let e = w.get_mut(player).unwrap();
            e.transform.pos = [0.0, 5.0, 0.0];
            e.colliders2d.push(Collider2DComp {
                size_x: 1.0,
                size_y: 1.0,
                ..Collider2DComp::default()
            });
            e.bodies2d.push(Rigidbody2DComp::default());
        }

        for _ in 0..30 {
            crate::physics2d::step_world(&mut w, crate::physics2d::FIXED_DT);
        }
        let target_y = w.get(player).unwrap().transform.pos[1];
        assert!(target_y < 4.5, "玩家应已下落：{target_y}");

        update_camera_2d_aspect(&mut w, 0.016, 1.0);
        let cam_y = w.get(cam_id).unwrap().transform.pos[1];
        assert!(
            (cam_y - target_y).abs() < 1e-6,
            "相机应跟随物理后的玩家：cam={cam_y} target={target_y}"
        );
    }
}
