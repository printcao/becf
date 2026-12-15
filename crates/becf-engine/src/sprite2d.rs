//! 2D 精灵渲染与逐帧动画。
//!
//! 口径（`docs/2d/2D-组件字段与无头op契约.md`）：
//! * 精灵是**真纹理四边形**：经 `Framebuffer::tri_world_uv_vc` 提交，GPU 后端
//!   （GL/VK）做采样与 alpha 混合；GPU 缺失且禁止 CPU 回退时按既有守卫跳过并报错，
//!   不回退 CPU 像素循环、也不用纯色矩形冒充。
//! * 四边形始终与相机像平面平行（billboard）：编辑器透视角、游戏正交角都能看到正视图。
//! * 排序 = 画序：按 (`sorting_layer` 秩, `order`, -y, 实体 id) 从后往前画，深度不写，
//!   因此半透明边缘不会互相挡住。
//! * 动画只推进 `frame` / 换 `texture`（多文件序列），不改其它组件。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use becf_core::framebuffer::Framebuffer;
use becf_core::math::{Mat4, Vec3};
use becf_core::texture::Texture;

use crate::entity::{
    EntityWorld, SpriteAnimComp, SpriteComp, SpriteMaskComp, SpriteMaskMode, TilemapComp,
};
use crate::tilemap2d;

/// 相机基（billboard 用）：右、上、视线方向（指向目标）。
#[derive(Clone, Copy, Debug)]
pub struct CameraBasis {
    pub right: Vec3,
    pub up: Vec3,
    /// 从眼睛指向目标（单位向量）。
    pub forward: Vec3,
}

impl CameraBasis {
    /// 由 look-at 三元组推导；`up` 与视线平行时退化为世界 Y。
    pub fn look_at(eye: Vec3, target: Vec3, up: Vec3) -> Self {
        let f = {
            let d = target - eye;
            let l = d.len();
            if l < 1e-6 {
                Vec3::new(0.0, 0.0, -1.0)
            } else {
                d * (1.0 / l)
            }
        };
        let mut r = f.cross(up);
        if r.len() < 1e-6 {
            r = f.cross(Vec3::new(0.0, 1.0, 0.0));
            if r.len() < 1e-6 {
                r = Vec3::new(1.0, 0.0, 0.0);
            }
        }
        let r = r.normalized();
        let u = r.cross(f).normalized();
        Self {
            right: r,
            up: u,
            forward: f,
        }
    }

    /// 2D 正视：右 +X、上 +Y、看 -Z。
    pub fn front() -> Self {
        Self {
            right: Vec3::new(1.0, 0.0, 0.0),
            up: Vec3::new(0.0, 1.0, 0.0),
            forward: Vec3::new(0.0, 0.0, -1.0),
        }
    }
}

/// 一帧的精灵统计（日志/验收用）。
#[derive(Clone, Debug, Default)]
pub struct SpriteStats {
    /// 实际提交的四边形数。
    pub quads: usize,
    /// 跳过的实体（无纹理/组件禁用/纹理加载失败）。
    pub skipped: usize,
    /// 缺纹理的实体名（去重后最多 8 个，日志用）。
    pub missing: Vec<String>,
    /// 每帧纹理加载失败数。
    pub load_errors: usize,
    /// 本帧带启用 SpriteMask 的精灵实体数（几何裁剪已生效）。
    pub masked_entities: usize,
    /// 硬失败（无 GPU 后端等）：非空表示本帧**一个精灵都没画**，且不允许 CPU 兜底。
    pub fatal: Option<String>,
    /// 本帧提交的粒子四边形数（只统计粒子，不含精灵/瓦片）。
    pub particles: usize,
}

impl SpriteStats {
    pub fn log_line(&self) -> String {
        format!(
            "[sprite] quads={} skipped={} load_errors={} particles={}{}{}{}",
            self.quads,
            self.skipped,
            self.load_errors,
            self.particles,
            if self.missing.is_empty() {
                String::new()
            } else {
                format!(" missing={}", self.missing.join(","))
            },
            if self.masked_entities > 0 {
                format!(" masked={}", self.masked_entities)
            } else {
                String::new()
            },
            match &self.fatal {
                Some(f) => format!(" fatal={f}"),
                None => String::new(),
            }
        )
    }
}

/// 一个精灵四边形的纯几何方案：顶点（世界空间）、归一化 UV、乘色。
///
/// 与后端无关，便于单测锁定「图集 UV / 轴心 / 翻转 / 排序输入」；
/// 真正落像素只允许走 GPU（见 [`SpriteRenderer2D::draw`]）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpriteQuad {
    /// 左下、右下、右上、左上。
    pub corners: [[f32; 3]; 4],
    /// 与 `corners` 同序的归一化 UV。
    pub uv: [[f32; 2]; 4],
    /// 0xAARRGGBB。
    pub tint: u32,
}

impl SpriteQuad {
    /// 日志用的顶点摘要（避免每帧格式化 12 个浮点）。
    pub fn corners_summary(&self) -> String {
        let c = &self.corners[0];
        format!("{:.3},{:.3},{:.3}", c[0], c[1], c[2])
    }
}

/// 统一排序/提交的 2D 绘制条目：单个精灵（可能展开成 1/9 个四边形）或瓦片地图
/// （展开成 N 个格子四边形）。排序键都来自各自的 `sorting_layer/order`。
///
/// `Tilemap` 携带该地图在实体 `tilemaps` 中的下标：同一实体的多个 Tilemap
/// 排序键（层/order/y/id）完全相同时，按下标稳定决胜。
#[derive(Clone, Debug)]
pub enum DrawEntry {
    Sprite(SpriteComp),
    Tilemap(TilemapComp, usize),
}

/// 把一个四边形方案以两个三角形提交给 GPU（深度写关闭、alpha 混合）。
fn submit_quad(fb: &mut Framebuffer, mvp: &Mat4, tex: &Texture, q: &SpriteQuad) {
    let [a, b, c, d] = q.corners.map(|p| Vec3::new(p[0], p[1], p[2]));
    let [[ua, va], [ub, vb], [uc, vc], [ud, vd]] = q.uv;
    fb.tri_world_uv_vc(
        mvp, a, b, c, ua, va, ub, vb, uc, vc, tex, q.tint, q.tint, q.tint, false,
    );
    fb.tri_world_uv_vc(
        mvp, a, c, d, ua, va, uc, vc, ud, vd, tex, q.tint, q.tint, q.tint, false,
    );
}

/// 单个实体的动画运行态（不落盘）。
#[derive(Clone, Debug)]
struct AnimState {
    /// 已播放时间（秒，不受 fps 影响）。
    time: f32,
    /// 当前在帧序列中的下标。
    index: usize,
    /// once 模式已播完。
    finished: bool,
    /// 上一帧的图集帧号（帧事件去重用）。
    last_frame: i32,
}

/// 时间 → 帧序列下标（`loop` 取模，单次钳到末帧）。
fn frame_index_at(time: f32, fps: f32, total: usize, looped: bool) -> usize {
    if total == 0 || fps <= 0.0 {
        return 0;
    }
    let raw = (time.max(0.0) * fps).floor() as usize;
    if looped {
        raw % total
    } else {
        raw.min(total - 1)
    }
}

/// 每帧推进所有实体的粒子系统（CPU 模拟）。
///
/// 与精灵动画共用 [`SpriteRenderer2D::step`] 这一个入口，所以编辑器 Play、
/// 内嵌 Game 视图、打包运行时三条路径都会自动推进粒子；`main.play_on_awake`
/// 的发射器在首次 tick 时自动 start（等价 Godot 的 `emitting = true`）。
///
/// 发射器原点取实体当前 Transform 位置（世界单位），`space=local` 时由
/// [`crate::particles::ParticleRuntime::draw_list`] 把原点加回去。
pub fn step_particles(world: &mut EntityWorld, dt: f32) -> usize {
    if !(dt > 0.0) {
        return 0;
    }
    let mut moved = 0usize;
    for e in world.entities.iter_mut() {
        if !e.active || e.particles.is_empty() {
            continue;
        }
        let origin = [
            e.transform.pos[0],
            e.transform.pos[1],
            e.transform.pos[2],
        ];
        for p in e.particles.iter_mut() {
            if p.sys.main.play_on_awake
                && !p.rt.playing
                && p.rt.time == 0.0
                && p.rt.alive.is_empty()
            {
                p.rt.start();
            }
            if p.rt.playing || !p.rt.alive.is_empty() {
                let st = p.rt.update(&p.sys, origin, dt);
                moved += st.alive;
            }
        }
    }
    moved
}

/// 粒子 billboard 四边形：以 `pos` 为中心、`size` 为边长、绕视线轴旋转 `rot` 弧度。
///
/// 与精灵同一套 `CameraBasis`（右/上），所以正交 2D 视角下就是一个正对相机的方形。
pub fn particle_quad(
    pos: [f32; 3],
    size: f32,
    rot: f32,
    basis: &CameraBasis,
    tint: u32,
) -> SpriteQuad {
    let half = (size * 0.5).max(1e-4);
    let (s, c) = rot.sin_cos();
    // 局部 +X 方向 = 右*cos + 上*sin；局部 +Y 方向 = 上*cos - 右*sin。
    let ex = Vec3::new(
        basis.right.x * c + basis.up.x * s,
        basis.right.y * c + basis.up.y * s,
        basis.right.z * c + basis.up.z * s,
    ) * half;
    let ey = Vec3::new(
        basis.up.x * c - basis.right.x * s,
        basis.up.y * c - basis.right.y * s,
        basis.up.z * c - basis.right.z * s,
    ) * half;
    // 与精灵同一个深度偏置：2D 的 z=0 会被「深度初值 0 + GREATER」整块判掉，
    // 精灵靠 `bias` 朝相机挪 0.01 才过；粒子若不加这一下就一个像素都不出
    // （2026-12-14 实测：quads 计数在涨、画面全空）。
    let p = Vec3::new(pos[0], pos[1], pos[2]) + basis.forward * -0.01;
    let bl = p - ex - ey;
    let br = p + ex - ey;
    let tr = p + ex + ey;
    let tl = p - ex + ey;
    SpriteQuad {
        corners: [
            [bl.x, bl.y, bl.z],
            [br.x, br.y, br.z],
            [tr.x, tr.y, tr.z],
            [tl.x, tl.y, tl.z],
        ],
        uv: [[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]],
        tint,
    }
}

/// 归一化颜色 + alpha → `0xAARRGGBB`（`draw_list` 已带 alpha，这里原样透传）。
fn particle_tint(color: u32) -> u32 {
    color
}

/// 粒子发射器没写 renderer.material 时用的内置贴图（项目相对路径）。
pub const DEFAULT_PARTICLE_TEXTURE: &str = "assets/fx/leaf.png";

/// 2D 精灵渲染器：纹理缓存 + 动画推进 + 绘制。
#[derive(Default)]
pub struct SpriteRenderer2D {
    cache: HashMap<String, Option<Texture>>,
    /// 已加载纹理数（日志/状态栏）。
    pub textures_loaded: usize,
}

impl SpriteRenderer2D {
    pub fn new() -> Self {
        Self::default()
    }

    /// 丢纹理缓存（换项目/重新导入后用）。
    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.textures_loaded = 0;
    }

    /// 手动喂一张纹理（测试与内置示例用，避免读盘）。
    pub fn insert_texture(&mut self, key: &str, tex: Texture) {
        self.cache.insert(key.to_string(), Some(tex));
        self.textures_loaded = self.cache.values().filter(|v| v.is_some()).count();
    }

    /// 解析并解码一张贴图（PNG/JPG/JPEG/BMP/TGA）；同一路径只读一次盘。
    fn texture(&mut self, path: &str) -> Option<&Texture> {
        if !self.cache.contains_key(path) {
            let loaded = load_texture(path);
            let ok = loaded.is_some();
            self.cache.insert(path.to_string(), loaded);
            if ok {
                self.textures_loaded += 1;
            }
        }
        self.cache.get(path).and_then(|t| t.as_ref())
    }

    /// 推进所有 `SpriteAnimation`（每帧调用一次；`dt` 秒）。
    ///
    /// 只改 `Sprite.frame` 与（多文件序列时）`Sprite.texture`。
    /// `events` 里的 `"帧号:事件名"` 在进入该帧时写一条 `[sprite-event]` 日志。
    pub fn step(&mut self, world: &mut EntityWorld, dt: f32, log: &mut Vec<String>) {
        let _ = &self.cache;
        // 先推进 2D 动画状态机：命中 trigger/bool 转移时改写 SpriteAnimation 的
        // row/frames 并重置时间；随后本函数再做既有逐帧推进（不重复实现帧循环）。
        // 放在 dt 门控之前，保证 dt=0 时 trigger 仍可即时切换。
        crate::anim2d::step(world, dt, log);
        if !(dt > 0.0) {
            return;
        }
        // 粒子（2026-12-14 坠星之子移植）：与精灵动画同一个每帧入口，
        // 所以编辑器 Play、内嵌 Game 视图、打包运行时三条路径都会推进粒子，
        // 不需要每个宿主各自记得调一次。
        step_particles(world, dt);
        for e in world.entities.iter_mut() {
            if !e.active || e.sprite_anims.is_empty() || e.sprites.is_empty() {
                continue;
            }
            if !e.sprite_anims[0].enabled {
                continue;
            }
            if e.sprite_anims[0].autoplay && !e.sprite_anims[0].playing && e.sprite_anims[0].time <= 0.0
            {
                e.sprite_anims[0].playing = true;
            }
            if !e.sprite_anims[0].playing {
                continue;
            }
            let anim = e.sprite_anims[0].clone();
            let seq = split_list(&anim.sequence);
            let frames = frame_list(&anim, &seq, &e.sprites[0]);
            if frames.is_empty() {
                continue;
            }
            let fps = anim.fps.max(0.0) * anim.speed.max(0.0);
            if fps <= 0.0 {
                continue;
            }
            let total = frames.len();
            let span = total as f32 / fps;
            let prev_index = frame_index_at(anim.time, fps, total, anim.r#loop);

            let mut time = anim.time + dt;
            let mut playing = true;
            if !anim.r#loop && time >= span {
                time = span - 1e-6;
                playing = false;
            }
            if anim.r#loop && span > 0.0 {
                time %= span;
            }
            let index = frame_index_at(time, fps, total, anim.r#loop);
            e.sprite_anims[0].time = time;
            if !playing {
                e.sprite_anims[0].playing = false;
            }

            // 帧号（图集语义：行优先；多文件序列语义：序列下标）。
            let (frame_no, texture) = if !seq.is_empty() {
                let i = index.min(seq.len() - 1);
                (i as i32, Some(seq[i].clone()))
            } else {
                (frames[index], None)
            };
            let sprite = &mut e.sprites[0];
            sprite.frame = frame_no;
            if let Some(t) = texture {
                sprite.texture = t;
            }
            if prev_index != index {
                if let Some(ev) = event_for(&anim.events, frame_no) {
                    log.push(format!(
                        "[sprite-event] entity={} clip={} frame={} event={}",
                        e.name, anim.clip, frame_no, ev
                    ));
                }
            }
        }
    }

    /// 画一帧精灵。调用方负责 `mvp`（含视口变换）与裁剪。
    ///
    /// **只走 GPU**：framebuffer 没有 GPU 后端（GL/VK）时直接返回 `fatal`，
    /// 一个四边形都不提交，也不退回 CPU 逐像素——2D 与 3D 同一红线。
    /// `project_root`：项目根（优先解析 `assets/...`）；None 时按 `BECF_PROJECT_ROOT`
    /// / cwd / exe 目录顺序找。
    pub fn draw(
        &mut self,
        fb: &mut Framebuffer,
        world: &EntityWorld,
        mvp: &Mat4,
        basis: &CameraBasis,
        _project_root: Option<&Path>,
    ) -> SpriteStats {
        let mut stats = SpriteStats::default();
        if fb.gpu_kind().is_none() {
            stats.fatal = Some(
                "2D 精灵需要 GPU（GL/VK）：当前 framebuffer 无 GPU 后端，禁止 CPU 像素回退"
                    .to_string(),
            );
            return stats;
        }
        // 收集 → 排序（后画的盖前面的）。Sprite 与 Tilemap 共用同一排序键
        // `(layer_rank, order, -y, entity_id)`：同层同 order 内按 y 从远到近画，
        // y 相同按实体 id 稳定混排。
        let (mut list, skipped) = collect_draw_entries(world);
        stats.skipped += skipped;
        list.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.cmp(&b.1))
                .then(a.2.cmp(&b.2))
                .then(a.3.cmp(&b.3))
                .then(a.4.cmp(&b.4))
        });

        // 2D 精灵不参与深度竞争：层级由 `sorting_layer/order/y/id` 的画序保证，
        // 残留的深度测试（天空/后一遍 pass 写过深度）只会把精灵整块判掉。
        fb.set_depth_test(false);
        for (_, _, _, _, _, pos, scale, entry, mask) in list {
            // 纹理缓存借用与 fb 不冲突：先把需要的信息读出来。
            let (texture_key, quads) = match &entry {
                DrawEntry::Sprite(s) => {
                    let Some(tex) = self.texture(&s.texture) else {
                        stats.skipped += 1;
                        stats.load_errors += 1;
                        if stats.missing.len() < 8 && !stats.missing.contains(&s.texture) {
                            stats.missing.push(s.texture.clone());
                        }
                        continue;
                    };
                    if mask.is_some() {
                        stats.masked_entities += 1;
                    }
                    let Some(quads) = plan_quad_masked(
                        s,
                        tex.width as f32,
                        tex.height as f32,
                        pos,
                        scale,
                        basis,
                        mask.as_ref(),
                    ) else {
                        stats.skipped += 1;
                        continue;
                    };
                    (s.texture.clone(), quads)
                }
                DrawEntry::Tilemap(t, _index) => {
                    let Some(tex) = self.texture(&t.texture) else {
                        stats.skipped += 1;
                        stats.load_errors += 1;
                        if stats.missing.len() < 8 && !stats.missing.contains(&t.texture) {
                            stats.missing.push(t.texture.clone());
                        }
                        continue;
                    };
                    let quads = tilemap2d::plan_tilemap(
                        t,
                        tex.width as f32,
                        tex.height as f32,
                        pos,
                        scale,
                        basis,
                    );
                    (t.texture.clone(), quads)
                }
            };
            // 深写关闭：半透明像素不挡后面的精灵；顺序由 sorting_layer/order/id 的画序保证。
            // 瓦片地图的每个格子都计入 quads（空地图为 0）。
            for q in &quads {
                let tex = self.texture(&texture_key).expect("纹理已在上方加载");
                submit_quad(fb, mvp, tex, q);
                stats.quads += 1;
            }
        }
        // 粒子段（2026-12-14 坠星之子移植）：CPU 模拟 + GPU billboard。
        // 纹理取 `render.material`（空则退回内置落叶贴图），逐粒子 tint 带 alpha，
        // 所以「颜色 over lifetime = fade_out」在渲染上就是真的淡出。
        if stats.fatal.is_none() {
            let mut batches: Vec<(String, Vec<([f32; 3], f32, u32, f32)>)> = Vec::new();
            for e in world.entities.iter() {
                if !e.active || e.particles.is_empty() {
                    continue;
                }
                for p in &e.particles {
                    if p.rt.alive.is_empty() {
                        continue;
                    }
                    let key = if p.sys.renderer.material.trim().is_empty() {
                        DEFAULT_PARTICLE_TEXTURE.to_string()
                    } else {
                        p.sys.renderer.material.clone()
                    };
                    let origin = [
                        e.transform.pos[0],
                        e.transform.pos[1],
                        e.transform.pos[2],
                    ];
                    let list = p.rt.draw_list(&p.sys, origin);
                    if !list.is_empty() {
                        batches.push((key, list));
                    }
                }
            }
            for (key, list) in batches {
                if self.texture(&key).is_none() {
                    stats.skipped += 1;
                    stats.load_errors += 1;
                    if stats.missing.len() < 8 && !stats.missing.contains(&key) {
                        stats.missing.push(key.clone());
                    }
                    continue;
                }
                // 诊断（`BECF_PARTICLE_TRACE=1`）：每条批次先打一行，确认粒子位置/尺寸/颜色。
                if std::env::var_os("BECF_PARTICLE_TRACE").is_some() {
                    if let Some((p, s, c, r)) = list.first() {
                        eprintln!(
                            "[particle] tex={key} n={} first pos=({:.3},{:.3},{:.3}) size={:.3} color=0x{c:08X} rot={:.2}",
                            list.len(),
                            p[0],
                            p[1],
                            p[2],
                            s,
                            r
                        );
                    }
                }
                for (pos, size, color, rot) in list {
                    let Some(tex) = self.cache.get(&key).and_then(|t| t.as_ref()) else {
                        continue;
                    };
                    let q = particle_quad(pos, size, rot, basis, particle_tint(color));
                    submit_quad(fb, mvp, tex, &q);
                    stats.quads += 1;
                    stats.particles += 1;
                }
            }
        }
        // 精灵段结束，恢复深度测试给后续几何（地形/云/图标）。
        fb.set_depth_test(true);
        // 兜底报告：即便上层认为「有 GPU」，只要 framebuffer 把 UV 提交按
        // 「禁止 CPU 回退」拒了，就把原因抬成 fatal，绝不静默出空画面。
        if stats.fatal.is_none() {
            if let Some(err) = fb.take_uv_block_error() {
                stats.fatal = Some(format!("2D 精灵提交被拒（禁止 CPU 回退）：{err}"));
                stats.quads = 0;
            }
        }
        stats
    }
}

/// 解析九宫格切片 `"l,t,r,b"`（像素，左上原点）。
///
/// 全 0 / 空串 / 字段不足 / 含负数都视为关闭（返回 `None`）。
/// 调用方再按「切片之和是否超过单元格尺寸」决定是否退化为整图。
pub fn parse_nine_slice(text: &str) -> Option<(f32, f32, f32, f32)> {
    let v = parse_nums(text);
    if v.len() != 4 {
        return None;
    }
    let (l, t, r, b) = (v[0].max(0.0), v[1].max(0.0), v[2].max(0.0), v[3].max(0.0));
    if l == 0.0 && t == 0.0 && r == 0.0 && b == 0.0 {
        return None;
    }
    Some((l, t, r, b))
}

/// 用已经归一化的 UV（左/下/右/上）构造一个世界四边形。
///
/// 裁剪后的子矩形复用此函数：UV 已在 [`clip_local_rect_uv`] 里按面积线性插值，
/// 因此不会出现拉伸/错位。
#[allow(clippy::too_many_arguments)]
fn build_quad_uv(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    u0: f32,
    v_bottom: f32,
    u1: f32,
    v_top: f32,
    p: Vec3,
    bias: Vec3,
    basis: &CameraBasis,
    tint: u32,
) -> SpriteQuad {
    let corner = |x: f32, y: f32| {
        let v = p + bias + basis.right * x + basis.up * y;
        [v.x, v.y, v.z]
    };
    SpriteQuad {
        corners: [corner(x0, y0), corner(x1, y0), corner(x1, y1), corner(x0, y1)],
        uv: [
            [u0, v_bottom],
            [u1, v_bottom],
            [u1, v_top],
            [u0, v_top],
        ],
        tint,
    }
}

/// 生成一个世界矩形 + 像素 UV 矩形对应的四边形（内部统一处理 flip/tint/bias）。
#[allow(clippy::too_many_arguments)]
fn build_quad(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    tx0: f32,
    ty0: f32,
    tx1: f32,
    ty1: f32,
    tex_w: f32,
    tex_h: f32,
    flip_x: bool,
    flip_y: bool,
    p: Vec3,
    bias: Vec3,
    basis: &CameraBasis,
    tint: u32,
) -> SpriteQuad {
    // 归一化 UV（`Texture::sample` 内部再乘宽高；v=0 是 PNG 第 0 行）。
    let mut u0 = tx0 / tex_w;
    let mut u1 = tx1 / tex_w;
    let mut va = ty0 / tex_h;
    let mut vb = ty1 / tex_h;
    if flip_x {
        std::mem::swap(&mut u0, &mut u1);
    }
    if flip_y {
        std::mem::swap(&mut va, &mut vb);
    }
    // va=上、vb=下；build_quad_uv 的 v_bottom=vb、v_top=va。
    build_quad_uv(x0, y0, x1, y1, u0, vb, u1, va, p, bias, basis, tint)
}

/// 遮罩在实体局部坐标系下的矩形 `(x0,y0,x1,y1)`（全尺寸 → 半宽/半高）。
pub fn mask_local_rect(m: &SpriteMaskComp) -> (f32, f32, f32, f32) {
    let hx = m.size_x.max(0.0) * 0.5;
    let hy = m.size_y.max(0.0) * 0.5;
    (
        m.offset_x - hx,
        m.offset_y - hy,
        m.offset_x + hx,
        m.offset_y + hy,
    )
}

/// 轴对齐矩形几何裁剪（**不是逐像素**）：把源局部矩形 `(x0,y0,x1,y1)` 及其
/// 归一化 UV `(u0,v0,u1,v1)`（v0=底、v1=顶）按遮罩矩形裁剪。
///
/// * `outside=false`（inside）：求交，最多返回 1 个子矩形；完全不相交返回空。
/// * `outside=true`：做矩形差集，最多切成 4 条互不重叠的矩形（左/右/下中/上中）；
///   源完全在遮罩内 → 空（不画）；完全在外 → 整块保留。
///
/// 每个返回元组为 `(nx0,ny0,nx1,ny1, nu0,nv0,nu1,nv1)`，UV 随局部坐标线性插值。
pub fn clip_local_rect_uv(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    u0: f32,
    v0: f32,
    u1: f32,
    v1: f32,
    mx0: f32,
    my0: f32,
    mx1: f32,
    my1: f32,
    outside: bool,
) -> Vec<(f32, f32, f32, f32, f32, f32, f32, f32)> {
    if x1 <= x0 || y1 <= y0 || u1 == u0 || v1 == v0 {
        return Vec::new();
    }
    // 局部 x/y → UV 的仿射映射（flip 已体现在 u0/u1、v0/v1 的端点顺序里）。
    let map_u = |x: f32| u0 + (x - x0) / (x1 - x0) * (u1 - u0);
    let map_v = |y: f32| v0 + (y - y0) / (y1 - y0) * (v1 - v0);
    let mut emit = |nx0: f32, ny0: f32, nx1: f32, ny1: f32| -> Option<_> {
        if nx1 <= nx0 || ny1 <= ny0 {
            return None;
        }
        Some((
            nx0,
            ny0,
            nx1,
            ny1,
            map_u(nx0),
            map_v(ny0),
            map_u(nx1),
            map_v(ny1),
        ))
    };

    let mut out = Vec::new();
    if !outside {
        // inside：交集。
        if let Some(r) = emit(x0.max(mx0), y0.max(my0), x1.min(mx1), y1.min(my1)) {
            out.push(r);
        }
        return out;
    }

    // outside：先判相交；不相交则整块保留。
    let ox0 = x0.max(mx0);
    let ox1 = x1.min(mx1);
    let oy0 = y0.max(my0);
    let oy1 = y1.min(my1);
    if ox1 <= ox0 || oy1 <= oy0 {
        if let Some(r) = emit(x0, y0, x1, y1) {
            out.push(r);
        }
        return out;
    }
    // 源完全落在遮罩内：整块不画。
    if x0 >= mx0 && x1 <= mx1 && y0 >= my0 && y1 <= my1 {
        return out;
    }
    // 差集四片（左/右通高，下中/上中夹在遮罩横向范围内），互不重叠。
    if let Some(r) = emit(x0, y0, ox0, y1) {
        out.push(r);
    }
    if let Some(r) = emit(ox1, y0, x1, y1) {
        out.push(r);
    }
    if let Some(r) = emit(ox0, y0, ox1, oy0) {
        out.push(r);
    }
    if let Some(r) = emit(ox0, oy1, ox1, y1) {
        out.push(r);
    }
    out
}

/// 提交一个精灵局部矩形（像素 UV），若实体带启用的 [`SpriteMaskComp`] 则先做
/// 几何裁剪，返回 0..N 个世界四边形。九宫格的每个格子都走这里，因此遮罩对
/// 九宫格同样生效。
#[allow(clippy::too_many_arguments)]
fn emit_sprite_rect(
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    tx0: f32,
    ty0: f32,
    tx1: f32,
    ty1: f32,
    tex_w: f32,
    tex_h: f32,
    flip_x: bool,
    flip_y: bool,
    p: Vec3,
    bias: Vec3,
    basis: &CameraBasis,
    tint: u32,
    mask: Option<&SpriteMaskComp>,
) -> Vec<SpriteQuad> {
    // 先按 flip 算出归一化 UV（下/上）。
    let mut u0 = tx0 / tex_w;
    let mut u1 = tx1 / tex_w;
    let mut va = ty0 / tex_h;
    let mut vb = ty1 / tex_h;
    if flip_x {
        std::mem::swap(&mut u0, &mut u1);
    }
    if flip_y {
        std::mem::swap(&mut va, &mut vb);
    }
    let Some(m) = mask.filter(|m| m.enabled) else {
        return vec![build_quad_uv(
            x0, y0, x1, y1, u0, vb, u1, va, p, bias, basis, tint,
        )];
    };
    let (mx0, my0, mx1, my1) = mask_local_rect(m);
    let outside = m.mode == SpriteMaskMode::Outside;
    let pieces = clip_local_rect_uv(
        x0, y0, x1, y1, u0, vb, u1, va, mx0, my0, mx1, my1, outside,
    );
    pieces
        .into_iter()
        .map(|(nx0, ny0, nx1, ny1, nu0, nv0, nu1, nv1)| {
            build_quad_uv(nx0, ny0, nx1, ny1, nu0, nv0, nu1, nv1, p, bias, basis, tint)
        })
        .collect()
}

/// 精灵 → 四边形集合的纯几何（无后端、无像素）。
///
/// 返回 1 个四边形（九宫格关闭或切片越界退化时）或 9 个四边形（九宫格开启）。
///
/// 口径：
/// * 尺寸 = 单元格像素 / `pixels_per_unit`，Transform 的 xy 缩放参与位置；
/// * 轴心 `pivot` 以**左下**为 0，四边形从左下逆时针到左上；
/// * UV 归一化 0..1，行优先 `col = frame % columns`、`row = frame / columns`；
/// * `flip_x` / `flip_y` 交换 UV 端点，不动顶点；
/// * 九宫格：四角保持像素尺寸不变，四边只在一个方向拉伸，中间格双向拉伸；
///   切片之和超过单元格宽/高时退化为 1 个整图四边形（不 panic、不产生负尺寸）。
pub fn plan_quad(
    s: &SpriteComp,
    tex_w: f32,
    tex_h: f32,
    pos: [f32; 3],
    scale: [f32; 3],
    basis: &CameraBasis,
) -> Option<Vec<SpriteQuad>> {
    plan_quad_masked(s, tex_w, tex_h, pos, scale, basis, None)
}

/// 同 [`plan_quad`]，但额外传入实体的 SpriteMask（`None` 或禁用时行为完全一致）。
///
/// 遮罩在局部坐标对每个（含九宫格）矩形做几何裁剪，UV 随裁剪线性插值。
pub fn plan_quad_masked(
    s: &SpriteComp,
    tex_w: f32,
    tex_h: f32,
    pos: [f32; 3],
    scale: [f32; 3],
    basis: &CameraBasis,
    mask: Option<&SpriteMaskComp>,
) -> Option<Vec<SpriteQuad>> {
    let px_rect = uv_rect(s, tex_w, tex_h)?;
    let cw = if s.cell_w > 0 {
        s.cell_w as f32
    } else if px_rect.2 > 0.0 {
        px_rect.2
    } else {
        tex_w
    };
    let ch = if s.cell_h > 0 {
        s.cell_h as f32
    } else if px_rect.3 > 0.0 {
        px_rect.3
    } else {
        tex_h
    };
    let ppu = if s.pixels_per_unit > 0.0 {
        s.pixels_per_unit
    } else {
        32.0
    };
    let w = cw / ppu;
    let h = ch / ppu;

    let px = s.pivot[0].clamp(0.0, 1.0);
    let py = s.pivot[1].clamp(0.0, 1.0);
    let x0 = -px * w;
    let x1 = (1.0 - px) * w;
    let y0 = -py * h;
    let y1 = (1.0 - py) * h;

    // 略朝相机前移，避开「深度初值 0 + GREATER」把 z=0 判掉（GPU 反向深度口径）。
    let bias = basis.forward * -0.01;
    let p = Vec3::new(pos[0] * scale[0], pos[1] * scale[1], pos[2]);
    // `color` 是 0x00RRGGBB（alpha 只来自纹理）：这里补上不透明 alpha，
    // 否则整块四边形会以 A=0 混合，等于什么都没画。
    let tint = 0xFF00_0000 | (s.color & 0x00FF_FFFF);

    let full = || {
        emit_sprite_rect(
            x0,
            y0,
            x1,
            y1,
            px_rect.0,
            px_rect.1,
            px_rect.0 + px_rect.2,
            px_rect.1 + px_rect.3,
            tex_w,
            tex_h,
            s.flip_x,
            s.flip_y,
            p,
            bias,
            basis,
            tint,
            mask,
        )
    };

    // 九宫格：解析切片；越界（l+r>cw 或 t+b>ch）时退化为整图 1 个 quad。
    let Some((l, t, r, b)) = parse_nine_slice(&s.nine_slice) else {
        return Some(full());
    };
    if l + r > cw || t + b > ch {
        return Some(full());
    }

    // 世界方向的 3×3 切分（y 从下往上）。
    let bl = b / ppu; // 下边
    let bt = t / ppu; // 上边
    let world_x = [x0, x0 + l / ppu, x1 - r / ppu, x1];
    let world_y = [y0, y0 + bl, y1 - bt, y1];
    // 像素方向的 3×3 切分（y 从上往下，与 UV 同向）。
    let pix_x = [px_rect.0, px_rect.0 + l, px_rect.0 + cw - r, px_rect.0 + cw];
    let pix_y = [px_rect.1, px_rect.1 + t, px_rect.1 + ch - b, px_rect.1 + ch];

    let mut out = Vec::with_capacity(9);
    for j in 0..3 {
        // 世界行 j=0 是最底行，对应像素带的最底段（pix_y 下标 2..3）。
        let ty0 = pix_y[2 - j];
        let ty1 = pix_y[3 - j];
        for i in 0..3 {
            out.extend(emit_sprite_rect(
                world_x[i],
                world_y[j],
                world_x[i + 1],
                world_y[j + 1],
                pix_x[i],
                ty0,
                pix_x[i + 1],
                ty1,
                tex_w,
                tex_h,
                s.flip_x,
                s.flip_y,
                p,
                bias,
                basis,
                tint,
                mask,
            ));
        }
    }
    Some(out)
}

/// UV 矩形（像素）：返回 `(x, y, w, h)`。
fn uv_rect(s: &SpriteComp, tw: f32, th: f32) -> Option<(f32, f32, f32, f32)> {
    if !s.region.trim().is_empty() {
        let v = parse_nums(&s.region);
        if v.len() == 4 && v[2] > 0.0 && v[3] > 0.0 {
            return Some((v[0], v[1], v[2], v[3]));
        }
        return None;
    }
    let cw = if s.cell_w > 0 { s.cell_w as f32 } else { tw };
    let ch = if s.cell_h > 0 { s.cell_h as f32 } else { th };
    if cw <= 0.0 || ch <= 0.0 {
        return None;
    }
    let cols = if s.columns > 0 {
        s.columns
    } else {
        (tw / cw).floor().max(1.0) as i32
    };
    let rows = if s.rows > 0 {
        s.rows
    } else {
        (th / ch).floor().max(1.0) as i32
    };
    if cols <= 0 || rows <= 0 {
        return None;
    }
    let total = cols * rows;
    let f = s.frame.rem_euclid(total.max(1));
    let col = f % cols;
    let row = f / cols;
    Some((col as f32 * cw, row as f32 * ch, cw, ch))
}

/// 收集结果条目：`(layer_rank, order, sort_y, entity_id, sub_index, world_pos, scale, 绘制内容, 遮罩)`。
///
/// `sort_y` = `-y`（1/16 单位量化）：y 越大（越靠世界里侧/越远）越先画，
/// 于是同一层同一 order 的精灵按「远→近」叠放（俯视 2D 的 y-sort）。
/// y 相同再按实体 id，保证顺序稳定可复现。
///
/// `sub_index` 是同实体决胜键：精灵固定 0；Tilemap 为 `1 + tilemap 下标`，
/// 于是同一实体的多个 Tilemap 在层/order/y/id 全相同时按下标稳定排序，
/// 且精灵始终排在该实体的瓦片之前。
///
/// 遮罩只对 `DrawEntry::Sprite` 生效（九宫格同样裁剪）；瓦片地图不挂遮罩。
pub(crate) type DrawItem = (
    i32,
    i32,
    i32,
    u64,
    u32,
    [f32; 3],
    [f32; 3],
    DrawEntry,
    Option<SpriteMaskComp>,
);

/// y-sort 量化：把世界 y 折算成整数键（1/16 单位一格，越小越靠前画）。
fn sort_key_y(y: f32) -> i32 {
    (-y * 16.0).round().clamp(-1.0e9, 1.0e9) as i32
}

/// 从世界收集本帧可提交的 Sprite/Tilemap 条目（纯逻辑，不碰 GPU/纹理缓存）。
///
/// 返回 `(条目列表, 跳过数)`。跳过口径：实体 inactive/invisible 静默跳过；
/// 有绘制组件但 transform 缺失、组件禁用/不可见/无纹理时计 skipped。
/// 空 `tiles`/全 `-1` 的瓦片地图是合法的 0 格，**不**计 skipped。
pub(crate) fn collect_draw_entries(world: &EntityWorld) -> (Vec<DrawItem>, usize) {
    let mut list: Vec<DrawItem> = Vec::new();
    let mut skipped = 0usize;
    // 先汇总本帧所有 Sprite/Tilemap 的排序层，生成「内建固定秩 + 自定义字典序」表，
    // 再用 layer_rank_with 查秩；未知自定义层不再被硬坍缩成 Default。
    let mut all_layers: Vec<String> = Vec::new();
    for e in &world.entities {
        all_layers.extend(e.sprites.iter().map(|s| s.sorting_layer.clone()));
        all_layers.extend(e.tilemaps.iter().map(|t| t.sorting_layer.clone()));
    }
    let layer_table = layer_order_table(&all_layers);
    for e in &world.entities {
        if !e.active || !e.visible {
            continue;
        }
        let has_sprite = !e.sprites.is_empty();
        let has_tilemap = !e.tilemaps.is_empty();
        if !has_sprite && !has_tilemap {
            continue;
        }
        let Some((pos, _yaw, scale)) = world.world_transform(e.id) else {
            skipped += 1;
            continue;
        };
        if has_sprite {
            let s = &e.sprites[0];
            if !s.enabled || !s.visible || s.texture.is_empty() {
                skipped += 1;
            } else {
                // 仅取第一个启用的遮罩（组件唯一）；禁用/缺失时为 None，行为与无遮罩一致。
                let mask = e
                    .masks2d
                    .iter()
                    .find(|m| m.enabled)
                    .cloned();
                list.push((
                    layer_rank_with(&s.sorting_layer, &layer_table),
                    s.order,
                    sort_key_y(pos[1]),
                    e.id.as_u64(),
                    0,
                    pos,
                    scale,
                    DrawEntry::Sprite(s.clone()),
                    mask,
                ));
            }
        }
        if has_tilemap {
            // 遍历该实体**所有**启用且纹理非空的 Tilemap（不再只取 [0]）；
            // 各自带自己的 sorting_layer/order 与 tilemap 下标，同键时按下标决胜。
            // 空 tiles/全 -1 是合法 0 格，仍提交（不计 skipped）。
            for (ti, t) in e.tilemaps.iter().enumerate() {
                if !t.enabled || t.texture.trim().is_empty() {
                    skipped += 1;
                    continue;
                }
                list.push((
                    layer_rank_with(&t.sorting_layer, &layer_table),
                    t.order,
                    sort_key_y(pos[1]),
                    e.id.as_u64(),
                    1 + ti as u32,
                    pos,
                    scale,
                    DrawEntry::Tilemap(t.clone(), ti),
                    None,
                ));
            }
        }
    }
    (list, skipped)
}

/// 内建排序层规范名与固定秩（相对顺序不变：Background < Default < Foreground < UI）。
pub const BUILTIN_LAYER_RANKS: [(&str, i32); 4] = [
    ("Background", 0),
    ("Default", 1),
    ("Foreground", 2),
    ("UI", 3),
];

/// 把任意写法的内建层名（大小写/简写/中文别名/空串）归一到 `(规范名, 固定秩)`。
fn builtin_layer(name: &str) -> Option<(&'static str, i32)> {
    match name.trim().to_ascii_lowercase().as_str() {
        "background" | "bg" | "背景" => Some(("Background", 0)),
        "default" | "" | "默认" => Some(("Default", 1)),
        "foreground" | "fg" | "前景" => Some(("Foreground", 2)),
        "ui" => Some(("UI", 3)),
        _ => None,
    }
}

/// 由世界中实际出现的层名生成稳定排序表：
///
/// * 内建层固定秩 `Background=0 / Default=1 / Foreground=2 / UI=3`（未出现的不进表，
///   但秩不重排，保证自定义层始终在 UI 之后）；
/// * 自定义层按名字字典序（先按小写、再按原串兜底）从 4 开始连续编号；
/// * 大小写别名（`default`/`Default`）与简写（`bg`）归一到同一规范名。
pub fn layer_order_table(layers: &[String]) -> Vec<(String, i32)> {
    let mut builtins: Vec<(String, i32)> = Vec::new();
    let mut custom: BTreeSet<String> = BTreeSet::new();
    for raw in layers {
        let name = raw.trim();
        if let Some((canon, rank)) = builtin_layer(name) {
            if !builtins.iter().any(|(n, _)| n == canon) {
                builtins.push((canon.to_string(), rank));
            }
        } else {
            custom.insert(name.to_string());
        }
    }
    builtins.sort_by_key(|(_, rank)| *rank);

    let mut custom: Vec<String> = custom.into_iter().collect();
    custom.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });

    let mut out = builtins;
    for (i, name) in custom.into_iter().enumerate() {
        out.push((name, 4 + i as i32));
    }
    out
}

/// 按 [`layer_order_table`] 查层秩：精确匹配 → 大小写不敏感匹配 → 内建别名固定秩；
/// 表中确实缺失的自定义层返回 [`i32::MAX`]（排到最后）。
pub fn layer_rank_with(name: &str, table: &[(String, i32)]) -> i32 {
    let trimmed = name.trim();
    if let Some((_, rank)) = table.iter().find(|(n, _)| n == trimmed) {
        return *rank;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some((_, rank)) = table.iter().find(|(n, _)| n.to_ascii_lowercase() == lower) {
        return *rank;
    }
    if let Some((_, rank)) = builtin_layer(trimmed) {
        return rank;
    }
    i32::MAX
}

/// 无表便捷查询：内建层返回固定秩 0..3；未知自定义层返回 [`i32::MAX`]。
///
/// 正式收集路径（[`collect_draw_entries`]）使用 [`layer_order_table`] +
/// [`layer_rank_with`]，以便自定义层按字典序稳定定序；本函数不做自定义层排序。
pub fn layer_rank(name: &str) -> i32 {
    builtin_layer(name).map(|(_, rank)| rank).unwrap_or(i32::MAX)
}

/// 校验世界中所有 Sprite/Tilemap 的 `sorting_layer`，返回可读告警（去重、稳定排序）。
///
/// 检查三类问题：
/// 1. 与内建规范名仅大小写不同（如 `default` vs `Default`）：会按内建层排序，建议统一；
/// 2. 非内建自定义层名：提示其按字典序排在 UI 之后，若项目有层注册表请确认拼写；
/// 3. 两个自定义名仅大小写不同（如 `MyLayer`/`mylayer`）：会被当作两个层分别定序。
///
/// 空串按 Default 处理，也给出提示。无问题时返回空 `Vec`。
pub fn validate_sorting_layers(world: &EntityWorld) -> Vec<String> {
    // 精确层名 → Sprite/Tilemap 使用次数。
    let mut used: BTreeMap<String, usize> = BTreeMap::new();
    for e in &world.entities {
        for s in &e.sprites {
            *used.entry(s.sorting_layer.trim().to_string()).or_default() += 1;
        }
        for t in &e.tilemaps {
            *used.entry(t.sorting_layer.trim().to_string()).or_default() += 1;
        }
    }

    let mut warnings: Vec<String> = Vec::new();
    // 自定义名按小写分组，用于检测仅大小写不同的冲突。
    let mut custom_groups: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (name, count) in &used {
        if name.is_empty() {
            warnings.push(format!(
                "排序层为空（{count} 处）：将按内建 \"Default\" 排序，建议显式填写 \"Default\"。"
            ));
            continue;
        }
        if let Some((canon, _)) = builtin_layer(name) {
            // 仅大小写不同才算大小写不一致；bg/背景 等是受支持的别名，不告警。
            if name != canon && name.to_ascii_lowercase() == canon.to_ascii_lowercase() {
                warnings.push(format!(
                    "排序层 \"{name}\" 与内建规范名 \"{canon}\" 仅大小写不同（{count} 处），将按 \"{canon}\" 排序；建议统一写作 \"{canon}\"。"
                ));
            }
        } else {
            warnings.push(format!(
                "排序层 \"{name}\" 不是内建层（Background/Default/Foreground/UI，{count} 处）：将作为自定义层按名字字典序排在 UI 之后；若项目有排序层注册表，请确认名称拼写。"
            ));
            custom_groups
                .entry(name.to_ascii_lowercase())
                .or_default()
                .push(name.clone());
        }
    }

    for (_lower, variants) in custom_groups {
        if variants.len() > 1 {
            let joined = variants
                .iter()
                .map(|s| format!("\"{s}\""))
                .collect::<Vec<_>>()
                .join("、");
            warnings.push(format!(
                "自定义排序层 {joined} 仅大小写不同，会被当作两个不同层分别定序；建议统一大小写。"
            ));
        }
    }

    warnings.sort();
    warnings.dedup();
    warnings
}

pub fn split_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .map(|x| x.to_string())
        .collect()
}

/// 供脚本宿主复用：帧序列（`Sprite` 缺省时按"1 列"处理，避免脚本读到 0 帧）。
pub fn public_frame_list(
    anim: &SpriteAnimComp,
    seq: &[String],
    sprite: Option<&SpriteComp>,
) -> Vec<i32> {
    let fallback = SpriteComp::default();
    let s = sprite.unwrap_or(&fallback);
    frame_list(anim, seq, s)
}

/// 供脚本宿主复用：时间 → 帧序列下标。
pub fn public_frame_index_at(time: f32, fps: f32, total: usize, looped: bool) -> usize {
    frame_index_at(time, fps, total, looped)
}

fn parse_nums(s: &str) -> Vec<f32> {
    s.split(',')
        .filter_map(|x| x.trim().parse::<f32>().ok())
        .collect()
}

/// 该动画的帧号序列（图集列号）。空 `frames` = 该行全部列。
fn frame_list(anim: &SpriteAnimComp, seq: &[String], sprite: &SpriteComp) -> Vec<i32> {
    if !seq.is_empty() {
        return (0..seq.len() as i32).collect();
    }
    let cols = if sprite.columns > 0 {
        sprite.columns
    } else if sprite.cell_w > 0 {
        // 没纹理尺寸时无法推导，按 frames 或 1 列处理。
        1
    } else {
        1
    };
    let explicit: Vec<i32> = anim
        .frames
        .split(',')
        .filter_map(|x| x.trim().parse::<i32>().ok())
        .collect();
    if !explicit.is_empty() {
        explicit
    } else {
        (0..cols).collect()
    }
}

fn event_for(events: &str, frame: i32) -> Option<String> {    for piece in events.split(',') {
        let mut it = piece.split(':');
        let f = it.next()?.trim().parse::<i32>().ok()?;
        let name = it.next()?.trim();
        if f == frame && !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

/// 解码 PNG 为引擎纹理（Nearest、Clamp）。
///
/// 保留此函数名做兼容（既有调用点与测试都指向它）；新代码请用
/// [`load_texture`]，它按魔数/扩展名分发 PNG / JPG / JPEG / BMP / TGA。
pub fn load_png(path: &str) -> Option<Texture> {
    let p = resolve_path(path)?;
    let bytes = std::fs::read(&p).ok()?;
    let raw = becf_assets::import::png_tex::decode_png(&bytes, path).ok()?;
    Texture::new(raw.width, raw.height, raw.rgba).ok()
}

/// 解码任意受支持的贴图（PNG / JPG / JPEG / BMP / TGA）为引擎纹理（Nearest、Clamp）。
///
/// 行为约定：
/// * 扩展名与真实字节不一致时**以字节为准**（美术把 BMP 存成 `.png` 很常见）；
/// * 不支持/损坏的格式返回 `None` —— 调用方（`TextureStore`）把它计入
///   `[sprite] missing=` / `load_errors`，不会画一张空白图冒充成功；
/// * 相对路径解析规则与 [`load_png`] 完全一致（[`resolve_path`]）。
pub fn load_texture(path: &str) -> Option<Texture> {
    let p = resolve_path(path)?;
    let bytes = std::fs::read(&p).ok()?;
    let raw = becf_assets::import::load_texture_file(path, &bytes).ok()?;
    Texture::new(raw.width, raw.height, raw.rgba).ok()
}

/// 资源路径解析：绝对路径直用；相对路径按 项目根 → BECF_PROJECT_ROOT → cwd
/// → cwd/projects → exe 目录 → exe 上一级 顺序找。
pub fn resolve_path(rel: &str) -> Option<PathBuf> {
    let rel = rel.trim();
    if rel.is_empty() {
        return None;
    }
    let direct = Path::new(rel);
    if direct.is_absolute() {
        return direct.is_file().then(|| direct.to_path_buf());
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("BECF_PROJECT_ROOT") {
        if !p.is_empty() {
            roots.push(PathBuf::from(p));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.clone());
        roots.push(cwd.join("projects"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.to_path_buf());
            if let Some(up) = dir.parent() {
                roots.push(up.to_path_buf());
            }
        }
    }
    for r in roots {
        let cand = r.join(rel);
        if cand.is_file() {
            return Some(cand);
        }
    }
    direct.is_file().then(|| direct.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::EntityKind;

    fn solid(w: u32, h: u32) -> Texture {
        let px = vec![200u8; (w * h * 4) as usize];
        Texture::new(w, h, px).unwrap()
    }

    #[test]
    fn atlas_uv_row_major() {
        let mut s = SpriteComp::default();
        s.cell_w = 32;
        s.cell_h = 48;
        s.columns = 10;
        s.rows = 4;
        s.frame = 12; // 第 1 行第 2 列
        let uv = uv_rect(&s, 320.0, 192.0).unwrap();
        assert_eq!(uv, (64.0, 48.0, 32.0, 48.0));
    }

    #[test]
    fn explicit_region_wins() {
        let mut s = SpriteComp::default();
        s.region = "768,0,32,48".into();
        assert_eq!(uv_rect(&s, 768.0, 1200.0), Some((768.0, 0.0, 32.0, 48.0)));
    }

    #[test]
    fn layer_order_is_stable() {
        // 内建相对顺序不变：Background < Default < Foreground < UI（新表固定 0..3）。
        assert!(layer_rank("Background") < layer_rank("Default"));
        assert!(layer_rank("Default") < layer_rank("Foreground"));
        assert!(layer_rank("Foreground") < layer_rank("UI"));
        assert_eq!(layer_rank("Background"), 0);
        assert_eq!(layer_rank("Default"), 1);
        assert_eq!(layer_rank("Foreground"), 2);
        assert_eq!(layer_rank("UI"), 3);
        // 无表时未知自定义层不再坍缩成 Default，而是排最后（正式路径走 layer_order_table）。
        assert_eq!(layer_rank("随便写的"), i32::MAX);
    }

    #[test]
    fn layer_order_table_builtins_fixed_and_custom_lexicographic() {
        let layers = vec![
            "UI".to_string(),
            "background".to_string(),
            "Zeta".to_string(),
            "beta".to_string(),
            "Default".to_string(),
        ];
        let table = layer_order_table(&layers);
        let got: Vec<(&str, i32)> = table
            .iter()
            .map(|(n, r)| (n.as_str(), *r))
            .collect();
        // Foreground 未出现故不进表，但已出现的内建秩保持固定；自定义按小写字典序。
        assert_eq!(
            got,
            vec![
                ("Background", 0),
                ("Default", 1),
                ("UI", 3),
                ("beta", 4),
                ("Zeta", 5),
            ]
        );

        // 重复/别名去重；空串归一到 Default。
        let table2 = layer_order_table(&[
            "default".to_string(),
            "默认".to_string(),
            "".to_string(),
            "Default".to_string(),
        ]);
        assert_eq!(table2, vec![("Default".to_string(), 1)]);
    }

    #[test]
    fn layer_rank_with_exact_case_alias_and_missing() {
        let table = layer_order_table(&[
            "Background".to_string(),
            "MyLayer".to_string(),
        ]);
        assert_eq!(layer_rank_with("Background", &table), 0);
        assert_eq!(layer_rank_with("background", &table), 0); // 大小写不敏感
        assert_eq!(layer_rank_with("bg", &table), 0); // 简写别名
        assert_eq!(layer_rank_with("MyLayer", &table), 4);
        assert_eq!(layer_rank_with("mylayer", &table), 4); // 大小写不敏感命中
        assert_eq!(layer_rank_with("NotThere", &table), i32::MAX);
    }

    #[test]
    fn collect_custom_layers_ordered_after_builtins_lexicographically() {
        let mut world = EntityWorld::default();
        for layer in ["Zeta", "Alpha", "UI"] {
            let id = world.insert(layer, layer, EntityKind::Sprite);
            let e = world.get_mut(id).unwrap();
            let mut sp = SpriteComp::default();
            sp.texture = "a.png".into();
            sp.sorting_layer = layer.to_string();
            e.sprites.push(sp);
        }
        let (mut list, _) = collect_draw_entries(&world);
        list.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.cmp(&b.1))
                .then(a.2.cmp(&b.2))
                .then(a.3.cmp(&b.3))
                .then(a.4.cmp(&b.4))
        });
        let names: Vec<String> = list
            .iter()
            .map(|it| match &it.7 {
                DrawEntry::Sprite(s) => s.sorting_layer.clone(),
                _ => panic!("应为精灵条目"),
            })
            .collect();
        // UI(3) 在前；自定义 Alpha(4) < Zeta(5)。
        assert_eq!(names, vec!["UI", "Alpha", "Zeta"]);
    }

    #[test]
    fn validate_sorting_layers_detects_case_custom_and_collision() {
        let mut world = EntityWorld::default();

        let id = world.insert("a", "A", EntityKind::Sprite);
        {
            let e = world.get_mut(id).unwrap();
            let mut s = SpriteComp::default();
            s.texture = "a.png".into();
            s.sorting_layer = "default".into(); // 大小写不一致
            e.sprites.push(s);
        }
        let id2 = world.insert("b", "B", EntityKind::Sprite);
        {
            let e = world.get_mut(id2).unwrap();
            let mut s = SpriteComp::default();
            s.texture = "b.png".into();
            s.sorting_layer = "MyLayer".into(); // 自定义
            e.sprites.push(s);
        }
        let id3 = world.insert("c", "C", EntityKind::Sprite);
        {
            let e = world.get_mut(id3).unwrap();
            let mut tm = TilemapComp::default();
            tm.texture = "c.png".into();
            tm.sorting_layer = "mylayer".into(); // 与 MyLayer 仅大小写不同
            e.tilemaps.push(tm);
        }

        let warnings = validate_sorting_layers(&world);
        let joined = warnings.join("\n");
        assert!(joined.contains("default"), "应报告 default 大小写：{joined}");
        assert!(joined.contains("Default"));
        assert!(joined.contains("MyLayer"), "应报告自定义层：{joined}");
        assert!(joined.contains("mylayer"));
        assert!(
            joined.contains("仅大小写不同"),
            "应报告自定义层大小写冲突：{joined}"
        );

        // 规范内建名与受支持别名（bg/背景）不告警。
        let mut clean = EntityWorld::default();
        let cid = clean.insert("ok", "OK", EntityKind::Sprite);
        for layer in ["Background", "bg", "背景"] {
            let e = clean.get_mut(cid).unwrap();
            let mut s = SpriteComp::default();
            s.texture = "a.png".into();
            s.sorting_layer = layer.to_string();
            e.sprites.push(s);
        }
        assert!(
            validate_sorting_layers(&clean).is_empty(),
            "规范名/别名不应告警：{:?}",
            validate_sorting_layers(&clean)
        );
    }

    #[test]
    fn frame_events_parse() {
        assert_eq!(event_for("2:step,5:hit", 5), Some("hit".to_string()));
        assert_eq!(event_for("2:step", 3), None);
    }

    #[test]
    fn sequence_frames_are_indices() {
        let anim = SpriteAnimComp {
            sequence: "a.png,b.png,c.png".into(),
            ..Default::default()
        };
        let seq = split_list(&anim.sequence);
        assert_eq!(frame_list(&anim, &seq, &SpriteComp::default()), vec![0, 1, 2]);
    }

    /// 没有 GPU 后端时必须**明确失败**：`fatal` 非空、0 个四边形、帧缓冲一个像素都不改。
    ///
    /// 这条断言就是「禁止 CPU 逐像素兜底」的守门人：谁把回退加回来，这里立刻红。
    #[test]
    fn draw_refuses_without_gpu() {
        let mut fb = Framebuffer::new(64, 64);
        // 刻意**不**调用 `set_cpu_render_allowed(true)`：模拟纯 CPU framebuffer。
        let before: Vec<u32> = fb.pixels.clone();
        let mut world = EntityWorld::default();
        let id = world.insert("player", "Player", crate::entity::EntityKind::Sprite);
        let mut sp = SpriteComp::default();
        sp.texture = "unit_test_sprite.png".into();
        sp.pixels_per_unit = 8.0;
        world.get_mut(id).unwrap().sprites.push(sp);

        let mut r = SpriteRenderer2D::new();
        r.insert_texture("unit_test_sprite.png", solid(8, 8));
        let mvp = Mat4::orthographic(2.0, 2.0, -100.0, 100.0);
        let stats = r.draw(&mut fb, &world, &mvp, &CameraBasis::front(), None);
        assert_eq!(stats.quads, 0, "无 GPU 不应提交任何四边形");
        let fatal = stats.fatal.expect("无 GPU 必须给出硬失败原因");
        assert!(fatal.contains("GPU"), "失败原因应点明缺 GPU：{fatal}");
        assert_eq!(fb.pixels, before, "无 GPU 时不得有任何 CPU 像素写入");
    }

    /// 四象限贴图：左上红、右上蓝、左下绿、右下白。
    fn quadrants(w: u32, h: u32) -> Texture {
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let (r, g, b) = match (x < w / 2, y < h / 2) {
                    (true, true) => (255, 0, 0),
                    (false, true) => (0, 0, 255),
                    (true, false) => (0, 255, 0),
                    (false, false) => (255, 255, 255),
                };
                px[i] = r;
                px[i + 1] = g;
                px[i + 2] = b;
                px[i + 3] = 255;
            }
        }
        Texture::new(w, h, px).unwrap()
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    /// 几何方案：UV 归一化 0..1、行优先、轴心按左下图、v 与 PNG 行序同向。
    ///
    /// 只算顶点与 UV，不落像素——GPU 采样输入就靠这几条锁住。
    #[test]
    fn plan_quad_uv_and_pivot() {
        let basis = CameraBasis::front();
        let mut s = SpriteComp::default();
        s.cell_w = 32;
        s.cell_h = 48;
        s.columns = 10;
        s.rows = 4;
        s.frame = 12; // 第 1 行第 2 列
        s.pixels_per_unit = 32.0;
        s.pivot = [0.0, 0.0];
        let quads = plan_quad(&s, 320.0, 192.0, [0.0, 0.0, 0.0], [1.0, 1.0, 1.0], &basis).unwrap();
        assert_eq!(quads.len(), 1, "九宫格关闭时必须只有 1 个四边形");
        let q = &quads[0];

        // 归一化 UV：x 64/320=0.2 → 96/320=0.3；y 48/192=0.25 → 96/192=0.5。
        assert!(near(q.uv[0][0], 0.2), "u0={}", q.uv[0][0]);
        assert!(near(q.uv[2][0], 0.3), "u1={}", q.uv[2][0]);
        assert!(near(q.uv[0][1], 0.5), "v_bottom={}", q.uv[0][1]);
        assert!(near(q.uv[2][1], 0.25), "v_top={}", q.uv[2][1]);

        // 顶点：pivot=(0,0) → 左下角在原点，尺寸 32/32=1 × 48/32=1.5。
        let [a, b, c, _d] = q.corners;
        assert!(near(a[0], 0.0) && near(a[1], 0.0), "左下角应过原点：{a:?}");
        assert!(near(b[0], 1.0), "宽应为 1：{b:?}");
        assert!(near(c[1], 1.5), "高应为 1.5：{c:?}");
        assert_eq!(q.tint >> 24, 0xFF, "未设颜色时 alpha 必须不透明：{:#010x}", q.tint);
    }

    /// flip_x/flip_y 只换 UV 端点，不换顶点。
    #[test]
    fn plan_quad_flips_swap_uv_only() {
        let basis = CameraBasis::front();
        let mut s = SpriteComp::default();
        s.cell_w = 8;
        s.cell_h = 8;
        s.columns = 2;
        s.rows = 2;
        s.pixels_per_unit = 8.0;
        s.pivot = [0.0, 0.0];
        s.flip_x = true;
        s.flip_y = true;
        let quads = plan_quad(&s, 16.0, 16.0, [0.0, 0.0, 0.0], [1.0, 1.0, 1.0], &basis).unwrap();
        let q = &quads[0];
        // frame=0 → 原 UV 是 (0,0)-(0.5,0.5)；双翻后仍是同一矩形，但端点互换。
        assert!(near(q.uv[0][0], 0.5) && near(q.uv[2][0], 0.0), "u 应互换：{:?}", q.uv);
        assert!(near(q.uv[0][1], 0.0) && near(q.uv[2][1], 0.5), "v 应互换：{:?}", q.uv);
        assert!(near(q.corners[1][0], 1.0), "顶点宽不受翻转影响");
    }

    /// 图集 UV 与 CPU 参考采样器一致：GPU 拿到的归一化 UV 送给 `Texture::sample`
    /// （同一套 Nearest + Clamp 规则）必须取回该帧对应的那一格颜色。
    ///
    /// 这是「GPU 采样 = CPU 参考」在 UV 层面的锁：UV 一错，逐帧换图必然串帧。
    #[test]
    fn atlas_uv_samples_match_cpu_reference() {
        // 4 列 × 2 行，每格 8×8，每格一个唯一颜色。
        let (cw, ch, cols, rows) = (8u32, 8u32, 4u32, 2u32);
        let (tw, th) = (cw * cols, ch * rows);
        let mut px = vec![0u8; (tw * th * 4) as usize];
        let mut cell_color = |k: u32| [40 + (k * 23) as u8, 60 + (k * 17) as u8, 90 + (k * 11) as u8, 255u8];
        for y in 0..th {
            for x in 0..tw {
                let k = (y / ch) * cols + (x / cw);
                let c = cell_color(k);
                let i = ((y * tw + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&c);
            }
        }
        let tex = Texture::new(tw, th, px).unwrap();
        let basis = CameraBasis::front();
        let mut s = SpriteComp::default();
        s.cell_w = cw as i32;
        s.cell_h = ch as i32;
        s.columns = cols as i32;
        s.rows = rows as i32;
        s.pixels_per_unit = 8.0;

        for f in 0..(cols * rows) {
            s.frame = f as i32;
            let quads = plan_quad(&s, tw as f32, th as f32, [0.0; 3], [1.0; 3], &basis).unwrap();
            let q = &quads[0];
            let (u0, v0) = (q.uv[0][0], q.uv[0][1]);
            let (u1, v1) = (q.uv[2][0], q.uv[2][1]);
            // 四边形中心：GPU 插值到中心的 UV == CPU 采到的同一格。
            let got = tex.sample((u0 + u1) * 0.5, (v0 + v1) * 0.5);
            assert_eq!(got, cell_color(f), "frame {f} 采样串帧");
            // 左上角内部一点点（uv[0] 是左下、uv[2] 是左上）：仍在本格内，没越到邻格。
            let g2 = tex.sample(u0 + 0.5 / tw as f32, v1 + 0.5 / th as f32);
            assert_eq!(g2, cell_color(f), "frame {f} 左上端点越界");
        }
    }

    /// flip_x：GPU 上看到的是镜像，因此“四边形左侧的 UV”应取到单元格右侧的像素。
    #[test]
    fn flip_x_mirrors_in_texture_space() {
        let (cw, ch) = (8u32, 8u32);
        // 单元格内左半红、右半蓝。
        let mut px = vec![0u8; (cw * ch * 4) as usize];
        for y in 0..ch {
            for x in 0..cw {
                let i = ((y * cw + x) * 4) as usize;
                let c: [u8; 4] = if x < cw / 2 { [255, 0, 0, 255] } else { [0, 0, 255, 255] };
                px[i..i + 4].copy_from_slice(&c);
            }
        }
        let tex = Texture::new(cw, ch, px).unwrap();
        let basis = CameraBasis::front();
        let mut s = SpriteComp::default();
        s.cell_w = cw as i32;
        s.cell_h = ch as i32;
        s.columns = 1;
        s.rows = 1;
        s.pixels_per_unit = 8.0;

        let quads = plan_quad(&s, cw as f32, ch as f32, [0.0; 3], [1.0; 3], &basis).unwrap();
        let q = &quads[0];
        assert_eq!(tex.sample(q.uv[0][0] + 0.01, 0.5), [255, 0, 0, 255], "未翻转：左侧应是红");

        s.flip_x = true;
        let quads = plan_quad(&s, cw as f32, ch as f32, [0.0; 3], [1.0; 3], &basis).unwrap();
        let q = &quads[0];
        assert_eq!(tex.sample(q.uv[0][0] + 0.01, 0.5), [0, 0, 255, 255], "翻转后：左侧应是蓝");
    }

    /// 逐帧动画：loop 绕回、once 停在末帧、多文件序列换纹理。
    #[test]
    fn step_advances_frames() {
        let mut world = EntityWorld::default();
        let id = world.insert("a", "A", crate::entity::EntityKind::Sprite);
        {
            let e = world.get_mut(id).unwrap();
            let mut sp = SpriteComp::default();
            sp.cell_w = 16;
            sp.cell_h = 16;
            sp.columns = 4;
            sp.rows = 1;
            e.sprites.push(sp);
            e.sprite_anims.push(SpriteAnimComp {
                frames: "0,1,2,3".into(),
                fps: 4.0,
                r#loop: true,
                playing: true,
                ..Default::default()
            });
        }
        let mut r = SpriteRenderer2D::new();
        let mut log = Vec::new();
        // 每帧 0.25s @4fps = 每帧进一格（首帧步进后落在下标 1，不是 0）。
        for want in [1, 2, 3, 0, 1] {
            r.step(&mut world, 0.25, &mut log);
            assert_eq!(world.get(id).unwrap().sprites[0].frame, want);
        }

        // once：播完停住（time 钳到末帧），playing 落回 false。
        {
            let e = world.get_mut(id).unwrap();
            e.sprite_anims[0].r#loop = false;
            e.sprite_anims[0].time = 0.0;
            e.sprite_anims[0].playing = true;
        }
        for _ in 0..6 {
            r.step(&mut world, 0.25, &mut log);
        }
        let e = world.get(id).unwrap();
        assert_eq!(e.sprites[0].frame, 3);
        assert!(!e.sprite_anims[0].playing, "once 播完应停止");

        // 多文件序列：帧号=序列下标，纹理跟着换。
        {
            let e = world.get_mut(id).unwrap();
            let a = &mut e.sprite_anims[0];
            a.sequence = "b0.png,b1.png".into();
            a.fps = 2.0;
            a.r#loop = true;
            a.time = 0.0;
            a.playing = true;
            e.sprites[0].columns = 0;
            e.sprites[0].rows = 0;
        }
        r.step(&mut world, 0.5, &mut log);
        let e = world.get(id).unwrap();
        assert_eq!(e.sprites[0].frame, 1);
        assert_eq!(e.sprites[0].texture, "b1.png");
    }

    /// 九宫格全 0（或缺省）→ 1 个 quad，且与未开启时逐顶点/UV 一致（回归）。
    #[test]
    fn nine_slice_zero_is_single_quad_identical() {
        let basis = CameraBasis::front();
        let mut s = SpriteComp::default();
        s.cell_w = 32;
        s.cell_h = 32;
        s.columns = 1;
        s.rows = 1;
        s.pixels_per_unit = 32.0;
        s.pivot = [0.0, 0.0];

        let off = plan_quad(&s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis).unwrap();
        assert_eq!(off.len(), 1);

        for bad in ["", "0,0,0,0", "0,0,0", "abc"] {
            s.nine_slice = bad.to_string();
            let qs = plan_quad(&s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis).unwrap();
            assert_eq!(qs.len(), 1, "切片文本 {bad:?} 应退化为单 quad");
            assert_eq!(qs[0].corners, off[0].corners);
            assert_eq!(qs[0].uv, off[0].uv);
            assert_eq!(qs[0].tint, off[0].tint);
        }
    }

    /// 8,8,8,8：9 个 quad；四角世界尺寸 = 8/PPU，中间格 = 总尺寸 - 两侧。
    #[test]
    fn nine_slice_eight_borders_produces_nine_quads() {
        let basis = CameraBasis::front();
        let mut s = SpriteComp::default();
        s.cell_w = 32;
        s.cell_h = 32;
        s.columns = 1;
        s.rows = 1;
        s.pixels_per_unit = 32.0; // 32px = 1 世界单位；8px = 0.25
        s.pivot = [0.0, 0.0];
        s.nine_slice = "8,8,8,8".into();

        let qs = plan_quad(&s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis).unwrap();
        assert_eq!(qs.len(), 9);

        // 左下角 quad（j=0,i=0）：世界 0..0.25。
        let bl = &qs[0];
        assert!(near(bl.corners[0][0], 0.0) && near(bl.corners[0][1], 0.0));
        assert!(near(bl.corners[2][0], 0.25) && near(bl.corners[2][1], 0.25));
        // 左下 UV：像素 (0,24)-(8,32)，v 不翻 → u 0..0.25，v 0.75..1.0。
        assert!(near(bl.uv[0][0], 0.0) && near(bl.uv[0][1], 1.0));
        assert!(near(bl.uv[2][0], 0.25) && near(bl.uv[2][1], 0.75));

        // 中间格（j=1,i=1，下标 4）：0.25..0.75，尺寸 0.5 = 1 - 0.25*2。
        let center = &qs[4];
        assert!(near(center.corners[0][0], 0.25) && near(center.corners[0][1], 0.25));
        assert!(near(center.corners[2][0], 0.75) && near(center.corners[2][1], 0.75));
        // 中间 UV：像素 (8,8)-(24,24)。
        assert!(near(center.uv[0][0], 0.25) && near(center.uv[0][1], 0.75));
        assert!(near(center.uv[2][0], 0.75) && near(center.uv[2][1], 0.25));

        // 右上角（j=2,i=2，下标 8）：世界 0.75..1.0。
        let tr = &qs[8];
        assert!(near(tr.corners[0][0], 0.75) && near(tr.corners[0][1], 0.75));
        assert!(near(tr.corners[2][0], 1.0) && near(tr.corners[2][1], 1.0));
    }

    /// 切片之和超过单元格尺寸时退化为 1 个 quad，不 panic、不产生负宽高。
    #[test]
    fn nine_slice_overflow_falls_back_to_single() {
        let basis = CameraBasis::front();
        let mut s = SpriteComp::default();
        s.cell_w = 32;
        s.cell_h = 32;
        s.columns = 1;
        s.rows = 1;
        s.pixels_per_unit = 32.0;
        s.pivot = [0.0, 0.0];
        // 左右各 20：40 > 32；上下也越界。
        s.nine_slice = "20,20,20,20".into();
        let qs = plan_quad(&s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis).unwrap();
        assert_eq!(qs.len(), 1);
        assert!(near(qs[0].corners[2][0], 1.0) && near(qs[0].corners[2][1], 1.0));

        // 负数切片被钳为 0（不 panic）。
        s.nine_slice = "-1,-1,-1,-1".into();
        let qs = plan_quad(&s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis).unwrap();
        assert_eq!(qs.len(), 1);
    }

    /// 九宫格 + flip_x：只交换 UV 端点，世界四角不动（左边界取到纹理右侧）。
    #[test]
    fn nine_slice_flip_x_swaps_uv_only() {
        let basis = CameraBasis::front();
        let mut s = SpriteComp::default();
        s.cell_w = 32;
        s.cell_h = 32;
        s.columns = 1;
        s.rows = 1;
        s.pixels_per_unit = 32.0;
        s.pivot = [0.0, 0.0];
        s.nine_slice = "8,8,8,8".into();
        s.flip_x = true;
        let qs = plan_quad(&s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis).unwrap();
        assert_eq!(qs.len(), 9);
        let bl = &qs[0];
        // 世界几何不变：仍在 0..0.25。
        assert!(near(bl.corners[2][0], 0.25));
        // UV 左右翻转：左下 u=0.25（原右边界），左上 u=0.0。
        assert!(near(bl.uv[0][0], 0.25));
        assert!(near(bl.uv[2][0], 0.0));
    }

    /// Tilemap 禁用/无纹理时不进提交列表（计入 skipped）；启用后进入。
    #[test]
    fn tilemap_disabled_not_collected() {
        let mut world = EntityWorld::default();
        let id = world.insert("tm", "T", EntityKind::Sprite);
        {
            let e = world.get_mut(id).unwrap();
            let mut tm = TilemapComp::default();
            tm.texture = "tiles.png".into();
            tm.enabled = false;
            e.tilemaps.push(tm);
        }
        let (list, skipped) = collect_draw_entries(&world);
        assert!(list.is_empty(), "enabled=false 的 Tilemap 不应提交");
        assert_eq!(skipped, 1);

        world.get_mut(id).unwrap().tilemaps[0].enabled = true;
        let (list, skipped) = collect_draw_entries(&world);
        assert_eq!(list.len(), 1);
        assert_eq!(skipped, 0);
        assert!(matches!(list[0].7, DrawEntry::Tilemap(_, 0)));

        // 空 tiles/全 -1 是合法 0 格：仍在列表里（不 skipped），几何展开为 0 个 quad。
        world.get_mut(id).unwrap().tilemaps[0].tiles = "-1,-1".into();
        let (list, skipped) = collect_draw_entries(&world);
        assert_eq!(list.len(), 1);
        assert_eq!(skipped, 0);
    }

    /// 同一实体挂 2 个 Tilemap：都进提交列表、各自带正确下标，且都能展开四边形。
    #[test]
    fn multiple_tilemaps_all_collected_with_index_and_quads() {
        let mut world = EntityWorld::default();
        let id = world.insert("tm", "T", EntityKind::Sprite);
        {
            let e = world.get_mut(id).unwrap();
            for tiles in ["0,1", "2,3"] {
                let mut tm = TilemapComp::default();
                tm.texture = "tiles.png".into();
                tm.tile_w = 16;
                tm.tile_h = 16;
                tm.columns = 4;
                tm.rows = 1;
                tm.pixels_per_unit = 16.0;
                tm.tiles = tiles.into();
                e.tilemaps.push(tm);
            }
        }
        let (list, skipped) = collect_draw_entries(&world);
        assert_eq!(skipped, 0);
        assert_eq!(list.len(), 2, "两个启用 Tilemap 都必须提交");

        // 收集顺序即 tilemap 下标顺序；条目携带下标 0/1。
        assert!(matches!(list[0].7, DrawEntry::Tilemap(_, 0)));
        assert!(matches!(list[1].7, DrawEntry::Tilemap(_, 1)));
        assert_eq!(list[0].4, 1); // 精灵占 0，tilemap0 = 1
        assert_eq!(list[1].4, 2);

        // 每个 Tilemap 都能独立展开成 2 个格子四边形（不依赖纹理缓存）。
        let basis = CameraBasis::front();
        for item in &list {
            let (pos, scale) = (item.5, item.6);
            if let DrawEntry::Tilemap(t, _) = &item.7 {
                let quads = tilemap2d::plan_tilemap(t, 64.0, 16.0, pos, scale, &basis);
                assert_eq!(quads.len(), 2);
            } else {
                panic!("应为 Tilemap 条目");
            }
        }
    }

    /// 多个 Tilemap 排序键（层/order/y/id）完全相同时，以 tilemap 下标稳定决胜。
    #[test]
    fn multiple_tilemaps_same_sort_key_uses_index_tiebreak() {
        let mut world = EntityWorld::default();
        let id = world.insert("tm", "T", EntityKind::Sprite);
        {
            let e = world.get_mut(id).unwrap();
            for _ in 0..3 {
                let mut tm = TilemapComp::default();
                tm.texture = "tiles.png".into();
                tm.sorting_layer = "Default".into();
                tm.order = 0;
                tm.tiles = "0".into();
                e.tilemaps.push(tm);
            }
        }
        let (mut list, _) = collect_draw_entries(&world);
        list.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.cmp(&b.1))
                .then(a.2.cmp(&b.2))
                .then(a.3.cmp(&b.3))
                .then(a.4.cmp(&b.4))
        });
        let indices: Vec<usize> = list
            .iter()
            .map(|it| match &it.7 {
                DrawEntry::Tilemap(_, i) => *i,
                _ => panic!(),
            })
            .collect();
        assert_eq!(indices, vec![0, 1, 2]);
    }

    /// 同一实体上禁用/空纹理的 Tilemap 各自计 skipped，不影响其它启用地图。
    #[test]
    fn multiple_tilemaps_skip_disabled_and_empty_texture_individually() {
        let mut world = EntityWorld::default();
        let id = world.insert("tm", "T", EntityKind::Sprite);
        {
            let e = world.get_mut(id).unwrap();
            let mut ok = TilemapComp::default();
            ok.texture = "ok.png".into();
            ok.tiles = "0".into();
            e.tilemaps.push(ok);

            let mut disabled = TilemapComp::default();
            disabled.texture = "d.png".into();
            disabled.enabled = false;
            e.tilemaps.push(disabled);

            let mut no_tex = TilemapComp::default();
            no_tex.texture = "  ".into();
            e.tilemaps.push(no_tex);
        }
        let (list, skipped) = collect_draw_entries(&world);
        assert_eq!(list.len(), 1);
        assert_eq!(skipped, 2, "禁用与空纹理各计一次 skipped");
        assert!(matches!(list[0].7, DrawEntry::Tilemap(_, 0)));
    }

    /// Sprite 与 Tilemap 共用 (layer_rank, order, entity_id) 排序：
    /// Background 瓦片排在 Default 精灵之前；同层同 order 按实体 id。
    #[test]
    fn sprite_and_tilemap_share_sort_key() {
        let mut world = EntityWorld::default();
        let a = world.insert("a", "A", EntityKind::Sprite);
        let b = world.insert("b", "B", EntityKind::Sprite);
        {
            let ea = world.get_mut(a).unwrap();
            let mut sp = SpriteComp::default();
            sp.texture = "a.png".into();
            sp.sorting_layer = "Default".into();
            ea.sprites.push(sp);

            let eb = world.get_mut(b).unwrap();
            let mut tm = TilemapComp::default();
            tm.texture = "b.png".into();
            tm.sorting_layer = "Background".into();
            eb.tilemaps.push(tm);
        }
        let (mut list, _) = collect_draw_entries(&world);
        list.sort_by(|x, y| {
            x.0.cmp(&y.0)
                .then(x.1.cmp(&y.1))
                .then(x.2.cmp(&y.2))
                .then(x.3.cmp(&y.3))
        });
        assert_eq!(list.len(), 2);
        // Background(rank0) 在前，Default(rank100) 在后。
        assert!(matches!(list[0].7, DrawEntry::Tilemap(_, _)));
        assert!(matches!(list[1].7, DrawEntry::Sprite(_)));
    }

    /// 同层同 order 内按 y 从远到近（y 大的先画），y 相同回落到实体 id。
    #[test]
    fn same_layer_sorts_sprites_by_y_far_to_near() {
        let mut world = EntityWorld::default();
        let near = world.insert("near", "Near", EntityKind::Sprite);
        let far = world.insert("far", "Far", EntityKind::Sprite);
        for (id, y) in [(near, 2.0f32), (far, 9.0f32)] {
            let e = world.get_mut(id).unwrap();
            let mut sp = SpriteComp::default();
            sp.texture = "a.png".into();
            sp.sorting_layer = "Default".into();
            e.sprites.push(sp);
            e.transform.pos = [0.0, y, 0.0];
        }
        let (mut list, _) = collect_draw_entries(&world);
        list.sort_by(|x, y| {
            x.0.cmp(&y.0)
                .then(x.1.cmp(&y.1))
                .then(x.2.cmp(&y.2))
                .then(x.3.cmp(&y.3))
        });
        assert_eq!(list.len(), 2);
        // far(y=9) 先画，near(y=2) 后画 → near 盖在 far 上。
        assert_eq!(list[0].3, far.as_u64());
        assert_eq!(list[1].3, near.as_u64());
        // 显式 order 仍优先于 y。
        world.get_mut(near).unwrap().sprites[0].order = -5;
        let (mut list, _) = collect_draw_entries(&world);
        list.sort_by(|x, y| {
            x.0.cmp(&y.0)
                .then(x.1.cmp(&y.1))
                .then(x.2.cmp(&y.2))
                .then(x.3.cmp(&y.3))
        });
        assert_eq!(list[0].3, near.as_u64());
    }

    // ── SpriteMask 几何裁剪（非 stencil / 非 CPU 像素） ──────────────────────

    /// 1×1 世界单位、pivot 左下、局部矩形 [0,1]² 的精灵。
    fn unit_sprite() -> SpriteComp {
        let mut s = SpriteComp::default();
        s.cell_w = 32;
        s.cell_h = 32;
        s.columns = 1;
        s.rows = 1;
        s.pixels_per_unit = 32.0;
        s.pivot = [0.0, 0.0];
        s
    }

    fn mask_at(cx: f32, cy: f32, sx: f32, sy: f32, outside: bool) -> SpriteMaskComp {
        let mut m = SpriteMaskComp::default();
        m.offset_x = cx;
        m.offset_y = cy;
        m.size_x = sx;
        m.size_y = sy;
        m.mode = if outside {
            SpriteMaskMode::Outside
        } else {
            SpriteMaskMode::Inside
        };
        m
    }

    /// ① inside：0.5×0.5 遮罩居中，把 1×1 quad 裁成 0.5×0.5，位置正确，UV 同步插值。
    #[test]
    fn mask_inside_clips_to_smaller_quad() {
        let basis = CameraBasis::front();
        let s = unit_sprite();
        let m = mask_at(0.5, 0.5, 0.5, 0.5, false);
        let qs = plan_quad_masked(
            &s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis, Some(&m),
        )
        .unwrap();
        assert_eq!(qs.len(), 1, "居中遮罩应保留 1 个矩形片段");
        let q = &qs[0];
        // BL=(.25,.25)，TR=(.75,.75)。
        assert!(near(q.corners[0][0], 0.25) && near(q.corners[0][1], 0.25), "BL={:?}", q.corners[0]);
        assert!(near(q.corners[2][0], 0.75) && near(q.corners[2][1], 0.75), "TR={:?}", q.corners[2]);
        // UV 随裁剪线性插值：左下 u=.25、v=.75（PNG v 向下），右上 u=.75、v=.25。
        assert!(near(q.uv[0][0], 0.25) && near(q.uv[0][1], 0.75), "BL uv={:?}", q.uv[0]);
        assert!(near(q.uv[2][0], 0.75) && near(q.uv[2][1], 0.25), "TR uv={:?}", q.uv[2]);
    }

    /// ② 遮罩完全在精灵外（inside）→ 0 个 quad。
    #[test]
    fn mask_fully_outside_yields_zero_quads() {
        let basis = CameraBasis::front();
        let s = unit_sprite();
        let m = mask_at(5.0, 0.5, 0.5, 0.5, false); // x∈[4.75,5.25]，与 [0,1] 不相交
        let qs = plan_quad_masked(
            &s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis, Some(&m),
        )
        .unwrap();
        assert!(qs.is_empty(), "完全不相交时必须 0 quad，实际 {}", qs.len());
    }

    /// ③ outside：精灵完全落在遮罩内 → 整块不画（0 quad）；完全在外则整块保留。
    #[test]
    fn mask_outside_fully_inside_is_hidden() {
        let basis = CameraBasis::front();
        let s = unit_sprite();
        // 遮罩 2×2 覆盖整个精灵 [0,1]²。
        let m = mask_at(0.5, 0.5, 2.0, 2.0, true);
        let qs = plan_quad_masked(
            &s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis, Some(&m),
        )
        .unwrap();
        assert!(qs.is_empty(), "outside 完全包含时应不画，实际 {}", qs.len());

        // 遮罩在远处：源完全在外，整块保留（1 quad，尺寸不变）。
        let m_far = mask_at(5.0, 0.5, 0.5, 0.5, true);
        let qs = plan_quad_masked(
            &s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis, Some(&m_far),
        )
        .unwrap();
        assert_eq!(qs.len(), 1);
        assert!(near(qs[0].corners[2][0], 1.0) && near(qs[0].corners[2][1], 1.0));
    }

    /// ③b outside 中心挖洞：1×1 源被切成左/右通高 + 下中/上中共 4 片，
    /// 且没有任何一片覆盖洞心 (.5,.5)。
    #[test]
    fn mask_outside_center_hole_splits_into_four_pieces() {
        let basis = CameraBasis::front();
        let s = unit_sprite();
        let m = mask_at(0.5, 0.5, 0.5, 0.5, true); // 洞 x/y∈[.25,.75]
        let qs = plan_quad_masked(
            &s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis, Some(&m),
        )
        .unwrap();
        assert_eq!(qs.len(), 4, "中心洞应切成 4 个矩形片段，实际 {}", qs.len());
        let rect = |i: usize| -> (f32, f32, f32, f32) {
            (
                qs[i].corners[0][0],
                qs[i].corners[0][1],
                qs[i].corners[2][0],
                qs[i].corners[2][1],
            )
        };
        // 左通高 / 右通高 / 下中 / 上中。
        let expected = [
            (0.0, 0.0, 0.25, 1.0),
            (0.75, 0.0, 1.0, 1.0),
            (0.25, 0.0, 0.75, 0.25),
            (0.25, 0.75, 0.75, 1.0),
        ];
        for (i, e) in expected.iter().enumerate() {
            let r = rect(i);
            assert!(
                near(r.0, e.0) && near(r.1, e.1) && near(r.2, e.2) && near(r.3, e.3),
                "piece {i}={r:?} expected {e:?}"
            );
        }
        // 洞心不被任何片段覆盖。
        for q in &qs {
            let (x0, y0, x1, y1) = (
                q.corners[0][0],
                q.corners[0][1],
                q.corners[2][0],
                q.corners[2][1],
            );
            let covers = x0 <= 0.5 && 0.5 <= x1 && y0 <= 0.5 && 0.5 <= y1;
            assert!(!covers, "洞心 (.5,.5) 不应被片段覆盖：{q:?}");
        }
    }

    /// ④ enabled=false 与无遮罩行为一致（回归）：quad 数与四角完全相同。
    #[test]
    fn mask_disabled_matches_no_mask() {
        let basis = CameraBasis::front();
        let s = unit_sprite();
        let none = plan_quad(&s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis).unwrap();

        let mut m = mask_at(0.5, 0.5, 0.5, 0.5, false);
        m.enabled = false;
        let disabled = plan_quad_masked(
            &s, 32.0, 32.0, [0.0; 3], [1.0; 3], &basis, Some(&m),
        )
        .unwrap();
        assert_eq!(disabled.len(), none.len());
        for (a, b) in disabled.iter().zip(none.iter()) {
            assert_eq!(a.corners, b.corners);
            assert_eq!(a.uv, b.uv);
        }
    }

    /// 收集阶段：启用的遮罩随 Sprite 条目带出；禁用遮罩不带（等价无遮罩）。
    #[test]
    fn collect_carries_enabled_mask_only() {
        let mut world = EntityWorld::default();
        let id = world.insert("m", "M", EntityKind::Sprite);
        {
            let e = world.get_mut(id).unwrap();
            let mut sp = SpriteComp::default();
            sp.texture = "a.png".into();
            e.sprites.push(sp);
            e.masks2d.push(mask_at(0.5, 0.5, 0.5, 0.5, false));
        }
        let (list, _) = collect_draw_entries(&world);
        assert_eq!(list.len(), 1);
        assert!(list[0].8.is_some(), "启用遮罩必须随条目带出");

        world.get_mut(id).unwrap().masks2d[0].enabled = false;
        let (list, _) = collect_draw_entries(&world);
        assert!(list[0].8.is_none(), "禁用遮罩不应带出");
    }

    // ── 非 PNG 贴图链路（2026-12-16 收口）──────────────────────────
    //
    // 2D 贴图原先只走 `load_png`，`.jpg/.bmp/.tga` 直接被拒。以下三条钉住
    // 「引擎侧真的能解出像素」+「解不出时返回 None 而不是造一张空白图」。

    fn tmp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("becf-tex-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    /// 1×1 24 位 BMP，像素为纯红（BGR 存的是 0,0,255）。
    fn one_px_bmp_rgb(r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"BM");
        v.extend_from_slice(&58u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&54u32.to_le_bytes());
        v.extend_from_slice(&40u32.to_le_bytes());
        v.extend_from_slice(&1i32.to_le_bytes());
        v.extend_from_slice(&1i32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&24u16.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&4u32.to_le_bytes());
        v.extend_from_slice(&2835u32.to_le_bytes());
        v.extend_from_slice(&2835u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&[b, g, r, 0]);
        v
    }

    /// 1×1 32 位未压缩 TGA（BGRA，顶向下）。
    fn one_px_tga_bgra(b: u8, g: u8, r: u8, a: u8) -> Vec<u8> {
        let mut v = vec![0u8; 18];
        v[2] = 2;
        v[12..14].copy_from_slice(&1u16.to_le_bytes());
        v[14..16].copy_from_slice(&1u16.to_le_bytes());
        v[16] = 32;
        v[17] = 0x20;
        v.extend_from_slice(&[b, g, r, a]);
        v
    }

    #[test]
    fn load_texture_reads_bmp_and_tga_pixels() {
        let bmp = tmp_file("one.bmp", &one_px_bmp_rgb(255, 0, 0));
        let t = load_texture(bmp.to_str().unwrap()).expect("BMP 应能解出");
        assert_eq!((t.width, t.height), (1, 1));
        assert_eq!(&t.rgba[0..4], &[255, 0, 0, 255], "BMP 红色像素");

        let tga = tmp_file("one.tga", &one_px_tga_bgra(0, 0, 255, 128));
        let t = load_texture(tga.to_str().unwrap()).expect("TGA 应能解出");
        assert_eq!((t.width, t.height), (1, 1));
        assert_eq!(&t.rgba[0..4], &[255, 0, 0, 128], "TGA 红色 + alpha 128");

        let _ = std::fs::remove_file(bmp);
        let _ = std::fs::remove_file(tga);
    }

    /// 扩展名写 `.png`、内容其实是 BMP：按字节解，不能报「不是 PNG」。
    #[test]
    fn load_texture_trusts_bmp_magic_over_extension() {
        let p = tmp_file("liar.png", &one_px_bmp_rgb(0, 255, 0));
        let t = load_texture(p.to_str().unwrap()).expect("应按 BMP 解出");
        assert_eq!(&t.rgba[0..4], &[0, 255, 0, 255]);
        let _ = std::fs::remove_file(p);
    }

    /// 解不出必须返回 None（由调用方计入 `missing=`），不许伪造空白纹理。
    #[test]
    fn load_texture_returns_none_for_unsupported_and_garbage() {
        let p = tmp_file("bad.tga", b"not a tga at all");
        assert!(load_texture(p.to_str().unwrap()).is_none());
        let _ = std::fs::remove_file(p);

        let p = tmp_file("bad.gif", b"GIF89a....");
        assert!(load_texture(p.to_str().unwrap()).is_none());
        let _ = std::fs::remove_file(p);

        assert!(load_texture("assets/definitely-missing.bmp").is_none());
    }
}
