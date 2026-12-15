//! # Unity 风格粒子系统（ParticleSystem 数据 + CPU 模拟）
//!
//! 口径（与 Unity 2022 LTS 的模块划分对齐，模块名不带 `Module` 后缀）：
//!
//! | 模块 | 本文件类型 | 字段前缀 |
//! |---|---|---|
//! | Main | [`MainModule`] | `main.` |
//! | Emission | [`EmissionModule`] | `emission.` |
//! | Shape | [`ShapeModule`] | `shape.` |
//! | Velocity over Lifetime | [`VelocityModule`] | `vel.` |
//! | Color over Lifetime | [`ColorModule`] | `col.` |
//! | Size over Lifetime | [`SizeModule`] | `size.` |
//! | Rotation over Lifetime | [`RotationModule`] | `rot.` |
//! | Noise | [`NoiseModule`] | `noise.` |
//! | Renderer | [`RendererModule`] | `render.` |
//!
//! **模拟在 CPU，渲染在 GPU**（`sim=cpu render=gpu`）：本文件只算每个存活粒子的
//! 位置/尺寸/颜色/旋转，渲染由调用方用 `tri_world_g_alpha` 批量提交 billboard 四边形，
//! 不做任何逐像素 CPU 绘制，也没有 CPU 光栅兜底。
//!
//! 字段一律通过 [`ParticleSystem::field_names`] 暴露成**扁平的点号名字**，
//! 这样 `.bscene` 序列化、Inspector、无头 `component`/`set_component`/`get_component`
//! 全部复用同一张 schema，不需要为粒子另写一套读写。

use crate::component::{FieldType, FieldValue};

/// 质量档（日志/文档用）。CPU 模拟 + GPU 四边形。
pub const QUALITY_TIER: &str = "sim=cpu render=gpu/billboard";

/// 区间（Unity 的 `MinMaxCurve` 常量模式：两常量取随机）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MinMax {
    pub min: f32,
    pub max: f32,
}

impl MinMax {
    pub const fn new(min: f32, max: f32) -> Self {
        MinMax { min, max }
    }
    pub const fn fixed(v: f32) -> Self {
        MinMax { min: v, max: v }
    }
    /// 用归一化随机数 `t∈[0,1)` 取样。
    pub fn sample(&self, t: f32) -> f32 {
        if (self.max - self.min).abs() < 1e-9 {
            self.min
        } else {
            self.min + (self.max - self.min) * t.clamp(0.0, 1.0)
        }
    }
    pub fn mid(&self) -> f32 {
        (self.min + self.max) * 0.5
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimSpace {
    Local,
    World,
}

impl SimSpace {
    pub fn as_str(self) -> &'static str {
        match self {
            SimSpace::Local => "local",
            SimSpace::World => "world",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "local" => Some(SimSpace::Local),
            "world" | "global" => Some(SimSpace::World),
            _ => None,
        }
    }
}

pub const SHAPE_KINDS: &[&str] = &["sphere", "hemisphere", "cone", "box", "circle"];
pub const RENDER_MODES: &[&str] = &["billboard", "stretched_billboard", "mesh"];
pub const SORT_MODES: &[&str] = &["none", "by_distance", "oldest_first"];
pub const COLOR_MODES: &[&str] = &["constant", "fade_out", "fade_in_out", "dim"];
pub const SIZE_MODES: &[&str] = &["constant", "grow", "shrink"];

/// Main 模块。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MainModule {
    pub duration: f32,
    pub looping: bool,
    pub prewarm: bool,
    pub start_delay: MinMax,
    pub start_lifetime: MinMax,
    pub start_speed: MinMax,
    pub start_size: MinMax,
    pub start_color: u32,
    pub gravity: f32,
    pub space: SimSpace,
    pub max_particles: u32,
    pub play_on_awake: bool,
    pub simulation_speed: f32,
}

impl Default for MainModule {
    fn default() -> Self {
        Self {
            duration: 5.0,
            looping: true,
            prewarm: false,
            start_delay: MinMax::fixed(0.0),
            start_lifetime: MinMax::new(0.8, 1.4),
            start_speed: MinMax::new(1.5, 3.0),
            start_size: MinMax::new(0.08, 0.22),
            start_color: 0xFFE0A0,
            gravity: -0.4,
            space: SimSpace::World,
            max_particles: 1000,
            play_on_awake: true,
            simulation_speed: 1.0,
        }
    }
}

/// 一条 burst。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Burst {
    pub time: f32,
    pub count: u32,
}

/// Emission 模块（`burst_count` 条 burst；字段扁平化为 `count0/time0`…）。
#[derive(Clone, Debug, PartialEq)]
pub struct EmissionModule {
    pub rate_over_time: f32,
    pub bursts: Vec<Burst>,
}

impl Default for EmissionModule {
    fn default() -> Self {
        Self {
            rate_over_time: 20.0,
            bursts: vec![Burst { time: 0.0, count: 12 }],
        }
    }
}

/// Shape 模块。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeModule {
    pub kind: u8, // SHAPE_KINDS 下标
    pub radius: f32,
    pub angle: f32,
    pub box_size: [f32; 3],
    pub emit_from_edge: bool,
}

impl Default for ShapeModule {
    fn default() -> Self {
        Self {
            kind: 0,
            radius: 0.35,
            angle: 25.0,
            box_size: [1.0, 1.0, 1.0],
            emit_from_edge: false,
        }
    }
}

/// Velocity over Lifetime。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VelocityModule {
    pub linear: [f32; 3],
    pub linear_rand: [f32; 3],
    pub radial: f32,
    pub speed_modifier: f32,
}

impl Default for VelocityModule {
    fn default() -> Self {
        Self {
            linear: [0.0, 0.0, 0.0],
            linear_rand: [0.0, 0.0, 0.0],
            radial: 0.0,
            speed_modifier: 1.0,
        }
    }
}

/// Color over Lifetime。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorModule {
    pub mode: u8, // COLOR_MODES 下标
}

impl Default for ColorModule {
    fn default() -> Self {
        Self { mode: 1 }
    }
}

/// Size over Lifetime。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SizeModule {
    pub mode: u8, // SIZE_MODES 下标
    pub scale: f32,
}

impl Default for SizeModule {
    fn default() -> Self {
        Self {
            mode: 0,
            scale: 1.0,
        }
    }
}

/// Rotation over Lifetime。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RotationModule {
    pub initial: MinMax,
    pub angular: MinMax,
}

impl Default for RotationModule {
    fn default() -> Self {
        Self {
            initial: MinMax::fixed(0.0),
            angular: MinMax::fixed(0.0),
        }
    }
}

/// Noise（简化为速度扰动，不做 3D Perlin 场）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoiseModule {
    pub strength: f32,
    pub frequency: f32,
    pub scroll: f32,
}

impl Default for NoiseModule {
    fn default() -> Self {
        Self {
            strength: 0.0,
            frequency: 0.5,
            scroll: 0.0,
        }
    }
}

/// Renderer 模块。
#[derive(Clone, Debug, PartialEq)]
pub struct RendererModule {
    pub mode: u8, // RENDER_MODES 下标
    pub material: String,
    pub sort: u8, // SORT_MODES 下标
}

impl Default for RendererModule {
    fn default() -> Self {
        Self {
            mode: 0,
            material: String::new(),
            sort: 0,
        }
    }
}

/// 完整粒子系统数据（可序列化部分，不含运行时粒子）。
#[derive(Clone, Debug, PartialEq, Default)]
pub struct ParticleSystem {
    pub main: MainModule,
    pub emission: EmissionModule,
    pub shape: ShapeModule,
    pub velocity: VelocityModule,
    pub color: ColorModule,
    pub size: SizeModule,
    pub rotation: RotationModule,
    pub noise: NoiseModule,
    pub renderer: RendererModule,
}

/// 单个存活粒子。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Particle {
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub age: f32,
    pub life: f32,
    pub size: f32,
    pub color: u32,
    pub rot: f32,
    pub ang: f32,
}

/// 运行时状态（不进 `.bscene`）。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParticleRuntime {
    pub playing: bool,
    pub time: f32,
    pub emit_acc: f32,
    pub rng: u32,
    pub alive: Vec<Particle>,
    pub bursts_fired: Vec<u32>,
    pub spawned_total: u64,
}

/// 一帧模拟后的统计（日志/证据用）。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SimStats {
    pub alive: usize,
    pub spawned: usize,
    pub playing: bool,
}

impl ParticleSystem {
    /// 扁平字段名（点号分组），顺序稳定，与 [`Self::get`]/[`Self::set`] 一一对应。
    pub fn field_names() -> &'static [&'static str] {
        PARTICLE_FIELD_NAMES
    }

    /// 当前发射器形状名（summary/日志用）。
    pub fn shape_kind_str(&self) -> &'static str {
        SHAPE_KINDS
            .get(self.shape.kind as usize)
            .copied()
            .unwrap_or("sphere")
    }

    /// 按名字取值（schema 驱动：Inspector / 无头 / 序列化共用）。
    pub fn get(&self, name: &str) -> Option<FieldValue> {
        let v = match name {
            "main.duration" => FieldValue::F32(self.main.duration),
            "main.looping" => FieldValue::Bool(self.main.looping),
            "main.prewarm" => FieldValue::Bool(self.main.prewarm),
            "main.start_delay" => FieldValue::Vec2([self.main.start_delay.min, self.main.start_delay.max]),
            "main.start_lifetime" => FieldValue::Vec2([self.main.start_lifetime.min, self.main.start_lifetime.max]),
            "main.start_speed" => FieldValue::Vec2([self.main.start_speed.min, self.main.start_speed.max]),
            "main.start_size" => FieldValue::Vec2([self.main.start_size.min, self.main.start_size.max]),
            "main.start_color" => FieldValue::Color(self.main.start_color),
            "main.gravity" => FieldValue::F32(self.main.gravity),
            "main.space" => FieldValue::Choice(if self.main.space == SimSpace::World { 1 } else { 0 }),
            "main.max_particles" => FieldValue::U32(self.main.max_particles),
            "main.play_on_awake" => FieldValue::Bool(self.main.play_on_awake),
            "main.simulation_speed" => FieldValue::F32(self.main.simulation_speed),
            "emission.rate_over_time" => FieldValue::F32(self.emission.rate_over_time),
            "emission.burst_count" => FieldValue::U32(self.emission.bursts.len() as u32),
            "emission.burst_time" => FieldValue::F32(self.emission.bursts.first().map(|b| b.time).unwrap_or(0.0)),
            "emission.burst_size" => FieldValue::U32(self.emission.bursts.first().map(|b| b.count).unwrap_or(0)),
            "shape.kind" => FieldValue::Choice(self.shape.kind),
            "shape.radius" => FieldValue::F32(self.shape.radius),
            "shape.angle" => FieldValue::F32(self.shape.angle),
            "shape.box" => FieldValue::Vec3(self.shape.box_size),
            "shape.emit_from_edge" => FieldValue::Bool(self.shape.emit_from_edge),
            "vel.linear" => FieldValue::Vec3(self.velocity.linear),
            "vel.linear_rand" => FieldValue::Vec3(self.velocity.linear_rand),
            "vel.radial" => FieldValue::F32(self.velocity.radial),
            "vel.speed_modifier" => FieldValue::F32(self.velocity.speed_modifier),
            "col.mode" => FieldValue::Choice(self.color.mode),
            "size.mode" => FieldValue::Choice(self.size.mode),
            "size.scale" => FieldValue::F32(self.size.scale),
            "rot.initial" => FieldValue::Vec2([self.rotation.initial.min, self.rotation.initial.max]),
            "rot.angular" => FieldValue::Vec2([self.rotation.angular.min, self.rotation.angular.max]),
            "noise.strength" => FieldValue::F32(self.noise.strength),
            "noise.frequency" => FieldValue::F32(self.noise.frequency),
            "noise.scroll" => FieldValue::F32(self.noise.scroll),
            "render.mode" => FieldValue::Choice(self.renderer.mode),
            "render.material" => FieldValue::Text(self.renderer.material.clone()),
            "render.sort" => FieldValue::Choice(self.renderer.sort),
            _ => return None,
        };
        Some(v)
    }

    /// 按名字写值；越界/类型不符返回 `Err`（不静默吞掉）。
    pub fn set(&mut self, name: &str, v: &FieldValue) -> Result<(), String> {
        let f = |x: &FieldValue| -> Result<f32, String> {
            match x {
                FieldValue::F32(n) => Ok(*n),
                FieldValue::I32(n) => Ok(*n as f32),
                FieldValue::U32(n) => Ok(*n as f32),
                _ => Err(format!("{name} 需要数值")),
            }
        };
        let b = |x: &FieldValue| -> Result<bool, String> {
            match x {
                FieldValue::Bool(b) => Ok(*b),
                _ => Err(format!("{name} 需要布尔")),
            }
        };
        let u = |x: &FieldValue| -> Result<u32, String> {
            match x {
                FieldValue::U32(n) => Ok(*n),
                FieldValue::I32(n) if *n >= 0 => Ok(*n as u32),
                FieldValue::F32(n) if *n >= 0.0 => Ok(*n as u32),
                _ => Err(format!("{name} 需要非负整数")),
            }
        };
        let v2 = |x: &FieldValue| -> Result<[f32; 2], String> {
            match x {
                FieldValue::Vec2(a) => Ok(*a),
                _ => Err(format!("{name} 需要 Vec2")),
            }
        };
        let v3 = |x: &FieldValue| -> Result<[f32; 3], String> {
            match x {
                FieldValue::Vec3(a) => Ok(*a),
                _ => Err(format!("{name} 需要 Vec3")),
            }
        };
        let ch = |x: &FieldValue| -> Result<u8, String> {
            match x {
                FieldValue::Choice(i) => Ok(*i),
                _ => Err(format!("{name} 需要枚举下标")),
            }
        };
        match name {
            "main.duration" => self.main.duration = f(v)?.max(0.0),
            "main.looping" => self.main.looping = b(v)?,
            "main.prewarm" => self.main.prewarm = b(v)?,
            "main.start_delay" => {
                let a = v2(v)?;
                self.main.start_delay = MinMax::new(a[0], a[1]);
            }
            "main.start_lifetime" => {
                let a = v2(v)?;
                self.main.start_lifetime = MinMax::new(a[0].max(0.0), a[1].max(0.0));
            }
            "main.start_speed" => {
                let a = v2(v)?;
                self.main.start_speed = MinMax::new(a[0], a[1]);
            }
            "main.start_size" => {
                let a = v2(v)?;
                self.main.start_size = MinMax::new(a[0].max(0.0), a[1].max(0.0));
            }
            "main.start_color" => match v {
                FieldValue::Color(c) => self.main.start_color = *c,
                _ => return Err("main.start_color 需要颜色".into()),
            },
            "main.gravity" => self.main.gravity = f(v)?,
            "main.space" => {
                self.main.space = match ch(v)? {
                    0 => SimSpace::Local,
                    1 => SimSpace::World,
                    n => return Err(format!("main.space 下标越界：{n}")),
                }
            }
            "main.max_particles" => self.main.max_particles = u(v)?.clamp(1, 200_000),
            "main.play_on_awake" => self.main.play_on_awake = b(v)?,
            "main.simulation_speed" => self.main.simulation_speed = f(v)?.clamp(0.0, 20.0),
            "emission.rate_over_time" => self.emission.rate_over_time = f(v)?.max(0.0),
            "emission.burst_count" => {
                let n = u(v)? as usize;
                self.emission.bursts.resize(n, Burst { time: 0.0, count: 0 });
            }
            "emission.burst_time" => {
                let t = f(v)?;
                if let Some(b) = self.emission.bursts.first_mut() {
                    b.time = t;
                } else {
                    self.emission.bursts.push(Burst { time: t, count: 0 });
                }
            }
            "emission.burst_size" => {
                let c = u(v)?;
                if let Some(b) = self.emission.bursts.first_mut() {
                    b.count = c;
                } else {
                    self.emission.bursts.push(Burst { time: 0.0, count: c });
                }
            }
            "shape.kind" => {
                let k = ch(v)?;
                if (k as usize) >= SHAPE_KINDS.len() {
                    return Err(format!("shape.kind 下标越界：{k}"));
                }
                self.shape.kind = k;
            }
            "shape.radius" => self.shape.radius = f(v)?.max(0.0),
            "shape.angle" => self.shape.angle = f(v)?.clamp(0.0, 180.0),
            "shape.box" => self.shape.box_size = v3(v)?,
            "shape.emit_from_edge" => self.shape.emit_from_edge = b(v)?,
            "vel.linear" => self.velocity.linear = v3(v)?,
            "vel.linear_rand" => self.velocity.linear_rand = v3(v)?,
            "vel.radial" => self.velocity.radial = f(v)?,
            "vel.speed_modifier" => self.velocity.speed_modifier = f(v)?,
            "col.mode" => {
                let m = ch(v)?;
                if (m as usize) >= COLOR_MODES.len() {
                    return Err(format!("col.mode 下标越界：{m}"));
                }
                self.color.mode = m;
            }
            "size.mode" => {
                let m = ch(v)?;
                if (m as usize) >= SIZE_MODES.len() {
                    return Err(format!("size.mode 下标越界：{m}"));
                }
                self.size.mode = m;
            }
            "size.scale" => self.size.scale = f(v)?.max(0.0),
            "rot.initial" => {
                let a = v2(v)?;
                self.rotation.initial = MinMax::new(a[0], a[1]);
            }
            "rot.angular" => {
                let a = v2(v)?;
                self.rotation.angular = MinMax::new(a[0], a[1]);
            }
            "noise.strength" => self.noise.strength = f(v)?.max(0.0),
            "noise.frequency" => self.noise.frequency = f(v)?.max(0.0),
            "noise.scroll" => self.noise.scroll = f(v)?,
            "render.mode" => {
                let m = ch(v)?;
                if (m as usize) >= RENDER_MODES.len() {
                    return Err(format!("render.mode 下标越界：{m}"));
                }
                self.renderer.mode = m;
            }
            "render.material" => match v {
                FieldValue::Text(t) => self.renderer.material = t.clone(),
                _ => return Err("render.material 需要文本".into()),
            },
            "render.sort" => {
                let m = ch(v)?;
                if (m as usize) >= SORT_MODES.len() {
                    return Err(format!("render.sort 下标越界：{m}"));
                }
                self.renderer.sort = m;
            }
            other => return Err(format!("未知粒子字段：{other}")),
        }
        Ok(())
    }
}

/// 字段表（名字、中文标签、类型、默认值）—— 唯一来源，`component.rs` 直接复用。
pub fn field_table() -> &'static [(&'static str, &'static str, FieldType)] {
    use FieldType::*;
    PARTICLE_FIELD_TABLE
}

const PARTICLE_FIELD_NAMES: &[&str] = &[
    "main.duration",
    "main.looping",
    "main.prewarm",
    "main.start_delay",
    "main.start_lifetime",
    "main.start_speed",
    "main.start_size",
    "main.start_color",
    "main.gravity",
    "main.space",
    "main.max_particles",
    "main.play_on_awake",
    "main.simulation_speed",
    "emission.rate_over_time",
    "emission.burst_count",
    "emission.burst_time",
    "emission.burst_size",
    "shape.kind",
    "shape.radius",
    "shape.angle",
    "shape.box",
    "shape.emit_from_edge",
    "vel.linear",
    "vel.linear_rand",
    "vel.radial",
    "vel.speed_modifier",
    "col.mode",
    "size.mode",
    "size.scale",
    "rot.initial",
    "rot.angular",
    "noise.strength",
    "noise.frequency",
    "noise.scroll",
    "render.mode",
    "render.material",
    "render.sort",
];

static PARTICLE_FIELD_TABLE: &[(&str, &str, FieldType)] = &[
    ("main.duration", "持续时间", FieldType::F32),
    ("main.looping", "循环", FieldType::Bool),
    ("main.prewarm", "预热", FieldType::Bool),
    ("main.start_delay", "起始延迟(最小,最大)", FieldType::Vec2),
    ("main.start_lifetime", "生命(最小,最大)", FieldType::Vec2),
    ("main.start_speed", "速度(最小,最大)", FieldType::Vec2),
    ("main.start_size", "尺寸(最小,最大)", FieldType::Vec2),
    ("main.start_color", "起始颜色", FieldType::Color),
    ("main.gravity", "重力系数", FieldType::F32),
    ("main.space", "模拟空间", FieldType::Choice(SIM_SPACES)),
    ("main.max_particles", "最大粒子数", FieldType::U32),
    ("main.play_on_awake", "唤醒即播放", FieldType::Bool),
    ("main.simulation_speed", "模拟速度", FieldType::F32),
    ("emission.rate_over_time", "发射率/秒", FieldType::F32),
    ("emission.burst_count", "爆发条数", FieldType::U32),
    ("emission.burst_time", "首条爆发时间", FieldType::F32),
    ("emission.burst_size", "首条爆发数量", FieldType::U32),
    ("shape.kind", "发射器形状", FieldType::Choice(SHAPE_KINDS)),
    ("shape.radius", "半径", FieldType::F32),
    ("shape.angle", "锥角", FieldType::F32),
    ("shape.box", "盒尺寸", FieldType::Vec3),
    ("shape.emit_from_edge", "仅从边缘发射", FieldType::Bool),
    ("vel.linear", "恒定速度", FieldType::Vec3),
    ("vel.linear_rand", "速度随机", FieldType::Vec3),
    ("vel.radial", "径向速度", FieldType::F32),
    ("vel.speed_modifier", "速度倍率", FieldType::F32),
    ("col.mode", "颜色随生命", FieldType::Choice(COLOR_MODES)),
    ("size.mode", "尺寸随生命", FieldType::Choice(SIZE_MODES)),
    ("size.scale", "尺寸倍率", FieldType::F32),
    ("rot.initial", "初始旋转(最小,最大)", FieldType::Vec2),
    ("rot.angular", "角速度(最小,最大)", FieldType::Vec2),
    ("noise.strength", "噪声强度", FieldType::F32),
    ("noise.frequency", "噪声频率", FieldType::F32),
    ("noise.scroll", "噪声滚动", FieldType::F32),
    ("render.mode", "渲染模式", FieldType::Choice(RENDER_MODES)),
    ("render.material", "材质/贴图(项目相对)", FieldType::Text),
    ("render.sort", "排序", FieldType::Choice(SORT_MODES)),
];

pub const SIM_SPACES: &[&str] = &["local", "world"];

// ── 运行时 ────────────────────────────────────────────────────────────────

/// xorshift32：确定性，便于测试与回放。
fn rnd(state: &mut u32) -> f32 {
    if *state == 0 {
        *state = 0x9E37_79B9;
    }
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    (x >> 8) as f32 / 16_777_216.0
}

/// 运行时字段（不进 `.bscene` 的 Unity 数据块，但 Inspector / 无头可读写）。
pub fn is_runtime_field(name: &str) -> bool {
    matches!(name, "emitting" | "playing")
}

/// 老字段名 → Unity 点号字段名（`.bscene` 老场景与旧脚本兼容）。
pub fn legacy_alias(name: &str) -> &str {
    match name {
        "rate" => "emission.rate_over_time",
        "lifetime" => "main.start_lifetime",
        "speed" => "main.start_speed",
        "size" => "main.start_size",
        "color" => "main.start_color",
        other => other,
    }
}
impl ParticleRuntime {
    pub fn start(&mut self) {
        self.playing = true;
        self.time = 0.0;
        self.emit_acc = 0.0;
        self.bursts_fired.clear();
    }

    pub fn stop(&mut self) {
        self.playing = false;
    }

    /// 立刻按发射器形状生成 `n` 个粒子（Unity 的 `Emit(n)`）。
    pub fn emit(&mut self, sys: &ParticleSystem, origin: [f32; 3], n: u32) {
        for _ in 0..n {
            if self.alive.len() >= sys.main.max_particles as usize {
                break;
            }
            let p = spawn_one(sys, origin, &mut self.rng);
            self.alive.push(p);
            self.spawned_total += 1;
        }
    }

    /// `Burst(count)`：与 `emit` 同义（无时间窗口，立即发）。
    pub fn burst(&mut self, sys: &ParticleSystem, origin: [f32; 3], n: u32) {
        self.emit(sys, origin, n);
    }

    /// 推进一帧。`origin` 是发射器位置；`space=local` 时粒子坐标相对发射器。
    ///
    /// 返回本帧统计。到 `duration` 且非循环时自动停（Unity 行为）。
    pub fn update(&mut self, sys: &ParticleSystem, origin: [f32; 3], dt: f32) -> SimStats {
        let dt = dt.clamp(0.0, 0.1) * sys.main.simulation_speed;
        let mut spawned = 0usize;

        if self.playing {
            self.time += dt;
            // 发射
            self.emit_acc += sys.emission.rate_over_time * dt;
            let n = self.emit_acc.floor();
            if n >= 1.0 {
                self.emit_acc -= n;
                let want = n as u32;
                let before = self.alive.len();
                self.emit(sys, origin, want);
                spawned += self.alive.len() - before;
            }
            // burst
            for (i, b) in sys.emission.bursts.iter().enumerate() {
                if self.time >= b.time && !self.bursts_fired.contains(&(i as u32)) {
                    self.bursts_fired.push(i as u32);
                    let before = self.alive.len();
                    self.emit(sys, origin, b.count);
                    spawned += self.alive.len() - before;
                }
            }
            if !sys.main.looping && self.time >= sys.main.duration {
                self.playing = false;
            }
        }

        // 积分
        let gravity = [0.0, sys.main.gravity * -9.81, 0.0];
        for p in self.alive.iter_mut() {
            p.age += dt;
            p.vel[0] += (sys.velocity.linear[0] + gravity[0]) * dt;
            p.vel[1] += (sys.velocity.linear[1] + gravity[1]) * dt;
            p.vel[2] += (sys.velocity.linear[2] + gravity[2]) * dt;
            if sys.noise.strength > 0.0 {
                let t = self.time * sys.noise.frequency;
                p.vel[0] += (t * 1.7 + p.age * 3.1).sin() * sys.noise.strength * dt;
                p.vel[2] += (t * 2.3 + p.age * 1.9).cos() * sys.noise.strength * dt;
            }
            let sm = sys.velocity.speed_modifier;
            p.pos[0] += p.vel[0] * sm * dt;
            p.pos[1] += p.vel[1] * sm * dt;
            p.pos[2] += p.vel[2] * sm * dt;
            p.rot += p.ang * dt;
        }
        self.alive.retain(|p| p.age < p.life);

        SimStats {
            alive: self.alive.len(),
            spawned,
            playing: self.playing,
        }
    }

    
/// 渲染用：`(位置(世界), 尺寸, 带 alpha 的颜色, 旋转)`。
    ///
    /// `space=local` 时把发射器原点加回去，保证渲染永远在世界空间（与网格同管线）。
    pub fn draw_list(&self, sys: &ParticleSystem, origin: [f32; 3]) -> Vec<([f32; 3], f32, u32, f32)> {
        let mut out = Vec::with_capacity(self.alive.len());
        for p in &self.alive {
            let t = if p.life > 1e-6 { (p.age / p.life).clamp(0.0, 1.0) } else { 1.0 };
            let mut pos = p.pos;
            if sys.main.space == SimSpace::Local {
                pos[0] += origin[0];
                pos[1] += origin[1];
                pos[2] += origin[2];
            }
            let size = match sys.size.mode {
                1 => p.size * (1.0 + t) * sys.size.scale,
                2 => p.size * (1.0 - 0.75 * t) * sys.size.scale,
                _ => p.size * sys.size.scale,
            };
            let alpha = match sys.color.mode {
                1 => 1.0 - t,                       // fade_out
                2 => 4.0 * t * (1.0 - t),           // fade_in_out
                3 => 0.55,                          // dim
                _ => 1.0,                           // constant
            };
            out.push((pos, size.max(0.0), with_alpha(p.color, alpha), p.rot));
        }
        out
    }
}

/// 颜色乘 alpha（0..1 → 0..255 的 a 通道）。
pub fn with_alpha(rgb: u32, alpha: f32) -> u32 {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    (rgb & 0x00FF_FFFF) | (a << 24)
}

fn spawn_one(sys: &ParticleSystem, origin: [f32; 3], rng: &mut u32) -> Particle {
    let r1 = rnd(rng);
    let r2 = rnd(rng);
    let r3 = rnd(rng);
    let mut dir = [0.0f32, 1.0, 0.0];
    let mut pos = [0.0f32, 0.0, 0.0];
    let radius = sys.shape.radius;
    match sys.shape.kind {
        1 => {
            // hemisphere：上半球
            let theta = r1 * std::f32::consts::TAU;
            let phi = (r2 * 0.5).acos();
            dir = [phi.sin() * theta.cos(), phi.cos(), phi.sin() * theta.sin()];
        }
        2 => {
            // cone：绕 +Y，半角 angle
            let half = sys.shape.angle.to_radians();
            let theta = r1 * std::f32::consts::TAU;
            let a = r2 * half;
            dir = [a.sin() * theta.cos(), a.cos(), a.sin() * theta.sin()];
        }
        3 => {
            // box：体积内随机 + 向上
            pos = [
                (r1 - 0.5) * sys.shape.box_size[0],
                (r2 - 0.5) * sys.shape.box_size[1],
                (r3 - 0.5) * sys.shape.box_size[2],
            ];
            if sys.shape.emit_from_edge {
                let axis = (rnd(rng) * 3.0) as i32;
                pos[axis as usize % 3] = sys.shape.box_size[axis as usize % 3] * 0.5;
            }
        }
        4 => {
            // circle：XZ 平面圆盘，向上
            let theta = r1 * std::f32::consts::TAU;
            let r = if sys.shape.emit_from_edge { radius } else { radius * r2.sqrt() };
            pos = [r * theta.cos(), 0.0, r * theta.sin()];
        }
        _ => {
            // sphere
            let theta = r1 * std::f32::consts::TAU;
            let z = r2 * 2.0 - 1.0;
            let ring = (1.0 - z * z).max(0.0).sqrt();
            dir = [ring * theta.cos(), z, ring * theta.sin()];
            let r = if sys.shape.emit_from_edge { radius } else { radius * r3.cbrt() };
            pos = [dir[0] * r, dir[1] * r, dir[2] * r];
        }
    }
    let speed = sys.main.start_speed.sample(rnd(rng));
    let life = sys.main.start_lifetime.sample(rnd(rng)).max(0.01);
    let size = sys.main.start_size.sample(rnd(rng));
    let vr = sys.velocity.linear_rand;
    let vel = [
        dir[0] * speed + (rnd(rng) - 0.5) * 2.0 * vr[0] + sys.velocity.radial * pos[0],
        dir[1] * speed + (rnd(rng) - 0.5) * 2.0 * vr[1] + sys.velocity.radial * pos[1],
        dir[2] * speed + (rnd(rng) - 0.5) * 2.0 * vr[2] + sys.velocity.radial * pos[2],
    ];
    // `space=world`：粒子直接活在世界坐标里，出生点必须加上发射器原点；
    // `space=local`：粒子在发射器局部坐标里，画的时候再补原点
    //（见 `ParticleRuntime::draw_list`）。曾经这里无条件 `let _ = origin`，
    // 于是 World（默认）模式的所有粒子都堆在世界原点 —— 2026-12-14 实测：
    // 落叶全掉在 (0,0)，镜头跟着主角走时一片都看不见。
    if sys.main.space == SimSpace::World {
        pos[0] += origin[0];
        pos[1] += origin[1];
        pos[2] += origin[2];
    }
    Particle {
        pos,
        vel,
        age: 0.0,
        life,
        size,
        color: sys.main.start_color,
        rot: sys.rotation.initial.sample(rnd(rng)),
        ang: sys.rotation.angular.sample(rnd(rng)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_field_has_get_and_set() {
        let mut s = ParticleSystem::default();
        for name in ParticleSystem::field_names() {
            let before = s.get(name).unwrap_or_else(|| panic!("get 缺失：{name}"));
            s.set(name, &before).unwrap_or_else(|e| panic!("set 失败 {name}: {e}"));
            assert_eq!(s.get(name).unwrap(), before, "{name} 写回不一致");
        }
    }

    /// `space=world`：粒子出生在世界坐标 = 发射器原点 + 形状偏移。
    ///
    /// 回归（2026-12-14 坠星之子）：以前 `spawn_one` 无条件丢掉 origin，
    /// World（默认）模式的粒子全堆在世界原点，镜头离开原点后就一个都看不见。
    #[test]
    fn world_space_spawns_at_emitter_origin() {
        let mut s = ParticleSystem::default();
        assert_eq!(s.main.space, SimSpace::World);
        s.emission.rate_over_time = 0.0;
        s.emission.bursts.clear();
        s.shape.radius = 0.0;
        s.velocity.linear = [0.0; 3];
        s.velocity.linear_rand = [0.0; 3];
        s.velocity.radial = 0.0;
        s.main.start_speed = MinMax::fixed(0.0);
        s.main.gravity = 0.0;

        let mut rt = ParticleRuntime::default();
        rt.start();
        rt.emit(&s, [50.0, 60.0, 1.0], 4);
        assert_eq!(rt.alive.len(), 4);
        let list = rt.draw_list(&s, [50.0, 60.0, 1.0]);
        for (pos, ..) in &list {
            assert!((pos[0] - 50.0).abs() < 1e-3, "x 应在发射器上：{pos:?}");
            assert!((pos[1] - 60.0).abs() < 1e-3, "y 应在发射器上：{pos:?}");
            assert!((pos[2] - 1.0).abs() < 1e-3, "z 应在发射器上：{pos:?}");
        }

        // `space=local`：出生点在局部，画的时候再补原点（不重复加）。
        s.main.space = SimSpace::Local;
        let mut rt2 = ParticleRuntime::default();
        rt2.start();
        rt2.emit(&s, [50.0, 60.0, 1.0], 2);
        let list2 = rt2.draw_list(&s, [50.0, 60.0, 1.0]);
        for (pos, ..) in &list2 {
            assert!((pos[0] - 50.0).abs() < 1e-3, "local 只在绘制时补原点：{pos:?}");
        }
    }

    #[test]
    fn emit_then_update_spawns_and_expires() {
        let mut s = ParticleSystem::default();
        s.main.max_particles = 64;
        s.emission.rate_over_time = 0.0;
        s.emission.bursts.clear(); // 本用例只测 Emit(n)，爆发另有专项
        let mut rt = ParticleRuntime::default();
        rt.start();
        rt.emit(&s, [0.0; 3], 10);
        assert_eq!(rt.alive.len(), 10);
        let st = rt.update(&s, [0.0; 3], 0.05);
        assert_eq!(st.alive, 10);
        // 推 3 秒：lifetime 0.8~1.4 全部到期
        for _ in 0..60 {
            rt.update(&s, [0.0; 3], 0.05);
        }
        assert!(rt.alive.is_empty(), "超寿命粒子必须被回收");
    }

    #[test]
    fn default_burst_fires_once_on_first_update() {
        let mut s = ParticleSystem::default();
        s.emission.rate_over_time = 0.0;
        assert_eq!(s.emission.bursts[0].count, 12);
        let mut rt = ParticleRuntime::default();
        rt.start();
        let st = rt.update(&s, [0.0; 3], 0.02);
        assert_eq!(st.alive, 12, "首帧必须发 12 个爆发粒子");
        let st2 = rt.update(&s, [0.0; 3], 0.02);
        assert_eq!(st2.spawned, 0, "同一条 burst 不能重复触发");
    }

    #[test]
    fn local_space_draw_list_adds_origin() {
        let mut s = ParticleSystem::default();
        s.main.space = SimSpace::Local;
        let mut rt = ParticleRuntime::default();
        rt.emit(&s, [10.0, 0.0, 0.0], 5);
        let list = rt.draw_list(&s, [10.0, 0.0, 0.0]);
        assert_eq!(list.len(), 5);
        for (p, ..) in list {
            assert!(p[0] >= 9.0, "local 空间渲染要加回原点：{p:?}");
        }
    }

    #[test]
    fn rate_emission_matches_time() {
        let mut s = ParticleSystem::default();
        s.emission.rate_over_time = 100.0;
        s.emission.bursts.clear();
        s.main.max_particles = 500;
        let mut rt = ParticleRuntime::default();
        rt.start();
        let st = rt.update(&s, [0.0; 3], 0.1);
        assert_eq!(st.spawned, 10, "100/s × 0.1s = 10");
    }
}
