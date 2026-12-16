//! becf-engine：窗口、帧循环、输入、立即模式 UI、编辑器外壳。
//! 游戏通过 `Game` trait 接入；引擎不认识任何具体游戏。
//!
//! 两个外壳：
//! - 默认（开发版）：`app`，带编辑器 / 项目中心 / 打包面板；
//! - `game-only`（正式版）：`play`，只有窗口 + 帧循环 + 游戏，编辑器相关模块
//!   **不参与编译**，因此产物里物理上不存在编辑器代码。

// 2026-12-15 Android 接线：事件循环桥 + 自建 EGL 后端（仅 android 编译，PC 不参与）。
#[cfg(target_os = "android")]
pub mod android_bridge;
#[cfg(target_os = "android")]
pub mod android_egl;
// 统一日志经 gpu 重导出（engine 已依赖 becf-gpu，避免新增 Cargo 依赖）。
#[cfg(target_os = "android")]
pub use becf_gpu::android_log;

pub mod animator_runtime;
pub mod audio;
pub mod capture;
pub mod component;
pub mod editor_assets;
pub mod editor_assetdb;
pub mod editor_gizmo;
/// 内置脚本编辑器核心（缓冲区/光标/语法高亮；纯 std，界面绘制在 editor.rs）。
pub mod editor_script;
// 正式包也需要 Scene 世界绘制：`level_game` 复用同一渲染器，
// 因此不再把 `editor_render` 排除在 game-only 之外（模块内不依赖 editor.rs）。
pub mod editor_render;
// GPU 3D 场景通道（Game/Play 视图）：阴影贴图 / 贴图 albedo / 环境 IBL / 水面焦散。
pub mod scene_gpu;
pub mod level_game;
// 正式版/Play 宿主的内置自由相机（无脚本接管相机时的默认视角控制）。
pub mod play_cam;
/// 程序化表面（render.surface）：模型/卷名 → 木纹/墙面/布绒分类。
pub mod surfaces;
pub mod entity;
pub mod prefab;
pub mod entity_ui;
pub mod focus;
pub mod game;
pub mod games_root;
pub mod headless_edit;
pub mod headless_play;
// P0-I：外部模型导入（源 → assets/models/<asset>/ + asset.json）。编辑器拖放与无头命令共用。
pub mod asset_import;
pub mod asset_db;
pub mod pack;
pub mod particles;
pub mod physics_runtime;
pub mod runtime_api;
pub mod host_entry;
#[cfg(not(feature = "game-only"))]
pub mod headless_pipeline;
pub mod runlog;
// 卡死看门狗 + 脚本慢回调计时 + Play 里程碑（默认开启，BECF_STALL_MS 调阈值）。
pub mod stall;
// 计数型性能回归（atlas/quad 不随帧累积、相对耗时比）；仅测试构建编译。
#[cfg(test)]
mod perf_regression;
pub mod input;
pub mod pause;
pub mod physics_integrator;
pub mod physics2d;
// P0-6：2D 编辑器 Collider2D 线框的纯几何/样式层（不依赖编辑器 UI，可单测）。
pub mod collider_gizmo;
pub mod physics2d_headless;
pub mod trigger_dispatch;
pub mod cloud_volume;
pub mod runtime_spawn;
pub mod scene_bounds;
pub mod scene_io;
// P0-FX：Sky/Water/ProceduralMesh 数据组件（结构体/FIELDS/get-set/往返单测）。
pub mod scene_fx;
pub mod level;
pub mod scaffold;
pub mod scene_meta;
// M-C 取证：per-mesh 三角形级几何计数（背/近平面/出屏/退化），`BECF_SCENE_TRACE` 开关。
pub mod scene_trace;
// P0-ICON：组件图标注册表（场景树行图标 / 类型徽标 / 视口 Gizmo 图标的单一真源）。
pub mod icon_registry;
pub mod skybox;
pub mod scene_runtime;
pub mod script_input;
pub mod sprite2d;
/// C（2026-12-14）：可开关的渲染诊断（每秒一行 draw call/材质/mip/aniso/裁剪）。
pub mod render_diag;
// 2D 瓦片地图（逐格 GPU 四边形）、动画状态机、相机跟随/边界/像素对齐。
pub mod tilemap2d;
pub mod anim2d;
pub mod camera2d;
pub mod projection;
pub mod grid_collision;
pub mod csharp_precheck;
pub mod folder_picker;
/// 教程注册表（编译期内嵌 `docs/**/*.md`，CLI `--guide` 与编辑器帮助面板共用）。
pub mod guides;
pub mod terrain_mesh;
pub mod script_host;
pub mod theme;
pub mod ui;
pub mod ui_widgets;
pub mod text_bench;
pub mod ui_capture;
pub mod ui_runtime;
// 阶段一模型动画：CPU 骨骼蒙皮/姿态采样纯函数（数据源仅 becf_assets::rig/model）。
pub mod skinning;
// 阶段三：SKN1/ANM1 运行时状态、skin_pose/anim_sample 稳定 API 与渲染集成入口。
pub mod skin_runtime;
// 无头资产验收 CLI（`--rig-probe`）：读 .bf 的 SKN1/ANM1/MFP1 做变形统计。
// 文件名用 rig_probe_cli，避免与并行音频组的临时 rig_probe.rs 桩冲突。
pub mod rig_probe_cli;

#[cfg(not(feature = "game-only"))]
pub mod app;
#[cfg(not(feature = "game-only"))]
pub mod caps;
#[cfg(not(feature = "game-only"))]
pub mod editor;
#[cfg(not(feature = "game-only"))]
pub mod hub;
#[cfg(not(feature = "game-only"))]
pub mod panel;

#[cfg(feature = "game-only")]
pub mod play;

// 2026-12-13：脚本内嵌存储（mainstream.dll BECFSCR1 尾块 → BECFPKG1）。
// 仅追加本模块；scene_runtime.rs 内的加载改造由脚本内嵌线负责。
pub mod embedded_scripts;

#[cfg(not(feature = "game-only"))]
pub use app::{run, run_with_hub, AppConfig, HubProjectGame};
#[cfg(not(feature = "game-only"))]
pub use caps::{
    status_badge, ApplyMode, Capability, CapabilityCategory, CapabilityRegistry, CapabilityState,
    ConfigStore, ParamKind, ParamSchema, ParamValue, RenderRuntimeStatus,
};
#[cfg(not(feature = "game-only"))]
pub use editor::{Editor, LogLevel};
#[cfg(not(feature = "game-only"))]
pub use hub::{
    default_pack_dir, default_projects_root, default_user_dir, pack_game_options, repo_root, Hub,
    HubLayout, HubOutcome, PackGameOption, PackMode, PackRequest, ProjectManifest, ProjectRecord,
    ProjectStore,
};
#[cfg(feature = "game-only")]
pub use play::{run, AppConfig};
pub use component::{
    add_default as add_component_default, count as component_count, get_field as component_get,
    registry as component_registry, schema as component_schema, set_field as component_set,
    ComponentData, ComponentKind, ComponentSchema, FieldDef, FieldType, FieldValue,
};
pub use particles::{ParticleRuntime, ParticleSystem, SimSpace, QUALITY_TIER as PARTICLE_QUALITY_TIER};
pub use physics_runtime::{PhysicsRuntime as PhysRuntime, FIXED_DT as PHYS_FIXED_DT};
pub use runtime_api::RuntimeApi;
pub use prefab::{Prefab, PrefabNode};
pub use entity::{
    AudioComp, CameraComp, CameraInstance, CameraPass, CameraPlan, ColliderComp, ColliderShape,
    Entity, EntityId, EntityKind, EntityWorld, LightComp, LightInstance, LightKind, MeshRef,
    ParticleComp, ScriptComp, TerrainComp, Transform, UiComp, UiInstance, UiSpace, UiWidget,
};
pub use focus::{AppMode, ButtonCounter, FocusNav, HitTarget, HitTest};
pub use game::{FrameCtx, Game, HierRow, ItemKind, PropRowDef};
pub use input::{Input, Key};
#[cfg(not(feature = "game-only"))]
pub use panel::CapabilityPanel;
pub use pause::{draw_pause_overlay, draw_settlement_overlay, OverlayAction};
pub use scene_bounds::{node_bounds, subtree_bounds, BoundsSource, NodeBounds};
pub use asset_db::{AssetDb, AssetEntry, AssetKind};
pub use host_entry::{HostEntry, HostManifest};
pub use pack::{check_csharp, pick_folder, run_pack, CsharpCheck, CsDiag, PackOptions, PackProfile, PackReport, PackSink};
pub use scene_io::{save_world_to_path_with, SaveOptions};
pub use scene_meta::{
    active_scene_camera, entity_camera_views, entity_meta, meta_line, pick, scene_metas,
    CameraView, IconType, PickHit, PickShape, SceneMeta,
};
pub use scene_runtime::{ComponentEntry, PlayReport, SceneRuntime};
pub use script_host::{BecfHost, GameHost};
pub use ui::{Btn, Icon, Ui, UiState};

