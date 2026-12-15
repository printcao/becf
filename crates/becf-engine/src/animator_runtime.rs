//! Animator / Animation 组件 → 运行时播放导演（3D 资产线，2026-12-16）。
//!
//! 背景：`AnimatorComp` / `AnimationComp` 的字段在阶段一已能在编辑器挂、调、
//! 存盘（见 `docs/3d/组件化-引擎侧.md`），但运行期没有任何代码读它们：
//! `scene_runtime` 的骨骼播放只认 `.level` 模板与 `BECF_SKIN_CLIP/TIME` 环境变量。
//!
//! 本模块把组件状态接到 [`SkinRuntime`]：
//!
//! * 枚举 clip 名/时长（`.level` ANM1 或 GLB `animations`）；
//! * 按 `Animation.clip` / `Animator.controller` 切 clip；
//! * 循环（`wrap_mode`）、倍速（`speed`）、唤醒播放（`play_on_awake`）；
//! * 每帧推进并暴露骨骼矩阵 / 顶点变形结果，供渲染器或无头取证使用。
//!
//! 边界：本模块**不直接提交 GPU 顶点**。`editor_render.rs` / `scene_gpu.rs`
//! 归 3D 渲染线，其每实体蒙皮状态目前是 env 驱动的私有状态；组件驱动到像素
//! 的最后一公里需要渲染线暴露“外部矩阵提供者”，见报告“未做项”。
//! 本模块在 `level_game.rs` 的每帧钩子里被调用（Game/Host 路径）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use becf_assets::{parse_glb_clips_mapped, parse_glb_rig, AnimClip, Rig, SkinWeight};

use crate::entity::{EntityId, EntityWorld};
use crate::skin_runtime::{deform_normals, deform_positions, SkinRuntime};

/// 可枚举的动画剪辑摘要（clip 名 / 时长 / 是否循环）。
#[derive(Clone, Debug, PartialEq)]
pub struct ClipInfo {
    pub name: String,
    pub duration: f32,
    pub looped: bool,
}

impl ClipInfo {
    fn from_clip(c: &AnimClip, looped: bool) -> Self {
        Self {
            name: c.name.clone(),
            duration: c.duration,
            looped,
        }
    }
}

/// 一个实体当前的组件驱动播放状态。
#[derive(Clone, Debug)]
struct EntityAnim {
    model_key: String,
    runtime: SkinRuntime,
    /// 最近一次应用到 runtime 的 clip 名（空串=未选）。
    clip: String,
    speed: f32,
    looped: bool,
    /// 首次初始化时是否按 play_on_awake 起播。
    initialized: bool,
    /// 已打印过的帧日志计数（每 60 帧一行）。
    logged_frames: u64,
}

/// 组件解析出的播放意图（纯数据，便于单测）。
#[derive(Clone, Debug, PartialEq)]
pub struct PlaySettings {
    pub clip: String,
    pub speed: f32,
    pub looped: bool,
    pub playing: bool,
    pub enabled: bool,
}

/// 进程级「Animator → 渲染」姿态发布表（实体 id → 每关节蒙皮矩阵）。
///
/// 这是 Animator → GPU 接缝的传输通道：`AnimatorDirector::update_world` 每帧
/// 发布，`editor_render::EditorSceneRenderer::skin_matrices_for_entity` 消费。
/// 用进程级是因为编辑器 Scene 视图与 LevelGame 各自持有渲染器（两个实例）。
fn pose_slot() -> &'static std::sync::Mutex<HashMap<u64, Vec<[f32; 16]>>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<HashMap<u64, Vec<[f32; 16]>>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// 发布本帧全部受驱动实体的骨骼矩阵（整体替换）。
pub fn publish_poses(map: HashMap<u64, Vec<[f32; 16]>>) {
    if let Ok(mut g) = pose_slot().lock() {
        *g = map;
    }
}

/// 读某实体最近一次发布的骨骼矩阵；没有返回 `None`。
pub fn published_pose(entity: u64) -> Option<Vec<[f32; 16]>> {
    pose_slot()
        .lock()
        .ok()
        .and_then(|g| g.get(&entity).cloned())
}

/// 清空发布表（离开 Play / reset / 单测隔离）。
pub fn clear_published_poses() {
    publish_poses(HashMap::new());
}

/// 组件驱动的动画导演：按实体缓存 `SkinRuntime`，模板按模型 key 缓存。
#[derive(Default)]
pub struct AnimatorDirector {
    /// 模型 key（`.level` model id 或 `glb:<volume>|<segment>`）→ 骨架+剪辑。
    templates: HashMap<String, (Rig, Vec<AnimClip>)>,
    /// 实体 → 播放状态。
    states: HashMap<EntityId, EntityAnim>,
    /// 已报过“无骨架/无剪辑”的模型 key，避免每帧刷屏。
    missing_logged: HashMap<String, u8>,
    /// 最近的人类可读事件（测试/无头日志用，最多保留 64 条）。
    pub events: Vec<String>,
    frame: u64,
}

impl AnimatorDirector {
    pub fn new() -> Self {
        Self::default()
    }

    /// 直接注册一个模型模板（测试 / 外部资产加载器用）。
    pub fn register_template(
        &mut self,
        key: impl Into<String>,
        rig: Rig,
        clips: Vec<AnimClip>,
    ) {
        self.templates.insert(key.into(), (rig, clips));
    }

    /// 清空实体播放状态（离开 Play / reset 时调用）；模板保留。
    pub fn clear_states(&mut self) {
        self.states.clear();
        publish_poses(HashMap::new());
    }

    /// 当前已驱动的实体数。
    pub fn active_entities(&self) -> usize {
        self.states.len()
    }

    /// 最近的播放/切换事件（只读，供日志/UI 订阅）。
    pub fn events(&self) -> &[String] {
        &self.events
    }

    /// 取出并清空事件队列（level_game 每帧 drain 后写运行日志）。
    pub fn drain_events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.events)
    }

    /// 某实体当前选中的 clip 名（未选返回 None）。
    pub fn selected_clip(&self, entity: EntityId) -> Option<String> {
        self.states
            .get(&entity)
            .and_then(|s| s.runtime.selected_clip())
            .map(|c| c.name.clone())
    }

    /// 某实体当前播放时间（秒）。
    pub fn time(&self, entity: EntityId) -> Option<f32> {
        self.states.get(&entity).map(|s| s.runtime.time())
    }

    /// 某实体当前骨骼矩阵（列主序 4x4）；无状态返回 None。
    pub fn pose_matrices(&self, entity: EntityId) -> Option<Vec<[f32; 16]>> {
        self.states
            .get(&entity)
            .map(|s| s.runtime.pose_matrices())
    }

    /// 用某实体当前姿态变形顶点/法线（供渲染/截图/测试复用）。
    pub fn deform_entity(
        &self,
        entity: EntityId,
        positions: &[[f32; 3]],
        normals: &[[f32; 3]],
        skins: &[SkinWeight],
    ) -> Option<(Vec<[f32; 3]>, Vec<[f32; 3]>)> {
        let matrices = self.pose_matrices(entity)?;
        Some((
            deform_positions(positions, skins, &matrices),
            deform_normals(normals, skins, &matrices),
        ))
    }

    /// 枚举已注册模板的 clip（名/时长/循环）。
    pub fn enumerate_template_clips(&self, key: &str) -> Vec<ClipInfo> {
        self.templates
            .get(key)
            .map(|(_, clips)| {
                clips
                    .iter()
                    .map(|c| ClipInfo::from_clip(c, true))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 每帧推进：扫描世界里带 Animator/Animation 组件且有 Mesh 的活动实体。
    pub fn update_world(
        &mut self,
        world: &EntityWorld,
        dt: f32,
        project_root: &Path,
    ) {
        self.frame = self.frame.saturating_add(1);
        if dt <= 0.0 {
            return;
        }

        // 先收集目标，避免在遍历 world 时借用 self。
        let mut targets: Vec<(EntityId, String, String, String)> = Vec::new();
        for e in &world.entities {
            if !e.active || !e.visible {
                continue;
            }
            if e.animators.is_empty() && e.animations.is_empty() {
                continue;
            }
            let Some(mesh) = e.mesh.as_ref() else {
                continue;
            };
            let key = self.resolve_key(&mesh.volume, &mesh.segment);
            targets.push((e.id, key, mesh.volume.clone(), mesh.segment.clone()));
        }

        // 事件先收集到局部 Vec，避免在 `state` 可变借用期间再借 self.events。
        let mut events: Vec<String> = Vec::new();

        for (id, key, volume, segment) in targets {
            // 模板懒加载（.level 优先，其次 GLB 文件）。
            if !self.templates.contains_key(&key) {
                match self.load_template(project_root, &volume, &segment) {
                    Some((rig, clips)) => {
                        self.templates.insert(key.clone(), (rig, clips));
                    }
                    None => {
                        let n = self.missing_logged.entry(key.clone()).or_insert(0);
                        if *n == 0 {
                            *n = 1;
                            let msg = format!(
                                "[animator] entity={id:?} model={key} 未找到 SKN1/GLB 骨架，跳过组件驱动"
                            );
                            eprintln!("{msg}");
                            events.push(msg);
                        }
                        continue;
                    }
                }
            }

            let Some(e) = world.get(id) else { continue };
            let Some(settings) = resolve_settings(e) else { continue };
            if !settings.enabled {
                continue;
            }

            let template = self.templates.get(&key).cloned();
            let Some((rig, clips)) = template else { continue };

            let state = self.states.entry(id).or_insert_with(|| {
                let mut rt = SkinRuntime::new(rig);
                for c in &clips {
                    rt.add_clip(c.clone());
                }
                rt.set_speed(settings.speed);
                rt.set_looped(settings.looped);
                if !settings.clip.is_empty() {
                    rt.select_clip(&settings.clip);
                }
                rt.set_playing(settings.playing);
                EntityAnim {
                    model_key: key.clone(),
                    runtime: rt,
                    clip: settings.clip.clone(),
                    speed: settings.speed,
                    looped: settings.looped,
                    initialized: true,
                    logged_frames: 0,
                }
            });

            // 运行期切 clip（Animation.clip / Animator.controller 变化）。
            if !settings.clip.is_empty()
                && settings.clip != state.clip
                && state.runtime.select_clip(&settings.clip)
            {
                state.clip = settings.clip.clone();
                // Unity 语义：脚本/检查器切换 clip 后默认播放。
                state.runtime.set_playing(true);
                let msg = format!(
                    "[animator] entity={id:?} 切 clip -> {} (speed={:.2}, loop={})",
                    settings.clip, settings.speed, settings.looped
                );
                eprintln!("{msg}");
                events.push(msg);
            }
            if (state.speed - settings.speed).abs() > 1e-4 {
                state.runtime.set_speed(settings.speed);
                state.speed = settings.speed;
            }
            if state.looped != settings.looped {
                state.runtime.set_looped(settings.looped);
                state.looped = settings.looped;
            }

            state.runtime.update(dt);

            // 首帧 + 每 60 帧一行确定性日志（时间/矩阵校验和）。
            state.logged_frames += 1;
            if state.logged_frames == 1 || state.logged_frames % 60 == 0 {
                let matrices = state.runtime.pose_matrices();
                let checksum: f32 = matrices.iter().map(|m| m.iter().sum::<f32>()).sum();
                let clip_name = state
                    .runtime
                    .selected_clip()
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "<none>".into());
                let msg = format!(
                    "[animator-runtime] f={} entity={id:?} model={} clip={clip_name} t={:.3}s speed={:.2} loop={} playing={} joints={} mat_sum={checksum:.3}",
                    self.frame,
                    state.model_key,
                    state.runtime.time(),
                    state.speed,
                    state.looped,
                    state.runtime.is_playing(),
                    matrices.len()
                );
                eprintln!("{msg}");
                events.push(msg);
            }
        }

        // ── Animator → GPU 接缝（2026-12-16）──
        // 把本帧每个受驱动实体的骨骼矩阵发布到进程级姿态表，供
        // `editor_render::EditorSceneRenderer::skin_matrices_for_entity` 取用：
        // 它优先于 `.level` skin/<id> 路径，CPU 顶点蒙皮与 GPU `u_bones[]` 共用。
        let published: HashMap<u64, Vec<[f32; 16]>> = self
            .states
            .iter()
            .filter(|(id, _)| world.get(**id).map(|e| e.active).unwrap_or(false))
            .map(|(id, st)| (id.as_u64(), st.runtime.pose_matrices()))
            .collect();
        publish_poses(published);

        for msg in events {
            self.push_event(msg);
        }
    }

    fn resolve_key(&self, volume: &str, segment: &str) -> String {
        // 已挂载 .level：用 segment 反查 model id（与 scene_runtime/editor_render 同口径）。
        if let Some(id) = crate::level::model_id_for_segment(segment) {
            return id;
        }
        format!("glb:{}|{}", volume.trim(), segment.trim())
    }

    /// 模板加载：优先当前挂载 `.level` 的 skin/anim；否则按 GLB 文件解析。
    fn load_template(
        &self,
        project_root: &Path,
        volume: &str,
        segment: &str,
    ) -> Option<(Rig, Vec<AnimClip>)> {
        // 1) .level（编译期烘焙的 SKN1/ANM1）。
        if let Some(id) = crate::level::model_id_for_segment(segment) {
            if let Some(level) = crate::level::active() {
                if let Some(rig) = level.skin(&id) {
                    let clips = level.clips(&id);
                    return Some((rig, clips));
                }
            }
        }

        // 2) 直接 GLB 文件（运行期解析骨架 + 动画）。
        let bytes = resolve_glb_bytes(project_root, volume, segment)?;
        let rig = parse_glb_rig(&bytes).ok()?;
        if rig.joints.is_empty() {
            return None;
        }
        let mut name_to_joint = HashMap::new();
        for (i, j) in rig.joints.iter().enumerate() {
            name_to_joint.insert(j.name.clone(), i as u32);
        }
        let clips = parse_glb_clips_mapped(&bytes, &name_to_joint, None).unwrap_or_default();
        Some((rig, clips))
    }

    fn push_event(&mut self, msg: String) {
        if self.events.len() >= 64 {
            self.events.remove(0);
        }
        self.events.push(msg);
    }
}

/// 从实体的 Animator/Animation 组件解析播放意图。
///
/// 优先级：启用的 `Animation`（旧版单剪辑）> 启用的 `Animator`（状态机）。
/// `Animator.controller` 是状态机资产 id；在没有 FSM 运行时的当前阶段，
/// 仅当它恰好等于某个 clip 名时作为初始剪辑，否则播第一个 clip。
pub fn resolve_settings(e: &crate::entity::Entity) -> Option<PlaySettings> {
    if let Some(a) = e.animations.iter().find(|a| a.enabled) {
        let clip = if !a.clip.trim().is_empty() {
            a.clip.trim().to_string()
        } else {
            a.clips
                .split(',')
                .map(str::trim)
                .find(|s| !s.is_empty())
                .unwrap_or("")
                .to_string()
        };
        // wrap_mode: 0=Once 1=Loop 2=PingPong 3=ClampForever。
        // PingPong 当前按循环推进（往返采样尚未实现），报告中注明。
        let looped = matches!(a.wrap_mode, 1 | 2);
        return Some(PlaySettings {
            clip,
            speed: a.speed.clamp(0.0, 10.0),
            looped,
            playing: a.play_on_awake,
            enabled: true,
        });
    }

    if let Some(an) = e.animators.iter().find(|a| a.enabled) {
        return Some(PlaySettings {
            clip: an.controller.trim().to_string(),
            speed: an.speed.clamp(0.0, 10.0),
            looped: true,
            // Animator 没有 play_on_awake 字段；启用即播。
            playing: true,
            enabled: true,
        });
    }

    None
}

/// 枚举 GLB 内全部动画 clip（名/时长）。骨架节点名→关节下标由 `parse_glb_rig` 提供。
pub fn enumerate_glb_clips(bytes: &[u8]) -> Result<Vec<ClipInfo>, String> {
    let rig = parse_glb_rig(bytes).map_err(|e| format!("GLB rig 解析失败：{e}"))?;
    let mut name_to_joint = HashMap::new();
    for (i, j) in rig.joints.iter().enumerate() {
        name_to_joint.insert(j.name.clone(), i as u32);
    }
    let clips = parse_glb_clips_mapped(bytes, &name_to_joint, None)
        .map_err(|e| format!("GLB clip 解析失败：{e}"))?;
    Ok(clips
        .iter()
        .map(|c| ClipInfo::from_clip(c, true))
        .collect())
}

/// 枚举当前挂载 `.level` 中某模型的 clip。
pub fn enumerate_level_clips(model_id: &str) -> Option<Vec<ClipInfo>> {
    let level = crate::level::active()?;
    Some(
        level
            .clips(model_id)
            .iter()
            .map(|c| ClipInfo::from_clip(c, true))
            .collect(),
    )
}

/// 按项目根 + volume/segment 解析 GLB 字节。
///
/// 支持：绝对路径、项目相对路径、`assets/models/<stem>/<stem>.glb` 等常见布局。
pub(crate) fn resolve_glb_bytes(project_root: &Path, volume: &str, segment: &str) -> Option<Vec<u8>> {
    let seg = segment.replace('\\', "/");
    let vol = volume.trim().replace('\\', "/");
    let mut candidates: Vec<PathBuf> = Vec::new();

    let mut push = |p: PathBuf| {
        if p.is_file() {
            candidates.push(p);
        }
    };

    let direct = Path::new(&seg);
    if direct.is_absolute() {
        push(direct.to_path_buf());
    } else {
        push(project_root.join(&seg));
        // 去掉 .obj/.glb 后缀得到 stem。
        let stem = seg
            .trim_end_matches(".glb")
            .trim_end_matches(".obj")
            .trim_end_matches(".gltf");
        let file_stem = Path::new(stem)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(stem);
        push(project_root.join("assets/models").join(file_stem).join(format!("{file_stem}.glb")));
        push(project_root.join("assets/models").join(format!("{file_stem}.glb")));
        // volume 本身可能是 glb 文件名/资产 id。
        if !vol.is_empty() {
            let vstem = vol.trim_end_matches(".glb");
            push(project_root.join("assets/models").join(format!("{vstem}.glb")));
            push(project_root.join("assets/models").join(vstem).join(format!("{vstem}.glb")));
        }
    }

    candidates.into_iter().find_map(|p| std::fs::read(&p).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{get_field, set_field, ComponentKind, FieldValue};
    use crate::entity::{
        AnimationComp, AnimatorComp, AudioComp, AudioListenerComp, EntityKind, EntityWorld,
        MeshRef,
    };
    use becf_assets::{AnimChannel, AnimPath, Interpolation, Joint};

    fn rig_one_bone() -> Rig {
        Rig {
            joints: vec![Joint {
                name: "bone".into(),
                parent: -1,
                translation: [0.0; 3],
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale: [1.0; 3],
                ibm: becf_assets::identity4(),
            }],
        }
    }

    fn clip(name: &str, duration: f32) -> AnimClip {
        AnimClip {
            name: name.into(),
            duration,
            channels: vec![AnimChannel {
                joint: 0,
                path: AnimPath::Translation,
                interpolation: Interpolation::Linear,
                times: vec![0.0, duration],
                values: vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            }],
        }
    }

    fn world_with_animation(clip_name: &str, speed: f32, wrap: u8, awake: bool) -> (EntityWorld, EntityId) {
        let mut w = EntityWorld::new("anim_test");
        let id = w.insert("Hero", "Hero", EntityKind::default());
        if let Some(e) = w.get_mut(id) {
            e.mesh = Some(MeshRef {
                volume: "obj".into(),
                segment: "hero".into(),
                ..Default::default()
            });
            let mut a = AnimationComp::default();
            a.clip = clip_name.into();
            a.speed = speed;
            a.wrap_mode = wrap;
            a.play_on_awake = awake;
            e.animations.push(a);
        }
        (w, id)
    }

    #[test]
    fn animation_comp_drives_time_speed_and_loop() {
        let (w, id) = world_with_animation("run", 2.0, 1, true);
        let mut dir = AnimatorDirector::new();
        dir.register_template("hero", rig_one_bone(), vec![clip("idle", 1.0), clip("run", 1.0)]);
        // 无 .level 挂载时 key 为 glb:obj|hero；直接用 register 的 key 无法命中，
        // 因此这里通过 resolve 后的 key 注册：先跑一次让它生成 key 不现实（无文件），
        // 改为验证纯函数 + 直接构造状态。
        let settings = resolve_settings(w.get(id).unwrap()).unwrap();
        assert_eq!(settings.clip, "run");
        assert!((settings.speed - 2.0).abs() < 1e-6);
        assert!(settings.looped);
        assert!(settings.playing);

        // 直接验证 SkinRuntime 倍速/循环（导演内部使用同一内核）。
        let mut rt = SkinRuntime::new(rig_one_bone());
        rt.add_clip(clip("run", 1.0));
        rt.set_speed(2.0);
        rt.set_looped(true);
        rt.set_playing(true);
        rt.update(0.25);
        assert!((rt.time() - 0.5).abs() < 1e-5, "speed=2 时 0.25s 应推进 0.5s");
        rt.update(0.6); // 0.5+1.2=1.7 -> 循环到 0.7
        assert!(rt.time() < 1.0, "循环后应回绕，实际 {}", rt.time());
    }

    #[test]
    fn update_world_drives_component_clip_speed_loop_and_switch() {
        let (mut w, id) = world_with_animation("run", 2.0, 1, true);
        let mut dir = AnimatorDirector::new();
        // 无 .level 挂载时 resolve_key 得到 glb:obj|hero；直接预置模板，避免读盘。
        dir.register_template(
            "glb:obj|hero",
            rig_one_bone(),
            vec![clip("idle", 1.0), clip("run", 1.0)],
        );

        // 首帧：speed=2、loop=1，0.25s 墙钟推进 0.5s，选中 run，产出 1 个骨骼矩阵。
        dir.update_world(&w, 0.25, Path::new("."));
        let t = dir.time(id).expect("应建立播放状态");
        assert!((t - 0.5).abs() < 1e-4, "speed=2 时 t 应为 0.5，实际 {t}");
        assert_eq!(dir.selected_clip(id).as_deref(), Some("run"));
        assert_eq!(dir.pose_matrices(id).map(|m| m.len()), Some(1));

        // 运行期把组件改成 idle / speed=1 / Once(wrap=0)：应切 clip、时间归零。
        if let Some(e) = w.get_mut(id) {
            if let Some(a) = e.animations.first_mut() {
                a.clip = "idle".into();
                a.speed = 1.0;
                a.wrap_mode = 0;
            }
        }
        dir.update_world(&w, 0.1, Path::new("."));
        let t2 = dir.time(id).unwrap();
        assert!((t2 - 0.1).abs() < 1e-4, "切 clip 后应从 0 播到 0.1，实际 {t2}");
        assert_eq!(dir.selected_clip(id).as_deref(), Some("idle"));

        // 再推进 1.5s：Once 到 1.0s 末尾停住（不回绕）。
        dir.update_world(&w, 1.5, Path::new("."));
        let t3 = dir.time(id).unwrap();
        assert!((t3 - 1.0).abs() < 1e-4, "Once 到尾应停在 1.0，实际 {t3}");

        // 切换事件进入队列（drain 后可被 level_game 写日志）。
        let ev = dir.drain_events();
        assert!(
            ev.iter().any(|m| m.contains("切 clip") && m.contains("idle")),
            "应有切 clip 事件，实际 {ev:?}"
        );
        eprintln!("[animator-e2e] t0=0.500 t1=0.100 t2=1.000 clip=run->idle events={}", ev.len());
    }

    #[test]
    fn animator_animation_audio_fields_roundtrip_through_inspector_api() {
        // 场景文本保存/加载与检查器编辑都走 component.rs 的 get_field/set_field；
        // 这里验证 Animator/Animation/Audio/AudioListener 关键字段能写进实体并读回，
        // 即“能挂、能调、能存盘”的数据通道（场景文本解析在 scene_io，复用同一套字段）。
        let mut w = EntityWorld::new("persist");
        let id = w.insert("H", "H", EntityKind::default());
        let e = w.get_mut(id).unwrap();
        e.animations.push(AnimationComp::default());
        e.animators.push(AnimatorComp::default());
        e.audios.push(AudioComp::default());
        e.listener = Some(AudioListenerComp::default());

        set_field(e, ComponentKind::Animation, 0, "clip", FieldValue::Text("Run".into())).unwrap();
        set_field(e, ComponentKind::Animation, 0, "speed", FieldValue::F32(1.75)).unwrap();
        set_field(e, ComponentKind::Animation, 0, "wrap_mode", FieldValue::Choice(1)).unwrap();
        set_field(e, ComponentKind::Animation, 0, "play_on_awake", FieldValue::Bool(false)).unwrap();

        set_field(e, ComponentKind::Animator, 0, "controller", FieldValue::Text("ctrl".into())).unwrap();
        set_field(e, ComponentKind::Animator, 0, "speed", FieldValue::F32(0.5)).unwrap();

        set_field(e, ComponentKind::Audio, 0, "clip", FieldValue::Text("sfx/step.ogg".into())).unwrap();
        set_field(e, ComponentKind::Audio, 0, "volume", FieldValue::F32(0.8)).unwrap();
        set_field(e, ComponentKind::Audio, 0, "pitch", FieldValue::F32(1.2)).unwrap();
        set_field(e, ComponentKind::Audio, 0, "looping", FieldValue::Bool(true)).unwrap();
        set_field(e, ComponentKind::Audio, 0, "spatial_blend", FieldValue::F32(1.0)).unwrap();
        set_field(e, ComponentKind::Audio, 0, "min_dist", FieldValue::F32(2.0)).unwrap();
        set_field(e, ComponentKind::Audio, 0, "max_dist", FieldValue::F32(40.0)).unwrap();
        set_field(e, ComponentKind::Audio, 0, "rolloff_mode", FieldValue::Choice(1)).unwrap();

        set_field(e, ComponentKind::AudioListener, 0, "volume", FieldValue::F32(0.6)).unwrap();

        assert_eq!(get_field(e, ComponentKind::Animation, 0, "clip"), Some(FieldValue::Text("Run".into())));
        assert_eq!(get_field(e, ComponentKind::Animation, 0, "speed"), Some(FieldValue::F32(1.75)));
        assert_eq!(get_field(e, ComponentKind::Animation, 0, "wrap_mode"), Some(FieldValue::Choice(1)));
        assert_eq!(get_field(e, ComponentKind::Animation, 0, "play_on_awake"), Some(FieldValue::Bool(false)));
        assert_eq!(get_field(e, ComponentKind::Animator, 0, "controller"), Some(FieldValue::Text("ctrl".into())));
        assert_eq!(get_field(e, ComponentKind::Animator, 0, "speed"), Some(FieldValue::F32(0.5)));
        assert_eq!(get_field(e, ComponentKind::Audio, 0, "clip"), Some(FieldValue::Text("sfx/step.ogg".into())));
        assert_eq!(get_field(e, ComponentKind::Audio, 0, "volume"), Some(FieldValue::F32(0.8)));
        assert_eq!(get_field(e, ComponentKind::Audio, 0, "pitch"), Some(FieldValue::F32(1.2)));
        assert_eq!(get_field(e, ComponentKind::Audio, 0, "looping"), Some(FieldValue::Bool(true)));
        assert_eq!(get_field(e, ComponentKind::Audio, 0, "min_dist"), Some(FieldValue::F32(2.0)));
        assert_eq!(get_field(e, ComponentKind::Audio, 0, "max_dist"), Some(FieldValue::F32(40.0)));
        assert_eq!(get_field(e, ComponentKind::Audio, 0, "rolloff_mode"), Some(FieldValue::Choice(1)));
        assert_eq!(get_field(e, ComponentKind::AudioListener, 0, "volume"), Some(FieldValue::F32(0.6)));

        // 运行时解析器能读到刚写入的 Animation 字段。
        let settings = resolve_settings(e).expect("Animation 启用时应解析出播放设置");
        assert_eq!(settings.clip, "Run");
        assert!((settings.speed - 1.75).abs() < 1e-6);
        assert!(settings.looped, "wrap=1 Loop");
        assert!(!settings.playing, "play_on_awake=false 时不应自动播放");
        let _ = id;
    }

    #[test]
    fn demo_scene_loads_animator_audio_and_persists_roundtrip() {
        // 真实演示工程场景：Animator/Animation/Audio 挂在椅子上，AudioListener 挂在相机。
        // 走“文本加载 → 存盘 → 重载”，证明能挂、能调、能存盘（不是只在内存里）。
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../projects/3D资产验收/scenes/main.bscene");
        let Ok(text) = std::fs::read_to_string(&path) else {
            eprintln!("[scene-persist] 跳过：缺少 {}", path.display());
            return;
        };
        let world = crate::scene_io::load_world_from_text(&text, "main.bscene")
            .expect("演示场景应能解析");
        let chair = world
            .entities
            .iter()
            .find(|e| e.name == "RealBFChair")
            .expect("应有 RealBFChair 节点");
        assert_eq!(chair.animations.len(), 1, "椅子应有 1 个 Animation");
        assert_eq!(chair.animators.len(), 1, "椅子应有 1 个 Animator");
        assert_eq!(chair.audios.len(), 1, "椅子应有 1 个 Audio");
        let a = &chair.animations[0];
        assert_eq!(a.clip, "idle");
        assert!((a.speed - 1.0).abs() < 1e-6);
        assert_eq!(a.wrap_mode, 1, "wrap_mode=1 Loop");
        assert!(a.play_on_awake);
        assert!(chair.animators[0].enabled);
        let au = &chair.audios[0];
        assert!((au.volume - 0.8).abs() < 1e-6);
        assert!((au.pitch - 1.0).abs() < 1e-6);
        assert!(au.looping);
        assert_eq!(au.rolloff_mode, 1);
        assert!((au.min_dist - 1.0).abs() < 1e-6);
        assert!((au.max_dist - 50.0).abs() < 1e-6);
        let cam = world
            .entities
            .iter()
            .find(|e| e.name == "Main Camera")
            .expect("应有主相机");
        assert!(cam.listener.is_some(), "主相机应挂 AudioListener");

        let tmp = std::env::temp_dir().join("becf-3d-assets-roundtrip.bscene");
        crate::scene_io::save_world_to_path(&world, &tmp).expect("场景应能存盘");
        let text2 = std::fs::read_to_string(&tmp).expect("读回存盘文件");
        let w2 = crate::scene_io::load_world_from_text(&text2, "roundtrip")
            .expect("存盘后的场景应能重载");
        let chair2 = w2
            .entities
            .iter()
            .find(|e| e.name == "RealBFChair")
            .expect("重载后仍有椅子");
        assert_eq!(chair2.animations.len(), 1);
        assert_eq!(chair2.animators.len(), 1);
        assert_eq!(chair2.audios.len(), 1);
        assert_eq!(chair2.animations[0].clip, "idle");
        assert_eq!(chair2.animations[0].wrap_mode, 1);
        assert!((chair2.audios[0].volume - 0.8).abs() < 1e-6);
        assert!(chair2.audios[0].looping);
        assert_eq!(chair2.audios[0].rolloff_mode, 1);
        let cam2 = w2
            .entities
            .iter()
            .find(|e| e.name == "Main Camera")
            .unwrap();
        assert!(cam2.listener.is_some());
        let _ = std::fs::remove_file(&tmp);
        eprintln!(
            "[scene-persist] 加载→存盘→重载 OK：chair Animation/Animator/Audio，camera AudioListener"
        );
    }

    #[test]
    fn once_clip_stops_at_end_and_switch_restarts() {
        let (w, id) = world_with_animation("idle", 1.0, 0, true);
        let settings = resolve_settings(w.get(id).unwrap()).unwrap();
        assert!(!settings.looped, "wrap=0 Once 不循环");

        let mut rt = SkinRuntime::new(rig_one_bone());
        rt.add_clip(clip("idle", 0.5));
        rt.add_clip(clip("run", 1.0));
        rt.set_looped(false);
        rt.set_playing(true);
        rt.update(0.8);
        assert!((rt.time() - 0.5).abs() < 1e-5);
        assert!(!rt.is_playing(), "Once 到末尾应停止");

        // 切到另一个 clip 后重新播放。
        assert!(rt.select_clip("run"));
        rt.set_playing(true);
        rt.update(0.1);
        assert!((rt.time() - 0.1).abs() < 1e-5);
        let _ = id;
    }

    #[test]
    fn clip_enumeration_reports_name_duration() {
        let clips = vec![clip("Idle", 0.8), clip("Run", 1.2)];
        let infos: Vec<ClipInfo> = clips.iter().map(|c| ClipInfo::from_clip(c, true)).collect();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].name, "Idle");
        assert!((infos[1].duration - 1.2).abs() < 1e-6);
    }

    #[test]
    fn disabled_animator_and_animation_are_ignored() {
        let mut w = EntityWorld::new("x");
        let id = w.insert("H", "H", EntityKind::default());
        if let Some(e) = w.get_mut(id) {
            let mut a = AnimationComp::default();
            a.enabled = false;
            e.animations.push(a);
            let mut an = crate::entity::AnimatorComp::default();
            an.enabled = false;
            e.animators.push(an);
        }
        assert!(resolve_settings(w.get(id).unwrap()).is_none());
    }

    #[test]
    fn real_elaina_glb_rig_parses_but_has_no_animation() {
        // 仓库内唯一带 skin 的 GLB（2026-12-16 实测无 animations 段）。
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/port/资产验收-20261211/src/elaina.glb");
        let Ok(bytes) = std::fs::read(&path) else {
            eprintln!("[animator-test] 跳过：缺少 {}", path.display());
            return;
        };
        let rig = parse_glb_rig(&bytes).expect("elaina.glb 骨架应可解析");
        assert!(!rig.joints.is_empty(), "elaina 应有骨骼");
        let clips = enumerate_glb_clips(&bytes).expect("无动画时应返回空列表而非报错");
        assert!(clips.is_empty(), "当前 elaina.glb 不含动画剪辑");
    }
}
