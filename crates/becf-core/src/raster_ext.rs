//! 外部光栅后端加载与 ABI（renderflow.dll）。
//!
//! 设计口径（docs/port/00 第 15 节）：Rust 软件光栅是基准与回退；C++ 后端
//! 实现同一语义，通过 `extern "C"` 扁平接口接收帧缓冲描述 + 三角形。
//! 跨边界只有 POD 与裸指针，缓冲由 Rust 持有（C++ 只写不分配），异常在
//! C++ 入口内收敛为错误码。
//!
//! 加载路径：由调用方给候选文件名，依次尝试 exe 同目录 / 当前目录。

use std::ffi::c_void;
#[cfg(windows)]
use std::ffi::CString;

/// 帧目标描述（与 renderflow/src/rf.h 的 `RfFrame` 逐字段一致）。
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RfFrame {
    pub width: i32,
    pub height: i32,
    pub pixels: *mut u32,
    pub depth: *mut f32,
    pub clip_x0: f32,
    pub clip_y0: f32,
    pub clip_x1: f32,
    pub clip_y1: f32,
}

/// 一帧统计（与 `RfStats` 一致）。
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RfStats {
    pub tris: u64,
    pub pixels: u64,
    pub us: u64,
    pub threads: i32,
    pub _pad: i32,
}

type FnBegin = unsafe extern "C" fn(*const RfFrame) -> i32;
type FnTriFlat = unsafe extern "C" fn(*const c_void, *const c_void, *const c_void, u32) -> i32;
type FnTriFlat3 =
    unsafe extern "C" fn(*const c_void, *const c_void, *const c_void, u32, u32, u32) -> i32;
#[allow(clippy::type_complexity)]
type FnTriUv = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const c_void,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    *const c_void,
    i32,
    i32,
    i32,
    i32,
    u32,
) -> i32;
type FnEnd = unsafe extern "C" fn() -> i32;
type FnStats = unsafe extern "C" fn(*mut RfStats) -> i32;

// 2026-12-15 Android 交叉编译门控：kernel32 仅 Windows 存在。
// 本模块的 GpuRaster/RfStats/RfFrame 等契约跨平台保留（framebuffer/becf-gpu 依赖），
// 仅动态加载 renderflow.dll 的 FFI 与 load/Drop 走 Windows；Android 用下方桩返回 Unsupported。
#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(name: *const u8) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    fn FreeLibrary(module: *mut c_void) -> i32;
}

/// 已加载的 C++ 光栅后端。
pub struct ExtRaster {
    lib: *mut c_void,
    pub version: u32,
    pub path: String,
    begin: FnBegin,
    tri_flat: FnTriFlat,
    tri_flat3: FnTriFlat3,
    tri_uv: FnTriUv,
    end: FnEnd,
    stats: FnStats,
}

impl ExtRaster {
    /// 尝试加载；失败返回可读原因（不 panic）。
    #[cfg(windows)]
    pub fn load(candidates: &[&str]) -> Result<ExtRaster, String> {
        let mut tried = Vec::new();
        for cand in candidates {
            let cstr = match CString::new(cand.as_bytes()) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let lib = unsafe { LoadLibraryA(cstr.as_ptr() as *const u8) };
            tried.push(format!("{cand}({lib:p})"));
            if lib.is_null() {
                continue;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let n = CString::new($name).unwrap();
                    let p = unsafe { GetProcAddress(lib, n.as_ptr() as *const u8) };
                    if p.is_null() {
                        unsafe { FreeLibrary(lib) };
                        return Err(format!("renderflow 缺少导出 {}", $name));
                    }
                    unsafe { std::mem::transmute::<*mut c_void, $ty>(p) }
                }};
            }
            let begin = sym!("rf_begin_frame", FnBegin);
            let tri_flat = sym!("rf_tri_flat", FnTriFlat);
            let tri_flat3 = sym!("rf_tri_flat3", FnTriFlat3);
            let tri_uv = sym!("rf_tri_uv", FnTriUv);
            let end = sym!("rf_end_frame", FnEnd);
            let stats = sym!("rf_frame_stats", FnStats);
            let ver_name = CString::new("rf_version").unwrap();
            let vp = unsafe { GetProcAddress(lib, ver_name.as_ptr() as *const u8) };
            let version = if vp.is_null() {
                0
            } else {
                let f: unsafe extern "C" fn() -> u32 =
                    unsafe { std::mem::transmute(vp) };
                unsafe { f() }
            };
            return Ok(ExtRaster {
                lib,
                version,
                path: cand.to_string(),
                begin,
                tri_flat,
                tri_flat3,
                tri_uv,
                end,
                stats,
            });
        }
        Err(format!("renderflow.dll 未找到（尝试：{}）", tried.join(", ")))
    }

    /// Android/非 Windows：renderflow 动态库加载暂未接线（GAP-ANDROID-RENDERFLOW-LOAD）。
    /// 不 panic、不假装加载成功；调用方按 Err 走既有回退路径。
    #[cfg(not(windows))]
    pub fn load(_candidates: &[&str]) -> Result<ExtRaster, String> {
        Err(
            "[Unsupported] renderflow 动态加载仅实现于 Windows（kernel32 LoadLibraryA）；\
             Android 需用 librenderflow.so 并经 dlopen/AAsset 路径接线（GAP-ANDROID-RENDERFLOW-LOAD）"
                .to_string(),
        )
    }

    pub fn begin(&self, f: &RfFrame) -> i32 {
        if self.version < 1 {
            return -1;
        }
        unsafe { (self.begin)(f) }
    }

    pub fn tri_flat(&self, a: &[f32; 4], b: &[f32; 4], c: &[f32; 4], color: u32) -> i32 {
        unsafe {
            (self.tri_flat)(
                a.as_ptr() as *const c_void,
                b.as_ptr() as *const c_void,
                c.as_ptr() as *const c_void,
                color,
            )
        }
    }

    pub fn tri_flat3(
        &self,
        a: &[f32; 4],
        b: &[f32; 4],
        c: &[f32; 4],
        c0: u32,
        c1: u32,
        c2: u32,
    ) -> i32 {
        unsafe {
            (self.tri_flat3)(
                a.as_ptr() as *const c_void,
                b.as_ptr() as *const c_void,
                c.as_ptr() as *const c_void,
                c0,
                c1,
                c2,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tri_uv(
        &self,
        a: &[f32; 4],
        b: &[f32; 4],
        c: &[f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: *const u8,
        tw: i32,
        th: i32,
        filter: i32,
        wrap: i32,
        tint: u32,
    ) -> i32 {
        unsafe {
            (self.tri_uv)(
                a.as_ptr() as *const c_void,
                b.as_ptr() as *const c_void,
                c.as_ptr() as *const c_void,
                ua,
                va,
                ub,
                vb,
                uc,
                vc,
                tex as *const c_void,
                tw,
                th,
                filter,
                wrap,
                tint,
            )
        }
    }

    pub fn end_frame(&self) -> i32 {
        unsafe { (self.end)() }
    }

    pub fn frame_stats(&self) -> Option<RfStats> {
        let mut s = RfStats::default();
        let rc = unsafe { (self.stats)(&mut s) };
        if rc == 0 {
            Some(s)
        } else {
            None
        }
    }
}

impl Drop for ExtRaster {
    fn drop(&mut self) {
        #[cfg(windows)]
        if !self.lib.is_null() {
            unsafe {
                FreeLibrary(self.lib);
            }
            self.lib = std::ptr::null_mut();
        }
        // 非 Windows：lib 恒为 null（load 桩不构造实例），无需释放。
        #[cfg(not(windows))]
        {
            let _ = self.lib;
        }
    }
}

/// GPU 光栅后端契约（进程内实现，不走 DLL ABI）。
///
/// 与 [`ExtRaster`] 的区别：C++ 后端在 CPU 上逐像素填充，GPU 后端接收
/// **裁剪空间三角形**，把透视除法、扫描转换、深度测试、纹理采样、混合
/// 全部交给 GPU；一帧结束后回读到调用方的像素缓冲。
///
/// 约定（与 `Framebuffer::project` / `tri_clip_g` / GL 固定管线逐项一致）：
/// * 顶点为裁剪空间 `[x, y, z, w]`，`w<=1e-4`（相机后方）的三角形整枚丢弃；
///   后端内部做 `x/w、y/w` 到屏幕像素的映射（y 向下），深度取 `inv=1/w`；
/// * 深度比较方向为“越大越近”，深度缓冲初值 0；
/// * 颜色 `0xAARRGGBB`：纯色三角的 alpha 会被 framebuffer 掩码为 0，后端必须把
///   alpha=0 视作不透明 255（与 GL 路径一致），不能按 0 做透明混合；
/// * 纹理为 RGBA8，UV 原点在左上（与 CPU 像素行序一致）。
pub trait GpuRaster {
    /// 后端名（日志/状态栏用，如 "gpu-gl"、"gpu-vk(...)"）。
    fn name(&self) -> &str;

    /// 后端短标识：`"vk"` / `"gl"`。状态面板 `active_backend` 用它，
    /// 不许再上报笼统的 `"gpu"`。
    fn kind(&self) -> &'static str {
        "gpu"
    }

    /// 诊断/运行日志：本帧实际 draw call 数（默认未知 = 0）。
    fn frame_draw_calls(&self) -> u64 {
        0
    }

    /// 诊断/运行日志：本帧提交的三角形数（默认未知 = 0）。
    fn frame_triangles(&self) -> u64 {
        0
    }

    /// 诊断/运行日志：适配器信息（GL_VERSION / RENDERER / VENDOR 等）。
    fn info_line(&self) -> Option<&str> {
        None
    }

    /// 开始一帧。`pixels` 是当前 CPU 帧缓冲内容（GPU 以其为底图，
    /// 保证 3D 之前的 2D 背景与半透明混合结果一致）；`clip` = (x0, y0, x1, y1)。
    fn begin(&mut self, width: i32, height: i32, pixels: &[u32], clip: (f32, f32, f32, f32));

    /// 声明「接下来这批三角形用的是正交投影」（`clip.w` 恒为 1）。
    ///
    /// 正交下 `inv = 1/w` 对每个顶点都等于 1，深度会退化成同一个值：深度比较方向是
    /// 「越大越近、初值 0」，于是先画的天空（`depthWrite=true`）之后所有几何都被等深度
    /// 判掉，整帧只剩天空。后端收到 `true` 时应改用裁剪 z 造深度（近大远小，单调）。
    ///
    /// 默认空实现 = 保持旧口径（`1/w`）：透视路径完全不受影响；尚未实现该逻辑的后端
    /// （如 VK）行为不变，由调用方在文档里注明限制。
    fn set_ortho_projection(&mut self, _on: bool) {}

    /// 开/关深度测试（默认空实现）。
    ///
    /// 2D 精灵按 `sorting_layer/order` 的画序自后向前提交，**语义上不参与深度竞争**：
    /// 留着深度测试只会让先画的天空（或同深度的后一遍天空）把精灵整块判掉。
    /// 因此精灵段显式关深度测试、画序即层级。
    fn set_depth_test(&mut self, _on: bool) {}

    /// Gouraud 三角（三顶点异色）。
    fn tri_flat3(
        &mut self,
        a: [f32; 4],
        b: [f32; 4],
        c: [f32; 4],
        c0: u32,
        c1: u32,
        c2: u32,
    );

    /// 贴图三角（顶点 UV + 全局 tint）。
    #[allow(clippy::too_many_arguments)]
    fn tri_uv(
        &mut self,
        a: [f32; 4],
        b: [f32; 4],
        c: [f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &crate::texture::Texture,
        tint: u32,
    );

    /// 贴图三角 + 逐顶点乘色（模型逐顶点光照）。默认实现退化为单色 tint。
    ///
    /// `depth_write=false` 用于原作的"面部线条"（睫毛/眼线/眉/嘴，见 `celmat.js:1255`
    /// 的 `transparent:true, depthWrite:false`）：它们不该把后面的眼白/脸挡掉。
    #[allow(clippy::too_many_arguments)]
    fn tri_uv3(
        &mut self,
        a: [f32; 4],
        b: [f32; 4],
        c: [f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &crate::texture::Texture,
        c0: u32,
        c1: u32,
        c2: u32,
        depth_write: bool,
    ) {
        let _ = (c1, c2, depth_write);
        self.tri_uv(a, b, c, ua, va, ub, vb, uc, vc, tex, c0);
    }

    /// 新一帧开始（CPU 帧缓冲已被 clear 清空）：下一帧需要重传底图并清深度。
    fn new_frame(&mut self) {}

    /// 帧内致命错误（如 `VK_ERROR_DEVICE_LOST`）。返回 `Some` 后帧缓冲/应用
    /// 应上报并尝试回退；实现须保证错误后仍可安全 `drop`。默认无错误。
    fn fatal_error(&mut self) -> Option<String> {
        None
    }

    /// 反向壳描边（`celmat.js:1290-1310` `buildOutlines`）：只有背面可见，用来画剪影墨线。
    /// 默认实现什么都不画（CPU/外部后端没有裁剪面开关，宁可不画也不要糊住模型）。
    fn tri_flat3_outline(&mut self, a: [f32; 4], b: [f32; 4], c: [f32; 4], color: u32) {
        let _ = (a, b, c, color);
    }

    /// 加法混合层（头发高光带 `uHairB` 这类"加光"用）：与已有像素相加、不写深度。
    /// 默认实现什么都不画（CPU/外部后端保持原样）。
    fn tri_flat3_add(&mut self, a: [f32; 4], b: [f32; 4], c: [f32; 4], color: u32) {
        let _ = (a, b, c, color);
    }

    /// 贴图加法混合三角（火焰/光晕等 GLOW billboard）：源色按贴图 alpha 加权后与目标
    /// 相加，深度测试保留、不写深度。
    ///
    /// 出处：原作 `fx/glsl.js:3-5,52` 的预乘方程（纯 GLOW 粒子 `alpha=0` 时等价
    /// `glBlendFunc(GL_ONE, GL_ONE)`），材质 `depthWrite:false, depthTest:true`
    /// （`fx/glsl.js:69-78`）。
    ///
    /// 默认实现沿用 [`GpuRaster::tri_uv3`] 的 `depth_write` 先例：退化为普通贴图三角
    /// （`tri_uv`），不破坏既有 GpuRaster 实现与 C++/renderflow 的 FFI ABI。
    /// 真正的加法在 GL 后端覆盖；CPU 帧缓冲路径（`Framebuffer::tri_world_uv_add`）
    /// 不经过本 trait，直接做像素加法。
    #[allow(clippy::too_many_arguments)]
    fn tri_uv3_add(
        &mut self,
        a: [f32; 4],
        b: [f32; 4],
        c: [f32; 4],
        ua: f32,
        va: f32,
        ub: f32,
        vb: f32,
        uc: f32,
        vc: f32,
        tex: &crate::texture::Texture,
        c0: u32,
        c1: u32,
        c2: u32,
        depth_write: bool,
    ) {
        let _ = (c1, c2, depth_write);
        self.tri_uv(a, b, c, ua, va, ub, vb, uc, vc, tex, c0);
    }

    /// 结束一次落盘：GPU 结果回写进 `pixels`（0x00RRGGBB），返回统计。
    fn end_frame(&mut self, pixels: &mut [u32]) -> RfStats;

    /// 直显帧尾（G6.1）：flush 剩余批次、把 SSAA 2× FBO resolve 到默认帧缓冲，
    /// 但**不** `glReadPixels`、**不**做 CPU 合成。随后调用方叠加 HUD 四边形并
    /// [`GpuRaster::swap_present`]。
    ///
    /// 默认空实现：rust/cpp/测试录制器没有 GPU FBO/swap，无需处理。
    /// 仅 GL 后端覆盖；`--capture` 离屏路径仍走 [`GpuRaster::end_frame`]。
    fn finish_frame_no_readback(&mut self) {}

    // ---- G6.1 可见窗口直显（默认全部不支持，不破坏 rust/cpp/测试后端）----

    /// 把 GPU 上下文绑定到应用【可见窗口】HWND（Windows）。
    ///
    /// 默认返回 false：CPU/rust 后端、C++ 外部后端与测试录制器无需实现。
    /// 仅在非 `--capture` 的交互呈现路径调用；`--capture` 必须继续使用离屏
    /// 隐藏窗 + `end_frame` 回读，不得改走可见窗 swap。
    fn attach_visible_hwnd(&mut self, _hwnd: *mut std::ffi::c_void) -> bool {
        false
    }

    /// 切换"整帧渲染到可见窗 DC"（G6.1）。
    ///
    /// 直显探测成功、app 开启 `set_direct_present(true)` 后置 `true`，使后端
    /// `begin()` 把 GL 上下文保持在可见 DC；直显失败回退 CPU 或 `--capture` 时
    /// 必须置 `false`，恢复隐藏 DC 离屏回读。默认空实现（非 GL 后端无需处理）。
    fn set_direct_render(&mut self, _on: bool) {}

    /// 设置下一帧 GPU 清屏色（打包 `0xAARRGGBB`）。
    ///
    /// 直显帧由 `Framebuffer::clear` 转发【不透明】场景底色：直显时 CPU 背景
    /// 矩形被跳过（`direct_main_write_skipped`），若 GL 仍清透明黑，DWM alpha
    /// 合成会让未被 HUD 四边形覆盖的区域随帧闪烁。回读路径传 `0x00000000`，
    /// 保留 CPU 底图与 GL 回读的 alpha 合成。默认空实现（后端保持自身清屏）。
    fn set_clear_color(&mut self, _rgba: u32) {}

    /// 实际 AA/resolve 模式：`"off"` / `"msaa4"` / `"msaa8"` / `"ssaa2"`。
    /// 供 `[fr] resolve_ssaa` 字段上报真值（不再是占位 `direct`）。
    fn aa_resolve_mode(&self) -> &'static str {
        "off"
    }

    /// 上一帧是否真正执行了 SSAA FBO→默认 FB 的 blit resolve。
    /// 仅在帧尾 resolve 实际发生时为 true；MSAA 默认 FB 由驱动在 swap 时解析，
    /// 不计入此布尔。默认 false。
    fn last_frame_ssaa_resolved(&self) -> bool {
        false
    }

    /// 把当前后缓冲交换到可见窗口（Win32 `SwapBuffers`）。
    ///
    /// 仅在 [`GpuRaster::attach_visible_hwnd`] 成功、且本帧不走离屏 capture 时调用。
    /// 默认 false（未直显）；调用方必须回退到既有 CPU 合成 + softbuffer 路径，
    /// 严禁把"隐藏窗渲染 → CPU 回读 → 贴图"上报成 GPU 直显。
    fn swap_present(&mut self) -> bool {
        false
    }

    /// 上传独立 HUD 层（RGBA8，左上原点、行序自上而下）为纹理。
    ///
    /// HUD 独立层由 L 组 framebuffer 提供缓冲、B 组绘制；在该层落地前不应被调用。
    /// 默认 false（不支持）。
    fn upload_hud_layer(&mut self, _width: u32, _height: u32, _rgba: &[u8]) -> bool {
        false
    }

    /// 在已上传 HUD 纹理后，按屏幕逻辑矩形（左上原点、y 向下）绘制叠加四边形。
    /// 默认 false。
    fn draw_hud_quad(
        &mut self,
        _x: f32,
        _y: f32,
        _w: f32,
        _h: f32,
        _screen_w: f32,
        _screen_h: f32,
    ) -> bool {
        false
    }

    /// Android 方案 2：softbuffer 回读合成路径下，把最终 CPU 帧（XRGB8888→RGBA8，
    /// alpha 强制 255）上传为纹理，等比 letterbox 到真实 EGL surface 并画全屏 quad，
    /// 随后由调用方 `swap_present`。PC 走 softbuffer/GDI，默认不支持（false）。
    /// 这是“GPU 几何回读 + CPU 合成后的上屏拷贝”，不是 CPU 光栅化几何。
    fn present_upload_frame(&mut self, _width: u32, _height: u32, _rgba: &[u8]) -> bool {
        false
    }

    /// 最近一次 [`GpuRaster::swap_present`] 是否成功（供 app/报告统计直显状态）。
    fn direct_present_active(&self) -> bool {
        false
    }

    /// 等价 downcast：在不破坏 trait 对象安全的前提下取具体后端
    /// （如 `GlFixedRaster`）。默认 None；需要 GL 特有能力（外部 HWND 绑定、
    /// HUD 纹理）时由具体后端覆盖。
    fn as_any(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }
}

/// 候选路径：exe 同目录优先，其次当前目录（开发态 target/release）。
pub fn default_candidates() -> Vec<String> {
    let mut v = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            v.push(dir.join("renderflow.dll").to_string_lossy().to_string());
        }
    }
    v.push("renderflow.dll".to_string());
    v
}
