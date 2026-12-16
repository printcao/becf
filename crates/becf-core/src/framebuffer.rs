//! 软件帧缓冲：统一承载 2D 图元与 3D 光栅化结果。
//! 像素格式 0x00RRGGBB（与 softbuffer 的 XRGB8888 直接兼容）。

use crate::color::{self, Color};
use crate::math::{Mat4, Rect, Vec2, Vec3};
use crate::raster_ext::{ExtRaster, GpuRaster, RfFrame, RfStats};

/// 诊断开关：`BECF_L_DUMP_CPU_COMP=1` 时每次 GPU 回读打印一行 CPU 合成计数。
/// 默认关闭（OnceLock，仅首次读环境变量），不影响正常路径。
static CPU_COMP_DUMP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// 帧结束呈现上下文（供 C 组接 `SwapBuffers` 与 GPU HUD 纹理四边形）。
///
/// 只带呈现所需的最小信息：目标窗口句柄、客户区尺寸、最终像素是否仍在 GPU，
/// 以及本帧 CPU 合成量（G6.1 反证基线）。`pixels_on_gpu` 由直显后端按实际情况
/// 传入：当前“隐藏 GL 窗口渲染 → CPU 回读 → softbuffer”路径恒为 `false`；
/// C 组直显落地、最终帧不再回读时置 `true`。
#[derive(Clone, Copy, Debug)]
pub struct PresentCtx {
    /// 目标窗口句柄（Win32 HWND；未知时为 0）。
    pub hwnd: usize,
    /// 客户区宽（物理像素）。
    pub width: u32,
    /// 客户区高（物理像素）。
    pub height: u32,
    /// 最终画面是否仍驻留 GPU（可直接 SwapBuffers / 纹理四边形呈现）。
    pub pixels_on_gpu: bool,
    /// 本帧 CPU 写进最终帧缓冲的像素总数（回读 + 2D/HUD；按实际写入累加）。
    pub cpu_composited_pixels: u64,
    /// 其中 GPU/外部 `end_frame` 经 CPU 指针回读合成的像素数。
    pub cpu_readback_pixels: u64,
    /// 其中 2D/HUD 图元实际写入的目标像素数。
    pub hud_composited_pixels: u64,
    /// 帧序号（每次 `clear` 自增），便于与抓帧/日志对齐。
    pub frame_seq: u64,
}

/// 独立 HUD 层的一个 2D 元素（屏幕坐标，单位像素；颜色 `0x00RRGGBB`）。
///
/// 仅在 [`Framebuffer::set_hud_layer_enabled`] 开启后由
/// [`Framebuffer::record_hud_element`] 收集；默认关闭时不产生任何分配或像素写入。
/// 贴图元素的 `pixels` 为裸 RGBA（`0x00RRGGBB`，与帧缓冲同序），其生命周期仅在
/// 当前帧内有效（调用方须在帧结束/[`Framebuffer::clear`] 前消费），与
/// `RasterCmd.tex` 的裸指针约定一致；`texture_id` 供 C 组映射到已上传的 GPU 纹理。
#[derive(Clone, Debug)]
pub enum HudElement {
    /// 实心/半透明矩形（x,y 为左上角，w,h 为尺寸）。
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: Color,
        alpha: u8,
    },
    /// 文字逻辑元素（字形光栅化/字体图集由 A/C 组在 GPU 侧完成，此处只上报文本）。
    Text {
        x: f32,
        y: f32,
        text: String,
        size: f32,
        color: Color,
        alpha: u8,
    },
    /// 贴图/精灵：屏幕目标矩形 + 源 UV + 可选 CPU 源像素与 GPU 纹理 id。
    Sprite {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        texture_id: u32,
        pixels: *const u32,
        tex_w: u32,
        tex_h: u32,
        u0: f32,
        v0: f32,
        u1: f32,
        v1: f32,
        color: Color,
        alpha: u8,
    },
}

// 注：Sprite.pixels 为帧内有效的裸指针；Framebuffer 本身因 `Box<dyn GpuRaster>`
// （无 Send 约束）已是 !Send，故这里不额外实现 Send。

/// G6.1 过渡钩子：一个"字体图集/精灵四边形"（屏幕像素坐标、左上原点）。
///
/// 与 [`HudElement`] 的区别：`HudElement` 是**逻辑**上报（带 `text: String`、
/// 未绑定图集）；`UiQuad` 是**已选定图集区域**的最终几何，消费者只需按序把
/// 四边形贴到屏幕上（GPU 或 CPU 皆可）。
///
/// `rgb`/`alpha` 分开而不是打包 u32：与原作 `ctx.fillStyle` + `globalAlpha`
/// （`src/ui/*.js`）的两段式写入一一对应，避免消费者再解包。
#[derive(Clone, Copy, Debug)]
pub struct UiQuad {
    /// 目标矩形（左上角 + 尺寸，像素，左上原点）。
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// 图集 UV（0..1，v 向下为正，与 `hud_overlay_rgba` 的行序一致）。
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    /// 乘法着色（白 = 原样）。
    pub rgb: [u8; 3],
    /// 0..=255，0 表示整块跳过。
    pub alpha: u8,
}

pub struct Framebuffer {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u32>,
    depth: Vec<f32>,
    clip: Rect,
    /// 每三角形/每层的深度加性偏置（1/w 空间，正值让本层更容易通过测试）。
    /// 用于共面装饰层（壁炉石块/书页）按层序消除 z-fighting。
    depth_bias: f32,
    /// 相对深度容差（乘当前 inv）：共面/近共面时让后画的层确定性胜出。
    depth_slop: f32,
    /// 外部（C++）光栅后端；None 时走 Rust 基准实现。
    ext: Option<ExtRaster>,
    ext_pending: bool,
    ext_frames: u64,
    ext_last: RfStats,
    /// GPU 光栅后端（进程内、裁剪空间三角形流）；None 时由 Rust/C++ 后端负责。
    gpu: Option<Box<dyn crate::raster_ext::GpuRaster>>,
    gpu_pending: bool,
    gpu_frames: u64,
    gpu_last: RfStats,
    /// GPU 帧内致命错误（如 device lost），由应用每帧 take 走并上报/回退。
    gpu_fatal: Option<String>,
    /// 是否允许在无 GPU/外部后端时走 CPU 软件光栅。默认 true（离线测试与显式
    /// `BECF_RENDER_BACKEND=rust` 诊断需要）。GPU-only 启动路径（M 线）应在
    /// 选定 gl/vk 后调用 `set_cpu_render_allowed(false)`，
    /// 使 UV 段在 GPU 缺失时显式报错并跳过，而不是静默用 CPU 出图。
    cpu_render_allowed: bool,
    /// UV 段因 GPU/外部后端缺失且禁止 CPU 回退而被跳过的粘性错误（take 后清空）。
    uv_block_error: Option<String>,
    /// 当前提交用的 mvp 是否为正交投影（`w` 恒为 1）。
    /// 正交下 `1/w` 对所有顶点都是 1，深度全等 → 深度比较（越大越近、初值 0）里
    /// 先画的天空（depthWrite=true）会把之后所有网格/精灵整块剔掉，表现为"只有天空"。
    /// 因此正交时后端必须改用裁剪 z 造深度，见 [`crate::raster_ext::GpuRaster::set_ortho_projection`]。
    proj_ortho: bool,
    /// 下一批三角形是否开深度测试（2D 精灵段显式关掉）。`begin` 会重置 GL 状态，
    /// 所以在 [`Self::gpu_begin_if_needed`] 里按本字段重新下发。
    depth_test_on: bool,
    /// 多线程分块光栅：开启后 3D 三角先入队，flush 时按 y 带并行光栅。
    mt_enabled: bool,
    mt_threads: usize,
    /// 延迟三角命令队列（仅 Rust 后端、mt_enabled 时使用）。
    queue: Vec<RasterCmd>,
    /// early-z 计数（最近一次 flush）：三角形内像素 / 通过深度 / 实际采样。
    ez_tested: u64,
    ez_passed: u64,
    ez_sampled: u64,
    /// 最近一次 flush 墙钟 ms 与像素哈希（确定性核对）。
    mt_flush_ms: f32,
    mt_pixel_hash: u64,
    /// G 线抓帧钩子；None 时不记录（关闭零分配，热路径仅一个空判断）。
    node_trace: Option<NodeWriteTrace>,
    /// 当前 3D 节点 id；由 engine 在每次 draw_node/mesh 前后经 set_trace_node 设置。
    /// 入队三角时快照进 RasterCmd，避免延迟 flush 时节点已切换造成串号。
    trace_current_node: u32,
    /// 本帧由 CPU 实际写进最终帧缓冲的目标像素数（按写入点精确累加，非估算）。
    /// 口径：GPU/外部整帧回读拷贝（flush_gpu/flush_external）+ 2D/HUD 立即绘制
    /// + 世界缓冲 CPU 放大（blit_scaled_opaque）。每帧 `clear` 末尾归零；
    /// `clear` 开头先 flush 上一帧，故不会清掉上一帧的回读计数。
    /// 注意：CPU 3D 软件光栅（`BECF_RENDER_BACKEND=rust`，仅离线诊断）的三角像素
    /// 不在此计数内——G6.1 下它不是最终呈现路径，其工作量由 ez_sampled 等诊断字段反映。
    cpu_composited_pixels: u64,
    /// 其中：GPU/外部 `end_frame` 经 CPU 指针回读合成的像素数（整帧回读时 = W*H）。
    cpu_readback_pixels: u64,
    /// 其中：2D/HUD 图元（put/blend/blend_span/add_span/rect_a）实际写入的目标像素数
    /// （alpha=0、裁剪外、透明键跳过均不计）。
    hud_composited_pixels: u64,
    /// 帧序号（每次 clear 自增），供 PresentCtx 与抓帧/日志对齐。
    frame_seq: u64,
    /// 可选呈现钩子；None（默认）时帧结束路径不构造上下文、不调用，行为零变化。
    present_hook: Option<Box<dyn FnMut(&PresentCtx)>>,
    /// 独立 HUD 层开关。默认 false：HUD 仍走既有 fb 直写，行为不变；
    /// 仅显式 `set_hud_layer_enabled(true)` 后，record_* 才只上报不写像素。
    hud_layer_enabled: bool,
    /// 独立 HUD 层元素（仅开启时由 record_hud_element 追加；clear 时清空）。
    hud_elements: Vec<HudElement>,
    /// C18：HUD 独立透明离屏层（straight-alpha，打包 `0xAARRGGBB`）。
    /// 仅在 [`Framebuffer::begin_hud_overlay`] 与 `end_hud_overlay` 之间，把
    /// put/blend/blend_span/rect_a/add_span 重定向到这里：不写主帧 `pixels`、
    /// 不计 hud/cpu 合成。帧末由 app 上传 GPU 四边形（直显）或回贴主帧（capture/CPU）。
    /// 注意：这是“CPU 光栅到独立 HUD 缓冲 + GPU 纹理上屏”的中间态，不是 G6.1
    /// 终态（字体图集/矢量 GPU 图元）；`hud_overlay_writes` 如实记录其像素工作量。
    hud_overlay: Vec<u32>,
    /// 当前是否处于 HUD overlay 重定向区间（engine `draw_screen` 内）。
    hud_overlay_active: bool,
    /// 本帧写入 HUD overlay 的像素数（含 overdraw）；独立于 hud_composited_pixels。
    hud_overlay_writes: u64,
    /// G6.1 过渡钩子：HUD/UI 的**矢量四边形批次**（字体图集逐字 quad）。
    /// 只收集、不上屏：编辑器线把 HUD 从"CPU 逐像素 + 一张 quad"改成
    /// "字体图集 + 逐 quad"时，往 [`Framebuffer::ui_batch`] 里 push 即可；
    /// 消费者未接之前，既有 `hud_overlay`(RGBA) 仍是唯一上屏通道，行为零变化。
    /// 每帧 `clear` 清空（与 `hud_elements` 同生命周期）。
    ui_quads: Vec<UiQuad>,
    /// C18：直显（GPU 驻留、不回读）帧里 CPU 仍写进 `pixels` 但不会上屏的像素数。
    /// 这些写入不计入 `cpu_composited_pixels/hud_composited_pixels`（最终帧由 GPU
    /// 呈现），但单独披露，避免把“CPU 仍在光栅”伪装成零成本。每帧 clear 归零。
    cpu_offscreen_pixels: u64,
    /// G6.1 直显会话开关（默认 false）。true 时 `flush_gpu` 不调用 `end_frame`，
    /// 因而不做 glReadPixels/composite_readback 整帧回读，`cpu_readback_pixels` 不增加；
    /// 最终像素驻留 GPU，`pixels` 内容不保证有效、禁止用于 capture。会话级，不随 clear 重置。
    direct_present: bool,
    /// softbuffer/CPU-chrome 诊断：true 时 2D 三角（文字/顶点色四边形）跳过 GPU/外部
    /// 光栅队列，直接走 CPU 逐像素光栅。仅由引擎在非直显的 chrome/UI 阶段临时打开，
    /// 3D 场景阶段必须关闭。默认 false（行为不变）。
    cpu_2d_force: bool,
    /// capture 离屏锁定（默认 false）。true 时禁止开启 direct（`--capture` 必须回读）。
    capture_locked: bool,
    /// `pixels` 当前是否持有有效帧。普通 clear/回读成功后置 true；直显不回读
    /// （[`resolve_gpu(false)`] 或直显 clear）后置 false。capture/CPU 读回前必须检查，
    /// 禁止把直显帧的陈旧/未初始化 `pixels` 当抓帧结果。
    pixels_valid: bool,
    /// 最近一次 GPU `end_frame`（含 glReadPixels/拷贝回读）墙钟 ms；直显提交不回读时为 0。
    gpu_readback_ms: f32,
    /// ⑤ overlay 诊断：是否启用（BECF_OVERLAY_DUMP=1/目录，或触发文件存在后武装）。
    overlay_dump_on: bool,
    /// ⑤ 输出目录（默认 `<cwd|exe>/logs`）。
    overlay_dump_dir: String,
    /// ⑤ 触发文件：存在后才开始抓（拖视角时再创建）；None 表示立即抓。
    overlay_dump_trigger: Option<String>,
    /// ⑤ 剩余待抓帧数（武装后每写一帧减一）。
    overlay_dump_frames_left: u32,
    /// ⑤ 已武装但尚未落盘的 overlay 快照（下一帧 clear 前写，因 clear 会 fill(0)）。
    overlay_dump_pending: Option<(u64, Vec<u32>)>,
    /// 临时：pixels_valid 非直显置 true 的 backtrace 限流计数（BECF_FRAME_LOG!=0）。
    valid_true_bt_count: u32,
    /// 临时：resolve_gpu(true) 在直显会话被调用的告警限流计数。
    resolve_readback_violation_count: u32,
    /// 临时：composite 在 pixels 无效时被调用的告警限流计数。
    composite_invalid_count: u32,
}

/// 一条已投影、可在任意 y 带内光栅的三角命令。
/// 所有顶点属性在入队时固化，flush 时不再访问调用方内存（纹理用裸指针，
/// 仅在 flush 期间有效——调用方保证纹理存活到 flush 返回）。
struct RasterCmd {
    ax: f32, ay: f32, ainv: f32,
    bx: f32, by: f32, binv: f32,
    cx: f32, cy: f32, cinv: f32,
    x0: i32, x1: i32, y0: i32, y1: i32,
    inv_area: f32,
    ca: u32, cb: u32, cc: u32,
    ua: f32, va: f32, ub: f32, vb: f32, uc: f32, vc: f32,
    tex: *const crate::texture::Texture,
    tint: u32,
    /// UV 三角（kind=1/3）是否使用逐顶点色 `ca/cb/cc` 做三角形内重心插值。
    /// false（默认）时使用常量 `tint`（旧 `tri_world_uv` 语义，ca/cb/cc 为 0）。
    uv_vc: bool,
    /// 1.0=不透明（写深度）；<1=半透明混合且不写深度。
    alpha: f32,
    /// 该三角入队时的深度偏置（快照，避免跨节点串扰）。
    bias: f32,
    /// 0=Gouraud 不透明；1=UV 贴图；2=Gouraud 半透明；3=加法 UV 贴图。
    kind: u8,
    /// 入队时快照的节点 id（G 线写入追踪）；未开启追踪时不被读取。
    node_id: u32,
}

// 纹理在整帧 flush 期间由调用方保证存活且不可变，工作线程只做只读采样。
unsafe impl Send for RasterCmd {}
unsafe impl Sync for RasterCmd {}

#[inline]
fn bl(under: Color, over: Color, alpha: u8) -> Color {
    if alpha == 0 {
        return under;
    }
    if alpha == 255 {
        return over;
    }
    let a = alpha as u32;
    let ia = 255 - a;
    let r = (((over >> 16) & 0xFF) * a + ((under >> 16) & 0xFF) * ia) / 255;
    let g = (((over >> 8) & 0xFF) * a + ((under >> 8) & 0xFF) * ia) / 255;
    let b = ((over & 0xFF) * a + (under & 0xFF) * ia) / 255;
    (r << 16) | (g << 8) | b
}

/// 加法混合（GLOW）：`dst = clamp(dst + src_rgb * coverage/255)`。
///
/// 对应 GL 直 alpha 贴图的 `glBlendFunc(GL_SRC_ALPHA, GL_ONE)`（源色按 alpha 加权后相加）。
/// 原作预乘图集在纯 GLOW（`vAlpha=0`）时方程退化为 `GL_ONE,GL_ONE`
/// （`refs/engine-main/src/fx/glsl.js:3-5,52`、`fx/particles.js:118-120`）；
/// 本引擎的 Kenney 贴图是直 alpha PNG（`docs/assets-catalogue.md:333-346`），
/// 故必须先乘 coverage，避免柔边出现硬亮边。
#[inline]
fn add_bl(under: Color, src: Color, coverage: u8) -> Color {
    if coverage == 0 {
        return under;
    }
    let a = coverage as u32;
    let add = |shift: u32| -> u32 {
        let dst = (under >> shift) & 0xFF;
        let s = ((src >> shift) & 0xFF) * a / 255;
        (dst + s).min(255)
    };
    let r = add(16);
    let g = add(8);
    let b = add(0);
    (r << 16) | (g << 8) | b
}

/// 临时帧级诊断开关：`BECF_FRAME_LOG=0` 关闭，其余（含未设置）默认开启，
/// 与 app.rs `[fr]` 日志口径一致。
fn frame_log_enabled() -> bool {
    std::env::var("BECF_FRAME_LOG")
        .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
        .unwrap_or(true)
}

/// ⑤ 最小 RGBA8 PNG 编码器（color type 6，8-bit）。
/// 手写 zlib stored deflate + CRC32/Adler32，不引入新依赖；仅诊断 dump 使用。
fn encode_rgba_png(width: u32, height: u32, rgba: &[u32]) -> Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    let expected = w.checked_mul(h);
    if expected != Some(rgba.len()) || w == 0 || h == 0 {
        return Err(format!("RGBA 像素数 {} 与 {width}x{height} 不符", rgba.len()));
    }
    // 每行前置 filter=0；像素按 R,G,B,A 展开。
    let row_bytes = w * 4;
    let mut raw = Vec::with_capacity(h * (row_bytes + 1));
    for y in 0..h {
        raw.push(0u8);
        let base = y * w;
        for x in 0..w {
            let p = rgba[base + x];
            raw.push(((p >> 16) & 0xFF) as u8);
            raw.push(((p >> 8) & 0xFF) as u8);
            raw.push((p & 0xFF) as u8);
            raw.push(((p >> 24) & 0xFF) as u8);
        }
    }

    // zlib 流：CMF=0x78 FLG=0x01（无预设字典、最快），随后 stored 块。
    let mut zlib = Vec::with_capacity(raw.len() + raw.len() / 65535 * 5 + 10);
    zlib.push(0x78);
    zlib.push(0x01);
    let mut adler = 1u32;
    for chunk in raw.chunks(65535) {
        let last = chunk.len() < 65535;
        zlib.push(if last { 1 } else { 0 });
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
        adler = adler32_update(adler, chunk);
    }
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut out = Vec::with_capacity(raw.len() + 64);
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    png_write_chunk(&mut out, b"IHDR", &ihdr);
    png_write_chunk(&mut out, b"IDAT", &zlib);
    png_write_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn png_write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32_update(0xFFFF_FFFF, kind);
    let crc = crc32_update(crc, data) ^ 0xFFFF_FFFF;
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { 0xEDB8_8320 ^ (crc >> 1) } else { crc >> 1 };
        }
    }
    crc
}

/// Adler-32 增量更新。
///
/// **坑（2026-12-15 修）**：旧实现每次调用都把 `b` 归零，只有「整个流一次喂完」
/// （< 64KB，即小图）才对；一旦走 `chunks(65535)` 多块，adler 就错，写出的 PNG
/// 用 PIL/zlib 解会报 `incorrect data check`。改成从打包值里取出 `a`/`b` 继续累加。
fn adler32_update(mut s: u32, data: &[u8]) -> u32 {
    let mut a = s & 0xFFFF;
    let mut b = s >> 16;
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    s = (b << 16) | a;
    s
}

/// C18：把源色 `src_rgb`（`0x00RRGGBB`）以源 alpha `src_a` 做 straight-alpha
/// source-over，写入目标 `dst`（`0xAARRGGBB`，alpha 在最高字节）。
///
/// 与 [`bl`] 不同：HUD 离屏层初始透明（alpha=0），必须维护目标 alpha 并在
/// 合成后反预乘 RGB，否则半透明 HUD 叠到 GPU 3D 上时边缘会发黑/发暗。
/// 返回打包后的 `0xAARRGGBB`。纯函数，供单测覆盖。
#[inline]
pub fn overlay_over(dst: Color, src_rgb: Color, src_a: u8) -> Color {
    let sa = src_a as u32;
    if sa == 0 {
        return dst;
    }
    let da = (dst >> 24) & 0xFF;
    if sa == 255 {
        return (255u32 << 24) | (src_rgb & 0x00FF_FFFF);
    }
    let out_a = sa + da * (255 - sa) / 255;
    if out_a == 0 {
        return 0;
    }
    let sr = (src_rgb >> 16) & 0xFF;
    let sg = (src_rgb >> 8) & 0xFF;
    let sb = src_rgb & 0xFF;
    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;
    // 预乘形式：src*sa + dst*da*(1-sa/255)，再除以 out_a 反预乘。
    let inv = 255 - sa;
    let r = (sr * sa + dr * da * inv / 255) / out_a;
    let g = (sg * sa + dg * da * inv / 255) / out_a;
    let b = (sb * sa + db * da * inv / 255) / out_a;
    (out_a << 24) | (r << 16) | (g << 8) | b
}

/// 单位法线快速归一化：上游（模型焊接法线 / 三角面法线）已保证长度为 1 时，
/// 直接返回，跳过 `sqrt` 与三次除法。第 21 轮性能：反向壳描边每三角对 3 个
/// 顶点法线各做一次无条件 `normalized()`（约 36 万次 sqrt/帧），而这些法线
/// 在 `model_runtime` 已归一化。长度平方偏离 1 超过 `1e-6`（长度误差约 5e-7，
/// 远小于描边像素宽度的视觉阈值）才走完整归一化；零向量仍由 `normalized`
/// 内部的 `l > 1e-6` 分支返回 `Vec3::ZERO`，行为不变。
#[inline]
fn normalize_unit(v: Vec3) -> Vec3 {
    let l2 = v.x * v.x + v.y * v.y + v.z * v.z;
    if (l2 - 1.0).abs() <= 1e-6 {
        v
    } else {
        v.normalized()
    }
}

/// HUD overlay u32→RGBA8 转换计时开关（进程内缓存，避免每帧读环境变量）。
fn hud_conv_prof_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("BECF_MODEL_PROF").is_some())
}

/// 累计 HUD 转换耗时，每 60 次输出一次均值（仅在 `BECF_MODEL_PROF=1` 时调用）。
fn hud_conv_record(ns: u64) {
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static SUM_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let c = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let s = SUM_NS.fetch_add(ns, std::sync::atomic::Ordering::Relaxed) + ns;
    if c % 60 == 0 {
        eprintln!(
            "[hudconv] calls={} avg_ms={:.3}",
            c,
            s as f64 / c as f64 / 1e6
        );
    }
}

/// 按屏幕重心坐标插值三个顶点色（`0x00RRGGBB`），返回 0..255 的 f32 通道。
///
/// 口径与既有 Gouraud 路径（[`Framebuffer::tri_clip_g`]、`raster_band` 的
/// kind=0/2）完全一致：颜色用屏幕重心权重 `w0/w1/w2`，不做 1/w 透视校正；
/// UV 仍由调用方按透视正确公式插值。四舍五入到整数通道，保证三顶点同色时
/// 结果与“整数平均/常量 tint”逐位相同（避免浮点截断把 64 变成 63）。
#[inline]
fn bary_rgb(c0: u32, c1: u32, c2: u32, w0: f32, w1: f32, w2: f32) -> (f32, f32, f32) {
    let (r0, g0, b0) = color::channels(c0);
    let (r1, g1, b1) = color::channels(c1);
    let (r2, g2, b2) = color::channels(c2);
    let mix = |x0: u8, x1: u8, x2: u8| -> f32 {
        (x0 as f32 * w0 + x1 as f32 * w1 + x2 as f32 * w2)
            .round()
            .clamp(0.0, 255.0)
    };
    (mix(r0, r1, r2), mix(g0, g1, g2), mix(b0, b1, b2))
}

/// 三顶点色的整数算术平均（仅外部 C++ renderflow FFI 无逐顶点色 ABI 时的退化；
/// Rust CPU/MT 光栅不再使用平均，而走 [`bary_rgb`] 三角形内插值）。
#[inline]
fn avg_vertex_rgb(a: u32, b: u32, c: u32) -> u32 {
    let ch = |x: u32, sh: u32| (x >> sh) & 0xFF;
    let r = (ch(a, 16) + ch(b, 16) + ch(c, 16)) / 3;
    let g = (ch(a, 8) + ch(b, 8) + ch(c, 8)) / 3;
    let bl = (ch(a, 0) + ch(b, 0) + ch(c, 0)) / 3;
    (r << 16) | (g << 8) | bl
}

/// 非 3D 节点写入（HUD/UI/位图 blit/整屏放大）的归属哨兵。
///
/// 与初始背景 `u32::MAX` 区分：`MAX` 表示“清屏/从未被节点写过”，
/// `TRACE_NODE_2D` 表示“被 2D 覆盖层写过”。G 线可据此把 UI 覆盖与 3D 节点
/// 区分开，避免把 HUD 最后一次覆盖误记成某个 3D 节点。
pub const TRACE_NODE_2D: u32 = u32::MAX - 1;

/// G 线诊断：逐像素“最后写入者节点 id + 写入层数 + 相邻不同节点对计数”。
///
/// 仅在显式 [`Framebuffer::begin_node_trace`] 后分配；默认 `None`，正常渲染
/// 不做任何 Vec/HashMap 分配，热路径只剩一个可预测的 `Option`/空指针判断。
///
/// # MT 说明
/// 多线程光栅时每个 y 带使用独立的 `NodeWriteTrace` 分片（见
/// [`Framebuffer::flush_queue`]），join 后用 [`NodeWriteTrace::merge_band`]
/// 合并，避免多个 worker 并发写同一个 `HashMap`/`Vec`（数据竞争）。
#[derive(Clone, Debug, Default)]
pub struct NodeWriteTrace {
    /// 每个像素最后一次写入它的节点 id；`u32::MAX`=背景/从未写入，
    /// [`TRACE_NODE_2D`]=2D 覆盖层。
    pub writer: Vec<u32>,
    /// 每个像素被实际写色的次数（深度/alpha 判定通过且确实写色后才 +1）。
    pub layers: Vec<u16>,
    /// 相邻两次写入节点不同时，按 (min,max) 排序累加的重叠计数。
    pub pair_hits: std::collections::HashMap<(u32, u32), u64>,
    /// 本帧是否发生 GPU 整帧回读（`GpuRaster::end_frame`）。
    ///
    /// GPU 混合在显存内完成，CPU 回读只拿到最终颜色，**无法恢复逐像素节点归属**。
    /// 该计数 >0 时，`writer/layers/pair_hits` 只覆盖回读前的 CPU 写入，
    /// G 线必须把本帧的逐像素归属标为不完整（`gpu_readback=true`），不得用它冒充
    /// 完整 overlap。要真正逐节点归属需要额外的 GPU node-id 颜色附件（见报告 GAP）。
    pub gpu_readback_frames: u64,
    /// 本帧是否发生外部 C++（renderflow）整帧回读（`end_frame`）。语义同上。
    pub external_readback_frames: u64,
}

impl NodeWriteTrace {
    pub fn new(width: usize, height: usize) -> Self {
        let n = width.saturating_mul(height);
        Self {
            writer: vec![u32::MAX; n],
            layers: vec![0; n],
            pair_hits: std::collections::HashMap::new(),
            gpu_readback_frames: 0,
            external_readback_frames: 0,
        }
    }

    /// 记录一次像素写入。`pixel` 为帧缓冲线性下标；越界忽略（防御性）。
    #[inline]
    pub fn record_write(&mut self, pixel: usize, node: u32) {
        if pixel >= self.writer.len() {
            return;
        }
        let previous = self.writer[pixel];
        // 首次写入（previous==MAX 背景）或同一节点重复写都不计“跨节点重叠对”。
        if previous != u32::MAX && previous != node {
            let key = if previous < node {
                (previous, node)
            } else {
                (node, previous)
            };
            *self.pair_hits.entry(key).or_insert(0) += 1;
        }
        self.writer[pixel] = node;
        self.layers[pixel] = self.layers[pixel].saturating_add(1);
    }

    pub fn pair_vec(&self) -> Vec<(u32, u32, u64)> {
        self.pair_hits
            .iter()
            .map(|((a, b), n)| (*a, *b, *n))
            .collect()
    }

    /// 标记一次 GPU 整帧回读（无法逐像素归属）。
    #[inline]
    pub fn mark_gpu_readback(&mut self) {
        self.gpu_readback_frames = self.gpu_readback_frames.saturating_add(1);
    }

    /// 标记一次外部 C++ 后端整帧回读（无法逐像素归属）。
    #[inline]
    pub fn mark_external_readback(&mut self) {
        self.external_readback_frames = self.external_readback_frames.saturating_add(1);
    }

    /// 合并一个 MT y 带分片。
    ///
    /// `shard` 的 `writer/layers` 只覆盖该带的行（带内从第 0 行开始），
    /// 这里把 `[y0,y1)` 行拷贝到主追踪的对应全局行；`pair_hits` 是节点对计数
    /// （与像素位置无关），直接按 key 累加。各带行互不相交，因此不会互相覆盖。
    pub fn merge_band(
        &mut self,
        shard: &NodeWriteTrace,
        y0: usize,
        y1: usize,
        width: usize,
    ) {
        let rows = y1.saturating_sub(y0);
        for r in 0..rows {
            let dst = (y0 + r) * width;
            let src = r * width;
            let end = dst + width;
            self.writer[dst..end].copy_from_slice(&shard.writer[src..src + width]);
            self.layers[dst..end].copy_from_slice(&shard.layers[src..src + width]);
        }
        for (key, count) in &shard.pair_hits {
            *self.pair_hits.entry(*key).or_insert(0) += count;
        }
    }
}

impl Framebuffer {
    pub fn new(width: usize, height: usize) -> Self {
        let mut fb = Framebuffer {
            width,
            height,
            pixels: vec![0; width * height],
            depth: vec![0.0; width * height],
            clip: Rect::new(0.0, 0.0, width as f32, height as f32),
            depth_bias: 0.0,
            depth_slop: 1e-5,
            ext: None,
            ext_pending: false,
            ext_frames: 0,
            ext_last: RfStats::default(),
            gpu: None,
            gpu_pending: false,
            gpu_frames: 0,
            gpu_last: RfStats::default(),
            gpu_fatal: None,
            cpu_render_allowed: true,
            uv_block_error: None,
            proj_ortho: false,
            depth_test_on: true,
            mt_enabled: false,
            mt_threads: 1,
            queue: Vec::new(),
            ez_tested: 0,
            ez_passed: 0,
            ez_sampled: 0,
            mt_flush_ms: 0.0,
            mt_pixel_hash: 0,
            node_trace: None,
            trace_current_node: u32::MAX,
            cpu_composited_pixels: 0,
            cpu_readback_pixels: 0,
            hud_composited_pixels: 0,
            frame_seq: 0,
            present_hook: None,
            hud_layer_enabled: false,
            hud_elements: Vec::new(),
            hud_overlay: Vec::new(),
            hud_overlay_active: false,
            hud_overlay_writes: 0,
            ui_quads: Vec::new(),
            cpu_offscreen_pixels: 0,
            direct_present: false,
            cpu_2d_force: false,
            capture_locked: false,
            pixels_valid: true,
            gpu_readback_ms: 0.0,
            overlay_dump_on: false,
            overlay_dump_dir: crate::dev_dir(Some("BECF_OVERLAY_DIR"), "logs")
                .display()
                .to_string(),
            overlay_dump_trigger: None,
            overlay_dump_frames_left: 0,
            overlay_dump_pending: None,
            valid_true_bt_count: 0,
            resolve_readback_violation_count: 0,
            composite_invalid_count: 0,
        };
        fb.init_overlay_dump_env();
        fb.clear(0x000000);
        fb
    }

    /// ⑤ 解析 BECF_OVERLAY_DUMP / BECF_OVERLAY_DUMP_TRIGGER / BECF_OVERLAY_DUMP_FRAMES。
    /// 默认关闭（零开销）。`BECF_OVERLAY_DUMP=1` 立即抓前 N 帧；给目录则输出到该目录。
    /// 设了 TRIGGER 文件时，等该文件出现才武装（便于拖视角时触发）。
    fn init_overlay_dump_env(&mut self) {
        let Ok(v) = std::env::var("BECF_OVERLAY_DUMP") else {
            return;
        };
        if v == "0" || v.eq_ignore_ascii_case("false") {
            return;
        }
        self.overlay_dump_on = true;
        if !v.is_empty() && v != "1" && !v.eq_ignore_ascii_case("true") {
            self.overlay_dump_dir = v;
        }
        if let Ok(t) = std::env::var("BECF_OVERLAY_DUMP_TRIGGER") {
            if !t.is_empty() {
                self.overlay_dump_trigger = Some(t);
            }
        }
        let n = std::env::var("BECF_OVERLAY_DUMP_FRAMES")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(2)
            .max(1);
        // 有触发文件时先不武装，等文件出现；否则立即武装。
        if self.overlay_dump_trigger.is_none() {
            self.overlay_dump_frames_left = n;
        }
    }

    /// 帧首检查触发文件；出现则武装 N 帧并删除触发文件（一次性）。
    fn maybe_arm_overlay_dump(&mut self) {
        if !self.overlay_dump_on || self.overlay_dump_frames_left > 0 {
            return;
        }
        if let Some(t) = &self.overlay_dump_trigger {
            if std::path::Path::new(t).exists() {
                let n = std::env::var("BECF_OVERLAY_DUMP_FRAMES")
                    .ok()
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(2)
                    .max(1);
                self.overlay_dump_frames_left = n;
                let _ = std::fs::remove_file(t);
                eprintln!("[overlay-dump] 触发文件出现，武装 {n} 帧 -> {}", self.overlay_dump_dir);
            }
        }
    }

    /// 把上一帧 end_hud_overlay 快照落盘（必须在本帧 clear fill(0) 之前调用）。
    fn flush_overlay_dump_pending(&mut self) {
        let Some((seq, ov)) = self.overlay_dump_pending.take() else {
            return;
        };
        if self.overlay_dump_frames_left > 0 {
            self.overlay_dump_frames_left -= 1;
        }
        if ov.len() != (self.width as usize) * (self.height as usize) {
            return;
        }
        let w = self.width;
        let h = self.height;
        // 中心 50% 矩形（编辑器 3D 视口的近似；精确视口可由后续日志校正）。
        let x0 = w / 4;
        let x1 = w - w / 4;
        let y0 = h / 4;
        let y1 = h - h / 4;
        let mut center_nonzero = 0u64;
        let mut total_nonzero = 0u64;
        for y in 0..h {
            for x in 0..w {
                let a = (ov[(y * w + x) as usize] >> 24) & 0xFF;
                if a != 0 {
                    total_nonzero += 1;
                    if x >= x0 && x < x1 && y >= y0 && y < y1 {
                        center_nonzero += 1;
                    }
                }
            }
        }
        let cx = w / 2;
        let cy = h / 2;
        let center_px = ov[(cy * w + cx) as usize];
        let path = format!("{}\\overlay-f{:04}.png", self.overlay_dump_dir, seq);
        match encode_rgba_png(w as u32, h as u32, &ov) {
            Ok(png) => {
                if let Some(parent) = std::path::Path::new(&path).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match std::fs::write(&path, png) {
                    Ok(()) => eprintln!(
                        "[overlay-dump] f={seq} {w}x{h} total_a={total_nonzero} center50_a={center_nonzero} center_px=0x{center_px:08X} -> {path}"
                    ),
                    Err(e) => eprintln!("[overlay-dump] 写失败 {path}: {e}"),
                }
            }
            Err(e) => eprintln!("[overlay-dump] 编码失败 f={seq}: {e}"),
        }
    }

    /// 把当前主帧写成 PNG（验收/诊断用；`pixels` 是 XRGB8888，导出时 alpha 置 255）。
    ///
    /// 与 `--capture` 落盘用的是同一个 [`encode_rgba_png`]，因此同一帧两条路径逐字节一致。
    pub fn save_png(&self, path: &str) -> Result<(), String> {
        let mut rgba = vec![0u32; self.pixels.len()];
        for (i, &p) in self.pixels.iter().enumerate() {
            rgba[i] = 0xFF00_0000 | (p & 0x00FF_FFFF);
        }
        let png = encode_rgba_png(self.width as u32, self.height as u32, &rgba)?;
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(path, png).map_err(|e| format!("写 {path} 失败：{e}"))
    }

    /// 开启/关闭多线程分块光栅。threads 会被夹到 [1,12]；1 表示走同一套
    /// 带内光栅代码的单线程路径（用于 ST/MT 像素一致性对照）。
    pub fn set_mt(&mut self, enabled: bool, threads: usize) {
        self.mt_enabled = enabled;
        self.mt_threads = threads.clamp(1, 12);
        if !enabled {
            self.queue.clear();
        }
    }

    pub fn mt_enabled(&self) -> bool {
        self.mt_enabled && self.ext.is_none() && self.gpu.is_none()
    }

    /// 清空延迟队列（每帧 clear 时自动调用）。
    pub fn begin_queue(&mut self) {
        self.queue.clear();
        self.ez_tested = 0;
        self.ez_passed = 0;
        self.ez_sampled = 0;
    }

    pub fn ez_counters(&self) -> (u64, u64, u64) {
        (self.ez_tested, self.ez_passed, self.ez_sampled)
    }

    pub fn mt_last_ms(&self) -> f32 {
        self.mt_flush_ms
    }

    pub fn mt_pixel_hash(&self) -> u64 {
        self.mt_pixel_hash
    }

    pub fn queued_tris(&self) -> usize {
        self.queue.len()
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        if width == self.width && height == self.height {
            return;
        }
        self.width = width;
        self.height = height;
        self.pixels.resize(width * height, 0);
        self.depth.resize(width * height, 0.0);
        self.clip = Rect::new(0.0, 0.0, width as f32, height as f32);
        self.clear(0x000000);
        // 尺寸变化后旧追踪长度失效：若正在记录则按新尺寸重建（当前节点复位）。
        if self.node_trace.is_some() {
            self.node_trace = Some(NodeWriteTrace::new(width, height));
            self.trace_current_node = u32::MAX;
        }
    }

    pub fn aspect(&self) -> f32 {
        self.width as f32 / self.height.max(1) as f32
    }

    /// 设置裁剪矩形（用于滚动视图、嵌套面板）。必须 reset_clip 还原。
    pub fn set_clip(&mut self, r: Rect) {
        self.clip = Rect::new(
            r.x.max(0.0),
            r.y.max(0.0),
            (r.right().min(self.width as f32) - r.x.max(0.0)).max(0.0),
            (r.bottom().min(self.height as f32) - r.y.max(0.0)).max(0.0),
        );
    }

    pub fn reset_clip(&mut self) {
        self.clip = Rect::new(0.0, 0.0, self.width as f32, self.height as f32);
    }

    /// 挂载外部光栅后端（renderflow.dll）。挂载后 3D 三角形交给 C++ 队列，
    /// 任何 2D 直写（put/blend/rect/clear/get）前自动 flush，保证绘制顺序。
    pub fn attach_external_raster(&mut self, api: ExtRaster) {
        self.ext = Some(api);
        self.ext_pending = false;
    }

    /// 挂载 GPU 光栅后端。挂载后 3D 三角形交给 GPU（扫描转换/深度/采样/混合
    /// 全在显存里做），flush 时整帧回读进本帧像素缓冲；2D 直写前同样自动 flush。
    pub fn attach_gpu_raster(&mut self, api: Box<dyn crate::raster_ext::GpuRaster>) {
        self.gpu = Some(api);
        self.gpu_pending = false;
        self.gpu_fatal = None;
    }

    /// 当前 GPU 后端标识（未挂载为 None）。
    pub fn gpu_backend(&self) -> Option<&str> {
        self.gpu.as_ref().map(|g| g.name())
    }

    /// 本帧实际 draw call 数（运行日志用；未挂 GPU 时为 0）。
    pub fn gpu_draw_calls(&self) -> u64 {
        self.gpu.as_ref().map(|g| g.frame_draw_calls()).unwrap_or(0)
    }

    /// 适配器信息（运行日志用）。
    pub fn gpu_info_line(&self) -> Option<String> {
        self.gpu
            .as_ref()
            .and_then(|g| g.info_line())
            .map(|s| s.to_string())
    }

    /// 当前 GPU 后端短标识（`"vk"`/`"gl"`；未挂载为 None）。
    pub fn gpu_kind(&self) -> Option<&str> {
        self.gpu.as_ref().map(|g| g.kind())
    }

    /// 取出并清空 GPU 帧内致命错误（如 `VK_ERROR_DEVICE_LOST`）。
    pub fn take_gpu_fatal(&mut self) -> Option<String> {
        self.gpu_fatal.take()
    }

    /// 设置是否允许在无 GPU/外部后端时回退到 CPU 软件光栅。
    ///
    /// 显式 `BECF_RENDER_BACKEND=rust` 与离线单测保持默认 `true`；GPU-only
    /// 启动路径（becf-engine/app.rs，M 线）在确认 gl/vk 为最终后端、且初始化
    /// 失败必须退出时，应置 `false`。置 `false` 后，UV 三角形在 GPU/外部后端
    /// 缺失时不再静默走 CPU 像素循环，而是记录并跳过（见 [`Self::take_uv_block_error`]）。
    pub fn set_cpu_render_allowed(&mut self, allowed: bool) {
        self.cpu_render_allowed = allowed;
    }

    pub fn cpu_render_allowed(&self) -> bool {
        self.cpu_render_allowed
    }

    /// 取出 UV 段因“GPU 缺失且禁止 CPU 回退”而跳过的粘性错误（取后清空）。
    pub fn take_uv_block_error(&mut self) -> Option<String> {
        self.uv_block_error.take()
    }

    /// UV 提交前的静默回退守卫。返回 `true` 表示本次提交必须跳过（已记录错误）。
    /// GPU（gl/vk）或外部 C++ 后端在线时不拦截；显式 rust 诊断/测试放行。
    fn uv_cpu_blocked(&mut self, what: &str) -> bool {
        if self.gpu.is_some() || self.ext.is_some() || self.cpu_render_allowed {
            return false;
        }
        let msg = format!(
            "[render] {what}: GPU/外部后端未初始化且运行时禁止静默 CPU 回退；\
             跳过该 UV 三角形（BECF_RENDER_BACKEND=rust 仅用于离线对照，不作为最终呈现）"
        );
        if self.uv_block_error.is_none() {
            eprintln!("{msg}");
            self.uv_block_error = Some(msg);
        }
        true
    }

    pub fn gpu_frames(&self) -> u64 {
        self.gpu_frames
    }

    pub fn gpu_last_stats(&self) -> Option<RfStats> {
        if self.gpu.is_some() {
            Some(self.gpu_last)
        } else {
            None
        }
    }

    /// 落 GPU 帧：回读整帧并累加统计。
    fn flush_gpu(&mut self) {
        if !self.gpu_pending {
            return;
        }
        self.gpu_pending = false;
        if self.direct_present {
            // G6.1 直显：不调用 end_frame（GL 实现内部会 glReadPixels +
            // composite_readback 把整帧回读到 CPU）。GPU 批处理的 flush 与
            // SwapBuffers 由 C 组经 `with_raster_mut` 驱动（swap_present 等）。
            // 本帧不产生 CPU 回读：cpu_readback_pixels 不增加；pixels 内容不保证
            // 有效，禁止在 direct 模式下抓帧（capture 锁定会拒绝开启 direct）。
            self.drain_gpu_fatal();
            return;
        }
        if let Some(api) = &mut self.gpu {
            let t_read = std::time::Instant::now();
            let stats = api.end_frame(&mut self.pixels);
            self.gpu_readback_ms = t_read.elapsed().as_secs_f32() * 1000.0;
            self.gpu_last = stats;
            self.gpu_frames += 1;
            // end_frame 按整帧契约把回读结果写进 self.pixels（GL 为 glReadPixels +
            // composite_readback，整帧 W*H）。这是 CPU 回读合成点，按实际缓冲长度
            // 精确计数（非估算）；RfStats.pixels 是三角光栅像素数，可能小于回读长度，
            // 仅作对照，不用于本计数。
            let readback = self.pixels.len() as u64;
            self.cpu_readback_pixels = self.cpu_readback_pixels.saturating_add(readback);
            self.cpu_composited_pixels =
                self.cpu_composited_pixels.saturating_add(readback);
            if *CPU_COMP_DUMP.get_or_init(|| {
                std::env::var_os("BECF_L_DUMP_CPU_COMP").is_some()
            }) {
                eprintln!(
                    "[cpu-comp] frame_seq={} readback_add={} readback_total={} hud_total={} \
                     total={} fb={}x{}",
                    self.frame_seq,
                    readback,
                    self.cpu_readback_pixels,
                    self.hud_composited_pixels,
                    self.cpu_composited_pixels,
                    self.width,
                    self.height
                );
            }
            if let Some(e) = api.fatal_error() {
                // 只保留第一条致命错误，避免每帧重复刷屏；应用 take 后可再触发。
                if self.gpu_fatal.is_none() {
                    self.gpu_fatal = Some(e);
                }
            }
            // 整帧 GPU 回读：CPU 无法恢复逐节点归属，只打帧级标记（见 NodeWriteTrace）。
            if let Some(t) = self.node_trace.as_mut() {
                t.mark_gpu_readback();
            }
        }
    }

    /// 当前外部后端标识（"renderflow"）；Rust 基准时 None。
    pub fn external_backend(&self) -> Option<&str> {
        self.ext.as_ref().map(|a| a.path.as_str())
    }

    pub fn external_version(&self) -> Option<u32> {
        self.ext.as_ref().map(|a| a.version)
    }

    /// 最近一次 flush 的 C++ 统计（三角数/像素数/耗时/线程数）。
    pub fn external_last_stats(&self) -> Option<RfStats> {
        if self.ext.is_some() {
            Some(self.ext_last)
        } else {
            None
        }
    }

    pub fn external_frames(&self) -> u64 {
        self.ext_frames
    }

    fn ext_frame(&mut self) -> RfFrame {
        let px = self.pixels.as_mut_ptr();
        let depth = self.depth.as_mut_ptr();
        let (cx0, cy0, cx1, cy1) = (self.clip.x, self.clip.y, self.clip.right(), self.clip.bottom());
        RfFrame {
            width: self.width as i32,
            height: self.height as i32,
            pixels: px,
            depth,
            clip_x0: cx0,
            clip_y0: cy0,
            clip_x1: cx1,
            clip_y1: cy1,
        }
    }

    /// 把 C++ 队列里的三角形落盘到本帧像素/深度缓冲。
    pub fn flush_external(&mut self) {
        self.flush_gpu();
        if !self.ext_pending {
            return;
        }
        self.ext_pending = false;
        if let Some(api) = &self.ext {
            let rc = api.end_frame();
            self.ext_last = api.frame_stats().unwrap_or_default();
            self.ext_frames += 1;
            if rc != 0 {
                eprintln!("[renderflow] end_frame 返回错误码 {rc}");
            } else {
                // C++ renderflow 成功 end_frame 时经裸指针整帧写回 pixels（离线诊断后端，
                // G6.1 下不作为最终呈现）；按缓冲长度精确计 CPU 回读合成。
                let readback = self.pixels.len() as u64;
                self.cpu_readback_pixels =
                    self.cpu_readback_pixels.saturating_add(readback);
                self.cpu_composited_pixels =
                    self.cpu_composited_pixels.saturating_add(readback);
            }
            // C++ 后端经裸指针整帧写回 pixels，CPU 无法逐节点归属，只打帧级标记。
            if let Some(t) = self.node_trace.as_mut() {
                t.mark_external_readback();
            }
        }
    }

    fn ext_begin_if_needed(&mut self) {
        if self.ext_pending {
            return;
        }
        let f = self.ext_frame();
        if let Some(api) = &self.ext {
            let rc = api.begin(&f);
            if rc != 0 {
                eprintln!("[renderflow] begin_frame 返回错误码 {rc}");
            }
        }
    }

    fn ext_flat(&mut self, a: &[f32; 4], b: &[f32; 4], c: &[f32; 4], c0: u32, c1: u32, c2: u32) {
        if self.gpu.is_some() {
            self.gpu_begin_if_needed();
            if let Some(api) = &mut self.gpu {
                api.tri_flat3(*a, *b, *c, c0, c1, c2);
            }
            self.gpu_pending = true;
            return;
        }
        self.ext_begin_if_needed();
        let mut rc = 0;
        if let Some(api) = &self.ext {
            rc = api.tri_flat3(a, b, c, c0, c1, c2);
        }
        if rc == 2 {
            // 队列满：先落盘，再单独开一批重试一次。
            self.flush_external();
            self.ext_begin_if_needed();
            if let Some(api) = &self.ext {
                rc = api.tri_flat3(a, b, c, c0, c1, c2);
            }
        }
        self.ext_pending = true;
        if rc != 0 && rc != 2 {
            eprintln!("[renderflow] tri_flat3 返回错误码 {rc}");
        }
    }

    fn gpu_begin_if_needed(&mut self) {
        if self.gpu_pending {
            return;
        }
        let clip = (self.clip.x, self.clip.y, self.clip.right(), self.clip.bottom());
        let (w, h) = (self.width as i32, self.height as i32);
        let px = &self.pixels;
        if let Some(api) = &mut self.gpu {
            api.begin(w, h, px, clip);
            // begin 会重置 GL 状态（深度测试默认开），按调用方意图重新下发；
            // 正交（2D 视图）按画序呈现，深度测试不开。
            api.set_depth_test(self.depth_test_on && !self.proj_ortho);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ext_uv(
        &mut self,
        a: &[f32; 4],
        b: &[f32; 4],
        c: &[f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &crate::texture::Texture,
        tint: u32,
    ) {
        if self.gpu.is_some() {
            self.gpu_begin_if_needed();
            if let Some(api) = &mut self.gpu {
                api.tri_uv(
                    *a, *b, *c, ua, va, ub, vb, uc, vc, tex, tint,
                );
            }
            self.gpu_pending = true;
            return;
        }
        let filter = match tex.filter {
            crate::texture::FilterMode::Nearest => 0,
            crate::texture::FilterMode::Linear => 1,
        };
        let wrap = match tex.wrap {
            crate::texture::WrapMode::Clamp => 0,
            crate::texture::WrapMode::Repeat => 1,
        };
        let tex_ptr = tex.rgba.as_ptr();
        let (tw, th) = (tex.width as i32, tex.height as i32);
        self.ext_begin_if_needed();
        let mut rc = 0;
        if let Some(api) = &self.ext {
            rc = api.tri_uv(a, b, c, ua, va, ub, vb, uc, vc, tex_ptr, tw, th, filter, wrap, tint);
        }
        if rc == 2 {
            self.flush_external();
            self.ext_begin_if_needed();
            if let Some(api) = &self.ext {
                rc = api.tri_uv(a, b, c, ua, va, ub, vb, uc, vc, tex_ptr, tw, th, filter, wrap, tint);
            }
        }
        self.ext_pending = true;
        if rc != 0 && rc != 2 {
            eprintln!("[renderflow] tri_uv 返回错误码 {rc}");
        }
    }

    pub fn clear(&mut self, c: Color) {
        // ⑤ 触发文件武装 + 上一帧 overlay 快照落盘（必须在下方 hud_overlay.fill(0) 前）。
        self.maybe_arm_overlay_dump();
        self.flush_overlay_dump_pending();
        // P0-1：GPU 直显帧最终像素驻留显存、帧末不回读，帧首既不能 flush 上一帧
        // 回读，也不必 memset 整帧 CPU pixels/depth（GPU `new_frame` 自清颜色/深度）。
        // 仅排空致命错误，避免吞掉设备丢失；pixels 标记无效，capture 不得读取。
        // direct 会话即“最终帧 GPU 驻留、pixels 无效”契约（生产中仅在 GL attach
        // 成功后开启）；不要求此处 gpu 对象非空，便于无后端单测覆盖。
        let frame_log = frame_log_enabled();
        if self.direct_present {
            self.drain_gpu_fatal();
            self.pixels_valid = false;
            // ②③ 直显：CPU 背景矩形被跳过（direct_main_write_skipped），GPU 必须用
            // 不透明场景底色清屏。game 通常已传 0x101826；若传 0（黑/透明），兜底
            // 为场景底色，避免透明黑经 DWM alpha 合成随帧闪烁。
            let rgb = c & 0x00FF_FFFF;
            let base = if rgb == 0 { 0x101826 } else { rgb };
            if let Some(g) = &mut self.gpu {
                g.set_clear_color(0xFF00_0000 | base);
            }
            if frame_log && self.frame_seq < 12 {
                eprintln!(
                    "[clear] seq={} direct=true c=0x{c:08X} -> gpu opaque 0xFF{base:06X} valid=false",
                    self.frame_seq
                );
            }
        } else {
            self.flush_external();
            self.pixels.fill(c);
            self.depth.fill(0.0);
            self.pixels_valid = true;
            // 回读路径：GL 清透明黑，CPU 天空/地面底图在 glReadPixels 后按 alpha 合成。
            if let Some(g) = &mut self.gpu {
                g.set_clear_color(0x0000_0000);
            }
            // 临时取证（BECF_FRAME_LOG!=0）：谁在非直显分支把 pixels_valid 置 true。
            // 若编辑器全程 direct 却仍看到 valid=true，这里的 backtrace 能指出
            // clear 是否早于 set_direct_present，或是否存在另一条 clear 路径。
            if frame_log && self.valid_true_bt_count < 3 {
                self.valid_true_bt_count += 1;
                eprintln!(
                    "[pixels-valid] clear 非直显分支置 true seq={} c=0x{c:08X}\n{}",
                    self.frame_seq,
                    std::backtrace::Backtrace::force_capture()
                );
            }
        }
        self.clip = Rect::new(0.0, 0.0, self.width as f32, self.height as f32);
        self.begin_queue();
        // 新一帧：GPU 下一帧要重传底图并清深度。
        if let Some(g) = &mut self.gpu {
            g.new_frame();
        }
        self.gpu_pending = false;
        // 上一帧的回读/HUD 计数已在帧末被引擎读取，这里归零。注意本函数开头的
        // flush_external() 先于归零执行，因此上一帧最后一次回读不会被清掉。
        self.cpu_composited_pixels = 0;
        self.cpu_readback_pixels = 0;
        self.hud_composited_pixels = 0;
        self.frame_seq = self.frame_seq.saturating_add(1);
        // 独立 HUD 层按帧清空（Vec 容量保留，避免每帧重新分配）。
        self.hud_elements.clear();
        // G6.1 钩子：UI 矢量四边形批次同样按帧清空。
        self.ui_quads.clear();
        // C18：HUD 透明离屏层按帧清零（容量保留）；overlay 写入计数归零。
        if !self.hud_overlay.is_empty() {
            self.hud_overlay.fill(0);
        }
        self.hud_overlay_writes = 0;
        self.cpu_offscreen_pixels = 0;
        self.hud_overlay_active = false;
    }

    /// 只清深度（3D 叠加 2D UI 时保留颜色）。
    pub fn clear_depth(&mut self) {
        self.depth.fill(0.0);
    }

    // ===== G6.1 直显 / GPU HUD 支撑接口（纯增量；默认 None/关闭，现有行为不变）=====

    /// 本帧 CPU 写进最终帧缓冲的像素总数（GPU/外部回读 + 2D/HUD + CPU 世界放大）。
    /// 每帧 `clear` 归零；这是“CPU 合成工作量”，允许因 overdraw 大于 W*H。
    pub fn cpu_composited_pixels(&self) -> u64 {
        self.cpu_composited_pixels
    }

    /// 其中 GPU/外部 `end_frame` 经 CPU 指针回读合成的像素数（整帧回读时 = W*H）。
    pub fn cpu_readback_pixels(&self) -> u64 {
        self.cpu_readback_pixels
    }

    /// 其中 2D/HUD 图元实际写入的目标像素数（alpha=0/裁剪外/透明键不计）。
    pub fn hud_composited_pixels(&self) -> u64 {
        self.hud_composited_pixels
    }

    /// 当前帧序号（每次 `clear` 自增；`new()` 后首次 clear 为 1）。
    pub fn frame_seq(&self) -> u64 {
        self.frame_seq
    }

    /// 帧像素总数 W*H，供计算 CPU 合成占比（如 1600×900 = 1,440,000）。
    pub fn frame_pixel_count(&self) -> u64 {
        (self.width as u64).saturating_mul(self.height as u64)
    }

    /// 安装/移除帧结束呈现钩子。`None`（默认）时不构造 [`PresentCtx`]、不调用，
    /// 现有测试、`--capture` 与 rust 后端路径零影响。
    pub fn set_present_hook(&mut self, hook: Option<Box<dyn FnMut(&PresentCtx)>>) {
        self.present_hook = hook;
    }

    /// 帧结束由引擎在 HUD 合成完成、`SwapBuffers` 之前调用。
    ///
    /// 钩子为 `None` 时直接返回（仅一次 Option 判断）。`pixels_on_gpu` 由直显后端
    /// （C 组）按实际情况传入：当前 CPU 回读/软缓冲路径应传 `false`；GPU 直显且
    /// 最终帧未回读时传 `true`。
    pub fn emit_present(
        &mut self,
        hwnd: usize,
        width: u32,
        height: u32,
        pixels_on_gpu: bool,
    ) {
        // 先把计数拷出，避免与 present_hook 的可变借用冲突。
        let cpu_total = self.cpu_composited_pixels;
        let cpu_readback = self.cpu_readback_pixels;
        let hud = self.hud_composited_pixels;
        let seq = self.frame_seq;
        // 直显模式下最终帧不回读，像素必然驻留 GPU：即使引擎传入 false 也以
        // direct 会话标志为准（C 组日志据此打 present=swapbuffers）。
        let on_gpu = pixels_on_gpu || self.direct_present;
        let Some(hook) = self.present_hook.as_mut() else {
            return;
        };
        let ctx = PresentCtx {
            hwnd,
            width,
            height,
            pixels_on_gpu: on_gpu,
            cpu_composited_pixels: cpu_total,
            cpu_readback_pixels: cpu_readback,
            hud_composited_pixels: hud,
            frame_seq: seq,
        };
        hook(&ctx);
    }

    /// 受控访问当前 GPU 光栅后端：闭包拿到 `&mut dyn GpuRaster`。
    ///
    /// 这是 C 组直显接线（`attach_visible_hwnd`/`swap_present`/`upload_hud_layer`
    /// 等）的**唯一**受控入口：调用方只能借用 trait 对象，无法替换后端
    /// （拿不到 `&mut Box<dyn GpuRaster>`，也无法赋值 `self.gpu` 或 `mem::replace`）。
    /// 未挂 GPU（rust 后端 / WGPU 缺省 / 尚未 attach）时返回 `None`，不 panic。
    pub fn with_raster_mut<R>(
        &mut self,
        f: impl FnOnce(&mut dyn GpuRaster) -> R,
    ) -> Option<R> {
        let gpu = self.gpu.as_mut()?;
        Some(f(&mut **gpu))
    }

    /// GAP-GRASS-2：外部 GLSL 实例化提交前确保 GPU 帧已 begin。
    ///
    /// 普通三角形路径会在第一次 `tri_*` 时自动 begin；草批次在节点绘制循环中
    /// 直接调用具体 GL 后端，因此需要显式触发一次底图上传/清深度。
    pub fn gpu_begin_for_external(&mut self) {
        self.gpu_begin_if_needed();
    }

    /// GAP-GRASS-2：外部 GLSL 提交后标记 GPU 帧有未回读内容。
    pub fn mark_gpu_pending(&mut self) {
        if self.gpu.is_some() {
            self.gpu_pending = true;
        }
    }

    /// 临时强制 2D 三角走 CPU 光栅（softbuffer chrome/UI 阶段用）。
    ///
    /// 与直显无关：仅影响 [`tri_clip_uv`](Self::tri_clip_uv) /
    /// [`tri_clip_g`](Self::tri_clip_g) 是否进入 GPU/外部队列。引擎在非直显的
    /// 背景 chrome 与面板/文字 chrome 阶段置 true，进入 3D 场景渲染前复位 false。
    /// 默认 false，不改变既有 GPU 路径。
    pub fn set_cpu_2d_force(&mut self, on: bool) {
        self.cpu_2d_force = on;
    }

    /// 开启/关闭直显帧模式（默认 `false`，会话级，不随 `clear` 重置）。
    ///
    /// 为 `true` 时，[`flush_gpu`](Self::flush_gpu) 不再调用 `GpuRaster::end_frame`，
    /// 因而跳过整帧 `glReadPixels` 回读与 `composite_readback` 写回；直显帧
    /// `cpu_readback_pixels` 不增加，[`emit_present`](Self::emit_present) 上报的
    /// `pixels_on_gpu` 强制为 `true`。GPU 批处理 flush 与 SwapBuffers 由直显侧经
    /// [`with_raster_mut`](Self::with_raster_mut) 驱动。
    ///
    /// # 语义警告
    /// 直显期间 `self.pixels` 的内容**不保证有效**（可能是上一帧/清空值），不能用于
    /// `--capture` 抓帧或任何 CPU 读回。需要抓帧前必须先 `set_direct_present(false)`
    /// 并让至少一帧正常回读。
    ///
    /// `--capture` 离屏路径强制关闭：若已用 [`set_capture_mode`](Self::set_capture_mode)
    /// 锁定，或进程命令行含 `--capture`/`--capture=...`，开启请求会被忽略（保持 false）。
    pub fn set_direct_present(&mut self, on: bool) {
        if on && (self.capture_locked || Self::capture_cli_active()) {
            // 抓帧/离屏回读必须拿到有效 pixels：拒绝进入直显。
            self.direct_present = false;
            return;
        }
        if on && !self.direct_present {
            // 契约：进入直显会话后 CPU pixels 不再是当前帧结果。即使本帧的 clear
            // 早于 set_direct_present（clear 曾把 pixels_valid 置 true），这里也必须
            // 立即作废，避免后续 composite/capture 读到上一帧陈旧画面。
            self.pixels_valid = false;
            if frame_log_enabled() {
                eprintln!(
                    "[direct] set_direct_present(true) seq={}，pixels_valid 已置 false\n{}",
                    self.frame_seq,
                    std::backtrace::Backtrace::force_capture()
                );
            }
        }
        if !on && self.direct_present {
            if frame_log_enabled() {
                eprintln!("[direct] set_direct_present(false) seq={}", self.frame_seq);
            }
        }
        self.direct_present = on;
    }

    /// 当前是否处于直显帧模式。
    pub fn direct_present(&self) -> bool {
        self.direct_present
    }

    /// 排空 GPU 致命错误到 `gpu_fatal`（只保留第一条）。直显跳过回读时仍需调用，
    /// 避免设备丢失被静默吞掉。
    fn drain_gpu_fatal(&mut self) {
        if let Some(api) = &mut self.gpu {
            if let Some(e) = api.fatal_error() {
                if self.gpu_fatal.is_none() {
                    self.gpu_fatal = Some(e);
                }
            }
        }
    }

    /// 提交当前已入队的 GPU 批次但**不回读**（P0-1 批处理/回读解耦）。
    ///
    /// 直显帧的三角形在 `tri_*` 时已提交给后端；这里只清 `gpu_pending` 并排空致命
    /// 错误，不调用 `end_frame`（GL glReadPixels / VK 拷贝回读）。帧末的 SSAA resolve
    /// 与 swap 由引擎经 `with_raster_mut` 调 `finish_frame_no_readback`/`swap_present`。
    pub fn submit_gpu(&mut self) {
        if !self.gpu_pending {
            return;
        }
        self.gpu_pending = false;
        self.drain_gpu_fatal();
    }

    /// 帧末解析 GPU 结果（P0-1 唯一回读入口）。
    ///
    /// - `readback=true`：走 [`Self::flush_gpu`] 的 `end_frame` 整帧回读到 `pixels`
    ///   （capture / CPU softbuffer 路径），并把 `pixels_valid` 置 true。
    /// - `readback=false`：只提交不回读（直显 swap 路径），`pixels` 内容标记为无效，
    ///   调用方不得再用它抓帧或合成。
    ///
    /// 注意：`readback=true` 要求当前不在直显会话（capture 锁定已保证）；若 direct 为
    /// true，[`Self::flush_gpu`] 仍会按直显契约跳过 `end_frame`。
    pub fn resolve_gpu(&mut self, readback: bool) {
        if readback {
            if self.direct_present {
                // 契约违背：直显会话里 flush_gpu 走 drain 分支、不做 glReadPixels，
                // 因此 pixels 并未被本帧刷新。绝不能无条件置 valid=true（否则
                // composite/capture 会读到上一帧陈旧画面）。
                if self.resolve_readback_violation_count < 3 {
                    self.resolve_readback_violation_count += 1;
                    eprintln!(
                        "[pixels-valid] resolve_gpu(true) 在 direct 会话被调用但无回读；\
                         保持 pixels_valid=false\n{}",
                        std::backtrace::Backtrace::force_capture()
                    );
                }
                self.pixels_valid = false;
                return;
            }
            self.flush_gpu();
            self.pixels_valid = true;
        } else {
            self.submit_gpu();
            self.pixels_valid = false;
        }
    }

    /// ① 实际 AA/resolve 模式：`"off"`/`"msaa4"`/`"msaa8"`/`"ssaa2"`。
    /// 供 app `[fr] resolve_ssaa` 字段上报真值（不再是占位 `direct`）。
    pub fn aa_resolve_mode(&self) -> &'static str {
        self.gpu
            .as_ref()
            .map(|g| g.aa_resolve_mode())
            .unwrap_or("off")
    }

    /// ① 上一帧是否真的执行了 SSAA FBO→默认 FB blit（MSAA 由驱动 swap 解析，不计）。
    pub fn resolve_ssaa_active(&self) -> bool {
        self.gpu
            .as_ref()
            .map(|g| g.last_frame_ssaa_resolved())
            .unwrap_or(false)
    }

    /// capture/外部读取像素前的统一断言：无效时返回 Err（调用方不得静默使用陈旧帧）。
    pub fn pixels_for_read(&self, what: &str) -> Result<&[u32], String> {
        if !self.pixels_valid {
            return Err(format!(
                "{what}: pixels 无效（直显未回读或尚未 clear/resolve）；拒绝返回陈旧缓冲"
            ));
        }
        Ok(&self.pixels)
    }

    /// `pixels` 是否为当前帧的有效结果。直显不回读时为 false；capture/CPU 读回前
    /// 必须检查，false 时不得把陈旧缓冲当抓帧像素。
    pub fn pixels_valid(&self) -> bool {
        self.pixels_valid
    }

    /// 最近一次 GPU 整帧回读（`end_frame`）墙钟 ms；直显提交帧为 0。
    pub fn gpu_readback_ms(&self) -> f32 {
        self.gpu_readback_ms
    }

    /// 最近一次 CPU/MT 光栅墙钟 ms（[`Self::flush_queue`] 内的并行光栅段）。
    pub fn cpu_raster_ms(&self) -> f32 {
        self.mt_flush_ms
    }

    /// 标记/解除 capture 离屏模式。`on=true` 时立即关闭直显并锁定，之后
    /// [`set_direct_present`](Self::set_direct_present) 的开启请求被忽略，直到
    /// `set_capture_mode(false)`。引擎在解析到 `--capture` 时调用。
    pub fn set_capture_mode(&mut self, on: bool) {
        self.capture_locked = on;
        if on {
            self.direct_present = false;
        }
    }

    /// 是否处于 capture 锁定状态。
    pub fn capture_mode(&self) -> bool {
        self.capture_locked
    }

    /// 单个命令行参数是否为 `--capture` 开关（纯函数，便于单测）。
    /// 注意 `--capture-after`/`--capture-json` 等前缀参数不会被误判。
    fn capture_arg_matches(a: &str) -> bool {
        a == "--capture" || a.starts_with("--capture=")
    }

    /// 进程命令行是否带 `--capture`（自动安全网，避免引擎漏调 set_capture_mode）。
    fn capture_cli_active() -> bool {
        std::env::args_os()
            .any(|a| Self::capture_arg_matches(&a.to_string_lossy()))
    }

    /// 开启/关闭独立 HUD 层。默认 `false`：HUD 仍走既有 fb 直写，行为不变。
    /// 关闭时清空已上报但未消费的元素（这些元素本就不会被绘制）。
    pub fn set_hud_layer_enabled(&mut self, enabled: bool) {
        self.hud_layer_enabled = enabled;
        if !enabled {
            self.hud_elements.clear();
        }
    }

    /// 独立 HUD 层是否开启。
    pub fn hud_layer_enabled(&self) -> bool {
        self.hud_layer_enabled
    }

    /// 上报一个 HUD 元素。
    ///
    /// 返回 `true`：已进入独立层，调用方应跳过对应的旧 CPU 直写（避免重复绘制）；
    /// 返回 `false`：独立层关闭，调用方应继续走原有 fb 绘制路径（默认行为）。
    /// 本方法只收集元素，不直接写像素；元素在当前帧内有效，`clear` 时清空。
    pub fn record_hud_element(&mut self, element: HudElement) -> bool {
        if !self.hud_layer_enabled {
            return false;
        }
        self.hud_elements.push(element);
        true
    }

    /// 便捷上报矩形（返回值语义同 [`Self::record_hud_element`]）。
    pub fn hud_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: Color,
        alpha: u8,
    ) -> bool {
        self.record_hud_element(HudElement::Rect {
            x,
            y,
            w,
            h,
            color,
            alpha,
        })
    }

    /// 便捷上报文字逻辑元素（字形光栅化/字体图集由 A/C 组在 GPU 侧完成）。
    pub fn hud_text(
        &mut self,
        x: f32,
        y: f32,
        text: impl Into<String>,
        size: f32,
        color: Color,
        alpha: u8,
    ) -> bool {
        self.record_hud_element(HudElement::Text {
            x,
            y,
            text: text.into(),
            size,
            color,
            alpha,
        })
    }

    /// 便捷上报贴图/精灵。`pixels` 为帧内有效的 RGBA 源（可空），`texture_id`
    /// 供 GPU 纹理缓存映射；UV 为源图归一化坐标。
    #[allow(clippy::too_many_arguments)]
    pub fn hud_sprite(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        texture_id: u32,
        pixels: *const u32,
        tex_w: u32,
        tex_h: u32,
        u0: f32,
        v0: f32,
        u1: f32,
        v1: f32,
        color: Color,
        alpha: u8,
    ) -> bool {
        self.record_hud_element(HudElement::Sprite {
            x,
            y,
            w,
            h,
            texture_id,
            pixels,
            tex_w,
            tex_h,
            u0,
            v0,
            u1,
            v1,
            color,
            alpha,
        })
    }

    /// 当前帧已上报的 HUD 元素（只读）。
    pub fn hud_elements(&self) -> &[HudElement] {
        &self.hud_elements
    }

    /// 取出并清空当前帧 HUD 元素（C 组在 present 后消费/上传纹理）。
    pub fn take_hud_elements(&mut self) -> Vec<HudElement> {
        std::mem::take(&mut self.hud_elements)
    }

    /// 手动清空当前帧 HUD 元素（通常由 `clear` 自动调用）。
    pub fn clear_hud_elements(&mut self) {
        self.hud_elements.clear();
    }

    // ===== G6.1 过渡钩子：HUD/UI 矢量四边形批次（只收集，行为零变化）=====
    //
    // 用途：编辑器线把 HUD 从「CPU 逐像素 + 一张 quad（`hud_overlay_rgba`）」改成
    // 「字体图集 + 逐 quad」时，在 overlay 区间内直接 `fb.ui_batch().push(quad)`，
    // 或 `fb.ui_batch().extend(...)` 批量灌入；`[present]` 日志会打印本帧 quad 数。
    // 消费者未接之前，`ui_quads` 不参与任何上屏路径，`hud_overlay` 仍是唯一通道。

    /// 本帧 UI 四边形批次的写入入口（顺序即绘制顺序，后写覆盖先写）。
    pub fn ui_batch(&mut self) -> &mut Vec<UiQuad> {
        &mut self.ui_quads
    }

    /// 本帧已收集的四边形数（`[present]` 日志用）。
    pub fn ui_batch_len(&self) -> usize {
        self.ui_quads.len()
    }

    /// 只读视图（消费者遍历用，不清空）。
    pub fn ui_batch_quads(&self) -> &[UiQuad] {
        &self.ui_quads
    }

    /// 取出并清空（消费者接管本帧批次时用，语义同 [`Self::take_hud_elements`]）。
    pub fn take_ui_batch(&mut self) -> Vec<UiQuad> {
        std::mem::take(&mut self.ui_quads)
    }

    /// 手动清空（通常由 `clear` 自动调用）。
    pub fn clear_ui_batch(&mut self) {
        self.ui_quads.clear();
    }

    // ===== C18：HUD 透明离屏层（CPU 光栅到独立缓冲，GPU 纹理四边形上屏）=====

    /// 进入 HUD 重定向区间：分配/清零 overlay，之后 2D 图元写入 overlay 而非主帧。
    /// 必须与 [`Self::end_hud_overlay`] 配对（engine `draw_screen` 入口/出口）。
    pub fn begin_hud_overlay(&mut self) {
        let n = self.width.saturating_mul(self.height);
        if self.hud_overlay.len() != n {
            self.hud_overlay.resize(n, 0);
        } else {
            self.hud_overlay.fill(0);
        }
        self.hud_overlay_active = true;
    }

    /// 进入 HUD overlay 写入但**不 clear**（保留已有内容）。
    ///
    /// 编辑器模式帧序：`3D → 游戏 HUD（[`begin_hud_overlay`]/[`end_hud_overlay`]）
    /// → begin_hud_overlay_keep() → 编辑器 chrome 与 overlay 绘制 →
    /// [`end_hud_overlay`]`。chrome 以 source-over 叠在已画好的游戏 HUD 之上。
    ///
    /// - overlay 为空/尺寸不符时按当前 width/height 分配（新元素为全透明 0）；
    /// - 已在写入态时幂等：不 fill、不重置 `hud_overlay_writes`，因此写入计数
    ///   连续包含游戏 HUD 与 chrome 两阶段（每帧 `clear` 才归零）；
    /// - 结束仍由 [`Self::end_hud_overlay`] 配对。
    pub fn begin_hud_overlay_keep(&mut self) {
        let n = self.width.saturating_mul(self.height);
        if self.hud_overlay.len() != n {
            self.hud_overlay.resize(n, 0);
        }
        self.hud_overlay_active = true;
    }

    /// 结束 HUD 重定向区间（不清除已绘制内容，供帧末上传/回贴）。
    pub fn end_hud_overlay(&mut self) {
        self.hud_overlay_active = false;
        // ⑤ 诊断：武装期间，每次 end（游戏 HUD 段、chrome 段）都覆盖快照，
        // 最终留下的是 chrome 画完后的完整 overlay；下一帧 clear 前落盘。
        if self.overlay_dump_on && self.overlay_dump_frames_left > 0 {
            self.overlay_dump_pending = Some((self.frame_seq, self.hud_overlay.clone()));
        }
    }

    /// ⑤ 本帧是否还有待写的 overlay dump（测试/外部触发用）。
    pub fn overlay_dump_armed(&self) -> bool {
        self.overlay_dump_on && self.overlay_dump_frames_left > 0
    }

    /// 当前是否处于 HUD overlay 重定向区间。
    pub fn hud_overlay_active(&self) -> bool {
        self.hud_overlay_active
    }

    /// 本帧写入 overlay 的像素数（含 overdraw）；独立于 `hud_composited_pixels`。
    pub fn hud_overlay_writes(&self) -> u64 {
        self.hud_overlay_writes
    }

    /// 直显帧 CPU 写进离屏 `pixels` 但不上屏的像素数（诚实披露，非最终合成）。
    pub fn cpu_offscreen_pixels(&self) -> u64 {
        self.cpu_offscreen_pixels
    }

    /// overlay 是否有任何非透明像素（无 HUD 时可跳过上传/回贴）。
    pub fn hud_overlay_has_content(&self) -> bool {
        self.hud_overlay.iter().any(|p| (p >> 24) != 0)
    }

    /// 把 overlay 转成 GL 上传用 RGBA8（左上原点、行序自上而下）。
    ///
    /// `hud_quad_clip` 的左上顶点 UV=(0,0)，而 GL 纹理首行对应 t=0，故这里
    /// 直接按顶行在前输出，**不做垂直翻转**；真机截图若上下颠倒再改此函数。
    /// 无内容（全透明）返回 `None`。不清除 overlay（直显失败回退时仍可回贴）。
    pub fn hud_overlay_rgba(&self) -> Option<(u32, u32, Vec<u8>)> {
        if self.width == 0 || self.height == 0 || !self.hud_overlay_has_content() {
            return None;
        }
        let w = self.width as u32;
        let h = self.height as u32;
        // C2 性能：BECF_MODEL_PROF=1 时量化 u32->RGBA8 转换耗时（每 60 帧一行）。
        let t0 = if hud_conv_prof_enabled() {
            Some(std::time::Instant::now())
        } else {
            None
        };
        let n = self.hud_overlay.len();
        // 先零初始化整幅（一次 memset，约 5.76MB）。overlay_over 的不变量是
        // “alpha=0 的槽位 RGB 必为 0”（透明源不写、非透明源必产生 alpha>0），
        // 因此透明像素无需逐像素移位/push，只转换实际有 alpha 的约 18 万像素。
        // 输出与旧的全量四字节 push 逐字节相同（透明处即 0,0,0,0）。
        let mut out = vec![0u8; n * 4];
        for (i, &p) in self.hud_overlay.iter().enumerate() {
            let a = p >> 24;
            if a == 0 {
                continue;
            }
            let o = i * 4;
            out[o] = ((p >> 16) & 0xFF) as u8;
            out[o + 1] = ((p >> 8) & 0xFF) as u8;
            out[o + 2] = (p & 0xFF) as u8;
            out[o + 3] = a as u8;
        }
        if let Some(t0) = t0 {
            hud_conv_record(t0.elapsed().as_nanos() as u64);
        }
        Some((w, h, out))
    }

    /// 清除 overlay（直显成功上传后调用；`clear` 也会清）。
    pub fn clear_hud_overlay(&mut self) {
        self.hud_overlay.fill(0);
        self.hud_overlay_writes = 0;
    }

    /// 把 overlay 以 source-over 回贴到主帧 `pixels`（capture/CPU softbuffer 路径）。
    ///
    /// 仅 alpha>0 的像素写入；每像素经 `count_hud_write` 计入 hud/cpu 合成
    /// （CPU 回退路径的真实工作量，不伪装成零）。回贴后清空 overlay。
    pub fn composite_hud_overlay(&mut self) {
        if self.hud_overlay.is_empty() {
            return;
        }
        // 契约：pixels 无效（直显未回读 / resolve_gpu(false)）时禁止把 HUD 回贴到
        // 陈旧 CPU 帧——那正是拖视角出现“旧人物剪影”的可能来源。直显 HUD 走独立
        // overlay 纹理上传，不经过本函数。这里只告警一次并跳过，绝不静默合成。
        if !self.pixels_valid {
            if self.composite_invalid_count < 3 {
                self.composite_invalid_count += 1;
                eprintln!(
                    "[pixels-valid] composite_hud_overlay 在 pixels 无效时被调用（direct={}）；\
                     已跳过回贴，避免使用陈旧帧。\n{}",
                    self.direct_present,
                    std::backtrace::Backtrace::force_capture()
                );
            }
            return;
        }
        for i in 0..self.pixels.len().min(self.hud_overlay.len()) {
            let p = self.hud_overlay[i];
            let a = (p >> 24) as u8;
            if a == 0 {
                continue;
            }
            let rgb = p & 0x00FF_FFFF;
            self.pixels[i] = bl(self.pixels[i], rgb, a);
            self.count_hud_write();
        }
        self.clear_hud_overlay();
    }

    /// P0-1：GPU 直显且不在 HUD overlay 区间时，主帧 CPU 像素不参与最终呈现
    /// （最终帧由 GPU swap，HUD 走独立 overlay 纹理）。此时跳过实际写与计数，
    /// 避免整帧 CPU 离屏写；HUD overlay 区间（`hud_overlay_active`）仍正常写透明层。
    #[inline]
    fn direct_main_write_skipped(&self) -> bool {
        self.direct_present && !self.hud_overlay_active
    }

    /// 2D/HUD 图元实际写入一个目标像素后累加（alpha=0/裁剪外不会走到这里）。
    #[inline]
    fn count_hud_write(&mut self) {
        // C18：直显（GPU 驻留、无回读）时 fb.pixels 不参与最终呈现，这些写入
        // 不计入 cpu/hud 合成，只计入离屏丢弃量，避免把丢弃的 CPU 光栅伪装成零成本。
        if self.direct_present {
            self.cpu_offscreen_pixels = self.cpu_offscreen_pixels.saturating_add(1);
            return;
        }
        self.hud_composited_pixels = self.hud_composited_pixels.saturating_add(1);
        self.cpu_composited_pixels = self.cpu_composited_pixels.saturating_add(1);
    }

    /// 非 HUD 的 CPU 合成写入（如世界缓冲整屏放大）：只计总量，不计 HUD 分项。
    #[inline]
    fn count_cpu_write(&mut self) {
        if self.direct_present {
            self.cpu_offscreen_pixels = self.cpu_offscreen_pixels.saturating_add(1);
            return;
        }
        self.cpu_composited_pixels = self.cpu_composited_pixels.saturating_add(1);
    }

    /// G 线：只读深度切片，供抓帧报告统计 depth_min/max。
    pub fn depth_slice(&self) -> &[f32] {
        &self.depth
    }

    /// G 线：开启一帧节点写入追踪（分配 writer/layers/pair 表）。
    /// 调用方应在每帧 clear 之后、首个节点绘制之前调用；clear 本身不计为节点写入。
    pub fn begin_node_trace(&mut self) {
        self.node_trace = Some(NodeWriteTrace::new(self.width, self.height));
        self.trace_current_node = u32::MAX;
    }

    /// G 线：设置当前 3D 节点 id。仅在追踪开启时更新（关闭时零副作用）。
    pub fn set_trace_node(&mut self, node: u32) {
        if self.node_trace.is_some() {
            self.trace_current_node = node;
        }
    }

    /// G 线：取出本帧追踪结果并关闭追踪（下一帧需重新 begin）。
    pub fn take_node_trace(&mut self) -> Option<NodeWriteTrace> {
        self.node_trace.take()
    }

    /// G 线：当前是否在记录（供 app 层决定是否每帧 begin/take）。
    pub fn node_trace_active(&self) -> bool {
        self.node_trace.is_some()
    }

    /// 立即（ST/2D）路径的统一写色钩子。仅在像素确实被写入后调用。
    /// 关闭追踪时只有一个 `Option` 判空分支，不分配、不遍历。
    #[inline]
    fn trace_record(&mut self, pixel: usize, node: u32) {
        if let Some(t) = self.node_trace.as_mut() {
            t.record_write(pixel, node);
        }
    }

    /// 设置当前绘制层的加性深度偏置（1/w 空间）。调用方在每个节点/层前设置，
    /// 绘制后可复位为 0。正值使该层在共面/近共面时胜出。
    pub fn set_depth_bias(&mut self, bias: f32) {
        self.depth_bias = bias;
    }

    /// 设置相对深度容差（默认 1e-5）。仅在共面 tie-break 时生效。
    pub fn set_depth_slop(&mut self, slop: f32) {
        self.depth_slop = slop.max(0.0);
    }

    /// 深度测试：当前 inv（1/w，越大越近）是否应覆盖已存深度。
    /// 比较时加入加性 bias 与相对 slop，使后画的共面装饰层确定性胜出。
    #[inline]
    fn depth_passes(&self, inv: f32, stored: f32) -> bool {
        inv + self.depth_bias > stored - self.depth_slop * inv
    }

    /// 把裁剪空间三角投影到屏幕并做退化/视口裁剪，返回入队所需几何。
    fn screen_geom(
        ca: [f32; 4], cb: [f32; 4], cc: [f32; 4],
        w: f32, h: f32, clip: Rect,
    ) -> Option<(f32,f32,f32,f32,f32,f32,f32,f32,f32,i32,i32,i32,i32,f32)> {
        const EPS: f32 = 1e-4;
        if ca[3] < EPS || cb[3] < EPS || cc[3] < EPS {
            return None;
        }
        let to_screen = |p: [f32; 4]| -> (f32, f32, f32) {
            let iw = 1.0 / p[3];
            (
                (p[0] * iw * 0.5 + 0.5) * w,
                (1.0 - (p[1] * iw * 0.5 + 0.5)) * h,
                iw,
            )
        };
        let (ax, ay, ainv) = to_screen(ca);
        let (bx, by, binv) = to_screen(cb);
        let (cx, cy, cinv) = to_screen(cc);
        let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
        if area.abs() < 0.5 {
            return None;
        }
        let x0 = ax.min(bx).min(cx).floor().max(clip.x) as i32;
        let x1 = ax.max(bx).max(cx).ceil().min(clip.right()) as i32;
        let y0 = ay.min(by).min(cy).floor().max(clip.y) as i32;
        let y1 = ay.max(by).max(cy).ceil().min(clip.bottom()) as i32;
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some((ax,ay,ainv,bx,by,binv,cx,cy,cinv,x0,x1,y0,y1,1.0/area))
    }

    fn enqueue_g(&mut self, ca:[f32;4],cb:[f32;4],cc:[f32;4],
                 cola:Color,colb:Color,colc:Color,alpha:f32) {
        let w=self.width as f32; let h=self.height as f32;
        let Some(g)=Self::screen_geom(ca,cb,cc,w,h,self.clip) else { return; };
        let (ax,ay,ainv,bx,by,binv,cx,cy,cinv,x0,x1,y0,y1,inv_area)=g;
        self.queue.push(RasterCmd {
            ax,ay,ainv,bx,by,binv,cx,cy,cinv,x0,x1,y0,y1,inv_area,
            ca:cola,cb:colb,cc:colc,
            ua:0.0,va:0.0,ub:0.0,vb:0.0,uc:0.0,vc:0.0,
            tex:std::ptr::null(),tint:0,uv_vc:false,alpha,
            bias:self.depth_bias,
            kind:if alpha>=0.999 {0} else {2},
            node_id:self.trace_current_node,
        });
    }

    fn enqueue_uv(&mut self, ca:[f32;4],cb:[f32;4],cc:[f32;4],
                  ua:f32,va:f32,ub:f32,vb:f32,uc:f32,vc:f32,
                  tex:&crate::texture::Texture,tint:u32,
                  vertex_colors:Option<[u32;3]>) {
        let w=self.width as f32; let h=self.height as f32;
        let Some(g)=Self::screen_geom(ca,cb,cc,w,h,self.clip) else { return; };
        let (ax,ay,ainv,bx,by,binv,cx,cy,cinv,x0,x1,y0,y1,inv_area)=g;
        // Some=逐顶点 Gouraud（tint 必须为 0，乘色来自 ca/cb/cc）；None=常量 tint。
        let (vca,vcb,vcc,uv_vc) = match vertex_colors {
            Some([a,b,c]) => (a,b,c,true),
            None => (0,0,0,false),
        };
        self.queue.push(RasterCmd {
            ax,ay,ainv,bx,by,binv,cx,cy,cinv,x0,x1,y0,y1,inv_area,
            ca:vca,cb:vcb,cc:vcc,ua,va,ub,vb,uc,vc,
            tex:tex as *const _,tint,uv_vc,alpha:1.0,
            bias:self.depth_bias,kind:1,
            node_id:self.trace_current_node,
        });
    }

    /// 入队一个加法贴图三角（kind=3）：深度测试保留、不写深度、像素相加。
    fn enqueue_uv_add(&mut self, ca:[f32;4],cb:[f32;4],cc:[f32;4],
                      ua:f32,va:f32,ub:f32,vb:f32,uc:f32,vc:f32,
                      tex:&crate::texture::Texture,tint:u32,
                      vertex_colors:Option<[u32;3]>) {
        let w=self.width as f32; let h=self.height as f32;
        let Some(g)=Self::screen_geom(ca,cb,cc,w,h,self.clip) else { return; };
        let (ax,ay,ainv,bx,by,binv,cx,cy,cinv,x0,x1,y0,y1,inv_area)=g;
        let (vca,vcb,vcc,uv_vc) = match vertex_colors {
            Some([a,b,c]) => (a,b,c,true),
            None => (0,0,0,false),
        };
        self.queue.push(RasterCmd {
            ax,ay,ainv,bx,by,binv,cx,cy,cinv,x0,x1,y0,y1,inv_area,
            ca:vca,cb:vcb,cc:vcc,ua,va,ub,vb,uc,vc,
            tex:tex as *const _,tint,uv_vc,alpha:1.0,
            bias:self.depth_bias,kind:3,
            node_id:self.trace_current_node,
        });
    }

    /// 把队列里的三角按 y 带并行光栅。每线程只写自己条带的像素/深度行，
    /// 条带互不相交，因此无锁、无共享可变写。三角在每条带内按入队顺序处理，
    /// 保证与单线程逐三角提交的深度/混合结果一致。
    pub fn flush_queue(&mut self) {
        // P0-1：GPU 直显时三角形已在 tri_* 提交，这里只排空待提交标志/致命错误，
        // 不 end_frame 回读、也不做 CPU MT 光栅（GPU 后端 CPU 队列本就为空）。
        if self.direct_present && self.gpu.is_some() {
            self.submit_gpu();
            self.mt_flush_ms = 0.0;
            return;
        }
        // GPU 后端（非直显/capture）：三角形已在显存里排好队，这里一次性落盘回读。
        self.flush_gpu();
        if self.queue.is_empty() {
            self.mt_flush_ms = 0.0;
            return;
        }
        let t0 = std::time::Instant::now();
        let w = self.width;
        let h = self.height;
        let slop = self.depth_slop;
        let n = if self.mt_enabled { self.mt_threads } else { 1 }.min(h).max(1);
        let band_h = (h + n - 1) / n;

        // 预计算每条带覆盖的三角下标（一个三角跨多条带就投递到每条带）。
        let mut lists: Vec<Vec<usize>> = (0..n).map(|_| Vec::new()).collect();
        for (idx, cmd) in self.queue.iter().enumerate() {
            let b0 = ((cmd.y0.max(0)) as usize) / band_h;
            let b1 = ((cmd.y1 - 1).max(0)) as usize / band_h;
            for b in b0..=b1.min(n - 1) {
                lists[b].push(idx);
            }
        }

        let pptr = self.pixels.as_mut_ptr();
        let dptr = self.depth.as_mut_ptr();
        let queue = &self.queue;

        // 追踪开启时为每个 y 带分配独立分片：worker 只写互不相交的行，
        // 且 pair_hits 是各带私有的 HashMap，join 后再 merge，避免并发数据竞争。
        // 关闭时 shards 为空、传给 raster_band 的是空指针，零分配。
        let tracing = self.node_trace.is_some();
        let mut shards: Vec<NodeWriteTrace> = Vec::new();
        if tracing {
            for _ in 0..n {
                shards.push(NodeWriteTrace::new(w, band_h));
            }
        }

        struct SendPtr(*mut u32);
        unsafe impl Send for SendPtr {}
        unsafe impl Sync for SendPtr {}
        struct SendFPtr(*mut f32);
        unsafe impl Send for SendFPtr {}
        unsafe impl Sync for SendFPtr {}
        struct SendTracePtr(*mut NodeWriteTrace);
        unsafe impl Send for SendTracePtr {}
        unsafe impl Sync for SendTracePtr {}
        let pp = SendPtr(pptr);
        let dp = SendFPtr(dptr);
        // 每带一个裸指针；Vec 在 scope 外存活，线程只借用其元素（Send+Sync）。
        let trace_ptrs: Vec<SendTracePtr> = if tracing {
            (0..n)
                .map(|b| SendTracePtr(&mut shards[b] as *mut NodeWriteTrace))
                .collect()
        } else {
            (0..n).map(|_| SendTracePtr(std::ptr::null_mut())).collect()
        };

        let mut tested = 0u64;
        let mut passed = 0u64;
        let mut sampled = 0u64;

        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(n);
            for b in 0..n {
                let y0 = b * band_h;
                let y1 = (y0 + band_h).min(h);
                let list = &lists[b];
                let pp = &pp;
                let dp = &dp;
                let tp = &trace_ptrs[b];
                handles.push(s.spawn(move || {
                    let mut t = 0u64; let mut p = 0u64; let mut sm = 0u64;
                    for &ci in list {
                        let (a,b2,c) = raster_band(
                            &queue[ci], y0 as i32, y1 as i32,
                            pp.0, dp.0, w, slop, tp.0,
                        );
                        t += a; p += b2; sm += c;
                    }
                    (t,p,sm)
                }));
            }
            for hdl in handles {
                let (a,b2,c) = hdl.join().unwrap();
                tested += a; passed += b2; sampled += c;
            }
        });

        // join 后把各带分片按全局行合并进主追踪（pair_hits 累加）。
        if tracing {
            if let Some(main) = self.node_trace.as_mut() {
                for b in 0..n {
                    let y0 = b * band_h;
                    let y1 = (y0 + band_h).min(h);
                    main.merge_band(&shards[b], y0, y1, w);
                }
            }
        }

        self.ez_tested += tested;
        self.ez_passed += passed;
        self.ez_sampled += sampled;

        // 像素哈希（FNV-1a），用于 ST/MT 一致性核对。
        let mut hash: u64 = 0xcbf29ce484222325;
        for &px in &self.pixels {
            hash ^= px as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        self.mt_pixel_hash = hash;
        self.mt_flush_ms = t0.elapsed().as_secs_f32() * 1000.0;
        self.queue.clear();
    }

    #[inline]
    /// C18：HUD 重定向区间内把一个图元像素写进透明 overlay（不计主帧合成）。
    #[inline]
    fn write_overlay(&mut self, i: usize, c: Color, alpha: u8) {
        if let Some(slot) = self.hud_overlay.get_mut(i) {
            *slot = overlay_over(*slot, c, alpha);
            self.hud_overlay_writes = self.hud_overlay_writes.saturating_add(1);
        }
    }

    pub fn put(&mut self, x: i32, y: i32, c: Color) {
        if self.direct_main_write_skipped() {
            return;
        }
        self.flush_external();
        if x >= 0
            && y >= 0
            && (x as usize) < self.width
            && (y as usize) < self.height
            && (x as f32) >= self.clip.x
            && (y as f32) >= self.clip.y
            && (x as f32) < self.clip.right()
            && (y as f32) < self.clip.bottom()
        {
            let i = y as usize * self.width + x as usize;
            if self.hud_overlay_active {
                self.write_overlay(i, c, 255);
            } else {
                self.pixels[i] = c;
                self.count_hud_write();
                self.trace_record(i, TRACE_NODE_2D);
            }
        }
    }

    #[inline]
    pub fn blend(&mut self, x: i32, y: i32, c: Color, alpha: u8) {
        if self.direct_main_write_skipped() {
            return;
        }
        self.flush_external();
        if alpha == 0 {
            return;
        }
        if x >= 0
            && y >= 0
            && (x as usize) < self.width
            && (y as usize) < self.height
            && (x as f32) >= self.clip.x
            && (y as f32) >= self.clip.y
            && (x as f32) < self.clip.right()
            && (y as f32) < self.clip.bottom()
        {
            let i = y as usize * self.width + x as usize;
            if self.hud_overlay_active {
                self.write_overlay(i, c, alpha);
            } else {
                self.pixels[i] = bl(self.pixels[i], c, alpha);
                self.count_hud_write();
                self.trace_record(i, TRACE_NODE_2D);
            }
        }
    }

    /// 一行半透明像素段（`x0..x1` 半开区间）：一次 flush、一次裁剪判定，供 HUD 等热路径批量上色。
    /// 等价于对每个像素调 `blend`，但省掉逐像素的 flush/裁剪分支（实测 UI 覆盖层从 5ms 降到 1ms 级）。
    pub fn blend_span(&mut self, x0: i32, x1: i32, y: i32, c: Color, alpha: u8) {
        if self.direct_main_write_skipped() {
            return;
        }
        self.flush_external();
        if alpha == 0 || y < 0 || (y as usize) >= self.height {
            return;
        }
        let yf = y as f32;
        if yf < self.clip.y || yf >= self.clip.bottom() {
            return;
        }
        let lo = x0.max(self.clip.x.floor() as i32).max(0);
        let hi = x1.min(self.clip.right().ceil() as i32).min(self.width as i32);
        if hi <= lo {
            return;
        }
        let row = y as usize * self.width;
        for x in lo..hi {
            let i = row + x as usize;
            if self.hud_overlay_active {
                self.write_overlay(i, c, alpha);
            } else {
                self.pixels[i] = bl(self.pixels[i], c, alpha);
                self.count_hud_write();
                self.trace_record(i, TRACE_NODE_2D);
            }
        }
    }

    /// 一行加法像素段（`x0..x1` 半开区间）：与 [`Framebuffer::blend_span`] 同样的
    /// 一次 flush/裁剪/行批处理，但像素做 `dst += src*alpha`（GLOW 叠加）。
    /// 供无纹理的纯色加光层与离屏像素断言使用；带纹理的 billboard 走
    /// [`Framebuffer::tri_world_uv_add`]。
    pub fn add_span(&mut self, x0: i32, x1: i32, y: i32, c: Color, alpha: u8) {
        if self.direct_main_write_skipped() {
            return;
        }
        self.flush_external();
        if alpha == 0 || y < 0 || (y as usize) >= self.height {
            return;
        }
        let yf = y as f32;
        if yf < self.clip.y || yf >= self.clip.bottom() {
            return;
        }
        let lo = x0.max(self.clip.x.floor() as i32).max(0);
        let hi = x1.min(self.clip.right().ceil() as i32).min(self.width as i32);
        if hi <= lo {
            return;
        }
        let row = y as usize * self.width;
        for x in lo..hi {
            let i = row + x as usize;
            if self.hud_overlay_active {
                // HUD 区间内加法光效按普通 source-over 进透明层（hud_ui 当前不调用
                // add_span；保留分支仅为不写主帧/不计数）。
                self.write_overlay(i, c, alpha);
            } else {
                self.pixels[i] = add_bl(self.pixels[i], c, alpha);
                self.count_hud_write();
                self.trace_record(i, TRACE_NODE_2D);
            }
        }
    }

    pub fn get(&self, x: i32, y: i32) -> Color {
        if x >= 0 && y >= 0 && (x as usize) < self.width && (y as usize) < self.height {
            let i = y as usize * self.width + x as usize;
            if self.hud_overlay_active {
                self.hud_overlay[i] & 0x00FF_FFFF
            } else {
                self.pixels[i]
            }
        } else {
            0
        }
    }

    pub fn rect(&mut self, r: Rect, c: Color) {
        self.rect_a(r, c, 255);
    }

    pub fn rect_a(&mut self, r: Rect, c: Color, alpha: u8) {
        if self.direct_main_write_skipped() {
            return;
        }
        self.flush_external();
        if alpha == 0 {
            return;
        }
        let x0 = r.x.max(self.clip.x).floor() as i32;
        let y0 = r.y.max(self.clip.y).floor() as i32;
        let x1 = r.right().min(self.clip.right()).ceil() as i32;
        let y1 = r.bottom().min(self.clip.bottom()).ceil() as i32;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        for y in y0..y1 {
            let row = y as usize * self.width;
            for x in x0..x1 {
                let i = row + x as usize;
                if self.hud_overlay_active {
                    self.write_overlay(i, c, alpha);
                } else {
                    self.pixels[i] = if alpha == 255 { c } else { bl(self.pixels[i], c, alpha) };
                    self.count_hud_write();
                    self.trace_record(i, TRACE_NODE_2D);
                }
            }
        }
    }

    pub fn rect_xywh(&mut self, x: f32, y: f32, w: f32, h: f32, c: Color) {
        self.rect(Rect::new(x, y, w, h), c);
    }

    pub fn gradient_v(&mut self, r: Rect, top: Color, bottom: Color) {
        let y0 = r.y.max(self.clip.y).floor() as i32;
        let y1 = r.bottom().min(self.clip.bottom()).ceil() as i32;
        for y in y0..y1 {
            let t = ((y as f32 - r.y) / r.h.max(1.0)).clamp(0.0, 1.0);
            self.rect_xywh(r.x, y as f32, r.w, 1.0, color::lerp_color(top, bottom, t));
        }
    }

    pub fn rounded_rect(&mut self, r: Rect, radius: f32, c: Color) {
        self.rounded_rect_a(r, radius, c, 255);
    }

    pub fn rounded_rect_a(&mut self, r: Rect, radius: f32, c: Color, alpha: u8) {
        let r = r.inset(0.0);
        let rad = radius.min(r.w * 0.5).min(r.h * 0.5).max(0.0);
        if rad < 0.6 {
            self.rect_a(r, c, alpha);
            return;
        }
        let x0 = r.x.max(self.clip.x).floor() as i32;
        let x1 = r.right().min(self.clip.right()).ceil() as i32;
        let y0 = r.y.max(self.clip.y).floor() as i32;
        let y1 = r.bottom().min(self.clip.bottom()).ceil() as i32;
        for y in y0..y1 {
            let fy = y as f32 + 0.5;
            for x in x0..x1 {
                let fx = x as f32 + 0.5;
                // 距离最近圆心的裁切
                let cx = fx.clamp(r.x + rad, r.right() - rad);
                let cy = fy.clamp(r.y + rad, r.bottom() - rad);
                let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                let cov = (rad + 0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let a = (alpha as f32 * cov) as u8;
                    self.blend(x, y, c, a);
                }
            }
        }
    }

    pub fn stroke_rect(&mut self, r: Rect, t: f32, c: Color) {
        self.rect_xywh(r.x, r.y, r.w, t, c);
        self.rect_xywh(r.x, r.bottom() - t, r.w, t, c);
        self.rect_xywh(r.x, r.y, t, r.h, c);
        self.rect_xywh(r.right() - t, r.y, t, r.h, c);
    }

    pub fn line(&mut self, a: Vec2, b: Vec2, c: Color) {
        self.line_t(a, b, 1.0, c);
    }

    pub fn line_t(&mut self, a: Vec2, b: Vec2, thickness: f32, c: Color) {
        let d = b - a;
        let steps = d.len().ceil().max(1.0) as i32;
        let half = (thickness * 0.5).max(0.5);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let p = a + d * t;
            self.rect(Rect::new(p.x - half, p.y - half, half * 2.0, half * 2.0), c);
        }
    }

    pub fn circle(&mut self, center: Vec2, radius: f32, c: Color) {
        let r2 = radius * radius;
        let y0 = ((center.y - radius).max(self.clip.y)).floor() as i32;
        let y1 = ((center.y + radius).min(self.clip.bottom())).ceil() as i32;
        let x0 = ((center.x - radius).max(self.clip.x)).floor() as i32;
        let x1 = ((center.x + radius).min(self.clip.right())).ceil() as i32;
        for y in y0..y1 {
            for x in x0..x1 {
                let dx = x as f32 + 0.5 - center.x;
                let dy = y as f32 + 0.5 - center.y;
                if dx * dx + dy * dy <= r2 {
                    self.put(x, y, c);
                }
            }
        }
    }

    pub fn circle_outline(&mut self, center: Vec2, radius: f32, thickness: f32, c: Color) {
        let inner = (radius - thickness).max(0.0);
        let y0 = ((center.y - radius).max(self.clip.y)).floor() as i32;
        let y1 = ((center.y + radius).min(self.clip.bottom())).ceil() as i32;
        let x0 = ((center.x - radius).max(self.clip.x)).floor() as i32;
        let x1 = ((center.x + radius).min(self.clip.right())).ceil() as i32;
        for y in y0..y1 {
            for x in x0..x1 {
                let dx = x as f32 + 0.5 - center.x;
                let dy = y as f32 + 0.5 - center.y;
                let d2 = dx * dx + dy * dy;
                if d2 <= radius * radius && d2 >= inner * inner {
                    self.put(x, y, c);
                }
            }
        }
    }

    /// 8x8 像素贴图绘制（tiles 用），颜色表为 0 表示透明。
    pub fn blit8(&mut self, x: f32, y: f32, scale: f32, tiles: &[[u8; 8]; 8], palette: &[Color]) {
        for (ty, row) in tiles.iter().enumerate() {
            for (tx, &idx) in row.iter().enumerate() {
                if idx == 0 {
                    continue;
                }
                let c = palette.get(idx as usize).copied().unwrap_or(0xFFFFFF);
                self.rect_xywh(
                    x + tx as f32 * scale,
                    y + ty as f32 * scale,
                    scale,
                    scale,
                    c,
                );
            }
        }
    }

    /// 缩放位图（已展开的 RGBA 颜色数组，0xFF00FF00 作透明键）。
    pub fn blit(&mut self, dst: Rect, src: &[u32], sw: usize, sh: usize) {
        if sw == 0 || sh == 0 {
            return;
        }
        let x0 = dst.x.max(self.clip.x).floor() as i32;
        let x1 = dst.right().min(self.clip.right()).ceil() as i32;
        let y0 = dst.y.max(self.clip.y).floor() as i32;
        let y1 = dst.bottom().min(self.clip.bottom()).ceil() as i32;
        for y in y0..y1 {
            let v = ((y as f32 + 0.5 - dst.y) / dst.h * sh as f32) as usize;
            let v = v.min(sh - 1);
            for x in x0..x1 {
                let u = ((x as f32 + 0.5 - dst.x) / dst.w * sw as f32) as usize;
                let u = u.min(sw - 1);
                let c = src[v * sw + u];
                if c != 0xFF00FF00 {
                    self.put(x, y, c);
                }
            }
        }
    }

    /// 把 src（sw×sh）最近邻放大写入 self 的 dst 区域。
    /// 与 `blit` 不同：不做洋红键控、不逐像素走 clip/外部后端，供低分辨率世界
    /// 缓冲整屏放大使用（世界像素可能含洋红，且需要最快路径）。
    pub fn blit_scaled_opaque(&mut self, dst: Rect, src: &[u32], sw: usize, sh: usize) {
        if sw == 0 || sh == 0 || dst.w <= 0.0 || dst.h <= 0.0 {
            return;
        }
        // P0-1：GPU 直显时最终帧由显存呈现，CPU 低分辨率放大整屏写是纯丢弃工作量，跳过。
        if self.direct_present {
            return;
        }
        let x0 = dst.x.max(0.0).floor() as i32;
        let y0 = dst.y.max(0.0).floor() as i32;
        let x1 = (dst.x + dst.w).min(self.width as f32).ceil() as i32;
        let y1 = (dst.y + dst.h).min(self.height as f32).ceil() as i32;
        for y in y0..y1 {
            let v = (((y as f32 + 0.5 - dst.y) / dst.h) * sh as f32) as usize;
            let v = v.min(sh - 1);
            let srow = v * sw;
            let drow = (y as usize) * self.width;
            for x in x0..x1 {
                let u = (((x as f32 + 0.5 - dst.x) / dst.w) * sw as f32) as usize;
                let u = u.min(sw - 1);
                let i = drow + x as usize;
                self.pixels[i] = src[srow + u];
                self.count_cpu_write();
                self.trace_record(i, TRACE_NODE_2D);
            }
        }
    }

    /// UI 描边式"小组件"：圆角底 + 高光线。
    pub fn panel(&mut self, r: Rect, radius: f32, fill: Color, border: Color) {
        self.rounded_rect(r, radius, fill);
        self.round_outline(r, radius, 1.5, border);
    }

    pub fn round_outline(&mut self, r: Rect, radius: f32, t: f32, c: Color) {
        // 外圈近似：先画外圆角，再用背景色挖内圈（成本可接受，UI 不做高刷）
        let outer = r;
        let inner = r.inset(t);
        let rad = radius.min(r.w * 0.5).min(r.h * 0.5);
        let y0 = (outer.y.max(self.clip.y)).floor() as i32;
        let y1 = (outer.bottom().min(self.clip.bottom())).ceil() as i32;
        let x0 = (outer.x.max(self.clip.x)).floor() as i32;
        let x1 = (outer.right().min(self.clip.right())).ceil() as i32;
        for y in y0..y1 {
            let fy = y as f32 + 0.5;
            for x in x0..x1 {
                let fx = x as f32 + 0.5;
                let o_cx = fx.clamp(outer.x + rad, outer.right() - rad);
                let o_cy = fy.clamp(outer.y + rad, outer.bottom() - rad);
                let d_out = ((fx - o_cx).powi(2) + (fy - o_cy).powi(2)).sqrt();
                if d_out > rad {
                    continue;
                }
                let i_rad = (rad - t).max(0.0);
                let i_cx = fx.clamp(inner.x + i_rad, inner.right() - i_rad);
                let i_cy = fy.clamp(inner.y + i_rad, inner.bottom() - i_rad);
                let d_in = ((fx - i_cx).powi(2) + (fy - i_cy).powi(2)).sqrt();
                let inside_inner = inner.contains(Vec2::new(fx, fy))
                    && (i_rad <= 0.0 || d_in <= i_rad - 0.5);
                if !inside_inner {
                    self.put(x, y, c);
                }
            }
        }
    }

    // ---------------- 3D ----------------

    #[inline]
    fn project(vp: &Mat4, p: Vec3) -> [f32; 4] {
        let m = &vp.m;
        [
            m[0][0] * p.x + m[1][0] * p.y + m[2][0] * p.z + m[3][0],
            m[0][1] * p.x + m[1][1] * p.y + m[2][1] * p.z + m[3][1],
            m[0][2] * p.x + m[1][2] * p.y + m[2][2] * p.z + m[3][2],
            m[0][3] * p.x + m[1][3] * p.y + m[2][3] * p.z + m[3][3],
        ]
    }

    /// Android 黑屏取证：前 4 个世界三角形打印 mvp/世界/裁剪坐标，定位投影退化。
    #[cfg(target_os = "android")]
    fn dbg_world_mvp(&self, mvp: &Mat4, a: Vec3, b: Vec3, c: Vec3, tag: &str) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        if n >= 4 {
            return;
        }
        let pa = Self::project(mvp, a);
        let pb = Self::project(mvp, b);
        let pc = Self::project(mvp, c);
        let m = &mvp.m;
        eprintln!(
            "[mvp-dbg] {tag} #{n} persp={} world a=({:.2},{:.2},{:.2}) b=({:.2},{:.2},{:.2}) c=({:.2},{:.2},{:.2}) clip a=({:.3},{:.3},{:.3},{:.3}) b=({:.3},{:.3},{:.3},{:.3}) c=({:.3},{:.3},{:.3},{:.3})",
            (m[2][3].abs() > 1e-6),
            a.x, a.y, a.z, b.x, b.y, b.z, c.x, c.y, c.z,
            pa[0], pa[1], pa[2], pa[3], pb[0], pb[1], pb[2], pb[3], pc[0], pc[1], pc[2], pc[3]
        );
        eprintln!(
            "[mvp-dbg] {tag} m=[{:.4},{:.4},{:.4},{:.4}; {:.4},{:.4},{:.4},{:.4}; {:.4},{:.4},{:.4},{:.4}; {:.4},{:.4},{:.4},{:.4}]",
            m[0][0], m[0][1], m[0][2], m[0][3],
            m[1][0], m[1][1], m[1][2], m[1][3],
            m[2][0], m[2][1], m[2][2], m[2][3],
            m[3][0], m[3][1], m[3][2], m[3][3]
        );
    }

    /// 记录本批三角形的投影类型（正交/透视），变化时通知 GPU 后端。
    ///
    /// 正交投影的 `mvp` 里 `w` 行是 `(0,0,0,1)`（`m[2][3]=0, m[3][3]=1`），透视是
    /// `m[2][3]=±1`。只有变化时才下发，热路径上是一次 bool 比较。
    #[inline]
    fn note_projection(&mut self, mvp: &Mat4) {
        let ortho = mvp.m[2][3].abs() < 1e-6 && (mvp.m[3][3] - 1.0).abs() < 1e-6;
        if ortho == self.proj_ortho {
            return;
        }
        self.proj_ortho = ortho;
        if let Some(api) = &mut self.gpu {
            api.set_ortho_projection(ortho);
            // 正交（2D 视图）没有可用的深度序：透视角与正交角的三角形会落进同一个
            // GPU 批次，深度值口径不同（`1/w` vs 裁剪 z），按深度比较只会互相判掉。
            // 2D 视图一律按画序（天空→网格→精灵→地形）呈现，深度测试关掉。
            api.set_depth_test(self.depth_test_on && !ortho);
        }
    }

    /// 开/关深度测试（GPU 后端转发；CPU 路径忽略）。2D 精灵段用它把深度竞争关掉。
    pub fn set_depth_test(&mut self, on: bool) {
        self.depth_test_on = on;
        if let Some(api) = &mut self.gpu {
            api.set_depth_test(on);
        }
    }

    /// 世界空间三角形，带深度测试。mvp = view_proj（不含 model，调用方先变换）。
    pub fn tri_world(&mut self, mvp: &Mat4, a: Vec3, b: Vec3, c: Vec3, color: Color) {
        #[cfg(target_os = "android")]
        self.dbg_world_mvp(mvp, a, b, c, "flat");
        self.note_projection(mvp);
        let ca = Self::project(mvp, a);
        let cb = Self::project(mvp, b);
        let cc = Self::project(mvp, c);
        self.tri_clip(ca, cb, cc, color);
    }

    /// 带逐顶点光照的三角形：三个顶点颜色线性插值（Gouraud）。
    pub fn tri_world_g(&mut self, mvp: &Mat4, a: Vec3, ca: Color, b: Vec3, cb: Color, c: Vec3, cc: Color) {
        #[cfg(target_os = "android")]
        self.dbg_world_mvp(mvp, a, b, c, "gouraud");
        self.note_projection(mvp);
        let pa = Self::project(mvp, a);
        let pb = Self::project(mvp, b);
        let pc = Self::project(mvp, c);
        if self.mt_enabled() {
            self.enqueue_g(pa, pb, pc, ca, cb, cc, 1.0);
            return;
        }
        self.tri_clip_g(pa, ca, pb, cb, pc, cc);
    }

    pub fn tri_clip(&mut self, ca: [f32; 4], cb: [f32; 4], cc: [f32; 4], color: Color) {
        self.tri_clip_g(ca, color, cb, color, cc, color);
    }

    /// 裁剪空间 + 三顶点色的裸接口（对比工具用）。
    pub fn tri_clip_colors_raw(
        &mut self,
        ca: [f32; 4],
        cola: Color,
        cb: [f32; 4],
        colb: Color,
        cc: [f32; 4],
        colc: Color,
    ) {
        self.tri_clip_g(ca, cola, cb, colb, cc, colc);
    }

    /// 裁剪空间 + UV 的裸接口（对比工具用；与私有 tri_clip_uv 同一实现）。
    #[allow(clippy::too_many_arguments)]
    pub fn tri_clip_uv_raw(
        &mut self,
        ca: [f32; 4],
        cb: [f32; 4],
        cc: [f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &crate::texture::Texture,
        tint: u32,
    ) {
        self.tri_clip_uv(ca, cb, cc, ua, va, ub, vb, uc, vc, tex, tint, None);
    }

    fn tri_clip_g(&mut self, ca: [f32; 4], cola: Color, cb: [f32; 4], colb: Color, cc: [f32; 4], colc: Color) {
        if !self.cpu_2d_force && (self.ext.is_some() || self.gpu.is_some()) {
            self.ext_flat(
                &ca,
                &cb,
                &cc,
                cola & 0x00FF_FFFF,
                colb & 0x00FF_FFFF,
                colc & 0x00FF_FFFF,
            );
            return;
        }
        const EPS: f32 = 1e-4;
        if ca[3] < EPS || cb[3] < EPS || cc[3] < EPS {
            return;
        }
        let (w, h) = (self.width as f32, self.height as f32);
        let to_screen = |p: [f32; 4]| -> (f32, f32, f32) {
            let iw = 1.0 / p[3];
            let x = (p[0] * iw * 0.5 + 0.5) * w;
            let y = (1.0 - (p[1] * iw * 0.5 + 0.5)) * h;
            (x, y, iw)
        };
        let (ax, ay, ainv) = to_screen(ca);
        let (bx, by, binv) = to_screen(cb);
        let (cx, cy, cinv) = to_screen(cc);

        let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
        if area.abs() < 0.5 {
            return;
        }

        let x0 = ax.min(bx).min(cx).floor().max(self.clip.x) as i32;
        let x1 = ax.max(bx).max(cx).ceil().min(self.clip.right()) as i32;
        let y0 = ay.min(by).min(cy).floor().max(self.clip.y) as i32;
        let y1 = ay.max(by).max(cy).ceil().min(self.clip.bottom()) as i32;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let inv_area = 1.0 / area;
        let (ar, ag, ab) = color::channels(cola);
        let (br, bg, bb) = color::channels(colb);
        let (cr, cg, cbb) = color::channels(colc);

        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let row = y as usize * self.width;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let w0 = ((bx - px) * (cy - py) - (by - py) * (cx - px)) * inv_area;
                let w1 = ((cx - px) * (ay - py) - (cy - py) * (ax - px)) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                    continue;
                }
                let inv = w0 * ainv + w1 * binv + w2 * cinv;
                let i = row + x as usize;
                let color = (((ar as f32 * w0 + br as f32 * w1 + cr as f32 * w2) as u32) << 16)
                    | ((((ag as f32 * w0 + bg as f32 * w1 + cg as f32 * w2) as u32) & 0xFF) << 8)
                    | (((ab as f32 * w0 + bb as f32 * w1 + cbb as f32 * w2) as u32) & 0xFF);
                if self.hud_overlay_active {
                    // HUD 透明层（编辑器 GPU-chrome / 直显）：chrome 的形状与文字同层
                    // 按画家序写入 overlay；这里不做深度测试（overlay 是纯 2D 层）。
                    self.write_overlay(i, color, 255);
                } else if self.depth_passes(inv, self.depth[i]) {
                    self.depth[i] = inv;
                    self.pixels[i] = color;
                    self.trace_record(i, self.trace_current_node);
                }
            }
        }
    }

    /// 世界空间 Gouraud 三角形 + 常量 alpha（接触影/半透明贴片）。
    /// alpha<1 时只做颜色混合、不写深度；C++ 后端不支持逐三角 alpha，跳过。
    pub fn tri_world_g_alpha(
        &mut self,
        mvp: &Mat4,
        a: Vec3,
        ca: Color,
        b: Vec3,
        cb: Color,
        c: Vec3,
        cc: Color,
        alpha: f32,
    ) {
        if alpha >= 0.999 {
            self.tri_world_g(mvp, a, ca, b, cb, c, cc);
            return;
        }
        self.note_projection(mvp);
        if self.ext.is_some() || self.gpu.is_some() {
            // renderflow 无逐三角 alpha 通道；半透明贴片在 C++ 后端跳过。
            return;
        }
        let pa = Self::project(mvp, a);
        let pb = Self::project(mvp, b);
        let pc = Self::project(mvp, c);
        if self.mt_enabled() {
            self.enqueue_g(pa, pb, pc, ca, cb, cc, alpha);
            return;
        }
        const EPS: f32 = 1e-4;
        if pa[3] < EPS || pb[3] < EPS || pc[3] < EPS {
            return;
        }
        let (w, h) = (self.width as f32, self.height as f32);
        let to_screen = |p: [f32; 4]| -> (f32, f32, f32) {
            let iw = 1.0 / p[3];
            (
                (p[0] * iw * 0.5 + 0.5) * w,
                (1.0 - (p[1] * iw * 0.5 + 0.5)) * h,
                iw,
            )
        };
        let (ax, ay, ainv) = to_screen(pa);
        let (bx, by, binv) = to_screen(pb);
        let (cx, cy, cinv) = to_screen(pc);
        let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
        if area.abs() < 0.5 {
            return;
        }
        let x0 = ax.min(bx).min(cx).floor().max(self.clip.x) as i32;
        let x1 = ax.max(bx).max(cx).ceil().min(self.clip.right()) as i32;
        let y0 = ay.min(by).min(cy).floor().max(self.clip.y) as i32;
        let y1 = ay.max(by).max(cy).ceil().min(self.clip.bottom()) as i32;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let inv_area = 1.0 / area;
        let (ar, ag, ab) = color::channels(ca);
        let (br, bg, bb) = color::channels(cb);
        let (cr, cg, cbb) = color::channels(cc);
        let alpha = alpha.clamp(0.0, 1.0);
        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let row = y as usize * self.width;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let w0 = ((bx - px) * (cy - py) - (by - py) * (cx - px)) * inv_area;
                let w1 = ((cx - px) * (ay - py) - (cy - py) * (ax - px)) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                    continue;
                }
                let inv = w0 * ainv + w1 * binv + w2 * cinv;
                let i = row + x as usize;
                if !self.depth_passes(inv, self.depth[i]) {
                    continue; // 被更近的不透明物体遮挡
                }
                let r = (ar as f32 * w0 + br as f32 * w1 + cr as f32 * w2) as u32;
                let g = (ag as f32 * w0 + bg as f32 * w1 + cg as f32 * w2) as u32;
                let b = (ab as f32 * w0 + bb as f32 * w1 + cbb as f32 * w2) as u32;
                let dst = self.pixels[i];
                let dr = (dst >> 16) & 0xFF;
                let dg = (dst >> 8) & 0xFF;
                let db = dst & 0xFF;
                let or = (r as f32 * alpha + dr as f32 * (1.0 - alpha)) as u32;
                let og = (g as f32 * alpha + dg as f32 * (1.0 - alpha)) as u32;
                let ob = (b as f32 * alpha + db as f32 * (1.0 - alpha)) as u32;
                self.pixels[i] = (or << 16) | (og << 8) | ob;
                self.trace_record(i, self.trace_current_node);
                // 不写深度：透明贴片不遮挡后续透明面。
            }
        }
    }

    /// 世界空间贴图三角形：透视正确 UV 插值 + 深度测试 + 纹理采样。
    ///
    /// `tint` 为 0x00RRGGBB 乘色；传 0 视为白色（避免误乘成全黑）。
    /// 纹理 alpha<255 时与帧缓冲做 alpha 混合；alpha=0 不写。
    pub fn tri_world_uv(
        &mut self,
        mvp: &Mat4,
        a: Vec3,
        b: Vec3,
        c: Vec3,
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &crate::texture::Texture,
        tint: u32,
    ) {
        if self.uv_cpu_blocked("tri_world_uv") {
            return;
        }
        self.note_projection(mvp);
        let ca = Self::project(mvp, a);
        let cb = Self::project(mvp, b);
        let cc = Self::project(mvp, c);
        if self.mt_enabled() {
            self.enqueue_uv(ca, cb, cc, ua, va, ub, vb, uc, vc, tex, tint, None);
            return;
        }
        self.tri_clip_uv(ca, cb, cc, ua, va, ub, vb, uc, vc, tex, tint, None);
    }

    /// 世界空间贴图三角形 + **逐顶点乘色**（模型/地面用：每顶点光照，三角形内 Gouraud 渐变）。
    ///
    /// - GPU（gl/vk）：调 [`GpuRaster::tri_uv3`]，由固定管线做顶点色插值（最终呈现路径）。
    /// - 外部 C++ renderflow：其 UV FFI 只有单 tint、无逐顶点色 ABI，暂退化为三色平均，
    ///   待 FFI 扩展（见 `docs/port/L-第12轮-光照插值.md` 补丁请求）。
    /// - CPU 光栅（显式 `BECF_RENDER_BACKEND=rust` 或离线单测）：MT 队列与立即路径都做
    ///   三角形内重心插值（[`bary_rgb`]），不再把三色压成一个常量 tint。CPU 仅用于离线
    ///   对照/诊断，运行时不作为最终呈现；GPU 缺失且禁止 CPU 回退时直接跳过并记录错误。
    #[allow(clippy::too_many_arguments)]
    pub fn tri_world_uv_vc(
        &mut self,
        mvp: &Mat4,
        a: Vec3,
        b: Vec3,
        c: Vec3,
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &crate::texture::Texture,
        ca_c: u32,
        cb_c: u32,
        cc_c: u32,
        depth_write: bool,
    ) {
        if self.uv_cpu_blocked("tri_world_uv_vc") {
            return;
        }
        self.note_projection(mvp);
        let ca = Self::project(mvp, a);
        let cb = Self::project(mvp, b);
        let cc = Self::project(mvp, c);
        if self.gpu.is_some() {
            self.gpu_begin_if_needed();
            if let Some(api) = &mut self.gpu {
                api.tri_uv3(
                    ca, cb, cc, ua, va, ub, vb, uc, vc, tex, ca_c, cb_c, cc_c, depth_write,
                );
            }
            self.gpu_pending = true;
            return;
        }
        // 外部 C++ renderflow：FFI 无逐顶点色，保留平均退化（非 CPU 像素循环）。
        if self.ext.is_some() {
            let tint = avg_vertex_rgb(ca_c, cb_c, cc_c);
            self.ext_uv(&ca, &cb, &cc, ua, va, ub, vb, uc, vc, tex, tint);
            return;
        }
        let vertex_colors = [ca_c, cb_c, cc_c];
        if self.mt_enabled() {
            self.enqueue_uv(
                ca, cb, cc, ua, va, ub, vb, uc, vc, tex, 0, Some(vertex_colors),
            );
            return;
        }
        self.tri_clip_uv(
            ca, cb, cc, ua, va, ub, vb, uc, vc, tex, 0, Some(vertex_colors),
        );
    }

    /// 世界空间贴图加法三角（火焰/光晕 GLOW billboard）。
    ///
    /// 三条后端路径：
    /// 1. 挂接 GpuRaster（GL/VK）：调 [`GpuRaster::tri_uv3_add`]，深度测试保留、不写深度；
    /// 2. 多线程队列：入队 kind=3，由 `raster_band` 做像素加法，顶点色在三角形内重心插值；
    /// 3. 立即 CPU（仅显式 rust 诊断/离线测试）：`tri_clip_uv_add` 用 [`add_bl`] 相加。
    ///
    /// CPU 路径只用于离线对照，不作为运行时最终呈现；GPU 缺失且禁止静默回退时
    /// 由 [`Self::uv_cpu_blocked`] 跳过并记录错误。
    ///
    /// `depth_write` 仅为与 `tri_world_uv_vc`/trait 签名对称保留；fx 原作固定为
    /// `depthWrite:false`（`fx/glsl.js:74`），CPU/GL 加法路径都不写深度。
    #[allow(clippy::too_many_arguments)]
    pub fn tri_world_uv_add(
        &mut self,
        mvp: &Mat4,
        a: Vec3,
        b: Vec3,
        c: Vec3,
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &crate::texture::Texture,
        ca_c: u32,
        cb_c: u32,
        cc_c: u32,
        depth_write: bool,
    ) {
        let _ = depth_write;
        if self.uv_cpu_blocked("tri_world_uv_add") {
            return;
        }
        self.note_projection(mvp);
        let ca = Self::project(mvp, a);
        let cb = Self::project(mvp, b);
        let cc = Self::project(mvp, c);
        if self.gpu.is_some() {
            self.gpu_begin_if_needed();
            if let Some(api) = &mut self.gpu {
                api.tri_uv3_add(
                    ca, cb, cc, ua, va, ub, vb, uc, vc, tex, ca_c, cb_c, cc_c, false,
                );
            }
            self.gpu_pending = true;
            return;
        }
        // 加法贴图没有外部 C++ FFI，CPU/MT 都做逐顶点重心插值（同色时与旧平均等价）。
        let vertex_colors = [ca_c, cb_c, cc_c];
        if self.mt_enabled() {
            self.enqueue_uv_add(
                ca, cb, cc, ua, va, ub, vb, uc, vc, tex, 0, Some(vertex_colors),
            );
            return;
        }
        self.tri_clip_uv_add(
            ca, cb, cc, ua, va, ub, vb, uc, vc, tex, 0, Some(vertex_colors),
        );
    }

    /// 角色描边：把三角形沿顶点法线按"屏幕像素宽度"外扩后只画背面（反向壳）。
    ///
    /// 外扩量按深度换算：`offset_world = width_px · w / f`，其中 `f = mvp[1][1]`
    /// （透视投影的焦距，423 行 `Mat4::perspective` 的同一个量），`w` 是该顶点的裁剪空间 w。
    /// 只在 GPU 后端有实现（`GpuRaster::tri_flat3_outline`）。
    #[allow(clippy::too_many_arguments)]
    pub fn tri_world_outline(
        &mut self,
        mvp: &Mat4,
        a: Vec3,
        b: Vec3,
        c: Vec3,
        na: Vec3,
        nb: Vec3,
        nc: Vec3,
        color: u32,
        width_px: f32,
    ) {
        if self.gpu.is_none() {
            return;
        }
        // `f` 是"世界单位→像素"的总焦距：投影矩阵的 P11 把视深映射到 NDC，
        // 再乘半屏高度才是像素，所以 `offset = width_px · w / (P11 · H/2)`。
        let f = (mvp.m[1][1].abs() * self.height as f32 * 0.5).max(1e-3);
        let clip_w = |p: Vec3| -> f32 {
            mvp.m[0][3] * p.x + mvp.m[1][3] * p.y + mvp.m[2][3] * p.z + mvp.m[3][3]
        };
        let grow = |p: Vec3, n: Vec3| -> Vec3 {
            let w = clip_w(p).abs().max(1e-3);
            p + n * (width_px * w / f)
        };
        // 法线已在 model_runtime 焊接/归一化；normalize_unit 对单位向量跳过
        // sqrt+除法（旧实现每三角 3 次无条件 normalized）。
        let a2 = grow(a, normalize_unit(na));
        let b2 = grow(b, normalize_unit(nb));
        let c2 = grow(c, normalize_unit(nc));
        let pa = Self::project(mvp, a2);
        let pb = Self::project(mvp, b2);
        let pc = Self::project(mvp, c2);
        self.gpu_begin_if_needed();
        if let Some(api) = &mut self.gpu {
            api.tri_flat3_outline(pa, pb, pc, color);
        }
        self.gpu_pending = true;
    }

    /// 加光三角（头发高光带 `uHairB`、rim 等高光层）：与已有像素相加，不写深度。
    #[allow(clippy::too_many_arguments)]
    pub fn tri_world_add(&mut self, mvp: &Mat4, a: Vec3, b: Vec3, c: Vec3, color: u32) {
        if self.gpu.is_none() {
            return;
        }
        let pa = Self::project(mvp, a);
        let pb = Self::project(mvp, b);
        let pc = Self::project(mvp, c);
        self.gpu_begin_if_needed();
        if let Some(api) = &mut self.gpu {
            api.tri_flat3_add(pa, pb, pc, color);
        }
        self.gpu_pending = true;
    }

    /// 立即模式（ST）UV 三角形。
    ///
    /// `vertex_colors=None` 时使用常量 `tint`（旧 `tri_world_uv` 语义，逐位不变）；
    /// `Some([ca,cb,cc])` 时在三角形内按屏幕重心插值顶点色（Gouraud），`tint` 忽略。
    /// UV 始终按透视正确公式插值（见像素循环）。
    #[allow(clippy::too_many_arguments)]
    fn tri_clip_uv(
        &mut self,
        ca: [f32; 4],
        cb: [f32; 4],
        cc: [f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &crate::texture::Texture,
        tint: u32,
        vertex_colors: Option<[u32; 3]>,
    ) {
        // softbuffer chrome 阶段 cpu_2d_force=true：文字字形直接 CPU 光栅，
        // 避免入 GL 队列后被交替的 CPU 矩形反复 flush 整帧回读。
        if !self.cpu_2d_force && (self.ext.is_some() || self.gpu.is_some()) {
            // 外部/GPU 后端只支持常量 tint；逐顶点色由调用方在进入前分流
            // （GPU→tri_uv3，ext→平均退化），这里不应收到 Some。
            debug_assert!(vertex_colors.is_none());
            self.ext_uv(
                &ca, &cb, &cc, ua, va, ub, vb, uc, vc, tex, tint,
            );
            return;
        }
        const EPS: f32 = 1e-4;
        if ca[3] < EPS || cb[3] < EPS || cc[3] < EPS {
            return;
        }
        let (w, h) = (self.width as f32, self.height as f32);
        let to_screen = |p: [f32; 4]| -> (f32, f32, f32) {
            let iw = 1.0 / p[3];
            let x = (p[0] * iw * 0.5 + 0.5) * w;
            let y = (1.0 - (p[1] * iw * 0.5 + 0.5)) * h;
            (x, y, iw)
        };
        let (ax, ay, ainv) = to_screen(ca);
        let (bx, by, binv) = to_screen(cb);
        let (cx, cy, cinv) = to_screen(cc);

        let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
        if area.abs() < 0.5 {
            return;
        }

        let x0 = ax.min(bx).min(cx).floor().max(self.clip.x) as i32;
        let x1 = ax.max(bx).max(cx).ceil().min(self.clip.right()) as i32;
        let y0 = ay.min(by).min(cy).floor().max(self.clip.y) as i32;
        let y1 = ay.max(by).max(cy).ceil().min(self.clip.bottom()) as i32;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let inv_area = 1.0 / area;

        let tr = if tint == 0 {
            255.0
        } else {
            ((tint >> 16) & 0xFF) as f32
        };
        let tg = if tint == 0 {
            255.0
        } else {
            ((tint >> 8) & 0xFF) as f32
        };
        let tb = if tint == 0 {
            255.0
        } else {
            (tint & 0xFF) as f32
        };

        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let row = y as usize * self.width;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let w0 = ((bx - px) * (cy - py) - (by - py) * (cx - px)) * inv_area;
                let w1 = ((cx - px) * (ay - py) - (cy - py) * (ax - px)) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                    continue;
                }
                let inv = w0 * ainv + w1 * binv + w2 * cinv;
                let i = row + x as usize;
                // HUD 透明层（编辑器 GPU-chrome / 直显）：文字/图标四边形必须写进
                // overlay 像素层，才能与同一画家序里先画的 CPU 面板底板正确叠放
                // （直显时 GPU 字形四边形在 overlay 全屏纹理之下，会被不透明面板盖住）。
                let overlay = self.hud_overlay_active;
                if !overlay && !self.depth_passes(inv, self.depth[i]) {
                    continue;
                }

                // 透视正确的 UV 插值：先乘 1/w，再除以插值后的 1/w。
                let u = (w0 * ua * ainv + w1 * ub * binv + w2 * uc * cinv) / inv;
                let v = (w0 * va * ainv + w1 * vb * binv + w2 * vc * cinv) / inv;
                let [r, g, b, a] = tex.sample(u, v);
                if a == 0 {
                    continue;
                }
                // 乘色：逐顶点 Gouraud（重心插值）或常量 tint。
                let (mr, mg, mb) = match vertex_colors {
                    Some([c0, c1, c2]) => bary_rgb(c0, c1, c2, w0, w1, w2),
                    None => (tr, tg, tb),
                };
                let rr = (r as f32 * mr / 255.0).clamp(0.0, 255.0) as u32;
                let gg = (g as f32 * mg / 255.0).clamp(0.0, 255.0) as u32;
                let bb = (b as f32 * mb / 255.0).clamp(0.0, 255.0) as u32;
                let color = (rr << 16) | (gg << 8) | bb;

                if overlay {
                    // tint 高字节是四边形透明度（UiBatch 夹到 1..=254），与字形覆盖率
                    // 纹理 alpha 相乘后作为源 alpha 做 straight-alpha source-over。
                    let tint_a = if tint == 0 { 255 } else { (tint >> 24) & 0xFF };
                    let ea = (a as u32 * tint_a + 127) / 255;
                    if ea == 0 {
                        continue;
                    }
                    self.write_overlay(i, color, ea as u8);
                } else {
                    self.depth[i] = inv;
                    if a == 255 {
                        self.pixels[i] = color;
                    } else {
                        self.pixels[i] = bl(self.pixels[i], color, a);
                    }
                    self.trace_record(i, self.trace_current_node);
                }
            }
        }
    }

    /// 立即模式（ST）加法贴图三角：深度测试保留、不写深度，像素用 [`add_bl`] 相加。
    ///
    /// 与 [`Framebuffer::tri_clip_uv`] 的几何/透视 UV 插值完全一致，仅把最终混合
    /// 从 alpha-over 换成加法、并跳过深度写入。外部 C++（renderflow）后端没有
    /// additive UV FFI（ABI 不变），因此这里始终走 CPU 像素回退。
    /// 立即模式（ST）加法贴图三角。`vertex_colors=Some` 时按重心插值顶点色，
    /// `None` 时用常量 `tint`（与 [`Framebuffer::tri_clip_uv`] 同一套 UV/深度口径）。
    #[allow(clippy::too_many_arguments)]
    fn tri_clip_uv_add(
        &mut self,
        ca: [f32; 4],
        cb: [f32; 4],
        cc: [f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &crate::texture::Texture,
        tint: u32,
        vertex_colors: Option<[u32; 3]>,
    ) {
        const EPS: f32 = 1e-4;
        if ca[3] < EPS || cb[3] < EPS || cc[3] < EPS {
            return;
        }
        let (w, h) = (self.width as f32, self.height as f32);
        let to_screen = |p: [f32; 4]| -> (f32, f32, f32) {
            let iw = 1.0 / p[3];
            let x = (p[0] * iw * 0.5 + 0.5) * w;
            let y = (1.0 - (p[1] * iw * 0.5 + 0.5)) * h;
            (x, y, iw)
        };
        let (ax, ay, ainv) = to_screen(ca);
        let (bx, by, binv) = to_screen(cb);
        let (cx, cy, cinv) = to_screen(cc);

        let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
        if area.abs() < 0.5 {
            return;
        }

        let x0 = ax.min(bx).min(cx).floor().max(self.clip.x) as i32;
        let x1 = ax.max(bx).max(cx).ceil().min(self.clip.right()) as i32;
        let y0 = ay.min(by).min(cy).floor().max(self.clip.y) as i32;
        let y1 = ay.max(by).max(cy).ceil().min(self.clip.bottom()) as i32;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let inv_area = 1.0 / area;

        let tr = if tint == 0 {
            255.0
        } else {
            ((tint >> 16) & 0xFF) as f32
        };
        let tg = if tint == 0 {
            255.0
        } else {
            ((tint >> 8) & 0xFF) as f32
        };
        let tb = if tint == 0 {
            255.0
        } else {
            (tint & 0xFF) as f32
        };

        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let row = y as usize * self.width;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let w0 = ((bx - px) * (cy - py) - (by - py) * (cx - px)) * inv_area;
                let w1 = ((cx - px) * (ay - py) - (cy - py) * (ax - px)) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                    continue;
                }
                let inv = w0 * ainv + w1 * binv + w2 * cinv;
                let i = row + x as usize;
                // 深度测试保留（原作 depthTest:true，fx/glsl.js:74），但不写深度。
                if !self.depth_passes(inv, self.depth[i]) {
                    continue;
                }

                let u = (w0 * ua * ainv + w1 * ub * binv + w2 * uc * cinv) / inv;
                let v = (w0 * va * ainv + w1 * vb * binv + w2 * vc * cinv) / inv;
                let [r, g, b, a] = tex.sample(u, v);
                if a == 0 {
                    continue;
                }
                let (mr, mg, mb) = match vertex_colors {
                    Some([c0, c1, c2]) => bary_rgb(c0, c1, c2, w0, w1, w2),
                    None => (tr, tg, tb),
                };
                let rr = (r as f32 * mr / 255.0).clamp(0.0, 255.0) as u32;
                let gg = (g as f32 * mg / 255.0).clamp(0.0, 255.0) as u32;
                let bb = (b as f32 * mb / 255.0).clamp(0.0, 255.0) as u32;
                let color = (rr << 16) | (gg << 8) | bb;
                self.pixels[i] = add_bl(self.pixels[i], color, a);
                self.trace_record(i, self.trace_current_node);
            }
        }
    }
}

/// 单条三角在指定 y 带 [y_start,y_end) 内的光栅内核。
///
/// 这是 ST（单带）与 MT（多带）共用的唯一像素实现，保证两种路径逐像素一致。
/// 只写 `pixels/depth` 中属于本带的行；调用方保证各带互不相交。
/// 返回 (三角形内像素数, 深度通过数, 纹理采样数)。
#[allow(clippy::too_many_arguments)]
fn raster_band(
    cmd: &RasterCmd,
    y_start: i32,
    y_end: i32,
    pixels: *mut u32,
    depth: *mut f32,
    width: usize,
    slop: f32,
    trace: *mut NodeWriteTrace,
) -> (u64, u64, u64) {
    let y0 = cmd.y0.max(y_start);
    let y1 = cmd.y1.min(y_end);
    if y1 <= y0 {
        return (0, 0, 0);
    }
    // 本带在分片 trace 中的行基址（分片从 y_start 行开始）。
    let trace_base = y_start.max(0) as usize * width;
    let mut tested = 0u64;
    let mut passed = 0u64;
    let mut sampled = 0u64;

    let (ar, ag, ab) = color::channels(cmd.ca);
    let (br, bg, bb) = color::channels(cmd.cb);
    let (cr, cg, cbb) = color::channels(cmd.cc);
    let tr = if cmd.tint == 0 { 255.0 } else { ((cmd.tint >> 16) & 0xFF) as f32 };
    let tg = if cmd.tint == 0 { 255.0 } else { ((cmd.tint >> 8) & 0xFF) as f32 };
    let tb = if cmd.tint == 0 { 255.0 } else { (cmd.tint & 0xFF) as f32 };
    let alpha = cmd.alpha.clamp(0.0, 1.0);

    let ax = cmd.ax; let ay = cmd.ay; let ainv = cmd.ainv;
    let bx = cmd.bx; let by = cmd.by; let binv = cmd.binv;
    let cx = cmd.cx; let cy = cmd.cy; let cinv = cmd.cinv;
    let inv_area = cmd.inv_area;

    for y in y0..y1 {
        let py = y as f32 + 0.5;
        let row = (y as usize) * width;
        for x in cmd.x0..cmd.x1 {
            let px = x as f32 + 0.5;
            let w0 = ((bx - px) * (cy - py) - (by - py) * (cx - px)) * inv_area;
            let w1 = ((cx - px) * (ay - py) - (cy - py) * (ax - px)) * inv_area;
            let w2 = 1.0 - w0 - w1;
            if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                continue;
            }
            tested += 1;
            let inv = w0 * ainv + w1 * binv + w2 * cinv;
            let di = row + x as usize;
            // 稳定深度规则：inv+bias 严格大于 stored-slop*inv 才通过。
            let stored = unsafe { *depth.add(di) };
            if !(inv + cmd.bias > stored - slop * inv) {
                continue;
            }
            passed += 1;

            match cmd.kind {
                1 => {
                    // early-z：深度通过后才做透视 UV 插值与纹理采样。
                    let u = (w0 * cmd.ua * ainv + w1 * cmd.ub * binv + w2 * cmd.uc * cinv) / inv;
                    let v = (w0 * cmd.va * ainv + w1 * cmd.vb * binv + w2 * cmd.vc * cinv) / inv;
                    let tex = unsafe { &*cmd.tex };
                    let [r, g, b, a] = tex.sample(u, v);
                    sampled += 1;
                    if a == 0 {
                        continue;
                    }
                    // UV 乘色：逐顶点 Gouraud（跨 y 带时 w0/w1/w2 由同一几何重算，
                    // 顶点色在入队时固化于 cmd.ca/cb/cc），或旧常量 tint。
                    let (mr, mg, mb) = if cmd.uv_vc {
                        bary_rgb(cmd.ca, cmd.cb, cmd.cc, w0, w1, w2)
                    } else {
                        (tr, tg, tb)
                    };
                    let rr = (r as f32 * mr / 255.0).clamp(0.0, 255.0) as u32;
                    let gg = (g as f32 * mg / 255.0).clamp(0.0, 255.0) as u32;
                    let bb = (b as f32 * mb / 255.0).clamp(0.0, 255.0) as u32;
                    let color = (rr << 16) | (gg << 8) | bb;
                    unsafe {
                        *depth.add(di) = inv;
                        if a == 255 {
                            *pixels.add(di) = color;
                        } else {
                            let dst = *pixels.add(di);
                            *pixels.add(di) = bl(dst, color, a);
                        }
                        band_trace(trace, di, trace_base, cmd.node_id);
                    }
                }
                3 => {
                    // 加法贴图（GLOW billboard）：深度测试已在上方通过，但不写深度
                    // （原作 fxMaterial depthWrite:false，fx/glsl.js:74）。
                    // 源色按贴图 alpha 加权后相加（add_bl），对应 GL_SRC_ALPHA,GL_ONE。
                    let u = (w0 * cmd.ua * ainv + w1 * cmd.ub * binv + w2 * cmd.uc * cinv) / inv;
                    let v = (w0 * cmd.va * ainv + w1 * cmd.vb * binv + w2 * cmd.vc * cinv) / inv;
                    let tex = unsafe { &*cmd.tex };
                    let [r, g, b, a] = tex.sample(u, v);
                    sampled += 1;
                    if a == 0 {
                        continue;
                    }
                    // UV 乘色：逐顶点 Gouraud（跨 y 带时 w0/w1/w2 由同一几何重算，
                    // 顶点色在入队时固化于 cmd.ca/cb/cc），或旧常量 tint。
                    let (mr, mg, mb) = if cmd.uv_vc {
                        bary_rgb(cmd.ca, cmd.cb, cmd.cc, w0, w1, w2)
                    } else {
                        (tr, tg, tb)
                    };
                    let rr = (r as f32 * mr / 255.0).clamp(0.0, 255.0) as u32;
                    let gg = (g as f32 * mg / 255.0).clamp(0.0, 255.0) as u32;
                    let bb = (b as f32 * mb / 255.0).clamp(0.0, 255.0) as u32;
                    let color = (rr << 16) | (gg << 8) | bb;
                    let dst = unsafe { *pixels.add(di) };
                    unsafe {
                        *pixels.add(di) = add_bl(dst, color, a);
                        band_trace(trace, di, trace_base, cmd.node_id);
                    }
                }
                2 => {
                    // 半透明 Gouraud：混合但不写深度（与原 tri_world_g_alpha 一致）。
                    let r = (ar as f32 * w0 + br as f32 * w1 + cr as f32 * w2) as u32;
                    let g = (ag as f32 * w0 + bg as f32 * w1 + cg as f32 * w2) as u32;
                    let b = (ab as f32 * w0 + bb as f32 * w1 + cbb as f32 * w2) as u32;
                    let dst = unsafe { *pixels.add(di) };
                    let dr = (dst >> 16) & 0xFF;
                    let dg = (dst >> 8) & 0xFF;
                    let db = dst & 0xFF;
                    let or = (r as f32 * alpha + dr as f32 * (1.0 - alpha)) as u32;
                    let og = (g as f32 * alpha + dg as f32 * (1.0 - alpha)) as u32;
                    let ob = (b as f32 * alpha + db as f32 * (1.0 - alpha)) as u32;
                    unsafe {
                        *pixels.add(di) = (or << 16) | (og << 8) | ob;
                        band_trace(trace, di, trace_base, cmd.node_id);
                    }
                }
                _ => {
                    // 不透明 Gouraud：写深度 + 颜色。
                    let r = (ar as f32 * w0 + br as f32 * w1 + cr as f32 * w2) as u32;
                    let g = (ag as f32 * w0 + bg as f32 * w1 + cg as f32 * w2) as u32;
                    let b = (ab as f32 * w0 + bb as f32 * w1 + cbb as f32 * w2) as u32;
                    unsafe {
                        *depth.add(di) = inv;
                        *pixels.add(di) = (r << 16) | (g << 8) | b;
                        band_trace(trace, di, trace_base, cmd.node_id);
                    }
                }
            }
        }
    }
    (tested, passed, sampled)
}

/// MT/ST 光栅内核的逐像素追踪钩子。`trace` 为空（追踪关闭）时只剩一次空指针
/// 判断，不做下标换算、不调用 record_write、不分配。调用方保证像素确实已写。
#[inline]
unsafe fn band_trace(
    trace: *mut NodeWriteTrace,
    global_index: usize,
    band_base: usize,
    node: u32,
) {
    if !trace.is_null() {
        (*trace).record_write(global_index - band_base, node);
    }
}

#[cfg(test)]
mod mt_tests {
    use super::*;

    /// 同一组重叠三角（含深度偏置与半透明），分别走立即 ST、队列 ST、队列 MT。
    /// 三种路径的最终像素必须逐字节一致（确定性要求）。
    fn render_scene(mt: bool, threads: usize) -> (Vec<u32>, u64, u64, u64) {
        // 立即路径不累计 flush 计数（计数仅在 MT 光栅内核里），返回值仅用于像素比对。
        let mut fb = Framebuffer::new(160, 90);
        fb.set_mt(mt, threads);
        let vp = Mat4::perspective(1.0, 16.0 / 9.0, 0.1, 100.0);

        // 红色远三角（z=-2）。
        fb.tri_world_g(
            &vp,
            Vec3::new(-1.2, -1.0, -2.0), 0x00FF0000,
            Vec3::new(1.2, -1.0, -2.0), 0x00FF0000,
            Vec3::new(0.0, 1.1, -2.0), 0x00FF0000,
        );
        // 绿色近三角（z=-1.5），带层偏置，覆盖红三角中部。
        fb.set_depth_bias(1e-4);
        fb.tri_world_g(
            &vp,
            Vec3::new(-0.8, -0.6, -1.5), 0x0000FF00,
            Vec3::new(0.8, -0.6, -1.5), 0x0000FF00,
            Vec3::new(0.0, 0.8, -1.5), 0x0000FF00,
        );
        // 蓝色半透明三角（不写深度）。
        fb.tri_world_g_alpha(
            &vp,
            Vec3::new(-0.5, -0.4, -1.2), 0x000000FF,
            Vec3::new(0.5, -0.4, -1.2), 0x000000FF,
            Vec3::new(0.0, 0.5, -1.2), 0x000000FF,
            0.5,
        );

        if mt {
            fb.flush_queue();
        }
        let ez = fb.ez_counters();
        (fb.pixels.clone(), ez.0, ez.1, ez.2)
    }

    #[test]
    fn mt_st_pixels_identical() {
        let (st, t0, p0, _) = render_scene(false, 1);
        let (q1, t1, p1, _) = render_scene(true, 1);
        let (q12, t12, p12, _) = render_scene(true, 12);
        assert_eq!(st, q1, "队列单线程与立即光栅像素不一致");
        assert_eq!(st, q12, "多线程分块与单线程像素不一致");
        // early-z：通过数不得超过三角形内像素数；MT 场景应有覆盖。
        assert!(p1 <= t1 && p12 <= t12);
        assert!(t1 > 0 && p1 > 0, "MT 场景应有覆盖像素");
        let _ = (t0, p0);
    }

    #[test]
    fn mt_flush_clears_queue_and_hash_stable() {
        let mut fb = Framebuffer::new(64, 36);
        fb.set_mt(true, 4);
        let vp = Mat4::perspective(1.0, 16.0 / 9.0, 0.1, 100.0);
        fb.tri_world_g(
            &vp,
            Vec3::new(-1.0, -1.0, -2.0), 0x00FFFFFF,
            Vec3::new(1.0, -1.0, -2.0), 0x00FFFFFF,
            Vec3::new(0.0, 1.0, -2.0), 0x00FFFFFF,
        );
        assert_eq!(fb.queued_tris(), 1);
        fb.flush_queue();
        assert_eq!(fb.queued_tris(), 0);
        let h1 = fb.mt_pixel_hash();
        assert_ne!(h1, 0);
        // 空队列 flush 不改变哈希、不报错。
        fb.flush_queue();
        assert_eq!(fb.mt_pixel_hash(), h1);
    }
}

#[cfg(test)]
mod node_trace_tests {
    use super::*;

    #[test]
    fn record_write_counts_layers_and_sorted_pairs() {
        let mut t = NodeWriteTrace::new(2, 1);
        assert!(t.writer.iter().all(|&w| w == u32::MAX));
        assert!(t.layers.iter().all(|&l| l == 0));
        t.record_write(0, 10);
        t.record_write(0, 10); // 同节点重复写不计 pair
        t.record_write(0, 20); // 10 -> 20
        t.record_write(1, 30); // 首写（背景 MAX）不计 pair
        t.record_write(1, 10); // 30 -> 10，排序键 (10,30)
        assert_eq!(t.writer, vec![20, 10]);
        assert_eq!(t.layers, vec![3, 2]);
        let mut pairs = t.pair_vec();
        pairs.sort();
        assert_eq!(pairs, vec![(10, 20, 1), (10, 30, 1)]);
    }

    #[test]
    fn merge_band_copies_rows_and_sums_pairs() {
        let mut main = NodeWriteTrace::new(4, 4);
        let mut shard = NodeWriteTrace::new(4, 2); // 只覆盖全局 y=2..4
        shard.record_write(0, 7); // 局部 (x0,row0=y2)
        shard.record_write(0, 8); // 同像素 7->8
        shard.record_write(5, 9); // 局部 index5 = row1(y3) x1
        main.merge_band(&shard, 2, 4, 4);
        // 全局下标：y2 行 = 8..11，y3 行 = 12..15。
        assert_eq!(main.writer[8], 8);
        assert_eq!(main.layers[8], 2);
        assert_eq!(main.writer[13], 9); // y3 x1
        assert_eq!(main.writer[9], u32::MAX); // y2 x1 未写，保持背景
        assert_eq!(main.pair_hits.get(&(7, 8)), Some(&1));
    }

    /// 同一组重叠三角（不透明 + 半透明），分别走立即 ST 与队列 MT，
    /// 逐像素 writer/layers/pair 必须一致（验证 MT 分片合并无丢失/无竞争）。
    fn render_traced(mt: bool, threads: usize) -> NodeWriteTrace {
        let mut fb = Framebuffer::new(160, 90);
        fb.set_mt(mt, threads);
        fb.begin_node_trace();
        let vp = Mat4::perspective(1.0, 16.0 / 9.0, 0.1, 100.0);

        fb.set_trace_node(10);
        fb.tri_world_g(
            &vp,
            Vec3::new(-1.2, -1.0, -2.0), 0x00FF0000,
            Vec3::new(1.2, -1.0, -2.0), 0x00FF0000,
            Vec3::new(0.0, 1.1, -2.0), 0x00FF0000,
        );
        fb.set_depth_bias(1e-4);
        fb.set_trace_node(20);
        fb.tri_world_g(
            &vp,
            Vec3::new(-0.8, -0.6, -1.5), 0x0000FF00,
            Vec3::new(0.8, -0.6, -1.5), 0x0000FF00,
            Vec3::new(0.0, 0.8, -1.5), 0x0000FF00,
        );
        fb.set_trace_node(30);
        fb.tri_world_g_alpha(
            &vp,
            Vec3::new(-0.5, -0.4, -1.2), 0x000000FF,
            Vec3::new(0.5, -0.4, -1.2), 0x000000FF,
            Vec3::new(0.0, 0.5, -1.2), 0x000000FF,
            0.5,
        );

        if mt {
            fb.flush_queue();
        }
        fb.take_node_trace().expect("trace 应处于开启状态")
    }

    #[test]
    fn st_and_mt_trace_identical() {
        let st = render_traced(false, 1);
        let mt1 = render_traced(true, 1);
        let mt12 = render_traced(true, 12);
        assert_eq!(st.writer, mt1.writer, "ST 与 MT(1) writer 不一致");
        assert_eq!(st.layers, mt1.layers, "ST 与 MT(1) layers 不一致");
        assert_eq!(st.writer, mt12.writer, "ST 与 MT(12) writer 不一致");
        assert_eq!(st.layers, mt12.layers, "ST 与 MT(12) layers 不一致");
        let mut pst = st.pair_vec();
        pst.sort();
        let mut pmt = mt12.pair_vec();
        pmt.sort();
        assert_eq!(pst, pmt, "ST 与 MT(12) pair 计数不一致");

        let multi = st.layers.iter().filter(|&&l| l >= 2).count();
        assert!(multi > 0, "重叠区应有多层写入像素");
        assert!(!pst.is_empty(), "重叠区应产生跨节点 pair");
    }

    #[test]
    fn disabled_trace_is_none_and_2d_uses_sentinel() {
        let mut fb = Framebuffer::new(8, 8);
        assert!(fb.take_node_trace().is_none());
        fb.add_span(0, 8, 0, 0x00FF0000, 255);
        assert!(fb.take_node_trace().is_none(), "关闭时不应产生追踪");

        fb.begin_node_trace();
        fb.add_span(0, 8, 1, 0x00FF0000, 255);
        let t = fb.take_node_trace().unwrap();
        assert_eq!(t.writer[8], TRACE_NODE_2D, "2D 覆盖层应记为哨兵");
        assert_eq!(t.layers[8], 1);
        assert_eq!(t.writer[0], u32::MAX, "未写行保持背景");
    }

    #[test]
    fn gpu_and_external_readback_markers() {
        let mut t = NodeWriteTrace::new(4, 4);
        assert_eq!(t.gpu_readback_frames, 0);
        assert_eq!(t.external_readback_frames, 0);
        t.mark_gpu_readback();
        t.mark_external_readback();
        assert_eq!(t.gpu_readback_frames, 1);
        assert_eq!(t.external_readback_frames, 1);
    }
}

#[cfg(test)]
mod uv_gouraud_tests {
    use super::*;
    use crate::raster_ext::GpuRaster;
    use crate::texture::Texture;

    /// 256×256 白贴图（任意 UV 都采样到不透明 255）。
    fn white_tex() -> Texture {
        Texture::new(4, 4, vec![255u8; 4 * 4 * 4]).unwrap()
    }

    /// 灰度贴图（R=G=B=v，A=255；注意不能把 alpha 也填成 v，否则会与清屏色混合）。
    fn gray_tex(v: u8) -> Texture {
        let mut px = vec![0u8; 4 * 4 * 4];
        for i in 0..(4 * 4) {
            px[i * 4] = v;
            px[i * 4 + 1] = v;
            px[i * 4 + 2] = v;
            px[i * 4 + 3] = 255;
        }
        Texture::new(4, 4, px).unwrap()
    }

    /// 以单位 MVP 画一个质心在屏幕 (128,128) 的大三角：
    /// A=(-1,-0.5) 红，B=(1,-0.5) 绿，C=(0,1) 蓝，z=0。
    fn draw_rgb_tri(fb: &mut Framebuffer, tex: &Texture) {
        let vp = Mat4::identity();
        fb.tri_world_uv_vc(
            &vp,
            Vec3::new(-1.0, -0.5, 0.0),
            Vec3::new(1.0, -0.5, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            0.5, 0.5, 0.5, 0.5, 0.5, 0.5,
            tex,
            0x00FF0000,
            0x0000FF00,
            0x000000FF,
            true,
        );
    }

    #[test]
    fn bary_rgb_center_is_mean_and_equal_colors_exact() {
        // 质心权重 1/3：(255,0,0)+(0,255,0)+(0,0,255) 各通道均值 85。
        let (r, g, b) = bary_rgb(0x00FF0000, 0x0000FF00, 0x000000FF, 1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0);
        assert!((r - 85.0).abs() <= 0.5 && (g - 85.0).abs() <= 0.5 && (b - 85.0).abs() <= 0.5);
        // 三顶点同色时必须精确等于该色（不能因浮点截断把 64 变成 63）。
        let (r, g, b) = bary_rgb(0x00404040, 0x00404040, 0x00404040, 0.3333333, 0.3333333, 0.3333334);
        assert_eq!((r as u32, g as u32, b as u32), (64, 64, 64));
    }

    #[test]
    fn uv_vc_center_pixel_is_three_color_mean_within_2() {
        let mut fb = Framebuffer::new(256, 256);
        let tex = white_tex();
        draw_rgb_tri(&mut fb, &tex);
        // 质心屏幕坐标 (128,128)；像素中心采样略有偏移，容差 ≤2。
        let px = fb.get(128, 128);
        let r = ((px >> 16) & 0xFF) as i32;
        let g = ((px >> 8) & 0xFF) as i32;
        let b = (px & 0xFF) as i32;
        assert!((r - 85).abs() <= 2, "中心 R={r} 偏离均值 85 超过 2: {px:#08x}");
        assert!((g - 85).abs() <= 2, "中心 G={g} 偏离均值 85 超过 2: {px:#08x}");
        assert!((b - 85).abs() <= 2, "中心 B={b} 偏离均值 85 超过 2: {px:#08x}");
    }

    #[test]
    fn uv_vc_near_vertex_matches_vertex_color() {
        let mut fb = Framebuffer::new(256, 256);
        let tex = white_tex();
        draw_rgb_tri(&mut fb, &tex);
        // A 顶点屏幕位置 (0,192)，紧邻内侧像素 (0,191) 应接近纯红。
        let px = fb.get(0, 191);
        let r = (px >> 16) & 0xFF;
        let g = (px >> 8) & 0xFF;
        let b = px & 0xFF;
        assert!(r >= 245, "近 A 顶点 R={r} 应接近 255: {px:#08x}");
        assert!(g <= 12 && b <= 12, "近 A 顶点 G/B 应接近 0: {px:#08x}");
    }

    /// 同一组重叠 UV-vc 三角（含深度与半透明加法），ST 与 MT(1)/MT(4) 必须逐字节一致。
    fn render_uv_vc_scene(mt: bool, threads: usize) -> Vec<u32> {
        let mut fb = Framebuffer::new(160, 90);
        fb.set_mt(mt, threads);
        let vp = Mat4::perspective(1.0, 16.0 / 9.0, 0.1, 100.0);
        let tex = white_tex();
        // 远红三角。
        fb.tri_world_uv_vc(
            &vp,
            Vec3::new(-1.2, -1.0, -2.0), Vec3::new(1.2, -1.0, -2.0), Vec3::new(0.0, 1.1, -2.0),
            0.5, 0.5, 0.5, 0.5, 0.5, 0.5, &tex,
            0x00FF0000, 0x00FF0000, 0x00FF0000, true,
        );
        // 近绿三角（顶点异色，真正走插值），带层偏置。
        fb.set_depth_bias(1e-4);
        fb.tri_world_uv_vc(
            &vp,
            Vec3::new(-0.8, -0.6, -1.5), Vec3::new(0.8, -0.6, -1.5), Vec3::new(0.0, 0.8, -1.5),
            0.5, 0.5, 0.5, 0.5, 0.5, 0.5, &tex,
            0x00FF0000, 0x0000FF00, 0x000000FF, true,
        );
        // 加法三角（同色，验证 add 队列也带顶点色且 ST/MT 一致）。
        fb.tri_world_uv_add(
            &vp,
            Vec3::new(-0.5, -0.4, -1.2), Vec3::new(0.5, -0.4, -1.2), Vec3::new(0.0, 0.5, -1.2),
            0.5, 0.5, 0.5, 0.5, 0.5, 0.5, &tex,
            0x00404040, 0x00404040, 0x00404040, false,
        );
        if mt {
            fb.flush_queue();
        }
        fb.pixels.clone()
    }

    #[test]
    fn uv_vc_mt_and_st_pixels_identical() {
        let st = render_uv_vc_scene(false, 1);
        let mt1 = render_uv_vc_scene(true, 1);
        let mt4 = render_uv_vc_scene(true, 4);
        assert_eq!(st, mt1, "UV-vc 队列单线程与立即光栅不一致");
        assert_eq!(st, mt4, "UV-vc 多线程分带与立即光栅不一致");
    }

    /// 旧常量 tint 接口：灰度 200 × tint 200 走截断（200*200/255=156.86→156），
    /// 且 ST/MT 逐字节一致，防止把常量路径误改成重心/四舍五入。
    #[test]
    fn constant_tint_uv_output_unchanged_and_mt_matches() {
        let vp = Mat4::identity();
        let tex = gray_tex(200);
        let draw = |mt: bool, threads: usize| -> Vec<u32> {
            let mut fb = Framebuffer::new(64, 64);
            fb.set_mt(mt, threads);
            fb.tri_world_uv(
                &vp,
                Vec3::new(-1.0, -0.5, 0.0), Vec3::new(1.0, -0.5, 0.0), Vec3::new(0.0, 1.0, 0.0),
                0.5, 0.5, 0.5, 0.5, 0.5, 0.5, &tex, 0x00C8C8C8,
            );
            if mt {
                fb.flush_queue();
            }
            fb.pixels.clone()
        };
        let st = draw(false, 1);
        let mt = draw(true, 4);
        assert_eq!(st, mt, "常量 tint 的 ST/MT 必须一致");
        // 质心像素三通道都应是截断值 156（旧公式），不是四舍五入的 157。
        let px = st[32 * 64 + 32];
        assert_eq!((px >> 16) & 0xFF, 156, "R={px:#08x}");
        assert_eq!((px >> 8) & 0xFF, 156, "G={px:#08x}");
        assert_eq!(px & 0xFF, 156, "B={px:#08x}");
    }

    /// 正交投影：必须把「正交」通知 GPU 后端并关掉深度测试；回到透视后恢复。
    ///
    /// 背景：正交下 `w` 恒为 1，深度若仍取 `1/w` 则全等，先画的天空（depthWrite）
    /// 会把之后所有网格/精灵整块判掉——无头抓帧曾因此只剩天空。
    #[test]
    fn ortho_projection_disables_depth_test_for_gpu() {
        use std::sync::{Arc, Mutex};

        struct ProjGpu {
            ortho: Arc<Mutex<Vec<bool>>>,
            depth_test: Arc<Mutex<Vec<bool>>>,
        }
        impl GpuRaster for ProjGpu {
            fn name(&self) -> &str { "proj-gpu" }
            fn begin(&mut self, _w: i32, _h: i32, _p: &[u32], _c: (f32, f32, f32, f32)) {}
            fn set_ortho_projection(&mut self, on: bool) {
                self.ortho.lock().unwrap().push(on);
            }
            fn set_depth_test(&mut self, on: bool) {
                self.depth_test.lock().unwrap().push(on);
            }
            fn tri_flat3(&mut self, _a: [f32; 4], _b: [f32; 4], _c: [f32; 4], _c0: u32, _c1: u32, _c2: u32) {}
            fn tri_uv(&mut self, _a: [f32; 4], _b: [f32; 4], _c: [f32; 4], _ua: f32, _va: f32, _ub: f32, _vb: f32, _uc: f32, _vc: f32, _t: &Texture, _tint: u32) {}
            fn end_frame(&mut self, _pixels: &mut [u32]) -> RfStats {
                RfStats::default()
            }
        }

        let ortho = Arc::new(Mutex::new(Vec::new()));
        let depth = Arc::new(Mutex::new(Vec::new()));
        let mut fb = Framebuffer::new(64, 64);
        fb.attach_gpu_raster(Box::new(ProjGpu {
            ortho: ortho.clone(),
            depth_test: depth.clone(),
        }));
        let tex = white_tex();
        let tri = |fb: &mut Framebuffer, mvp: &Mat4| {
            fb.tri_world_g(
                mvp,
                Vec3::new(-1.0, -1.0, 0.0),
                0x00FF0000,
                Vec3::new(1.0, -1.0, 0.0),
                0x00FF0000,
                Vec3::new(0.0, 1.0, 0.0),
                0x00FF0000,
            );
            fb.tri_world_uv(
                mvp,
                Vec3::new(-1.0, -1.0, 0.0), Vec3::new(1.0, -1.0, 0.0), Vec3::new(0.0, 1.0, 0.0),
                0.0, 0.0, 1.0, 0.0, 1.0, 1.0, &tex, 0,
            );
        };

        // 透视（初始态）：不下发正交标志（只做一次 bool 比较）；深度测试保持开。
        tri(&mut fb, &Mat4::perspective(1.0, 1.0, 0.1, 100.0));
        assert!(ortho.lock().unwrap().is_empty());
        assert_eq!(*depth.lock().unwrap().last().unwrap(), true);

        // 正交：通知 true 且深度测试关掉（2D 视图按画序呈现）。
        tri(&mut fb, &Mat4::orthographic(4.0, 3.0, 0.1, 100.0));
        assert_eq!(*ortho.lock().unwrap(), vec![true]);
        assert_eq!(*depth.lock().unwrap().last().unwrap(), false);

        // 同一投影重复提交不得反复下发（热路径只做一次 bool 比较）。
        tri(&mut fb, &Mat4::orthographic(4.0, 3.0, 0.1, 100.0));
        assert_eq!(ortho.lock().unwrap().len(), 1);

        // 回到透视：正交标志复位、深度测试恢复。
        tri(&mut fb, &Mat4::perspective(1.0, 1.0, 0.1, 100.0));
        assert_eq!(*ortho.lock().unwrap(), vec![true, false]);
        assert_eq!(*depth.lock().unwrap().last().unwrap(), true);
    }

    /// GPU 后端：tri_world_uv_vc 必须把三个顶点色与 depth_write 原样转发给 tri_uv3，
    /// 且不产生 CPU 像素写入（由 end_frame 回读）。
    #[test]
    fn gpu_tri_uv3_receives_vertex_colors() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        struct RecGpu {
            colors: Arc<Mutex<Vec<(u32, u32, u32)>>>,
            depth: Arc<Mutex<Vec<bool>>>,
            ended: Arc<AtomicBool>,
        }
        impl GpuRaster for RecGpu {
            fn name(&self) -> &str { "rec-uv3" }
            fn begin(&mut self, _w: i32, _h: i32, _p: &[u32], _c: (f32, f32, f32, f32)) {}
            fn tri_flat3(&mut self, _a: [f32; 4], _b: [f32; 4], _c: [f32; 4], _c0: u32, _c1: u32, _c2: u32) {}
            fn tri_uv(&mut self, _a: [f32; 4], _b: [f32; 4], _c: [f32; 4], _ua: f32, _va: f32, _ub: f32, _vb: f32, _uc: f32, _vc: f32, _t: &Texture, _tint: u32) {}
            fn tri_uv3(&mut self, _a: [f32; 4], _b: [f32; 4], _c: [f32; 4], _ua: f32, _va: f32, _ub: f32, _vb: f32, _uc: f32, _vc: f32, _t: &Texture, c0: u32, c1: u32, c2: u32, depth_write: bool) {
                self.colors.lock().unwrap().push((c0, c1, c2));
                self.depth.lock().unwrap().push(depth_write);
            }
            fn end_frame(&mut self, _pixels: &mut [u32]) -> RfStats {
                self.ended.store(true, Ordering::SeqCst);
                RfStats::default()
            }
        }

        let colors = Arc::new(Mutex::new(Vec::new()));
        let depth = Arc::new(Mutex::new(Vec::new()));
        let ended = Arc::new(AtomicBool::new(false));
        let mut fb = Framebuffer::new(64, 64);
        fb.attach_gpu_raster(Box::new(RecGpu {
            colors: colors.clone(),
            depth: depth.clone(),
            ended: ended.clone(),
        }));
        let tex = white_tex();
        fb.tri_world_uv_vc(
            &Mat4::identity(),
            Vec3::new(-1.0, -1.0, 0.0), Vec3::new(1.0, -1.0, 0.0), Vec3::new(0.0, 1.0, 0.0),
            0.0, 0.0, 1.0, 0.0, 1.0, 1.0, &tex,
            0x00FF0000, 0x0000FF00, 0x000000FF, true,
        );
        // GPU 帧尚未 end_frame，CPU 像素不应被直接写入（仍为清屏黑）。
        assert_eq!(fb.get(32, 32), 0);
        let got = colors.lock().unwrap();
        assert_eq!(*got, vec![(0x00FF0000, 0x0000FF00, 0x000000FF)]);
        assert_eq!(*depth.lock().unwrap(), vec![true]);
        let _ = ended;
    }

    /// 运行时禁止 CPU 回退（GPU-only 启动）且无 GPU 时：UV 提交被跳过并记录错误，
    /// 不允许静默出图；显式 rust 诊断（默认放行）仍可渲染。
    #[test]
    fn blocked_cpu_fallback_skips_uv_and_records_error() {
        let tex = white_tex();
        let mut blocked = Framebuffer::new(64, 64);
        blocked.set_cpu_render_allowed(false);
        blocked.tri_world_uv_vc(
            &Mat4::identity(),
            Vec3::new(-1.0, -1.0, 0.0), Vec3::new(1.0, -1.0, 0.0), Vec3::new(0.0, 1.0, 0.0),
            0.5, 0.5, 0.5, 0.5, 0.5, 0.5, &tex,
            0x00FF0000, 0x0000FF00, 0x000000FF, true,
        );
        assert_eq!(blocked.get(32, 32), 0, "禁止 CPU 回退时不应写像素");
        let err = blocked.take_uv_block_error().expect("应记录显式错误");
        assert!(err.contains("tri_world_uv_vc"), "错误应点名入口: {err}");
        // 取走后不再重复记录。
        assert!(blocked.take_uv_block_error().is_none());

        // 默认放行（离线 rust/测试）：同样输入能出图。
        let mut allowed = Framebuffer::new(64, 64);
        allowed.tri_world_uv_vc(
            &Mat4::identity(),
            Vec3::new(-1.0, -1.0, 0.0), Vec3::new(1.0, -1.0, 0.0), Vec3::new(0.0, 1.0, 0.0),
            0.5, 0.5, 0.5, 0.5, 0.5, 0.5, &tex,
            0x00FF0000, 0x0000FF00, 0x000000FF, true,
        );
        assert_ne!(allowed.get(32, 32), 0, "显式 rust 诊断应正常 CPU 渲染");
    }
}

#[cfg(test)]
mod present_hud_tests {
    use super::*;
    use crate::raster_ext::{GpuRaster, RfStats};
    use crate::texture::Texture;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    fn white_tex() -> Texture {
        Texture::new(4, 4, vec![255u8; 4 * 4 * 4]).unwrap()
    }

    /// 整帧回读型 GPU mock：`end_frame` 把 pixels 全部填成固定色。
    struct FullReadbackGpu {
        ended: Arc<AtomicBool>,
        fill: u32,
    }
    impl GpuRaster for FullReadbackGpu {
        fn name(&self) -> &str {
            "full-readback"
        }
        fn begin(&mut self, _w: i32, _h: i32, _p: &[u32], _c: (f32, f32, f32, f32)) {}
        fn tri_flat3(
            &mut self,
            _a: [f32; 4],
            _b: [f32; 4],
            _c: [f32; 4],
            _c0: u32,
            _c1: u32,
            _c2: u32,
        ) {
        }
        fn tri_uv(
            &mut self,
            _a: [f32; 4],
            _b: [f32; 4],
            _c: [f32; 4],
            _ua: f32,
            _va: f32,
            _ub: f32,
            _vb: f32,
            _uc: f32,
            _vc: f32,
            _t: &Texture,
            _tint: u32,
        ) {
        }
        fn tri_uv3(
            &mut self,
            _a: [f32; 4],
            _b: [f32; 4],
            _c: [f32; 4],
            _ua: f32,
            _va: f32,
            _ub: f32,
            _vb: f32,
            _uc: f32,
            _vc: f32,
            _t: &Texture,
            _c0: u32,
            _c1: u32,
            _c2: u32,
            _depth_write: bool,
        ) {
        }
        fn end_frame(&mut self, pixels: &mut [u32]) -> RfStats {
            for p in pixels.iter_mut() {
                *p = self.fill;
            }
            self.ended.store(true, Ordering::SeqCst);
            RfStats {
                tris: 0,
                pixels: pixels.len() as u64,
                us: 0,
                threads: 1,
                _pad: 0,
            }
        }
    }

    fn submit_one_uv_tri(fb: &mut Framebuffer) {
        let tex = white_tex();
        fb.tri_world_uv_vc(
            &Mat4::identity(),
            Vec3::new(-1.0, -1.0, 0.0),
            Vec3::new(1.0, -1.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            0.0, 0.0, 1.0, 0.0, 1.0, 1.0,
            &tex,
            0x00FF0000, 0x0000FF00, 0x000000FF,
            true,
        );
    }

    /// 1600×900 整帧 GPU 回读 = 1,440,000；HUD 精确累加；clear 按帧归零。
    #[test]
    fn readback_and_hud_counts_are_exact_and_reset_per_frame() {
        let mut fb = Framebuffer::new(1600, 900);
        assert_eq!(fb.frame_pixel_count(), 1_440_000);

        let ended = Arc::new(AtomicBool::new(false));
        fb.attach_gpu_raster(Box::new(FullReadbackGpu {
            ended: ended.clone(),
            fill: 0x00112233,
        }));
        submit_one_uv_tri(&mut fb);
        fb.flush_external();

        assert!(ended.load(Ordering::SeqCst));
        assert_eq!(fb.cpu_readback_pixels(), 1_440_000);
        assert_eq!(fb.cpu_composited_pixels(), 1_440_000);
        assert_eq!(fb.hud_composited_pixels(), 0);

        // 10×10 不透明矩形 = 100 个 HUD 像素；rect_a 开头的 flush 不应二次回读。
        fb.rect_a(Rect::new(0.0, 0.0, 10.0, 10.0), 0x00FF0000, 255);
        assert_eq!(fb.hud_composited_pixels(), 100);
        assert_eq!(fb.cpu_composited_pixels(), 1_440_100);

        // alpha=0 与裁剪外像素不计。
        fb.blend(0, 0, 0x00FF0000, 0);
        fb.blend(9999, 9999, 0x00FF0000, 255);
        assert_eq!(fb.hud_composited_pixels(), 100);

        // 下一帧 clear：计数归零、帧号自增。
        let seq_before = fb.frame_seq();
        fb.clear(0);
        assert_eq!(fb.cpu_composited_pixels(), 0);
        assert_eq!(fb.cpu_readback_pixels(), 0);
        assert_eq!(fb.hud_composited_pixels(), 0);
        assert_eq!(fb.frame_seq(), seq_before + 1);
    }

    /// 呈现钩子默认 None：不构造上下文、不改像素；安装后收到正确 ctx。
    #[test]
    fn present_hook_none_is_noop_and_some_receives_ctx() {
        let mut fb = Framebuffer::new(8, 8);
        let before = fb.pixels.clone();
        fb.emit_present(0x1234, 8, 8, false);
        assert_eq!(fb.pixels, before);

        let captured = Arc::new(Mutex::new(None::<PresentCtx>));
        let cap = captured.clone();
        fb.set_present_hook(Some(Box::new(move |c: &PresentCtx| {
            *cap.lock().unwrap() = Some(*c);
        })));
        fb.emit_present(0xABCD, 1600, 900, true);

        let c = captured.lock().unwrap().expect("hook 应被调用");
        assert_eq!(c.hwnd, 0xABCD);
        assert_eq!(c.width, 1600);
        assert_eq!(c.height, 900);
        assert!(c.pixels_on_gpu);
        assert_eq!(c.cpu_composited_pixels, 0);
        assert_eq!(c.frame_seq, fb.frame_seq());

        // 卸载后不再调用（captured 保持上一次值）。
        fb.set_present_hook(None);
        fb.emit_present(1, 8, 8, false);
        assert_eq!(captured.lock().unwrap().unwrap().hwnd, 0xABCD);
    }

    /// 装不装钩子，同一组绘制的像素必须逐位一致（默认路径零回归）。
    #[test]
    fn hook_does_not_change_rendered_pixels() {
        fn draw(fb: &mut Framebuffer) {
            fb.rect(Rect::new(1.0, 2.0, 5.0, 7.0), 0x00AABBCC);
            fb.blend(3, 4, 0x00112233, 128);
            fb.blend_span(0, 8, 6, 0x00FFFFFF, 255);
        }
        let mut a = Framebuffer::new(16, 16);
        draw(&mut a);
        let mut b = Framebuffer::new(16, 16);
        b.set_present_hook(Some(Box::new(|_c: &PresentCtx| {})));
        draw(&mut b);
        assert_eq!(a.pixels, b.pixels);
    }

    /// 独立 HUD 层默认关闭（走旧直写）；开启后只上报不写像素，take/clear 正常。
    #[test]
    fn hud_layer_default_off_and_opt_in_records_only() {
        let mut fb = Framebuffer::new(16, 16);
        assert!(!fb.hud_layer_enabled());
        assert!(fb.hud_elements().is_empty());

        // 默认关闭：record 返回 false、不收集；调用方继续走旧 fb 直写。
        assert!(!fb.hud_rect(0.0, 0.0, 4.0, 4.0, 0x00FF0000, 255));
        assert!(fb.hud_elements().is_empty());
        fb.rect(Rect::new(0.0, 0.0, 4.0, 4.0), 0x00FF0000);
        assert_eq!(fb.get(1, 1), 0x00FF0000);

        // 显式开启：只上报、不写像素。
        fb.set_hud_layer_enabled(true);
        assert!(fb.hud_layer_enabled());
        let before = fb.pixels.clone();
        assert!(fb.hud_rect(0.0, 0.0, 4.0, 4.0, 0x00FF0000, 255));
        assert!(fb.hud_text(1.0, 1.0, "HI", 8.0, 0x00FFFFFF, 255));
        assert!(fb.hud_sprite(
            0.0, 0.0, 2.0, 2.0, 7, std::ptr::null::<u32>(), 0, 0, 0.0, 0.0, 1.0, 1.0,
            0x00FFFFFF, 255
        ));
        assert_eq!(fb.hud_elements().len(), 3);
        assert_eq!(fb.pixels, before, "独立层不得改动既有 fb 像素");

        match &fb.hud_elements()[1] {
            HudElement::Text { text, size, .. } => {
                assert_eq!(text, "HI");
                assert_eq!(*size, 8.0);
            }
            _ => panic!("第二个元素应为 Text"),
        }
        match &fb.hud_elements()[2] {
            HudElement::Sprite {
                texture_id, u1, v1, ..
            } => {
                assert_eq!(*texture_id, 7);
                assert_eq!(*u1, 1.0);
                assert_eq!(*v1, 1.0);
            }
            _ => panic!("第三个元素应为 Sprite"),
        }

        // take 清空；clear 也清空。
        let taken = fb.take_hud_elements();
        assert_eq!(taken.len(), 3);
        assert!(fb.hud_elements().is_empty());
        fb.hud_rect(0.0, 0.0, 1.0, 1.0, 0, 255);
        assert_eq!(fb.hud_elements().len(), 1);
        fb.clear(0);
        assert!(fb.hud_elements().is_empty());

        // 关闭时清空未消费元素。
        fb.hud_rect(0.0, 0.0, 1.0, 1.0, 0, 255);
        assert_eq!(fb.hud_elements().len(), 1);
        fb.set_hud_layer_enabled(false);
        assert!(fb.hud_elements().is_empty());
    }

    #[test]
    fn overlay_over_pure_straight_alpha_math() {
        // 透明目标 + 不透明源：直接覆盖，alpha=255。
        assert_eq!(overlay_over(0x00000000, 0x00FF0000, 255), 0xFFFF0000);
        // 透明目标 + 半透明白：alpha=128，RGB 反预乘后仍为 255（不发黑）。
        let p = overlay_over(0x00000000, 0x00FFFFFF, 128);
        assert_eq!(p >> 24, 128);
        assert_eq!(p & 0xFFFFFF, 0xFFFFFF);
        // alpha=0 不动。
        assert_eq!(overlay_over(0x80112233, 0x00FFFFFF, 0), 0x80112233);
        // 半透明红叠在不透明蓝上：结果 alpha=255，R 约 128、B 约 127（整数舍入）。
        let q = overlay_over(0xFF0000FF, 0x00FF0000, 128);
        assert_eq!(q >> 24, 255);
        let r = (q >> 16) & 0xFF;
        let b = q & 0xFF;
        assert!((120..=136).contains(&r), "r={r}");
        assert!((120..=136).contains(&b), "b={b}");
    }

    #[test]
    fn hud_overlay_redirects_writes_and_keeps_main_counts_zero() {
        let mut fb = Framebuffer::new(8, 8);
        fb.clear(0x00000000);
        let main_before = fb.pixels.clone();

        // 未 begin：普通直写并计数（旧行为不变）。
        fb.rect_a(Rect::new(0.0, 0.0, 2.0, 2.0), 0x00FF0000, 255);
        assert_eq!(fb.hud_composited_pixels(), 4);
        assert_eq!(fb.cpu_composited_pixels(), 4);

        // 下一帧 clear 归零，进入 overlay 区间。
        fb.clear(0x00000000);
        fb.begin_hud_overlay();
        assert!(fb.hud_overlay_active());
        fb.rect_a(Rect::new(0.0, 0.0, 3.0, 2.0), 0x00FF0000, 255);
        fb.blend(4, 0, 0x0000FF00, 128);
        fb.end_hud_overlay();

        // 主帧像素与计数完全不动（HUD 没写最终帧）。
        assert_eq!(fb.pixels, main_before);
        assert_eq!(fb.hud_composited_pixels(), 0);
        assert_eq!(fb.cpu_composited_pixels(), 0);
        assert!(fb.hud_overlay_writes() > 0);
        assert!(fb.hud_overlay_has_content());

        // RGBA8 左上原点：(0,0) 为不透明红。
        let (w, h, rgba) = fb.hud_overlay_rgba().expect("应有 HUD 内容");
        assert_eq!((w, h), (8, 8));
        assert_eq!(&rgba[0..4], &[0xFF, 0x00, 0x00, 0xFF]);
        // (4,0) 为半透明绿（alpha=128）。
        let i = (0 * 8 + 4) * 4;
        assert_eq!(&rgba[i..i + 4], &[0x00, 0xFF, 0x00, 128]);

        // 回贴到主帧（capture/CPU 路径）：红块出现且计数恢复。
        fb.composite_hud_overlay();
        assert_eq!(fb.get(0, 0), 0x00FF0000);
        // 半透明绿（alpha=128）叠在黑上：bl 加权后 g≈128（0x00008000）。
        assert_eq!(fb.get(4, 0), 0x00008000);
        assert!(fb.hud_composited_pixels() >= 5);
        assert!(!fb.hud_overlay_has_content());
    }

    #[test]
    fn hud_overlay_clear_and_empty_rgba() {
        let mut fb = Framebuffer::new(4, 4);
        fb.begin_hud_overlay();
        fb.rect(Rect::new(0.0, 0.0, 1.0, 1.0), 0x00FFFFFF);
        fb.end_hud_overlay();
        assert!(fb.hud_overlay_has_content());
        fb.clear_hud_overlay();
        assert!(!fb.hud_overlay_has_content());
        assert!(fb.hud_overlay_rgba().is_none());
        // clear 也会复位 active 与计数。
        fb.begin_hud_overlay();
        fb.clear(0);
        assert!(!fb.hud_overlay_active());
        assert_eq!(fb.hud_overlay_writes(), 0);
    }

    /// 第四轮回归（编辑器 release 包文字消失）：GPU-chrome 直显路径里 chrome 底板与
    /// 文字同属 HUD 透明层；文字/图标四边形必须写进 overlay（先底板后文字、顺序保留），
    /// 不能写主帧 pixels（直显时主帧被 GPU swap 覆盖、字形会被 overlay 面板底板盖没）。
    #[test]
    fn hud_overlay_textured_quads_write_overlay_in_painter_order_not_main_pixels() {
        let mut fb = Framebuffer::new(32, 16);
        fb.clear(0x00000000);
        let main_before = fb.pixels.clone();
        // 模拟 GPU-chrome 的 chrome 阶段：CPU-2D 强制 + overlay 写入态。
        fb.set_cpu_2d_force(true);
        fb.begin_hud_overlay();
        // 先画面板底板（不透明深灰）。
        fb.rect(Rect::new(0.0, 0.0, 32.0, 16.0), 0x00202020);
        // 后画“字形”四边形：白色 2×2 贴图 + 红色 tint（alpha=254，同 UiBatch 夹值）。
        let tex = Texture::new(2, 2, vec![255u8; 2 * 2 * 4]).unwrap();
        const W: f32 = 1.0 / 7.9;
        let clip = |x: f32, y: f32| -> [f32; 4] {
            let nx = (x / 32.0) * 2.0 - 1.0;
            let ny = 1.0 - (y / 16.0) * 2.0;
            [nx * W, ny * W, 0.0, W]
        };
        let (a, b, c, d) = (clip(4.0, 4.0), clip(12.0, 4.0), clip(12.0, 12.0), clip(4.0, 12.0));
        let tint = (254u32 << 24) | 0x00FF0000;
        fb.tri_clip_uv_raw(a, b, c, 0.0, 0.0, 1.0, 0.0, 1.0, 1.0, &tex, tint);
        fb.tri_clip_uv_raw(a, c, d, 0.0, 0.0, 1.0, 1.0, 0.0, 1.0, &tex, tint);
        // 纯色三角（tri_clip_g）同样写 overlay。
        fb.tri_clip(clip(20.0, 2.0), clip(30.0, 2.0), clip(25.0, 12.0), 0x0000FF00);
        fb.end_hud_overlay();
        fb.set_cpu_2d_force(false);

        assert_eq!(fb.pixels, main_before, "overlay 区间不得写主帧 pixels");
        let (w, h, rgba) = fb.hud_overlay_rgba().expect("overlay 应有内容");
        assert_eq!((w, h), (32, 16));
        // 底板角落仍是不透明面板色。
        assert_eq!(&rgba[0..4], &[0x20, 0x20, 0x20, 0xFF]);
        // 字形四边形内部：红通道占优、alpha 仍不透明（红压在深灰底板上）。
        let i = ((8 * 32 + 8) * 4) as usize;
        assert!(
            rgba[i] > 200 && rgba[i + 1] < 40 && rgba[i + 2] < 40 && rgba[i + 3] >= 253,
            "字形四边形应叠在底板之上，实际 {:?}",
            &rgba[i..i + 4]
        );
        // 纯色三角内部：绿色占优（同样在 overlay 里）。
        let j = ((5 * 32 + 25) * 4) as usize;
        assert!(
            rgba[j] < 80 && rgba[j + 1] > 200 && rgba[j + 2] < 40,
            "纯色三角应写入 overlay，实际 {:?}",
            &rgba[j..j + 4]
        );
    }

    #[test]
    fn normalize_unit_skips_sqrt_for_already_unit_normals() {
        use crate::math::Vec3;
        // 精确单位向量：快路径原样返回（不做除法，位级一致）。
        let u = Vec3::new(0.0, 1.0, 0.0);
        assert_eq!(normalize_unit(u), u);

        // 归一化后常见的浮点误差（len² 偏离 1 在 1e-6 内）：原样保留，
        // 不引入额外舍入；长度误差远小于描边宽度阈值。
        let n = Vec3::new(0.6, 0.8, 0.0);
        let l2 = n.x * n.x + n.y * n.y + n.z * n.z;
        assert!((l2 - 1.0).abs() <= 1e-6);
        assert_eq!(normalize_unit(n), n);

        // 明显非单位向量：仍走完整归一化，长度为 1。
        let big = Vec3::new(3.0, 4.0, 0.0);
        let out = normalize_unit(big);
        let len = (out.x * out.x + out.y * out.y + out.z * out.z).sqrt();
        assert!((len - 1.0).abs() < 1e-5);
        assert!((out.x - 0.6).abs() < 1e-6);
        assert!((out.y - 0.8).abs() < 1e-6);

        // 零向量：与 Vec3::normalized 一致返回 ZERO（不产生 NaN）。
        assert_eq!(normalize_unit(Vec3::ZERO), Vec3::ZERO);
    }

    /// 统计 end_frame 调用次数的整帧回读 mock（direct 模式应一次都不调）。
    struct CountingReadbackGpu {
        end_frames: Arc<AtomicU32>,
        fill: u32,
    }
    impl GpuRaster for CountingReadbackGpu {
        fn name(&self) -> &str {
            "counting-readback"
        }
        fn begin(&mut self, _w: i32, _h: i32, _p: &[u32], _c: (f32, f32, f32, f32)) {}
        fn tri_flat3(
            &mut self,
            _a: [f32; 4],
            _b: [f32; 4],
            _c: [f32; 4],
            _c0: u32,
            _c1: u32,
            _c2: u32,
        ) {
        }
        fn tri_uv(
            &mut self,
            _a: [f32; 4],
            _b: [f32; 4],
            _c: [f32; 4],
            _ua: f32,
            _va: f32,
            _ub: f32,
            _vb: f32,
            _uc: f32,
            _vc: f32,
            _t: &Texture,
            _tint: u32,
        ) {
        }
        fn tri_uv3(
            &mut self,
            _a: [f32; 4],
            _b: [f32; 4],
            _c: [f32; 4],
            _ua: f32,
            _va: f32,
            _ub: f32,
            _vb: f32,
            _uc: f32,
            _vc: f32,
            _t: &Texture,
            _c0: u32,
            _c1: u32,
            _c2: u32,
            _depth_write: bool,
        ) {
        }
        fn end_frame(&mut self, pixels: &mut [u32]) -> RfStats {
            self.end_frames.fetch_add(1, Ordering::SeqCst);
            for p in pixels.iter_mut() {
                *p = self.fill;
            }
            RfStats {
                tris: 0,
                pixels: pixels.len() as u64,
                us: 0,
                threads: 1,
                _pad: 0,
            }
        }
    }

    /// with_raster_mut：无 GPU 返回 None；有 GPU 时闭包拿到 &mut dyn GpuRaster，
    /// 且无法借此替换后端（类型上只暴露 trait 借用）。
    #[test]
    fn with_raster_mut_none_without_gpu_and_some_with() {
        let mut fb = Framebuffer::new(8, 8);
        assert!(fb.with_raster_mut(|_g| 1u32).is_none());

        let n = Arc::new(AtomicU32::new(0));
        fb.attach_gpu_raster(Box::new(CountingReadbackGpu {
            end_frames: n.clone(),
            fill: 0x112233,
        }));
        let name_len = fb.with_raster_mut(|g| g.name().len());
        assert_eq!(name_len, Some("counting-readback".len()));
        // 仅借用，不触发 end_frame。
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    /// direct=true：不调 end_frame（无 glReadPixels/composite），回读/合成计数为 0；
    /// 切回 false 后下一帧恢复整帧回读，且像素与同场景普通帧逐位一致。
    #[test]
    fn direct_present_skips_readback_then_restores_identical_pixels() {
        let w = 64usize;
        let h = 64usize;
        let npx = (w as u64) * (h as u64);

        // 基线：普通回读帧。
        let mut base = Framebuffer::new(w, h);
        let n0 = Arc::new(AtomicU32::new(0));
        base.attach_gpu_raster(Box::new(CountingReadbackGpu {
            end_frames: n0.clone(),
            fill: 0x00112233,
        }));
        submit_one_uv_tri(&mut base);
        base.flush_external();
        assert_eq!(n0.load(Ordering::SeqCst), 1);
        assert_eq!(base.cpu_readback_pixels(), npx);
        let baseline = base.pixels.clone();

        // direct 帧。
        let mut fb = Framebuffer::new(w, h);
        let n = Arc::new(AtomicU32::new(0));
        fb.attach_gpu_raster(Box::new(CountingReadbackGpu {
            end_frames: n.clone(),
            fill: 0x00112233,
        }));
        fb.set_direct_present(true);
        assert!(fb.direct_present());
        submit_one_uv_tri(&mut fb);
        fb.flush_external();
        assert_eq!(
            n.load(Ordering::SeqCst),
            0,
            "direct 模式不得调用 end_frame/glReadPixels"
        );
        assert_eq!(fb.cpu_readback_pixels(), 0);
        assert_eq!(fb.cpu_composited_pixels(), 0);
        assert_eq!(fb.hud_composited_pixels(), 0);

        // 恢复：clear 后切回 false，下一帧正常回读，像素与基线一致。
        fb.clear(0);
        fb.set_direct_present(false);
        assert!(!fb.direct_present());
        submit_one_uv_tri(&mut fb);
        fb.flush_external();
        assert_eq!(n.load(Ordering::SeqCst), 1);
        assert_eq!(fb.cpu_readback_pixels(), npx);
        assert_eq!(fb.pixels, baseline);
    }

    #[test]
    fn hud_overlay_keep_preserves_game_hud_and_counts_both_phases() {
        let mut fb = Framebuffer::new(8, 8);
        fb.clear(0);
        // 第一阶段：游戏 HUD 画不透明红块。
        fb.begin_hud_overlay();
        fb.rect_a(Rect::new(0.0, 0.0, 2.0, 2.0), 0xFFFF0000, 255);
        fb.end_hud_overlay();
        let writes_after_hud = fb.hud_overlay_writes();
        assert!(writes_after_hud >= 4);
        assert_eq!(fb.hud_overlay[0], 0xFFFF0000);

        // 第二阶段：keep 不清空；重复进入幂等；chrome 半透明蓝 source-over 叠加。
        fb.begin_hud_overlay_keep();
        assert!(fb.hud_overlay_active());
        fb.begin_hud_overlay_keep();
        assert_eq!(fb.hud_overlay[0], 0xFFFF0000, "重复 keep 不得清空");
        fb.rect_a(Rect::new(0.0, 0.0, 1.0, 1.0), 0xFF0000FF, 128);
        fb.end_hud_overlay();

        // (1,0) 不在 1x1 蓝块内但在 2x2 红块内，保持纯红（证明未被整层清空）。
        assert_eq!(fb.hud_overlay[1], 0xFFFF0000);
        // 半透明蓝叠在不透明红上：结果仍不透明，RGB 被混合（非纯红/纯蓝）。
        let blended = fb.hud_overlay[0];
        assert_eq!(blended >> 24, 255);
        let r = (blended >> 16) & 0xFF;
        let b = blended & 0xFF;
        assert!(r < 255 && b > 0, "应发生 source-over 混合: {blended:#010x}");
        // 计数连续包含 keep 之后的 chrome 写入。
        assert!(fb.hud_overlay_writes() > writes_after_hud);
    }

    /// P0-1：GPU 直显帧跳过主帧 CPU 写与整帧 memset（cpu_offscreen=0），
    /// pixels 标记无效；HUD overlay 区间仍写透明层；关闭直显后恢复正常计数。
    #[test]
    fn direct_skips_main_cpu_writes_but_keeps_hud_overlay_and_invalidates_pixels() {
        let mut fb = Framebuffer::new(16, 16);
        // 非直显：先写一个不透明标记色。
        fb.rect_a(Rect::new(0.0, 0.0, 2.0, 2.0), 0xFF112233, 255);
        assert_eq!(fb.pixels[0], 0xFF112233);

        fb.set_direct_present(true);
        assert!(fb.direct_present());

        // 直显 clear：不 memset，旧像素保留但标记无效（capture 不得读取）。
        fb.clear(0x000000);
        assert!(!fb.pixels_valid());
        assert_eq!(fb.pixels[0], 0xFF112233, "直显 clear 不应 memset 主帧");

        // 主帧 2D 写被整体跳过：像素不变，且不计 offscreen/hud/composited。
        fb.rect_a(Rect::new(0.0, 0.0, 4.0, 4.0), 0xFFFFFFFF, 255);
        assert_eq!(fb.pixels[0], 0xFF112233);
        assert_eq!(fb.cpu_offscreen_pixels(), 0);
        assert_eq!(fb.cpu_composited_pixels(), 0);
        assert_eq!(fb.hud_composited_pixels(), 0);

        // HUD overlay 区间仍写透明层（单独 hud_overlay_writes，不计主帧）。
        fb.begin_hud_overlay();
        fb.rect_a(Rect::new(0.0, 0.0, 2.0, 2.0), 0xFFFF0000, 255);
        fb.end_hud_overlay();
        assert!(fb.hud_overlay_writes() >= 4);
        assert_eq!(fb.cpu_offscreen_pixels(), 0);

        // resolve_gpu(false) 只提交不回读，pixels 保持无效。
        fb.resolve_gpu(false);
        assert!(!fb.pixels_valid());

        // 关闭直显：clear 恢复 memset 与 valid，普通写恢复计数。
        fb.set_direct_present(false);
        fb.clear(0);
        assert!(fb.pixels_valid());
        assert_eq!(fb.pixels[0], 0);
        fb.rect_a(Rect::new(0.0, 0.0, 1.0, 1.0), 0xFFFFFFFF, 255);
        assert_eq!(fb.hud_composited_pixels(), 1);
        assert_eq!(fb.cpu_composited_pixels(), 1);
    }

    /// capture 锁定：进入 capture 立即关 direct，且锁定期间开启请求被忽略；解锁后恢复。
    #[test]
    fn capture_mode_forces_direct_off_and_blocks_enable() {
        let mut fb = Framebuffer::new(16, 16);
        assert!(!fb.capture_mode());

        fb.set_capture_mode(true);
        assert!(fb.capture_mode());
        fb.set_direct_present(true);
        assert!(!fb.direct_present(), "capture 锁定时禁止开启 direct");

        // 已在 direct 中进入 capture：立即强制关闭。
        fb.set_capture_mode(false);
        fb.set_direct_present(true);
        assert!(fb.direct_present());
        fb.set_capture_mode(true);
        assert!(!fb.direct_present());

        // 解锁后可重新开启。
        fb.set_capture_mode(false);
        fb.set_direct_present(true);
        assert!(fb.direct_present());
    }

    /// 命令行 --capture 识别：精确匹配开关，不误伤 --capture-after/json。
    #[test]
    fn capture_cli_arg_matching_is_exact() {
        assert!(Framebuffer::capture_arg_matches("--capture"));
        assert!(Framebuffer::capture_arg_matches("--capture=x.png"));
        assert!(!Framebuffer::capture_arg_matches("--capture-after"));
        assert!(!Framebuffer::capture_arg_matches("--capture-json"));
        assert!(!Framebuffer::capture_arg_matches("--capture-cam"));
    }

    /// direct 时即使引擎给 emit_present 传 pixels_on_gpu=false，ctx 也强制为 true。
    #[test]
    fn emit_present_marks_gpu_resident_in_direct_even_if_engine_passes_false() {
        let mut fb = Framebuffer::new(8, 8);
        let n = Arc::new(AtomicU32::new(0));
        fb.attach_gpu_raster(Box::new(CountingReadbackGpu {
            end_frames: n,
            fill: 0,
        }));
        let captured = Arc::new(Mutex::new(None::<PresentCtx>));
        let cap = captured.clone();
        fb.set_present_hook(Some(Box::new(move |c: &PresentCtx| {
            *cap.lock().unwrap() = Some(*c);
        })));

        fb.emit_present(1, 8, 8, false);
        assert!(!captured.lock().unwrap().unwrap().pixels_on_gpu);

        fb.set_direct_present(true);
        fb.emit_present(1, 8, 8, false);
        assert!(captured.lock().unwrap().unwrap().pixels_on_gpu);
    }
}

#[cfg(test)]
mod c20_editor_flicker_tests {
    use super::*;
    use crate::raster_ext::GpuRaster;
    use crate::texture::Texture;

    /// 记录 set_clear_color 与 resolve 状态的最小 GPU mock。
    struct ClearMock {
        clear: u32,
        mode: &'static str,
        resolved: bool,
    }
    impl GpuRaster for ClearMock {
        fn name(&self) -> &str {
            "clear-mock"
        }
        fn begin(&mut self, _w: i32, _h: i32, _p: &[u32], _c: (f32, f32, f32, f32)) {}
        fn tri_flat3(
            &mut self,
            _a: [f32; 4],
            _b: [f32; 4],
            _c: [f32; 4],
            _c0: u32,
            _c1: u32,
            _c2: u32,
        ) {
        }
        fn tri_uv(
            &mut self,
            _a: [f32; 4],
            _b: [f32; 4],
            _c: [f32; 4],
            _ua: f32,
            _va: f32,
            _ub: f32,
            _vb: f32,
            _uc: f32,
            _vc: f32,
            _tex: &Texture,
            _tint: u32,
        ) {
        }
        fn end_frame(&mut self, _pixels: &mut [u32]) -> crate::raster_ext::RfStats {
            crate::raster_ext::RfStats::default()
        }
        fn set_clear_color(&mut self, rgba: u32) {
            self.clear = rgba;
        }
        fn aa_resolve_mode(&self) -> &'static str {
            self.mode
        }
        fn last_frame_ssaa_resolved(&self) -> bool {
            self.resolved
        }
        fn as_any(&mut self) -> Option<&mut dyn std::any::Any> {
            Some(self)
        }
    }

    fn recorded_clear(fb: &mut Framebuffer) -> u32 {
        let any = fb.gpu.as_mut().unwrap().as_any().unwrap();
        any.downcast_ref::<ClearMock>().unwrap().clear
    }

    #[test]
    fn direct_clear_forwards_opaque_scene_base_and_invalidates_pixels() {
        let mut fb = Framebuffer::new(8, 8);
        fb.gpu = Some(Box::new(ClearMock {
            clear: 0,
            mode: "ssaa2",
            resolved: true,
        }));

        // 进入直显：即使构造/早先 clear 曾置 valid=true，也必须立即作废。
        fb.set_direct_present(true);
        assert!(!fb.pixels_valid());

        // game 传 0x101826：强制 alpha=255 下发。
        fb.clear(0x101826);
        assert!(!fb.pixels_valid());
        assert_eq!(recorded_clear(&mut fb), 0xFF10_1826);
        assert_eq!(fb.gpu.as_ref().unwrap().aa_resolve_mode(), "ssaa2");
        assert!(fb.resolve_ssaa_active());

        // 传 0（黑/透明）时兜底场景底色，避免透明黑闪烁。
        fb.clear(0x000000);
        assert_eq!(recorded_clear(&mut fb), 0xFF10_1826);

        // 回读分支下发透明黑，保留 CPU 底图合成。
        fb.set_direct_present(false);
        fb.clear(0x101826);
        assert_eq!(recorded_clear(&mut fb), 0x0000_0000);
        assert!(fb.pixels_valid());
    }

    #[test]
    fn resolve_readback_in_direct_session_never_marks_valid() {
        let mut fb = Framebuffer::new(8, 8);
        fb.set_direct_present(true);
        fb.clear(0x101826);
        assert!(!fb.pixels_valid());
        // 即使误调 readback=true，直显无回读，也不得置 valid。
        fb.resolve_gpu(true);
        assert!(!fb.pixels_valid());
        // 非直显回读路径才置 true（无 GPU 时 flush_gpu 直接返回，但 clear 已 fill）。
        fb.set_direct_present(false);
        fb.clear(0x101826);
        assert!(fb.pixels_valid());
    }

    #[test]
    fn composite_overlay_skips_when_pixels_invalid() {
        let mut fb = Framebuffer::new(8, 8);
        fb.set_direct_present(true);
        fb.clear(0x101826);
        // 构造一帧 HUD overlay（先分配，再直接写私有缓冲）。
        fb.begin_hud_overlay();
        fb.hud_overlay[0] = 0xFFFF_0000;
        let before = fb.pixels[0];
        fb.composite_hud_overlay();
        assert_eq!(fb.pixels[0], before, "无效 pixels 上禁止回贴 HUD");
    }

    #[test]
    fn rgba_png_has_signature_and_color_type6() {
        let rgba = vec![0xFF101826u32; 2 * 2];
        let png = encode_rgba_png(2, 2, &rgba).expect("编码成功");
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        // IHDR: 8(sig)+4(len)+4(type)+4(w)+4(h)+1(bitdepth) => color type at 25
        assert_eq!(png[25], 6, "必须是 RGBA color type 6");
        assert!(png.windows(4).any(|w| w == b"IEND"));
        // 长度不符应报错。
        assert!(encode_rgba_png(2, 2, &[0u32; 3]).is_err());
    }
}
