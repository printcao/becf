//! # 组件图标注册表（P0-ICON）
//!
//! 口径（用户硬要求）：**场景里任何组件都必须有可见图标/标识**，不能出现
//! 「有组件但视口看不见、树里也认不出」的空节点。
//!
//! 本模块是图标语义的**单一真源**：编辑器场景树的行图标、类型徽标、视口 Gizmo
//! 图标全部由这里推导，避免三处各写一套 `match` 之后漏掉组件
//! （历史问题：`Light` 在树里退化成灰点、`Mesh` 无资源时视口完全隐形）。
//!
//! * [`IconKind`]：主图标类型（视口画形状 + 派生颜色/字面）。
//! * [`main_icon`]：实体 → 主图标（**永不返回 `None`**，没有组件就是 `Empty`）。
//! * [`component_icons`]：实体 → 组件徽标序列（含全部 `ComponentKind`）。
//! * [`overlays`]：叠加角标（脚本 / 缺资源），不抢主图标。
//!
//! 优先级（固定，文档/测试共用）：`Cloud > ProcMesh > Water > Terrain > Camera >
//! Light > Sky > Mesh > Sprite > Ui > Collider > Rigidbody > Audio > Particle >
//! Animator > Listener > Dialogue > Trigger > Empty`。
//!
//! 缺资源（有 Mesh 组件但资产没加载出来）不是单独的主图标，而是给主图标加
//! `overlays=[Missing]` 角标，并在视口把图标画成告警色——这样「空 Mesh」也看得见。

use crate::entity::{Entity, EntityKind};

/// 主图标类型（场景树行图标 / 视口 Gizmo 图标共用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconKind {
    Empty,
    Camera,
    Light,
    Mesh,
    Sprite,
    Ui,
    Collider,
    Rigidbody,
    Audio,
    Particle,
    Terrain,
    Cloud,
    Script,
    Animator,
    Listener,
    Dialogue,
    Trigger,
    Mask,
    /// P0-FX 天空（渐变/太阳）。
    Sky,
    /// P0-FX 水面（波纹）。
    Water,
    /// P0-FX 程序化网格（岩石/棕榈）。
    ProcMesh,
}

impl IconKind {
    pub const ALL: &'static [IconKind] = &[
        IconKind::Empty,
        IconKind::Camera,
        IconKind::Light,
        IconKind::Mesh,
        IconKind::Sprite,
        IconKind::Ui,
        IconKind::Collider,
        IconKind::Rigidbody,
        IconKind::Audio,
        IconKind::Particle,
        IconKind::Terrain,
        IconKind::Cloud,
        IconKind::Script,
        IconKind::Animator,
        IconKind::Listener,
        IconKind::Dialogue,
        IconKind::Trigger,
        IconKind::Mask,
        IconKind::Sky,
        IconKind::Water,
        IconKind::ProcMesh,
    ];

    /// 文档 / 日志里的稳定名字（`scene_meta::IconType` 同一套词）。
    pub const fn as_str(self) -> &'static str {
        match self {
            IconKind::Empty => "Empty",
            IconKind::Camera => "Camera",
            IconKind::Light => "Light",
            IconKind::Mesh => "Mesh",
            IconKind::Sprite => "Sprite",
            IconKind::Ui => "Ui",
            IconKind::Collider => "Collider",
            IconKind::Rigidbody => "Rigidbody",
            IconKind::Audio => "Audio",
            IconKind::Particle => "Particle",
            IconKind::Terrain => "Terrain",
            IconKind::Cloud => "VolumeCloud",
            IconKind::Script => "Script",
            IconKind::Animator => "Animator",
            IconKind::Listener => "AudioListener",
            IconKind::Dialogue => "Dialogue",
            IconKind::Trigger => "Trigger",
            IconKind::Mask => "SpriteMask",
            IconKind::Sky => "Sky",
            IconKind::Water => "Water",
            IconKind::ProcMesh => "ProceduralMesh",
        }
    }

    /// 场景树 9px 徽标字面（最多 3 个 + “+”）。
    pub const fn badge(self) -> &'static str {
        match self {
            IconKind::Empty => "",
            IconKind::Camera => "C",
            IconKind::Light => "L",
            IconKind::Mesh => "M",
            IconKind::Sprite => "Sp",
            IconKind::Ui => "UI",
            IconKind::Collider => "Col",
            IconKind::Rigidbody => "Rb",
            IconKind::Audio => "A",
            IconKind::Particle => "Ps",
            IconKind::Terrain => "T",
            IconKind::Cloud => "Cl",
            IconKind::Script => "S",
            IconKind::Animator => "An",
            IconKind::Listener => "AL",
            IconKind::Dialogue => "D",
            IconKind::Trigger => "Tr",
            IconKind::Mask => "Mk",
            IconKind::Sky => "Sk",
            IconKind::Water => "W",
            IconKind::ProcMesh => "PM",
        }
    }

    /// 图标色（0xRRGGBB）。
    ///
    /// 与主题同源：相机=信息蓝、光=告警黄、网格=橙、UI=成功绿、脚本=强调青。
    pub const fn color(self) -> u32 {
        match self {
            IconKind::Empty => 0x009A_A3AE,
            IconKind::Camera => 0x005C_C8FF,
            IconKind::Light => 0x00FF_D24A,
            IconKind::Mesh => 0x00E8_A33D,
            IconKind::Sprite => 0x0048_C78E,
            IconKind::Ui => 0x0035_D0BA,
            IconKind::Collider => 0x00C9_D1DB,
            IconKind::Rigidbody => 0x004C_8DFF,
            IconKind::Audio => 0x00B7_9CFF,
            IconKind::Particle => 0x00FF_9BD2,
            IconKind::Terrain => 0x007B_D88F,
            IconKind::Cloud => 0x00B7_9CFF,
            IconKind::Script => 0x00FF_B020,
            IconKind::Animator => 0x00E0_7BFF,
            IconKind::Listener => 0x009A_8CFF,
            IconKind::Dialogue => 0x00A8_D8FF,
            IconKind::Trigger => 0x00FF_8A8A,
            IconKind::Mask => 0x009B_6DFF,
            IconKind::Sky => 0x004F_A8FF,
            IconKind::Water => 0x002C_8F86,
            IconKind::ProcMesh => 0x00A9_825A,
        }
    }
}

/// 叠加角标（不改变主图标）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconOverlay {
    /// 带脚本组件（视口右上角实心点）。
    Script,
    /// 有 Mesh 组件但资产没解析出来（视口图标变告警色）。
    Missing,
}

impl IconOverlay {
    pub const fn as_str(self) -> &'static str {
        match self {
            IconOverlay::Script => "Script",
            IconOverlay::Missing => "Missing",
        }
    }
}

/// 实体主图标：**任意实体都有结果**。
pub fn main_icon(e: &Entity) -> IconKind {
    if !e.clouds.is_empty() {
        IconKind::Cloud
    } else if !e.procedural_meshes.is_empty() {
        IconKind::ProcMesh
    } else if !e.waters.is_empty() {
        IconKind::Water
    } else if !e.terrains.is_empty() {
        IconKind::Terrain
    } else if !e.cameras.is_empty() {
        IconKind::Camera
    } else if !e.lights.is_empty() {
        IconKind::Light
    } else if !e.skies.is_empty() {
        IconKind::Sky
    } else if e.mesh.is_some() {
        IconKind::Mesh
    } else if !e.sprites.is_empty()
        || !e.tilemaps.is_empty()
        || matches!(e.kind, EntityKind::Sprite)
    {
        IconKind::Sprite
    } else if !e.uis.is_empty() {
        IconKind::Ui
    } else if matches!(e.kind, EntityKind::Trigger) {
        IconKind::Trigger
    } else if !e.colliders.is_empty() || e.collider || !e.colliders2d.is_empty() {
        IconKind::Collider
    } else if !e.rigidbodies.is_empty() || e.physics.is_some() || !e.bodies2d.is_empty() {
        IconKind::Rigidbody
    } else if !e.audios.is_empty() {
        IconKind::Audio
    } else if !e.particles.is_empty() {
        IconKind::Particle
    } else if !e.animators.is_empty()
        || !e.animations.is_empty()
        || !e.sprite_anims.is_empty()
        || !e.animators2d.is_empty()
    {
        IconKind::Animator
    } else if e.listener.is_some() {
        IconKind::Listener
    } else if e.dialogue.is_some() || matches!(e.kind, EntityKind::Dialogue) {
        IconKind::Dialogue
    } else {
        IconKind::Empty
    }
}

/// 实体拥有的全部组件徽标（顺序固定 = 注册表顺序，**覆盖全部 ComponentKind**）。
///
/// 老 `.scene` 用 `kind` 声明类型但没组件数据时，按 `kind` 补一个徽标，
/// 保证「节点有类型声明就一定能看出是什么」。
pub fn component_icons(e: &Entity) -> Vec<IconKind> {
    let mut out = Vec::new();
    let mut push = |k: IconKind| {
        if !out.contains(&k) {
            out.push(k);
        }
    };
    if e.mesh.is_some() {
        push(IconKind::Mesh);
    }
    if !e.cameras.is_empty() {
        push(IconKind::Camera);
    }
    if !e.lights.is_empty() {
        push(IconKind::Light);
    }
    if !e.scripts.is_empty() {
        push(IconKind::Script);
    }
    if !e.uis.is_empty() {
        push(IconKind::Ui);
    }
    if !e.colliders.is_empty() || e.collider || !e.colliders2d.is_empty() {
        push(IconKind::Collider);
    }
    if !e.audios.is_empty() {
        push(IconKind::Audio);
    }
    if !e.terrains.is_empty() {
        push(IconKind::Terrain);
    }
    if !e.particles.is_empty() {
        push(IconKind::Particle);
    }
    if !e.rigidbodies.is_empty() || e.physics.is_some() || !e.bodies2d.is_empty() {
        push(IconKind::Rigidbody);
    }
    if !e.clouds.is_empty() {
        push(IconKind::Cloud);
    }
    if !e.procedural_meshes.is_empty() {
        push(IconKind::ProcMesh);
    }
    if !e.waters.is_empty() {
        push(IconKind::Water);
    }
    if !e.skies.is_empty() {
        push(IconKind::Sky);
    }
    if e.listener.is_some() {
        push(IconKind::Listener);
    }
    if !e.animators.is_empty() || !e.animations.is_empty() {
        push(IconKind::Animator);
    }
    if !e.sprites.is_empty() || !e.tilemaps.is_empty() {
        push(IconKind::Sprite);
    }
    if !e.sprite_anims.is_empty() || !e.animators2d.is_empty() {
        push(IconKind::Animator);
    }
    if !e.masks2d.is_empty() {
        push(IconKind::Mask);
    }
    if e.dialogue.is_some() {
        push(IconKind::Dialogue);
    }
    // 旧式 `.scene`：`kind` 声明但无组件数据。
    match e.kind {
        EntityKind::Mesh => push(IconKind::Mesh),
        EntityKind::Camera => push(IconKind::Camera),
        EntityKind::Light => push(IconKind::Light),
        EntityKind::Sprite => push(IconKind::Sprite),
        EntityKind::Trigger => push(IconKind::Trigger),
        EntityKind::Dialogue => push(IconKind::Dialogue),
        _ => {}
    }
    out
}

/// 叠加角标：脚本 + 缺资源（`missing` 由渲染器本帧的回执传入）。
pub fn overlays(e: &Entity, missing: bool) -> Vec<IconOverlay> {
    let mut out = Vec::new();
    if !e.scripts.is_empty() {
        out.push(IconOverlay::Script);
    }
    if missing {
        out.push(IconOverlay::Missing);
    }
    out
}

/// 行图标色（场景树圆点 / 视口图标共用，0xRRGGBB）。
pub fn color_of(k: IconKind) -> u32 {
    k.color()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{add_default, ComponentKind};
    use crate::entity::EntityWorld;

    fn entity_with(kinds: &[ComponentKind]) -> Entity {
        let mut w = EntityWorld::new("t");
        let id = w.insert("e", "E", EntityKind::Group);
        let e = w.get_mut(id).unwrap();
        for k in kinds {
            let _ = add_default(e, *k);
        }
        e.clone()
    }

    #[test]
    fn every_entity_has_a_main_icon() {
        let e = entity_with(&[]);
        assert_eq!(main_icon(&e), IconKind::Empty, "空对象也必须有图标");
    }

    #[test]
    fn light_and_every_component_kind_have_icons() {
        // 18 种 ComponentKind 逐个挂上，必须都能推出图标，不允许「无图标」。
        for k in crate::component::KIND_ORDER {
            let e = entity_with(&[*k]);
            let main = main_icon(&e);
            let badges = component_icons(&e);
            if *k == ComponentKind::Transform {
                assert_eq!(main, IconKind::Empty);
                assert!(badges.is_empty());
                continue;
            }
            assert!(
                !badges.is_empty(),
                "组件 {:?} 必须在树里有徽标，实际空",
                k
            );
            assert!(
                IconKind::ALL.contains(&main),
                "组件 {:?} 的主图标必须来自注册表",
                k
            );
        }
    }

    #[test]
    fn light_beats_empty_and_keeps_badge() {
        let e = entity_with(&[ComponentKind::Light]);
        assert_eq!(main_icon(&e), IconKind::Light, "灯光必须是灯图标，不能退化成空");
        assert_eq!(component_icons(&e), vec![IconKind::Light]);
        assert_eq!(IconKind::Light.badge(), "L");
    }

    #[test]
    fn script_is_overlay_not_main_icon() {
        let e = entity_with(&[ComponentKind::Script]);
        assert_eq!(main_icon(&e), IconKind::Empty);
        assert_eq!(overlays(&e, false), vec![IconOverlay::Script]);
    }

    #[test]
    fn badge_letters_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for k in IconKind::ALL {
            let b = k.badge();
            if b.is_empty() {
                continue;
            }
            assert!(seen.insert(b), "徽标字面重复：{}", b);
        }
    }
}
