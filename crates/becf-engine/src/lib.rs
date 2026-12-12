//! becf-engine：窗口、帧循环、输入、立即模式 UI、编辑器外壳。
//! 游戏通过 `Game` trait 接入；引擎不认识任何具体游戏。
//!
//! 两个外壳：
//! - 默认（开发版）：`app`，带编辑器 / 项目中心 / 打包面板；
//! - `game-only`（正式版）：`play`，只有窗口 + 帧循环 + 游戏，编辑器相关模块
//!   **不参与编译**，因此产物里物理上不存在编辑器代码。

pub mod audio;
pub mod capture;
pub mod component;
pub mod editor_assets;
pub mod editor_gizmo;
pub mod entity;
pub mod prefab;
pub mod entity_ui;
pub mod focus;
pub mod game;
pub mod games_root;
pub mod headless_edit;
pub mod input;
pub mod pause;
pub mod physics_integrator;
pub mod scene_io;
pub mod script_host;
pub mod theme;
pub mod ui;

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
pub use script_host::{BecfHost, GameHost};
pub use ui::{Btn, Icon, Ui, UiState};
