//! B21 最小刚体运动积分器。
//!
//! 边界：这不是完整物理引擎。它只处理“挂了 Physics 组件、非静态、active”的实体：
//! 半隐式欧拉重力、y=0 平面的法向反弹/静止阈值、落地后的水平摩擦衰减。
//! 不做刚体旋转、碰撞体之间的求解、地形/网格碰撞、关节、约束、空气阻力或连续碰撞检测。
//! 运行期速度只存在编辑器/调用方传入的 map 中，不写入场景文件；Stop 时由世界快照整体回滚。

use std::collections::HashMap;

use crate::entity::{EntityId, EntityWorld};

/// 单步积分结果，供日志/测试/证据使用。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PhysicsStep {
    pub id: EntityId,
    pub pos_y: f32,
    pub velocity_y: f32,
    pub grounded: bool,
    pub bounced: bool,
}

/// 低于该法向速度时不再反弹，直接把垂直速度归零。
pub const REST_SPEED: f32 = 0.6;

/// 推进所有可动力学实体。
///
/// - `dt` 会被夹紧到 `[0, 1/30]`，避免卡顿/切后台后的大步长穿透。
/// - `ground_y` 是当前最小实现使用的水平地面；`transform.pos.y` 按实体根/脚底解释。
/// - `velocities` 是运行期速度表；静态实体和未挂 Physics 的实体会被清零/跳过。
pub fn integrate_world(
    world: &mut EntityWorld,
    dt: f32,
    ground_y: f32,
    velocities: &mut HashMap<EntityId, [f32; 3]>,
) -> Vec<PhysicsStep> {
    let dt = dt.clamp(0.0, 1.0 / 30.0);
    if dt <= 0.0 {
        return Vec::new();
    }

    let mut results = Vec::new();
    for entity in &mut world.entities {
        if !entity.active {
            continue;
        }

        let Some(physics) = entity.physics else {
            velocities.remove(&entity.id);
            continue;
        };

        if physics.is_static {
            velocities.insert(entity.id, [0.0, 0.0, 0.0]);
            continue;
        }

        let mut velocity = velocities.get(&entity.id).copied().unwrap_or([0.0, 0.0, 0.0]);

        // 半隐式欧拉：先更新速度，再用新速度更新位置。
        velocity[1] -= physics.gravity.max(0.0) * dt;
        entity.transform.pos[0] += velocity[0] * dt;
        entity.transform.pos[1] += velocity[1] * dt;
        entity.transform.pos[2] += velocity[2] * dt;

        let mut grounded = false;
        let mut bounced = false;

        if entity.transform.pos[1] <= ground_y {
            entity.transform.pos[1] = ground_y;
            grounded = true;

            if velocity[1] < 0.0 {
                let impact_speed = -velocity[1];
                let rebound = impact_speed * physics.restitution.clamp(0.0, 1.0);
                if rebound >= REST_SPEED {
                    velocity[1] = rebound;
                    bounced = true;
                } else {
                    velocity[1] = 0.0;
                }
            }

            // 只在接触地面时做水平摩擦；空中不额外施加阻力。
            let friction_factor = (1.0 - physics.friction.clamp(0.0, 1.0) * dt).max(0.0);
            velocity[0] *= friction_factor;
            velocity[2] *= friction_factor;
            if velocity[0].abs() < 1e-5 {
                velocity[0] = 0.0;
            }
            if velocity[2].abs() < 1e-5 {
                velocity[2] = 0.0;
            }
        }

        velocities.insert(entity.id, velocity);
        results.push(PhysicsStep {
            id: entity.id,
            pos_y: entity.transform.pos[1],
            velocity_y: velocity[1],
            grounded,
            bounced,
        });
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentKind;
    use crate::entity::{EntityKind, PhysicsComp};

    fn falling_world(initial_y: f32, gravity: f32, restitution: f32, friction: f32) -> (EntityWorld, EntityId) {
        let mut world = EntityWorld::new("b21-physics");
        let id = world.insert("body", "物理体", EntityKind::Mesh);
        let e = world.get_mut(id).unwrap();
        e.transform.pos = [0.0, initial_y, 0.0];
        e.physics = Some(PhysicsComp {
            mass: 1.0,
            gravity,
            friction,
            restitution,
            is_static: false,
        });
        (world, id)
    }

    #[test]
    fn b21_integrator_uses_semi_implicit_euler_and_clamps_dt() {
        let (mut world, id) = falling_world(1.0, 9.81, 0.2, 0.4);
        let mut velocities = HashMap::new();

        // 1/60 秒：v_y = -9.81/60 = -0.1635；p_y = 1.0 + (-0.1635)/60。
        let steps = integrate_world(&mut world, 1.0 / 60.0, 0.0, &mut velocities);
        assert_eq!(steps.len(), 1);
        assert!((steps[0].velocity_y + 0.1635).abs() < 1e-6);
        assert!((steps[0].pos_y - (1.0 - 0.1635 / 60.0)).abs() < 1e-6);
        assert!(!steps[0].grounded);

        // 超大 dt 必须被夹到 1/30，而不是直接穿透地面。
        let before = world.get(id).unwrap().transform.pos[1];
        let _ = integrate_world(&mut world, 10.0, 0.0, &mut velocities);
        let after = world.get(id).unwrap().transform.pos[1];
        assert!(after <= before);
        assert!(after >= 0.0);
    }

    #[test]
    fn b21_integrator_bounces_with_restitution_and_applies_friction() {
        // 重力设 0，隔离“碰撞反弹 + 摩擦”这一步的数值。
        let (mut world, id) = falling_world(0.01, 0.0, 0.5, 0.4);
        let mut velocities = HashMap::new();
        velocities.insert(id, [2.0, -5.0, -1.0]);

        let steps = integrate_world(&mut world, 1.0 / 60.0, 0.0, &mut velocities);
        let step = steps[0];

        assert_eq!(world.get(id).unwrap().transform.pos[1], 0.0);
        assert!(step.grounded);
        assert!(step.bounced);
        // 法向速度按 restitution 反弹：5.0 * 0.5 = 2.5。
        assert!((step.velocity_y - 2.5).abs() < 1e-5);

        // 水平速度按 friction*dt 衰减：2.0*(1-0.4/60)，z 同理。
        let v = velocities[&id];
        assert!((v[0] - 2.0 * (1.0 - 0.4 / 60.0)).abs() < 1e-6);
        assert!((v[2] - (-1.0) * (1.0 - 0.4 / 60.0)).abs() < 1e-6);
    }

    #[test]
    fn b21_integrator_static_body_never_moves_and_velocity_is_cleared() {
        let mut world = EntityWorld::new("b21-static");
        let id = world.insert("static", "静态体", EntityKind::Mesh);
        let e = world.get_mut(id).unwrap();
        e.transform.pos = [1.0, 2.0, 3.0];
        e.physics = Some(PhysicsComp {
            mass: 1.0,
            gravity: 9.81,
            friction: 0.4,
            restitution: 0.2,
            is_static: true,
        });
        let mut velocities = HashMap::from([(id, [9.0, 9.0, 9.0])]);

        let steps = integrate_world(&mut world, 1.0 / 30.0, 0.0, &mut velocities);
        assert!(steps.is_empty());
        let e = world.get(id).unwrap();
        assert_eq!(e.transform.pos, [1.0, 2.0, 3.0]);
        assert_eq!(velocities[&id], [0.0, 0.0, 0.0]);
    }

    #[test]
    fn b21_integrator_keeps_component_kind_registry_consistent() {
        // 防止后续重构把 Physics 从组件注册表漏掉。
        assert_eq!(ComponentKind::Physics.as_str(), "Physics");
    }
}
