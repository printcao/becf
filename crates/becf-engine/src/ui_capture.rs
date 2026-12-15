//! 无头 UI 抓帧：`becf.exe --ui-capture <json>`。
//!
//! 目的：把"Canvas 三模式 / 脚本驱动文本 / 相机绑定 HUD / `.bscene` 重开"变成
//! **可回归的证据**——不建窗口、不建 GL，CPU 2D 直接画进帧缓冲并写 PNG。
//!
//! 命令脚本（UTF-8 JSON；相对路径按本文件目录解析）：
//! ```json
//! {
//!   "name": "ui_demo",
//!   "scene": "scenes/ui_demo.bscene",
//!   "base": ".",                       // 脚本相对路径根（默认=本文件目录）
//!   "width": 1280, "height": 720,      // 视口（默认 1280×720）
//!   "camera": "Game Camera",           // UI 视口相机（空=场景主相机）
//!   "frames": 30, "dt": 0.0166667,     // Play 帧数与步长
//!   "play": true,                      // 是否进 Play 跑脚本（默认 true）
//!   "shots": [
//!     {"path":"logs/ui/overlay.png","label":"overlay","at":0},
//!     {"path":"logs/ui/camera.png","label":"camera","at":5,
//!      "camera_pos":[0,3,-8],"camera_yaw":0.0},
//!     {"path":"logs/ui/world.png","label":"world","at":10,
//!      "camera_pos":[4,3,-6],"camera_yaw":-0.5,"click":[640,360]}
//!   ],
//!   "save": "logs/ui/ui_demo.saved.bscene",  // 可选：存盘（含运行期对象）
//!   "report": "logs/ui/ui_capture.json"      // 可选：布局/节点/日志 JSON
//! }
//! ```
//!
//! 不做的事：GPU 3D 绘制、编辑器 chrome、输入设备（鼠标用 `shots[].click` 合成）。

use std::path::{Path, PathBuf};

use becf_core::color::{self, Color};
use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Rect, Vec2};
use becf_core::text::FontSet;
use becf_json::{parse, Json};

use crate::entity::{CanvasMode, EntityId, UiWidget};
use crate::scene_meta::CameraView;
use crate::scene_runtime::SceneRuntime;

#[derive(Clone, Debug, Default)]
pub struct UiCaptureReport {
    pub scene_name: String,
    /// 帧背景来源：`sky`（场景默认天空盒）/ `fallback:0xRRGGBB`（纯色回退）。
    pub background: String,
    pub frames: usize,
    pub canvases: usize,
    pub nodes: usize,
    pub pngs: Vec<PathBuf>,
    pub report_path: Option<PathBuf>,
    pub save_path: Option<PathBuf>,
    /// `.bscene` 存盘→回读后 UI 组件个数（None = 没做往返）
    pub reload_ui_entities: Option<usize>,
    pub reload_canvases: Option<usize>,
    pub log: Vec<String>,
}

/// 无天空盒时的纯色底（旧行为，保持抓帧可对比）。
pub const FALLBACK_BG: u32 = 0x0B0E16;

/// 帧背景来源（写进日志/JSON，便于人眼确认"到底画没画天空盒"）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundKind {
    /// 场景默认天空盒（procedural / solid；cubemap 未实现时按其内部回退）。
    Sky,
    /// `sky mode none` 或没有相机时：纯色底（等价 Unity "no skybox" 的清屏色）。
    Clear(u32),
}

impl BackgroundKind {
    pub fn label(self) -> String {
        match self {
            BackgroundKind::Sky => "sky".into(),
            BackgroundKind::Clear(c) => format!("clear:{c:#08X}"),
        }
    }
}

/// 帧背景：**场景默认天空盒**优先（[`crate::skybox`]，与编辑器视口同一个设置与取色函数），
/// 只有 `sky mode none` / 没有可用相机时才回退纯色。
///
/// 这是无头抓帧里**唯一**铺背景的地方；GPU 侧 `skybox::draw_skybox` 与这里的
/// `skybox::draw_skybox_cpu` 共用 `skybox::sky_color_at`，不是两套天空。
fn paint_background(
    fb: &mut Framebuffer,
    vp: Rect,
    world: &crate::entity::EntityWorld,
    cam: Option<&CameraView>,
    project_root: Option<&Path>,
) -> (BackgroundKind, crate::skybox::SkyStats) {
    let sky = &world.sky;
    if let Some(cam) = cam {
        if sky.mode != crate::skybox::SkyboxMode::None {
            let stats = crate::skybox::draw_skybox_cpu(fb, sky, cam, vp, project_root);
            return (BackgroundKind::Sky, stats);
        }
    }
    fb.clear(color::hex(FALLBACK_BG));
    (
        BackgroundKind::Clear(FALLBACK_BG),
        crate::skybox::SkyStats {
            mode: crate::skybox::SkyboxMode::None,
            ..Default::default()
        },
    )
}

fn rel(base: &Path, s: &str) -> PathBuf {
    let p = PathBuf::from(s);
    if p.is_absolute() {
        p
    } else {
        base.join(p)
    }
}

fn num(j: Option<&Json>) -> Option<f32> {
    j.and_then(|v| v.as_f64()).map(|v| v as f32)
}

fn vec3(j: Option<&Json>) -> Option<[f32; 3]> {
    let a = j?.as_arr()?;
    if a.len() < 3 {
        return None;
    }
    Some([
        a[0].as_f64()? as f32,
        a[1].as_f64()? as f32,
        a[2].as_f64()? as f32,
    ])
}

/// 3D 参考网格（证明 world canvas 的投影与相机变化是真实的，不是贴图）。
fn draw_grid(fb: &mut Framebuffer, vp: Rect, cam: &CameraView, half: f32, step: f32) {
    let line = color::hex(0x2A3550);
    let axis = color::hex(0x4A6A9A);
    let mut x = -half;
    while x <= half + 1e-3 {
        let a = project(vp, cam, [x, 0.0, -half]);
        let b = project(vp, cam, [x, 0.0, half]);
        if let (Some(a), Some(b)) = (a, b) {
            fb.line(a, b, if x.abs() < 1e-3 { axis } else { line });
        }
        let a = project(vp, cam, [-half, 0.0, x]);
        let b = project(vp, cam, [half, 0.0, x]);
        if let (Some(a), Some(b)) = (a, b) {
            fb.line(a, b, if x.abs() < 1e-3 { axis } else { line });
        }
        x += step;
    }
}

fn project(vp: Rect, cam: &CameraView, p: [f32; 3]) -> Option<Vec2> {
    let m = becf_core::math::Mat4::perspective(
        cam.fov_y,
        if vp.h > 1e-6 { vp.w / vp.h } else { 1.0 },
        cam.near,
        cam.far,
    )
    .mul(&becf_core::math::Mat4::look_at(
        becf_core::math::Vec3::new(cam.eye[0], cam.eye[1], cam.eye[2]),
        becf_core::math::Vec3::new(cam.target[0], cam.target[1], cam.target[2]),
        becf_core::math::Vec3::new(cam.up[0], cam.up[1], cam.up[2]),
    ));
    let x = m.m[0][0] * p[0] + m.m[1][0] * p[1] + m.m[2][0] * p[2] + m.m[3][0];
    let y = m.m[0][1] * p[0] + m.m[1][1] * p[1] + m.m[2][1] * p[2] + m.m[3][1];
    let w = m.m[0][3] * p[0] + m.m[1][3] * p[1] + m.m[2][3] * p[2] + m.m[3][3];
    if w <= 1e-5 {
        return None;
    }
    Some(Vec2::new(
        vp.x + (x / w * 0.5 + 0.5) * vp.w,
        vp.y + (0.5 - y / w * 0.5) * vp.h,
    ))
}

fn resolve_camera(world: &crate::entity::EntityWorld, name: &str) -> Option<EntityId> {
    if name.trim().is_empty() {
        return crate::scene_meta::active_scene_camera(world).map(|c| c.entity);
    }
    world
        .entities
        .iter()
        .find(|e| e.name == name.trim() && !e.cameras.is_empty())
        .map(|e| e.id)
}

pub fn run_file(path: &Path) -> Result<UiCaptureReport, String> {
    let src = std::fs::read_to_string(path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let spec = parse(&src).map_err(|e| format!("JSON 解析失败：{e}"))?;
    let spec_dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();

    let scene_rel = spec
        .get("scene")
        .and_then(Json::as_str)
        .ok_or("缺少 scene（.bscene 路径）")?;
    let scene_path = rel(&spec_dir, scene_rel);
    let base = spec
        .get("base")
        .and_then(Json::as_str)
        .map(|b| rel(&spec_dir, b))
        .unwrap_or_else(|| spec_dir.clone());

    let width = num(spec.get("width")).unwrap_or(1280.0) as usize;
    let height = num(spec.get("height")).unwrap_or(720.0) as usize;
    let vp = Rect::new(0.0, 0.0, width as f32, height as f32);
    let dt = num(spec.get("dt")).unwrap_or(1.0 / 60.0);
    let frames = num(spec.get("frames")).unwrap_or(30.0).max(0.0) as usize;
    let play = spec.get("play").and_then(Json::as_bool).unwrap_or(true);
    let cam_name = spec.get("camera").and_then(Json::as_str).unwrap_or("");

    let world = crate::scene_io::load_world_from_path(&scene_path)
        .map_err(|e| format!("加载 {} 失败：{e}", scene_path.display()))?;
    let scene_name = world.scene_name.clone();

    let mut rt = SceneRuntime::new(scene_name.clone());
    rt.model.world = world;
    rt.set_script_base(&base);
    rt.set_ui_viewport(vp);
    let cam_id = resolve_camera(&rt.model.world, cam_name);
    rt.set_ui_camera(cam_id);

    let mut report = UiCaptureReport {
        scene_name: scene_name.clone(),
        ..Default::default()
    };
    report
        .log
        .push(format!("[ui] scene={} cam={:?} vp={}x{}", scene_path.display(), cam_id.map(|c| c.as_u64()), width, height));

    // 场景级天空（`.bscene` 的 `sky …` 行已随 scene_io 读入）；捕获脚本可临时改模式做对照帧。
    if let Some(m) = spec.get("sky_mode").and_then(Json::as_str) {
        let mode = crate::skybox::SkyboxMode::parse(m)
            .ok_or_else(|| format!("sky_mode 未知：{m}（procedural|solid|cubemap|none）"))?;
        rt.model.world.sky.mode = mode;
        report
            .log
            .push(format!("[ui] sky_mode 覆盖为 {}（对照帧用）", mode.as_str()));
    }

    if play {
        match rt.play() {            Ok(pr) => report.log.push(format!(
                "[ui] play scripts={} started={} failed={} skipped_disabled={}",
                pr.scripts,
                pr.started,
                pr.failed.len(),
                pr.skipped_disabled
            )),
            Err(e) => report.log.push(format!("[ui] play 失败：{e}")),
        }
    }

    let mut font = FontSet::load_system();
    let shots: Vec<&Json> = spec
        .get("shots")
        .and_then(Json::as_arr)
        .map(|a| a.iter().collect())
        .unwrap_or_default();

    for (si, shot) in shots.iter().enumerate() {
        // 相机覆盖（模拟"相机移动后 HUD 跟随"）。
        let mut cam_view: Option<CameraView> = None;
        if let Some(cid) = rt.ui_camera.or(cam_id) {
            if let Some(pos) = vec3(shot.get("camera_pos")) {
                let yaw = num(shot.get("camera_yaw")).unwrap_or(0.0);
                if let Some(e) = rt.model.world.get_mut(cid) {
                    e.transform.pos = pos;
                    e.transform.yaw = yaw;
                }
            }
            cam_view = crate::scene_meta::entity_camera_views(&rt.model.world, cid)
                .into_iter()
                .next();
        }

        rt.refresh_ui();
        // 合成点击：按下 → 抬起（Button 语义：抬起时命中同一实体才算 click）。
        if let Some(m) = shot.get("click").and_then(Json::as_arr) {
            if m.len() >= 2 {
                let mouse = [
                    m[0].as_f64().unwrap_or(0.0) as f32,
                    m[1].as_f64().unwrap_or(0.0) as f32,
                ];
                rt.ui_pointer_input(mouse, true, true);
                rt.refresh_ui();
                rt.ui_pointer_input(mouse, false, false);
            }
        }
        // 跑一帧脚本（脚本可能改文本/分数），再重新布局。
        if play {
            if let Err(e) = rt.update(dt) {
                report.log.push(format!("[ui] update 失败：{e}"));
            }
        }
        let ui_log = rt.refresh_ui();
        report.log.extend(ui_log);

        let label = shot
            .get("label")
            .and_then(Json::as_str)
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("shot{si}"));
        let png_rel = shot
            .get("path")
            .and_then(Json::as_str)
            .map(|p| rel(&spec_dir, p))
            .unwrap_or_else(|| spec_dir.join(format!("ui_shot_{si}.png")));
        if let Some(parent) = png_rel.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("建目录失败：{e}"))?;
        }

        let mut fb = Framebuffer::new(width, height);
        // 背景只在这里铺：sky pass（就绪后）→ 3D 参考网格 → UI，保证三模式同底。
        let bg = paint_background(&mut fb, vp, &rt.model.world, cam_view.as_ref(), Some(base.as_path()));
        if si == 0 {
            report.background = bg.0.label();
            report
                .log
                .push(format!("[ui] background={}", report.background));
            report.log.push(format!(
                "[ui] sky mode={} tris={} pixels={} fell_back={} fatal={:?}",
                bg.1.mode.as_str(),
                bg.1.tris,
                bg.1.pixels,
                bg.1.fell_back,
                bg.1.fatal
            ));
        }
        if let Some(cam) = cam_view.as_ref() {
            draw_grid(&mut fb, vp, cam, 6.0, 1.0);
        }
        rt.draw_ui(&mut fb, &mut font);

        // 角标：帧号 / 相机 / 命中，便于人眼核对。
        let head = format!(
            "{}  frame={}  cam={:?}  eye=({:.1},{:.1},{:.1})",
            label,
            rt.frame(),
            rt.ui_camera.map(|c| c.as_u64()),
            cam_view.as_ref().map(|c| c.eye[0]).unwrap_or(0.0),
            cam_view.as_ref().map(|c| c.eye[1]).unwrap_or(0.0),
            cam_view.as_ref().map(|c| c.eye[2]).unwrap_or(0.0)
        );
        font.draw(&mut fb, 12.0, height as f32 - 22.0, &head, 13.0, color::hex(0x8FA6C8));

        crate::capture::write_png(&png_rel, width, height, &fb.pixels)?;
        report.pngs.push(png_rel.clone());
        report
            .log
            .push(format!("[ui] shot {label} -> {} frame={}", png_rel.display(), rt.frame()));
    }

    // Play 剩余帧（没写 shot 的帧也要跑，用于脚本计数器推进）。
    if play {
        for _ in 0..frames {
            if let Err(e) = rt.update(dt) {
                report.log.push(format!("[ui] update 失败：{e}"));
                break;
            }
        }
        report.frames = rt.frame() as usize;
    }

    let f = rt.ui_frame();
    report.canvases = f.canvases.len();
    report.nodes = f.nodes.len();
    for c in &f.canvases {
        report.log.push(format!(
            "[ui] canvas {} mode={} sort={} visible={} nodes={} center={:?}",
            c.name,
            c.mode.as_str(),
            c.sorting_order,
            c.visible,
            c.node_count,
            c.world_center
        ));
    }
    for n in &f.nodes {
        report.log.push(format!(
            "[ui] node {} widget={} rect=({:.1},{:.1},{:.1},{:.1}) text={:?}",
            n.name,
            n.widget.as_str(),
            n.rect.x,
            n.rect.y,
            n.rect.w,
            n.rect.h,
            n.text
        ));
    }

    // 可选：运行期场景存盘（含脚本创建的对象）。
    if let Some(save) = spec.get("save").and_then(Json::as_str) {
        let p = rel(&spec_dir, save);
        rt.save_runtime_scene(&p)?;
        report.save_path = Some(p);
    }

    // `.bscene` 重开：对**初始场景**做存盘 → 回读 → 比较 UI 组件。
    if spec.get("reload").and_then(Json::as_bool).unwrap_or(true) {
        let tmp = spec_dir.join("ui_capture_roundtrip.bscene");
        crate::scene_io::save_world_to_path(&rt.model.world, &tmp)?;
        match crate::scene_io::load_world_from_path(&tmp) {
            Ok(w2) => {
                let ui_n = w2.entities.iter().filter(|e| !e.uis.is_empty()).count();
                let cv_n = w2
                    .entities
                    .iter()
                    .filter(|e| e.uis.iter().any(|u| u.widget == UiWidget::Canvas))
                    .count();
                report.reload_ui_entities = Some(ui_n);
                report.reload_canvases = Some(cv_n);
                report.log.push(format!(
                    "[ui] reload ok ui_entities={ui_n} canvases={cv_n} file={}",
                    tmp.display()
                ));
                let _ = std::fs::remove_file(&tmp);
            }
            Err(e) => report.log.push(format!("[ui] reload 失败：{e}")),
        }
    }

    if let Some(rep) = spec.get("report").and_then(Json::as_str) {
        let p = rel(&spec_dir, rep);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("建目录失败：{e}"))?;
        }
        let mut s = String::from("{\n  \"scene\": \"");
        s.push_str(&scene_name.replace('"', "\\\""));
        s.push_str("\",\n  \"background\": \"");
        s.push_str(&report.background.replace('"', "\\\""));
        s.push_str("\",\n  \"canvases\": [\n");
        let mut first = true;
        for c in &rt.ui_frame().canvases {
            if !first {
                s.push_str(",\n");
            }
            first = false;
            s.push_str(&format!(
                "    {{\"name\":\"{}\",\"mode\":\"{}\",\"camera\":\"{}\",\"sort\":{},\"visible\":{},\"nodes\":{}}}",
                c.name.replace('"', "\\\""),
                c.mode.as_str(),
                c.camera.replace('"', "\\\""),
                c.sorting_order,
                c.visible,
                c.node_count
            ));
        }
        s.push_str("\n  ],\n  \"nodes\": [\n");
        let mut first = true;
        for n in &rt.ui_frame().nodes {
            if !first {
                s.push_str(",\n");
            }
            first = false;
            s.push_str(&format!(
                "    {{\"name\":\"{}\",\"widget\":\"{}\",\"text\":\"{}\",\"rect\":[{:.1},{:.1},{:.1},{:.1}]}}",
                n.name.replace('"', "\\\""),
                n.widget.as_str(),
                n.text.replace('"', "\\\""),
                n.rect.x,
                n.rect.y,
                n.rect.w,
                n.rect.h
            ));
        }
        s.push_str("\n  ]\n}\n");
        std::fs::write(&p, s).map_err(|e| format!("写报告失败：{e}"))?;
        report.report_path = Some(p);
    }

    // 诊断：Canvas 模式分布（三模式验收读这行）。
    let mut modes = [0usize; 3];
    for c in &rt.ui_frame().canvases {
        modes[c.mode.index() as usize] += 1;
    }
    report.log.push(format!(
        "[ui] canvas modes: overlay={} screen_space_camera={} world_space={}",
        modes[0], modes[1], modes[2]
    ));
    let _ = CanvasMode::Overlay; // 文档锚点

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_center_maps_to_viewport_center() {
        let vp = Rect::new(0.0, 0.0, 800.0, 600.0);
        let cam = CameraView {
            entity: EntityId::from_u64(1),
            index: 0,
            main: true,
            depth: 0,
            eye: [0.0, 0.0, -5.0],
            target: [0.0, 0.0, 0.0],
            up: [0.0, 1.0, 0.0],
            fov_y: 60f32.to_radians(),
            near: 0.1,
            far: 100.0,
            frustum: [[0.0; 3]; 8],
        };
        let p = project(vp, &cam, [0.0, 0.0, 0.0]).unwrap();
        assert!((p.x - 400.0).abs() < 0.5 && (p.y - 300.0).abs() < 0.5, "{p:?}");
    }
}
