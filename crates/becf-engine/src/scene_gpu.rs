//! GPU 3D 场景通道（Game / Play 视图）。
//!
//! 定位：把 `becf-gpu::scene_gl` 的着色管线（阴影贴图 / 贴图 albedo / 环境 IBL / 水面焦散）
//! 接进引擎的 3D 出图路径。**只在 Game 视图启用**：Scene 视图仍走 CPU 顶点着色 + grid/gizmo，
//! 避免编辑器叠加层与 GPU 主帧互相覆盖。
//!
//! 坐标/单位口径：
//! * 世界右手系，Y 向上，单位米；
//! * `GpuLight.dir` = **传播方向**（从光源射向场景），与 `LightComp::travel_dir` 同口径；
//! * 水面 = `y = plane_y` 的水平矩形，半边长 = `10 × 实体 scale.xz`（默认 1 → 10m）。
//!
//! 开关（环境变量，`--help` 同步）：
//! * `BECF_SCENE_GPU=0` 关闭整条 GPU 通道（回退旧 CPU 顶点着色路径）；
//! * `BECF_SHADOW_QUALITY=off|low|mid|high`（默认 `mid` = 2048 方向光阴影图）；
//! * `BECF_WATER=0|1` / `BECF_WATER_REFLECT` / `BECF_WATER_CAUSTIC` / `BECF_WATER_SPEED`
//!   / `BECF_WATER_ABSORB` / `BECF_WATER_WAVE` / `BECF_WATER_TIME`（固定 t，复现证据用）。

use std::collections::HashSet;

use becf_core::color;
use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Mat4, Rect, Vec3};
use becf_core::texture::Texture;
use becf_gpu::scene_gl::{
    GpuLight, GpuMaterial, GpuMesh, SceneGl, ShadowQuality, TexImage, WaterConfig,
};
// 基准场景（previewr.html 1:1 移植）在 becf-gpu::scene_ocean：独立 WGL 上下文 +
// 自带几何/着色器，只接受 `OceanParams`；引擎侧负责把场景组件翻译成参数并每帧 blit。
use becf_gpu::scene_ocean::{
    CausticParams, OceanParams, OceanScene, ProcGroup, ShadowParams, SkyParams, SunParams,
    TerrainParams, WaterParams,
};

use crate::entity::{EntityWorld, LightKind};
use crate::game::EditorCamera;

/// 一个待提交的绘制项（引擎侧解析好网格/贴图/材质后交给 GPU 通道）。
pub struct SceneDrawItem<'a> {
    /// GL 缓冲缓存 key（同一模型的所有实例共用一个 key：网格相同，model 矩阵不同）。
    pub key: u64,
    /// 所属实体 id（焦散接收者按实体名筛选）。
    pub owner: u64,
    pub mesh: &'a GpuMesh,
    pub model: Mat4,
    pub mat: GpuMaterial,
    /// albedo 贴图（`Texture.id` 作 GPU 缓存 key，同 id 只上传一次）。
    pub tex: Option<&'a Texture>,
    pub cast_shadow: bool,
    /// GPU 蒙皮：每关节矩阵 `G·IBM`（`[f32;16]` 列主序）；None = 非蒙皮。
    pub bones: Option<&'a [[f32; 16]]>,
    /// 不透明度（0..=1）。<1 时走透明混合 pass（LOD 交叉溶解）；默认 1.0。
    pub alpha: f32,
    /// 透明排序距离（相机到实体的世界距离，越大越远）；不透明项忽略。
    pub sort_dist: f32,
}

/// 一帧 GPU 通道统计（写 `[frame] shadow_ms=… water_ms=…`）。
#[derive(Clone, Copy, Debug, Default)]
pub struct GpuFrameStats {
    pub active: bool,
    pub tris: u64,
    /// 本帧 GPU 场景通道实际提交的 draw call 数（SceneGl: `SceneStats::draw_calls`；
    /// Ocean: `OceanStats::draw_calls`）。供 stats_overlay 显示真实数值
    /// （fb 自己的 gl_fixed 批次在 Scene 视图里只有 0 个 draw call）。
    pub draw_calls: u32,
    pub water: bool,
    pub water_tris: u64,
    pub reflect_tris: u64,
    pub shadow_maps: u32,
    pub shadow_tris: u64,
    pub shadow_ms: f32,
    pub reflect_ms: f32,
    pub water_ms: f32,
    /// 整段（begin→end_frame→blit）墙钟。
    pub total_ms: f32,
    /// 本帧是否走 previewr 复刻的 Ocean 后端（`BECF_OCEAN=1` + 场景有 Water 组件）。
    pub ocean: bool,
    /// Ocean 后端：阴影 pass / 水面 pass 耗时（ms）与总耗时。
    pub ocean_shadow_ms: f32,
    pub ocean_water_ms: f32,
    pub ocean_ms: f32,
    /// Ocean 后端：draw call 数与 pass 数（阴影 + 主帧）。
    pub ocean_draws: u32,
    pub passes: u32,
}

pub struct GpuSceneRenderer {
    gl: Option<SceneGl>,
    dim: (i32, i32),
    failed: Option<String>,
    logged: bool,
    shadow_q: ShadowQuality,
    uploaded_tex: HashSet<u64>,
    stats: GpuFrameStats,
    /// 纹理 key 上限（防止老场景反复换贴图把显存堆满；只做诊断提示，不做淘汰）。
    tex_budget_warned: bool,
    /// previewr 复刻后端（独立 WGL 上下文；`BECF_OCEAN=1` 且场景有 Water 组件时启用）。
    ocean: Option<OceanScene>,
    ocean_dim: (i32, i32),
    /// Ocean 初始化/绘制失败原因（只记第一次，避免每帧刷屏）。
    ocean_failed: Option<String>,
    ocean_logged: bool,
    /// 已打过日志的 `(owner, surface_kind)`（render.surface 归类诊断，每组合只打一次）。
    surface_logged: HashSet<(u64, u8)>,
    /// SceneGl 通道 AO 参数是否已打过诊断日志（render.ao）。
    ao_logged: bool,
}

impl Default for GpuSceneRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuSceneRenderer {
    pub fn new() -> Self {
        Self {
            gl: None,
            dim: (0, 0),
            failed: None,
            logged: false,
            shadow_q: shadow_quality_from_env(),
            uploaded_tex: HashSet::new(),
            stats: GpuFrameStats::default(),
            tex_budget_warned: false,
            ocean: None,
            ocean_dim: (0, 0),
            ocean_failed: None,
            ocean_logged: false,
            surface_logged: HashSet::new(),
            ao_logged: false,
        }
    }

    /// previewr 复刻后端是否可用：**默认开**（场景里挂了 Sky/Water/ProceduralMesh 组件
    /// 才真正接管整帧，见 `draw_ocean` / `world_has_fx`，没挂组件的场景不受影响）；
    /// `BECF_OCEAN=0/off/false/no` 显式关闭，`1/on/true/yes` 显式开启（兼容旧口径）。
    ///
    /// 2026-12-16：之前只认 `BECF_OCEAN=1`，双击正式包起不来该 env，海岸场景会掉回
    /// 旧的 scene_gl/CPU 通道（场景里没有 Mesh → 整帧只剩天空）。正式包默认必须能直接
    /// 出海岸场景，故改为"默认开、env 显式关才关"。
    pub fn ocean_enabled_by_env() -> bool {
        ocean_env_enabled(std::env::var("BECF_OCEAN").ok().as_deref())
    }

    pub fn stats(&self) -> GpuFrameStats {
        self.stats
    }

    /// 第三轮收口：`render.shadow.quality` 能力配置（off/low/mid/high）→ 阴影贴图档位。
    ///
    /// 宿主在每帧/启动时按面板值调用（环境变量 `BECF_SHADOW_QUALITY` 存在时宿主不调，
    /// 保持既有「env 优先」语义）。未知值返回 false 并保持当前档位不变。
    pub fn set_shadow_quality_cap(&mut self, s: &str) -> bool {
        let Some(q) = ShadowQuality::parse(s) else {
            return false;
        };
        self.shadow_q = q;
        if let Some(gl) = &mut self.gl {
            let _ = gl.set_shadow_quality(q);
        }
        true
    }

    pub fn failed_reason(&self) -> Option<&str> {
        self.failed.as_deref()
    }

    /// 整条通道是否被环境变量关掉。
    pub fn enabled_by_env() -> bool {
        !env_off("BECF_SCENE_GPU")
    }

    fn ensure(&mut self, w: i32, h: i32) -> Result<(), String> {
        let (w, h) = (w.max(64), h.max(64));
        if self.gl.is_none() {
            match SceneGl::new(w, h, 4) {
                Ok(mut gl) => {
                    if let Err(e) = gl.set_shadow_quality(self.shadow_q) {
                        // 阴影建档失败不该整条通道死掉：降到 Off 并留痕。
                        eprintln!("[gpu-scene] 阴影贴图建档失败，降级 off：{e}");
                        self.shadow_q = ShadowQuality::Off;
                        let _ = gl.set_shadow_quality(ShadowQuality::Off);
                    }
                    self.dim = (w, h);
                    self.gl = Some(gl);
                }
                Err(e) => {
                    self.failed = Some(e.clone());
                    return Err(e);
                }
            }
        } else if self.dim != (w, h) {
            let gl = self.gl.as_mut().unwrap();
            gl.make_current();
            gl.resize(w, h)?;
            self.dim = (w, h);
        }
        Ok(())
    }

    /// 画一帧。返回 `false` 表示本帧没接管（调用方回退旧路径）。
    pub fn draw(
        &mut self,
        fb: &mut Framebuffer,
        world: &EntityWorld,
        cam: EditorCamera,
        vp: Rect,
        near_far: (f32, f32),
        items: &[SceneDrawItem<'_>],
        time: f32,
    ) -> bool {
        // previewr 复刻后端优先：场景里挂了 Sky/Water/ProceduralMesh 组件（且 BECF_OCEAN 未显式关）时接管整帧。
        if Self::ocean_enabled_by_env() && self.draw_ocean(fb, world, cam, vp, time) {
            return true;
        }
        if items.is_empty() {
            return false;
        }
        let (w, h) = (vp.w.round() as i32, vp.h.round() as i32);
        if w <= 8 || h <= 8 {
            return false;
        }
        let t0 = std::time::Instant::now();
        if let Err(e) = self.ensure(w, h) {
            if !self.logged {
                self.logged = true;
                eprintln!("[gpu-scene] 初始化失败，回退 CPU 路径：{e}");
            }
            return false;
        }
        let gl = self.gl.as_mut().unwrap();
        gl.make_current();

        // ── 相机：与 CPU 路径同一 eye/target/up/fov，视口宽高比 ──
        let aspect = (w as f32 / h.max(1) as f32).max(1e-4);
        let proj = Mat4::perspective(cam.fov_y.max(0.01), aspect, near_far.0, near_far.1);
        let view = Mat4::look_at(cam.eye, cam.target, cam.up);
        let view_proj = proj.mul(&view);
        let eye = [cam.eye.x, cam.eye.y, cam.eye.z];

        // ── 天空 / 灯光 ──
        let top = srgb_lin(world.sky.top);
        let horizon = srgb_lin(world.sky.horizon);
        let bottom = srgb_lin(world.sky.bottom);
        gl.set_sky(top, horizon, bottom, env_num("BECF_ENV_STRENGTH", 1.0));

        let (lights, ambient) = collect_lights(world);
        gl.set_lights(&lights, ambient);
        if let Err(e) = gl.set_shadow_quality(self.shadow_q) {
            eprintln!("[gpu-scene] set_shadow_quality 失败：{e}");
        }
        // render.ao：SceneGl 通道每帧同步开关/强度（能力位 ∩ env BECF_AO）；关时画面与旧版逐像素一致。
        let (ao_on, ao_strength) = effective_ao_cfg(
            becf_gpu::ao_cap(),
            std::env::var("BECF_AO").ok().as_deref(),
        );
        gl.set_ao(ao_on, ao_strength);
        if ao_on && !self.ao_logged {
            self.ao_logged = true;
            eprintln!(
                "[gpu-scene] 环境光遮蔽：scene_gl 通道 enabled={} strength={:.2}（render.ao.enabled/strength）",
                ao_on, ao_strength
            );
        }

        // 阴影贴图：先按光源的投射者算一次场景包围（中心/半径取绘制项 AABB 近似）。
        let (center, radius) = scene_sphere(items);
        gl.begin_frame(&view_proj, eye, horizon);

        let shadow_t0 = std::time::Instant::now();
        if self.shadow_q != ShadowQuality::Off {
            let casters: Vec<(u64, GpuMesh, Mat4, Option<Vec<[f32; 16]>>)> = items
                .iter()
                // 半透明（LOD 溶解中）的片不投实心阴影，避免溶解期出现硬边黑影。
                .filter(|it| it.cast_shadow && it.alpha >= 0.999)
                .map(|it| {
                    (
                        it.key,
                        it.mesh.clone(),
                        it.model,
                        it.bones.map(|b| b.to_vec()),
                    )
                })
                .collect();
            if !casters.is_empty() {
                if let Err(e) = gl.render_shadow_maps(&casters, center, radius) {
                    eprintln!("[gpu-scene] 阴影 pass 失败：{e}");
                }
                // 阴影 pass 会改 FBO/程序状态：重新 begin 保证主帧目标正确
                gl.begin_frame(&view_proj, eye, horizon);
            }
        }
        let shadow_ms = shadow_t0.elapsed().as_secs_f32() * 1000.0;

        // ── 不透明物体（贴图 albedo 走 u_albedo，未贴图走材质色） ──
        if std::env::var_os("BECF_GPU_SCENE_DEBUG").is_some() {
            // 诊断：相机矩阵 + 首个绘制项在 NDC 的包围（判断是否整体在裁剪体外）。
            let mut ndc = ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]);
            let mut behind = 0usize;
            let mut total = 0usize;
            for it in items {
                for p in &it.mesh.positions {
                    let w = it.model.transform_point(Vec3::new(p[0], p[1], p[2]));
                    let c = view_proj.transform_point(w);
                    let cw = view_proj.m[0][3] * w.x
                        + view_proj.m[1][3] * w.y
                        + view_proj.m[2][3] * w.z
                        + view_proj.m[3][3];
                    total += 1;
                    if cw <= 1e-4 {
                        behind += 1;
                        continue;
                    }
                    let nx = c.x / cw;
                    let ny = c.y / cw;
                    let nz = c.z / cw;
                    if nz < -1.0 || nz > 1.0 {
                        behind += 1;
                        continue;
                    }
                    ndc.0[0] = ndc.0[0].min(nx);
                    ndc.0[1] = ndc.0[1].min(ny);
                    ndc.1[0] = ndc.1[0].max(nx);
                    ndc.1[1] = ndc.1[1].max(ny);
                }
            }
            eprintln!(
                "[gpu-scene][dbg] fov_y={:.3} eye={:?} target={:?} up={:?} vp={}x{} ndc_x=({:.2},{:.2}) ndc_y=({:.2},{:.2}) outside_z={}/{}",
                cam.fov_y,
                [cam.eye.x, cam.eye.y, cam.eye.z],
                [cam.target.x, cam.target.y, cam.target.z],
                [cam.up.x, cam.up.y, cam.up.z],
                w,
                h,
                ndc.0[0],
                ndc.1[0],
                ndc.0[1],
                ndc.1[1],
                behind,
                total
            );
        }
        // render.surface：程序化表面是否生效（能力位 ∩ env BECF_SURFACE）。
        let surface_on = effective_surface_enabled(
            becf_gpu::surface_cap(),
            std::env::var("BECF_SURFACE").ok().as_deref(),
        );
        for it in items {
            // alpha≈0 的溶解片直接跳过（省 draw call，也避免 0 透明片进排序）。
            if it.alpha <= 0.001 {
                continue;
            }
            // 程序化表面归类（render.surface）：模型/卷名 → 0 无 / 1 木纹 / 2 墙面 / 3 布绒。
            let surf_kind = if surface_on {
                world
                    .entities
                    .iter()
                    .find(|e| e.id.as_u64() == it.owner)
                    .and_then(|e| e.mesh.as_ref())
                    .map(|m| crate::surfaces::surface_kind_of_mesh(&m.volume, &m.segment))
                    .unwrap_or(0)
            } else {
                0
            };
            if surf_kind > 0 && self.surface_logged.insert((it.owner, surf_kind)) {
                eprintln!(
                    "[gpu-scene] 程序化表面：owner={} kind={}（render.surface.enabled={}）",
                    it.owner,
                    crate::surfaces::surface_name(surf_kind),
                    surface_on
                );
            }
            gl.set_surface_kind(surf_kind);
            let tex_key = match it.tex {
                Some(t) => match upload_tex(&mut self.uploaded_tex, gl, t) {
                    Ok(k) => Some(k),
                    Err(e) => {
                        if !self.tex_budget_warned {
                            self.tex_budget_warned = true;
                            eprintln!("[gpu-scene] 贴图上传失败（本网格走材质色）：{e}");
                        }
                        None
                    }
                },
                None => None,
            };
            let drawn = match it.bones {
                Some(bones) if !bones.is_empty() => gl.draw_mesh_skinned_alpha(
                    it.key, it.mesh, &it.model, &it.mat, tex_key, bones,
                    it.alpha, it.sort_dist,
                ),
                _ => gl.draw_mesh_textured_alpha(
                    it.key, it.mesh, &it.model, &it.mat, tex_key, it.alpha, it.sort_dist,
                ),
            };
            if let Err(e) = drawn {
                eprintln!("[gpu-scene] 绘制失败：{e}");
                return false;
            }
        }

        // ── 水面 / 焦散 ──
        let wcfg = water_config(world, time);
        gl.set_water(wcfg);
        let mut water_ms = 0.0f32;
        let mut reflect_ms = 0.0f32;
        let mut water_drawn = false;
        if wcfg.enabled {
            let receivers = caustic_receiver_keys(world, items);
            gl.set_caustic_receivers(&receivers);
            let wt0 = std::time::Instant::now();
            match gl.draw_water() {
                Ok(()) => {
                    water_drawn = true;
                    water_ms = wt0.elapsed().as_secs_f32() * 1000.0;
                }
                Err(e) => eprintln!("[gpu-scene] 水面 pass 失败：{e}"),
            }
            let st = gl.stats().clone();
            reflect_ms = st.reflect_ms;
            if st.water_ms > 0.0 {
                water_ms = st.water_ms;
            }
        }

        // ── 出图 → blit 回引擎帧缓冲视口矩形 ──
        let px = match gl.end_frame() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[gpu-scene] end_frame 失败：{e}");
                return false;
            }
        };
        let st = gl.stats().clone();
        fb.blit(Rect::new(vp.x, vp.y, vp.w, vp.h), &px, w as usize, h as usize);

        self.stats = GpuFrameStats {
            active: true,
            tris: st.tris,
            draw_calls: st.draw_calls,
            water: water_drawn,
            water_tris: st.water_tris,
            reflect_tris: st.reflect_tris,
            shadow_maps: st.shadow_maps,
            shadow_tris: st.shadow_tris,
            shadow_ms: if st.shadow_ms > 0.0 { st.shadow_ms } else { shadow_ms },
            reflect_ms,
            water_ms,
            total_ms: t0.elapsed().as_secs_f32() * 1000.0,
            ocean: false,
            ocean_shadow_ms: 0.0,
            ocean_water_ms: 0.0,
            ocean_ms: 0.0,
            ocean_draws: 0,
            passes: if self.shadow_q == ShadowQuality::Off { 1 } else { 2 },
        };
        if !self.logged {
            self.logged = true;
            eprintln!(
                "[gpu-scene] 首帧：items={} tris={} shadow_maps={} water={} dim={}x{} msaa={} gl={}",
                items.len(),
                st.tris,
                st.shadow_maps,
                water_drawn,
                w,
                h,
                st.msaa,
                gl.gl_version()
            );
        }
        true
    }

    /// previewr 复刻后端：把场景里的 Sky / Water / Light / ProceduralMesh 组件翻译成
    /// `OceanParams`，在自己的 WGL 上下文里画一帧，再 blit 回引擎视口。
    ///
    /// 返回 `false` 表示本帧没接管（没挂 Sky/Water/ProceduralMesh 组件 / `BECF_OCEAN=0` 显式关 / 初始化失败），
    /// 调用方继续走 `scene_gl` 通道，编辑器不会因为后端挂了而黑屏。
    fn draw_ocean(
        &mut self,
        fb: &mut Framebuffer,
        world: &EntityWorld,
        cam: EditorCamera,
        vp: Rect,
        time: f32,
    ) -> bool {
        let (w, h) = (vp.w.round() as i32, vp.h.round() as i32);
        if w <= 8 || h <= 8 {
            return false;
        }
        // 场景里只要挂了 Water / Sky 组件就归这个后端管（**挂载**决定谁接管，
        // `enabled=false` 只关掉对应 pass —— 这样 Inspector 上关 Water 是"水面消失、
        // 沙滩/天空还在"，而不是整帧换后端）。
        let has_fx = world.entities.iter().filter(|e| e.active).any(|e| {
            !e.waters.is_empty() || !e.skies.is_empty() || !e.procedural_meshes.is_empty()
        });
        if !has_fx {
            return false;
        }
        let t0 = std::time::Instant::now();
        if self.ocean.is_none() {
            match OceanScene::new(w, h, 4) {
                Ok(s) => {
                    self.ocean_dim = (w, h);
                    self.ocean = Some(s);
                }
                Err(e) => {
                    if !self.ocean_logged {
                        self.ocean_logged = true;
                        eprintln!("[gpu-scene] Ocean 后端初始化失败，回退 scene_gl：{e}");
                    }
                    self.ocean_failed = Some(e);
                    return false;
                }
            }
        } else if self.ocean_dim != (w, h) {
            let s = self.ocean.as_mut().unwrap();
            s.make_current();
            if let Err(e) = s.resize(w, h) {
                if !self.ocean_logged {
                    self.ocean_logged = true;
                    eprintln!("[gpu-scene] Ocean resize 失败，回退 scene_gl：{e}");
                }
                self.ocean_failed = Some(e);
                return false;
            }
            self.ocean_dim = (w, h);
        }
        let params = ocean_params(world, cam, time);
        let s = self.ocean.as_mut().unwrap();
        s.make_current();
        let px = match s.draw(&params) {
            Ok(v) => v,
            Err(e) => {
                if !self.ocean_logged {
                    self.ocean_logged = true;
                    eprintln!("[gpu-scene] Ocean 绘制失败，回退 scene_gl：{e}");
                }
                self.ocean_failed = Some(e);
                return false;
            }
        };
        let st = s.stats();
        fb.blit(Rect::new(vp.x, vp.y, vp.w, vp.h), &px, w as usize, h as usize);
        self.stats = GpuFrameStats {
            active: true,
            ocean: true,
            tris: st.tris,
            draw_calls: st.draw_calls,
            water: params.water_active(),
            water_tris: st.tris.saturating_sub(st.shadow_tris),
            reflect_tris: 0,
            shadow_maps: if params.shadow_active() { 1 } else { 0 },
            shadow_tris: st.shadow_tris,
            shadow_ms: st.shadow_ms,
            reflect_ms: 0.0,
            water_ms: st.water_ms,
            total_ms: t0.elapsed().as_secs_f32() * 1000.0,
            ocean_shadow_ms: st.shadow_ms,
            ocean_water_ms: st.water_ms,
            ocean_ms: st.ms,
            ocean_draws: st.draw_calls,
            // 阴影 pass + 主帧 pass（天空/沙地/岩石/棕榈/水面都记在同一次主帧里）。
            passes: if params.shadow_active() { 2 } else { 1 },
        };
        if !self.ocean_logged {
            self.ocean_logged = true;
            eprintln!(
                "[gpu-scene] Ocean 后端接管：tris={} shadow_tris={} draws={} msaa={} dim={}x{} gl={}",
                st.tris,
                st.shadow_tris,
                st.draw_calls,
                st.msaa,
                w,
                h,
                s.gl_version()
            );
        }
        true
    }
}

/// `BECF_OCEAN` 取值 → 是否启用 ocean 后端：`None`（未设）默认开；只有显式
/// `0/off/false/no` 才关。抽成纯函数便于单测（不碰进程环境变量）。
fn ocean_env_enabled(v: Option<&str>) -> bool {
    !matches!(
        v.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("0") | Some("off") | Some("false") | Some("no")
    )
}

/// 场景是否挂了 Sky / Water / ProceduralMesh（渲染后端的"组件化入口"）。
///
/// 与 `draw_ocean` 里的判定同一口径，抽出来给 `editor_render::try_gpu_scene` 用：
/// 只有组件时实体列表里没有 Mesh，不能因此判"没东西要画"。
pub fn world_has_fx(world: &EntityWorld) -> bool {
    world.entities.iter().filter(|e| e.active).any(|e| {
        !e.waters.is_empty() || !e.skies.is_empty() || !e.procedural_meshes.is_empty()
    })
}

/// 组件 → 参数翻译的旁证（`BECF_GPU_SCENE_DEBUG=1` 时每帧一行）。
///
/// 存在的理由：`[frame]` 只报耗时/三角数，"Inspector 改了值但画面没变"这种事
/// 必须能一眼看出是**参数没传下去**还是**着色器没吃**，否则只能盲猜。
fn debug_ocean_params(p: &OceanParams, tag: &str) {
    eprintln!(
        "[ocean-params:{tag}] t={:.3} eye=({:.2},{:.2},{:.2}) tgt=({:.2},{:.2},{:.2}) fov={:.1} sun.dir=({:.3},{:.3},{:.3}) int={:.2} cast_shadow={} shadow.enabled={} size={} pcf={} bias={:.4}/{:.4} water.enabled={} wave_count={} foam={:.2} reflect={} caustic={} level={:.2}",
        p.time,
        p.cam_eye[0],
        p.cam_eye[1],
        p.cam_eye[2],
        p.cam_target[0],
        p.cam_target[1],
        p.cam_target[2],
        p.fov_y.to_degrees(),
        p.sun.dir[0],
        p.sun.dir[1],
        p.sun.dir[2],
        p.sun.intensity,
        p.sun.cast_shadow,
        p.shadow.enabled,
        p.shadow.size,
        p.shadow.pcf_radius,
        p.shadow.depth_bias,
        p.shadow.slope_bias,
        p.water.enabled,
        p.water.wave_count,
        p.water.foam,
        p.water.reflect,
        p.caustic.enabled,
        p.water.level
    );
    eprintln!(
        "[ocean-ao] enabled={} strength={:.2}（render.ao.enabled/strength → OceanParams::ao）",
        p.ao.enabled, p.ao.strength
    );
}

/// 程序化表面是否生效：`BECF_SURFACE` 环境变量 > 能力位 `render.surface.enabled`。
/// env `0/off/false/no` → 关；`1/on/true/yes` → 开；其它/未设 → 能力位。
fn effective_surface_enabled(cap: bool, env: Option<&str>) -> bool {
    match env.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "off" | "false" | "no") => false,
        Some("1" | "on" | "true" | "yes") => true,
        _ => cap,
    }
}

/// 生效的 AO 配置 `(enabled, strength)`：`BECF_AO` 环境变量 > 能力面板/配置 > 默认。
///
/// * env 为 `0/off/false/no` → 关；为 `0..=1` 的数字 → 开且用该强度（0 视为关）；
/// * 其它/未设 → 用面板值 `cap`（`becf_gpu::ao_cap()`，默认 `(true, 1.0)`）。
/// 纯函数便于单测（不碰进程环境变量）。
fn effective_ao_cfg(cap: (bool, f32), env: Option<&str>) -> (bool, f32) {
    let clamp = |s: f32| if s.is_nan() { 0.0 } else { s.clamp(0.0, 1.0) };
    if let Some(raw) = env {
        let v = raw.trim();
        let low = v.to_ascii_lowercase();
        if matches!(low.as_str(), "0" | "off" | "false" | "no") {
            return (false, clamp(cap.1));
        }
        if let Ok(n) = v.parse::<f32>() {
            let s = clamp(n);
            return (s > 0.0, s);
        }
    }
    (cap.0, clamp(cap.1))
}

/// 场景组件 → `OceanParams`（这是"组件驱动渲染"的唯一翻译层）。
/// 口径：
/// * `Sky` 组件 → 三段渐变 + 太阳盘/日晕（缺省用 previewr 原值）；
/// * 方向光 → `SunParams`（`OceanParams.sun.dir` 是**指向太阳**的方向，与 `travel_dir` 相反）；
/// * `Water` 组件 → 波组数/颜色/泡沫/焦散/轨道相机参数；
/// * 环境变量只做诊断覆盖（`BECF_OCEAN_TIME` 固定 t、`BECF_OCEAN_SSAA`、`BECF_OCEAN_ORBIT`）。
fn ocean_params(world: &EntityWorld, cam: EditorCamera, time: f32) -> OceanParams {
    let mut p = OceanParams::default();
    p.time = env_num("BECF_OCEAN_TIME", time);
    // ── 环境光遮蔽（render.ao.enabled / render.ao.strength；env BECF_AO 诊断覆盖）──
    let (ao_on, ao_strength) =
        effective_ao_cfg(becf_gpu::ao_cap(), std::env::var("BECF_AO").ok().as_deref());
    p.ao.enabled = ao_on;
    p.ao.strength = ao_strength;

    // ── Sky 组件 ──
    if let Some(sky) = world
        .entities
        .iter()
        .filter(|e| e.active)
        .flat_map(|e| e.skies.iter())
        .find(|s| s.enabled)
    {
        p.sky = SkyParams {
            enabled: true,
            top: sky.top,
            horizon: sky.horizon,
            haze: sky.haze,
            sun_disc: sky.sun_disc,
            sun_glow: sky.sun_glow,
            intensity: sky.intensity,
        };
    }

    // ── 第一盏启用的平行光 → 太阳 ──
    for e in &world.entities {
        if !e.active {
            continue;
        }
        let yaw = world.world_transform(e.id).map(|t| t.1).unwrap_or(0.0);
        if let Some(l) = e
            .lights
            .iter()
            .find(|l| l.enabled && l.kind == LightKind::Directional)
        {
            let d = l.travel_dir(yaw);
            p.sun = SunParams {
                // travel_dir = 光传播方向；渲染侧要的是"指向太阳"。
                dir: [-d[0], -d[1], -d[2]],
                color: srgb_lin(l.color),
                intensity: l.intensity.max(0.0),
                cast_shadow: l.cast_shadow && l.shadow_size > 0,
            };
            p.shadow = ShadowParams {
                enabled: p.sun.cast_shadow,
                size: l.shadow_size.max(0) as u32,
                pcf_radius: l.shadow_pcf.max(1),
                depth_bias: l.depth_bias,
                slope_bias: l.slope_bias,
            };
            break;
        }
    }

    // ── Water 组件（第一个挂载的，不看 enabled：enabled 只关水面 pass） ──
    if let Some(w) = world
        .entities
        .iter()
        .filter(|e| e.active)
        .flat_map(|e| e.waters.iter())
        .next()
    {
        p.water = WaterParams {
            enabled: w.enabled,
            level: w.level,
            deep: w.deep,
            shallow: w.shallow,
            clarity: w.clarity,
            foam: w.foam,
            reflect: w.reflect,
            roughness: w.roughness,
            waves: becf_gpu::scene_ocean::WaveParam::default_waves(),
            wave_count: w.wave_count.clamp(1, 5),
        };
        p.caustic = CausticParams {
            enabled: w.enabled && w.caustic > 0.0,
            intensity: w.caustic,
            scale: w.caustic_scale,
            speed: w.caustic_speed,
        };
        // 水面关掉时，泡沫/反射/焦散一起关（同一组件决定，不做"半关"）。
        p.toggles.water = w.enabled;
        p.toggles.foam = w.enabled && w.foam > 0.0;
        p.toggles.sky_reflect = w.enabled && w.reflect;
        p.toggles.caustics = p.caustic.enabled;
        p.toggles.shadow = p.shadow.enabled;
        if env_num("BECF_OCEAN_ORBIT", 0.0) > 0.5 {
            // 轨道相机：由 Water 组件的 orbit_* 字段生成 eye（拖拽/滚轮在编辑器侧改这三个字段）。
            let dist = w.orbit_distance.max(1.0);
            let (sy, cy) = w.orbit_yaw.sin_cos();
            let (sp, cp) = w.orbit_pitch.sin_cos();
            let target = [0.0, 2.0, -12.0];
            p.cam_eye = [
                target[0] + dist * cp * sy,
                target[1] + dist * sp,
                target[2] + dist * cp * cy,
            ];
            p.cam_target = target;
            p.fov_y = 55.0f32.to_radians();
            debug_ocean_params(&p, "orbit");
            return p;
        }
    }

    // ── 程序化网格：**所有** ProceduralMesh 组件 → proc_groups（按 preset 分组，两族可同屏） ──
    // 之前只转发第一个组件、且 OceanScene 内部只有一组参数，导致"7 礁石 + 1 棕榈"的原画面
    // 退化成 1 块礁石。现在一个实体一个组，组件数就是实例数来源；场景里没有 ProceduralMesh
    // 组件时 `proc_groups` 留空，后端回退到 previewr 原始布局（7 礁石 + 1 棕榈）。
    p.proc_groups = world
        .entities
        .iter()
        .filter(|e| e.active)
        .flat_map(|e| e.procedural_meshes.iter())
        .map(|pm| ProcGroup {
            preset: pm.preset,
            subdiv: pm.subdiv,
            deform: pm.deform,
            seed: pm.seed,
            count: pm.count,
            scale: pm.scale,
        })
        .collect();

    // ── 相机：默认跟随编辑器相机（拖拽/滚轮即所见即所得） ──
    p.cam_eye = [cam.eye.x, cam.eye.y, cam.eye.z];
    p.cam_target = [cam.target.x, cam.target.y, cam.target.z];
    p.fov_y = cam.fov_y;
    // ── 地形：第一组 Terrain 组件 → TerrainParams（与 previewr 解析地形同口径） ──
    // 字段对应：height_scale→amp（高度幅度）、noise_scale→freq（噪声频率 1/米，越大越密）、
    // segments→subdivisions（网格每边分段数）。没有 Terrain 组件时保留 previewr 默认地形，
    // 这样"只有 Sky/Water 的空场景"仍然出同一片沙滩。
    p.terrain = world
        .entities
        .iter()
        .filter(|e| e.active)
        .flat_map(|e| e.terrains.iter())
        .next()
        .map(|t| TerrainParams {
            enabled: t.enabled,
            amp: t.height_scale,
            freq: t.noise_scale,
            subdivisions: t.segments,
            // 沙地 albedo 仍取 previewr 原色（Terrain 组件没有颜色字段，别在这里凭空造一个）
            ..TerrainParams::default()
        })
        .unwrap_or_default();
    if std::env::var_os("BECF_GPU_SCENE_DEBUG").is_some() {
        debug_ocean_params(&p, "game-cam");
    }
    p
}

/// 贴图上传（同 key 只传一次；key 用 `Texture.id`）。
fn upload_tex(
    uploaded: &mut HashSet<u64>,
    gl: &mut SceneGl,
    tex: &Texture,
) -> Result<u64, String> {
    let key = tex.id;
    if uploaded.contains(&key) {
        return Ok(key);
    }
    let img = TexImage {
        width: tex.width,
        height: tex.height,
        rgba: tex.rgba.clone(),
    };
    gl.upload_albedo(key, &img)?;
    uploaded.insert(key);
    Ok(key)
}

/// 实体世界 → GPU 灯数组 + 环境色。
fn collect_lights(world: &EntityWorld) -> (Vec<GpuLight>, [f32; 3]) {
    let mut out = Vec::new();
    for e in &world.entities {
        if !e.active || e.lights.is_empty() {
            continue;
        }
        let yaw = world.world_transform(e.id).map(|t| t.1).unwrap_or(0.0);
        let pos = world
            .world_transform(e.id)
            .map(|t| t.0)
            .unwrap_or([0.0, 0.0, 0.0]);
        for l in &e.lights {
            if !l.enabled {
                continue;
            }
            let kind = match l.kind {
                LightKind::Directional => 0u32,
                LightKind::Point => 1,
                LightKind::Spot => 2,
                LightKind::Ambient => continue,
            };
            out.push(GpuLight {
                kind,
                pos,
                dir: l.travel_dir(yaw),
                color: srgb_lin(l.color),
                intensity: l.intensity.max(0.0),
                range: l.range,
                cone_deg: l.cone_angle,
                cast_shadow: l.cast_shadow,
            });
        }
    }
    if out.is_empty() {
        // 没有灯的 3D 场景：给一盏隐性太阳，避免全黑（与旧 CPU 路径固定光同向）。
        out.push(GpuLight {
            kind: 0,
            pos: [0.0, 20.0, 0.0],
            dir: [-0.408, -0.816, 0.408],
            color: [1.0, 1.0, 1.0],
            intensity: 1.0,
            range: 0.0,
            cone_deg: 30.0,
            cast_shadow: false,
        });
    }
    (out, [0.11, 0.12, 0.145])
}

/// 水面参数：`Water` / `水面` 实体的 y 作水面高度，scale.xz × 10 作半边长。
fn water_config(world: &EntityWorld, time: f32) -> WaterConfig {
    let mut cfg = WaterConfig::default();
    cfg.time = env_num("BECF_WATER_TIME", time);
    cfg.wave_speed = env_num("BECF_WATER_SPEED", 1.0);
    cfg.wave_strength = env_num("BECF_WATER_WAVE", 1.0);
    cfg.absorption = env_num("BECF_WATER_ABSORB", 0.45);
    cfg.reflect = env_num("BECF_WATER_REFLECT", 1.0).clamp(0.0, 1.0);
    cfg.caustic = env_num("BECF_WATER_CAUSTIC", 1.0).clamp(0.0, 4.0);
    let Some(e) = world.entities.iter().find(|e| {
        e.active && (e.name.eq_ignore_ascii_case("water") || e.name.contains("水面"))
    }) else {
        return cfg;
    };
    let Some((pos, _yaw, scale)) = world.world_transform(e.id) else {
        return cfg;
    };
    cfg.enabled = !env_off("BECF_WATER");
    cfg.plane_y = pos[1];
    cfg.half_x = (10.0 * scale[0]).abs().max(1.0);
    cfg.half_z = (10.0 * scale[2]).abs().max(1.0);
    cfg
}

/// 焦散接收者：名称含 `caustic`/`floor`/`河床`/`池底`/`水下` 的网格实体。
fn caustic_receiver_keys(world: &EntityWorld, items: &[SceneDrawItem<'_>]) -> Vec<u64> {
    let mut names: Vec<u64> = Vec::new();
    for e in &world.entities {
        if !e.active || e.mesh.is_none() {
            continue;
        }
        let n = e.name.to_ascii_lowercase();
        if n.contains("caustic")
            || n.contains("floor")
            || n.contains("seabed")
            || e.name.contains("河床")
            || e.name.contains("池底")
            || e.name.contains("水下")
        {
            names.push(e.id.as_u64());
        }
    }
    // key 由引擎侧按「模型 volume|segment|part」编码，owner = 实体 id；
    // 这里只取 items 中命中实体的那些 key。
    items
        .iter()
        .filter(|it| names.contains(&it.owner))
        .map(|it| it.key)
        .collect()
}

/// 绘制项包围球（阴影正交投影用；宁大勿小）。
fn scene_sphere(items: &[SceneDrawItem<'_>]) -> ([f32; 3], f32) {
    let mut mn = [f32::INFINITY; 3];
    let mut mx = [f32::NEG_INFINITY; 3];
    for it in items {
        for p in &it.mesh.positions {
            let w = it.model.transform_point(Vec3::new(p[0], p[1], p[2]));
            mn[0] = mn[0].min(w.x);
            mn[1] = mn[1].min(w.y);
            mn[2] = mn[2].min(w.z);
            mx[0] = mx[0].max(w.x);
            mx[1] = mx[1].max(w.y);
            mx[2] = mx[2].max(w.z);
        }
    }
    if !mn[0].is_finite() {
        return ([0.0, 1.0, 0.0], 16.0);
    }
    let c = [
        (mn[0] + mx[0]) * 0.5,
        (mn[1] + mx[1]) * 0.5,
        (mn[2] + mx[2]) * 0.5,
    ];
    let mut r = 0.0f32;
    for it in items {
        for p in &it.mesh.positions {
            let w = it.model.transform_point(Vec3::new(p[0], p[1], p[2]));
            let d = ((w.x - c[0]).powi(2) + (w.y - c[1]).powi(2) + (w.z - c[2]).powi(2)).sqrt();
            r = r.max(d);
        }
    }
    (c, r.max(4.0))
}

fn shadow_quality_from_env() -> ShadowQuality {
    match std::env::var("BECF_SHADOW_QUALITY") {
        Ok(v) => ShadowQuality::parse(&v).unwrap_or(ShadowQuality::Mid),
        Err(_) => ShadowQuality::Mid,
    }
}

fn env_off(key: &str) -> bool {
    match std::env::var(key) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            v == "0" || v == "off" || v == "false" || v == "no"
        }
        Err(_) => false,
    }
}

fn env_num(key: &str, def: f32) -> f32 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(def)
}

/// sRGB 0x00RRGGBB → 线性 (着色管线内部是线性，`end_frame` 再编码回 sRGB)。
fn srgb_lin(c: u32) -> [f32; 3] {
    let (r, g, b) = color::channels(c);
    let f = |v: u8| {
        let s = v as f32 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    [f(r), f(g), f(b)]
}

/// 材质色（0x00RRGGBB，MTL `Kd` 已按 sRGB 编码）→ `GpuMaterial`。
pub fn material_of(rgb: u32, roughness: f32, metallic: f32) -> GpuMaterial {
    let a = srgb_lin(rgb);
    GpuMaterial {
        albedo: a,
        roughness,
        metallic,
        emissive: [0.0, 0.0, 0.0],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocean_env_default_on_and_explicit_off() {
        // 未设 = 默认开（正式包双击可出海岸场景）；显式 0/off/false/no = 关；1/on/true/yes = 开。
        assert!(ocean_env_enabled(None));
        for v in ["0", "off", "OFF", "false", "no", " off "] {
            assert!(!ocean_env_enabled(Some(v)), "BECF_OCEAN={v:?} 应视为关");
        }
        for v in ["1", "on", "true", "yes"] {
            assert!(ocean_env_enabled(Some(v)), "BECF_OCEAN={v:?} 应视为开");
        }
    }

    #[test]
    fn srgb_to_linear_endpoints() {
        assert_eq!(srgb_lin(0x000000), [0.0, 0.0, 0.0]);
        let w = srgb_lin(0xFFFFFF);
        assert!((w[0] - 1.0).abs() < 1e-5);
        let mid = srgb_lin(0x808080);
        assert!(mid[0] > 0.20 && mid[0] < 0.24, "0x80 → 线性约 0.216，收到 {}", mid[0]);
    }

    #[test]
    fn env_off_parses_common_off_words() {
        std::env::set_var("BECF_SCENE_GPU", "0");
        assert!(env_off("BECF_SCENE_GPU"));
        std::env::set_var("BECF_SCENE_GPU", "1");
        assert!(!env_off("BECF_SCENE_GPU"));
        std::env::remove_var("BECF_SCENE_GPU");
    }

    #[test]
    fn surface_cfg_env_overrides_cap() {
        assert!(effective_surface_enabled(true, None));
        assert!(!effective_surface_enabled(false, None));
        for v in ["0", "off", "FALSE", " no "] {
            assert!(!effective_surface_enabled(true, Some(v)), "BECF_SURFACE={v:?} 应关");
        }
        for v in ["1", "on", "TRUE", "yes"] {
            assert!(effective_surface_enabled(false, Some(v)), "BECF_SURFACE={v:?} 应开");
        }
        // 未知文本 → 回落能力位。
        assert!(!effective_surface_enabled(false, Some("bogus")));
        assert!(effective_surface_enabled(true, Some("bogus")));
    }

    #[test]
    fn ao_cfg_env_overrides_cap_and_clamps() {
        // 未设 env → 面板/默认值原样透传（默认开、强度 1.0）。
        assert_eq!(effective_ao_cfg((true, 1.0), None), (true, 1.0));
        assert_eq!(effective_ao_cfg((false, 0.4), None), (false, 0.4));
        // env 关断词 → 关（强度保留但被 enabled=false 门控）。
        for v in ["0", "off", "OFF", "false", "no", " off "] {
            assert!(!effective_ao_cfg((true, 1.0), Some(v)).0, "BECF_AO={v:?} 应视为关");
        }
        // env 数值 → 开 + 该强度（钳到 [0,1]；0 = 关）。
        assert_eq!(effective_ao_cfg((false, 0.5), Some("0.6")), (true, 0.6));
        assert_eq!(effective_ao_cfg((true, 1.0), Some("2.5")), (true, 1.0));
        assert_eq!(effective_ao_cfg((true, 1.0), Some("0.0")), (false, 0.0));
        assert_eq!(effective_ao_cfg((false, 0.3), Some("1")), (true, 1.0));
        // 未知文本 → 回落面板值。
        assert_eq!(effective_ao_cfg((false, 0.3), Some("maybe")), (false, 0.3));
    }

    #[test]
    fn material_albedo_is_linear() {
        let m = material_of(0x808080, 0.75, 0.0);
        assert!(m.albedo[0] < 0.25, "线性化后不能还是 0.5");
        assert!((m.roughness - 0.75).abs() < 1e-6);
    }
}