//! 编辑器 Edit 态场景渲染（Scene 视图里的“世界”）。
//!
//! 拆库后引擎不内置玩法宿主：Edit 态如果只依赖宿主 `Game::update` 画世界，
//! 打开任意项目（`.bscene`）时视口就只剩网格线。Unity 语义下 Scene 视图由编辑器
//! 自己渲染场景对象，因此这里按 `EditorModel.world` 直接出图：
//!
//! * 网格来源：`Entity.mesh`（`MeshRef{volume,segment}`）
//!   - `volume=obj`（或能解析到 `assets/models/<segment>.obj`）→ OBJ + MTL `Kd`；
//!   - 其它 → `.bf` 卷（`becf_assets::runtime_model::load_runtime_volume`），取 `segment` 段。
//! * 变换：`EntityWorld::world_transform`（父链 pos/yaw/scale）。
//! * 着色：顶点 Lambert（固定方向光 + 环境项），OBJ 颜色取 MTL `Kd`（线性→sRGB）。
//! * 全部走 `Framebuffer::tri_world_g` / `tri_world_outline`（GPU 批），**不做 CPU 像素循环**。
//!
//! 选中剪影（[`EditorSceneRenderer::draw_silhouette`]）：黄色反向壳
//! （`Framebuffer::tri_world_outline`），几何就是模型三角本身，贴真实边缘；
//! **不是 OBB 线框**（OBB 只在 `BECF_EDITOR_OBB=1` 时由 `editor.rs` 画，用于诊断）。
//!
//! 视口：`Framebuffer` 的 `project` 把 NDC 映射到整张帧缓冲，而编辑器视口是窗口
//! 中间的矩形，所以这里把“NDC → 视口矩形”的仿射变换烘进 MVP（[`viewport_matrix`]），
//! 再交给 `set_clip` 裁剪，避免模型画到左右面板上。
//!
//! 本模块不持有编辑器状态、不落盘，只吃 `&EntityWorld` + 相机 + 视口矩形。
//!
//! P0-H：`Entity.uis`（[`crate::ui_runtime`]）在本模块世界渲染之后合成到同一张帧缓冲，
//! 因此无头抓帧（`--capture`）的画面里带 HUD；不经过 `app.rs`。`BECF_UI_RENDER=0` 可关。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use becf_assets::{AnimClip, Rig, SkinWeight};
use becf_core::color::Color;
use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Mat4, Rect, Vec2, Vec3};
use becf_core::texture::Texture;

use crate::entity::{EntityId, EntityWorld};
use crate::game::EditorCamera;
use crate::skin_runtime::{deform_normals, deform_positions, SkinRuntime};

/// 选中剪影色（Unity 选中黄）：`#ffd65c`。
pub const SILHOUETTE_COLOR: u32 = 0x00ff_d65c;
/// 剪影外扩宽度（屏幕像素）。
pub const SILHOUETTE_WIDTH_PX: f32 = 3.0;
/// 默认环境光强（无灯也看清明暗，`manual/02` §9.2 口径）。
pub const AMBIENT: f32 = 0.35;
/// 固定方向光（左上前方，单位向量）。
pub const LIGHT_DIR: [f32; 3] = [-0.408, 0.816, 0.408];
/// 缺材质颜色（品红占位，与资产线“缺图必须报错不静默灰模”一致）。
pub const MISSING_MATERIAL: u32 = 0x00ff_00ff;

/// 一段可绘制网格。
struct Part {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    indices: Vec<u32>,
    skins: Vec<SkinWeight>,
    color: u32,
    /// 每顶点 UV（OBJ `vt` 原样，v 向上）；与 `positions` 等长才可用于采样。
    uvs: Vec<[f32; 2]>,
    /// 材质反照贴图（MTL `map_Kd` → PNG 解码 / `.bf` 卷内嵌 Tex）；`None` 走纯顶点色。
    tex: Option<std::sync::Arc<Texture>>,
}

/// 一个 part 的 GPU 侧打包（网格 + 材质 + 贴图；只建一次）。
struct GpuPartPack {
    /// GL 缓冲缓存 key（`volume|segment|part` 的稳定哈希）。
    key: u64,
    mesh: Rc<becf_gpu::scene_gl::GpuMesh>,
    mat: becf_gpu::scene_gl::GpuMaterial,
    tex: Option<std::sync::Arc<Texture>>,
}

/// 一个实体网格集合。
struct LoadedMesh {
    parts: Vec<Part>,
    /// 命中 `.level` 时的模型 id；用于读取 `skin/<id>` 与 `anim/<id>/<clip>`。
    skin_id: Option<String>,
}

/// 模型级骨骼/动画模板；同一模型的多个实体各自持有独立播放时间。
#[derive(Clone)]
struct SkinAsset {
    rig: Rig,
    clips: Vec<AnimClip>,
}

impl LoadedMesh {
    fn tri_count(&self) -> usize {
        self.parts.iter().map(|p| p.indices.len() / 3).sum()
    }

    /// 每个三角提交一次 GPU 绘制，返回提交的三角形数。
    fn draw(
        &self,
        fb: &mut Framebuffer,
        mvp: &Mat4,
        pos: [f32; 3],
        yaw: f32,
        scale: [f32; 3],
        skin_matrices: Option<&[[f32; 16]]>,
    ) -> usize {
        let mut n = 0;
        for part in &self.parts {
            let mut deformed_positions = Vec::new();
            let mut deformed_normals = Vec::new();
            let has_valid_skin = skin_matrices.is_some()
                && !part.skins.is_empty()
                && part.skins.len() == part.positions.len();
            let positions: &[[f32; 3]] = if has_valid_skin {
                let matrices = skin_matrices.expect("validated above");
                deformed_positions =
                    deform_positions(&part.positions, &part.skins, matrices);
                deformed_normals =
                    deform_normals(&part.normals, &part.skins, matrices);
                &deformed_positions
            } else {
                &part.positions
            };
            let normals: &[[f32; 3]] = if has_valid_skin {
                &deformed_normals
            } else {
                &part.normals
            };

            let mut i = 0;
            while i + 2 < part.indices.len() {
                let (ia, ib, ic) = (
                    part.indices[i] as usize,
                    part.indices[i + 1] as usize,
                    part.indices[i + 2] as usize,
                );
                i += 3;
                let (Some(&pa), Some(&pb), Some(&pc)) =
                    (positions.get(ia), positions.get(ib), positions.get(ic))
                else {
                    continue;
                };
                let na = normals.get(ia).copied().unwrap_or([0.0, 1.0, 0.0]);
                let nb = normals.get(ib).copied().unwrap_or(na);
                let nc = normals.get(ic).copied().unwrap_or(na);
                let a = world_point(pos, yaw, scale, pa);
                let b = world_point(pos, yaw, scale, pb);
                let c = world_point(pos, yaw, scale, pc);
                let (wa, wb, wc) = (
                    rotate_dir(yaw, na),
                    rotate_dir(yaw, nb),
                    rotate_dir(yaw, nc),
                );
                // M-D：有 `map_Kd` 且 UV 完整 → 走 GL 纹理采样（光源仍在顶点，
                // 贴图与顶点色相乘）；否则退回纯顶点色路径。
                if std::env::var_os("BECF_MODEL_UV_DEBUG").is_some() && part.tex.is_some() {
                    eprintln!(
                        "[model-uv] tex=true pos={} uv={} idx={} norm={} uv0={:?} uv1={:?}",
                        part.positions.len(),
                        part.uvs.len(),
                        part.indices.len(),
                        part.normals.len(),
                        part.uvs.first(),
                        part.uvs.get(1)
                    );
                }
                let textured = part.tex.as_ref().filter(|_| {
                    part.uvs.len() == part.positions.len() && part.uvs.len() == positions.len()
                });
                // 贴图网格的反照率来自贴图本身（`map_Kd`），`Kd` 只作为无贴图时的
                // 兜底颜色。旧实现把 `Kd` 与贴图相乘（GL_MODULATE），MTL 里
                // `Kd 0.078 0.102 0.141` 的地面会被二次压暗到近乎全黑：
                // sRGB(Kd)=(79,91,106) × 贴图(≈20,30,45)/255 ≈ (5,9,16)。
                // 因此有贴图时顶点色只承担光照（白底 Lambert），不再乘 `Kd`。
                let shade_base = if textured.is_some() {
                    0x00FF_FFFF
                } else {
                    part.color
                };
                let ca = rgb(lambert_color(shade_base, wa));
                let cb = rgb(lambert_color(shade_base, wb));
                let cc = rgb(lambert_color(shade_base, wc));
                if let Some(tex) = textured {
                    // OBJ/MTL 的 `vt` v 轴向上（v=0 是图片底部），而引擎纹理约定
                    // v=0 = PNG 第 0 行（顶部），故采样前翻 V。
                    let (Some(ua), Some(ub), Some(uc)) =
                        (part.uvs.get(ia), part.uvs.get(ib), part.uvs.get(ic))
                    else {
                        continue;
                    };
                    fb.tri_world_uv_vc(
                        mvp,
                        a,
                        b,
                        c,
                        ua[0],
                        1.0 - ua[1],
                        ub[0],
                        1.0 - ub[1],
                        uc[0],
                        1.0 - uc[1],
                        tex,
                        ca,
                        cb,
                        cc,
                        true,
                    );
                } else {
                    fb.tri_world_g(mvp, a, ca, b, cb, c, cc);
                }
                n += 1;
            }
        }
        n
    }

    /// 选中剪影：每个三角画一次反向壳（GPU），返回提交的三角形数。
    fn outline(
        &self,
        fb: &mut Framebuffer,
        mvp: &Mat4,
        pos: [f32; 3],
        yaw: f32,
        scale: [f32; 3],
        skin_matrices: Option<&[[f32; 16]]>,
    ) -> usize {
        let mut n = 0;
        for part in &self.parts {
            let mut deformed_positions = Vec::new();
            let mut deformed_normals = Vec::new();
            let has_valid_skin = skin_matrices.is_some()
                && !part.skins.is_empty()
                && part.skins.len() == part.positions.len();
            let positions: &[[f32; 3]] = if has_valid_skin {
                let matrices = skin_matrices.expect("validated above");
                deformed_positions =
                    deform_positions(&part.positions, &part.skins, matrices);
                deformed_normals =
                    deform_normals(&part.normals, &part.skins, matrices);
                &deformed_positions
            } else {
                &part.positions
            };
            let normals: &[[f32; 3]] = if has_valid_skin {
                &deformed_normals
            } else {
                &part.normals
            };

            let mut i = 0;
            while i + 2 < part.indices.len() {
                let (ia, ib, ic) = (
                    part.indices[i] as usize,
                    part.indices[i + 1] as usize,
                    part.indices[i + 2] as usize,
                );
                i += 3;
                let (Some(&pa), Some(&pb), Some(&pc)) =
                    (positions.get(ia), positions.get(ib), positions.get(ic))
                else {
                    continue;
                };
                let na = normals.get(ia).copied().unwrap_or([0.0, 1.0, 0.0]);
                let nb = normals.get(ib).copied().unwrap_or(na);
                let nc = normals.get(ic).copied().unwrap_or(na);
                let a = world_point(pos, yaw, scale, pa);
                let b = world_point(pos, yaw, scale, pb);
                let c = world_point(pos, yaw, scale, pc);
                let na3 = Vec3::new(na[0], na[1], na[2]);
                let nb3 = Vec3::new(nb[0], nb[1], nb[2]);
                let nc3 = Vec3::new(nc[0], nc[1], nc[2]);
                fb.tri_world_outline(
                    mvp,
                    a,
                    b,
                    c,
                    na3,
                    nb3,
                    nc3,
                    SILHOUETTE_COLOR,
                    SILHOUETTE_WIDTH_PX,
                );
                n += 1;
            }
        }
        n
    }
}

/// Edit 态场景渲染器（网格缓存 + 每帧统计）。
pub struct EditorSceneRenderer {
    /// `"<volume>|<segment>"` → 网格（`None` 表示解析失败，避免每帧重复读盘）。
    cache: HashMap<String, Option<Rc<LoadedMesh>>>,
    /// 本帧是否把 `Entity.uis`（Canvas/HUD）贴到画面上。Game 视图=true，Scene=false。
    pub world_ui_visible: bool,
    /// 上一帧实际参与绘制的节点数。
    pub nodes: usize,
    /// 上一帧提交的三角形数。
    pub tris: usize,
    /// 上一帧“有 mesh 引用但资源缺失”的节点数。
    pub missing: usize,
    /// 本帧剪影提交的三角形数。
    pub sil_tris: usize,
    /// 上次剪影日志的 (实体, 三角数)，用于只在变化时打一行。
    logged_sil: Option<(u64, usize)>,
    /// 首帧诊断日志是否已打。
    logged: bool,
    /// 上一帧画出的图标屏幕位置 `(实体 id, x, y)`，供拾取（图标命中优先）与
    /// 名称标签复用；纯 GPU 绘制结果的位置回执，不读回像素。
    icon_screens: Vec<(u64, f32, f32)>,
    /// P0-E：上一帧地形三角形数（真实高度场网格）。
    pub terrain_tris: usize,
    /// P0-E：上一帧体积云片层三角形数（GPU 加法积分，L0）。
    pub cloud_tris: usize,
    /// P0-E：体积云 fatal（GPU 缺失 / GL fatal；有值时不得当作"画成功"）。
    pub cloud_fatal: Option<String>,
    /// 体积云质量档（写日志/报告）。
    pub cloud_tier: &'static str,
    /// P0-H：上一帧 UI 绘制调用数（可见节点数）。
    pub ui_draws: usize,
    /// P0-H：上一帧 Canvas 数 / UI 节点数。
    pub ui_canvases: usize,
    pub ui_nodes: usize,
    /// P0-H：UI 字体（懒加载，缺失时只画矩形）。
    ui_font: Option<becf_core::text::FontSet>,
    /// P0-H：上次写 UI 日志的签名（变更才写，避免每帧刷屏）。
    ui_sig: String,
    /// P0-SKY：上一帧天空模式（已回退后的实际模式）。
    pub sky_mode: crate::skybox::SkyboxMode,
    /// P0-SKY：上一帧天空三角形数。
    pub sky_tris: usize,
    /// P0-SKY：天空 fatal（无 GPU / cubemap 回退原因）。
    pub sky_fatal: Option<String>,
    /// 模型 id → 从 `.level` 读取的 SKN1/ANM1 模板；`None` 表示无骨骼。
    skin_assets: HashMap<String, Option<SkinAsset>>,
    /// 实体 id → 独立动画播放状态（同一模型可多实例、不同时间）。
    skin_states: HashMap<u64, SkinRuntime>,
    /// 上一帧墙钟时间，用于编辑器/无头抓帧的真实 dt 推进。
    skin_clock: Option<Instant>,
    /// 已打印过读取日志的模型 id，避免每帧刷屏。
    skin_logged: HashSet<String>,
    /// 外部骨骼矩阵提供者（实体 id → 每关节蒙皮矩阵 `G·IBM`，列主序）。
    ///
    /// 供 `animator_runtime::AnimatorDirector` 等外部动画源把算好的骨骼矩阵直接
    /// 送进渲染（CPU 路径 `deform_*` 与 GPU 路径 `u_bones[]` 共用同一份）。
    /// 未命中的实体回落到 `skin/<id>`（`.level` SKN1/ANM1）路径。
    external_poses: HashMap<u64, Vec<[f32; 16]>>,
    /// P0-ICON：本帧真正画出了几何的实体（这些不叠图标，几何本身就是标识）。
    drawn_meshes: HashSet<u64>,
    /// P0-ICON：本帧「有 Mesh 组件但资产没解析出来」的实体（图标要变告警色）。
    missing_meshes: HashSet<u64>,
    /// P0-ICON：本帧「Mesh 组件被隐藏（`mesh.visible=false`）」的实体——
    /// 这是用户主动隐藏，不是资产缺失，图标照常画但不报红。
    hidden_meshes: HashSet<u64>,
    /// Edit 态由宿主冻结到 bind；Play 态才按 dt 推进。
    skin_playing: bool,
    /// 2D 精灵（纹理缓存 + 帧动画运行态）。
    sprites: crate::sprite2d::SpriteRenderer2D,
    /// 上一帧提交的精灵四边形数。
    pub sprite_quads: usize,
    /// 上一帧精灵硬失败（无 GPU 后端等）。非空 = 该帧一个精灵都没画。
    pub sprite_fatal: Option<String>,
    /// M-C 取证：`BECF_SCENE_TRACE` 打开后的帧序号（仅诊断用，不参与渲染）。
    trace_frame: u64,
    // ── GPU 场景通道（Game/Play 视图：阴影贴图 + 贴图 albedo + 环境 IBL + 水面焦散） ──
    /// GPU 通道句柄（隐藏 GL 上下文 + FBO；首次 Game 帧懒建）。
    gpu: crate::scene_gpu::GpuSceneRenderer,
    /// `"<volume>|<segment>"` → 每 part 的 GPU 网格包（只转换一次，禁止每帧重建）。
    gpu_meshes: HashMap<String, Rc<Vec<GpuPartPack>>>,
    /// 本帧 GPU 通道统计（`[frame] shadow_ms/water_ms` 用）。
    pub gpu_stats: crate::scene_gpu::GpuFrameStats,
    /// 场景时间（秒；水面波纹/焦散/泡沫动画的时间基准，宿主每帧写）。
    /// 两个写入点：编辑器 Scene 视图 = `app.rs` 的 `self.time`；Play/Host（正式包
    /// `LevelGame::update`）= Play 时钟累计。2026-12-16 晚之前 `LevelGame` 从不写 →
    /// 正式包恒 0 → 海浪静止。
    pub scene_time: f32,
    /// GPU 通道是否接管了上一帧（诊断/验收回执）。
    pub gpu_active: bool,
    /// 第三轮 LOD 滞回：实体 id → 上一帧实际档位（0=原段 / 1=LOD1 / 2=LOD2）。
    /// 落在滞回保持带时维持上一档，避免相机在阈值附近抖动时 LOD 反复切换。
    lod_levels: HashMap<u64, u8>,
    /// 第五轮 LOD 淡入：实体 id → 进行中的双档交叉溶解（旧段淡出 / 新段淡入）。
    lod_fades: HashMap<u64, LodFade>,
    /// 渲染帧计数（每帧 `draw_with_projection` +1）。淡入按帧推进：
    /// Edit 态 `scene_time` 冻结（app 只在 Playing 推进 self.time），帧计数保证
    /// 编辑器 Scene 视图里相机移动触发的溶解也能走完。
    lod_frame: u64,
    /// 单次溶解时长（帧）；0 = 关闭淡入（切换瞬时，等价第三轮行为）。
    /// `BECF_LOD_FADE_FRAMES` 覆盖（夹到 0..=240）。
    lod_fade_frames: u32,
}

/// 编辑器场景图标类型（Unity 语义：Gizmos 图标，屏幕尺寸恒定）。
///
/// P0-ICON 起**不再在本文件维护枚举**：全部图标类型由
/// [`crate::icon_registry::IconKind`] 提供（单一真源），这里只负责画形状。
/// 保留 `pub use` 是为了不破坏既有 `editor_render::IconKind::…` 调用点。
pub use crate::icon_registry::IconKind;

/// 一个待绘制的图标实例（由编辑器按实体组件推导，渲染器只负责 GPU 出图）。
pub struct IconInstance {
    pub id: u64,
    pub pos: [f32; 3],
    pub kind: IconKind,
    pub selected: bool,
    /// 带 Script 组件：右上角角标。
    pub script: bool,
}

impl EditorSceneRenderer {
    /// 第三轮收口：把 `render.shadow.quality` 面板值同步到 GPU 场景通道阴影档位。
    pub fn set_shadow_quality_cap(&mut self, s: &str) -> bool {
        self.gpu.set_shadow_quality_cap(s)
    }

    /// 上一帧图标屏幕位置（实体 id, x, y）。
    pub fn icon_screens(&self) -> &[(u64, f32, f32)] {
        &self.icon_screens
    }

    /// P0-ICON：上一帧真正画出几何的实体（供编辑器/测试核对「谁需要图标兜底」）。
    pub fn drawn_mesh_ids(&self) -> &HashSet<u64> {
        &self.drawn_meshes
    }

    /// P0-ICON：上一帧有 Mesh 组件但资产缺失的实体。
    pub fn missing_mesh_ids(&self) -> &HashSet<u64> {
        &self.missing_meshes
    }

    /// P0-ICON：上一帧 MeshRenderer 被主动隐藏的实体（图标照画，但压暗）。
    pub fn hidden_mesh_ids(&self) -> &HashSet<u64> {
        &self.hidden_meshes
    }
}

impl Default for EditorSceneRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl EditorSceneRenderer {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            world_ui_visible: true,
            nodes: 0,
            tris: 0,
            missing: 0,
            sil_tris: 0,
            logged_sil: None,
            logged: false,
            icon_screens: Vec::new(),
            terrain_tris: 0,
            cloud_tris: 0,
            cloud_fatal: None,
            cloud_tier: crate::cloud_volume::QUALITY_TIER,
            sky_mode: crate::skybox::SkyboxMode::Procedural,
            sky_tris: 0,
            sky_fatal: None,
            ui_draws: 0,
            ui_canvases: 0,
            ui_nodes: 0,
            ui_font: None,
            ui_sig: String::new(),
            skin_assets: HashMap::new(),
            skin_states: HashMap::new(),
            skin_clock: None,
            skin_logged: HashSet::new(),
            external_poses: HashMap::new(),
            drawn_meshes: HashSet::new(),
            missing_meshes: HashSet::new(),
            hidden_meshes: HashSet::new(),
            skin_playing: true,
            sprites: crate::sprite2d::SpriteRenderer2D::new(),
            sprite_quads: 0,
            sprite_fatal: None,
            trace_frame: 0,
            gpu: crate::scene_gpu::GpuSceneRenderer::new(),
            gpu_meshes: HashMap::new(),
            gpu_stats: crate::scene_gpu::GpuFrameStats::default(),
            scene_time: 0.0,
            gpu_active: false,
            lod_levels: HashMap::new(),
            lod_fades: HashMap::new(),
            lod_frame: 0,
            lod_fade_frames: lod_fade_duration_from_env(),
        }
    }

    /// 第三轮：带滞回的 LOD 选段（按实体记忆上一档位）。
    /// 首帧（无历史）按原始阈值；之后升档需超过阈值 + 滞回带，降档需低于阈值 − 滞回带。
    ///
    /// 第五轮：档位发生变化时启动一次双档交叉溶解（[`LodFade`]），GPU 通道在过渡期间
    /// 同时提交旧档（alpha 1→0）与新档（alpha 0→1）。首帧不淡入（保持旧行为）。
    fn pick_lod<'a>(
        &mut self,
        id: u64,
        mesh: &'a crate::entity::MeshRef,
        dist: f32,
    ) -> &'a str {
        // 无头取证钩子（BECF_LOD_DEMO_TRIGGER_FRAME）：仅替换 LOD 判定距离，不动相机。
        let dist = demo_lod_distance(dist, self.lod_frame);
        self.pick_lod_at(id, mesh, dist, self.lod_frame)
    }

    /// 同 [`Self::pick_lod`]，但显式指定帧号（单测用；生产走 `self.lod_frame`）。
    fn pick_lod_at<'a>(
        &mut self,
        id: u64,
        mesh: &'a crate::entity::MeshRef,
        dist: f32,
        frame: u64,
    ) -> &'a str {
        let prev = self.lod_levels.get(&id).copied();
        let (seg, level) = select_lod_segment_hysteretic(
            mesh.segment.as_str(),
            mesh.lod1_segment.as_str(),
            mesh.lod1_distance,
            mesh.lod2_segment.as_str(),
            mesh.lod2_distance,
            dist,
            prev,
            LOD_HYSTERESIS,
        );
        // 清理已走完的旧过渡（GPU 路径通常已在 lod_fade_view 清理，这里兜底）。
        if let Some(f) = self.lod_fades.get(&id) {
            if frame.saturating_sub(f.start_frame) >= f.duration as u64 {
                self.lod_fades.remove(&id);
            }
        }
        if let Some(prev_level) = prev {
            if prev_level != level && self.lod_fade_frames > 0 {
                let from_seg = lod_segment_for_level(mesh, prev_level);
                let to_seg = seg;
                // 新旧段名都非空且确实不同才溶解；同段（配置缺失回退）无视觉变化，不建过渡。
                if !from_seg.trim().is_empty()
                    && !to_seg.trim().is_empty()
                    && from_seg != to_seg
                {
                    self.lod_fades.insert(
                        id,
                        LodFade {
                            from_level: prev_level,
                            from_segment: from_seg.to_string(),
                            to_level: level,
                            to_segment: to_seg.to_string(),
                            start_frame: frame,
                            duration: self.lod_fade_frames,
                        },
                    );
                } else {
                    self.lod_fades.remove(&id);
                }
            }
        }
        self.lod_levels.insert(id, level);
        seg
    }

    /// 取实体当前的 LOD 溶解视图：`(旧段名, 旧档 alpha, 新档 alpha)`。
    ///
    /// 过渡结束（或被关闭）返回 `None` 并清理状态。`old_alpha`/`new_alpha` 已做
    /// smoothstep 插值；调用方据此决定是否额外提交旧档网格。
    fn lod_fade_view(&mut self, id: u64, frame: u64) -> Option<(String, f32, f32)> {
        let duration = self.lod_fade_frames;
        if duration == 0 {
            self.lod_fades.remove(&id);
            return None;
        }
        let fade = self.lod_fades.get(&id)?.clone();
        let elapsed = frame.saturating_sub(fade.start_frame);
        let p = lod_fade_progress(elapsed, fade.duration);
        if p >= 1.0 {
            self.lod_fades.remove(&id);
            return None;
        }
        Some((fade.from_segment, 1.0 - p, p))
    }

    /// 外部骨骼矩阵提供者接口：整体替换本渲染器的外部姿态表。
    ///
    /// 键 = 实体 id（`EntityId::as_u64()`），值 = 每关节蒙皮矩阵（`[f32;16]`
    /// 列主序，与 `becf_assets::deform_positions` 的 `skin_mats` 同布局）。
    /// 传空表即清空。渲染器对表中命中的蒙皮实体优先使用这里的矩阵，
    /// 不再走 `.level` 的 `skin/<id>` 路径；CPU 与 GPU 两条渲染路径一致。
    pub fn set_external_poses(&mut self, poses: HashMap<u64, Vec<[f32; 16]>>) {
        self.external_poses = poses;
    }

    /// 当前外部姿态表条目数（诊断/单测）。
    pub fn external_pose_count(&self) -> usize {
        self.external_poses.len()
    }

    /// 设置是否允许动画时间推进（编辑器 Edit 态应冻结在 bind pose）。
    pub fn set_skin_playing(&mut self, playing: bool) {
        self.skin_playing = playing;
        if !playing {
            self.skin_clock = None;
        }
    }

    /// 图标 GPU overlay：屏幕尺寸恒定的场景图标 + 选中高亮环 + 脚本角标。
    ///
    /// 纯 `fb` 矢量批次（`circle_outline/line_t/rect`），不读回、不 CPU 写像素；
    /// 调用点在世界渲染之后、黄色剪影/gizmo 之前，故图标不会盖住剪影与 gizmo。
    pub fn draw_icons(
        &mut self,
        fb: &mut Framebuffer,
        cam: EditorCamera,
        vp: Rect,
        near_far: (f32, f32),
        icons: &[IconInstance],
    ) {
        self.icon_screens.clear();
        if env_off("BECF_EDITOR_ICONS") {
            return;
        }
        let mvp = Self::view_proj(cam, vp, near_far, fb);
        let (w, h) = (fb.width as f32, fb.height as f32);
        let labels = !env_off("BECF_EDITOR_ICON_LABELS");
        let _ = labels;
        for icon in icons {
            let p = Vec3::new(icon.pos[0], icon.pos[1], icon.pos[2]);
            let Some((x, y, wz)) = screen_of(&mvp, p, w, h) else {
                continue;
            };
            if wz <= 0.0 {
                continue;
            }
            // 视口外（含边框留量）不画，避免溢出到面板。
            if x < vp.x - 14.0 || x > vp.x + vp.w + 14.0 || y < vp.y - 14.0 || y > vp.y + vp.h + 14.0
            {
                continue;
            }
            // P0-ICON：有真实几何画出来的 Mesh 不再叠图标（几何本身即标识），
            // 其余一切组件——包括资产缺失的空 Mesh、无纹理 Sprite、
            // Collider/Rigidbody/Audio/Particle/Animator/Listener/Dialogue——
            // 都必须在视口留下可识别图标，不允许「看不见的组件」。
            let mesh_missing = self.missing_meshes.contains(&icon.id);
            let geom_visible = icon.kind == IconKind::Mesh
                && self.drawn_meshes.contains(&icon.id)
                && !mesh_missing;
            if geom_visible {
                // 仍回执位置，拾取时可优先命中已画出的物体。
                self.icon_screens.push((icon.id, x, y));
                continue;
            }
            self.icon_screens.push((icon.id, x, y));
            let c = Vec2::new(x, y);
            // 缺资源的主图标统一转告警色（红），与「缺材质必报错」口径一致；
            // 主动隐藏的 MeshRenderer 只压暗图标，不报红（用户自己关的，不是错误）。
            let base = if mesh_missing {
                0x00FF_6B6B
            } else if self.hidden_meshes.contains(&icon.id) {
                0x006B_7380
            } else {
                icon.kind.color()
            };
            let col = rgb(base);
            draw_icon_glyph(fb, icon.kind, x, y, col);
            if mesh_missing {
                // 缺资源：右下角实心叹号，和正常 Mesh 图标区分开。
                fb.circle(Vec2::new(x + 9.0, y + 9.0), 3.2, rgb(0x00FF_6B6B));
                fb.line_t(
                    Vec2::new(x + 9.0, y + 6.5),
                    Vec2::new(x + 9.0, y + 9.5),
                    1.5,
                    rgb(0x0010_1318),
                );
            }
            if icon.script {
                // 脚本角标：右上角实心点
                fb.circle(Vec2::new(x + 9.0, y - 9.0), 3.2, rgb(0xFFB020));
            }
            if icon.selected {
                // 选中高亮：与剪影同色的黄色环
                fb.circle_outline(c, 13.0, 2.0, rgb(0xFFD65C));
            }
        }
    }

    /// 构建“视口矩形”视图投影：`proj·view` 之后再烘入 NDC→视口的仿射变换。
    /// 公开给 Play/抓帧/宿主复用：与 Scene 视口完全同一套 MVP（含视口归一化）。
    pub fn view_proj(cam: EditorCamera, vp: Rect, near_far: (f32, f32), fb: &Framebuffer) -> Mat4 {
        let view = Mat4::look_at(cam.eye, cam.target, cam.up);
        let aspect = if vp.h > 1e-6 { vp.w / vp.h } else { 1.0 };
        // 2D 项目：相机自带正交半高，投影/拾取/图标全部走这一条，不再另判模式。
        let proj = match cam.ortho_half_h.filter(|h| *h > 0.0) {
            Some(hh) => Mat4::orthographic(hh * aspect, hh, near_far.0, near_far.1),
            None => Mat4::perspective(cam.fov_y, aspect, near_far.0, near_far.1),
        };
        let mut mvp = proj.mul(&view);
        viewport_matrix(&mut mvp, vp, fb.width as f32, fb.height as f32);
        mvp
    }
}

/// 画一个组件图标字形（P0-ICON）。
///
/// 每种 [`IconKind`] 一个可区分轮廓：灯光是「太阳放射」，Mesh 是立方线框，
/// Collider 是虚线框，Rigidbody 是菱形，Audio 是喇叭，Particle 是散点，
/// Animator 是播放三角，Ui 是版式框，Dialogue 是对话气泡。屏幕尺寸恒定，
/// 不随距离缩放（Unity Gizmos 语义），因此远看也认得出。
pub fn draw_icon_glyph(fb: &mut Framebuffer, kind: IconKind, x: f32, y: f32, col: Color) {
    let c = Vec2::new(x, y);
    match kind {
        IconKind::Empty => {
            // 空对象：虚位立方体（六边形环 + 竖轴 + 肩线）
            fb.circle_outline(c, 8.0, 1.6, col);
            fb.line_t(Vec2::new(x, y - 8.0), Vec2::new(x, y + 8.0), 1.2, col);
            fb.line_t(Vec2::new(x - 5.0, y - 5.0), Vec2::new(x + 5.0, y - 5.0), 1.0, col);
        }
        IconKind::Camera => {
            // 机身 + 视锥（朝右下）
            fb.round_outline(Rect::new(x - 8.0, y - 5.0, 12.0, 10.0), 2.0, 1.6, col);
            fb.line_t(Vec2::new(x + 4.0, y - 4.0), Vec2::new(x + 13.0, y - 8.0), 1.2, col);
            fb.line_t(Vec2::new(x + 4.0, y + 4.0), Vec2::new(x + 13.0, y + 8.0), 1.2, col);
            fb.line_t(Vec2::new(x + 13.0, y - 8.0), Vec2::new(x + 13.0, y + 8.0), 1.0, col);
        }
        IconKind::Light => {
            // 太阳/灯光：实心圆 + 八向光芒（与天空太阳区分开：图标是 Gizmo 不是画面）
            fb.circle(c, 4.6, col);
            for i in 0..8 {
                let a = std::f32::consts::TAU * i as f32 / 8.0;
                let (s, co) = a.sin_cos();
                fb.line_t(
                    Vec2::new(x + co * 7.0, y + s * 7.0),
                    Vec2::new(x + co * 12.0, y + s * 12.0),
                    1.5,
                    col,
                );
            }
        }
        IconKind::Mesh => {
            // 网格：等距立方线框（六个顶点、九条边）
            let p = |dx: f32, dy: f32| Vec2::new(x + dx, y + dy);
            let (tl, tr, bl, br) = (p(-7.0, -3.0), p(4.0, -8.0), p(-7.0, 7.0), p(4.0, 2.0));
            let (ftl, ftr, fbl, fbr) = (p(-2.0, -6.0), p(9.0, -11.0), p(-2.0, 4.0), p(9.0, -1.0));
            for (a, b) in [
                (tl, tr),
                (tr, br),
                (br, bl),
                (bl, tl),
                (ftl, ftr),
                (ftr, fbr),
                (fbr, fbl),
                (fbl, ftl),
                (tl, ftl),
                (tr, ftr),
                (br, fbr),
            ] {
                fb.line_t(a, b, 1.3, col);
            }
        }
        IconKind::Sprite => {
            // 精灵：画框 + 山形（图片语义）
            fb.round_outline(Rect::new(x - 9.0, y - 7.0, 18.0, 14.0), 2.0, 1.5, col);
            fb.line_t(Vec2::new(x - 5.0, y + 4.0), Vec2::new(x - 1.0, y - 2.0), 1.2, col);
            fb.line_t(Vec2::new(x - 1.0, y - 2.0), Vec2::new(x + 3.0, y + 4.0), 1.2, col);
            fb.circle(Vec2::new(x + 5.0, y - 3.0), 1.4, col);
        }
        IconKind::Ui => {
            // UI：版式框（外框 + 两条内容线）
            fb.round_outline(Rect::new(x - 8.0, y - 7.0, 16.0, 14.0), 2.0, 1.5, col);
            fb.line_t(Vec2::new(x - 4.5, y - 2.5), Vec2::new(x + 4.5, y - 2.5), 1.2, col);
            fb.line_t(Vec2::new(x - 4.5, y + 2.0), Vec2::new(x + 1.5, y + 2.0), 1.2, col);
        }
        IconKind::Collider => {
            // 碰撞体：虚线方框（Unity 绿色碰撞线框的图标化）
            let rect = Rect::new(x - 8.0, y - 6.0, 16.0, 12.0);
            draw_dashed_rect(fb, rect, 1.3, col);
        }
        IconKind::Rigidbody => {
            // 刚体：实心菱形 + 中轴
            let d = 8.0;
            fb.line_t(Vec2::new(x, y - d), Vec2::new(x + d, y), 1.5, col);
            fb.line_t(Vec2::new(x + d, y), Vec2::new(x, y + d), 1.5, col);
            fb.line_t(Vec2::new(x, y + d), Vec2::new(x - d, y), 1.5, col);
            fb.line_t(Vec2::new(x - d, y), Vec2::new(x, y - d), 1.5, col);
            fb.line_t(Vec2::new(x, y - d), Vec2::new(x, y + d), 1.0, col);
        }
        IconKind::Audio => {
            // 音频：喇叭 + 两道声波
            fb.line_t(Vec2::new(x - 9.0, y - 3.0), Vec2::new(x - 5.0, y - 3.0), 1.3, col);
            fb.line_t(Vec2::new(x - 5.0, y - 3.0), Vec2::new(x - 1.0, y - 7.0), 1.3, col);
            fb.line_t(Vec2::new(x - 1.0, y - 7.0), Vec2::new(x - 1.0, y + 7.0), 1.3, col);
            fb.line_t(Vec2::new(x - 1.0, y + 7.0), Vec2::new(x - 5.0, y + 3.0), 1.3, col);
            fb.line_t(Vec2::new(x - 5.0, y + 3.0), Vec2::new(x - 9.0, y + 3.0), 1.3, col);
            fb.line_t(Vec2::new(x - 9.0, y - 3.0), Vec2::new(x - 9.0, y + 3.0), 1.3, col);
            fb.line_t(Vec2::new(x + 2.0, y - 4.0), Vec2::new(x + 5.0, y), 1.2, col);
            fb.line_t(Vec2::new(x + 5.0, y), Vec2::new(x + 2.0, y + 4.0), 1.2, col);
            fb.line_t(Vec2::new(x + 5.0, y - 6.0), Vec2::new(x + 9.0, y), 1.0, col);
            fb.line_t(Vec2::new(x + 9.0, y), Vec2::new(x + 5.0, y + 6.0), 1.0, col);
        }
        IconKind::Particle => {
            // 粒子：中心点 + 四散火花
            fb.circle(c, 2.2, col);
            for (dx, dy) in [(1.0f32, 0.0f32), (-1.0, 0.0), (0.0, -1.0), (0.0, 1.0)] {
                fb.line_t(
                    Vec2::new(x + dx * 4.0, y + dy * 4.0),
                    Vec2::new(x + dx * 9.0, y + dy * 9.0),
                    1.2,
                    col,
                );
            }
            fb.circle(Vec2::new(x + 8.0, y - 7.0), 1.6, col);
            fb.circle(Vec2::new(x - 8.0, y + 7.0), 1.6, col);
        }
        IconKind::Terrain => {
            // 地形：三角山峰 + 地平线
            fb.line_t(Vec2::new(x - 10.0, y + 6.0), Vec2::new(x - 2.0, y - 7.0), 1.4, col);
            fb.line_t(Vec2::new(x - 2.0, y - 7.0), Vec2::new(x + 4.0, y + 2.0), 1.4, col);
            fb.line_t(Vec2::new(x + 4.0, y + 2.0), Vec2::new(x + 10.0, y + 6.0), 1.4, col);
            fb.line_t(Vec2::new(x - 11.0, y + 6.0), Vec2::new(x + 11.0, y + 6.0), 1.2, col);
        }
        IconKind::Cloud => {
            // 体积云：三个交叠圆环
            fb.circle_outline(Vec2::new(x - 5.0, y + 2.0), 6.0, 1.4, col);
            fb.circle_outline(Vec2::new(x + 5.0, y + 2.0), 6.0, 1.4, col);
            fb.circle_outline(Vec2::new(x, y - 3.0), 6.0, 1.4, col);
        }
        IconKind::Script => {
            // 脚本：尖括号 + 中间一点
            fb.line_t(Vec2::new(x - 2.0, y - 6.0), Vec2::new(x - 8.0, y), 1.5, col);
            fb.line_t(Vec2::new(x - 8.0, y), Vec2::new(x - 2.0, y + 6.0), 1.5, col);
            fb.line_t(Vec2::new(x + 2.0, y - 6.0), Vec2::new(x + 8.0, y), 1.5, col);
            fb.line_t(Vec2::new(x + 8.0, y), Vec2::new(x + 2.0, y + 6.0), 1.5, col);
            fb.circle(c, 1.5, col);
        }
        IconKind::Animator => {
            // 动画：圆环 + 播放三角
            fb.circle_outline(c, 8.5, 1.4, col);
            fb.line_t(Vec2::new(x - 2.5, y - 4.5), Vec2::new(x + 4.5, y), 1.4, col);
            fb.line_t(Vec2::new(x + 4.5, y), Vec2::new(x - 2.5, y + 4.5), 1.4, col);
            fb.line_t(Vec2::new(x - 2.5, y + 4.5), Vec2::new(x - 2.5, y - 4.5), 1.4, col);
        }
        IconKind::Listener => {
            // 音频监听器：麦克风（胶囊 + 支架）
            fb.round_outline(Rect::new(x - 3.0, y - 9.0, 6.0, 11.0), 3.0, 1.4, col);
            fb.line_t(Vec2::new(x - 6.0, y - 1.0), Vec2::new(x, y + 6.0), 1.2, col);
            fb.line_t(Vec2::new(x + 6.0, y - 1.0), Vec2::new(x, y + 6.0), 1.2, col);
            fb.line_t(Vec2::new(x, y + 6.0), Vec2::new(x, y + 9.0), 1.2, col);
        }
        IconKind::Dialogue => {
            // 对话：气泡框 + 尾巴 + 两点
            fb.round_outline(Rect::new(x - 9.0, y - 7.0, 18.0, 11.0), 3.0, 1.4, col);
            fb.line_t(Vec2::new(x - 3.0, y + 4.0), Vec2::new(x - 5.0, y + 8.0), 1.3, col);
            fb.line_t(Vec2::new(x - 5.0, y + 8.0), Vec2::new(x + 1.0, y + 4.0), 1.3, col);
            fb.circle(Vec2::new(x - 3.0, y - 1.5), 1.4, col);
            fb.circle(Vec2::new(x + 3.0, y - 1.5), 1.4, col);
        }
        IconKind::Trigger => {
            // 触发区：双圈（内虚外实）
            fb.circle_outline(c, 9.0, 1.4, col);
            draw_dashed_rect(fb, Rect::new(x - 5.0, y - 5.0, 10.0, 10.0), 1.1, col);
        }
        IconKind::Mask => {
            // 精灵遮罩：外框 + 内部实心小矩形（几何裁剪语义，非像素）
            fb.round_outline(Rect::new(x - 9.0, y - 7.0, 18.0, 14.0), 2.0, 1.4, col);
            draw_dashed_rect(fb, Rect::new(x - 4.0, y - 3.0, 8.0, 6.0), 1.2, col);
        }
        IconKind::Sky => {
            // 天空：地平线 + 半轮太阳（与 Light 的放射状太阳区分）。
            fb.line_t(Vec2::new(x - 10.0, y + 5.0), Vec2::new(x + 10.0, y + 5.0), 1.3, col);
            fb.circle(Vec2::new(x + 3.0, y - 1.0), 3.2, col);
            fb.line_t(Vec2::new(x - 7.0, y - 5.0), Vec2::new(x - 3.0, y - 5.0), 1.1, col);
            fb.line_t(Vec2::new(x - 5.0, y - 7.0), Vec2::new(x - 5.0, y - 3.0), 1.1, col);
        }
        IconKind::Water => {
            // 水面：三条起伏波浪线。
            for (row, yy) in [y - 5.0, y, y + 5.0].iter().enumerate() {
                let mut px = x - 9.0;
                let mut py = *yy;
                for k in 1..=6 {
                    let nx = x - 9.0 + k as f32 * 3.0;
                    let ny = yy + if (k + row) % 2 == 0 { 1.6 } else { -1.6 };
                    fb.line_t(Vec2::new(px, py), Vec2::new(nx, ny), 1.3, col);
                    px = nx;
                    py = ny;
                }
            }
        }
        IconKind::ProcMesh => {
            // 程序化网格：不规则岩石五边形 + 内部折痕。
            let pts = [
                Vec2::new(x - 8.0, y + 5.0),
                Vec2::new(x - 6.0, y - 5.0),
                Vec2::new(x + 1.0, y - 8.0),
                Vec2::new(x + 8.0, y - 2.0),
                Vec2::new(x + 6.0, y + 6.0),
            ];
            for i in 0..pts.len() {
                fb.line_t(pts[i], pts[(i + 1) % pts.len()], 1.4, col);
            }
            fb.line_t(Vec2::new(x - 6.0, y - 5.0), Vec2::new(x + 2.0, y + 1.0), 1.0, col);
            fb.line_t(Vec2::new(x + 2.0, y + 1.0), Vec2::new(x + 6.0, y + 6.0), 1.0, col);
        }
    }
}

/// 虚线矩形（碰撞体/触发区图标用；纯线段批，不做像素填充）。
fn draw_dashed_rect(fb: &mut Framebuffer, r: Rect, w: f32, col: Color) {
    let dash = 3.0f32;
    let gap = 3.0f32;
    let step = dash + gap;
    let mut x = r.x;
    while x < r.right() {
        let x2 = (x + dash).min(r.right());
        fb.line_t(Vec2::new(x, r.y), Vec2::new(x2, r.y), w, col);
        fb.line_t(Vec2::new(x, r.bottom()), Vec2::new(x2, r.bottom()), w, col);
        x += step;
    }
    let mut y = r.y;
    while y < r.bottom() {
        let y2 = (y + dash).min(r.bottom());
        fb.line_t(Vec2::new(r.x, y), Vec2::new(r.x, y2), w, col);
        fb.line_t(Vec2::new(r.right(), y), Vec2::new(r.right(), y2), w, col);
        y += step;
    }
}

impl EditorSceneRenderer {
    /// 提交一块地形网格（真实三角形；GPU 走 `tri_world_g` 批次）。返回三角形数。
    fn draw_terrain(
        fb: &mut Framebuffer,
        mvp: &Mat4,
        mesh: &crate::terrain_mesh::TerrainMesh,
        pos: [f32; 3],
        yaw: f32,
        scale: [f32; 3],
    ) -> usize {
        let (sy, cy) = (yaw.sin(), yaw.cos());
        let to_world = |p: &[f32; 3]| -> Vec3 {
            let x = p[0] * scale[0];
            let y = p[1] * scale[1];
            let z = p[2] * scale[2];
            Vec3::new(cy * x + sy * z + pos[0], y + pos[1], -sy * x + cy * z + pos[2])
        };
        for tri in &mesh.indices {
            let (ia, ib, ic) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
            let a = to_world(&mesh.positions[ia]);
            let b = to_world(&mesh.positions[ib]);
            let c = to_world(&mesh.positions[ic]);
            let ca = becf_core::color::hex(mesh.colors[ia]);
            let cb = becf_core::color::hex(mesh.colors[ib]);
            let cc = becf_core::color::hex(mesh.colors[ic]);
            fb.tri_world_g(mvp, a, ca, b, cb, c, cc);
        }
        mesh.indices.len()
    }

    /// 画整个世界（Edit 态，编辑器自由相机）。返回本帧是否提交了三角形。
    ///
    /// `BECF_EDITOR_RENDER=0` 可整层关闭（A/B 诊断）。
    pub fn draw(
        &mut self,
        fb: &mut Framebuffer,
        world: &EntityWorld,
        cam: EditorCamera,
        vp: Rect,
        near_far: (f32, f32),
    ) -> bool {
        self.draw_with_projection(fb, world, cam, vp, near_far, None)
    }

    /// 同 [`Self::draw`]，但可指定 2D 正交投影（`ortho_half_h` = 正交半高）。
    ///
    /// `None` = 透视（编辑器默认）；`Some(h)` = 正交，宽按视口宽高比推导。
    /// 3D 网格、精灵、地形、UI 全部共用这同一个 `mvp`，不会出现"3D 透视 + 2D 正交"混画。
    pub fn draw_with_projection(
        &mut self,
        fb: &mut Framebuffer,
        world: &EntityWorld,
        cam: EditorCamera,
        vp: Rect,
        near_far: (f32, f32),
        ortho_half_h: Option<f32>,
    ) -> bool {
        if env_off("BECF_EDITOR_RENDER") {
            return false;
        }
        // LOD 淡入时钟：每帧 +1（GPU/CPU/剪影共用同一帧号，同帧多次 pick 不重复起过渡）。
        self.lod_frame = self.lod_frame.wrapping_add(1);
        let mvp = match ortho_half_h {
            Some(hh) if hh > 0.0 => {
                let aspect = (vp.w / vp.h.max(1.0)).max(1e-4);
                let proj = Mat4::orthographic(hh * aspect, hh, near_far.0, near_far.1);
                let view = Mat4::look_at(cam.eye, cam.target, cam.up);
                let mut mvp = proj.mul(&view);
                viewport_matrix(&mut mvp, vp, fb.width as f32, fb.height as f32);
                mvp
            }
            _ => Self::view_proj(cam, vp, near_far, fb),
        };
        // ── 屏幕↔世界（`world_to_screen` / `screen_to_world`）的唯一权威 ──
        // 每帧把**真正喂给光栅器**的那张 MVP（已含 viewport 变换，吃掉 letterbox）
        // 发布出去；脚本侧只读它，绝不另拼矩阵。2D/3D 由相机是否带正交半高判定，
        // 与上面 `mvp` 的分支同源。
        let ortho_active = ortho_half_h
            .filter(|h| *h > 0.0)
            .or(cam.ortho_half_h.filter(|h| *h > 0.0));
        crate::projection::publish(
            mvp,
            vp,
            fb.width as f32,
            fb.height as f32,
            if ortho_active.is_some() { 2 } else { 3 },
            near_far.0,
            near_far.1,
        );
        // ── GPU 场景通道（Game/Play 视图）：阴影贴图 + 贴图 albedo + IBL + 水面焦散 ──
        // 成功接管后跳过天空与 CPU 网格绘制；sprite/terrain/cloud/UI 仍走各自路径。
        let gpu_done = self.try_gpu_scene(fb, world, cam, vp, near_far);
        // ── P0-SKY：先天空，再 grid/实体（同一 GPU sky pass；无 GPU 不画、不 CPU 兜底） ──
        let sky_root = asset_roots().into_iter().next();
        let sky = if gpu_done {
            self.sky_mode = crate::skybox::SkyboxMode::Procedural;
            self.sky_tris = 0;
            self.sky_fatal = None;
            crate::skybox::SkyStats {
                mode: crate::skybox::SkyboxMode::Procedural,
                tris: 0,
                pixels: 0,
                fatal: None,
                fell_back: false,
            }
        } else {
            crate::skybox::draw_skybox(
                fb,
                &world.sky,
                &mvp,
                [cam.eye.x, cam.eye.y, cam.eye.z],
                (near_far.1 * 0.85).max(1.0),
                sky_root.as_deref(),
            )
        };
        self.sky_mode = sky.mode;
        self.sky_tris = sky.tris;
        self.sky_fatal = sky.fatal.clone();
        let mut nodes = 0;
        let mut tris = 0;
        let mut missing = 0;
        // M-C 取证：`BECF_SCENE_TRACE` 打开时逐网格收集几何计数（关闭时零开销）。
        let trace_path = std::env::var("BECF_SCENE_TRACE").ok().filter(|s| !s.is_empty());
        let mut trace_rows: Vec<(String, String, crate::scene_trace::MeshStats)> = Vec::new();
        // P0-ICON：清空本帧的「几何/缺资源」回执，供 `draw_icons` 决定是否补图标。
        self.drawn_meshes.clear();
        self.missing_meshes.clear();
        self.hidden_meshes.clear();
        for e in &world.entities {
            if gpu_done {
                break;
            }
            if !e.active || !e.visible {
                continue;
            }
            let Some(mesh) = e.mesh.as_ref() else { continue };
            if !mesh.visible {
                // 主动隐藏 MeshRenderer：几何不画，但图标要留着（灰格，不算缺资源）。
                self.hidden_meshes.insert(e.id.as_u64());
                continue;
            }
            let Some((pos, yaw, scale)) = world.world_transform(e.id) else {
                continue;
            };
            let seg = self.pick_lod(e.id.as_u64(), mesh, camera_distance(cam, pos));
            let key = format!("{}|{}", mesh.volume, seg);
            let loaded = self.resolve(&key, mesh.volume.as_str(), seg);
            let Some(loaded) = loaded else {
                missing += 1;
                self.missing_meshes.insert(e.id.as_u64());
                continue;
            };
            nodes += 1;
            let skin_matrices = self.skin_matrices_for_entity(e.id.as_u64(), &loaded);
            tris += loaded.draw(
                fb,
                &mvp,
                pos,
                yaw,
                scale,
                skin_matrices.as_deref(),
            );
            if trace_path.is_some() {
                let mut st = crate::scene_trace::MeshStats::new();
                for part in &loaded.parts {
                    crate::scene_trace::accumulate(
                        &mut st,
                        &mvp,
                        pos,
                        yaw,
                        scale,
                        &part.positions,
                        &part.indices,
                    );
                }
                trace_rows.push((e.name.clone(), key.clone(), st));
            }
            self.drawn_meshes.insert(e.id.as_u64());
        }
        if let Some(v) = trace_path.as_deref() {
            let path = crate::scene_trace::resolve_path(v);
            self.trace_frame = self.trace_frame.wrapping_add(1);
            if let Err(err) = crate::scene_trace::write_frame(
                &path,
                self.trace_frame,
                [cam.eye.x, cam.eye.y, cam.eye.z],
                [cam.target.x, cam.target.y, cam.target.z],
                (vp.w, vp.h),
                &trace_rows,
            ) {
                // 只报一次，避免每帧刷屏；诊断失败绝不影响出图。
                if self.trace_frame == 1 {
                    eprintln!("[scene-trace] 写 {} 失败：{err}", path.display());
                }
            }
        }

        // ── P0-2D：精灵（真实纹理四边形，GPU 采样 + alpha） ─────────────
        // 与 3D 网格共用同一 mvp / 裁剪；四边形朝向像平面，透视角也看正视图。
        let has_sprite = world
            .entities
            .iter()
            .any(|e| e.active && e.visible && !e.sprites.is_empty());
        if has_sprite {
            let basis = crate::sprite2d::CameraBasis::look_at(cam.eye, cam.target, cam.up);
            let root = std::env::var("BECF_PROJECT_ROOT")
                .ok()
                .filter(|p| !p.is_empty())
                .map(std::path::PathBuf::from);
            let st = self
                .sprites
                .draw(fb, world, &mvp, &basis, root.as_deref());
            self.sprite_quads = st.quads;
            tris += st.quads * 2;
            nodes += st.quads;
            if std::env::var("BECF_SPRITE_DIAG").is_ok() {
                eprintln!("{}", st.log_line());
                // 诊断落盘：`BECF_SPRITE_DIAG=<文件路径>` 时追加一行，避免抓帧时 stderr 被吞。
                if let Ok(p) = std::env::var("BECF_SPRITE_DIAG") {
                    if p.len() > 1 && p != "1" {
                        use std::io::Write;
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
                            let with_sprite = world
                                .entities
                                .iter()
                                .filter(|e| e.active && !e.sprites.is_empty())
                                .count();
                            let _ = writeln!(
                                f,
                                "cam_eye=({:.2},{:.2},{:.2}) entities={} with_sprite={} {}",
                                cam.eye.x,
                                cam.eye.y,
                                cam.eye.z,
                                world.entities.len(),
                                with_sprite,
                                st.log_line()
                            );
                        }
                    }
                }
            }
            if !st.missing.is_empty() {
                // 缺纹理只报一次一行，避免每帧刷屏；不进 silent 回退。
                let sig = st.missing.join(",");
                if self.ui_sig != sig {
                    eprintln!("[sprite] 缺纹理：{sig}");
                }
            }
            self.sprite_fatal = st.fatal.clone();
            if let Some(f) = &st.fatal {
                // 硬失败必须可见：不打日志就整帧没有精灵，等于静默丢功能。
                if self.ui_sig != format!("fatal:{f}") {
                    eprintln!("[sprite] FATAL {f}");
                    self.ui_sig = format!("fatal:{f}");
                }
            }
        } else {
            self.sprite_quads = 0;
            self.sprite_fatal = None;
        }

        // ── P0-E：地形（真实高度场网格）+ 体积云（GPU 片层积分 L0） ──────
        let view_dir = {
            let d = [
                cam.target.x - cam.eye.x,
                cam.target.y - cam.eye.y,
                cam.target.z - cam.eye.z,
            ];
            let l = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-6);
            [d[0] / l, d[1] / l, d[2] / l]
        };
        let mut terrain_tris = 0usize;
        let mut cloud_tris = 0usize;
        let mut cloud_fatal: Option<String> = None;
        // 2026-12-16 第三轮：Ocean 后端（previewr 复刻，独立 WGL 上下文）在
        // `try_gpu_scene` 里已经整帧画完并通过 `fb.blit` 写进像素缓冲（含地形：
        // Terrain 组件 → `ocean_params` 的 TerrainParams）。若这里再往 fb 的
        // gl_fixed 批次喂 CPU 地形三角形，批次 flush 会用自己的 GPU 缓冲覆盖
        // 刚 blit 的画面并留下 GL_INVALID_OPERATION(0x0502) → Game 视口全黑。
        // 因此 Ocean 接管本帧时跳过 CPU 地形/体积云（Terrain 组件由 Ocean 后端画）。
        let ocean_took = gpu_done && self.gpu.stats().ocean;
        for e in &world.entities {
            if ocean_took {
                break;
            }
            if !e.active || !e.visible {
                continue;
            }
            let Some((pos, yaw, scale)) = world.world_transform(e.id) else {
                continue;
            };
            for t in &e.terrains {
                if !t.enabled {
                    continue;
                }
                let mesh = crate::terrain_mesh::build_cached(t);
                terrain_tris += Self::draw_terrain(fb, &mvp, &mesh, pos, yaw, scale);
                nodes += 1;
            }
            for c in &e.clouds {
                if !c.enabled {
                    continue;
                }
                // 红线：禁止 CPU 软渲染兜底；没有 GPU 直接 fatal。
                if fb.gpu_kind().is_none() {
                    cloud_fatal = Some(format!(
                        "体积云需要 GPU（GL/VK），当前 framebuffer 无 GPU 后端：实体 #{} {}",
                        e.id.as_u64(),
                        e.name
                    ));
                    continue;
                }
                let slices = crate::cloud_volume::build_slices(c, pos, view_dir, 0.0);
                for s in &slices {
                    for (tri, color) in crate::cloud_volume::slice_triangles(s) {
                        fb.tri_world_add(
                            &mvp,
                            Vec3::new(tri[0][0], tri[0][1], tri[0][2]),
                            Vec3::new(tri[1][0], tri[1][1], tri[1][2]),
                            Vec3::new(tri[2][0], tri[2][1], tri[2][2]),
                            color,
                        );
                        cloud_tris += 1;
                    }
                }
                nodes += 1;
            }
        }
        if cloud_fatal.is_none() {
            if let Some(f) = fb.take_gpu_fatal() {
                cloud_fatal = Some(format!("GL fatal：{f}"));
            }
        }
        self.terrain_tris = terrain_tris;
        self.cloud_tris = cloud_tris;
        self.cloud_fatal = cloud_fatal.clone();
        if let Some(f) = &cloud_fatal {
            eprintln!("[cloud-volume] FATAL {f}");
        }
        tris += terrain_tris + cloud_tris;

        self.nodes = nodes;
        self.tris = tris;
        self.missing = missing;
        if !self.logged {
            self.logged = true;
            eprintln!(
                "[editor-render] 首帧：可绘制节点={} 三角={} 缺资源={} 实体={}",
                nodes,
                tris,
                missing,
                world.entities.len()
            );
            // 给自动化点选用的屏幕中心（与 `to_screen` 同口径；物理像素）。
            for e in &world.entities {
                if e.mesh.is_none() {
                    continue;
                }
                let Some((pos, _, _)) = world.world_transform(e.id) else {
                    continue;
                };
                let p = Vec3::new(pos[0], pos[1] + e.size[1] * 0.5, pos[2]);
                if let Some((sx, sy, w)) = screen_of(&mvp, p, fb.width as f32, fb.height as f32) {
                    eprintln!(
                        "[editor-render] 屏幕中心 id={} name={} x={sx:.1} y={sy:.1} w={w:.3}",
                        e.id.as_u64(),
                        e.name
                    );
                }
            }
        }
        // P0（2026-12-14）：HUD 只属于 Game 视图。Scene 标签一律不贴世界 UI ——
        // Unity 里 Scene 视图永远看不到 Canvas/HUD，这里由宿主按 tab 显式关闭，
        // 不再"谁画世界就顺带画 HUD"。
        let ui_draws = if self.world_ui_visible {
            self.draw_ui(fb, world, cam, vp)
        } else {
            self.ui_draws = 0;
            self.ui_canvases = 0;
            self.ui_nodes = 0;
            0
        };
        tris > 0 || ui_draws > 0
    }

    /// P0-H：把 `Entity.uis`（Canvas + Graphic）合成到本帧缓冲。
    ///
    /// 布局/命中/绘制全部走 [`crate::ui_runtime`] 的唯一实现；本方法只负责
    /// 每帧调用一次、记账（UI draw call = 可见节点数）并在**内容变化时**写运行日志
    /// （`t=ui_canvas` / `t=ui`），文本改动的 before/after 由脚本宿主 `t=ui_text` 给出。
    fn draw_ui(
        &mut self,
        fb: &mut Framebuffer,
        world: &EntityWorld,
        cam: EditorCamera,
        vp: Rect,
    ) -> usize {
        if env_off("BECF_UI_RENDER") || world.entities.iter().all(|e| e.uis.is_empty()) {
            self.ui_draws = 0;
            self.ui_canvases = 0;
            self.ui_nodes = 0;
            return 0;
        }
        let aspect = if vp.h > 1.0 { vp.w / vp.h } else { 16.0 / 9.0 };
        // Canvas 绑定相机的判定要求"绑定实体 == 当前视口相机实体"，所以优先用场景里
        // 真实启用的相机实体（pipeline 的 run.camera 与该实体对齐时，画面与投影同源）；
        // 场景没有相机时退回编辑器视口相机（Overlay 画布不受影响）。
        let scene_cam = crate::scene_meta::active_scene_camera(world);
        let view = match scene_cam {
            Some(c) => c,
            None => crate::scene_meta::CameraView {
                // 编辑器视口相机没有实体句柄；0 是"固定机位"保留句柄。
                entity: crate::entity::EntityId::from_u64(0),
                index: 0,
                main: true,
                depth: 0,
                eye: [cam.eye.x, cam.eye.y, cam.eye.z],
                target: [cam.target.x, cam.target.y, cam.target.z],
                up: [cam.up.x, cam.up.y, cam.up.z],
                fov_y: cam.fov_y,
                near: 0.05,
                far: 10_000.0,
                frustum: crate::scene_meta::frustum_corners(
                    [cam.eye.x, cam.eye.y, cam.eye.z],
                    {
                        let d = [
                            cam.target.x - cam.eye.x,
                            cam.target.y - cam.eye.y,
                            cam.target.z - cam.eye.z,
                        ];
                        let l = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1e-6);
                        [d[0] / l, d[1] / l, d[2] / l]
                    },
                    [cam.up.x, cam.up.y, cam.up.z],
                    cam.fov_y,
                    aspect,
                    0.05,
                    10_000.0,
                ),
            },
        };
        let frame = crate::ui_runtime::layout(world, vp, Some(&view));
        if frame.nodes.is_empty() && frame.canvases.is_empty() {
            self.ui_draws = 0;
            self.ui_canvases = 0;
            self.ui_nodes = 0;
            return 0;
        }
        let font = self
            .ui_font
            .get_or_insert_with(becf_core::text::FontSet::load_system);
        crate::ui_runtime::draw(&frame, fb, font);

        let draws = frame
            .nodes
            .iter()
            .filter(|n| n.visible && n.rect.w > 0.5 && n.rect.h > 0.5)
            .count();
        self.ui_draws = draws;
        self.ui_canvases = frame.canvases.len();
        self.ui_nodes = frame.nodes.len();

        // 变更才写日志：Canvas 模式/绑定相机 + 每个节点的类型/文本/屏幕矩形。
        let mut sig = String::new();
        for c in &frame.canvases {
            sig.push_str(&format!(
                "C{}|{}|{}|{}|{}|{:.1},{:.1},{:.1},{:.1}|{:?}\n",
                c.entity.as_u64(),
                c.name,
                c.mode.as_str(),
                c.camera,
                u8::from(c.visible),
                c.viewport.x,
                c.viewport.y,
                c.viewport.w,
                c.viewport.h,
                c.skip_reason
            ));
        }
        for n in &frame.nodes {
            sig.push_str(&format!(
                "N{}|{}|{}|{}|{:.1},{:.1},{:.1},{:.1}|{}|{}\n",
                n.entity.as_u64(),
                n.name,
                n.canvas.as_u64(),
                n.widget.as_str(),
                n.rect.x,
                n.rect.y,
                n.rect.w,
                n.rect.h,
                n.text,
                u8::from(n.visible)
            ));
        }
        if sig != self.ui_sig {
            self.ui_sig = sig;
            let canvas_name = |id: crate::entity::EntityId| {
                frame
                    .canvases
                    .iter()
                    .find(|c| c.entity == id)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| format!("#{}", id.as_u64()))
            };
            for c in &frame.canvases {
                crate::runlog::ui_canvas(
                    c.entity.as_u64(),
                    &c.name,
                    c.mode.as_str(),
                    &c.camera,
                    c.sorting_order,
                    c.viewport,
                    c.visible,
                    c.skip_reason.as_deref(),
                    c.node_count,
                );
            }
            for n in &frame.nodes {
                crate::runlog::ui_node(
                    n.entity.as_u64(),
                    &n.name,
                    &canvas_name(n.canvas),
                    n.widget.as_str(),
                    &n.text,
                    n.rect,
                    n.layer,
                    n.visible,
                    n.order,
                );
            }
            crate::runlog::ui_summary(frame.canvases.len(), frame.nodes.len(), draws, fb.width, fb.height);
            eprintln!(
                "[ui] canvases={} nodes={} draws={} viewport={}x{}",
                frame.canvases.len(),
                frame.nodes.len(),
                draws,
                fb.width,
                fb.height
            );
        }
        draws
    }

    /// 给选中实体画黄色反向壳剪影（GPU，贴模型边缘）。
    ///
    /// 返回 `true` 表示提交了剪影三角形；实体没有可用网格时返回 `false`
    /// （调用方不得用 OBB/CPU 轮廓顶替）。
    pub fn draw_silhouette(
        &mut self,
        fb: &mut Framebuffer,
        world: &EntityWorld,
        id: EntityId,
        cam: EditorCamera,
        vp: Rect,
        near_far: (f32, f32),
    ) -> bool {
        if env_off("BECF_EDITOR_SILHOUETTE") {
            return false;
        }
        let Some(e) = world.get(id) else { return false };
        let Some(mesh) = e.mesh.as_ref() else { return false };
        if !mesh.visible {
            return false;
        }
        let Some((pos, yaw, scale)) = world.world_transform(id) else {
            return false;
        };
        let seg = self.pick_lod(id.as_u64(), mesh, camera_distance(cam, pos));
        let key = format!("{}|{}", mesh.volume, seg);
        let Some(loaded) = self.resolve(&key, mesh.volume.as_str(), seg) else {
            return false;
        };
        let mvp = Self::view_proj(cam, vp, near_far, fb);
        let skin_matrices = self.skin_matrices_for_entity(id.as_u64(), &loaded);
        let n = loaded.outline(
            fb,
            &mvp,
            pos,
            yaw,
            scale,
            skin_matrices.as_deref(),
        );
        self.sil_tris = n;
        let marker = (id.as_u64(), n);
        if n > 0 && self.logged_sil != Some(marker) {
            self.logged_sil = Some(marker);
            eprintln!("[editor-silhouette] entity={:?} tris={n} gpu=backface-shell", id);
        }
        n > 0
    }

    /// 从当前挂载的 `.level` 读取 `skin/<id>` 与全部 `anim/<id>/<clip>`。
    fn load_skin_asset(&self, id: &str) -> Option<SkinAsset> {
        let level = crate::level::active()?;
        let rig = level.skin(id)?;
        let clips = level.clips(id);
        Some(SkinAsset { rig, clips })
    }

    fn skin_frame_dt(&mut self) -> f32 {
        let now = Instant::now();
        let dt = self
            .skin_clock
            .map(|last| now.duration_since(last).as_secs_f32())
            .unwrap_or(0.0)
            .clamp(0.0, 0.1);
        self.skin_clock = Some(now);
        dt
    }

    /// 返回实体当前帧的蒙皮矩阵；无 SKN1/权重时返回 `None`，渲染走原 bind 路径。
    fn skin_matrices_for_entity(
        &mut self,
        entity: u64,
        loaded: &LoadedMesh,
    ) -> Option<Vec<[f32; 16]>> {
        let weighted = loaded
            .parts
            .iter()
            .map(|p| p.skins.len())
            .sum::<usize>();
        if weighted == 0 {
            return None;
        }

        // 外部骨骼矩阵提供者优先：本渲染器实例显式注入的表 → 进程级发布表
        // （`animator_runtime` 每帧发布的 Animator/Animation 姿态）。
        if let Some(m) = self.external_poses.get(&entity) {
            return Some(m.clone());
        }
        if let Some(m) = crate::animator_runtime::published_pose(entity) {
            return Some(m);
        }

        let id = loaded.skin_id.clone()?;

        if !self.skin_assets.contains_key(&id) {
            let asset = self.load_skin_asset(&id);
            self.skin_assets.insert(id.clone(), asset);
        }
        let asset = self.skin_assets.get(&id).cloned().flatten()?;

        let dt = self.skin_frame_dt();
        let state = self.skin_states.entry(entity).or_insert_with(|| {
            let mut runtime = SkinRuntime::new(asset.rig.clone());
            for clip in &asset.clips {
                runtime.add_clip(clip.clone());
            }
            if let Ok(wanted) = std::env::var("BECF_SKIN_CLIP") {
                if !wanted.trim().is_empty() {
                    runtime.select_clip(wanted.trim());
                }
            }
            runtime.set_playing(true);
            runtime
        });

        // 验收/截图可冻结到指定时间；否则仅在 Play 态按真实墙钟推进。
        if let Ok(fixed_time) = std::env::var("BECF_SKIN_TIME") {
            if let Ok(t) = fixed_time.parse::<f32>() {
                state.set_playing(false);
                state.set_time(t.max(0.0));
            }
        } else if self.skin_playing {
            state.set_playing(true);
            state.update(dt);
        } else {
            state.set_playing(false);
            state.set_time(0.0);
        }

        let matrices = state.pose_matrices();
        if !self.skin_logged.contains(&id) {
            let clip_names = asset
                .clips
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(",");
            let mut max_deform_delta = 0.0f32;
            for part in &loaded.parts {
                if part.skins.is_empty()
                    || part.skins.len() != part.positions.len()
                {
                    continue;
                }
                let deformed =
                    deform_positions(&part.positions, &part.skins, &matrices);
                for (bind, posed) in part.positions.iter().zip(deformed.iter()) {
                    let delta = ((bind[0] - posed[0]).powi(2)
                        + (bind[1] - posed[1]).powi(2)
                        + (bind[2] - posed[2]).powi(2))
                    .sqrt();
                    max_deform_delta = max_deform_delta.max(delta);
                }
            }
            eprintln!(
                "[editor-skin] model={id} skin=skin/{id} joints={} clips=[{clip_names}] weighted_vertices={weighted} time={:.3}s max_deform_delta={:.6}",
                asset.rig.joints.len(),
                state.time(),
                max_deform_delta
            );
            self.skin_logged.insert(id.clone());
        }
        Some(matrices)
    }

    /// 取网格：首次读盘，失败缓存为 `None`（防止每帧重试/刷屏）。
    fn resolve(
        &mut self,
        key: &str,
        volume: &str,
        segment: &str,
    ) -> Option<Rc<LoadedMesh>> {
        if let Some(hit) = self.cache.get(key) {
            return hit.clone();
        }
        let loaded = load_mesh(volume, segment).map(Rc::new);
        if loaded.is_none() {
            eprintln!("[editor-render] 缺网格：volume={volume} segment={segment}");
        }
        self.cache.insert(key.to_string(), loaded.clone());
        loaded
    }

    /// 取（并缓存）某模型的 GPU 侧每-part 打包。
    fn gpu_pack(&mut self, key: &str, loaded: &LoadedMesh) -> Rc<Vec<GpuPartPack>> {
        if let Some(hit) = self.gpu_meshes.get(key) {
            return hit.clone();
        }
        let mut parts = Vec::with_capacity(loaded.parts.len());
        // 材质识别（当前没有 per-entity 材质组件）：按模型名区分金属，用于反光/IBL 验收。
        // `chrome`/`metal`/`金属` → metallic 0.95 / roughness 0.18；其余 → 非金属 0.8。
        let lk = key.to_ascii_lowercase();
        let metal = lk.contains("chrome") || lk.contains("metal") || key.contains("金属");
        let (rough, metallic) = if metal { (0.18, 0.95) } else { (0.8, 0.0) };
        for (i, p) in loaded.parts.iter().enumerate() {
            let n = p.positions.len();
            let normals = if p.normals.len() == n {
                p.normals.clone()
            } else {
                vec![[0.0, 1.0, 0.0]; n]
            };
            let uvs = if p.uvs.len() == n {
                p.uvs.clone()
            } else {
                vec![[0.0, 0.0]; n]
            };
            // GPU 蒙皮：权重/关节下标随网格上传（与 positions 等长才有效）。
            let (skin_weights, skin_joints) = if p.skins.len() == n {
                p.skins
                    .iter()
                    .map(|s| {
                        (
                            s.weights,
                            [
                                s.joints[0] as f32,
                                s.joints[1] as f32,
                                s.joints[2] as f32,
                                s.joints[3] as f32,
                            ],
                        )
                    })
                    .unzip()
            } else {
                (Vec::new(), Vec::new())
            };
            parts.push(GpuPartPack {
                key: gpu_part_key(key, i),
                mesh: Rc::new(becf_gpu::scene_gl::GpuMesh {
                    positions: p.positions.clone(),
                    normals,
                    uvs,
                    indices: p.indices.clone(),
                    skin_weights,
                    skin_joints,
                }),
                // MTL `Kd` → 线性 albedo；默认 roughness 0.8 / 非金属（与旧 CPU 路径的
                // 纯 Lambert 观感接近；金属度留给场景显式指定）。
                mat: crate::scene_gpu::material_of(p.color, rough, metallic),
                tex: p.tex.clone(),
            });
        }
        let rc = Rc::new(parts);
        self.gpu_meshes.insert(key.to_string(), rc.clone());
        rc
    }

    /// 把本帧 3D 网格交给 GPU 场景通道（阴影贴图 / 贴图 albedo / 环境 IBL / 水面焦散）。
    ///
    /// 只在 **Game 视图**（`world_ui_visible`）且透视相机时接管：Scene 视图要保留
    /// grid/gizmo/剪影 的 CPU 叠加层。返回 `true` = 已出图（调用方跳过 CPU 网格绘制）。
    pub fn try_gpu_scene(
        &mut self,
        fb: &mut Framebuffer,
        world: &EntityWorld,
        cam: EditorCamera,
        vp: Rect,
        near_far: (f32, f32),
    ) -> bool {
        if !crate::scene_gpu::GpuSceneRenderer::enabled_by_env() || cam.ortho_half_h.is_some() {
            self.gpu_active = false;
            return false;
        }
        // 1) 收集绘制计划（与 CPU 路径同一过滤：active/visible/资源可用）。
        struct PlanItem {
            owner: u64,
            parts: Rc<Vec<GpuPartPack>>,
            model: Mat4,
            cast_shadow: bool,
            /// GPU 蒙皮矩阵（实体级；None = 非蒙皮 / bind 姿态）。
            bones: Option<Vec<[f32; 16]>>,
            /// 新档（当前选中 LOD）不透明度；溶解期 <1。
            alpha: f32,
            /// 相机距离（透明排序用）。
            sort_dist: f32,
            /// 溶解期的旧档网格包 + 旧档 alpha（None = 无过渡）。
            fade_old: Option<(Rc<Vec<GpuPartPack>>, f32)>,
        }
        let mut plan: Vec<PlanItem> = Vec::new();
        for e in &world.entities {
            if !e.active || !e.visible {
                continue;
            }
            let Some(mesh) = e.mesh.as_ref() else { continue };
            if !mesh.visible {
                continue;
            }
            let Some((pos, yaw, scale)) = world.world_transform(e.id) else {
                continue;
            };
            let dist = camera_distance(cam, pos);
            let seg = self.pick_lod(e.id.as_u64(), mesh, dist);
            let key_s = format!("{}|{}", mesh.volume, seg);
            let Some(loaded) = self.resolve(&key_s, mesh.volume.as_str(), seg)
            else {
                continue;
            };
            // GPU 蒙皮（Animator → GPU 接缝）：外部骨骼矩阵（外部提供者接口 /
            // animator_runtime 发布的姿态）或 `.level` skin/<id> 路径，矩阵随
            // 绘制指令进 `u_bones[]`，顶点着色器按权重混合。无矩阵 = bind 姿态。
            let bones = self.skin_matrices_for_entity(e.id.as_u64(), &loaded);
            let model = Mat4::translation(Vec3::new(pos[0], pos[1], pos[2]))
                .mul(&Mat4::rotation_y(yaw))
                .mul(&Mat4::scale(Vec3::new(scale[0], scale[1], scale[2])));
            let parts = self.gpu_pack(&key_s, &loaded);
            // LOD 交叉溶解：过渡期间新档 alpha=p（0→1），并额外加载旧档以 alpha=1-p 提交。
            // 旧档资源缺失时退化为「新档淡入」（不阻断整帧）。
            let mut alpha = 1.0f32;
            let mut fade_old: Option<(Rc<Vec<GpuPartPack>>, f32)> = None;
            if let Some((old_seg, old_alpha, new_alpha)) =
                self.lod_fade_view(e.id.as_u64(), self.lod_frame)
            {
                alpha = new_alpha;
                if old_alpha > 0.001 {
                    let old_key = format!("{}|{}", mesh.volume, old_seg);
                    if let Some(old_loaded) =
                        self.resolve(&old_key, mesh.volume.as_str(), &old_seg)
                    {
                        let old_parts = self.gpu_pack(&old_key, &old_loaded);
                        fade_old = Some((old_parts, old_alpha));
                    }
                }
            }
            plan.push(PlanItem {
                owner: e.id.as_u64(),
                parts,
                model,
                cast_shadow: mesh.cast_shadow && alpha >= 0.999 && fade_old.is_none(),
                bones,
                alpha,
                sort_dist: dist,
                fade_old,
            });
        }
        // 空场景也可能要出图：场景挂了 Sky/Water/ProceduralMesh 组件（ocean 后端默认开）时，
        // 后端自带几何（沙滩/水面/岩石/棕榈），不能因为"没有 Mesh 实体"就把整帧退回 CPU。
        let fx_only_ok = crate::scene_gpu::GpuSceneRenderer::ocean_enabled_by_env()
            && crate::scene_gpu::world_has_fx(world);
        if plan.is_empty() && !fx_only_ok {
            self.gpu_active = false;
            return false;
        }
        // 2) 组装绘制项（借用 plan 里的 Rc，生命周期覆盖本次 draw）。
        // 每个 PlanItem 先展开新档（alpha=p），再展开溶解中的旧档（alpha=1-p，不投影）。
        let items: Vec<crate::scene_gpu::SceneDrawItem> = plan
            .iter()
            .flat_map(|p| {
                let main = p.parts.iter().map(move |part| crate::scene_gpu::SceneDrawItem {
                    key: part.key,
                    owner: p.owner,
                    mesh: part.mesh.as_ref(),
                    model: p.model,
                    mat: part.mat,
                    tex: part.tex.as_deref(),
                    cast_shadow: p.cast_shadow,
                    bones: p.bones.as_deref(),
                    alpha: p.alpha,
                    sort_dist: p.sort_dist,
                });
                let old = p.fade_old.as_ref().into_iter().flat_map(move |(old_parts, a)| {
                    old_parts.iter().map(move |part| crate::scene_gpu::SceneDrawItem {
                        key: part.key,
                        owner: p.owner,
                        mesh: part.mesh.as_ref(),
                        model: p.model,
                        mat: part.mat,
                        tex: part.tex.as_deref(),
                        cast_shadow: false,
                        bones: p.bones.as_deref(),
                        alpha: *a,
                        sort_dist: p.sort_dist,
                    })
                });
                main.chain(old)
            })
            .collect();
        let ok = self.gpu.draw(fb, world, cam, vp, near_far, &items, self.scene_time);
        self.gpu_stats = self.gpu.stats();
        self.gpu_active = ok;
        if ok {
            self.nodes = plan.len();
            self.tris = self.gpu_stats.tris as usize;
        }
        ok
    }
}

/// `volume|segment|part` 的稳定 GL 缓冲 key（进程内确定；非 0）。
fn gpu_part_key(key: &str, part: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    part.hash(&mut h);
    h.finish() | 1
}

/// `BECF_*` 开关关断判定（`0/false` 视为关）。
fn env_off(name: &str) -> bool {
    std::env::var(name)
        .map(|v| v == "0" || v.eq_ignore_ascii_case("false"))
        .unwrap_or(false)
}

/// 把“NDC → 视口矩形（像素）”烘进 MVP 的裁剪空间。
///
/// `Framebuffer::to_screen` 的口径是 `x=(ndc*0.5+0.5)*W`，所以对 x 需要
/// `x' = a·x + b·w`（`a=vp.w/W`、`b=(2·vp.x+vp.w)/W-1`）；y 因屏幕 y 轴向下，
/// `b=(H-2·vp.y-vp.h)/H`。`Mat4` 用 `m[col][row]` 存储，故按行改。
pub fn viewport_matrix(mvp: &mut Mat4, vp: Rect, w: f32, h: f32) {
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let ax = vp.w / w;
    let bx = (2.0 * vp.x + vp.w) / w - 1.0;
    let ay = vp.h / h;
    let by = (h - 2.0 * vp.y - vp.h) / h;
    for col in 0..4 {
        let r0 = mvp.m[col][0];
        let r1 = mvp.m[col][1];
        let r3 = mvp.m[col][3];
        mvp.m[col][0] = ax * r0 + bx * r3;
        mvp.m[col][1] = ay * r1 + by * r3;
    }
}

/// 世界点 → 屏幕像素（与 `Framebuffer::to_screen` 同口径；返回 (x, y, w)）。
pub fn screen_of(mvp: &Mat4, p: Vec3, w: f32, h: f32) -> Option<(f32, f32, f32)> {
    let m = &mvp.m;
    let x = m[0][0] * p.x + m[1][0] * p.y + m[2][0] * p.z + m[3][0];
    let y = m[0][1] * p.x + m[1][1] * p.y + m[2][1] * p.z + m[3][1];
    let cw = m[0][3] * p.x + m[1][3] * p.y + m[2][3] * p.z + m[3][3];
    if cw <= 1e-4 {
        return None;
    }
    let iw = 1.0 / cw;
    Some(((x * iw * 0.5 + 0.5) * w, (1.0 - (y * iw * 0.5 + 0.5)) * h, cw))
}

/// 世界坐标点（模型局部点 → 世界，yaw 绕 Y、按 scale 缩放；与 `world_transform` 同口径）。
pub fn world_point(pos: [f32; 3], yaw: f32, scale: [f32; 3], p: [f32; 3]) -> Vec3 {
    let (s, c) = (yaw.sin(), yaw.cos());
    let x = p[0] * scale[0];
    let y = p[1] * scale[1];
    let z = p[2] * scale[2];
    Vec3::new(pos[0] + c * x + s * z, pos[1] + y, pos[2] - s * x + c * z)
}

/// 方向（法线）随 yaw 旋转；缩放不参与法线（非等比缩放下近似）。
pub fn rotate_dir(yaw: f32, n: [f32; 3]) -> [f32; 3] {
    let (s, c) = (yaw.sin(), yaw.cos());
    [c * n[0] + s * n[2], n[1], -s * n[0] + c * n[2]]
}

/// 顶点法线 → Lambert 乘色（0xRRGGBB）。
pub fn lambert_color(base: u32, n: [f32; 3]) -> u32 {
    let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
    let (nx, ny, nz) = if len > 1e-6 {
        (n[0] / len, n[1] / len, n[2] / len)
    } else {
        (0.0, 1.0, 0.0)
    };
    let l = LIGHT_DIR;
    let dot = (nx * l[0] + ny * l[1] + nz * l[2]).max(0.0);
    let k = (AMBIENT + (1.0 - AMBIENT) * dot).clamp(0.0, 1.0);
    let r = (((base >> 16) & 0xFF) as f32 * k) as u32;
    let g = (((base >> 8) & 0xFF) as f32 * k) as u32;
    let b = ((base & 0xFF) as f32 * k) as u32;
    (r << 16) | (g << 8) | b
}

/// 0xRRGGBB → `Color`。
pub fn rgb(c: u32) -> Color {
    becf_core::color::rgb(
        ((c >> 16) & 0xFF) as u8,
        ((c >> 8) & 0xFF) as u8,
        (c & 0xFF) as u8,
    )
}

/// 线性 0..1 → sRGB 字节（MTL `Kd` 与渲染器同一转换口径）。
fn linear_to_srgb_byte(c: f32) -> u32 {
    let c = c.clamp(0.0, 1.0);
    let s = if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round() as u32
}

/// 解析 MTL 的 `newmtl`/`Kd` → 材质名 → 0xRRGGBB。
fn parse_mtl_colors(mtl: &str) -> HashMap<String, u32> {
    let mut out = HashMap::new();
    let mut cur = String::new();
    for line in mtl.lines() {
        let t = line.trim();
        if let Some(name) = t.strip_prefix("newmtl") {
            cur = name.trim().to_string();
        } else if let Some(rest) = t.strip_prefix("Kd") {
            if cur.is_empty() {
                continue;
            }
            let v: Vec<f32> = rest
                .split_whitespace()
                .filter_map(|x| x.parse::<f32>().ok())
                .collect();
            if v.len() >= 3 {
                let r = linear_to_srgb_byte(v[0]);
                let g = linear_to_srgb_byte(v[1]);
                let b = linear_to_srgb_byte(v[2]);
                out.insert(cur.clone(), (r << 16) | (g << 8) | b);
            }
        }
    }
    out
}

/// 资源搜索根：`BECF_PROJECT_ROOT` → 场景目录的 `..` → 各 games root。
fn asset_roots() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("BECF_PROJECT_ROOT") {
        if !p.is_empty() {
            v.push(PathBuf::from(p));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        v.push(cwd.clone());
        v.push(cwd.join("projects"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            v.push(dir.to_path_buf());
            if let Some(up) = dir.parent() {
                v.push(up.to_path_buf());
            }
        }
    }
    v
}

/// 在资源根下找 `assets/...` 或裸相对路径。
fn find_asset(rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_file() {
        return Some(rel_path.to_path_buf());
    }
    for root in asset_roots() {
        let cand = root.join(rel);
        if cand.is_file() {
            return Some(cand);
        }
        // games/<项目>/assets/...（BECF_GAMES_ROOT 指到 projects 时）
        if let Ok(rd) = std::fs::read_dir(root.join("games")) {
            for g in rd.flatten() {
                let cand = g.path().join(rel);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        if let Ok(rd) = std::fs::read_dir(&root) {
            for g in rd.flatten() {
                if !g.path().is_dir() {
                    continue;
                }
                let cand = g.path().join(rel);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// 同 [`find_asset`]，但目标是**目录**（`load_bf` 用它定位 `assets/bf`；
/// 之前误用 `find_asset` 的 `is_file()` 判定，导致不在项目 cwd 下时 bf 必丢）。
fn find_asset_dir(rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_dir() {
        return Some(rel_path.to_path_buf());
    }
    for root in asset_roots() {
        let cand = root.join(rel);
        if cand.is_dir() {
            return Some(cand);
        }
        if let Ok(rd) = std::fs::read_dir(&root) {
            for g in rd.flatten() {
                if !g.path().is_dir() {
                    continue;
                }
                let cand = g.path().join(rel);
                if cand.is_dir() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// 载入一个 `MeshRef(volume,segment)`。
fn load_mesh(volume: &str, segment: &str) -> Option<LoadedMesh> {
    let vol = volume.trim();
    let seg = segment.trim();

    // `.level` 编译网格优先于 OBJ/BF 旧路径；volume 可能是 obj/model/空。
    if let Some(mesh) = load_level_mesh(seg) {
        return Some(mesh);
    }

    let is_obj = vol.eq_ignore_ascii_case("obj")
        || vol.is_empty()
        || seg.to_ascii_lowercase().ends_with(".obj");
    if is_obj {
        return load_obj(seg);
    }
    if let Some(m) = load_bf(vol, seg) {
        return Some(m);
    }
    // 3D 渲染线（2026-12-16）：GLB 直读（带动画的 GLB 资产可被 Animator 驱动 +
    // 蒙皮渲染，无需先烘焙成 .level / .bf）。
    load_glb_mesh(vol, seg)
}

/// 从项目资源根读取 GLB 并转成渲染用 `LoadedMesh`（带 skins 权重；无骨骼也能画）。
fn load_glb_mesh(volume: &str, segment: &str) -> Option<LoadedMesh> {
    let bytes = asset_roots()
        .into_iter()
        .find_map(|r| crate::animator_runtime::resolve_glb_bytes(&r, volume, segment))?;
    let meshes = becf_assets::import::load_glb(&bytes).ok()?;
    let mut parts = Vec::new();
    for m in meshes {
        if m.indices.is_empty() || m.positions.is_empty() {
            continue;
        }
        let n = m.positions.len();
        parts.push(Part {
            positions: m.positions,
            normals: if m.normals.len() == n {
                m.normals
            } else {
                vec![[0.0, 1.0, 0.0]; n]
            },
            indices: m.indices,
            skins: m.skins,
            color: 0x00c8_c8d0,
            uvs: m.uvs,
            tex: None,
        });
    }
    if parts.is_empty() {
        return None;
    }
    Some(LoadedMesh {
        parts,
        skin_id: None,
    })
}

/// 解码贴图字节为引擎纹理；模型贴图用 Repeat + Linear（地面平铺 + 远景不闪）。
fn decode_model_texture(bytes: &[u8], name: &str) -> Option<std::sync::Arc<Texture>> {
    let raw = becf_assets::import::png_tex::decode_png(bytes, name).ok()?;
    let tex = Texture::new(raw.width, raw.height, raw.rgba)
        .ok()?
        .with_wrap(becf_core::texture::WrapMode::Repeat)
        .with_filter(becf_core::texture::FilterMode::Linear);
    Some(std::sync::Arc::new(tex))
}

/// 从当前挂载 `.level` 读取 model/skin 段并构造渲染缓存。
fn load_level_mesh(segment: &str) -> Option<LoadedMesh> {
    let level_parts = crate::level::mesh_parts(segment)?;
    let skin_id = crate::level::model_id_for_segment(segment);
    let parts = level_parts
        .into_iter()
        .map(|p| {
            let tex = p.map_kd.as_deref().and_then(|kd| {
                let bytes = crate::level::texture_bytes(kd)?;
                decode_model_texture(&bytes, kd)
            });
            if p.map_kd.is_some() && tex.is_none() {
                eprintln!(
                    "[editor-render] 贴图解码失败 section={segment} map_kd={:?}",
                    p.map_kd
                );
            }
            Part {
                positions: p.positions,
                normals: p.normals,
                indices: p.indices,
                skins: p.skins,
                color: p.color,
                uvs: p.uvs,
                tex,
            }
        })
        .collect();
    Some(LoadedMesh { parts, skin_id })
}

fn load_obj(segment: &str) -> Option<LoadedMesh> {
    // 0) 直接文件路径：Mesh 组件写入的项目相对/绝对路径（可能带 .obj 扩展名、含子目录）。
    //    find_asset 对绝对路径与 BECF_PROJECT_ROOT/cwd 下的相对路径都能解析。
    let norm = segment.replace('\\', "/");
    if norm.to_ascii_lowercase().ends_with(".obj") {
        if let Some(direct) = find_asset(&norm) {
            if direct.is_file() {
                if let Some(mesh) = load_obj_file(&direct) {
                    return Some(mesh);
                }
            }
        }
    }

    // 1) 资产 id / 名字（无扩展名）：目录式布局 `assets/models/<stem>/<stem>.obj`
    //    优先于旧的扁平布局 `assets/models/<stem>.obj`。
    let stem = segment.trim_end_matches(".obj");
    let obj_path = find_asset(&format!("assets/models/{stem}/{stem}.obj"))
        .or_else(|| find_asset(&format!("assets/models/{stem}.obj")))?;
    load_obj_file(&obj_path)
}

/// 读取并解析一个 OBJ 文件（含同目录 .mtl 颜色），转成编辑器绘制用的 Part 列表。
fn load_obj_file(obj_path: &std::path::Path) -> Option<LoadedMesh> {
    let text = std::fs::read_to_string(obj_path).ok()?;
    let mtl = obj_path.with_extension("mtl");
    let mtl_text = std::fs::read_to_string(&mtl).ok();
    let colors = mtl_text
        .as_deref()
        .map(parse_mtl_colors)
        .unwrap_or_default();
    let meshes = becf_assets::import::obj::load_obj_with_mtl(&text, mtl_text.as_deref()).ok()?;
    // M-D（OBJ 直读路径，未走 .level 烘焙）：按 MTL `map_Kd` 解码同目录 PNG。
    let maps = becf_assets::level::parse_mtl_map_kd(mtl_text.as_deref());
    let obj_dir = obj_path.parent().unwrap_or(Path::new("."));
    let mut tex_by_material: HashMap<String, std::sync::Arc<Texture>> = HashMap::new();
    for (mat, rel) in &maps {
        let src = {
            let p = Path::new(rel);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                obj_dir.join(p)
            }
        };
        let Some(bytes) = std::fs::read(&src).ok() else {
            eprintln!("[editor-render] 缺贴图 {}（材质 {mat}）", src.display());
            continue;
        };
        match decode_model_texture(&bytes, rel) {
            Some(t) => {
                tex_by_material.insert(mat.clone(), t);
            }
            None => eprintln!("[editor-render] 贴图解码失败 {}", src.display()),
        }
    }
    let mut parts = Vec::new();
    for m in meshes {
        if m.indices.is_empty() {
            continue;
        }
        let color = colors.get(&m.material).copied().unwrap_or(0x00b0_b0b0);
        let tex = tex_by_material.get(&m.material).cloned();
        parts.push(Part {
            positions: m.positions,
            normals: m.normals,
            indices: m.indices,
            skins: m.skins,
            color,
            uvs: m.uvs,
            tex,
        });
    }
    if parts.is_empty() {
        return None;
    }
    Some(LoadedMesh {
        parts,
        skin_id: None,
    })
}

fn load_bf(volume: &str, segment: &str) -> Option<LoadedMesh> {
    let bf_root = find_asset_dir("assets/bf")
        .and_then(|p| p.parent().map(|x| x.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("assets/bf"));
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|x| x.to_path_buf()));
    let path = becf_assets::runtime_model::resolve_volume_file(
        &bf_root,
        exe_dir.as_deref(),
        &cwd,
        volume,
    )?;
    let vol = becf_assets::runtime_model::load_runtime_volume(volume, &path).ok()?;
    let want = segment.trim_end_matches(|c| c == '*' || c == '/');
    let mut parts = Vec::new();
    for m in &vol.meshes {
        let hit = m.segment == segment
            || m.segment.ends_with(&format!("/{want}"))
            || m.segment.ends_with(want)
            || m.name == segment;
        if !hit {
            continue;
        }
        if m.indices.is_empty() {
            continue;
        }
        parts.push(Part {
            positions: m.positions.clone(),
            normals: m.normals.clone(),
            indices: m.indices.clone(),
            skins: m.skins.clone(),
            color: m.base_color.max(1),
            uvs: m.uvs.clone(),
            // .bf 卷自带内嵌贴图（BECF Tex 段），直接复用，不再二次解码。
            tex: m.texture.clone(),
        });
    }
    if parts.is_empty() {
        return None;
    }
    Some(LoadedMesh {
        parts,
        skin_id: None,
    })
}

/// 网格三角数（给验收日志/单测用）。
pub fn mesh_tri_count(volume: &str, segment: &str) -> Option<usize> {
    load_mesh(volume, segment).map(|m| m.tri_count())
}

/// LOD 选段（纯函数）：按相机到实体的距离选 原段 / LOD1 / LOD2。
///
/// 规则（自细到粗，先命中先返回）：
/// 1. `lod2_distance > 0`、`lod2_segment` 非空且 `dist >= lod2_distance` → LOD2；
/// 2. `lod1_distance > 0`、`lod1_segment` 非空且 `dist >= lod1_distance` → LOD1；
/// 3. 否则原 `segment`。
///
/// 空段名 / 阈值 ≤0 / NaN 的档位视为未配置（直接跳过，老场景行为不变）。
/// 段名都在同一 volume 内解析（`MeshRef.volume`）。
pub fn select_lod_segment<'a>(
    segment: &'a str,
    lod1_segment: &'a str,
    lod1_distance: f32,
    lod2_segment: &'a str,
    lod2_distance: f32,
    dist: f32,
) -> &'a str {
    if dist.is_finite() {
        if lod2_distance > 0.0
            && !lod2_segment.trim().is_empty()
            && dist >= lod2_distance
        {
            return lod2_segment;
        }
        if lod1_distance > 0.0
            && !lod1_segment.trim().is_empty()
            && dist >= lod1_distance
        {
            return lod1_segment;
        }
    }
    segment
}

/// LOD 滞回带宽（相对阈值的比例）：升档需 `dist >= 阈值*(1+0.10)`，
/// 降档需 `dist < 阈值*(1-0.10)`；即阈值两侧各 10% 为保持带，消除边界抖动。
pub const LOD_HYSTERESIS: f32 = 0.10;

/// LOD 交叉溶解默认时长（帧）。60fps 下约 0.33s；`BECF_LOD_FADE_FRAMES` 可覆盖。
pub const LOD_FADE_FRAMES_DEFAULT: u32 = 20;
/// 溶解时长上限（帧），防止误配超长过渡。
pub const LOD_FADE_FRAMES_MAX: u32 = 240;

/// 一次 LOD 档位切换的双档交叉溶解状态（帧驱动，Edit 态 scene_time 冻结也能走完）。
#[derive(Clone, Debug)]
#[allow(dead_code)] // from_level/to_level 预留给切换诊断日志/调试器
struct LodFade {
    /// 切换前档位（0=原段 / 1=LOD1 / 2=LOD2）。
    from_level: u8,
    /// 切换前段名（旧档网格，淡出）。
    from_segment: String,
    /// 切换后档位。
    to_level: u8,
    /// 切换后段名（新档网格，淡入）。
    to_segment: String,
    /// 起始帧（`EditorSceneRenderer::lod_frame`）。
    start_frame: u64,
    /// 总时长（帧）。
    duration: u32,
}

/// 按档位号取 MeshRef 上配置的段名（0=原段，1=lod1，2=lod2）。
fn lod_segment_for_level<'a>(mesh: &'a crate::entity::MeshRef, level: u8) -> &'a str {
    match level {
        1 => mesh.lod1_segment.as_str(),
        2 => mesh.lod2_segment.as_str(),
        _ => mesh.segment.as_str(),
    }
}

/// 交叉溶解进度（smoothstep）：`elapsed/duration` 夹到 [0,1]；`duration=0` 视为已完成。
///
/// 输出 0 = 完全旧档、1 = 完全新档；旧档 alpha = `1-p`、新档 alpha = `p`。
pub fn lod_fade_progress(elapsed: u64, duration: u32) -> f32 {
    if duration == 0 {
        return 1.0;
    }
    let t = (elapsed as f32 / duration as f32).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 解析淡入时长原始值：`None`/非法用默认；0=关闭淡入；夹到 `[0, 240]`。
fn parse_lod_fade_frames(raw: Option<&str>) -> u32 {
    let Some(v) = raw else {
        return LOD_FADE_FRAMES_DEFAULT;
    };
    match v.trim().parse::<u32>() {
        Ok(n) => n.min(LOD_FADE_FRAMES_MAX),
        Err(_) => LOD_FADE_FRAMES_DEFAULT,
    }
}

/// 解析 `BECF_LOD_FADE_FRAMES`（见 [`parse_lod_fade_frames`]）。
fn lod_fade_duration_from_env() -> u32 {
    parse_lod_fade_frames(std::env::var("BECF_LOD_FADE_FRAMES").ok().as_deref())
}

/// 解析演示触发帧原始值：`None`/非法返回 `None`。
fn parse_demo_trigger_frame(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
}

/// 无头取证钩子：`BECF_LOD_DEMO_TRIGGER_FRAME=N` 时，第 N 帧起把 LOD 判定距离
/// 从近景（2.0，lod_demo 阈值 4.0 内侧）切到远景（8.0，越过升档线 4.4），
/// 强制触发一次真实的滞回升档 + 交叉溶解。相机/实体位置不动，仅替换选段距离。
/// 未设置/非法返回 `None`（用真实相机距离）。
fn lod_demo_trigger_frame() -> Option<u64> {
    parse_demo_trigger_frame(std::env::var("BECF_LOD_DEMO_TRIGGER_FRAME").ok().as_deref())
}

/// 演示用距离覆盖（纯函数）：触发帧之前近距、到达后远距；无钩子时原样返回。
fn demo_lod_distance(real: f32, frame: u64) -> f32 {
    let Some(n) = lod_demo_trigger_frame() else {
        return real;
    };
    if frame < n {
        2.0
    } else {
        8.0
    }
}

/// 演示距离覆盖的纯函数版本（显式触发帧，便于单测）。
fn demo_lod_distance_at(real: f32, frame: u64, trigger: Option<u64>) -> f32 {
    let Some(n) = trigger else {
        return real;
    };
    if frame < n {
        2.0
    } else {
        8.0
    }
}

/// 带滞回的 LOD 选段（纯函数，第三轮收口）。
///
/// 档位：0 = 原段，1 = `lod1_segment`，2 = `lod2_segment`；只有「阈值 > 0 且段名非空」
/// 的档位才算已配置（与 [`select_lod_segment`] 同口径）。
///
/// - `prev_level = None`（实体首帧 / 尚无历史）：直接按原始阈值选档（与旧行为一致，
///   避免起始距离落在滞回带内时永远不切档）；
/// - `prev_level = Some(p)`：先向粗找「`dist >= 阈值*(1+h)`」的最高档（相机瞬移可跨档），
///   再向细逐档检查「`dist < 阈值*(1-h)`」才降档；落在保持带内维持上一档。
/// - 已配置档位为空或 `dist` 非有限 → 原段、档位 0。
/// - `hysteresis` 夹到 `[0, 0.45]`（0 = 无滞回，等价于原始阈值逻辑）。
pub fn select_lod_segment_hysteretic<'a>(
    segment: &'a str,
    lod1_segment: &'a str,
    lod1_distance: f32,
    lod2_segment: &'a str,
    lod2_distance: f32,
    dist: f32,
    prev_level: Option<u8>,
    hysteresis: f32,
) -> (&'a str, u8) {
    // 已配置档位（按档位号升序：LOD1 → LOD2）。
    let mut rungs: Vec<(u8, f32, &'a str)> = Vec::new();
    if lod1_distance > 0.0
        && lod1_distance.is_finite()
        && !lod1_segment.trim().is_empty()
    {
        rungs.push((1, lod1_distance, lod1_segment));
    }
    if lod2_distance > 0.0
        && lod2_distance.is_finite()
        && !lod2_segment.trim().is_empty()
    {
        rungs.push((2, lod2_distance, lod2_segment));
    }
    if rungs.is_empty() || !dist.is_finite() {
        return (segment, 0);
    }
    let h = if hysteresis.is_finite() {
        hysteresis.clamp(0.0, 0.45)
    } else {
        0.0
    };
    let pick = |cur: usize| -> (&'a str, u8) {
        if cur == 0 {
            (segment, 0)
        } else {
            let r = rungs[cur - 1];
            (r.2, r.0)
        }
    };
    let Some(prev) = prev_level else {
        // 首帧：按原始阈值选最高档。
        let mut cur = 0usize;
        for j in 0..rungs.len() {
            if dist >= rungs[j].1 {
                cur = j + 1;
            }
        }
        return pick(cur);
    };
    // 上一档位对应的 rungs 下标（1..=len；0=原段）。上一档位已不再配置 → 按原段起算。
    let mut cur = rungs
        .iter()
        .position(|r| r.0 == prev)
        .map(|i| i + 1)
        .unwrap_or(0);
    // 向粗（升档）：从最高档往回找第一个 dist >= 阈值*(1+h) 的档位（支持跨档瞬移）。
    for j in (cur + 1..=rungs.len()).rev() {
        if dist >= rungs[j - 1].1 * (1.0 + h) {
            cur = j;
            break;
        }
    }
    // 向细（降档）：逐档检查 dist < 阈值*(1-h) 才降档。
    while cur > 0 && dist < rungs[cur - 1].1 * (1.0 - h) {
        cur -= 1;
    }
    pick(cur)
}

/// 相机到实体世界位置的距离（LOD 判定用）。
fn camera_distance(cam: EditorCamera, pos: [f32; 3]) -> f32 {
    let dx = pos[0] - cam.eye.x;
    let dy = pos[1] - cam.eye.y;
    let dz = pos[2] - cam.eye.z;
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// 网格局部 AABB 进程级缓存（F/双击聚焦每帧都会问，不能每帧重读 OBJ）。
fn bounds_cache() -> &'static std::sync::Mutex<HashMap<String, Option<([f32; 3], [f32; 3])>>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, Option<([f32; 3], [f32; 3])>>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// 模型**局部空间**顶点 AABB（`Frame Selected` 的真实包围盒来源）。
///
/// 口径：顶点位置最小值/最大值，不做盒体近似；空网格/缺资源返回 `None`，
/// 由调用方退回实体尺寸或 Transform 原点。
pub fn mesh_bounds(volume: &str, segment: &str) -> Option<([f32; 3], [f32; 3])> {
    let key = format!("{}|{}", volume.trim(), segment.trim());
    if let Ok(g) = bounds_cache().lock() {
        if let Some(hit) = g.get(&key) {
            return *hit;
        }
    }
    let loaded = load_mesh(volume, segment);
    let bounds = loaded.as_ref().and_then(|m| {
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        let mut any = false;
        for part in &m.parts {
            for p in &part.positions {
                any = true;
                for i in 0..3 {
                    if p[i] < lo[i] {
                        lo[i] = p[i];
                    }
                    if p[i] > hi[i] {
                        hi[i] = p[i];
                    }
                }
            }
        }
        if any {
            Some((lo, hi))
        } else {
            None
        }
    });
    if let Ok(mut g) = bounds_cache().lock() {
        g.insert(key, bounds);
    }
    bounds
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{get_field, set_field, ComponentKind, FieldValue};
    use crate::entity::{EntityKind, EntityWorld, MeshRef};

    #[test]
    fn lod_selects_by_distance_thresholds() {
        // base=seg, lod1=mid(>=8), lod2=low(>=20)
        assert_eq!(select_lod_segment("hi", "mid", 8.0, "low", 20.0, 0.0), "hi");
        assert_eq!(select_lod_segment("hi", "mid", 8.0, "low", 20.0, 7.99), "hi");
        assert_eq!(select_lod_segment("hi", "mid", 8.0, "low", 20.0, 8.0), "mid");
        assert_eq!(select_lod_segment("hi", "mid", 8.0, "low", 20.0, 19.99), "mid");
        assert_eq!(select_lod_segment("hi", "mid", 8.0, "low", 20.0, 20.0), "low");
        assert_eq!(select_lod_segment("hi", "mid", 8.0, "low", 20.0, 999.0), "low");
    }

    #[test]
    fn lod_unconfigured_falls_back_to_base() {
        // 只配 LOD1，超过 LOD2 阈值也不切（LOD2 段为空）。
        assert_eq!(select_lod_segment("hi", "mid", 8.0, "", 5.0, 100.0), "mid");
        // 阈值 0 / 负 / NaN = 未配置。
        assert_eq!(select_lod_segment("hi", "mid", 0.0, "", 0.0, 100.0), "hi");
        assert_eq!(select_lod_segment("hi", "mid", -3.0, "", -1.0, 100.0), "hi");
        assert_eq!(select_lod_segment("hi", "mid", f32::NAN, "", f32::NAN, 100.0), "hi");
        // 全未配置 = 老场景行为（原段）。
        assert_eq!(select_lod_segment("hi", "", 0.0, "", 0.0, 3.0), "hi");
    }

    #[test]
    fn lod_hysteresis_holds_inside_deadband_and_switches_outside() {
        let h = LOD_HYSTERESIS; // 0.10
        let sel = |d: f32, prev: Option<u8>, l1: f32, l2: f32| {
            select_lod_segment_hysteretic("hi", "mid", l1, "low", l2, d, prev, h)
        };
        // 首帧（prev=None）：按原始阈值，与旧行为一致。
        assert_eq!(sel(7.99, None, 8.0, 0.0), ("hi", 0));
        assert_eq!(sel(8.0, None, 8.0, 0.0), ("mid", 1));
        assert_eq!(sel(20.0, None, 8.0, 20.0), ("low", 2));

        // 单档（LOD1 阈值 8）：保持带 [8*0.9, 8*1.1]。
        let up1 = 8.0f32 * (1.0 + h);
        let dn1 = 8.0f32 * (1.0 - h);
        // prev=0：8.5 落在保持带内不升档；到 up1 才升。
        assert_eq!(sel(8.5, Some(0), 8.0, 0.0), ("hi", 0));
        assert_eq!(sel(up1 - 1e-3, Some(0), 8.0, 0.0), ("hi", 0));
        assert_eq!(sel(up1, Some(0), 8.0, 0.0), ("mid", 1));
        // prev=1：7.5 保持 LOD1；到 dn1-ε 才回原段。
        assert_eq!(sel(7.5, Some(1), 8.0, 0.0), ("mid", 1));
        assert_eq!(sel(dn1, Some(1), 8.0, 0.0), ("mid", 1));
        assert_eq!(sel(dn1 - 1e-3, Some(1), 8.0, 0.0), ("hi", 0));

        // 两档（8 / 20）：来回抖动时在保持带内不切档。
        let up2 = 20.0f32 * (1.0 + h);
        let dn2 = 20.0f32 * (1.0 - h);
        assert_eq!(sel(21.5, Some(1), 8.0, 20.0), ("mid", 1)); // 20..22 保持 LOD1
        assert_eq!(sel(up2 - 1e-3, Some(1), 8.0, 20.0), ("mid", 1));
        assert_eq!(sel(up2, Some(1), 8.0, 20.0), ("low", 2));
        assert_eq!(sel(19.0, Some(2), 8.0, 20.0), ("low", 2)); // 18..20 保持 LOD2
        assert_eq!(sel(dn2 - 1e-3, Some(2), 8.0, 20.0), ("mid", 1)); // <18 降到 LOD1
        // 逐档降级：dist=7.0 < dn1 时从 LOD2 一路降回原段。
        assert_eq!(sel(7.0, Some(2), 8.0, 20.0), ("hi", 0));
        // 相机瞬移跨档：prev=0 直接到 LOD2。
        assert_eq!(sel(100.0, Some(0), 8.0, 20.0), ("low", 2));

        // hysteresis=0 等价原始阈值逻辑（任意 dist、任意 prev）。
        for d in [0.0f32, 7.99, 8.0, 15.0, 19.99, 20.0, 100.0] {
            for prev in [None, Some(0), Some(1), Some(2)] {
                let (s, _) = select_lod_segment_hysteretic("hi", "mid", 8.0, "low", 20.0, d, prev, 0.0);
                assert_eq!(s, select_lod_segment("hi", "mid", 8.0, "low", 20.0, d), "d={d} prev={prev:?}");
            }
        }

        // 未配置 / 非法输入：老语义（原段）。
        assert_eq!(sel(100.0, Some(1), 0.0, 0.0), ("hi", 0));
        assert_eq!(sel(f32::NAN, Some(1), 8.0, 0.0), ("hi", 0));
        // 上一档位已不再配置（lod1 被清空）：按原段起算（10 在保持带内不切）。
        assert_eq!(sel(10.0, Some(1), 0.0, 20.0), ("hi", 0));
        // 只配 LOD2：22 可切，19 保持，17.9 回原段。
        assert_eq!(sel(up2, Some(0), 0.0, 20.0), ("low", 2));
        assert_eq!(sel(19.0, Some(2), 0.0, 20.0), ("low", 2));
        assert_eq!(sel(dn2 - 1e-3, Some(2), 0.0, 20.0), ("hi", 0));
    }

    #[test]
    fn renderer_pick_lod_remembers_previous_level_per_entity() {
        let mut r = EditorSceneRenderer::new();
        let mut m = MeshRef::default();
        m.segment = "hi".into();
        m.lod1_segment = "mid".into();
        m.lod1_distance = 8.0;
        // 首帧 8.6（原始阈值 >=8）→ 直接 LOD1 并记住档位。
        assert_eq!(r.pick_lod(1, &m, 8.6), "mid");
        // 下一帧退到 7.5（在 [7.2, 8.8] 保持带内）→ 维持 LOD1，不抖动。
        assert_eq!(r.pick_lod(1, &m, 7.5), "mid");
        // 7.0 < 7.2 → 回原段。
        assert_eq!(r.pick_lod(1, &m, 7.0), "hi");
        // 从原段回到 8.5（< 8.8 升档线）→ 维持原段（滞回生效）。
        assert_eq!(r.pick_lod(1, &m, 8.5), "hi");
        // 8.9 >= 8.8 → 升回 LOD1。
        assert_eq!(r.pick_lod(1, &m, 8.9), "mid");
        // 另一实体独立记忆：8.5 首帧按原始阈值 → LOD1。
        assert_eq!(r.pick_lod(2, &m, 8.5), "mid");
        assert_eq!(r.pick_lod(1, &m, 8.5), "mid");
    }

    #[test]
    fn mesh_lod_fields_roundtrip_through_component_schema() {
        let mut w = EntityWorld::new("lod");
        let id = w.insert("LodBot", "LodBot", EntityKind::default());
        w.get_mut(id).unwrap().mesh = Some(MeshRef::default());
        let e = w.get(id).unwrap();
        let m = e.mesh.as_ref().unwrap();
        assert_eq!(m.lod1_distance, 0.0);
        assert_eq!(m.lod2_distance, 0.0);
        assert!(m.lod1_segment.is_empty());
        let d = crate::component::schema(ComponentKind::Mesh)
            .fields
            .iter()
            .find(|f| f.name == "lod1_distance")
            .expect("schema 应有 lod1_distance");
        assert!((d.default_value().as_f32().unwrap_or(-1.0) - 0.0).abs() < 1e-6);
        // schema 里四字段齐全 + 默认值。
        let names: Vec<&str> = crate::component::schema(ComponentKind::Mesh)
            .fields
            .iter()
            .map(|f| f.name)
            .collect();
        for n in ["lod1_segment", "lod1_distance", "lod2_segment", "lod2_distance"] {
            assert!(names.contains(&n), "Mesh schema 缺 {n}: {names:?}");
        }
        // 写入 → 读回（set_field 走编辑器 Inspector 同一条路径）。
        {
            let e = w.get_mut(id).unwrap();
            set_field(e, ComponentKind::Mesh, 0, "lod1_segment", FieldValue::Text("chair_lod1".into()))
                .unwrap();
            set_field(e, ComponentKind::Mesh, 0, "lod1_distance", FieldValue::F32(12.5)).unwrap();
            set_field(e, ComponentKind::Mesh, 0, "lod2_segment", FieldValue::Text("chair_lod2".into()))
                .unwrap();
            set_field(e, ComponentKind::Mesh, 0, "lod2_distance", FieldValue::F32(30.0)).unwrap();
        }
        let e = w.get(id).unwrap();
        let m = e.mesh.as_ref().unwrap();
        assert_eq!(m.lod1_segment, "chair_lod1");
        assert!((m.lod1_distance - 12.5).abs() < 1e-6);
        assert_eq!(m.lod2_segment, "chair_lod2");
        assert!((m.lod2_distance - 30.0).abs() < 1e-6);
        assert_eq!(
            get_field(e, ComponentKind::Mesh, 0, "lod2_segment"),
            Some(FieldValue::Text("chair_lod2".into()))
        );
        // 存盘/读盘（prefab 文本）往返保留 LOD 字段。
        let text = crate::prefab::Prefab::from_world(&w, id).unwrap().to_text();
        assert!(text.contains("lod2_distance 30"), "存盘文本应含 lod2_distance 30：\n{text}");
        assert!(text.contains("chair_lod1"), "存盘文本应含 lod1_segment：\n{text}");
        let back = crate::prefab::Prefab::from_text(&text).unwrap();
        let mesh_comp = back.nodes[0]
            .components
            .iter()
            .find(|c| c.kind == ComponentKind::Mesh)
            .expect("读回应有 Mesh 组件");
        let fields = crate::component::schema(ComponentKind::Mesh).fields;
        let get = |name: &str| -> Option<&FieldValue> {
            let i = fields.iter().position(|f| f.name == name)?;
            mesh_comp.values.get(i)
        };
        assert_eq!(get("lod1_segment"), Some(&FieldValue::Text("chair_lod1".into())));
        assert_eq!(get("lod2_distance"), Some(&FieldValue::F32(30.0)));
        // 负阈值钳到 0。
        {
            let e = w.get_mut(id).unwrap();
            set_field(e, ComponentKind::Mesh, 0, "lod1_distance", FieldValue::F32(-5.0)).unwrap();
        }
        assert_eq!(w.get(id).unwrap().mesh.as_ref().unwrap().lod1_distance, 0.0);
    }

    fn one_weighted_mesh() -> LoadedMesh {
        use becf_assets::SkinWeight;
        LoadedMesh {
            parts: vec![Part {
                positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                normals: vec![[0.0, 0.0, 1.0]; 3],
                indices: vec![0, 1, 2],
                skins: vec![SkinWeight { joints: [0, 0, 0, 0], weights: [1.0, 0.0, 0.0, 0.0] }; 3],
                color: 0x00ff_ffff,
                uvs: vec![[0.0, 0.0]; 3],
                tex: None,
            }],
            skin_id: None,
        }
    }

    fn translate_mat(x: f32, y: f32, z: f32) -> [f32; 16] {
        [
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, x, y, z, 1.0,
        ]
    }

    #[test]
    fn external_pose_provider_feeds_skin_matrices_before_level_path() {
        let mut r = EditorSceneRenderer::new();
        let loaded = one_weighted_mesh();
        // 无任何矩阵（skin_id=None 也无 level 段）→ None（走 bind 路径）。
        assert!(r.skin_matrices_for_entity(424242, &loaded).is_none());
        // 实例级外部提供者接口。
        let mat = translate_mat(2.0, 0.0, 0.0);
        let mut table = HashMap::new();
        table.insert(424242u64, vec![mat]);
        r.set_external_poses(table);
        assert_eq!(r.external_pose_count(), 1);
        let got = r.skin_matrices_for_entity(424242, &loaded).expect("外部矩阵应生效");
        assert_eq!(got.len(), 1);
        assert!((got[0][12] - 2.0).abs() < 1e-6);
        // 未命中实体仍回落原路径 → None。
        assert!(r.skin_matrices_for_entity(424243, &loaded).is_none());
        // 非蒙皮网格即使有外部矩阵也不返回（weighted==0）。
        let mut plain = one_weighted_mesh();
        plain.parts[0].skins.clear();
        assert!(r.skin_matrices_for_entity(424242, &plain).is_none());
    }

    #[test]
    fn animator_published_pose_is_consumed_by_renderer() {
        let loaded = one_weighted_mesh();
        let mut r = EditorSceneRenderer::new();
        crate::animator_runtime::publish_poses(HashMap::from([(
            777001u64,
            vec![translate_mat(0.0, 3.5, 0.0)],
        )]));
        let got = r
            .skin_matrices_for_entity(777001, &loaded)
            .expect("发布的骨骼矩阵应被渲染器消费");
        assert!((got[0][13] - 3.5).abs() < 1e-6);
        // CPU 顶点蒙皮真的位移：顶点 (0,0,0) → (0,3.5,0)。
        let moved = deform_positions(
            &loaded.parts[0].positions,
            &loaded.parts[0].skins,
            &got,
        );
        assert!((moved[0][1] - 3.5).abs() < 1e-5, "moved={:?}", moved[0]);
        crate::animator_runtime::clear_published_poses();
        assert!(r.skin_matrices_for_entity(777001, &loaded).is_none());
    }

    #[test]
    fn mesh_ref_lod_defaults_keep_old_scenes_unchanged() {
        let m = MeshRef::default();
        assert_eq!(m.lod1_distance, 0.0);
        assert_eq!(m.lod2_distance, 0.0);
        assert!(m.lod1_segment.is_empty() && m.lod2_segment.is_empty());
        // 未配置时选段 = 原段（老场景逐字节等价）。
        assert_eq!(
            select_lod_segment(&m.segment, &m.lod1_segment, m.lod1_distance, &m.lod2_segment, m.lod2_distance, 100.0),
            ""
        );
    }

    // ── 第五轮：LOD 双档交叉溶解（淡入） ──────────────────────────────

    #[test]
    fn lod_fade_progress_is_smoothstep_and_clamped() {
        assert_eq!(lod_fade_progress(0, 20), 0.0);
        // 中点 smoothstep(0.5)=0.5。
        assert!((lod_fade_progress(10, 20) - 0.5).abs() < 1e-6);
        assert_eq!(lod_fade_progress(20, 20), 1.0);
        assert_eq!(lod_fade_progress(999, 20), 1.0);
        // duration=0（关闭淡入）视为已完成，避免除零。
        assert_eq!(lod_fade_progress(5, 0), 1.0);
    }

    #[test]
    fn lod_fade_duration_parses_env_with_default_and_cap() {
        assert_eq!(parse_lod_fade_frames(None), LOD_FADE_FRAMES_DEFAULT);
        assert_eq!(parse_lod_fade_frames(Some("")), LOD_FADE_FRAMES_DEFAULT);
        assert_eq!(parse_lod_fade_frames(Some("abc")), LOD_FADE_FRAMES_DEFAULT);
        assert_eq!(parse_lod_fade_frames(Some("0")), 0);
        assert_eq!(parse_lod_fade_frames(Some("30")), 30);
        // 超大值夹到上限，防止误配超长过渡。
        assert_eq!(parse_lod_fade_frames(Some("99999")), LOD_FADE_FRAMES_MAX);
    }

    #[test]
    fn lod_demo_distance_trigger_is_frame_deterministic() {
        // 无钩子：真实距离原样返回。
        assert_eq!(demo_lod_distance_at(4.0, 0, None), 4.0);
        // 触发帧之前近距、到达当帧远距（阈值 4.0，升档线 4.4）。
        assert_eq!(demo_lod_distance_at(4.0, 9, Some(10)), 2.0);
        assert_eq!(demo_lod_distance_at(4.0, 10, Some(10)), 8.0);
        assert_eq!(demo_lod_distance_at(4.0, 100, Some(10)), 8.0);
        // 非法触发帧 = 不覆盖。
        assert_eq!(parse_demo_trigger_frame(Some("x")), None);
        assert_eq!(parse_demo_trigger_frame(Some("42")), Some(42));
    }

    /// 构造一个 hi(0)→mid(1) 阈值 8.0 的实体。
    fn fade_mesh() -> MeshRef {
        let mut m = MeshRef::default();
        m.segment = "hi".into();
        m.lod1_segment = "mid".into();
        m.lod1_distance = 8.0;
        m
    }

    #[test]
    fn renderer_lod_switch_starts_cross_dissolve_and_expires() {
        let mut r = EditorSceneRenderer::new();
        r.lod_fade_frames = 10;
        let m = fade_mesh();
        // 首帧 prev=None：按原始阈值选 LOD1，但不启动溶解（保持旧行为）。
        assert_eq!(r.pick_lod_at(1, &m, 8.6, 0), "mid");
        assert!(r.lod_fade_view(1, 0).is_none());

        // 退到 7.0（< 8*0.9=7.2）→ 降回 hi，第 1 帧启动 mid→hi 溶解。
        assert_eq!(r.pick_lod_at(1, &m, 7.0, 1), "hi");
        let (old_seg, old_a, new_a) = r.lod_fade_view(1, 1).expect("切换后应有溶解");
        assert_eq!(old_seg, "mid");
        assert!((old_a - 1.0).abs() < 1e-6, "起始旧档 alpha=1，实际 {old_a}");
        assert!(new_a.abs() < 1e-6, "起始新档 alpha=0，实际 {new_a}");

        // 第 6 帧（elapsed=5/10）：smoothstep 中点，两档各 0.5。
        let (_, old_a, new_a) = r.lod_fade_view(1, 6).unwrap();
        assert!((old_a - 0.5).abs() < 1e-5);
        assert!((new_a - 0.5).abs() < 1e-5);
        assert!((old_a + new_a - 1.0).abs() < 1e-5);

        // 第 11 帧（elapsed=10）：溶解结束并清理。
        assert!(r.lod_fade_view(1, 11).is_none());
        assert!(!r.lod_fades.contains_key(&1));
    }

    #[test]
    fn renderer_lod_same_level_does_not_restart_fade() {
        let mut r = EditorSceneRenderer::new();
        r.lod_fade_frames = 10;
        let m = fade_mesh();
        r.pick_lod_at(1, &m, 8.6, 0); // → mid
        r.pick_lod_at(1, &m, 7.0, 1); // → hi，溶解 start=1
        // 第 3 帧仍在 hi（滞回带内），不应重置 start_frame。
        assert_eq!(r.pick_lod_at(1, &m, 7.0, 3), "hi");
        let (_, old_a, _) = r.lod_fade_view(1, 3).unwrap();
        // elapsed=2 → smoothstep(0.2)=0.104，旧档已淡出一点；若被重置则会是 1.0。
        assert!(old_a < 0.95, "过渡不应被同档重复触发重置，old_a={old_a}");
        assert!((old_a - (1.0 - 0.104)).abs() < 1e-3);
    }

    #[test]
    fn renderer_lod_fade_first_frame_and_disabled() {
        let mut r = EditorSceneRenderer::new();
        r.lod_fade_frames = 10;
        let m = fade_mesh();
        // 首帧直接选档不淡入。
        r.pick_lod_at(2, &m, 8.6, 0);
        assert!(r.lod_fade_view(2, 0).is_none());

        // 关闭淡入（duration=0）：切换不建过渡，查询恒 None。
        r.lod_fade_frames = 0;
        r.pick_lod_at(2, &m, 7.0, 1);
        assert!(r.lod_fade_view(2, 1).is_none());
        assert!(r.lod_fades.is_empty());
    }

    #[test]
    fn renderer_lod_fade_skipped_when_segments_identical() {
        let mut r = EditorSceneRenderer::new();
        r.lod_fade_frames = 10;
        let mut m = fade_mesh();
        // LOD1 段名与原段相同（配置冗余）：档位变了也没有可溶解的视觉差异。
        m.lod1_segment = "hi".into();
        r.pick_lod_at(3, &m, 8.6, 0);
        assert_eq!(r.pick_lod_at(3, &m, 7.0, 1), "hi");
        assert!(r.lod_fade_view(3, 1).is_none());
    }

    #[test]
    fn renderer_lod_fade_crosses_two_levels_directly() {
        // 0→2 跨档瞬移：旧档=原段、新档=LOD2，不经过 LOD1。
        let mut r = EditorSceneRenderer::new();
        r.lod_fade_frames = 20;
        let mut m = MeshRef::default();
        m.segment = "hi".into();
        m.lod1_segment = "mid".into();
        m.lod1_distance = 8.0;
        m.lod2_segment = "low".into();
        m.lod2_distance = 20.0;
        r.pick_lod_at(4, &m, 8.6, 0); // mid
        assert_eq!(r.pick_lod_at(4, &m, 100.0, 1), "low");
        let (old_seg, _, new_a) = r.lod_fade_view(4, 1).unwrap();
        assert_eq!(old_seg, "mid");
        assert!(new_a.abs() < 1e-6);
    }
}