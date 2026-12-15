//! 场景 UI 运行时（Canvas-first，2026-12-13）。
//!
//! 与 `ui.rs`（编辑器 immediate-mode UI）**完全分开**：这里只处理**场景实体上的 UI**。
//! 数据只有一份：[`UiComp`]（`widget=canvas` 是树根，其余是 Graphic）。
//!
//! 三种 Canvas 模式（Unity 语义）：
//! - `overlay`：不依赖相机，按视口整幅布局；
//! - `screen_space_camera`：**只绑定相机引用**（`UiComp.camera` = 相机实体 `scene_id`），
//!   在该相机视口内按屏幕坐标布局；不把 Canvas 变成相机子级；
//! - `world_space`：Canvas 是 3D 平面，位置/朝向来自实体 `Transform`，可挂相机/模型子级。
//!
//! 布局公式（全引擎唯一实现）：
//! ```text
//! a_min = P.xy + anchor      * P.size
//! a_max = P.xy + anchor_max  * P.size
//! S     = (a_max - a_min) + sizeDelta        // size
//! R     = a_min + (a_max - a_min) * pivot
//! L     = R + pos - S * pivot
//! ```
//! UI 坐标原点在**左下、y 向上**（同 Unity）；绘制时翻成帧缓冲坐标（y 向下）。
//!
//! 本模块无 IO、无全局状态：布局/绘制/命中都是纯函数，编辑器、Play、无头共用。

use becf_core::color::{self, Color};
use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Mat4, Rect, Vec2, Vec3};
use becf_core::text::FontSet;

use crate::entity::{CanvasMode, EntityId, EntityWorld, UiComp, UiWidget};
use crate::scene_meta::CameraView;

/// 一帧布局的结果（Canvas + 每个 UI 节点）。
#[derive(Clone, Debug, Default)]
pub struct UiFrame {
    pub viewport: Rect,
    /// 当前活动相机（Play/无头传入；None = 没有相机，world/camera 模式不画）。
    pub active_camera: Option<EntityId>,
    pub canvases: Vec<UiCanvasFrame>,
    /// 绘制顺序（先画 → 后画）。
    pub nodes: Vec<UiNodeFrame>,
    /// 本帧指针状态（Button 三态着色用；不参与布局）。
    pub pointer: UiPointer,
    pub log: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct UiCanvasFrame {
    pub entity: EntityId,
    pub name: String,
    pub mode: CanvasMode,
    pub camera: String,
    pub sorting_order: i32,
    /// 本帧是否绘制（false 时 `skip_reason` 说明原因）。
    pub visible: bool,
    pub skip_reason: Option<String>,
    /// 屏幕矩形（px，y 向下）。
    pub viewport: Rect,
    pub node_count: usize,
    /// World 模式的画布中心（世界坐标），诊断/日志用。
    pub world_center: Option<[f32; 3]>,
}

#[derive(Clone, Debug)]
pub struct UiNodeFrame {
    pub entity: EntityId,
    pub name: String,
    pub canvas: EntityId,
    /// 屏幕矩形（px，y 向下）；World 模式为透视投影后的包围矩形。
    pub rect: Rect,
    /// 布局矩形（UI 坐标，y 向上）。
    pub ui_rect: Rect,
    pub widget: UiWidget,
    pub text: String,
    pub color: u32,
    pub font_size: f32,
    pub layer: i32,
    pub visible: bool,
    pub interactable: bool,
    /// World 模式的节点中心（世界坐标）。
    pub world_center: Option<[f32; 3]>,
    /// 同 Canvas 内的绘制序号（0 起）。
    pub order: usize,
}

/// 指针状态（跨帧保持：按下实体用于判定 click）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiPointer {
    pub hovered: Option<EntityId>,
    pub pressed: Option<EntityId>,
    pub last_down: Option<EntityId>,
    pub clicked: Option<EntityId>,
}

impl UiPointer {
    pub fn clear_click(&mut self) {
        self.clicked = None;
    }

    pub fn is_hovered(&self, id: EntityId) -> bool {
        self.hovered == Some(id)
    }

    pub fn is_pressed(&self, id: EntityId) -> bool {
        self.pressed == Some(id)
    }

    pub fn is_clicked(&self, id: EntityId) -> bool {
        self.clicked == Some(id)
    }
}

/// 把 UI 矩形（左下原点、y 向上）翻成屏幕矩形（左上原点、y 向下）。
pub fn ui_rect_to_screen(vp: Rect, ui: Rect) -> Rect {
    Rect::new(vp.x + ui.x, vp.y + vp.h - (ui.y + ui.h), ui.w, ui.h)
}

/// RectTransform 布局公式（唯一实现）。父矩形 `parent` 用 UI 坐标。
pub fn layout_rect(parent: Rect, u: &UiComp) -> Rect {
    // 兼容旧场景：只写了 `anchor`（没有 anchor_max）时按点锚点处理。
    let amax = if u.anchor_max == [0.0, 0.0] && u.anchor != [0.0, 0.0] {
        u.anchor
    } else {
        u.anchor_max
    };
    let a_min = Vec2::new(
        parent.x + u.anchor[0] * parent.w,
        parent.y + u.anchor[1] * parent.h,
    );
    let a_max = Vec2::new(
        parent.x + amax[0] * parent.w,
        parent.y + amax[1] * parent.h,
    );
    let span = Vec2::new(a_max.x - a_min.x, a_max.y - a_min.y);
    let s = Vec2::new(span.x + u.size[0], span.y + u.size[1]);
    let r = Vec2::new(a_min.x + span.x * u.pivot[0], a_min.y + span.y * u.pivot[1]);
    Rect::new(
        r.x + u.pos[0] - s.x * u.pivot[0],
        r.y + u.pos[1] - s.y * u.pivot[1],
        s.x,
        s.y,
    )
}

/// 是不是 UI 树根。
pub fn is_canvas(u: &UiComp) -> bool {
    u.widget == UiWidget::Canvas
}

/// Canvas 的树根实体判定 + 显式 UI 子树。
fn ui_children(world: &EntityWorld, id: EntityId) -> Vec<EntityId> {
    world
        .get(id)
        .map(|e| {
            e.children
                .iter()
                .copied()
                .filter(|c| {
                    world
                        .get(*c)
                        .map(|ce| !ce.uis.is_empty() || !ce.children.is_empty())
                        .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 解析 Canvas 绑定的相机实体（空 = 活动相机）。
fn resolve_canvas_camera(
    world: &EntityWorld,
    canvas: &UiComp,
    active: Option<&CameraView>,
) -> Option<EntityId> {
    if canvas.camera.trim().is_empty() {
        return active.map(|c| c.entity).or_else(|| {
            world
                .entities
                .iter()
                .find(|e| e.cameras.iter().any(|c| c.main && c.enabled))
                .map(|e| e.id)
        });
    }
    let want = canvas.camera.trim();
    world
        .by_scene_id(want)
        .or_else(|| world.entities.iter().find(|e| e.name == want).map(|e| e.id))
}

fn project_world(cam: &CameraView, vp: Rect, p: [f32; 3]) -> Option<Vec2> {
    let view = Mat4::look_at(
        Vec3::new(cam.eye[0], cam.eye[1], cam.eye[2]),
        Vec3::new(cam.target[0], cam.target[1], cam.target[2]),
        Vec3::new(cam.up[0], cam.up[1], cam.up[2]),
    );
    let aspect = if vp.h > 1e-6 { vp.w / vp.h } else { 1.0 };
    let proj = Mat4::perspective(cam.fov_y, aspect, cam.near, cam.far);
    let m = proj.mul(&view);
    let x = m.m[0][0] * p[0] + m.m[1][0] * p[1] + m.m[2][0] * p[2] + m.m[3][0];
    let y = m.m[0][1] * p[0] + m.m[1][1] * p[1] + m.m[2][1] * p[2] + m.m[3][1];
    let w = m.m[0][3] * p[0] + m.m[1][3] * p[1] + m.m[2][3] * p[2] + m.m[3][3];
    if w <= 1e-5 {
        return None;
    }
    let ndc_x = x / w;
    let ndc_y = y / w;
    Some(Vec2::new(
        vp.x + (ndc_x * 0.5 + 0.5) * vp.w,
        vp.y + (1.0 - (ndc_y * 0.5 + 0.5)) * vp.h,
    ))
}

/// 一帧布局。`camera` 为当前视口相机（Play/无头），`viewport` 为游戏视图矩形。
pub fn layout(world: &EntityWorld, viewport: Rect, camera: Option<&CameraView>) -> UiFrame {
    let mut frame = UiFrame {
        viewport,
        active_camera: camera.map(|c| c.entity),
        ..Default::default()
    };

    // 1) 收集 Canvas（widget=canvas），按 sorting_order 升序，同值按实体顺序。
    let mut canvases: Vec<EntityId> = world
        .entities
        .iter()
        .filter(|e| e.uis.iter().any(is_canvas))
        .map(|e| e.id)
        .collect();
    canvases.sort_by_key(|id| {
        let e = world.get(*id);
        let order = e
            .and_then(|e| e.uis.iter().find(|u| is_canvas(u)))
            .map(|u| u.sorting_order)
            .unwrap_or(0);
        (order, id.as_u64())
    });

    for cid in canvases {
        let Some(e) = world.get(cid) else { continue };
        let Some(cu) = e.uis.iter().find(|u| is_canvas(u)) else {
            continue;
        };
        let mut cf = UiCanvasFrame {
            entity: cid,
            name: e.name.clone(),
            mode: cu.render_mode,
            camera: cu.camera.clone(),
            sorting_order: cu.sorting_order,
            visible: true,
            skip_reason: None,
            viewport,
            node_count: 0,
            world_center: None,
        };

        if !e.active_in_hierarchy(world) {
            cf.visible = false;
            cf.skip_reason = Some("inactive".into());
        } else if !cu.visible {
            cf.visible = false;
            cf.skip_reason = Some("canvas.visible=false".into());
        }

        // 根矩形（UI 坐标）与投影上下文。
        let mut root_ui = Rect::new(0.0, 0.0, viewport.w, viewport.h);
        let mut world_basis: Option<([f32; 3], [f32; 3], [f32; 3], f32)> = None;
        match cu.render_mode {
            CanvasMode::Overlay => {}
            CanvasMode::Camera => {
                let bound = resolve_canvas_camera(world, cu, camera);
                let ok = match (bound, camera) {
                    (Some(b), Some(c)) => b == c.entity,
                    (Some(_), None) => false,
                    (None, _) => false,
                };
                if !ok {
                    cf.visible = false;
                    cf.skip_reason = Some(format!(
                        "camera={:?} 不是当前视口相机（绑定引用不匹配）",
                        cu.camera
                    ));
                }
            }
            CanvasMode::World => {
                let (pos, yaw, _scale) = world
                    .world_transform(cid)
                    .unwrap_or((e.transform.pos, e.transform.yaw, e.transform.scale));
                let s = if cu.size[0].abs() > 1e-6 { cu.size[0] } else { 200.0 };
                let scale = cu.size[1].abs() / s; // 兼容：world 画布 1 单位 = 1 px
                let unit = if cu.font_size > 0.0 { 0.01 } else { 0.01 };
                let _ = scale;
                let (sy, cy) = yaw.sin_cos();
                world_basis = Some((
                    pos,
                    [cy, 0.0, -sy],
                    [0.0, 1.0, 0.0],
                    unit,
                ));
                // Unity World Space Canvas：内容以 RectTransform 中心为原点。
                root_ui = Rect::new(
                    -cu.size[0].max(1.0) * 0.5,
                    -cu.size[1].max(1.0) * 0.5,
                    cu.size[0].max(1.0),
                    cu.size[1].max(1.0),
                );
                if camera.is_none() {
                    cf.visible = false;
                    cf.skip_reason = Some("world 模式需要相机".into());
                } else {
                    cf.world_center = Some(pos);
                }
            }
        }

        // 2) 递归布局 + 生成节点（先序 = 绘制顺序）。
        let mut order = 0usize;
        if cf.visible {
            let mut stack: Vec<(EntityId, Rect)> = ui_children(world, cid)
                .into_iter()
                .rev()
                .map(|c| (c, root_ui))
                .collect();
            // 用递归而不是栈，保证"父先于子"的绘制顺序。
            stack.clear();
            fn walk(
                world: &EntityWorld,
                frame: &mut UiFrame,
                cf: &mut UiCanvasFrame,
                parent_rect: Rect,
                parent: EntityId,
                vp: Rect,
                camera: Option<&CameraView>,
                basis: Option<([f32; 3], [f32; 3], [f32; 3], f32)>,
                order: &mut usize,
            ) {
                for child in ui_children(world, parent) {
                    let Some(ce) = world.get(child) else { continue };
                    if !ce.active_in_hierarchy(world) {
                        continue;
                    }
                    let Some(u) = ce.uis.iter().find(|u| !is_canvas(u)) else {
                        // 纯容器（没有 Ui 组件）：矩形等于父矩形，继续下钻。
                        walk(world, frame, cf, parent_rect, child, vp, camera, basis, order);
                        continue;
                    };
                    let ui_rect = layout_rect(parent_rect, u);
                    let (rect, world_center) = match basis {
                        None => (ui_rect_to_screen(vp, ui_rect), None),
                        Some((pos, right, up, unit)) => {
                            let mut mn = Vec2::new(f32::INFINITY, f32::INFINITY);
                            let mut mx = Vec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
                            let mut ok = true;
                            let mut center_w = [pos[0], pos[1], pos[2]];
                            for (ix, iy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                                let x = (ui_rect.x + ui_rect.w * ix) * unit;
                                let y = (ui_rect.y + ui_rect.h * iy) * unit;
                                let wp = [
                                    pos[0] + right[0] * x + up[0] * y,
                                    pos[1] + right[1] * x + up[1] * y,
                                    pos[2] + right[2] * x + up[2] * y,
                                ];
                                let Some(sp) = camera.and_then(|c| project_world(c, vp, wp)) else {
                                    ok = false;
                                    break;
                                };
                                mn.x = mn.x.min(sp.x);
                                mn.y = mn.y.min(sp.y);
                                mx.x = mx.x.max(sp.x);
                                mx.y = mx.y.max(sp.y);
                            }
                            if ok {
                                let cx = (ui_rect.x + ui_rect.w * 0.5) * unit;
                                let cy = (ui_rect.y + ui_rect.h * 0.5) * unit;
                                center_w = [
                                    pos[0] + right[0] * cx + up[0] * cy,
                                    pos[1] + right[1] * cx + up[1] * cy,
                                    pos[2] + right[2] * cx + up[2] * cy,
                                ];
                                (Rect::new(mn.x, mn.y, mx.x - mn.x, mx.y - mn.y), Some(center_w))
                            } else {
                                (Rect::default(), None)
                            }
                        }
                    };
                    // world 模式的字号按投影比例缩放（GAP-UI-06：包围矩形近似）。
                    let font_size = if basis.is_some() && ui_rect.h.abs() > 1e-6 {
                        (u.font_size * (rect.h / ui_rect.h)).max(1.0)
                    } else {
                        u.font_size
                    };
                    frame.nodes.push(UiNodeFrame {
                        entity: child,
                        name: ce.name.clone(),
                        canvas: cf.entity,
                        rect,
                        ui_rect,
                        widget: u.widget,
                        text: u.text.clone(),
                        color: u.color,
                        font_size,
                        layer: u.layer,
                        visible: u.visible && rect.w > 0.0 && rect.h > 0.0,
                        interactable: u.interactable,
                        world_center,
                        order: *order,
                    });
                    *order += 1;
                    cf.node_count += 1;
                    walk(world, frame, cf, ui_rect, child, vp, camera, basis, order);
                }
            }
            walk(
                world,
                &mut frame,
                &mut cf,
                root_ui,
                cid,
                viewport,
                camera,
                world_basis,
                &mut order,
            );
        }

        frame.log.push(format!(
            "[ui] canvas={} mode={} camera={:?} sort={} visible={} nodes={} vp={:.0},{:.0},{:.0},{:.0}{}",
            cf.name,
            cf.mode.as_str(),
            cf.camera,
            cf.sorting_order,
            cf.visible,
            cf.node_count,
            viewport.x,
            viewport.y,
            viewport.w,
            viewport.h,
            cf.skip_reason
                .as_ref()
                .map(|r| format!(" skip={r}"))
                .unwrap_or_default()
        ));
        frame.canvases.push(cf);
    }

    // 节点按 Canvas 顺序 + layer + order 稳定排序（绘制顺序）。
    // canvases 已按 sorting_order 排好；nodes 里的 canvas 字段用于排序分组。
    let canvas_rank: std::collections::HashMap<u64, usize> = frame
        .canvases
        .iter()
        .enumerate()
        .map(|(i, c)| (c.entity.as_u64(), i))
        .collect();
    frame.nodes.sort_by_key(|n| {
        (
            canvas_rank.get(&n.canvas.as_u64()).copied().unwrap_or(usize::MAX),
            n.layer,
            n.order,
        )
    });

    for n in &frame.nodes {
        frame.log.push(format!(
            "[ui] node={} canvas={} widget={} rect={:.1},{:.1},{:.1},{:.1} text={:?}",
            n.name,
            n.canvas.as_u64(),
            n.widget.as_str(),
            n.rect.x,
            n.rect.y,
            n.rect.w,
            n.rect.h,
            n.text
        ));
    }

    frame
}

/// 命中测试：倒序（最后画的在上面）找第一个可交互按钮。
pub fn hit_test(frame: &UiFrame, point: Vec2) -> Option<EntityId> {
    for n in frame.nodes.iter().rev() {
        if !n.visible || !n.interactable {
            continue;
        }
        if n.widget != UiWidget::Button {
            continue;
        }
        if n.rect.contains(point) {
            return Some(n.entity);
        }
    }
    None
}

/// 更新指针状态（按下/抬起/点击），返回本帧点击实体。
pub fn update_pointer(
    frame: &UiFrame,
    ptr: &mut UiPointer,
    mouse: Vec2,
    mouse_down: bool,
    mouse_pressed: bool,
) -> Option<EntityId> {
    let hit = hit_test(frame, mouse);
    pointer_step(hit, ptr, mouse_down, mouse_pressed)
}

/// 指针状态机（与布局解耦：调用方先命中，再推进状态）。
pub fn pointer_step(
    hit: Option<EntityId>,
    ptr: &mut UiPointer,
    mouse_down: bool,
    mouse_pressed: bool,
) -> Option<EntityId> {
    ptr.hovered = hit;
    ptr.clicked = None;
    if mouse_pressed {
        ptr.last_down = hit;
        ptr.pressed = hit;
    }
    if !mouse_down {
        if let (Some(down), Some(up)) = (ptr.last_down, ptr.hovered) {
            if down == up {
                ptr.clicked = Some(down);
            }
        }
        ptr.last_down = None;
        ptr.pressed = None;
    }
    ptr.clicked
}

/// 绘制一帧 UI。`font` 用于文本；无字体时只画矩形（不 panic）。
pub fn draw(frame: &UiFrame, fb: &mut Framebuffer, font: &mut FontSet) {
    for n in &frame.nodes {
        if !n.visible {
            continue;
        }
        let r = n.rect;
        if r.w <= 0.5 || r.h <= 0.5 {
            continue;
        }
        let c = color::hex(n.color & 0x00FF_FFFF);
        match n.widget {
            UiWidget::Panel | UiWidget::Image => {
                fb.rect_xywh(r.x, r.y, r.w, r.h, c);
            }
            UiWidget::Button => {
                // 三态底色：普通 / 悬停 / 按下（Unity Button 的 Color Tint 简版）。
                let base = if frame.pointer.is_pressed(n.entity) {
                    color::shade(c, 0.35)
                } else if frame.pointer.is_hovered(n.entity) {
                    color::shade(c, 0.85)
                } else {
                    color::shade(c, 0.55)
                };
                fb.rect_xywh(r.x, r.y, r.w, r.h, base);
                fb.rect_xywh(r.x, r.y, r.w, 1.0, c);
                fb.rect_xywh(r.x, r.y + r.h - 1.0, r.w, 1.0, c);
                fb.rect_xywh(r.x, r.y, 1.0, r.h, c);
                fb.rect_xywh(r.x + r.w - 1.0, r.y, 1.0, r.h, c);
                if !n.text.is_empty() {
                    let px = n.font_size;
                    let tw = font.measure(&n.text, px);
                    let tx = r.x + (r.w - tw) * 0.5;
                    let ty = r.y + (r.h - px) * 0.5;
                    font.draw(fb, tx, ty, &n.text, px, color::hex(0x0A1220));
                }
            }
            UiWidget::Text => {
                if !n.text.is_empty() {
                    let ty = r.y + (r.h - n.font_size) * 0.5;
                    font.draw(fb, r.x, ty, &n.text, n.font_size, c);
                }
            }
            UiWidget::Canvas => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{EntityKind, UiComp, UiWidget};

    fn world_with_ui() -> (EntityWorld, EntityId, EntityId) {
        let mut w = EntityWorld::new("ui_test");
        let canvas_id = w.insert("HUD", "HUD", EntityKind::Group);
        {
            let e = w.get_mut(canvas_id).unwrap();
            let mut c = UiComp::default();
            c.widget = UiWidget::Canvas;
            c.render_mode = CanvasMode::Overlay;
            e.uis.push(c);
        }
        let text_id = w.insert("Score", "Score", EntityKind::Group);
        {
            let e = w.get_mut(text_id).unwrap();
            let mut t = UiComp::default();
            t.widget = UiWidget::Text;
            t.anchor = [0.0, 1.0];
            t.anchor_max = [0.0, 1.0];
            t.pivot = [0.0, 1.0];
            t.pos = [24.0, -24.0];
            t.size = [200.0, 40.0];
            t.text = "分数 0".into();
            e.uis.push(t);
        }
        w.set_parent(text_id, Some(canvas_id));
        (w, canvas_id, text_id)
    }

    #[test]
    fn layout_point_anchor_top_left() {
        let (w, _c, _t) = world_with_ui();
        let vp = Rect::new(0.0, 0.0, 1280.0, 720.0);
        let frame = layout(&w, vp, None);
        let n = frame.nodes.iter().find(|n| n.name == "Score").unwrap();
        // 点锚点在父矩形左上角；pivot 左上 → UI 坐标 y=656，翻成屏幕坐标 y=24（距顶 24px）。
        assert!((n.rect.x - 24.0).abs() < 0.01, "{:?}", n.rect);
        assert!((n.rect.y - 24.0).abs() < 0.01, "{:?}", n.rect);
        assert!((n.ui_rect.y - (720.0 - 24.0 - 40.0)).abs() < 0.01, "{:?}", n.ui_rect);
        assert_eq!(frame.canvases[0].node_count, 1);
        // overlay 无相机也应绘制
        assert!(frame.nodes[0].visible);
    }

    #[test]
    fn screen_space_camera_requires_bound_camera() {
        let (mut w, cid, _t) = world_with_ui();
        let cam = w.insert("Main Camera", "Main Camera", EntityKind::Group);
        {
            let e = w.get_mut(cam).unwrap();
            e.cameras.push(crate::entity::CameraComp::default());
        }
        w.get_mut(cid).unwrap().uis[0].camera = "Main Camera".into();
        w.get_mut(cid).unwrap().uis[0].render_mode = CanvasMode::Camera;
        let vp = Rect::new(0.0, 0.0, 1280.0, 720.0);
        let view = CameraView::from_entity(
            w.get(cam).unwrap(),
            0,
            [0.0, 2.0, -8.0],
            0.0,
            vp.w / vp.h,
        )
        .unwrap();
        let frame = layout(&w, vp, Some(&view));
        assert!(frame.canvases[0].visible, "{:?}", frame.canvases[0]);
        let other = CameraView { entity: EntityId::from_u64(999), ..view };
        let frame = layout(&w, vp, Some(&other));
        assert!(!frame.canvases[0].visible);
    }

    #[test]
    fn stretch_anchor_fills_parent() {
        let mut u = UiComp::default();
        u.anchor = [0.0, 0.0];
        u.anchor_max = [1.0, 1.0];
        u.pivot = [0.5, 0.5];
        u.size = [0.0, 0.0];
        let r = layout_rect(Rect::new(0.0, 0.0, 100.0, 50.0), &u);
        assert!((r.w - 100.0).abs() < 1e-4 && (r.h - 50.0).abs() < 1e-4);
        assert!(r.x.abs() < 1e-4 && r.y.abs() < 1e-4);
    }

    #[test]
    fn hit_test_prefers_last_drawn_button() {
        let frame = UiFrame {
            viewport: Rect::new(0.0, 0.0, 100.0, 100.0),
            active_camera: None,
            canvases: Vec::new(),
            nodes: vec![
                UiNodeFrame {
                    entity: EntityId::from_u64(1),
                    name: "A".into(),
                    canvas: EntityId::from_u64(0),
                    rect: Rect::new(0.0, 0.0, 50.0, 50.0),
                    ui_rect: Rect::default(),
                    widget: UiWidget::Button,
                    text: String::new(),
                    color: 0xFFFFFF,
                    font_size: 12.0,
                    layer: 0,
                    visible: true,
                    interactable: true,
                    world_center: None,
                    order: 0,
                },
                UiNodeFrame {
                    entity: EntityId::from_u64(2),
                    name: "B".into(),
                    canvas: EntityId::from_u64(0),
                    rect: Rect::new(10.0, 10.0, 50.0, 50.0),
                    ui_rect: Rect::default(),
                    widget: UiWidget::Button,
                    text: String::new(),
                    color: 0xFFFFFF,
                    font_size: 12.0,
                    layer: 0,
                    visible: true,
                    interactable: true,
                    world_center: None,
                    order: 1,
                },
            ],
            log: Vec::new(),
            pointer: UiPointer::default(),
        };
        assert_eq!(
            hit_test(&frame, Vec2::new(20.0, 20.0)),
            Some(EntityId::from_u64(2))
        );
    }
}
