//! 无头 Play：`becf.exe --play-script <json>`。
//!
//! 与 `--edit-script` 共用 **同一条命令链**（[`crate::headless_edit::exec_command`] →
//! `EntityCommand`），区别只是最后一步：不存盘走人，而是进入 Play 跑 N 帧，
//! 把 `start` / `update` 的真实调用次数与实体最终位置打出来。
//!
//! 命令脚本（UTF-8 JSON）：
//!
//! ```json
//! {
//!   "name": "runtime_demo",
//!   "scene": "scenes/demo.bscene",     // 可选：先加载
//!   "base":  ".",                      // 可选：脚本相对路径根（默认=本文件目录）
//!   "frames": 60,                      // 可选：跑多少帧（默认 60）
//!   "dt": 0.0166667,                   // 可选：每帧秒数（默认 1/60）
//!   "viewport": [1280, 720],           // 可选：视口逻辑像素 [宽, 高] → 2D 相机边界 aspect=w/h
//!   "aspect": 1.7777778,               // 可选：直接指定 2D 相机 aspect（优先于 viewport；默认 1.0）
//!   "save_initial": "scenes/demo.bscene", // 可选：Play **前**存初始场景
//!   "save_runtime": "logs/run/demo.runtime.bscene", // 可选：Play 后另存运行期场景（不覆盖初始）
//!   "inventory": "logs/run/demo.entities.json",     // 可选：运行期实体/生成清单 JSON
//!   "save": "scenes/demo_out.bscene",   // 兼容旧字段：Play 后存盘，**不含**运行时对象（会覆盖指定路径）
//!   "commands": [
//!     {"op":"create","name":"Spinner"},
//!     {"op":"collider","entity":"Spinner","shape":"sphere","radius":0.5},
//!     {"op":"bind","entity":"Spinner","path":"scripts/spin.becf","event":"update"}
//!   ],
//!   // 可选：键盘注入（帧号从 0 起）。from/to=按住区间，press=单帧按下。
//!   "input": [
//!     {"key":"a","from":30,"to":120},
//!     {"key":"r","press":200}
//!   ]
//! }
//! ```
//!
//! 相对路径（`scene`/`save`/`base`/`bind.path`）按命令脚本所在目录解析。

use std::path::{Path, PathBuf};

use becf_json::{parse, Json};

use crate::scene_runtime::SceneRuntime;

/// 一次无头 Play 的结果。
#[derive(Clone, Debug)]
pub struct PlayRunReport {
    pub scene_name: String,
    pub entities: usize,
    /// 参与 Play 的脚本组件数。
    pub scripts: usize,
    /// `start` 实际调用次数。
    pub started: usize,
    pub skipped_disabled: usize,
    pub skipped_inactive: usize,
    /// 编译/运行失败（逐条可读）。
    pub failed: Vec<String>,
    /// 实际跑的帧数。
    pub frames: u64,
    /// 每帧 `update` 调用次数（按帧顺序）。
    pub per_frame_calls: Vec<usize>,
    /// Play 后各实体位置（终态；名字 + pos）。
    pub final_positions: Vec<(String, [f32; 3])>,
    /// 运行期日志（`[script] …` / `[scene-runtime] …`）。
    pub log: Vec<String>,
    /// 命令执行日志（与 `--edit-script` 同格式）。
    pub commands: Vec<String>,
    /// 已保存路径（`save` 省略时为 None）。
    pub save_path: Option<PathBuf>,
    /// `save_runtime` 落盘路径（运行期对象**不**写回初始场景时才有的独立副本）。
    pub save_runtime_path: Option<PathBuf>,
    /// 运行期清单 JSON 路径（`inventory`）。
    pub inventory_path: Option<PathBuf>,
    /// 脚本生成对象条数（P0-E 宿主 API）。
    pub spawned: usize,
    /// 生成对象逐条人读行（顺序/脚本/类型/实体/组件/世界坐标/参数）。
    pub spawn_lines: Vec<String>,
    /// 父子层级诊断：每行 `local`/`world` 位置与 yaw（子实体标出父级）。
    pub hierarchy: Vec<String>,
    /// 实体树文本。
    pub tree: String,
}

/// 一条注入的按键事件（帧号从 0 起）。
struct KeyEvent {
    key: crate::input::Key,
    from: u64,
    to: u64,
    press: Option<u64>,
}

/// 解析命令脚本的可选 `input` 数组；未知键名/坏形状直接报错（不静默吞掉）。
fn parse_input_script(root: &Json) -> Result<Vec<KeyEvent>, String> {
    let Some(arr) = root.get("input").and_then(Json::as_arr) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for (i, ev) in arr.iter().enumerate() {
        let name = str_of(ev, "key").ok_or_else(|| format!("第 {} 条 input 缺 key", i + 1))?;
        let key = crate::script_input::key_from_name(&name)
            .ok_or_else(|| format!("第 {} 条 input 的键名不认识：{name}", i + 1))?;
        let press = ev.get("press").and_then(Json::as_f64).map(|v| v.max(0.0) as u64);
        let from = ev
            .get("from")
            .and_then(Json::as_f64)
            .map(|v| v.max(0.0) as u64)
            .unwrap_or(0);
        let to = ev
            .get("to")
            .and_then(Json::as_f64)
            .map(|v| v.max(0.0) as u64)
            .unwrap_or(u64::MAX);
        out.push(KeyEvent {
            key,
            from,
            to,
            press,
        });
    }
    Ok(out)
}

/// 一条注入的鼠标事件（帧号从 0 起）。
struct MouseEvent {
    /// 0=左键 1=右键 2=中键。
    button: usize,
    from: u64,
    to: u64,
    press: Option<u64>,
    x: Option<f32>,
    y: Option<f32>,
    /// 帧内原始鼠标位移（`DeviceEvent::MouseMotion` 等价物）：按住区间内每帧
    /// 调 `Input::raw_motion(dx,dy)`，脚本就能读到 `mouse_delta/mouse_dx/mouse_dy`。
    /// 用于无头验证"鼠标右移→视角向右"这类符号断言（手动拖鼠标没法复现）。
    dx: Option<f32>,
    dy: Option<f32>,
}

/// 解析命令脚本的可选 `mouse` 数组：
/// `{"button":"left","press":3}` / `{"button":0,"from":10,"to":40,"x":320,"y":240}`。
fn parse_mouse_script(root: &Json) -> Result<Vec<MouseEvent>, String> {
    let Some(arr) = root.get("mouse").and_then(Json::as_arr) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for (i, ev) in arr.iter().enumerate() {
        let button = match ev.get("button") {
            Some(Json::Str(s)) => crate::script_input::mouse_button_from_name(s)
                .ok_or_else(|| format!("第 {} 条 mouse 的 button 不认识：{s}", i + 1))?,
            Some(v) => (v.as_f64().unwrap_or(0.0) as i64).clamp(0, 2) as usize,
            None => 0,
        };
        let press = ev
            .get("press")
            .and_then(Json::as_f64)
            .map(|v| v.max(0.0) as u64);
        let from = ev
            .get("from")
            .and_then(Json::as_f64)
            .map(|v| v.max(0.0) as u64)
            .unwrap_or(0);
        let to = ev
            .get("to")
            .and_then(Json::as_f64)
            .map(|v| v.max(0.0) as u64)
            .unwrap_or(u64::MAX);
        let x = ev.get("x").and_then(Json::as_f64).map(|v| v as f32);
        let y = ev.get("y").and_then(Json::as_f64).map(|v| v as f32);
        let dx = ev.get("dx").and_then(Json::as_f64).map(|v| v as f32);
        let dy = ev.get("dy").and_then(Json::as_f64).map(|v| v as f32);
        out.push(MouseEvent {
            button,
            from,
            to,
            press,
            x,
            y,
            dx,
            dy,
        });
    }
    Ok(out)
}

/// 执行一个 Play 命令脚本文件。
pub fn run_file(path: &Path) -> Result<PlayRunReport, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读命令脚本失败 {}：{e}", path.display()))?;
    let root = parse(&text).map_err(|e| format!("命令脚本 JSON 解析失败：{e}"))?;
    run(&root, path)
}

fn run(root: &Json, script_path: &Path) -> Result<PlayRunReport, String> {
    let base = script_path.parent().unwrap_or_else(|| Path::new("."));
    let scene_name = str_of(root, "name").unwrap_or_else(|| "scene".to_string());
    let mut rt = SceneRuntime::new(scene_name.clone());
    if let Some(b) = str_of(root, "base") {
        rt.set_script_base(resolve(base, &b));
    } else {
        rt.set_script_base(base);
    }

    let mut commands: Vec<String> = Vec::new();
    if let Some(rel) = str_of(root, "scene") {
        let p = resolve(base, &rel);
        rt.load_scene(&p)?;
        commands.push(format!("加载场景 {}", p.display()));
    }

    if let Some(cmds) = root.get("commands").and_then(Json::as_arr) {
        for (i, cmd) in cmds.iter().enumerate() {
            let op = str_of(cmd, "op").ok_or_else(|| format!("第 {} 条命令缺少 op", i + 1))?;
            let desc = crate::headless_edit::exec_command(&mut rt.model, base, &op, cmd)
                .map_err(|e| format!("第 {} 条命令（{op}）失败：{e}", i + 1))?;
            commands.push(format!("#{} {op}: {desc}", i + 1));
        }
    }

    let frames = root
        .get("frames")
        .and_then(Json::as_f64)
        .map(|v| v.max(0.0) as u64)
        .unwrap_or(60);    let dt = root
        .get("dt")
        .and_then(Json::as_f64)
        .map(|v| v as f32)
        .unwrap_or(1.0 / 60.0);
    // 第三轮收口：2D 相机边界（camera2d::update_camera_2d_aspect）横向半宽 =
    // ortho_size * aspect。旧实现把 aspect 写死 1.0 → 16:9 工程里无头 Play 的
    // 相机边界夹紧范围与编辑器/游戏内（真实视口 w/h）不一致，边界用例会假绿/假红。
    // 现在从脚本读：`aspect`（直接值，优先）或 `viewport: [w, h]`（w/h）；都没写才退 1.0。
    let aspect = parse_aspect(root)?;

    let mut initial_save_path = None;
    if let Some(rel) = str_of(root, "save_initial") {
        let p = resolve(base, &rel);
        rt.save_scene(&p)?;
        commands.push(format!("保存初始场景 {}", p.display()));
        initial_save_path = Some(p);
    }

    let report = rt.play()?;
    // 可选：键盘注入（无头验证 C# / 脚本的键位链路）。
    // 每条：{"key":"a","from":30,"to":120} 按住帧区间；{"key":"r","press":200} 单帧按下即松开。
    let key_script = parse_input_script(root)?;
    let mouse_script = parse_mouse_script(root)?;
    let mut held_last: Vec<crate::input::Key> = Vec::new();
    let mut mouse_held_last: Vec<usize> = Vec::new();
    // 注入的输入必须**跨帧保持**：Input::new() 每帧新建会丢掉「按住」状态
    // （只剩首帧一次 press，轴向立刻回 0）。这里复用同一个 Input 走 begin_frame。
    let mut injected = crate::input::Input::new();
    let mut per_frame_calls = Vec::with_capacity(frames.min(4096) as usize);
    // 2D 物理跨帧状态（触发进入/离开边沿）；无头回放没有真实帧缓冲，
    // 相机 aspect 取脚本 `aspect`/`viewport`（缺省仍为 1.0，见 parse_aspect）。
    let mut phys_state = crate::physics2d::Physics2DState::default();
    for i in 0..frames {
        if !key_script.is_empty() || !mouse_script.is_empty() {
            injected.begin_frame();
            let mut held_now: Vec<crate::input::Key> = Vec::new();
            for ev in &key_script {
                let held = if let Some(p) = ev.press {
                    p == i
                } else {
                    i >= ev.from && i <= ev.to
                };
                if !held {
                    continue;
                }
                if !held_last.contains(&ev.key) {
                    injected.press(ev.key); // 本帧刚按下
                }
                held_now.push(ev.key);
            }
            for k in &held_last {
                if !held_now.contains(k) {
                    injected.release(*k); // 本帧刚松开
                }
            }
            held_last = held_now;

            // 鼠标：begin_frame 已清 mouse_pressed；新按住的键补 pressed，
            // 松开的键清 down。坐标可选（默认 0,0）。
            let mut mouse_now: Vec<usize> = Vec::new();
            for ev in &mouse_script {
                let held = if let Some(p) = ev.press {
                    p == i
                } else {
                    i >= ev.from && i <= ev.to
                };
                if !held {
                    continue;
                }
                if !mouse_held_last.contains(&ev.button) {
                    injected.mouse_pressed[ev.button] = true;
                }
                injected.mouse_down[ev.button] = true;
                if let (Some(x), Some(y)) = (ev.x, ev.y) {
                    injected.mouse.x = x;
                    injected.mouse.y = y;
                }
                // 原始位移注入：等价 DeviceEvent::MouseMotion，本帧 mouse_delta 直接生效。
                if let (Some(dx), Some(dy)) = (ev.dx, ev.dy) {
                    injected.raw_motion(dx, dy);
                }
                mouse_now.push(ev.button);
            }
            for b in &mouse_held_last {
                if !mouse_now.contains(b) {
                    injected.mouse_down[*b] = false;
                }
            }
            mouse_held_last = mouse_now;
            crate::script_input::set(&injected);
        }
        let n = rt.update(dt)?;
        // 2D 物理最小集：无头逐帧回放同样推进（BECF_PHYS2D_LOG=1 时每 60 帧一行，
        // 触发进入/离开事件经 phys_state 做边沿差分）。边沿事件随后投递到动态体
        // 脚本收件箱，脚本经 get_component(..., "trigger_enter"/"trigger_exit") 读取。
        let (_phys_stats, trigger_events) = crate::physics2d::step_world_logged_tracked(
            &mut rt.model.world,
            dt,
            &mut phys_state,
        );
        rt.api
            .push_trigger_events(&rt.model.world, &trigger_events);
        // 2D 相机跟随/边界：物理之后推进；aspect 来自脚本 `aspect`/`viewport`（默认 1.0）。
        crate::camera2d::update_camera_2d_aspect(&mut rt.model.world, dt, aspect);
        if per_frame_calls.len() < 4096 {
            per_frame_calls.push(n);
        }
        if (i + 1) % 30 == 0 || i + 1 == frames {
            crate::runlog::event(
                "runtime_frame",
                &[("frame", (i + 1).to_string()), ("calls", n.to_string())],
            );
        }
    }

    crate::script_input::clear();
    let mut save_path = None;
    if let Some(rel) = str_of(root, "save") {
        let p = resolve(base, &rel);
        rt.save_scene(&p)?;
        save_path = Some(p);
    }
    let mut save_runtime_path = None;
    if let Some(rel) = str_of(root, "save_runtime") {
        let p = resolve(base, &rel);
        rt.save_runtime_scene(&p)?;
        commands.push(format!("保存运行期场景 {}", p.display()));
        save_runtime_path = Some(p);
    }
    let mut inventory_path = None;
    if let Some(rel) = str_of(root, "inventory") {
        let p = resolve(base, &rel);
        rt.dump_runtime_inventory(&p)?;
        commands.push(format!("运行期清单 {}", p.display()));
        inventory_path = Some(p);
    }
    let spawned = rt.spawns.records.len();
    let spawn_lines = rt
        .spawns
        .records
        .iter()
        .map(|r| {
            format!(
                "order={} script={} type={} name={} id=#{} components={} pos={:.3},{:.3},{:.3} params={}",
                r.order,
                r.script,
                r.kind,
                r.name,
                r.entity.0,
                r.components.join(","),
                r.pos[0],
                r.pos[1],
                r.pos[2],
                r.params
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        })
        .collect();
    crate::runlog::event(
        "runtime",
        &[
            ("scene", rt.model.world.scene_name.clone()),
            ("frames", rt.frame().to_string()),
            ("scripts", report.scripts.to_string()),
            ("started", report.started.to_string()),
            ("failed", report.failed.len().to_string()),
            ("spawned", spawned.to_string()),
            (
                "spawned_types",
                rt.spawns
                    .records
                    .iter()
                    .map(|r| r.kind.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            (
                "save_runtime",
                save_runtime_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(none)".into()),
            ),
        ],
    );
    if !report.failed.is_empty() {
        crate::runlog::error(
            "runtime_script_failed",
            &report.failed.join(" | "),
        );
    }
    // 层级诊断：父/子 local 与 world（P0-G：子相机世界位姿必须随父级变化）。
    let hierarchy = hierarchy_report(&rt.model.world);
    for l in &hierarchy {
        crate::runlog::event("hierarchy", &[("line", l.clone())]);
    }
    rt.log.push(format!("[hierarchy] {} 条父子/世界坐标记录", hierarchy.len()));
    // Play 终态快照必须在 stop 之前取（stop 会按快照恢复，Unity 语义）。
    // 墓碑实体（运行期已销毁，scene_id == #retired）不再列出：它们只是槽位占位。
    let live = |e: &crate::entity::Entity| e.scene_id != crate::entity::EntityWorld::RETIRED_SCENE_ID;
    let final_positions = rt
        .model
        .world
        .entities
        .iter()
        .filter(|e| live(e))
        .map(|e| (e.name.clone(), e.transform.pos))
        .collect();
    let entities_after_play = rt.model.world.entities.iter().filter(|e| live(e)).count();
    let tree = crate::headless_edit::tree_text(&rt.model.world);
    rt.stop();

    Ok(PlayRunReport {
        scene_name: rt.model.world.scene_name.clone(),
        entities: entities_after_play,
        scripts: report.scripts,
        started: report.started,
        skipped_disabled: report.skipped_disabled,
        skipped_inactive: report.skipped_inactive,
        failed: report.failed,
        frames: rt.frame(),
        per_frame_calls,
        final_positions,
        log: rt.log.clone(),
        commands,
        save_path,
        save_runtime_path,
        inventory_path,
        spawned,
        spawn_lines,
        hierarchy,
        tree,
    })
}

/// 父子层级诊断：每个实体一行 `local`/`world`（位置 + yaw），子实体标出父级。
///
/// 目的：脚本移动父模型后，子 Camera 的 world 位姿必须跟着变——日志里可直接对照。
fn hierarchy_report(world: &crate::entity::EntityWorld) -> Vec<String> {
    let mut out = Vec::new();
    for e in &world.entities {
        let (wpos, wyaw, _) = world
            .world_transform(e.id)
            .unwrap_or((e.transform.pos, e.transform.yaw, e.transform.scale));
        let parent = e
            .parent
            .and_then(|p| world.get(p))
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "-".to_string());
        let kind = if !e.cameras.is_empty() {
            "camera"
        } else if !e.terrains.is_empty() {
            "terrain"
        } else if !e.clouds.is_empty() {
            "volume_cloud"
        } else if e.mesh.is_some() {
            "mesh"
        } else {
            "group"
        };
        out.push(format!(
            "id=#{} name={} type={} parent={} local=({:.3},{:.3},{:.3}) local_yaw={:.4} \
             world=({:.3},{:.3},{:.3}) world_yaw={:.4}",
            e.id.0,
            e.name,
            kind,
            parent,
            e.transform.pos[0],
            e.transform.pos[1],
            e.transform.pos[2],
            e.transform.yaw,
            wpos[0],
            wpos[1],
            wpos[2],
            wyaw
        ));
    }
    out
}

fn resolve(base: &Path, rel: &str) -> PathBuf {    let p = PathBuf::from(rel);
    if p.is_absolute() {
        p
    } else {
        base.join(p)
    }
}

fn str_of(v: &Json, key: &str) -> Option<String> {
    v.get(key).and_then(Json::as_str).map(str::to_string)
}

/// 解析无头 Play 的 2D 相机视口 aspect：
/// - `"aspect": <正数>` —— 直接使用（优先）；
/// - `"viewport": [宽, 高]` —— w/h；
/// - 都缺省 → 1.0（与旧行为一致）。
/// 显式写了但值非法 → 报错，不静默退化（否则边界用例会假绿）。
fn parse_aspect(root: &Json) -> Result<f32, String> {
    if let Some(v) = root.get("aspect").and_then(Json::as_f64) {
        let a = v as f32;
        if a.is_finite() && a > 0.0 {
            return Ok(a);
        }
        return Err(format!("aspect 必须是正数：{a}"));
    }
    if let Some(vp) = root.get("viewport").and_then(Json::as_arr) {
        if vp.len() != 2 {
            return Err("viewport 必须是 [宽, 高] 两个数".to_string());
        }
        let w = vp[0].as_f64().unwrap_or(0.0) as f32;
        let h = vp[1].as_f64().unwrap_or(0.0) as f32;
        if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
            return Ok(w / h);
        }
        return Err(format!("viewport 宽高必须是正数：{w}×{h}"));
    }
    Ok(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("becf_headless_play_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn play_script_runs_empty_object_script_and_reports_counts() {
        let dir = tmp_dir("basic");
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(
            dir.join("scripts/spin.becf"),
            "var n = 0;\non start() { log(\"go\"); }\non update(dt) { n = n + 1; set_pos(0, n, 0); }\n",
        )
        .unwrap();
        let json = r#"{
          "name": "rt",
          "frames": 4,
          "commands": [
            {"op":"create","name":"Spinner"},
            {"op":"create","name":"Ball"},
            {"op":"collider","entity":"Ball","shape":"sphere","radius":0.5},
            {"op":"bind","entity":"Spinner","path":"scripts/spin.becf","event":"update"}
          ],
          "save": "out.bscene"
        }"#;
        let p = dir.join("play.json");
        std::fs::write(&p, json).unwrap();
        let r = run_file(&p).unwrap();
        assert_eq!(r.entities, 2, "{:?}", r.commands);
        assert_eq!(r.scripts, 1);
        assert_eq!(r.started, 1);
        assert!(r.failed.is_empty(), "{:?}", r.failed);
        assert_eq!(r.frames, 4);
        assert_eq!(r.per_frame_calls, vec![1, 1, 1, 1]);
        let spin = r
            .final_positions
            .iter()
            .find(|(n, _)| n == "Spinner")
            .map(|(_, p)| *p)
            .unwrap();
        assert_eq!(spin, [0.0, 4.0, 0.0]);
        let saved = r.save_path.expect("save 应生效");
        let text = std::fs::read_to_string(saved).unwrap();
        assert!(text.contains("shape sphere"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn play_script_rejects_unknown_op() {
        let dir = tmp_dir("bad");
        let json = r#"{ "frames": 1, "commands": [ {"op":"nope"} ] }"#;
        let p = dir.join("bad.json");
        std::fs::write(&p, json).unwrap();
        let err = run_file(&p).expect_err("未知 op 应报错");
        assert!(err.contains("未知操作"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 第三轮：headless_play 的 2D 相机 aspect 不再写死 1.0 —— 从脚本
    /// `aspect` / `viewport` 读取，缺省 1.0，非法值报错。
    #[test]
    fn headless_aspect_from_script_viewport_or_aspect() {
        // 缺省 → 1.0（保持旧行为）
        let none = parse(r#"{"frames":1}"#).unwrap();
        assert_eq!(parse_aspect(&none).unwrap(), 1.0);
        // viewport: [w,h] → w/h（16:9）
        let vp = parse(r#"{"viewport":[1280,720]}"#).unwrap();
        assert!((parse_aspect(&vp).unwrap() - 16.0 / 9.0).abs() < 1e-6);
        // aspect 直接给值，且优先于 viewport
        let both = parse(r#"{"aspect":2.0,"viewport":[1280,720]}"#).unwrap();
        assert_eq!(parse_aspect(&both).unwrap(), 2.0);
        // 非法值必须报错（不静默退化为 1.0）
        assert!(parse_aspect(&parse(r#"{"aspect":0}"#).unwrap()).is_err());
        assert!(parse_aspect(&parse(r#"{"aspect":-1.5}"#).unwrap()).is_err());
        assert!(parse_aspect(&parse(r#"{"viewport":[1280]}"#).unwrap()).is_err());
        assert!(parse_aspect(&parse(r#"{"viewport":[0,720]}"#).unwrap()).is_err());
    }
}
