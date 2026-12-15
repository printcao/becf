//! 场景特效组件（P0-FX）：Sky / Water / ProceduralMesh。
//!
//! 数据层契约（与 `TerrainComp`/`VolumeCloudComp` 同一套口径）：
//! * 结构体字段即 `.bscene` 字段，字段名稳定、禁止改名；
//! * [`SkyComp::FIELDS`] 等是 Inspector / 无头 `set_component` / `.bscene`
//!   序列化共用的 schema（注册进 `component.rs` 的 `REGISTRY`）；
//! * [`SkyComp::get`] / [`SkyComp::set`] 按字段名读写，`set` 内做组件级
//!   夹紧（schema 的 min/max 只对 F32 生效，I32 的 `wave_count` 在这里夹）。
//!
//! 渲染接线（GPU 天空/水面/程序化网格）由渲染线负责，本模块只保证
//! 「可挂载、可调、可存盘、可开关」，不包含任何平台相关代码。

use crate::component::{fld, fld_r, FieldDef, FieldType, FieldValue, FieldValueRef};

// ─────────────────────────────────────────────────────────────────────────────
// Sky：三段渐变天空 + 太阳盘 + 日晕
// ─────────────────────────────────────────────────────────────────────────────

/// 天空组件（WebGL 基准 `previewr.html` 原值）。
///
/// 颜色为 sRGB 归一化浮点（`0xRRGGBB` 直接 /255，保留三位小数）；
/// `sun_disc` 是 `pow(sd, sun_disc) * 1.1` 的指数，`sun_glow` 是
/// `pow(sd, sun_glow) * 0.30` 的指数。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkyComp {
    pub enabled: bool,
    /// 顶部渐变颜色（0x2f6fd0）。
    pub top: [f32; 3],
    /// 地平线渐变颜色（0xd9e9fb）。
    pub horizon: [f32; 3],
    /// 近地平线雾霭颜色（0xf3ddbe）。
    pub haze: [f32; 3],
    /// 太阳盘指数（`pow(sd, 110) * 1.1`）。
    pub sun_disc: f32,
    /// 日晕指数（`pow(sd, 9) * 0.30`）。
    pub sun_glow: f32,
    /// 天空整体强度。
    pub intensity: f32,
}

impl Default for SkyComp {
    fn default() -> Self {
        Self {
            enabled: true,
            top: [0.184, 0.435, 0.816],
            horizon: [0.851, 0.914, 0.984],
            haze: [0.953, 0.867, 0.745],
            sun_disc: 110.0,
            sun_glow: 9.0,
            intensity: 1.0,
        }
    }
}

pub const SKY_FIELDS: &[FieldDef] = &[
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
    fld(
        "top",
        "顶部颜色",
        FieldType::Vec3,
        FieldValueRef::Vec3([0.184, 0.435, 0.816]),
    ),
    fld(
        "horizon",
        "地平线颜色",
        FieldType::Vec3,
        FieldValueRef::Vec3([0.851, 0.914, 0.984]),
    ),
    fld(
        "haze",
        "雾霭颜色",
        FieldType::Vec3,
        FieldValueRef::Vec3([0.953, 0.867, 0.745]),
    ),
    fld_r(
        "sun_disc",
        "太阳盘指数",
        FieldType::F32,
        FieldValueRef::F32(110.0),
        1.0,
        1000.0,
        1.0,
    ),
    fld_r(
        "sun_glow",
        "日晕指数",
        FieldType::F32,
        FieldValueRef::F32(9.0),
        0.0,
        100.0,
        0.1,
    ),
    fld_r(
        "intensity",
        "强度",
        FieldType::F32,
        FieldValueRef::F32(1.0),
        0.0,
        10.0,
        0.05,
    ),
];

impl SkyComp {
    pub const FIELDS: &'static [FieldDef] = SKY_FIELDS;

    /// 按字段名读值；未知字段返回 `None`。
    pub fn get(&self, field: &str) -> Option<FieldValue> {
        Some(match field {
            "enabled" => FieldValue::Bool(self.enabled),
            "top" => FieldValue::Vec3(self.top),
            "horizon" => FieldValue::Vec3(self.horizon),
            "haze" => FieldValue::Vec3(self.haze),
            "sun_disc" => FieldValue::F32(self.sun_disc),
            "sun_glow" => FieldValue::F32(self.sun_glow),
            "intensity" => FieldValue::F32(self.intensity),
            _ => return None,
        })
    }

    /// 按字段名写值（类型由 schema 预先校验；这里只做组件级夹紧）。
    pub fn set(&mut self, field: &str, value: FieldValue) -> Result<(), String> {
        match (field, value) {
            ("enabled", FieldValue::Bool(x)) => self.enabled = x,
            ("top", FieldValue::Vec3(x)) => self.top = x,
            ("horizon", FieldValue::Vec3(x)) => self.horizon = x,
            ("haze", FieldValue::Vec3(x)) => self.haze = x,
            ("sun_disc", FieldValue::F32(x)) => self.sun_disc = x,
            ("sun_glow", FieldValue::F32(x)) => self.sun_glow = x,
            ("intensity", FieldValue::F32(x)) => self.intensity = x,
            (name, v) => {
                return Err(format!("Sky 字段「{name}」类型不符：{v:?}"));
            }
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Water：5 组解析波 + Fresnel/反射/泡沫/吸收/焦散
// ─────────────────────────────────────────────────────────────────────────────

/// 水面组件（WebGL 基准 `previewr.html` 原值）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterComp {
    pub enabled: bool,
    /// 水面高度 y。
    pub level: f32,
    /// 深水颜色（0x083247）。
    pub deep: [f32; 3],
    /// 浅水颜色（0x2c8f86）。
    pub shallow: [f32; 3],
    /// 水体吸收强度（clarity）。
    pub clarity: f32,
    /// 泡沫阈值/强度倍率（1.0 = 基准）。
    pub foam: f32,
    /// 是否反射。
    pub reflect: bool,
    /// 水面粗糙度。
    pub roughness: f32,
    /// 解析波组数（1..=5）。
    pub wave_count: i32,
    /// 焦散强度。
    pub caustic: f32,
    /// 沙地 uv 缩放。
    pub caustic_scale: f32,
    /// 焦散时间倍率。
    pub caustic_speed: f32,
    /// 轨道相机偏航（弧度）。
    pub orbit_yaw: f32,
    /// 轨道相机俯仰（弧度）。
    pub orbit_pitch: f32,
    /// 轨道相机距离。
    pub orbit_distance: f32,
}

impl Default for WaterComp {
    fn default() -> Self {
        Self {
            enabled: true,
            level: 0.0,
            deep: [0.031, 0.196, 0.278],
            shallow: [0.173, 0.561, 0.525],
            clarity: 1.0,
            foam: 1.0,
            reflect: true,
            roughness: 0.08,
            wave_count: 5,
            caustic: 1.0,
            caustic_scale: 0.30,
            caustic_speed: 0.85,
            orbit_yaw: 0.2,
            orbit_pitch: 0.14,
            orbit_distance: 60.0,
        }
    }
}

pub const WATER_FIELDS: &[FieldDef] = &[
    fld("enabled", "启用", FieldType::Bool, FieldValueRef::Bool(true)),
    fld_r(
        "level",
        "水面高度",
        FieldType::F32,
        FieldValueRef::F32(0.0),
        -1000.0,
        1000.0,
        0.5,
    ),
    fld(
        "deep",
        "深水颜色",
        FieldType::Vec3,
        FieldValueRef::Vec3([0.031, 0.196, 0.278]),
    ),
    fld(
        "shallow",
        "浅水颜色",
        FieldType::Vec3,
        FieldValueRef::Vec3([0.173, 0.561, 0.525]),
    ),
    fld_r(
        "clarity",
        "水体透明度",
        FieldType::F32,
        FieldValueRef::F32(1.0),
        0.0,
        10.0,
        0.05,
    ),
    fld_r(
        "foam",
        "泡沫倍率",
        FieldType::F32,
        FieldValueRef::F32(1.0),
        0.0,
        10.0,
        0.05,
    ),
    fld("reflect", "反射", FieldType::Bool, FieldValueRef::Bool(true)),
    fld_r(
        "roughness",
        "粗糙度",
        FieldType::F32,
        FieldValueRef::F32(0.08),
        0.0,
        1.0,
        0.01,
    ),
    fld_r(
        "wave_count",
        "波组数(1-5)",
        FieldType::I32,
        FieldValueRef::I32(5),
        1.0,
        5.0,
        1.0,
    ),
    fld_r(
        "caustic",
        "焦散强度",
        FieldType::F32,
        FieldValueRef::F32(1.0),
        0.0,
        10.0,
        0.05,
    ),
    fld_r(
        "caustic_scale",
        "焦散UV缩放",
        FieldType::F32,
        FieldValueRef::F32(0.30),
        0.0,
        10.0,
        0.01,
    ),
    fld_r(
        "caustic_speed",
        "焦散速度",
        FieldType::F32,
        FieldValueRef::F32(0.85),
        0.0,
        10.0,
        0.05,
    ),
    fld_r(
        "orbit_yaw",
        "轨道偏航",
        FieldType::F32,
        FieldValueRef::F32(0.2),
        -100.0,
        100.0,
        0.05,
    ),
    fld_r(
        "orbit_pitch",
        "轨道俯仰",
        FieldType::F32,
        FieldValueRef::F32(0.14),
        -100.0,
        100.0,
        0.05,
    ),
    fld_r(
        "orbit_distance",
        "轨道距离",
        FieldType::F32,
        FieldValueRef::F32(60.0),
        0.0,
        1000.0,
        1.0,
    ),
];

impl WaterComp {
    pub const FIELDS: &'static [FieldDef] = WATER_FIELDS;

    pub fn get(&self, field: &str) -> Option<FieldValue> {
        Some(match field {
            "enabled" => FieldValue::Bool(self.enabled),
            "level" => FieldValue::F32(self.level),
            "deep" => FieldValue::Vec3(self.deep),
            "shallow" => FieldValue::Vec3(self.shallow),
            "clarity" => FieldValue::F32(self.clarity),
            "foam" => FieldValue::F32(self.foam),
            "reflect" => FieldValue::Bool(self.reflect),
            "roughness" => FieldValue::F32(self.roughness),
            "wave_count" => FieldValue::I32(self.wave_count),
            "caustic" => FieldValue::F32(self.caustic),
            "caustic_scale" => FieldValue::F32(self.caustic_scale),
            "caustic_speed" => FieldValue::F32(self.caustic_speed),
            "orbit_yaw" => FieldValue::F32(self.orbit_yaw),
            "orbit_pitch" => FieldValue::F32(self.orbit_pitch),
            "orbit_distance" => FieldValue::F32(self.orbit_distance),
            _ => return None,
        })
    }

    pub fn set(&mut self, field: &str, value: FieldValue) -> Result<(), String> {
        match (field, value) {
            ("enabled", FieldValue::Bool(x)) => self.enabled = x,
            ("level", FieldValue::F32(x)) => self.level = x,
            ("deep", FieldValue::Vec3(x)) => self.deep = x,
            ("shallow", FieldValue::Vec3(x)) => self.shallow = x,
            ("clarity", FieldValue::F32(x)) => self.clarity = x,
            ("foam", FieldValue::F32(x)) => self.foam = x,
            ("reflect", FieldValue::Bool(x)) => self.reflect = x,
            ("roughness", FieldValue::F32(x)) => self.roughness = x,
            // I32 不经过 schema 的 f32 夹紧（sanitize 只夹 F32），组件内显式夹到 1..=5。
            ("wave_count", FieldValue::I32(x)) => self.wave_count = x.clamp(1, 5),
            ("caustic", FieldValue::F32(x)) => self.caustic = x,
            ("caustic_scale", FieldValue::F32(x)) => self.caustic_scale = x,
            ("caustic_speed", FieldValue::F32(x)) => self.caustic_speed = x,
            ("orbit_yaw", FieldValue::F32(x)) => self.orbit_yaw = x,
            ("orbit_pitch", FieldValue::F32(x)) => self.orbit_pitch = x,
            ("orbit_distance", FieldValue::F32(x)) => self.orbit_distance = x,
            (name, v) => {
                return Err(format!("Water 字段「{name}」类型不符：{v:?}"));
            }
        }
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ProceduralMesh：icosphere 岩石 / 程序化棕榈
// ─────────────────────────────────────────────────────────────────────────────

/// 程序化网格预设名（顺序 = 下标，禁止调序）。
pub const PROC_MESH_PRESETS: &[&str] = &["rock", "palm"];

/// 程序化网格组件（WebGL 基准 `previewr.html` 原值）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProceduralMeshComp {
    /// 0 = rock，1 = palm。
    pub preset: i32,
    /// icosphere 细分（0..=8）。
    pub subdiv: i32,
    /// 噪声形变量。
    pub deform: f32,
    /// 形状种子。
    pub seed: i32,
    /// 实例数。
    pub count: i32,
    /// 整体缩放。
    pub scale: f32,
}

impl Default for ProceduralMeshComp {
    fn default() -> Self {
        Self {
            preset: 0,
            subdiv: 2,
            deform: 1.0,
            seed: 0,
            count: 1,
            scale: 1.0,
        }
    }
}

pub const PROC_MESH_FIELDS: &[FieldDef] = &[
    fld(
        "preset",
        "预设",
        FieldType::Choice(PROC_MESH_PRESETS),
        FieldValueRef::Choice(0),
    ),
    fld_r(
        "subdiv",
        "细分",
        FieldType::I32,
        FieldValueRef::I32(2),
        0.0,
        8.0,
        1.0,
    ),
    fld_r(
        "deform",
        "噪声形变",
        FieldType::F32,
        FieldValueRef::F32(1.0),
        0.0,
        10.0,
        0.05,
    ),
    fld("seed", "种子", FieldType::I32, FieldValueRef::I32(0)),
    fld_r(
        "count",
        "实例数",
        FieldType::I32,
        FieldValueRef::I32(1),
        1.0,
        1000.0,
        1.0,
    ),
    fld_r(
        "scale",
        "缩放",
        FieldType::F32,
        FieldValueRef::F32(1.0),
        0.001,
        100.0,
        0.05,
    ),
];

impl ProceduralMeshComp {
    pub const FIELDS: &'static [FieldDef] = PROC_MESH_FIELDS;

    pub fn get(&self, field: &str) -> Option<FieldValue> {
        Some(match field {
            "preset" => FieldValue::Choice(self.preset as u8),
            "subdiv" => FieldValue::I32(self.subdiv),
            "deform" => FieldValue::F32(self.deform),
            "seed" => FieldValue::I32(self.seed),
            "count" => FieldValue::I32(self.count),
            "scale" => FieldValue::F32(self.scale),
            _ => return None,
        })
    }

    pub fn set(&mut self, field: &str, value: FieldValue) -> Result<(), String> {
        match (field, value) {
            ("preset", FieldValue::Choice(i)) => {
                if (i as usize) < PROC_MESH_PRESETS.len() {
                    self.preset = i as i32;
                } else {
                    return Err(format!("ProceduralMesh preset 下标 {i} 越界"));
                }
            }
            ("subdiv", FieldValue::I32(x)) => self.subdiv = x.clamp(0, 8),
            ("deform", FieldValue::F32(x)) => self.deform = x,
            ("seed", FieldValue::I32(x)) => self.seed = x,
            ("count", FieldValue::I32(x)) => self.count = x.clamp(1, 1000),
            ("scale", FieldValue::F32(x)) => self.scale = x,
            (name, v) => {
                return Err(format!("ProceduralMesh 字段「{name}」类型不符：{v:?}"));
            }
        }
        Ok(())
    }

    /// 预设名（`rock`/`palm`），供摘要/渲染侧使用。
    pub fn preset_name(&self) -> &'static str {
        PROC_MESH_PRESETS
            .get(self.preset as usize)
            .copied()
            .unwrap_or("rock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{add_default, get_field, set_field, ComponentKind, FieldValue};
    use crate::entity::{EntityKind, EntityWorld};

    fn world_with_entity() -> (EntityWorld, crate::entity::EntityId) {
        let mut w = EntityWorld::new("fx");
        let id = w.insert("fx", "Fx", EntityKind::Group);
        (w, id)
    }

    /// 每个字段取一个合法的非默认/可往返值（Choice 取下标 1，数值在范围内）。
    fn sample_value(def: &FieldDef, idx: usize) -> FieldValue {
        match def.ty {
            FieldType::F32 => {
                // 用一个落在有限 [min,max] 内的值；无界/零跨度时退回默认。
                let span = def.max - def.min;
                if def.min.is_finite() && def.max.is_finite() && span > 1e-9 {
                    FieldValue::F32(def.min + span * 0.37)
                } else {
                    def.default_value()
                }
            }
            FieldType::I32 => {
                if def.min.is_finite() && def.max.is_finite() {
                    let span = (def.max - def.min) as i32;
                    if span > 0 {
                        FieldValue::I32((def.min + span as f32 * 0.41) as i32)
                    } else {
                        def.default_value()
                    }
                } else {
                    def.default_value()
                }
            }
            FieldType::U32 => def.default_value(),
            FieldType::Bool => FieldValue::Bool(!matches!(def.default, FieldValueRef::Bool(true))),
            FieldType::Color => FieldValue::Color(0x123456),
            FieldType::Vec3 => FieldValue::Vec3([0.11, 0.22, 0.33]),
            FieldType::Vec2 => FieldValue::Vec2([0.44, 0.55]),
            FieldType::Text => FieldValue::Text(format!("v{idx}")),
            FieldType::Choice(names) => {
                // 选一个与默认不同的合法下标；只有一项时用 0。
                let d = match def.default {
                    FieldValueRef::Choice(i) => i,
                    _ => 0,
                };
                let pick = if names.len() > 1 && d == 0 { 1 } else { 0 };
                FieldValue::Choice(pick)
            }
        }
    }

    #[test]
    fn sky_defaults_match_previewr() {
        let s = SkyComp::default();
        assert!(s.enabled);
        assert_eq!(s.top, [0.184, 0.435, 0.816]);
        assert_eq!(s.horizon, [0.851, 0.914, 0.984]);
        assert_eq!(s.haze, [0.953, 0.867, 0.745]);
        assert_eq!(s.sun_disc, 110.0);
        assert_eq!(s.sun_glow, 9.0);
        assert_eq!(s.intensity, 1.0);
        // FIELDS 与结构体字段一一对应（顺序即契约）。
        assert_eq!(
            SKY_FIELDS.iter().map(|f| f.name).collect::<Vec<_>>(),
            vec![
                "enabled",
                "top",
                "horizon",
                "haze",
                "sun_disc",
                "sun_glow",
                "intensity"
            ]
        );
    }

    #[test]
    fn water_defaults_match_previewr() {
        let w = WaterComp::default();
        assert!(w.enabled);
        assert_eq!(w.level, 0.0);
        assert_eq!(w.deep, [0.031, 0.196, 0.278]);
        assert_eq!(w.shallow, [0.173, 0.561, 0.525]);
        assert_eq!(w.clarity, 1.0);
        assert_eq!(w.foam, 1.0);
        assert!(w.reflect);
        assert_eq!(w.roughness, 0.08);
        assert_eq!(w.wave_count, 5);
        assert_eq!(w.caustic, 1.0);
        assert_eq!(w.caustic_scale, 0.30);
        assert_eq!(w.caustic_speed, 0.85);
        assert_eq!(w.orbit_yaw, 0.2);
        assert_eq!(w.orbit_pitch, 0.14);
        assert_eq!(w.orbit_distance, 60.0);
        assert_eq!(
            WATER_FIELDS.iter().map(|f| f.name).collect::<Vec<_>>(),
            vec![
                "enabled",
                "level",
                "deep",
                "shallow",
                "clarity",
                "foam",
                "reflect",
                "roughness",
                "wave_count",
                "caustic",
                "caustic_scale",
                "caustic_speed",
                "orbit_yaw",
                "orbit_pitch",
                "orbit_distance"
            ]
        );
    }

    #[test]
    fn procedural_mesh_defaults_match_previewr() {
        let p = ProceduralMeshComp::default();
        assert_eq!(p.preset, 0);
        assert_eq!(p.subdiv, 2);
        assert_eq!(p.deform, 1.0);
        assert_eq!(p.seed, 0);
        assert_eq!(p.count, 1);
        assert_eq!(p.scale, 1.0);
        assert_eq!(p.preset_name(), "rock");
        assert_eq!(
            PROC_MESH_FIELDS.iter().map(|f| f.name).collect::<Vec<_>>(),
            vec!["preset", "subdiv", "deform", "seed", "count", "scale"]
        );
    }

    #[test]
    fn every_field_set_then_get_roundtrips() {
        for (kind, add) in [
            (ComponentKind::Sky, ComponentKind::Sky),
            (ComponentKind::Water, ComponentKind::Water),
            (ComponentKind::ProceduralMesh, ComponentKind::ProceduralMesh),
        ] {
            let (mut w, id) = world_with_entity();
            let e = w.get_mut(id).unwrap();
            let idx = add_default(e, add).unwrap();
            let fields = crate::component::schema(kind).fields;
            for (i, def) in fields.iter().enumerate() {
                let v = sample_value(def, i);
                set_field(e, kind, idx, def.name, v.clone())
                    .unwrap_or_else(|err| panic!("{kind:?}.{} set 失败: {err}", def.name));
                let got = get_field(e, kind, idx, def.name)
                    .unwrap_or_else(|| panic!("{kind:?}.{} get 为 None", def.name));
                assert_eq!(got, v, "{kind:?}.{} set/get 不一致", def.name);
            }
        }
    }

    #[test]
    fn wave_count_out_of_range_is_clamped() {
        let mut w = WaterComp::default();
        w.set("wave_count", FieldValue::I32(9)).unwrap();
        assert_eq!(w.wave_count, 5, "wave_count=9 应夹到 5");
        w.set("wave_count", FieldValue::I32(0)).unwrap();
        assert_eq!(w.wave_count, 1, "wave_count=0 应夹到 1");
        // 越界类型错误不改值。
        let before = w.wave_count;
        assert!(w.set("wave_count", FieldValue::F32(3.0)).is_err());
        assert_eq!(w.wave_count, before);
    }

    #[test]
    fn procedural_int_bounds_are_clamped() {
        let mut p = ProceduralMeshComp::default();
        p.set("subdiv", FieldValue::I32(99)).unwrap();
        assert_eq!(p.subdiv, 8);
        p.set("count", FieldValue::I32(0)).unwrap();
        assert_eq!(p.count, 1);
        assert!(p.set("preset", FieldValue::Choice(9)).is_err());
    }

    /// 建实体挂三个组件（再挂一个 Light 验证新增阴影字段），
    /// 序列化成 `.bscene` 文本 → 反序列化 → 逐字段全等。
    #[test]
    fn three_components_roundtrip_through_bscene_text() {
        use crate::scene_io::{load_world_from_text, save_world_to_path};

        let (mut w, id) = world_with_entity();
        {
            let e = w.get_mut(id).unwrap();
            let sky = add_default(e, ComponentKind::Sky).unwrap();
            let water = add_default(e, ComponentKind::Water).unwrap();
            let mesh = add_default(e, ComponentKind::ProceduralMesh).unwrap();
            let light = add_default(e, ComponentKind::Light).unwrap();

            // 全部改成非默认值，确保每个字段都写进文本。
            set_field(e, ComponentKind::Sky, sky, "enabled", FieldValue::Bool(false)).unwrap();
            set_field(
                e,
                ComponentKind::Sky,
                sky,
                "top",
                FieldValue::Vec3([0.1, 0.2, 0.3]),
            )
            .unwrap();
            set_field(
                e,
                ComponentKind::Sky,
                sky,
                "horizon",
                FieldValue::Vec3([0.4, 0.5, 0.6]),
            )
            .unwrap();
            set_field(
                e,
                ComponentKind::Sky,
                sky,
                "haze",
                FieldValue::Vec3([0.7, 0.8, 0.9]),
            )
            .unwrap();
            set_field(e, ComponentKind::Sky, sky, "sun_disc", FieldValue::F32(88.0)).unwrap();
            set_field(e, ComponentKind::Sky, sky, "sun_glow", FieldValue::F32(4.5)).unwrap();
            set_field(e, ComponentKind::Sky, sky, "intensity", FieldValue::F32(1.25)).unwrap();

            set_field(e, ComponentKind::Water, water, "level", FieldValue::F32(-1.5)).unwrap();
            set_field(
                e,
                ComponentKind::Water,
                water,
                "deep",
                FieldValue::Vec3([0.01, 0.02, 0.03]),
            )
            .unwrap();
            set_field(
                e,
                ComponentKind::Water,
                water,
                "shallow",
                FieldValue::Vec3([0.1, 0.2, 0.3]),
            )
            .unwrap();
            set_field(e, ComponentKind::Water, water, "clarity", FieldValue::F32(2.0)).unwrap();
            set_field(e, ComponentKind::Water, water, "foam", FieldValue::F32(0.5)).unwrap();
            set_field(e, ComponentKind::Water, water, "reflect", FieldValue::Bool(false)).unwrap();
            set_field(e, ComponentKind::Water, water, "roughness", FieldValue::F32(0.2)).unwrap();
            set_field(e, ComponentKind::Water, water, "wave_count", FieldValue::I32(3)).unwrap();
            set_field(e, ComponentKind::Water, water, "caustic", FieldValue::F32(0.7)).unwrap();
            set_field(
                e,
                ComponentKind::Water,
                water,
                "caustic_scale",
                FieldValue::F32(0.42),
            )
            .unwrap();
            set_field(
                e,
                ComponentKind::Water,
                water,
                "caustic_speed",
                FieldValue::F32(1.1),
            )
            .unwrap();
            set_field(e, ComponentKind::Water, water, "orbit_yaw", FieldValue::F32(0.7)).unwrap();
            set_field(e, ComponentKind::Water, water, "orbit_pitch", FieldValue::F32(0.3)).unwrap();
            set_field(
                e,
                ComponentKind::Water,
                water,
                "orbit_distance",
                FieldValue::F32(42.0),
            )
            .unwrap();

            set_field(
                e,
                ComponentKind::ProceduralMesh,
                mesh,
                "preset",
                FieldValue::Choice(1),
            )
            .unwrap();
            set_field(e, ComponentKind::ProceduralMesh, mesh, "subdiv", FieldValue::I32(3)).unwrap();
            set_field(e, ComponentKind::ProceduralMesh, mesh, "deform", FieldValue::F32(1.7)).unwrap();
            set_field(e, ComponentKind::ProceduralMesh, mesh, "seed", FieldValue::I32(42)).unwrap();
            set_field(e, ComponentKind::ProceduralMesh, mesh, "count", FieldValue::I32(7)).unwrap();
            set_field(e, ComponentKind::ProceduralMesh, mesh, "scale", FieldValue::F32(2.25)).unwrap();

            // Light 新增阴影字段。
            set_field(
                e,
                ComponentKind::Light,
                light,
                "shadow_size",
                FieldValue::Choice(2),
            )
            .unwrap();
            set_field(e, ComponentKind::Light, light, "shadow_pcf", FieldValue::I32(5)).unwrap();
            set_field(e, ComponentKind::Light, light, "depth_bias", FieldValue::F32(0.002)).unwrap();
            set_field(e, ComponentKind::Light, light, "slope_bias", FieldValue::F32(2.0)).unwrap();
            set_field(
                e,
                ComponentKind::Light,
                light,
                "shadow_cascades",
                FieldValue::I32(3),
            )
            .unwrap();
        }

        // 先落盘成真实 .bscene 文件，再读回（走与编辑器 Ctrl+S 完全相同的路径）。
        let path = std::env::temp_dir().join(format!(
            "becf_fx_roundtrip_{}_{}.bscene",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        save_world_to_path(&w, &path).expect("保存 .bscene 应成功");
        let text = std::fs::read_to_string(&path).unwrap();
        let back = load_world_from_text(&text, "roundtrip").expect("读回 .bscene 应成功");
        let _ = std::fs::remove_file(&path);

        assert_eq!(back.entities.len(), 1);
        let b = &back.entities[0];
        assert_eq!(b.skies.len(), 1);
        assert_eq!(b.waters.len(), 1);
        assert_eq!(b.procedural_meshes.len(), 1);
        assert_eq!(b.lights.len(), 1);

        // 与原实体逐字段比对（结构体 PartialEq 覆盖全部字段）。
        let orig = &w.entities[0];
        assert_eq!(b.skies[0], orig.skies[0], "Sky 往返不等");
        assert_eq!(b.waters[0], orig.waters[0], "Water 往返不等");
        assert_eq!(
            b.procedural_meshes[0],
            orig.procedural_meshes[0],
            "ProceduralMesh 往返不等"
        );
        assert_eq!(b.lights[0], orig.lights[0], "Light 阴影字段往返不等");

        // 文本里必须出现三类组件行与关键字段（稳定可读格式）。
        assert!(text.contains("component 0 Sky"), "缺少 Sky 行:\n{text}");
        assert!(text.contains("component 0 Water"), "缺少 Water 行:\n{text}");
        assert!(
            text.contains("component 0 ProceduralMesh"),
            "缺少 ProceduralMesh 行:\n{text}"
        );
        assert!(text.contains("wave_count 3"), "wave_count 应写盘:\n{text}");
        assert!(text.contains("preset palm"), "preset=palm 应写盘:\n{text}");
        assert!(text.contains("shadow_size 4096"), "shadow_size 应写盘:\n{text}");
    }
}
