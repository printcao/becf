//! P0-6：2D 编辑器 Collider2D 线框 gizmo 的纯几何 / 样式层。
//!
//! 只负责「实体组件 → 世界线段 / 屏幕虚线 / 配色」的换算，**不碰物理求解器**
//! （`physics2d.rs`、`entity.rs` 只读）。实际像素提交由 `editor.rs` 的视口
//! overlay 完成，本模块不依赖编辑器 UI，因此几何与样式都可以单测。
//!
//! ## 画法规则（默认开启；`BECF_EDITOR_COLLIDER_GIZMO=0` 整体关闭）
//!
//! | 状态 | 颜色（0xRRGGBB） | alpha | 线宽 | 虚线 | 角标 |
//! |---|---|---:|---:|---|---|
//! | 常态（Edit / 非触发 / 未选中） | 青灰 `7FB6C8` | 120 | 1.0 | 否 | 否 |
//! | 触发器 `is_trigger=true` | 洋红 `E86BF2` | 210 | 1.0 | 是（4/3 px） | 否 |
//! | 选中（叠加在上述状态上） | 向白提亮 55% | 255 | 1.6 | 沿用 | 是（四角 L） |
//! | `enabled=false` | 极暗灰 `4A5260` | 70 | 1.0 | 否 | 否 |
//! | Play + Dynamic 刚体 | 绿 `63E691` | 190 | 1.0 | 否 | 否 |
//! | Play + Kinematic 刚体 | 蓝 `62B0FF` | 190 | 1.0 | 否 | 否 |
//! | Play + Static / 无刚体 | 灰 `9AA4B8` | 170 | 1.0 | 否 | 否 |
//!
//! 说明：
//! - 圆半径 = `max(size_x, size_y) * 0.5`，圆心 =
//!   `transform.pos[0..2] + (offset_x, offset_y)`（与 `physics2d` 同口径，但
//!   gizmo 不跳过 circle / disabled，也不做父节点世界变换）。
//! - Play 态的刚体配色只在 `playing=true` 时生效；Edit 态一律保持常态青灰，
//!   避免编辑时颜色语义与「运行态被驱动」混淆。
//! - 禁用碰撞体仍画极暗线框（而不是完全消失），让用户知道它存在但不参与求解。

use becf_core::color::{channels, rgb, Color};
use becf_core::framebuffer::Framebuffer;
use becf_core::math::Rect;

use crate::entity::{
    BodyType2D, Collider2DComp, Collider2DShape, Entity, EntityId, EntityWorld,
};

/// 圆离散段数（屏幕折线近似；48 段在常见缩放尺度下足够圆滑）。
pub const CIRCLE_SEGMENTS: usize = 48;
/// 触发器虚线：实线段长度（屏幕像素）。
pub const TRIGGER_DASH_PX: f32 = 4.0;
/// 触发器虚线：间隔长度（屏幕像素）。
pub const TRIGGER_GAP_PX: f32 = 3.0;
/// 选中角标 L 形臂长（屏幕像素）。
pub const SELECT_CORNER_PX: f32 = 7.0;

/// 刚体分类（取实体上第一个启用的 `Rigidbody2D`；没有则 [`BodyClass::None`]）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BodyClass {
    #[default]
    None,
    Static,
    Kinematic,
    Dynamic,
}

impl BodyClass {
    /// 从实体的 `bodies2d` 推导刚体类型；禁用刚体视为不存在。
    pub fn of_entity(e: &Entity) -> Self {
        let Some(b) = e.bodies2d.iter().find(|b| b.enabled) else {
            return BodyClass::None;
        };
        match b.body_type {
            BodyType2D::Static => BodyClass::Static,
            BodyType2D::Kinematic => BodyClass::Kinematic,
            BodyType2D::Dynamic => BodyClass::Dynamic,
        }
    }
}

/// 单个 `Collider2D` 的世界几何（与 [`Entity`] 解耦，便于直接构造单测）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderGeom {
    pub shape: Collider2DShape,
    /// 世界中心 X。
    pub cx: f32,
    /// 世界中心 Y。
    pub cy: f32,
    /// AABB 半宽（全宽 / 2）。
    pub half_x: f32,
    /// AABB 半高（全高 / 2）。
    pub half_y: f32,
    /// 圆半径（`max(size_x,size_y)/2`）。
    pub radius: f32,
    pub trigger: bool,
    pub enabled: bool,
    pub body: BodyClass,
}

impl ColliderGeom {
    /// 从实体 + 碰撞体组件构造世界几何。
    ///
    /// 中心 = `transform.pos[0] + offset_x`、`transform.pos[1] + offset_y`，
    /// 与 `physics2d::from_entity` 的中心口径一致；但这里不做父节点链世界变换
    /// （2D 编辑器视口与求解器都直接用 `transform.pos`），也不跳过 circle/disabled。
    pub fn from_comp(e: &Entity, c: &Collider2DComp) -> Self {
        let cx = e.transform.pos[0] + c.offset_x;
        let cy = e.transform.pos[1] + c.offset_y;
        Self {
            shape: c.shape,
            cx,
            cy,
            half_x: c.size_x * 0.5,
            half_y: c.size_y * 0.5,
            radius: c.size_x.max(c.size_y) * 0.5,
            trigger: c.is_trigger,
            enabled: c.enabled,
            body: BodyClass::of_entity(e),
        }
    }
}

/// 一个待绘制的碰撞体线框（实体 id + 几何 + 选中态）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderWire {
    pub entity_id: u64,
    pub geom: ColliderGeom,
    pub selected: bool,
}

/// 屏幕线段样式（颜色 / alpha / 线宽 / 虚线 / 角标）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WireStyle {
    pub color: Color,
    pub alpha: u8,
    pub thickness: f32,
    pub dashed: bool,
    pub corners: bool,
}

/// 按规则表计算单个碰撞体的绘制样式。
///
/// - `selected`：选中高亮（提亮 + 加粗 + 角标）；
/// - `playing`：Play 态按刚体类型着色，Edit 态保持常态青灰。
pub fn style_for(g: &ColliderGeom, selected: bool, playing: bool) -> WireStyle {
    // 禁用：极暗实线，不画角标（即使选中也不高亮，避免把「禁用」误读成「选中」）。
    if !g.enabled {
        return WireStyle {
            color: rgb(74, 82, 96),
            alpha: 70,
            thickness: 1.0,
            dashed: false,
            corners: false,
        };
    }

    let mut s = if g.trigger {
        // 触发器：洋红虚线（选中时仍保留虚线与色相，只提亮/加粗）。
        WireStyle {
            color: rgb(232, 107, 242),
            alpha: 210,
            thickness: 1.0,
            dashed: true,
            corners: false,
        }
    } else if playing {
        match g.body {
            BodyClass::Dynamic => WireStyle {
                color: rgb(99, 230, 145),
                alpha: 190,
                thickness: 1.0,
                dashed: false,
                corners: false,
            },
            BodyClass::Kinematic => WireStyle {
                color: rgb(98, 176, 255),
                alpha: 190,
                thickness: 1.0,
                dashed: false,
                corners: false,
            },
            // 静态刚体与「无刚体」的静态碰撞体都按灰处理。
            BodyClass::Static | BodyClass::None => WireStyle {
                color: rgb(154, 164, 184),
                alpha: 170,
                thickness: 1.0,
                dashed: false,
                corners: false,
            },
        }
    } else {
        // Edit 常态：淡青灰细线。
        WireStyle {
            color: rgb(127, 182, 200),
            alpha: 120,
            thickness: 1.0,
            dashed: false,
            corners: false,
        }
    };

    if selected {
        s.alpha = 255;
        s.thickness = 1.6;
        s.corners = true;
        // 向白提亮 55%，保留触发器/刚体的色相倾向。
        let (r, gg, b) = channels(s.color);
        let lift = |v: u8| -> u8 {
            (v as f32 + (255.0 - v as f32) * 0.55).round() as u8
        };
        s.color = rgb(lift(r), lift(gg), lift(b));
    }

    s
}

/// 闭合折线顶点（AABB 4 点；圆 `circle_segments` 点，**不**重复首点）。
pub fn polyline(g: &ColliderGeom, circle_segments: usize) -> Vec<[f32; 2]> {
    match g.shape {
        Collider2DShape::Aabb => vec![
            [g.cx - g.half_x, g.cy - g.half_y],
            [g.cx + g.half_x, g.cy - g.half_y],
            [g.cx + g.half_x, g.cy + g.half_y],
            [g.cx - g.half_x, g.cy + g.half_y],
        ],
        Collider2DShape::Circle => {
            let n = circle_segments.max(8);
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let a = (i as f32 / n as f32) * std::f32::consts::TAU;
                out.push([
                    g.cx + g.radius * a.cos(),
                    g.cy + g.radius * a.sin(),
                ]);
            }
            out
        }
    }
}

/// 世界空间线段 `(x1, y1, x2, y2)`：AABB 固定 4 条；圆为 `circle_segments` 条。
pub fn segments(g: &ColliderGeom, circle_segments: usize) -> Vec<(f32, f32, f32, f32)> {
    let p = polyline(g, circle_segments);
    let n = p.len();
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let a = p[i];
        let b = p[(i + 1) % n];
        out.push((a[0], a[1], b[0], b[1]));
    }
    out
}

/// 按**屏幕像素**步进，把闭合/开放折线切成虚线子段。
///
/// `closed=true` 时额外连接末点→首点（矩形/圆用）。虚线相位沿整条折线的累计
/// 弧长连续，拐角处不会重置。返回的每个元组都是一段应实际绘制的实线。
pub fn dash_polyline(
    pts: &[[f32; 2]],
    closed: bool,
    dash_px: f32,
    gap_px: f32,
) -> Vec<(f32, f32, f32, f32)> {
    if pts.len() < 2 || dash_px <= 0.0 || gap_px <= 0.0 {
        return Vec::new();
    }
    let period = dash_px + gap_px;
    let mut out = Vec::new();
    let mut base = 0.0f32;
    let edge_count = if closed { pts.len() } else { pts.len() - 1 };

    for i in 0..edge_count {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-6 {
            continue;
        }

        let mut s = 0.0f32;
        while s < len - 1e-6 {
            let phase = (base + s) % period;
            // phase < dash：当前处于实线段，剩余实线长度 = dash-phase；
            // 否则处于间隔，剩余间隔长度 = period-phase。
            let (draw, step) = if phase < dash_px {
                (true, dash_px - phase)
            } else {
                (false, period - phase)
            };
            let e = (s + step).min(len);
            if draw && e - s > 1e-6 {
                let t0 = s / len;
                let t1 = e / len;
                out.push((
                    a[0] + dx * t0,
                    a[1] + dy * t0,
                    a[0] + dx * t1,
                    a[1] + dy * t1,
                ));
            }
            s = e;
        }
        base += len;
    }

    out
}

/// 收集一个实体上的全部 Collider2D（含禁用、触发器、圆；不做可见性过滤，
/// 调用方决定是否跳过 inactive/invisible）。
pub fn collect_entity(e: &Entity, selected: bool) -> Vec<ColliderWire> {
    e.colliders2d
        .iter()
        .map(|c| ColliderWire {
            entity_id: e.id.as_u64(),
            geom: ColliderGeom::from_comp(e, c),
            selected,
        })
        .collect()
}

/// 遍历世界（跳过 `!active || !visible`），收集全部碰撞体线框。
///
/// `selected` 为当前选中实体 id 集合；`playing` 仅影响配色（见 [`style_for`]）。
pub fn collect_world(
    world: &EntityWorld,
    selected: &[EntityId],
    playing: bool,
) -> Vec<ColliderWire> {
    let _ = playing; // 配色在 style_for 内按 playing 决定；收集阶段不区分。
    let mut out = Vec::new();
    for e in &world.entities {
        if !e.active || !e.visible {
            continue;
        }
        let is_sel = selected.contains(&e.id);
        out.extend(collect_entity(e, is_sel));
    }
    out
}

/// 环境变量总开关：`BECF_EDITOR_COLLIDER_GIZMO=0/off/false/no` 关闭，其余默认开。
///
/// 进程级缓存（环境变量运行期不变），避免每帧读 env。
pub fn env_enabled() -> bool {
    static ENV_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENV_ENABLED.get_or_init(|| {
        std::env::var("BECF_EDITOR_COLLIDER_GIZMO")
            .map(|v| {
                !matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "off" | "false" | "no"
                )
            })
            .unwrap_or(true)
    })
}

/// 编辑器 overlay 帧序号（每次 `draw_overlay` 至多 +1）。编辑器自身的
/// `frame_count` 在纯渲染帧不递增（实测恒 0），无法与 dump 帧号关联，故用它。
pub static GIZMO_FRAME_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// 诊断日志开关：仅 `BECF_GIZMO_DEBUG=1` 时开启（进程级缓存，默认关、零开销）。
///
/// 开启后编辑器每帧向 stderr 输出**一条** `[gizmo-debug]` 行，固定字段：
/// 投影快照状态（None/dim/vp/fb）、相机 eye/half_h、wires 条数与选中数/名字、
/// 线框开关与各外层门控（Scene 标签/浮层阻断/播放态）、碰撞体图层集合、
/// 投影后落在视口内的 wire 数。下一轮抓图据此定死「投影 None / wires 空 /
/// 被裁剪 / 外层门控关闭」中的哪一环。
pub fn debug_enabled() -> bool {
    static DEBUG_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DEBUG_ENABLED.get_or_init(|| {
        std::env::var("BECF_GIZMO_DEBUG")
            .map(|v| v.trim() == "1")
            .unwrap_or(false)
    })
}

/// 带 alpha 混合的屏幕线段。
///
/// `Framebuffer::line_t` 走不透明 `rect`，无法画淡线；这里逐采样点用
/// `rect_a` 混合，线宽语义与 `line_t` 一致（半宽 `max(thickness/2, 0.5)`）。
pub fn draw_line_alpha(
    fb: &mut Framebuffer,
    a: [f32; 2],
    b: [f32; 2],
    thickness: f32,
    color: Color,
    alpha: u8,
) {
    if alpha == 0 {
        return;
    }
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len = (dx * dx + dy * dy).sqrt();
    let steps = len.ceil().max(1.0) as i32;
    let half = (thickness * 0.5).max(0.5);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let x = a[0] + dx * t;
        let y = a[1] + dy * t;
        fb.rect_a(
            Rect::new(x - half, y - half, half * 2.0, half * 2.0),
            color,
            alpha,
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 拖拽手柄（P0-6「能拖」）：世界手柄几何 / 屏幕命中 / 拖拽数学。
//
// 这一层不碰投影、不碰 GPU、不碰 Editor 状态：屏幕↔世界一律由 editor.rs 走
// `projection::current()` 的 `ViewSnapshot`，命中只做「屏幕像素最近点」判定，
// 与 transform gizmo 的端点容差同量级（见 [`HANDLE_HIT_PX`]）。
// ─────────────────────────────────────────────────────────────────────────────

/// 手柄种类。AABB：中心 + 四边中点；圆：中心 + 半径点。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColliderHandleKind {
    /// 中心：拖 offset（整体平移）。
    Center,
    /// 左边中点：改 `size_x`，右边固定，联动 `offset_x`。
    Left,
    /// 右边中点：改 `size_x`，左边固定，联动 `offset_x`。
    Right,
    /// 下边中点：改 `size_y`，上边固定，联动 `offset_y`。
    Bottom,
    /// 上边中点：改 `size_y`，下边固定，联动 `offset_y`。
    Top,
    /// 圆半径手柄：`size_x = size_y = 2r`，offset 不变。
    Radius,
}

impl ColliderHandleKind {
    /// 是否为边中点手柄（拖单侧边长）。
    pub fn is_edge(self) -> bool {
        matches!(
            self,
            ColliderHandleKind::Left
                | ColliderHandleKind::Right
                | ColliderHandleKind::Bottom
                | ColliderHandleKind::Top
        )
    }
}

/// 世界空间手柄（种类 + 世界坐标）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderHandle {
    pub kind: ColliderHandleKind,
    pub world: [f32; 2],
}

/// 手柄屏幕命中半径（px）。与 transform gizmo 端点方块半边长 4px 同量级，
/// 取 8px 容差，方便点中细线手柄。
pub const HANDLE_HIT_PX: f32 = 8.0;
/// 拖拽吸附步长（世界单位），与 transform 平移的 0.25 一致。
pub const HANDLE_SNAP_STEP: f32 = 0.25;
/// 边长 / 半径下限（世界单位），防止拖成 0 或负尺寸。
pub const MIN_SIZE: f32 = 0.05;

/// 由世界几何生成手柄（AABB 5 个；圆 2 个）。
///
/// 顺序即命中优先级：中心在最前，同距时优先中心（见 [`hit_handle`] 的严格小于）。
pub fn handles_from_geom(g: &ColliderGeom) -> Vec<ColliderHandle> {
    match g.shape {
        Collider2DShape::Aabb => vec![
            ColliderHandle {
                kind: ColliderHandleKind::Center,
                world: [g.cx, g.cy],
            },
            ColliderHandle {
                kind: ColliderHandleKind::Left,
                world: [g.cx - g.half_x, g.cy],
            },
            ColliderHandle {
                kind: ColliderHandleKind::Right,
                world: [g.cx + g.half_x, g.cy],
            },
            ColliderHandle {
                kind: ColliderHandleKind::Bottom,
                world: [g.cx, g.cy - g.half_y],
            },
            ColliderHandle {
                kind: ColliderHandleKind::Top,
                world: [g.cx, g.cy + g.half_y],
            },
        ],
        Collider2DShape::Circle => vec![
            ColliderHandle {
                kind: ColliderHandleKind::Center,
                world: [g.cx, g.cy],
            },
            ColliderHandle {
                kind: ColliderHandleKind::Radius,
                world: [g.cx + g.radius, g.cy],
            },
        ],
    }
}

/// 屏幕像素命中：返回距鼠标最近且在 `hit_px` 内的手柄种类。
///
/// `handles_screen` 由调用方用 `projection::world_to_screen` 投影得到；本函数只做
/// 二维欧氏距离比较，不另写 unproject。同距时保留先传入的手柄（中心优先）。
pub fn hit_handle(
    handles_screen: &[(ColliderHandleKind, [f32; 2])],
    mouse: [f32; 2],
    hit_px: f32,
) -> Option<ColliderHandleKind> {
    let mut best: Option<(ColliderHandleKind, f32)> = None;
    for (kind, p) in handles_screen {
        let d = ((p[0] - mouse[0]).powi(2) + (p[1] - mouse[1]).powi(2)).sqrt();
        if d <= hit_px && best.map_or(true, |(_, bd)| d < bd) {
            best = Some((*kind, d));
        }
    }
    best.map(|(k, _)| k)
}

/// 按下瞬间记录的拖拽起始快照（整个拖拽期间不变；拖动中只改当前值）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderDragStart {
    /// 实体 transform.pos 的 xy（拖拽期间 transform 不动，offset 据此反算）。
    pub entity_pos: [f32; 2],
    /// 起始世界中心 = pos + offset。
    pub center: [f32; 2],
    /// 起始全尺寸 `(size_x, size_y)`。
    pub size: [f32; 2],
    /// 起始偏移 `(offset_x, offset_y)`。
    pub offset: [f32; 2],
    /// 起始圆半径。
    pub radius: f32,
    /// 按下时鼠标对应的世界坐标（中心拖拽用增量，避免按下瞬间跳变）。
    pub start_mouse_world: [f32; 2],
}

impl ColliderDragStart {
    /// 从实体位置 + 碰撞体组件构造起始快照。
    pub fn from_comp(
        pos: [f32; 2],
        c: &Collider2DComp,
        start_mouse_world: [f32; 2],
    ) -> Self {
        Self {
            entity_pos: pos,
            center: [pos[0] + c.offset_x, pos[1] + c.offset_y],
            size: [c.size_x, c.size_y],
            offset: [c.offset_x, c.offset_y],
            radius: c.size_x.max(c.size_y) * 0.5,
            start_mouse_world,
        }
    }
}

/// 一次拖拽的可写回结果（shape 不变；圆时两轴等长）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderDragResult {
    pub size_x: f32,
    pub size_y: f32,
    pub offset_x: f32,
    pub offset_y: f32,
}

impl ColliderDragResult {
    /// 从组件当前值构造（用于比较是否真的发生变化）。
    pub fn from_comp(c: &Collider2DComp) -> Self {
        Self {
            size_x: c.size_x,
            size_y: c.size_y,
            offset_x: c.offset_x,
            offset_y: c.offset_y,
        }
    }

    /// 与组件当前值是否有超过 `1e-5` 的差异（用于决定是否压撤销点）。
    pub fn differs_from(&self, c: &Collider2DComp) -> bool {
        (self.size_x - c.size_x).abs() > 1e-5
            || (self.size_y - c.size_y).abs() > 1e-5
            || (self.offset_x - c.offset_x).abs() > 1e-5
            || (self.offset_y - c.offset_y).abs() > 1e-5
    }
}

/// 吸附：复用 transform gizmo 的同一套网格取整 [`crate::editor_gizmo::snap_value`]。
/// `step=None` 或非正时不吸附（Ctrl 临时脱离时传 `None`）。
fn snap_value(v: f32, step: Option<f32>) -> f32 {
    match step {
        Some(s) if s > 0.0 => crate::editor_gizmo::snap_value(v, s),
        _ => v,
    }
}

/// 拖拽纯数学：给定手柄种类、起始快照、当前鼠标世界坐标与吸附步长，
/// 返回新的 size/offset。
///
/// 规则（对边固定、单侧联动 offset）：
/// - 中心：世界中心随鼠标增量平移，size 不变；
/// - 右/左边：对侧 x 固定，移动边跟随鼠标（夹到最小尺寸），中心与 offset_x 联动；
/// - 上/下边：对侧 y 固定，同理联动 offset_y；
/// - 半径：圆心不动，半径 = 鼠标到圆心距离（夹下限），`size_x=size_y=2r`。
pub fn apply_handle_drag(
    kind: ColliderHandleKind,
    start: &ColliderDragStart,
    current_world: [f32; 2],
    snap_step: Option<f32>,
) -> ColliderDragResult {
    let [px, py] = start.entity_pos;
    let [cx0, cy0] = start.center;
    let [sx0, sy0] = start.size;
    let [ox0, oy0] = start.offset;
    let min_half = MIN_SIZE * 0.5;

    match kind {
        ColliderHandleKind::Center => {
            let dx = current_world[0] - start.start_mouse_world[0];
            let dy = current_world[1] - start.start_mouse_world[1];
            let ncx = snap_value(cx0 + dx, snap_step);
            let ncy = snap_value(cy0 + dy, snap_step);
            ColliderDragResult {
                size_x: sx0,
                size_y: sy0,
                offset_x: ncx - px,
                offset_y: ncy - py,
            }
        }
        ColliderHandleKind::Right => {
            // 左边固定：left = 起始中心 - 半宽。
            let left = cx0 - sx0 * 0.5;
            let right = snap_value(current_world[0], snap_step).max(left + MIN_SIZE);
            let size_x = right - left;
            let ncx = (left + right) * 0.5;
            ColliderDragResult {
                size_x,
                size_y: sy0,
                offset_x: ncx - px,
                offset_y: oy0,
            }
        }
        ColliderHandleKind::Left => {
            // 右边固定。
            let right = cx0 + sx0 * 0.5;
            let left = snap_value(current_world[0], snap_step).min(right - MIN_SIZE);
            let size_x = right - left;
            let ncx = (left + right) * 0.5;
            ColliderDragResult {
                size_x,
                size_y: sy0,
                offset_x: ncx - px,
                offset_y: oy0,
            }
        }
        ColliderHandleKind::Top => {
            // 下边固定。
            let bottom = cy0 - sy0 * 0.5;
            let top = snap_value(current_world[1], snap_step).max(bottom + MIN_SIZE);
            let size_y = top - bottom;
            let ncy = (bottom + top) * 0.5;
            ColliderDragResult {
                size_x: sx0,
                size_y,
                offset_x: ox0,
                offset_y: ncy - py,
            }
        }
        ColliderHandleKind::Bottom => {
            // 上边固定。
            let top = cy0 + sy0 * 0.5;
            let bottom = snap_value(current_world[1], snap_step).min(top - MIN_SIZE);
            let size_y = top - bottom;
            let ncy = (bottom + top) * 0.5;
            ColliderDragResult {
                size_x: sx0,
                size_y,
                offset_x: ox0,
                offset_y: ncy - py,
            }
        }
        ColliderHandleKind::Radius => {
            let dx = current_world[0] - cx0;
            let dy = current_world[1] - cy0;
            let r = snap_value(dx.hypot(dy), snap_step).max(min_half);
            ColliderDragResult {
                size_x: r * 2.0,
                size_y: r * 2.0,
                offset_x: ox0,
                offset_y: oy0,
            }
        }
    }
}

/// 编辑器拖拽载荷：挂进 `GizmoDragState.collider`，复用同一套按下/移动/松手分发。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderDragPayload {
    /// 被拖实体。
    pub entity: EntityId,
    /// 被拖的是实体上第几个 Collider2D。
    pub comp_index: usize,
    pub kind: ColliderHandleKind,
    pub start: ColliderDragStart,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{EntityKind, Rigidbody2DComp};
    use crate::entity_ui::{CommandHistory, EditorModel};

    /// 构造两个实体：
    /// 1. AABB + Dynamic 刚体，pos=(10,20)，size=4×6，offset=(1,2)；
    /// 2. Circle trigger，pos=(0,0)，size=8×8。
    fn build_world() -> EntityWorld {
        let mut w = EntityWorld::new("collider-gizmo-test");

        let id1 = w.insert("aabb-body", "AabbBody", EntityKind::Sprite);
        {
            let e = w.get_mut(id1).unwrap();
            e.transform.pos = [10.0, 20.0, 0.0];
            e.colliders2d.push(Collider2DComp {
                shape: Collider2DShape::Aabb,
                size_x: 4.0,
                size_y: 6.0,
                offset_x: 1.0,
                offset_y: 2.0,
                ..Collider2DComp::default()
            });
            e.bodies2d.push(Rigidbody2DComp {
                body_type: BodyType2D::Dynamic,
                ..Rigidbody2DComp::default()
            });
        }

        let id2 = w.insert("circle-trigger", "CircleTrigger", EntityKind::Trigger);
        {
            let e = w.get_mut(id2).unwrap();
            e.transform.pos = [0.0, 0.0, 0.0];
            e.colliders2d.push(Collider2DComp {
                shape: Collider2DShape::Circle,
                size_x: 8.0,
                size_y: 8.0,
                offset_x: 0.0,
                offset_y: 0.0,
                is_trigger: true,
                ..Collider2DComp::default()
            });
        }

        w
    }

    /// 所有线段端点的包围盒 `(min_x, min_y, max_x, max_y)`。
    fn seg_bbox(segs: &[(f32, f32, f32, f32)]) -> (f32, f32, f32, f32) {
        let mut mnx = f32::MAX;
        let mut mny = f32::MAX;
        let mut mxx = f32::MIN;
        let mut mxy = f32::MIN;
        for (x1, y1, x2, y2) in segs {
            mnx = mnx.min(*x1).min(*x2);
            mny = mny.min(*y1).min(*y2);
            mxx = mxx.max(*x1).max(*x2);
            mxy = mxy.max(*y1).max(*y2);
        }
        (mnx, mny, mxx, mxy)
    }

    fn find_by_shape<'a>(
        wires: &'a [ColliderWire],
        shape: Collider2DShape,
    ) -> &'a ColliderWire {
        wires
            .iter()
            .find(|w| w.geom.shape == shape)
            .expect("应找到对应形状的碰撞体")
    }

    #[test]
    fn aabb_count_center_bounds_and_body_class() {
        let w = build_world();
        let wires = collect_world(&w, &[], false);
        assert_eq!(wires.len(), 2, "两个实体各一个碰撞体");

        let aabb = find_by_shape(&wires, Collider2DShape::Aabb);
        // 中心 = (10+1, 20+2) = (11,22)；半尺寸 (2,3)。
        assert!((aabb.geom.cx - 11.0).abs() < 1e-6);
        assert!((aabb.geom.cy - 22.0).abs() < 1e-6);
        assert!((aabb.geom.half_x - 2.0).abs() < 1e-6);
        assert!((aabb.geom.half_y - 3.0).abs() < 1e-6);
        assert_eq!(aabb.geom.body, BodyClass::Dynamic);
        assert!(!aabb.geom.trigger);
        assert!(aabb.geom.enabled);

        let segs = segments(&aabb.geom, CIRCLE_SEGMENTS);
        assert_eq!(segs.len(), 4, "AABB 必须是 4 条线段");
        let (mnx, mny, mxx, mxy) = seg_bbox(&segs);
        assert!((mnx - 9.0).abs() < 1e-4, "min_x={mnx}");
        assert!((mny - 19.0).abs() < 1e-4, "min_y={mny}");
        assert!((mxx - 13.0).abs() < 1e-4, "max_x={mxx}");
        assert!((mxy - 25.0).abs() < 1e-4, "max_y={mxy}");
    }

    #[test]
    fn circle_trigger_count_radius_bounds_and_dash_style() {
        let w = build_world();
        let wires = collect_world(&w, &[], true);

        let circle = find_by_shape(&wires, Collider2DShape::Circle);
        assert!((circle.geom.radius - 4.0).abs() < 1e-6, "8x8 圆半径应为 4");
        assert_eq!(circle.geom.cx, 0.0);
        assert_eq!(circle.geom.cy, 0.0);
        assert!(circle.geom.trigger);

        let segs = segments(&circle.geom, CIRCLE_SEGMENTS);
        assert_eq!(
            segs.len(),
            CIRCLE_SEGMENTS,
            "圆按 {CIRCLE_SEGMENTS} 段离散"
        );
        let (mnx, mny, mxx, mxy) = seg_bbox(&segs);
        assert!((mnx + 4.0).abs() < 1e-4, "min_x={mnx}");
        assert!((mny + 4.0).abs() < 1e-4, "min_y={mny}");
        assert!((mxx - 4.0).abs() < 1e-4, "max_x={mxx}");
        assert!((mxy - 4.0).abs() < 1e-4, "max_y={mxy}");

        // Play 态触发器仍保持洋红虚线（触发器优先级高于刚体配色）。
        let st = style_for(&circle.geom, false, true);
        assert!(st.dashed, "trigger 必须虚线");
        assert_eq!(st.color, rgb(232, 107, 242));
        assert_eq!(st.alpha, 210);
    }

    #[test]
    fn selected_highlights_and_disabled_dims() {
        let g = ColliderGeom {
            shape: Collider2DShape::Aabb,
            cx: 0.0,
            cy: 0.0,
            half_x: 1.0,
            half_y: 1.0,
            radius: 1.0,
            trigger: false,
            enabled: true,
            body: BodyClass::None,
        };

        let normal = style_for(&g, false, false);
        assert!(!normal.corners);
        assert_eq!(normal.thickness, 1.0);
        assert_eq!(normal.alpha, 120);

        let sel = style_for(&g, true, false);
        assert!(sel.corners, "选中必须画四角标记");
        assert_eq!(sel.thickness, 1.6);
        assert_eq!(sel.alpha, 255);
        // 提亮后每个通道都不小于原色。
        let (r0, g0, b0) = channels(normal.color);
        let (r1, g1, b1) = channels(sel.color);
        assert!(r1 >= r0 && g1 >= g0 && b1 >= b0, "选中色应向白提亮");

        let mut disabled = g;
        disabled.enabled = false;
        let ds = style_for(&disabled, true, false);
        assert!(!ds.corners, "禁用体即使选中也不画角标");
        assert_eq!(ds.alpha, 70);
        assert!(!ds.dashed);
    }

    #[test]
    fn play_body_type_color_table() {
        let base = ColliderGeom {
            shape: Collider2DShape::Aabb,
            cx: 0.0,
            cy: 0.0,
            half_x: 1.0,
            half_y: 1.0,
            radius: 1.0,
            trigger: false,
            enabled: true,
            body: BodyClass::Dynamic,
        };
        assert_eq!(style_for(&base, false, true).color, rgb(99, 230, 145));

        let mut kin = base;
        kin.body = BodyClass::Kinematic;
        assert_eq!(style_for(&kin, false, true).color, rgb(98, 176, 255));

        let mut sta = base;
        sta.body = BodyClass::Static;
        assert_eq!(style_for(&sta, false, true).color, rgb(154, 164, 184));

        let mut none = base;
        none.body = BodyClass::None;
        assert_eq!(
            style_for(&none, false, true).color,
            rgb(154, 164, 184),
            "无刚体的静态碰撞体按灰处理"
        );

        // Edit 态不按刚体类型变色，统一常态青灰。
        assert_eq!(style_for(&base, false, false).color, rgb(127, 182, 200));
    }

    #[test]
    fn dash_polyline_steps_by_screen_pixels() {
        // 10px 水平线段，dash=3/gap=3：[0,3) 实、[3,6) 空、[6,9) 实、[9,10) 空。
        let pts = [[0.0, 0.0], [10.0, 0.0]];
        let dashes = dash_polyline(&pts, false, 3.0, 3.0);
        assert_eq!(dashes.len(), 2, "应切成 2 段实线：{dashes:?}");
        assert!((dashes[0].0 - 0.0).abs() < 1e-6);
        assert!((dashes[0].2 - 3.0).abs() < 1e-6);
        assert!((dashes[1].0 - 6.0).abs() < 1e-6);
        assert!((dashes[1].2 - 9.0).abs() < 1e-6);
        // y 坐标保持不变。
        assert_eq!(dashes[0].1, 0.0);
        assert_eq!(dashes[0].3, 0.0);
    }

    #[test]
    fn collect_world_marks_selection_and_skips_hidden() {
        let mut w = build_world();
        let id1 = w
            .entities
            .iter()
            .find(|e| e.colliders2d.iter().any(|c| c.shape == Collider2DShape::Aabb))
            .unwrap()
            .id;

        let selected = collect_world(&w, &[id1], false);
        let aabb = find_by_shape(&selected, Collider2DShape::Aabb);
        assert!(aabb.selected);
        let circle = find_by_shape(&selected, Collider2DShape::Circle);
        assert!(!circle.selected);

        // 隐藏实体不收集。
        w.get_mut(id1).unwrap().visible = false;
        let after_hide = collect_world(&w, &[id1], false);
        assert_eq!(after_hide.len(), 1, "隐藏实体的碰撞体不应画出");
        assert_eq!(after_hide[0].geom.shape, Collider2DShape::Circle);
    }

    // ── 拖拽手柄（P0-6「能拖」）─────────────────────────────────────────

    /// 构造一个 pos=(10,20)、size=4×6、offset=(1,2) 的 AABB 起始快照。
    fn aabb_start() -> ColliderDragStart {
        let c = Collider2DComp {
            shape: Collider2DShape::Aabb,
            size_x: 4.0,
            size_y: 6.0,
            offset_x: 1.0,
            offset_y: 2.0,
            ..Collider2DComp::default()
        };
        ColliderDragStart::from_comp([10.0, 20.0], &c, [11.0, 22.0])
    }

    #[test]
    fn handles_geometry_aabb_five_and_circle_two() {
        let g = ColliderGeom {
            shape: Collider2DShape::Aabb,
            cx: 11.0,
            cy: 22.0,
            half_x: 2.0,
            half_y: 3.0,
            radius: 2.0,
            trigger: false,
            enabled: true,
            body: BodyClass::None,
        };
        let h = handles_from_geom(&g);
        assert_eq!(h.len(), 5, "AABB 必须有中心+四边中点共 5 个手柄");
        assert_eq!(h[0].kind, ColliderHandleKind::Center);
        assert!((h[0].world[0] - 11.0).abs() < 1e-6);
        assert!((h[1].world[0] - 9.0).abs() < 1e-6, "左边 x=9");
        assert!((h[2].world[0] - 13.0).abs() < 1e-6, "右边 x=13");
        assert!((h[3].world[1] - 19.0).abs() < 1e-6, "下边 y=19");
        assert!((h[4].world[1] - 25.0).abs() < 1e-6, "上边 y=25");

        let gc = ColliderGeom {
            shape: Collider2DShape::Circle,
            cx: 0.0,
            cy: 0.0,
            half_x: 4.0,
            half_y: 4.0,
            radius: 4.0,
            trigger: true,
            enabled: true,
            body: BodyClass::None,
        };
        let hc = handles_from_geom(&gc);
        assert_eq!(hc.len(), 2, "圆只有中心+半径 2 个手柄");
        assert_eq!(hc[0].kind, ColliderHandleKind::Center);
        assert_eq!(hc[1].kind, ColliderHandleKind::Radius);
        assert!((hc[1].world[0] - 4.0).abs() < 1e-6);

        // 屏幕命中：最近点优先，超出容差不命中。
        let screen: Vec<(ColliderHandleKind, [f32; 2])> =
            h.iter().map(|x| (x.kind, x.world)).collect();
        assert_eq!(
            hit_handle(&screen, [13.5, 22.0], 8.0),
            Some(ColliderHandleKind::Right)
        );
        assert_eq!(hit_handle(&screen, [100.0, 100.0], 8.0), None);
    }

    #[test]
    fn drag_right_edge_keeps_left_fixed_and_links_offset() {
        let s = aabb_start();
        // 右边从 x=13 拖到 x=15（无吸附）；左边固定在 9。
        let r = apply_handle_drag(ColliderHandleKind::Right, &s, [15.0, 22.0], None);
        assert!((r.size_x - 6.0).abs() < 1e-5, "宽应为 15-9=6，实际 {}", r.size_x);
        assert!((r.size_y - 6.0).abs() < 1e-5, "高不变");
        // 新中心=(9+15)/2=12；offset_x=12-10=2（联动），offset_y 不变=2。
        assert!((r.offset_x - 2.0).abs() < 1e-5, "offset_x 应联动为 2，实际 {}", r.offset_x);
        assert!((r.offset_y - 2.0).abs() < 1e-5);

        // 左边拖拽：右边固定 13，左边拖到 7 → 宽 6，中心 10，offset_x=0。
        let rl = apply_handle_drag(ColliderHandleKind::Left, &s, [7.0, 22.0], None);
        assert!((rl.size_x - 6.0).abs() < 1e-5);
        assert!((rl.offset_x - 0.0).abs() < 1e-5, "offset_x 应为 0，实际 {}", rl.offset_x);

        // 上边拖拽：下边固定 19，上边到 27 → 高 8，中心 23，offset_y=3。
        let rt = apply_handle_drag(ColliderHandleKind::Top, &s, [11.0, 27.0], None);
        assert!((rt.size_y - 8.0).abs() < 1e-5);
        assert!((rt.offset_y - 3.0).abs() < 1e-5);
        assert!((rt.size_x - 4.0).abs() < 1e-5, "宽不变");
    }

    #[test]
    fn drag_center_only_changes_offset() {
        let s = aabb_start();
        // 鼠标从 (11,22) 移到 (13,25)：中心增量 (2,3)，size 不变。
        let r = apply_handle_drag(ColliderHandleKind::Center, &s, [13.0, 25.0], None);
        assert!((r.size_x - 4.0).abs() < 1e-5);
        assert!((r.size_y - 6.0).abs() < 1e-5);
        // 新中心 (13,25)，offset = 中心 - pos(10,20) = (3,5)。
        assert!((r.offset_x - 3.0).abs() < 1e-5, "offset_x={}", r.offset_x);
        assert!((r.offset_y - 5.0).abs() < 1e-5, "offset_y={}", r.offset_y);
    }

    #[test]
    fn drag_radius_sets_equal_size_and_keeps_offset() {
        let c = Collider2DComp {
            shape: Collider2DShape::Circle,
            size_x: 8.0,
            size_y: 8.0,
            offset_x: 1.0,
            offset_y: 2.0,
            ..Collider2DComp::default()
        };
        // 圆心世界 (11,22)，鼠标拖到 (17,22) → r=6。
        let s = ColliderDragStart::from_comp([10.0, 20.0], &c, [11.0, 22.0]);
        let r = apply_handle_drag(ColliderHandleKind::Radius, &s, [17.0, 22.0], None);
        assert!((r.size_x - 12.0).abs() < 1e-5);
        assert!((r.size_y - 12.0).abs() < 1e-5, "圆两轴必须等长");
        assert!((r.offset_x - 1.0).abs() < 1e-5, "半径拖拽不改 offset");
        assert!((r.offset_y - 2.0).abs() < 1e-5);
    }

    #[test]
    fn snap_default_on_and_ctrl_detaches() {
        let s = aabb_start();
        // 默认吸附步长 0.25：右边 13.1 吸到 13.0（对边固定，宽仍为 4）。
        let snapped = apply_handle_drag(ColliderHandleKind::Right, &s, [13.1, 22.0], Some(0.25));
        assert!((snapped.size_x - 4.0).abs() < 1e-5, "吸附后宽=4，实际 {}", snapped.size_x);
        // Ctrl 脱离（None）：保留 13.1，宽 4.1。
        let free = apply_handle_drag(ColliderHandleKind::Right, &s, [13.1, 22.0], None);
        assert!((free.size_x - 4.1).abs() < 1e-5, "脱吸附宽=4.1，实际 {}", free.size_x);
    }

    #[test]
    fn one_drag_checkpoint_is_one_undo_step() {
        // 模拟编辑器：首次实际移动 checkpoint 一次，拖动期间多帧只改内存，
        // 松手 commit（清 redo）。Ctrl+Z 一次回到拖动前。
        let mut model = EditorModel::new("undo-drag");
        let id = model
            .world
            .insert("e", "E", EntityKind::Sprite);
        {
            let e = model.world.get_mut(id).unwrap();
            e.transform.pos = [10.0, 20.0, 0.0];
            e.colliders2d.push(Collider2DComp {
                shape: Collider2DShape::Aabb,
                size_x: 4.0,
                size_y: 6.0,
                offset_x: 1.0,
                offset_y: 2.0,
                ..Collider2DComp::default()
            });
        }

        let mut history = CommandHistory::default();
        let start = ColliderDragStart::from_comp(
            [10.0, 20.0],
            &model.world.get(id).unwrap().colliders2d[0],
            [11.0, 22.0],
        );

        // 第 1 帧：发生变化 → checkpoint（压入拖动前快照）。
        let r1 = apply_handle_drag(ColliderHandleKind::Right, &start, [15.0, 22.0], None);
        history.checkpoint(model.clone());
        {
            let c = &mut model.world.get_mut(id).unwrap().colliders2d[0];
            c.size_x = r1.size_x;
            c.offset_x = r1.offset_x;
        }
        // 第 2、3 帧：继续拖，不再 checkpoint（与 editor 的 committed 门控一致）。
        for wx in [16.0, 17.0] {
            let r = apply_handle_drag(ColliderHandleKind::Right, &start, [wx, 22.0], None);
            let c = &mut model.world.get_mut(id).unwrap().colliders2d[0];
            c.size_x = r.size_x;
            c.offset_x = r.offset_x;
        }
        // 松手：commit 只清 redo。
        history.commit();

        assert!(history.can_undo(), "一次拖拽后应可撤销");
        assert!(history.undo(&mut model), "Ctrl+Z 应成功");
        let c = &model.world.get(id).unwrap().colliders2d[0];
        assert!((c.size_x - 4.0).abs() < 1e-5, "撤销后宽回到 4，实际 {}", c.size_x);
        assert!((c.offset_x - 1.0).abs() < 1e-5, "撤销后 offset_x 回到 1");
        // 只有一步：再撤销应为 false（没有更早的快照）。
        assert!(!history.undo(&mut model), "一次拖拽只能压一步撤销");
    }

    /// 端到端几何取证（2026-12-15 线框不可见缺陷）：
    /// 用与编辑器 2D 视口完全相同的参数（1180×800 窗口、中心视口
    /// (213,64,735,628)、ortho half_h=4、eye=(0,0,10)）发布投影快照，
    /// 再走 `collect_world → polyline → world_to_screen` 整条链。
    ///
    /// 断言：
    /// 1. 收集结果非空（2 个碰撞体，选中态正确）；
    /// 2. 每个顶点 visible=1 且落在视口矩形内（没有被裁到屏幕外）；
    /// 3. 世界原点实体精确投到视口中心；
    /// 4. DragDemo(-1.7,2.3) 1.2×1.2 的屏幕中心/边长是确定数字
    ///    （约 (447.0,197.5)、94.2px），防止投影口径漂移后静默错位。
    #[test]
    fn collect_project_keeps_wires_on_screen_with_fixed_numbers() {
        use becf_core::math::{Mat4, Vec3};

        let _lock = crate::projection::TEST_LOCK.lock().unwrap();
        crate::projection::clear();

        // 与 app.rs 1180×800 布局下的中心视口一致（left≈213/right≈948/top≈64/bottom≈692）。
        let vp = Rect::new(213.0, 64.0, 735.0, 628.0);
        let fb_w = 1180.0_f32;
        let fb_h = 800.0_f32;
        let half_h = 4.0_f32;

        let mut world = EntityWorld::new("wire-projection");
        let center_id = world.insert("center", "Center", EntityKind::Sprite);
        {
            let e = world.get_mut(center_id).unwrap();
            e.transform.pos = [0.0, 0.0, 0.0];
            e.colliders2d.push(Collider2DComp {
                size_x: 2.0,
                size_y: 2.0,
                ..Collider2DComp::default()
            });
        }
        let drag_id = world.insert("DragDemo", "DragDemo", EntityKind::Sprite);
        {
            let e = world.get_mut(drag_id).unwrap();
            e.transform.pos = [-1.7, 2.3, 0.0];
            e.colliders2d.push(Collider2DComp {
                size_x: 1.2,
                size_y: 1.2,
                ..Collider2DComp::default()
            });
        }

        // 复刻 editor_render::draw_with_projection 的 2D 正交 MVP + viewport 烘入。
        let aspect = vp.w / vp.h;
        let proj = Mat4::orthographic(half_h * aspect, half_h, 0.05, 12000.0);
        let view = Mat4::look_at(
            Vec3::new(0.0, 0.0, 10.0),
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::UP,
        );
        let mut mvp = proj.mul(&view);
        crate::editor_render::viewport_matrix(&mut mvp, vp, fb_w, fb_h);
        crate::projection::publish(mvp, vp, fb_w, fb_h, 2, 0.05, 12000.0);

        let snap = crate::projection::current().expect("发布后快照必须为 Some");
        assert_eq!(snap.dim, 2);

        let wires = collect_world(&world, &[drag_id], false);
        assert_eq!(wires.len(), 2, "两个实体各一个碰撞体，收集必须非空");
        let drag = wires
            .iter()
            .find(|w| w.entity_id == drag_id.as_u64())
            .expect("DragDemo wire 必须存在");
        assert!(drag.selected, "选中实体的 wire 必须标记 selected");
        assert!(!wires[0].selected || wires[0].entity_id != drag_id.as_u64());

        let vx = vp.x as f64;
        let vy = vp.y as f64;
        let vr = vp.right() as f64;
        let vb = vp.bottom() as f64;
        let vcx = (vp.x + vp.w * 0.5) as f64;
        let vcy = (vp.y + vp.h * 0.5) as f64;

        // 逐顶点投影：visible=1 且在视口内（留 1px 浮点余量）。
        for w in &wires {
            let pts = polyline(&w.geom, CIRCLE_SEGMENTS);
            assert!(pts.len() >= 4, "AABB 至少 4 点");
            for p in &pts {
                let s = crate::projection::world_to_screen(&snap, [p[0], p[1], 0.0]);
                assert_eq!(s[2], 1.0, "点 ({},{}) 必须在裁剪体内", p[0], p[1]);
                assert!(
                    s[0] >= vx - 1.0 && s[0] <= vr + 1.0,
                    "x={} 越出视口 [{},{}]",
                    s[0],
                    vx,
                    vr
                );
                assert!(
                    s[1] >= vy - 1.0 && s[1] <= vb + 1.0,
                    "y={} 越出视口 [{},{}]",
                    s[1],
                    vy,
                    vb
                );
            }
        }

        // 世界原点 → 视口中心 (580.5, 378.0)。
        let c0 = crate::projection::world_to_screen(&snap, [0.0, 0.0, 0.0]);
        assert!((c0[0] - vcx).abs() < 0.5, "中心 x={}", c0[0]);
        assert!((c0[1] - vcy).abs() < 0.5, "中心 y={}", c0[1]);

        // DragDemo 屏幕包围盒：中心约 (447.0,197.5)，边长约 94.2px。
        let pts = polyline(&drag.geom, CIRCLE_SEGMENTS);
        let mut mnx = f32::MAX;
        let mut mny = f32::MAX;
        let mut mxx = f32::MIN;
        let mut mxy = f32::MIN;
        for p in &pts {
            let s = crate::projection::world_to_screen(&snap, [p[0], p[1], 0.0]);
            let x = s[0] as f32;
            let y = s[1] as f32;
            mnx = mnx.min(x);
            mny = mny.min(y);
            mxx = mxx.max(x);
            mxy = mxy.max(y);
        }
        let cx = (mnx + mxx) * 0.5;
        let cy = (mny + mxy) * 0.5;
        let wpx = mxx - mnx;
        let hpx = mxy - mny;
        println!(
            "[wire-projection] DragDemo screen bbox=({mnx:.1},{mny:.1})-({mxx:.1},{mxy:.1}) \
             center=({cx:.1},{cy:.1}) size={wpx:.1}x{hpx:.1}px"
        );
        assert!((cx - 447.0).abs() < 1.5, "DragDemo 中心 x={cx}");
        assert!((cy - 197.5).abs() < 1.5, "DragDemo 中心 y={cy}");
        assert!((wpx - 94.2).abs() < 1.5, "宽 {wpx}px 应≈94.2");
        assert!((hpx - 94.2).abs() < 1.5, "高 {hpx}px 应≈94.2");

        crate::projection::clear();
    }
}
