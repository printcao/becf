//! GPU 场景管线（GL 4.3+）：世界空间顶点 + 着色器光照 + 深度/阴影 FBO。
//!
//! 定位（用户硬口径 2026-12-14）：**光照/阴影/反射/水面全部在 GPU**，CPU 只做
//! 场景上传、命令提交与资源管理，**不做逐像素绘制、不做逐顶点光照、不做光追**。
//!
//! 与既有 `gl_fixed` 的区别：
//! * `gl_fixed` 是 GL 1.1 固定管线 + **CPU 算好的顶点色**（扫描转换器角色）；
//! * 本模块是真正的着色器管线：顶点带 `pos/normal/uv/albedo` 上传，灯光/材质/相机
//!   走 uniform（含 std140 UBO 灯光数组），阴影贴图走深度纹理 + 硬件 PCF 比较采样。
//!
//! 出图模型：GPU 主帧。`begin()` 绑定离屏 FBO（可选 MSAA）→ `draw()` 提交网格 →
//! `end_frame()` 解析 MSAA 并回读（`--capture` 用）或由调用方 `blit_to_default()`
//! 后 `SwapBuffers`（直显用）。CPU 侧不持有任何像素缓冲。
//!
//! 已实现（G0/G1）：
//! * 世界空间 VBO（pos/normal/uv/albedo）+ 每条网格 model 矩阵；
//! * 灯光：Directional / Point / Spot / Ambient，距离衰减（URP 口径）、内外锥；
//! * 阴影：方向光正交深度图、聚光透视深度图、点光立方体 6 面深度图 + 3×3 PCF；
//! * 材质：albedo / roughness / metallic / emissive，GGX 高光 + Lambert 漫反射。
//!
//! 尚未实现（后续里程碑）：平面反射/水面（G2）、VK 硬件光追（G4）。

use std::ffi::{c_char, c_void, CStr, CString};

use becf_core::math::Mat4;

// ───────────────────────────── GL 类型与函数装载 ─────────────────────────────

type Hdc = *mut c_void;
type Hglrc = *mut c_void;

// WGL 仅存在于 Windows；Android 走 android_egl 的 EGL/GLES3 路径，
// 绝不能把 ChoosePixelFormat/wgl* 等符号带进 arm64 .so（dlopen 失败红线）。
#[cfg(windows)]
#[link(name = "opengl32")]
extern "system" {
    fn wglGetProcAddress(name: *const c_char) -> *mut c_void;
    fn wglCreateContext(hdc: Hdc) -> Hglrc;
    fn wglMakeCurrent(hdc: Hdc, hglrc: Hglrc) -> i32;
    fn wglDeleteContext(hglrc: Hglrc) -> i32;
}

// GL1.1 直接调用：Windows 由 opengl32 导出；Android 由 GLESv2 在最终链接期解析。
#[cfg_attr(windows, link(name = "opengl32"))]
extern "system" {
    fn glGetString(name: u32) -> *const u8;
    fn glGetError() -> u32;
    fn glViewport(x: i32, y: i32, w: i32, h: i32);
    fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    fn glClearDepth(d: f64);
    fn glClear(mask: u32);
    fn glEnable(cap: u32);
    fn glDisable(cap: u32);
    fn glDepthFunc(f: u32);
    fn glDepthMask(flag: u8);
    fn glBlendFunc(sfactor: u32, dfactor: u32);
    fn glCullFace(mode: u32);
    fn glFrontFace(mode: u32);
    fn glPolygonOffset(factor: f32, units: f32);
    fn glDrawElements(mode: u32, count: i32, ty: u32, idx: *const c_void);
    fn glDrawArrays(mode: u32, first: i32, count: i32);
    fn glReadPixels(x: i32, y: i32, w: i32, h: i32, fmt: u32, ty: u32, data: *mut c_void);
    fn glFinish();
    fn glFlush();
    fn glGenTextures(n: i32, out: *mut u32);
    fn glBindTexture(target: u32, tex: u32);
    fn glTexImage2D(
        target: u32,
        level: i32,
        internal: i32,
        w: i32,
        h: i32,
        border: i32,
        fmt: u32,
        ty: u32,
        data: *const c_void,
    );
    fn glTexParameteri(target: u32, pname: u32, param: i32);
    fn glDeleteTextures(n: i32, tex: *const u32);
    fn glPixelStorei(pname: u32, param: i32);
    fn glEnableClientState(cap: u32);
    fn glDisableClientState(cap: u32);
    fn glVertexPointer(size: i32, ty: u32, stride: i32, p: *const c_void);
    fn glNormalPointer(ty: u32, stride: i32, p: *const c_void);
    fn glColorPointer(size: i32, ty: u32, stride: i32, p: *const c_void);
}

macro_rules! gl_fns {
    ($( $field:ident : $name:literal as $ty:ty ),* $(,)?) => {
        #[allow(non_snake_case)]
        struct GlFns {
            version: String,
            $( $field: Option<$ty>, )*
        }
        impl GlFns {
            fn load() -> Self {
                let version = unsafe {
                    let p = glGetString(GL_VERSION);
                    if p.is_null() {
                        "<null>".into()
                    } else {
                        CStr::from_ptr(p as *const c_char).to_string_lossy().into_owned()
                    }
                };
                Self {
                    version,
                    $( $field: proc_addr($name).map(|p| unsafe {
                        std::mem::transmute::<*mut c_void, $ty>(p)
                    }), )*
                }
            }
            /// 缺函数时返回缺失名单（空 = 全部可用）。
            fn missing(&self) -> Vec<&'static str> {
                let mut v = Vec::new();
                $( if self.$field.is_none() { v.push($name); } )*
                v
            }
        }
    };
}

#[cfg(windows)]
fn proc_addr(name: &str) -> Option<*mut c_void> {
    let c = CString::new(name).ok()?;
    let p = unsafe { wglGetProcAddress(c.as_ptr()) };
    if p.is_null() {
        None
    } else {
        Some(p)
    }
}

// 非 Windows：本桌面场景不建 GL 上下文（new 直接 Err），函数指针装载留空。
// Android 的 EGL/GLES3 由 android_egl 单例负责，不走这里。
#[cfg(not(windows))]
fn proc_addr(_name: &str) -> Option<*mut c_void> {
    None
}

type FnCreateShader = unsafe extern "system" fn(u32) -> u32;
type FnShaderSource = unsafe extern "system" fn(u32, i32, *const *const c_char, *const i32);
type FnCompileShader = unsafe extern "system" fn(u32);
type FnGetShaderiv = unsafe extern "system" fn(u32, u32, *mut i32);
type FnGetShaderInfoLog = unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char);
type FnCreateProgram = unsafe extern "system" fn() -> u32;
type FnAttachShader = unsafe extern "system" fn(u32, u32);
type FnLinkProgram = unsafe extern "system" fn(u32);
type FnGetProgramiv = unsafe extern "system" fn(u32, u32, *mut i32);
type FnGetProgramInfoLog = unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char);
type FnUseProgram = unsafe extern "system" fn(u32);
type FnDeleteShader = unsafe extern "system" fn(u32);
type FnDeleteProgram = unsafe extern "system" fn(u32);
type FnGetUniformLocation = unsafe extern "system" fn(u32, *const c_char) -> i32;
type FnUniform1i = unsafe extern "system" fn(i32, i32);
type FnUniform1f = unsafe extern "system" fn(i32, f32);
type FnUniform2f = unsafe extern "system" fn(i32, f32, f32);
type FnUniform3f = unsafe extern "system" fn(i32, f32, f32, f32);
type FnUniformMatrix4fv = unsafe extern "system" fn(i32, i32, u8, *const f32);
type FnUniformBlockBinding = unsafe extern "system" fn(u32, u32, u32);
type FnGenBuffers = unsafe extern "system" fn(i32, *mut u32);
type FnBindBuffer = unsafe extern "system" fn(u32, u32);
type FnBufferData = unsafe extern "system" fn(u32, isize, *const c_void, u32);
type FnDeleteBuffers = unsafe extern "system" fn(i32, *const u32);
type FnGenVertexArrays = unsafe extern "system" fn(i32, *mut u32);
type FnBindVertexArray = unsafe extern "system" fn(u32);
type FnDeleteVertexArrays = unsafe extern "system" fn(i32, *const u32);
type FnEnableVertexAttribArray = unsafe extern "system" fn(u32);
type FnVertexAttribPointer = unsafe extern "system" fn(u32, i32, u32, u8, i32, *const c_void);
type FnGenFramebuffers = unsafe extern "system" fn(i32, *mut u32);
type FnBindFramebuffer = unsafe extern "system" fn(u32, u32);
type FnFramebufferTexture2D = unsafe extern "system" fn(u32, u32, u32, u32, i32);
type FnCheckFramebufferStatus = unsafe extern "system" fn(u32) -> u32;
type FnDrawBuffers = unsafe extern "system" fn(i32, *const u32);
type FnDeleteFramebuffers = unsafe extern "system" fn(i32, *const u32);
type FnGenRenderbuffers = unsafe extern "system" fn(i32, *mut u32);
type FnBindRenderbuffer = unsafe extern "system" fn(u32, u32);
type FnRenderbufferStorage = unsafe extern "system" fn(u32, u32, i32, i32);
type FnRenderbufferStorageMultisample = unsafe extern "system" fn(u32, i32, u32, i32, i32);
type FnFramebufferRenderbuffer = unsafe extern "system" fn(u32, u32, u32, u32);
type FnDeleteRenderbuffers = unsafe extern "system" fn(i32, *const u32);
type FnBlitFramebuffer = unsafe extern "system" fn(i32, i32, i32, i32, i32, i32, i32, i32, u32, u32);
type FnActiveTexture = unsafe extern "system" fn(u32);
type FnGenerateMipmap = unsafe extern "system" fn(u32);
type FnBindBufferBase = unsafe extern "system" fn(u32, u32, u32);
type FnBufferSubData = unsafe extern "system" fn(u32, isize, isize, *const c_void);
type FnGetUniformBlockIndex = unsafe extern "system" fn(u32, *const c_char) -> u32;
type FnGetIntegerv = unsafe extern "system" fn(u32, *mut i32);
type FnTexParameterf = unsafe extern "system" fn(u32, u32, f32);

gl_fns! {
    create_shader: "glCreateShader" as FnCreateShader,
    shader_source: "glShaderSource" as FnShaderSource,
    compile_shader: "glCompileShader" as FnCompileShader,
    get_shaderiv: "glGetShaderiv" as FnGetShaderiv,
    get_shader_info_log: "glGetShaderInfoLog" as FnGetShaderInfoLog,
    create_program: "glCreateProgram" as FnCreateProgram,
    attach_shader: "glAttachShader" as FnAttachShader,
    link_program: "glLinkProgram" as FnLinkProgram,
    get_programiv: "glGetProgramiv" as FnGetProgramiv,
    get_program_info_log: "glGetProgramInfoLog" as FnGetProgramInfoLog,
    use_program: "glUseProgram" as FnUseProgram,
    delete_shader: "glDeleteShader" as FnDeleteShader,
    delete_program: "glDeleteProgram" as FnDeleteProgram,
    get_uniform_location: "glGetUniformLocation" as FnGetUniformLocation,
    uniform1i: "glUniform1i" as FnUniform1i,
    uniform1f: "glUniform1f" as FnUniform1f,
    uniform2f: "glUniform2f" as FnUniform2f,
    uniform3f: "glUniform3f" as FnUniform3f,
    uniform_matrix4fv: "glUniformMatrix4fv" as FnUniformMatrix4fv,
    uniform_block_binding: "glUniformBlockBinding" as FnUniformBlockBinding,
    uniform_block_index: "glGetUniformBlockIndex" as FnGetUniformBlockIndex,
    gen_buffers: "glGenBuffers" as FnGenBuffers,
    bind_buffer: "glBindBuffer" as FnBindBuffer,
    buffer_data: "glBufferData" as FnBufferData,
    buffer_sub_data: "glBufferSubData" as FnBufferSubData,
    delete_buffers: "glDeleteBuffers" as FnDeleteBuffers,
    gen_vertex_arrays: "glGenVertexArrays" as FnGenVertexArrays,
    bind_vertex_array: "glBindVertexArray" as FnBindVertexArray,
    delete_vertex_arrays: "glDeleteVertexArrays" as FnDeleteVertexArrays,
    enable_vertex_attrib_array: "glEnableVertexAttribArray" as FnEnableVertexAttribArray,
    vertex_attrib_pointer: "glVertexAttribPointer" as FnVertexAttribPointer,
    gen_framebuffers: "glGenFramebuffers" as FnGenFramebuffers,
    bind_framebuffer: "glBindFramebuffer" as FnBindFramebuffer,
    framebuffer_texture_2d: "glFramebufferTexture2D" as FnFramebufferTexture2D,
    check_framebuffer_status: "glCheckFramebufferStatus" as FnCheckFramebufferStatus,
    draw_buffers: "glDrawBuffers" as FnDrawBuffers,
    delete_framebuffers: "glDeleteFramebuffers" as FnDeleteFramebuffers,
    gen_renderbuffers: "glGenRenderbuffers" as FnGenRenderbuffers,
    bind_renderbuffer: "glBindRenderbuffer" as FnBindRenderbuffer,
    renderbuffer_storage: "glRenderbufferStorage" as FnRenderbufferStorage,
    renderbuffer_storage_ms: "glRenderbufferStorageMultisample" as FnRenderbufferStorageMultisample,
    framebuffer_renderbuffer: "glFramebufferRenderbuffer" as FnFramebufferRenderbuffer,
    delete_renderbuffers: "glDeleteRenderbuffers" as FnDeleteRenderbuffers,
    blit_framebuffer: "glBlitFramebuffer" as FnBlitFramebuffer,
    active_texture: "glActiveTexture" as FnActiveTexture,
    generate_mipmap: "glGenerateMipmap" as FnGenerateMipmap,
    bind_buffer_base: "glBindBufferBase" as FnBindBufferBase,
    // 各向异性过滤（可选增强：缺失时跳过，不报错）。
    get_integerv: "glGetIntegerv" as FnGetIntegerv,
    tex_parameterf: "glTexParameterf" as FnTexParameterf,
}

// ───────────────────────────── GL 常量 ─────────────────────────────

const GL_VERSION: u32 = 0x1F02;
const GL_VENDOR: u32 = 0x1F00;
const GL_RENDERER: u32 = 0x1F01;
const GL_SHADING_LANGUAGE_VERSION: u32 = 0x8B8C;

const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;
const GL_INFO_LOG_LENGTH: u32 = 0x8B84;

const GL_ARRAY_BUFFER: u32 = 0x8892;
const GL_ELEMENT_ARRAY_BUFFER: u32 = 0x8893;
const GL_UNIFORM_BUFFER: u32 = 0x8A11;
const GL_STATIC_DRAW: u32 = 0x88E4;
const GL_DYNAMIC_DRAW: u32 = 0x88E8;
const GL_FLOAT: u32 = 0x1406;
const GL_UNSIGNED_INT: u32 = 0x1405;
const GL_TRIANGLES: u32 = 0x0004;

const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_CUBE_MAP: u32 = 0x8513;
const GL_TEXTURE_2D_FACE: u32 = 0x0DE1;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_TEXTURE_WRAP_R: u32 = 0x8072;
const GL_TEXTURE_COMPARE_MODE: u32 = 0x884C;
const GL_TEXTURE_COMPARE_FUNC: u32 = 0x884D;
const GL_COMPARE_REF_TO_TEXTURE: u32 = 0x884E;
const GL_LEQUAL: u32 = 0x0203;
const GL_LINEAR: u32 = 0x2601;
const GL_NEAREST: u32 = 0x2600;
const GL_CLAMP_TO_EDGE: u32 = 0x812F;
const GL_CLAMP_TO_BORDER: u32 = 0x812D;
const GL_TEXTURE_BORDER_COLOR: u32 = 0x1004;
const GL_NONE: u32 = 0;
const GL_RGBA8: u32 = 0x8058;
const GL_RGBA: u32 = 0x1908;
const GL_BGRA: u32 = 0x80E1;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_DEPTH_COMPONENT: u32 = 0x1902;
const GL_DEPTH_COMPONENT24: u32 = 0x81A6;
const GL_DEPTH24_STENCIL8: u32 = 0x88F0;
const GL_DEPTH_STENCIL: u32 = 0x84F9;
const GL_UNSIGNED_INT_24_8: u32 = 0x84FA;
const GL_DEPTH_STENCIL_ATTACHMENT: u32 = 0x821A;
const GL_DEPTH_ATTACHMENT: u32 = 0x8D00;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const GL_RENDERBUFFER: u32 = 0x8D41;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_DEPTH_TEST: u32 = 0x0B71;
const GL_CULL_FACE: u32 = 0x0B44;
const GL_BACK: u32 = 0x0405;
const GL_FRONT: u32 = 0x0404;
const GL_CCW: u32 = 0x0901;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_DEPTH_BUFFER_BIT: u32 = 0x0100;
const GL_POLYGON_OFFSET_FILL: u32 = 0x8037;
const GL_TEXTURE0: u32 = 0x84C0;
const GL_TEXTURE1: u32 = 0x84C1;
const GL_TEXTURE2: u32 = 0x84C2;
const GL_TEXTURE3: u32 = 0x84C3;
const GL_PACK_ALIGNMENT: u32 = 0x0D05;
const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
const GL_SRC_ALPHA: u32 = 0x0302;
const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
const GL_BLEND: u32 = 0x0BE2;
const GL_VERSION_STR: u32 = 0x1F02;

// ── 贴图 / 环境 IBL / 水面需要的额外常量（GL 3.3+ 核心） ──
const GL_SRGB8_ALPHA8: u32 = 0x8C43;
const GL_RGB16F: u32 = 0x881B;
const GL_RGB: u32 = 0x1907;
const GL_LINEAR_MIPMAP_LINEAR: u32 = 0x2703;
const GL_REPEAT: u32 = 0x2901;
const GL_TEXTURE_MAX_ANISOTROPY_EXT: u32 = 0x84FE;
const GL_MAX_TEXTURE_MAX_ANISOTROPY_EXT: u32 = 0x84FF;
const GL_TEXTURE_CUBE_MAP_POSITIVE_X: u32 = 0x8515;
const GL_TEXTURE_CUBE_MAP_SEAMLESS: u32 = 0x884F;
const GL_TEXTURE4: u32 = 0x84C4;
const GL_TEXTURE5: u32 = 0x84C5;
const GL_TEXTURE6: u32 = 0x84C6;
const GL_TEXTURE7: u32 = 0x84C7;
const GL_TEXTURE8: u32 = 0x84C8;

// ───────────────────────────── 公开数据结构 ─────────────────────────────

/// 一盏 GPU 灯（`LightComp` 的渲染侧投影，CPU 只做数据搬运）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuLight {
    /// 0=方向光 1=点光 2=聚光。
    pub kind: u32,
    /// 世界位置（方向光忽略）。
    pub pos: [f32; 3],
    /// **传播方向**（单位向量；与 `LightComp::travel_dir` 同口径）。
    pub dir: [f32; 3],
    pub color: [f32; 3],
    pub intensity: f32,
    /// 影响半径（方向光为 0 表示无限）。
    pub range: f32,
    /// 聚光**外**锥全角（度）。
    pub cone_deg: f32,
    pub cast_shadow: bool,
}

impl Default for GpuLight {
    fn default() -> Self {
        Self {
            kind: 0,
            pos: [0.0, 10.0, 0.0],
            dir: [0.0, -1.0, 0.0],
            color: [1.0, 1.0, 1.0],
            intensity: 1.0,
            range: 0.0,
            cone_deg: 30.0,
            cast_shadow: false,
        }
    }
}

/// 材质（PBR-ish 最小集；`albedo` 为 0..1 线性）。
#[derive(Clone, Copy, Debug)]
pub struct GpuMaterial {
    pub albedo: [f32; 3],
    pub roughness: f32,
    pub metallic: f32,
    pub emissive: [f32; 3],
}

impl Default for GpuMaterial {
    fn default() -> Self {
        Self {
            albedo: [0.8, 0.8, 0.8],
            roughness: 0.75,
            metallic: 0.0,
            emissive: [0.0, 0.0, 0.0],
        }
    }
}

/// 一段可提交网格（世界空间不需要预变换：`model` 单独给）。
#[derive(Clone, Debug, Default)]
pub struct GpuMesh {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
    /// 蒙皮权重（与 positions 等长；空 = 非蒙皮网格，GPU 走原路径）。
    pub skin_weights: Vec<[f32; 4]>,
    /// 蒙皮关节下标（整数值存 f32，与 positions 等长；空 = 非蒙皮）。
    pub skin_joints: Vec<[f32; 4]>,
}

impl GpuMesh {
    pub fn tri_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// 由三角汤构造（法线缺失时按面法线补）。
    pub fn from_tris(tris: &[[[f32; 3]; 3]]) -> Self {
        let mut m = Self::default();
        for t in tris {
            let base = m.positions.len() as u32;
            let n = face_normal(t[0], t[1], t[2]);
            for v in t {
                m.positions.push(*v);
                m.normals.push(n);
                m.uvs.push([0.0, 0.0]);
            }
            m.indices.extend_from_slice(&[base, base + 1, base + 2]);
        }
        m
    }
}

pub fn face_normal(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> [f32; 3] {
    let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
    let n = [
        u[1] * v[2] - u[2] * v[1],
        u[2] * v[0] - u[0] * v[2],
        u[0] * v[1] - u[1] * v[0],
    ];
    let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
    if l > 1e-9 {
        [n[0] / l, n[1] / l, n[2] / l]
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// 阴影质量档（GPU 深度图分辨率）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadowQuality {
    Off,
    Low,
    Mid,
    High,
}

impl ShadowQuality {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" => Some(Self::Off),
            "low" | "1" => Some(Self::Low),
            "mid" | "medium" | "2" => Some(Self::Mid),
            "high" | "3" => Some(Self::High),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Mid => "mid",
            Self::High => "high",
        }
    }
    pub fn dir_res(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::Low => 1024,
            Self::Mid => 2048,
            Self::High => 4096,
        }
    }
    pub fn local_res(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::Low => 512,
            Self::Mid => 1024,
            Self::High => 1024,
        }
    }
}

/// 一帧统计（供 `[light]`/`[gpu]` 日志与验收）。
#[derive(Clone, Debug, Default)]
pub struct SceneStats {
    pub draw_calls: u32,
    pub tris: u64,
    pub cpu_pixels: u64,
    pub lights: u32,
    pub shadow_maps: u32,
    pub shadow_tris: u64,
    pub msaa: u32,
    pub width: i32,
    pub height: i32,
    /// 水面开关（本帧是否真的画了水面）。
    pub water: bool,
    /// 水面网格三角数（水面 pass 自己的三角形，不含反射 pass）。
    pub water_tris: u64,
    /// 反射 pass 的三角数（镜像相机重画不透明物体）。
    pub reflect_tris: u64,
    /// CPU 侧提交耗时：阴影 pass / 反射 pass / 水面 pass（毫秒，`glFinish` 前后夹逼）。
    pub shadow_ms: f32,
    pub reflect_ms: f32,
    pub water_ms: f32,
}

/// 水面参数（引擎侧的 `Water` 实体 → 渲染侧投影）。
///
/// 约定：水面是 `y = plane_y` 的水平矩形（半边长 `half_x`/`half_z`），
/// 上下由 `absorption` 决定水体吸收；`caustic` 是水下地板焦散的强度系数。
/// `time` 由引擎每帧写入（秒）；同一个 `time` 重跑逐像素一致。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterConfig {
    pub enabled: bool,
    /// 水面高度（世界 y）。
    pub plane_y: f32,
    pub half_x: f32,
    pub half_z: f32,
    /// 水体本色（线性，越深越接近此色）。
    pub color: [f32; 3],
    /// 吸收系数（每米；越大越快变暗变青）。
    pub absorption: f32,
    /// 波纹法线强度（0=镜面平面，1=默认）。
    pub wave_strength: f32,
    /// 波纹流速倍率（0=静止）。
    pub wave_speed: f32,
    /// 波纹空间尺度倍率（>1 = 更细密的波纹）。
    pub wave_scale: f32,
    /// 平面反射强度（0..1；0=不反射，仅折射/高光）。
    pub reflect: f32,
    /// 水底焦散强度（0=关）。
    pub caustic: f32,
    /// 时间（秒，引擎每帧写；用于波纹与焦散动画）。
    pub time: f32,
}

impl Default for WaterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            plane_y: 0.0,
            half_x: 30.0,
            half_z: 30.0,
            color: [0.055, 0.20, 0.235],
            absorption: 0.45,
            wave_strength: 1.0,
            wave_speed: 1.0,
            wave_scale: 1.0,
            reflect: 1.0,
            caustic: 1.0,
            time: 0.0,
        }
    }
}

/// RGBA8 贴图（`rgba` 为 sRGB 编码字节；上传时走 `GL_SRGB8_ALPHA8` 硬件转线性）。
#[derive(Clone, Debug)]
pub struct TexImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 本帧已提交的不透明绘制命令（延迟到 `draw_water`/`end_frame` 统一 flush，
/// 同时作为平面反射 pass 的重画列表）。
#[derive(Clone)]
struct OpaqueCmd {
    key: u64,
    model: Mat4,
    mat: GpuMaterial,
    tex: Option<u64>,
    /// GPU 蒙皮：每关节 4x4（列主序，行优先存储同 GL）；None = 非蒙皮指令。
    bones: Option<Vec<[f32; 16]>>,
    /// 程序化表面种类（0 无 / 1 木纹 / 2 墙面 / 3 布绒；见 `render.surface`）。
    surface: u8,
    /// 不透明度（0..=1）。<1 时进入透明 pass：开 blend、关深度写、按距离从远到近排序。
    /// LOD 交叉溶解期间新旧两档各带一个 alpha；默认 1.0（旧行为：不透明、不排序）。
    alpha: f32,
    /// 透明排序用的相机距离（世界空间，越大越远）；不透明命令忽略。
    sort_dist: f32,
}

fn parse_f32(v: &str) -> Option<f32> {
    v.trim().parse::<f32>().ok().filter(|x| x.is_finite())
}

fn parse_bool(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "enabled"
    )
}

/// 按 key=value 解析水面参数（引擎/探针配置用）。识别返回 `true`，未知键/坏值返回 `false`。
///
/// 支持：`enabled`、`plane_y`、`half_x`、`half_z`、`color`（`r,g,b` 0..1 或 0xRRGGBB）、
/// `absorption`、`wave_strength`、`wave_speed`、`wave_scale`、`reflect`、`caustic`、`time`。
pub fn parse_water_param(cfg: &mut WaterConfig, key: &str, value: &str) -> bool {
    let k = key.trim().to_ascii_lowercase();
    let v = value.trim();
    match k.as_str() {
        "enabled" | "enable" | "on" => cfg.enabled = parse_bool(v),
        "plane_y" | "y" | "height" => {
            let Some(x) = parse_f32(v) else { return false };
            cfg.plane_y = x;
        }
        "half_x" | "hx" => {
            let Some(x) = parse_f32(v) else { return false };
            cfg.half_x = x.max(0.0);
        }
        "half_z" | "hz" => {
            let Some(x) = parse_f32(v) else { return false };
            cfg.half_z = x.max(0.0);
        }
        "absorption" | "absorb" => {
            let Some(x) = parse_f32(v) else { return false };
            cfg.absorption = x.max(0.0);
        }
        "wave_strength" | "wave" | "wave_amp" => {
            let Some(x) = parse_f32(v) else { return false };
            cfg.wave_strength = x.max(0.0);
        }
        "wave_speed" | "speed" => {
            let Some(x) = parse_f32(v) else { return false };
            cfg.wave_speed = x.max(0.0);
        }
        "wave_scale" | "scale" => {
            let Some(x) = parse_f32(v) else { return false };
            cfg.wave_scale = x.max(0.001);
        }
        "reflect" | "reflection" => {
            let Some(x) = parse_f32(v) else { return false };
            cfg.reflect = x.clamp(0.0, 1.0);
        }
        "caustic" => {
            let Some(x) = parse_f32(v) else { return false };
            cfg.caustic = x.max(0.0);
        }
        "time" | "t" => {
            let Some(x) = parse_f32(v) else { return false };
            cfg.time = x.max(0.0);
        }
        "color" | "water_color" => {
            let parts: Vec<&str> = v.split(',').collect();
            if parts.len() == 3 {
                let mut c = [0.0f32; 3];
                for (i, p) in parts.iter().enumerate() {
                    let Some(x) = parse_f32(p) else { return false };
                    c[i] = x.clamp(0.0, 1.0);
                }
                cfg.color = c;
            } else if let Some(hex) = v.strip_prefix("0x").or_else(|| v.strip_prefix('#')) {
                let Ok(n) = u32::from_str_radix(hex, 16) else { return false };
                cfg.color = [
                    ((n >> 16) & 0xFF) as f32 / 255.0,
                    ((n >> 8) & 0xFF) as f32 / 255.0,
                    (n & 0xFF) as f32 / 255.0,
                ];
            } else {
                return false;
            }
        }
        _ => return false,
    }
    true
}

/// 焦散最终强度（纯 CPU 函数，便于单测）：
/// `阴影可见度 × clamp(水深,0,4) × cfg.caustic`；`strength<=0` 时严格为 0。
pub fn caustic_amount(shadow_visibility: f32, water_depth: f32, strength: f32) -> f32 {
    if strength <= 0.0 {
        return 0.0;
    }
    let depth = water_depth.clamp(0.0, 4.0);
    let vis = shadow_visibility.clamp(0.0, 1.0);
    vis * depth * strength
}

/// 水面波高（与 FS 两层正弦波同式；纯函数，供 CPU 侧复现/单测）。
pub fn water_wave_height(x: f32, z: f32, t: f32, scale: f32, speed: f32) -> f32 {
    let s = scale.max(0.001);
    let tt = t * speed;
    let p1 = (x * 0.83 + z * 0.55) * s * 1.15 + tt * 1.35;
    let p2 = (x * -0.47 + z * 0.88) * s * 1.9 + tt * 0.9;
    let p3 = (x * 0.95 + z * -0.31) * s * 2.7 - tt * 1.7;
    0.5 * p1.sin() + 0.30 * p2.sin() + 0.18 * p3.sin()
}

// ───────────────────────────── 渲染器 ─────────────────────────────

struct GpuMeshBuffers {
    vao: u32,
    vbo: u32,
    ebo: u32,
    index_count: i32,
    /// 顶点布局：pos3 normal3 uv2 albedo3 = 11 f32 = 44B。
    stride: i32,
}

const VERT_FLOATS: usize = 19;
/// GPU 蒙皮单次绘制最多骨骼数（顶点着色器 `u_bones[64]`）。
pub const MAX_SKIN_BONES: usize = 64;

/// GL 场景渲染器：一个隐藏窗口 + WGL 上下文 + 一条前向着色管线。
pub struct SceneGl {
    hwnd: isize,
    /// 隐藏窗口所有者（与 hdc/hglrc 同生命周期）。之前 `create_window` 返回的
    /// `Box<dyn Window>` 在 new() 返回时被 drop → DestroyWindow → hdc 失效 →
    /// `make_current()` 的 wglMakeCurrent 静默失败，上下文一旦被别的 GL 上下文
    /// （gl_fixed 直显上屏）切走就再也绑不回来（2026-12-16 正式包黑屏根因之一）。
    _window: Box<dyn becf_platform::window::Window>,
    hdc: Hdc,
    hglrc: Hglrc,
    fns: GlFns,
    width: i32,
    height: i32,
    samples: i32,

    prog: u32,
    shadow_prog: u32,
    ubo: u32,
    vao_quad: u32,
    /// MSAA 颜色/深度 renderbuffer 与解析用 FBO。
    fbo_ms: u32,
    rb_color: u32,
    rb_depth: u32,
    fbo_resolve: u32,
    tex_color: u32,
    fbo_depth_only: u32,
    tex_depth: u32,

    // ── 环境光遮蔽（render.ao）：深度 resolve → 半分辨率 raw → 全分辨率合成 ──
    /// AO 两个程序（计算 + 合成）；0 = 不可用 → AO 自动关。
    ao_prog: u32,
    ao_comp_prog: u32,
    /// 空 VAO（全屏三角用 gl_VertexID，不需要顶点属性）。
    vao_full: u32,
    /// 深度 resolve 目标（GL_DEPTH24_STENCIL8 纹理，与 fbo_ms.rb_depth 同格式才能 blit）。
    ao_depth_fbo: u32,
    ao_depth_tex: u32,
    /// 半分辨率 AO 原始值（RGBA8，R=遮蔽值 1=无遮蔽）。
    ao_raw_fbo: u32,
    ao_raw_tex: u32,
    /// 全分辨率合成结果（tex_color × AO）。
    ao_out_fbo: u32,
    ao_out_tex: u32,
    /// 能力开关（引擎每帧 set_ao 同步；默认关 = 未接线调用方保持旧画面）。
    ao_enabled: bool,
    ao_strength: f32,
    /// 本帧是否跑了 AO（end_frame 决定回读结果 / blit_to_default 的源）。
    ao_applied: bool,

    shadow_fbo: u32,
    shadow_tex_2d: u32,
    shadow_tex_spot: u32,
    shadow_tex_cube: u32,
    shadow_dir_mvp: Mat4,
    shadow_spot_mvp: Mat4,
    shadow_point_mvp: [Mat4; 6],
    shadow_quality: ShadowQuality,
    /// 方向光 slope-scaled bias 倍率（编辑器可调，默认 1.0）。
    shadow_slope_scale: f32,

    lights: Vec<GpuLight>,
    ambient: [f32; 3],
    /// 线性调试模式：不做色调映射/伽马/高光，用于和 CPU 顶点着色逐像素对拍。
    linear_debug: bool,
    cam_pos: [f32; 3],
    view_proj: Mat4,

    stats: SceneStats,
    /// 每盏网格的 GPU 缓冲缓存（key 由调用方给，通常是 mesh 的指针/序号）。
    meshes: std::collections::HashMap<u64, GpuMeshBuffers>,

    // ── 水面 / 焦散（G2） ──
    /// 本帧水面参数（`set_water` 写入）。
    water: WaterConfig,
    /// 接收焦散的网格 key（水下地板）。
    caustic_receivers: Vec<u64>,
    water_prog: u32,
    water_vao: u32,
    water_vbo: u32,
    water_ebo: u32,
    water_index_count: i32,
    /// 平面反射 RT（半分辨率颜色 + 深度）。
    wr_fbo: u32,
    wr_color: u32,
    wr_depth: u32,
    wr_w: i32,
    wr_h: i32,
    /// 不透明 pass 的颜色/深度快照（水面 pass 采样折射与水下深度）。
    opaque_color: u32,
    opaque_depth: u32,
    opaque_fbo: u32,
    /// 当前帧相机参数（水面 pass 与反射 pass 用同一套）。
    cam_view: Mat4,
    cam_proj: Mat4,

    // ── albedo 贴图缓存（key=贴图身份，幂等上传） ──
    albedo_textures: std::collections::HashMap<u64, u32>,
    /// 上次同步到 GL 采样器的 `render.tex_filter` 覆盖编码（0/1/2，见 becf_gpu）。
    tex_filter_applied: i8,

    // ── 环境 IBL 程序化天空 ──
    sky_tex: u32,
    sky_max_lod: f32,
    sky_strength: f32,
    /// 最近一次重建的天空参数（变化才重建）。
    sky_params: Option<([f32; 3], [f32; 3], [f32; 3], f32)>,

    // ── 延迟不透明 draw list（反射重画 + 焦散接收者在 draw_water 前才确定） ──
    opaque_list: Vec<OpaqueCmd>,
    opaque_flushed: bool,
    /// 下一条入队命令的程序化表面种类（`render.surface`：0 无 / 1 木纹 / 2 墙面 / 3 布绒）。
    /// 由引擎在每条 `draw_mesh*` 前用 [`SceneGl::set_surface_kind`] 设置（缺省 0 = 不调制）。
    surface_kind: u8,
    /// 本帧 view_proj 的逆矩阵（水面深度重建用）。
    inv_vp: Mat4,
    /// 方向光阴影槽位与光照方向（焦散可见度用；-1 = 无方向光阴影）。
    dir_shadow_slot: i32,
    sun_dir: [f32; 3],

    pub name: String,
}

impl SceneGl {
    /// 建隐藏窗口 + WGL 上下文并装载 GL 函数。`samples` = 1/2/4/8（MSAA，失败降 1）。
    #[cfg(windows)]
    pub fn new(width: i32, height: i32, samples: i32) -> Result<Self, String> {
        let (w, h) = (width.max(16), height.max(16));
        let desc = becf_platform::window::WindowDesc {
            title: "becf scene_gl".into(),
            width: w as u32,
            height: h as u32,
            visible: false,
            resizable: false,
            vsync: false,
        };
        let window = becf_platform::window::create_window(&desc)?;
        let hwnd = match window.native() {
            becf_platform::window::NativeWindowHandle::Win32 { hwnd, .. } => hwnd,
            _ => return Err("GPU 场景管线仅支持 Win32".into()),
        };
        let hdc = becf_platform::win32::window_dc(hwnd);
        if hdc.is_null() {
            return Err("window_dc 返回空".into());
        }
        unsafe {
            if !choose_and_set_pixel_format(hdc) {
                return Err("SetPixelFormat/ChoosePixelFormat 失败".into());
            }
        }
        let hglrc = unsafe { wglCreateContext(hdc) };
        if hglrc.is_null() {
            return Err("wglCreateContext 失败".into());
        }
        if unsafe { wglMakeCurrent(hdc, hglrc) } == 0 {
            return Err("wglMakeCurrent 失败".into());
        }

        let fns = GlFns::load();
        // 各向异性查询/设置是可选增强：缺失时跳过，不阻断初始化。
        let optional = ["glGetIntegerv", "glTexParameterf"];
        let missing: Vec<&'static str> = fns
            .missing()
            .into_iter()
            .filter(|n| !optional.contains(n))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "GL 函数缺失（需要 GL 4.3+ 兼容上下文）：GL_VERSION={} missing={:?}",
                fns.version, missing
            ));
        }
        let gl_string = |id: u32| unsafe {
            let p = glGetString(id);
            if p.is_null() {
                "<null>".to_string()
            } else {
                CStr::from_ptr(p as *const c_char).to_string_lossy().into_owned()
            }
        };
        let name = gl_string(GL_RENDERER);
        let vendor = gl_string(GL_VENDOR);
        let glsl = gl_string(GL_SHADING_LANGUAGE_VERSION);
        crate::render_log::gl_info(&vendor, &name, &fns.version, &glsl);

        let mut me = Self {
            hwnd,
            _window: window,
            hdc,
            hglrc,
            fns,
            width: w,
            height: h,
            samples: samples.max(1),
            prog: 0,
            shadow_prog: 0,
            ubo: 0,
            vao_quad: 0,
            fbo_ms: 0,
            rb_color: 0,
            rb_depth: 0,
            fbo_resolve: 0,
            tex_color: 0,
            fbo_depth_only: 0,
            tex_depth: 0,
            ao_prog: 0,
            ao_comp_prog: 0,
            vao_full: 0,
            ao_depth_fbo: 0,
            ao_depth_tex: 0,
            ao_raw_fbo: 0,
            ao_raw_tex: 0,
            ao_out_fbo: 0,
            ao_out_tex: 0,
            ao_enabled: false,
            ao_strength: 1.0,
            ao_applied: false,
            shadow_fbo: 0,
            shadow_tex_2d: 0,
            shadow_tex_spot: 0,
            shadow_tex_cube: 0,
            shadow_dir_mvp: Mat4::identity(),
            shadow_spot_mvp: Mat4::identity(),
            shadow_point_mvp: [Mat4::identity(); 6],
            shadow_quality: ShadowQuality::Off,
            shadow_slope_scale: 1.0,
            lights: Vec::new(),
            ambient: [0.22, 0.24, 0.28],
            linear_debug: false,
            cam_pos: [0.0, 5.0, 10.0],
            view_proj: Mat4::identity(),
            stats: SceneStats::default(),
            meshes: std::collections::HashMap::new(),
            water: WaterConfig::default(),
            caustic_receivers: Vec::new(),
            water_prog: 0,
            water_vao: 0,
            water_vbo: 0,
            water_ebo: 0,
            water_index_count: 0,
            wr_fbo: 0,
            wr_color: 0,
            wr_depth: 0,
            wr_w: 0,
            wr_h: 0,
            opaque_color: 0,
            opaque_depth: 0,
            opaque_fbo: 0,
            cam_view: Mat4::identity(),
            cam_proj: Mat4::identity(),
            albedo_textures: std::collections::HashMap::new(),
            tex_filter_applied: 0,
            sky_tex: 0,
            sky_max_lod: 7.0,
            sky_strength: 1.0,
            sky_params: None,
            opaque_list: Vec::new(),
            opaque_flushed: false,
            surface_kind: 0,
            inv_vp: Mat4::identity(),
            dir_shadow_slot: -1,
            sun_dir: [0.0, -1.0, 0.0],
            name,
        };
        me.prog = me.build_program()?;
        me.bind_samplers();
        me.create_targets(w, h)?;
        me.create_water_targets()?;
        me.water_prog = me.build_water_program()?;
        me.build_water_mesh()?;
        // AO 程序（render.ao）：失败只降级 AO（主画面不受影响）。
        me.build_ao_programs();
        // 默认天空（引擎/探针不调 set_sky 时也有 IBL）。
        me.rebuild_sky(
            [0.32, 0.52, 0.82],
            [0.72, 0.78, 0.86],
            [0.16, 0.18, 0.22],
        )?;
        me.sky_params = Some((
            [0.32, 0.52, 0.82],
            [0.72, 0.78, 0.86],
            [0.16, 0.18, 0.22],
            1.0,
        ));
        me.stats.width = w;
        me.stats.height = h;
        Ok(me)
    }

    /// 非 Windows（Android 等）：桌面 WGL 场景不支持；Android 渲染走
    /// [`crate::android_egl`] 的 EGL/GLES3 路径，由引擎侧接线。
    #[cfg(not(windows))]
    pub fn new(_width: i32, _height: i32, _samples: i32) -> Result<Self, String> {
        Err("SceneGl 仅支持 Windows/WGL；Android 请使用 android_egl EGL/GLES3 路径".into())
    }

    pub fn stats(&self) -> &SceneStats {
        &self.stats
    }

    pub fn gl_version(&self) -> &str {
        &self.fns.version
    }

    /// 设置灯光（每帧调用；CPU 只做数组装箱）。
    pub fn set_lights(&mut self, lights: &[GpuLight], ambient: [f32; 3]) {
        self.lights.clear();
        self.lights.extend_from_slice(lights);
        self.ambient = ambient;
        self.stats.lights = self.lights.len() as u32;
    }

    /// 线性调试模式（G0 对拍用）：关掉色调映射/伽马/高光。
    pub fn set_linear_debug(&mut self, on: bool) {
        self.linear_debug = on;
    }

    /// 环境光遮蔽开关与强度（`render.ao.enabled` / `render.ao.strength`，强度钳 [0,1]）。
    /// 引擎每帧从能力配置同步（`becf_gpu::ao_cap()`）；从未调用时默认关 = 旧画面不变。
    /// AO 只在 `linear_debug == false` 时生效（线性对拍路径保持逐像素一致）。
    pub fn set_ao(&mut self, enabled: bool, strength: f32) {
        self.ao_enabled = enabled;
        self.ao_strength = if strength.is_nan() { 0.0 } else { strength.clamp(0.0, 1.0) };
    }

    /// 环境光遮蔽是否可用（程序与目标都建好了）。
    pub fn ao_available(&self) -> bool {
        self.ao_prog != 0 && self.ao_comp_prog != 0 && self.ao_depth_fbo != 0 && self.ao_raw_fbo != 0 && self.ao_out_fbo != 0
    }

    pub fn set_shadow_quality(&mut self, q: ShadowQuality) -> Result<(), String> {
        if q != self.shadow_quality {
            self.shadow_quality = q;
            self.recreate_shadow_targets()?;
        }
        Ok(())
    }

    /// 设置方向光 slope-scaled bias 倍率（编辑器可调，默认 1.0）。
    /// 越大越能消除掠射角条纹，但过大会丢接触阴影；建议 0.5~2.0。
    pub fn set_shadow_slope_scale(&mut self, scale: f32) {
        self.shadow_slope_scale = scale.clamp(0.0, 8.0);
    }

    /// 当前 slope bias 倍率。
    pub fn shadow_slope_scale(&self) -> f32 {
        self.shadow_slope_scale
    }

    /// 开始一帧：绑定离屏 FBO、清屏、上传相机矩阵。
    pub fn begin_frame(&mut self, view_proj: &Mat4, cam_pos: [f32; 3], clear: [f32; 3]) {
        self.view_proj = *view_proj;
        self.cam_pos = cam_pos;
        self.inv_vp = invert_mat4(view_proj);
        // 每帧重置：不透明命令列表与水面统计（draw_water/end_frame 会 flush）。
        self.opaque_list.clear();
        self.opaque_flushed = false;
        self.ao_applied = false;
        self.stats.draw_calls = 0;
        self.stats.tris = 0;
        self.stats.water = false;
        self.stats.water_tris = 0;
        self.stats.reflect_tris = 0;
        self.stats.water_ms = 0.0;
        self.stats.reflect_ms = 0.0;
        unsafe {
            let f = &self.fns;
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.fbo_ms);
            glViewport(0, 0, self.width, self.height);
            glEnable(GL_DEPTH_TEST);
            glDepthFunc(GL_LEQUAL);
            glDepthMask(1);
            glEnable(GL_CULL_FACE);
            glCullFace(GL_BACK);
            glFrontFace(GL_CCW);
            glDisable(GL_BLEND);
            glClearColor(clear[0], clear[1], clear[2], 1.0);
            glClearDepth(1.0);
            glClear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
            if self.shadow_quality != ShadowQuality::Off {
                // 阴影贴图常驻纹理单元 1/2/3（由 FS 的 sampler 绑定）
                (f.active_texture.unwrap())(GL_TEXTURE1);
                glBindTexture(GL_TEXTURE_2D, self.shadow_tex_2d);
                (f.active_texture.unwrap())(GL_TEXTURE2);
                glBindTexture(GL_TEXTURE_2D, self.shadow_tex_spot);
                (f.active_texture.unwrap())(GL_TEXTURE3);
                glBindTexture(GL_TEXTURE_CUBE_MAP, self.shadow_tex_cube);
                (f.active_texture.unwrap())(GL_TEXTURE0);
            }
        }
    }

    /// 上传/复用网格缓冲。
    fn mesh_buffers(&mut self, key: u64, mesh: &GpuMesh) -> Result<u32, String> {
        if self.meshes.contains_key(&key) {
            return Ok(self.meshes[&key].vao);
        }
        if mesh.positions.is_empty() || mesh.indices.is_empty() {
            return Err("空网格".into());
        }
        let n = mesh.positions.len();
        if mesh.normals.len() != n {
            return Err(format!(
                "网格法线数不一致：pos={} normal={}",
                n,
                mesh.normals.len()
            ));
        }
        let mut vbo = 0u32;
        let mut ebo = 0u32;
        let mut vao = 0u32;
        let mut data = Vec::with_capacity(n * VERT_FLOATS);
        for i in 0..n {
            let p = mesh.positions[i];
            let nn = mesh.normals[i];
            let uv = mesh.uvs.get(i).copied().unwrap_or([0.0, 0.0]);
            let sw = mesh.skin_weights.get(i).copied().unwrap_or([0.0; 4]);
            let sj = mesh.skin_joints.get(i).copied().unwrap_or([0.0; 4]);
            data.extend_from_slice(&[
                p[0], p[1], p[2], nn[0], nn[1], nn[2], uv[0], uv[1], 1.0, 1.0, 1.0, sw[0], sw[1],
                sw[2], sw[3], sj[0], sj[1], sj[2], sj[3],
            ]);
        }
        unsafe {
            let f = &self.fns;
            (f.gen_vertex_arrays.unwrap())(1, &mut vao);
            (f.bind_vertex_array.unwrap())(vao);
            (f.gen_buffers.unwrap())(1, &mut vbo);
            (f.bind_buffer.unwrap())(GL_ARRAY_BUFFER, vbo);
            (f.buffer_data.unwrap())(
                GL_ARRAY_BUFFER,
                (data.len() * 4) as isize,
                data.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );
            (f.gen_buffers.unwrap())(1, &mut ebo);
            (f.bind_buffer.unwrap())(GL_ELEMENT_ARRAY_BUFFER, ebo);
            (f.buffer_data.unwrap())(
                GL_ELEMENT_ARRAY_BUFFER,
                (mesh.indices.len() * 4) as isize,
                mesh.indices.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );
            let stride = (VERT_FLOATS * 4) as i32;
            (f.enable_vertex_attrib_array.unwrap())(0);
            (f.vertex_attrib_pointer.unwrap())(0, 3, GL_FLOAT, 0, stride, std::ptr::null());
            (f.enable_vertex_attrib_array.unwrap())(1);
            (f.vertex_attrib_pointer.unwrap())(1, 3, GL_FLOAT, 0, stride, 12 as *const c_void);
            (f.enable_vertex_attrib_array.unwrap())(2);
            (f.vertex_attrib_pointer.unwrap())(2, 2, GL_FLOAT, 0, stride, 24 as *const c_void);
            (f.enable_vertex_attrib_array.unwrap())(3);
            (f.vertex_attrib_pointer.unwrap())(3, 3, GL_FLOAT, 0, stride, 32 as *const c_void);
            // 4 = 蒙皮权重，5 = 蒙皮关节下标（f32 存储，着色器取整）。
            (f.enable_vertex_attrib_array.unwrap())(4);
            (f.vertex_attrib_pointer.unwrap())(4, 4, GL_FLOAT, 0, stride, 44 as *const c_void);
            (f.enable_vertex_attrib_array.unwrap())(5);
            (f.vertex_attrib_pointer.unwrap())(5, 4, GL_FLOAT, 0, stride, 60 as *const c_void);
            (f.bind_vertex_array.unwrap())(0);
        }
        self.meshes.insert(
            key,
            GpuMeshBuffers {
                vao,
                vbo,
                ebo,
                index_count: mesh.indices.len() as i32,
                stride: (VERT_FLOATS * 4) as i32,
            },
        );
        Ok(vao)
    }

    /// 上传一张 sRGB albedo 贴图（按 key 幂等缓存；`GL_SRGB8_ALPHA8` + mipmap + REPEAT + 各向异性）。
    pub fn upload_albedo(&mut self, key: u64, img: &TexImage) -> Result<(), String> {
        if self.albedo_textures.contains_key(&key) {
            return Ok(());
        }
        if img.width == 0 || img.height == 0 {
            return Err("albedo 贴图尺寸为 0".into());
        }
        let expected = (img.width as usize) * (img.height as usize) * 4;
        if img.rgba.len() != expected {
            return Err(format!(
                "albedo 字节数不符：w={} h={} 期望 {expected}，实际 {}",
                img.width,
                img.height,
                img.rgba.len()
            ));
        }
        let mut tex = 0u32;
        unsafe {
            let f = &self.fns;
            glGenTextures(1, &mut tex);
            glBindTexture(GL_TEXTURE_2D, tex);
            glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                GL_SRGB8_ALPHA8 as i32,
                img.width as i32,
                img.height as i32,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                img.rgba.as_ptr() as *const c_void,
            );
            (f.generate_mipmap.unwrap())(GL_TEXTURE_2D);
            // `render.tex_filter` 能力覆盖 > 默认三线性。
            let linear = crate::tex_filter_override().unwrap_or(true);
            let (min_f, mag_f) = if linear {
                (GL_LINEAR_MIPMAP_LINEAR as i32, GL_LINEAR as i32)
            } else {
                (GL_NEAREST as i32, GL_NEAREST as i32)
            };
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, min_f);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, mag_f);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_REPEAT as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_REPEAT as i32);
            // 各向异性：扩展/入口缺失时静默跳过（不报错、不崩）。
            if let (Some(get_iv), Some(tex_pf)) = (f.get_integerv, f.tex_parameterf) {
                let mut max_aniso = 0i32;
                get_iv(GL_MAX_TEXTURE_MAX_ANISOTROPY_EXT, &mut max_aniso);
                if max_aniso > 1 {
                    tex_pf(
                        GL_TEXTURE_2D,
                        GL_TEXTURE_MAX_ANISOTROPY_EXT,
                        max_aniso as f32,
                    );
                }
            }
            glBindTexture(GL_TEXTURE_2D, 0);
        }
        self.albedo_textures.insert(key, tex);
        Ok(())
    }

    /// `render.tex_filter` 覆盖值变了才对已上传 albedo 贴图重设采样器参数。
    fn sync_tex_filter_override(&mut self) {
        let cur = crate::tex_filter_override_raw();
        if self.tex_filter_applied == cur {
            return;
        }
        self.tex_filter_applied = cur;
        let Some(linear) = crate::tex_filter_override() else {
            return;
        };
        let (min_f, mag_f) = if linear {
            (GL_LINEAR_MIPMAP_LINEAR as i32, GL_LINEAR as i32)
        } else {
            (GL_NEAREST as i32, GL_NEAREST as i32)
        };
        unsafe {
            for id in self.albedo_textures.values() {
                glBindTexture(GL_TEXTURE_2D, *id);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, min_f);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, mag_f);
            }
            glBindTexture(GL_TEXTURE_2D, 0);
        }
    }

    /// 提交一条带可选 albedo 贴图的网格（世界空间 + model；着色全在 shader）。
    ///
    /// 命令只记录到本帧 draw list，真正的 GL 绘制延迟到 [`Self::flush_opaque`]
    /// （`draw_water` 或 `end_frame` 时）：这样引擎在不透明绘制之后才调用的
    /// `set_caustic_receivers` 能生效，反射 pass 也能重画同一份列表。
    pub fn draw_mesh_textured(
        &mut self,
        key: u64,
        mesh: &GpuMesh,
        model: &Mat4,
        mat: &GpuMaterial,
        albedo: Option<u64>,
    ) -> Result<(), String> {
        self.draw_mesh_textured_alpha(key, mesh, model, mat, albedo, 1.0, 0.0)
    }

    /// 同 [`Self::draw_mesh_textured`]，但带逐命令不透明度与透明排序距离。
    ///
    /// `alpha < 1.0` 的命令在 flush 时走透明 pass（`SRC_ALPHA`/`ONE_MINUS_SRC_ALPHA`、
    /// 关深度写、按 `sort_dist` 从远到近）；`alpha=1.0` 保持原不透明路径。
    /// LOD 交叉溶解用它同时提交新旧两档。
    pub fn draw_mesh_textured_alpha(
        &mut self,
        key: u64,
        mesh: &GpuMesh,
        model: &Mat4,
        mat: &GpuMaterial,
        albedo: Option<u64>,
        alpha: f32,
        sort_dist: f32,
    ) -> Result<(), String> {
        // 几何缓冲立即上传（幂等），但不发 draw call。
        self.mesh_buffers(key, mesh)?;
        self.opaque_list.push(OpaqueCmd {
            key,
            model: *model,
            mat: *mat,
            tex: albedo,
            bones: None,
            surface: self.surface_kind,
            alpha: alpha.clamp(0.0, 1.0),
            sort_dist: if sort_dist.is_finite() { sort_dist } else { 0.0 },
        });
        Ok(())
    }

    /// 设置下一条入队网格的程序化表面种类（`render.surface`）。
    ///
    /// `kind`：0 无 / 1 木纹 / 2 墙面 / 3 布绒（`becf-engine::surfaces::surface_kind_of`）。
    /// 实际是否调制还受全局能力位 `render.surface.enabled`（[`crate::surface_cap`]）控制。
    pub fn set_surface_kind(&mut self, kind: u8) {
        self.surface_kind = kind.min(3);
    }

    /// 提交一条 GPU 蒙皮网格：`bones` 为每关节蒙皮矩阵 `G·IBM`（`[f32;16]`，
    /// 列主序，与 `becf_assets::deform_positions` 的同名参数同布局）。
    ///
    /// `mesh` 需带 `skin_weights/skin_joints`（与 positions 等长）；顶点着色器
    /// 按 4 权重混合 `u_bones[]` 后再乘 `u_model`。其它绘制路径（阴影/反射）复用
    /// 同一份 `bones`。
    pub fn draw_mesh_skinned(
        &mut self,
        key: u64,
        mesh: &GpuMesh,
        model: &Mat4,
        mat: &GpuMaterial,
        albedo: Option<u64>,
        bones: &[[f32; 16]],
    ) -> Result<(), String> {
        self.draw_mesh_skinned_alpha(key, mesh, model, mat, albedo, bones, 1.0, 0.0)
    }

    /// 同 [`Self::draw_mesh_skinned`]，但带逐命令 alpha 与透明排序距离（LOD 溶解用）。
    pub fn draw_mesh_skinned_alpha(
        &mut self,
        key: u64,
        mesh: &GpuMesh,
        model: &Mat4,
        mat: &GpuMaterial,
        albedo: Option<u64>,
        bones: &[[f32; 16]],
        alpha: f32,
        sort_dist: f32,
    ) -> Result<(), String> {
        self.mesh_buffers(key, mesh)?;
        let n = bones.len().min(MAX_SKIN_BONES);
        self.opaque_list.push(OpaqueCmd {
            key,
            model: *model,
            mat: *mat,
            tex: albedo,
            bones: Some(bones[..n].to_vec()),
            surface: self.surface_kind,
            alpha: alpha.clamp(0.0, 1.0),
            sort_dist: if sort_dist.is_finite() { sort_dist } else { 0.0 },
        });
        Ok(())
    }

    /// 提交一条无贴图网格（等价 `draw_mesh_textured(.., None)`）。
    pub fn draw_mesh(
        &mut self,
        key: u64,
        mesh: &GpuMesh,
        model: &Mat4,
        mat: &GpuMaterial,
    ) -> Result<(), String> {
        self.draw_mesh_textured(key, mesh, model, mat, None)
    }

    /// 把本帧记录的不透明命令真正画到当前 FBO。幂等（一帧只 flush 一次）。
    fn flush_opaque(&mut self) {
        if self.opaque_flushed {
            return;
        }
        self.opaque_flushed = true;
        // `render.tex_filter` 覆盖值变更即同步采样器参数（每帧一次廉价比较）。
        self.sync_tex_filter_override();
        if self.opaque_list.is_empty() {
            return;
        }
        let vp = self.view_proj;
        let cam = self.cam_pos;
        self.bind_main_program(&vp, cam);
        let receivers = &self.caustic_receivers;
        let water_on = self.water.enabled && self.water.caustic > 0.0;
        // 不透明命令（alpha>=1）：深度写开、blend 关，按提交顺序画（与旧行为一致）。
        for cmd in self.opaque_list.iter().filter(|c| c.alpha >= 0.999) {
            let caustic = water_on && receivers.contains(&cmd.key);
            self.draw_opaque_cmd(cmd, caustic);
            if let Some(b) = self.meshes.get(&cmd.key) {
                self.stats.draw_calls += 1;
                self.stats.tris += (b.index_count / 3) as u64;
            }
        }
        // 透明命令（LOD 交叉溶解的新旧两档）：从远到近排序后混合，关深度写避免
        // 半透明片互相遮挡；深度测试仍开（被不透明物体遮挡正确）。
        let mut trans: Vec<usize> = self
            .opaque_list
            .iter()
            .enumerate()
            .filter(|(_, c)| c.alpha < 0.999)
            .map(|(i, _)| i)
            .collect();
        if !trans.is_empty() {
            trans.sort_by(|&a, &b| {
                self.opaque_list[b]
                    .sort_dist
                    .partial_cmp(&self.opaque_list[a].sort_dist)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            unsafe {
                glEnable(GL_BLEND);
                glBlendFunc(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA);
                glDepthMask(0);
            }
            for i in trans {
                let cmd = &self.opaque_list[i];
                let caustic = water_on && receivers.contains(&cmd.key);
                self.draw_opaque_cmd(cmd, caustic);
                if let Some(b) = self.meshes.get(&cmd.key) {
                    self.stats.draw_calls += 1;
                    self.stats.tris += (b.index_count / 3) as u64;
                }
            }
            unsafe {
                glDepthMask(1);
                glDisable(GL_BLEND);
            }
        }
    }

    /// 绑定主着色程序并设置每帧公共 uniform（相机/灯光/水面/IBL/太阳）。
    fn bind_main_program(&mut self, vp: &Mat4, cam: [f32; 3]) {
        unsafe {
            let f = &self.fns;
            (f.use_program.unwrap())(self.prog);
        }
        self.upload_lights();
        self.set_mat4("u_viewproj", vp);
        self.set_vec3("u_cam_pos", cam);
        self.set_vec3("u_ambient", self.ambient);
        self.set_f("u_linear_debug", if self.linear_debug { 1.0 } else { 0.0 });
        let w = &self.water;
        self.set_f("u_water_enabled", if w.enabled { 1.0 } else { 0.0 });
        self.set_f("u_water_plane_y", w.plane_y);
        self.set_f("u_water_time", w.time);
        self.set_f(
            "u_water_caustic",
            if w.enabled && w.caustic > 0.0 {
                w.caustic
            } else {
                0.0
            },
        );
        self.set_f("u_env_strength", self.sky_strength);
        self.set_f("u_env_max_lod", self.sky_max_lod);
        self.set_vec3("u_sun_dir", self.sun_dir);
        self.set_f("u_shadow_slope_scale", self.shadow_slope_scale);
        self.set_i("u_dir_shadow_slot", self.dir_shadow_slot);
        // 环境立方体贴图固定单元 4。
        unsafe {
            let f = &self.fns;
            (f.active_texture.unwrap())(GL_TEXTURE4);
            glBindTexture(GL_TEXTURE_CUBE_MAP, self.sky_tex);
            (f.active_texture.unwrap())(GL_TEXTURE0);
        }
    }

    /// 画一条不透明命令（调用前需已 `bind_main_program`）。
    fn draw_opaque_cmd(&self, cmd: &OpaqueCmd, caustic_receiver: bool) {
        let Some(b) = self.meshes.get(&cmd.key) else {
            return;
        };
        unsafe {
            let f = &self.fns;
            self.set_mat4("u_model", &cmd.model);
            self.set_vec3("u_mat_albedo", cmd.mat.albedo);
            self.set_f("u_mat_roughness", cmd.mat.roughness.clamp(0.03, 1.0));
            self.set_f("u_mat_metallic", cmd.mat.metallic.clamp(0.0, 1.0));
            self.set_vec3("u_mat_emissive", cmd.mat.emissive);
            // LOD 交叉溶解：逐命令 alpha（不透明命令恒 1.0，shader 输出不变）。
            self.set_f("u_alpha", cmd.alpha);

            let has_tex = cmd
                .tex
                .and_then(|k| self.albedo_textures.get(&k).copied())
                .unwrap_or(0);
            self.set_i("u_has_albedo", if has_tex != 0 { 1 } else { 0 });
            if has_tex != 0 {
                (f.active_texture.unwrap())(GL_TEXTURE5);
                glBindTexture(GL_TEXTURE_2D, has_tex);
                (f.active_texture.unwrap())(GL_TEXTURE0);
            }
            self.set_i("u_caustic_receiver", if caustic_receiver { 1 } else { 0 });
            // 程序化表面（render.surface）：能力位关 → 强制 0（不调制）。
            let surf = if crate::surface_cap() { cmd.surface as i32 } else { 0 };
            self.set_i("u_surface_kind", surf);
            self.apply_skin_uniforms(self.prog, "u_skinned", cmd.bones.as_deref());

            (f.bind_vertex_array.unwrap())(b.vao);
            glDrawElements(
                GL_TRIANGLES,
                b.index_count,
                GL_UNSIGNED_INT,
                std::ptr::null(),
            );
            (f.bind_vertex_array.unwrap())(0);
        }
    }

    /// 阴影 pass：对 `cast_shadow` 的灯把投射者写进深度图。
    ///
    /// `casters`：`(mesh_key, mesh, model)`。方向光/聚光/点光各一张（点光 6 面）。
    pub fn render_shadow_maps(
        &mut self,
        casters: &[(u64, GpuMesh, Mat4, Option<Vec<[f32; 16]>>)],
        scene_center: [f32; 3],
        scene_radius: f32,
    ) -> Result<(), String> {
        if self.shadow_quality == ShadowQuality::Off {
            self.stats.shadow_ms = 0.0;
            return Ok(());
        }
        let shadow_t0 = std::time::Instant::now();
        unsafe { glFinish(); }
        self.stats.shadow_tris = 0;
        self.stats.shadow_maps = 0;
        // 只取前 1 盏方向光 / 前 1 盏聚光 / 前 1 盏点光（V1 口径，写进文档）。
        let dir = self
            .lights
            .iter()
            .find(|l| l.kind == 0 && l.cast_shadow)
            .copied();
        let spot = self
            .lights
            .iter()
            .find(|l| l.kind == 2 && l.cast_shadow)
            .copied();
        let point = self
            .lights
            .iter()
            .find(|l| l.kind == 1 && l.cast_shadow)
            .copied();

        let mut maps = 0u32;
        unsafe {
            let f = &self.fns;
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.shadow_fbo);
            glDepthMask(1);
            glEnable(GL_DEPTH_TEST);
            glDepthFunc(GL_LEQUAL);
            glEnable(GL_CULL_FACE);
            glFrontFace(GL_CCW);
            glCullFace(GL_FRONT); // 正面剔除，减轻阴影痤疮
            (f.use_program.unwrap())(self.shadow_prog);
        }

        if let Some(l) = dir {
            let travel = norm3(l.dir);
            let center = [
                scene_center[0],
                scene_center[1],
                scene_center[2],
            ];
            let r = scene_radius.max(4.0);
            let eye = [
                center[0] - travel[0] * (r * 2.0 + 8.0),
                center[1] - travel[1] * (r * 2.0 + 8.0),
                center[2] - travel[2] * (r * 2.0 + 8.0),
            ];
            let up = if travel[1].abs() > 0.98 {
                [0.0, 0.0, 1.0]
            } else {
                [0.0, 1.0, 0.0]
            };
            let view = Mat4::look_at(
                becf_core::math::Vec3::new(eye[0], eye[1], eye[2]),
                becf_core::math::Vec3::new(center[0], center[1], center[2]),
                becf_core::math::Vec3::new(up[0], up[1], up[2]),
            );
            let proj = Mat4::orthographic(r * 1.15, r * 1.15, 0.1, r * 4.0 + 16.0);
            let vp = proj.mul(&view);
            self.shadow_dir_mvp = vp;
            let res = self.shadow_quality.dir_res();
            self.draw_shadow_pass(res, vp, casters, |s| unsafe { (s.fns.framebuffer_texture_2d.unwrap())(
                    GL_FRAMEBUFFER,
                    GL_DEPTH_ATTACHMENT,
                    GL_TEXTURE_2D,
                    s.shadow_tex_2d,
                    0,
                ); })?;
            maps += 1;
        }

        if let Some(l) = spot {
            let travel = norm3(l.dir);
            let pos = becf_core::math::Vec3::new(l.pos[0], l.pos[1], l.pos[2]);
            let up = if travel[1].abs() > 0.98 {
                [0.0, 0.0, 1.0]
            } else {
                [0.0, 1.0, 0.0]
            };
            let view = Mat4::look_at(
                pos,
                pos + becf_core::math::Vec3::new(travel[0], travel[1], travel[2]),
                becf_core::math::Vec3::new(up[0], up[1], up[2]),
            );
            let fov = (l.cone_deg.clamp(2.0, 170.0)).to_radians() * 1.08;
            let proj = Mat4::perspective(fov, 1.0, 0.05, l.range.max(1.0) * 1.05);
            let vp = proj.mul(&view);
            self.shadow_spot_mvp = vp;
            let res = self.shadow_quality.local_res();
            self.draw_shadow_pass(res, vp, casters, |s| unsafe { (s.fns.framebuffer_texture_2d.unwrap())(
                    GL_FRAMEBUFFER,
                    GL_DEPTH_ATTACHMENT,
                    GL_TEXTURE_2D,
                    s.shadow_tex_spot,
                    0,
                ); })?;
            maps += 1;
        }

        if let Some(l) = point {
            let pos = becf_core::math::Vec3::new(l.pos[0], l.pos[1], l.pos[2]);
            let proj = Mat4::perspective(
                std::f32::consts::FRAC_PI_2 * 1.02,
                1.0,
                0.05,
                l.range.max(1.0) * 1.05,
            );
            let dirs = [
                ([1.0, 0.0, 0.0], [0.0, -1.0, 0.0]),
                ([-1.0, 0.0, 0.0], [0.0, -1.0, 0.0]),
                ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
                ([0.0, -1.0, 0.0], [0.0, 0.0, 1.0]),
                ([0.0, 0.0, 1.0], [0.0, -1.0, 0.0]),
                ([0.0, 0.0, -1.0], [0.0, -1.0, 0.0]),
            ];
            let res = self.shadow_quality.local_res();
            for (i, (d, up)) in dirs.iter().enumerate() {
                let view = Mat4::look_at(
                    pos,
                    pos + becf_core::math::Vec3::new(d[0], d[1], d[2]),
                    becf_core::math::Vec3::new(up[0], up[1], up[2]),
                );
                let vp = proj.mul(&view);
                self.shadow_point_mvp[i] = vp;
                self.draw_shadow_pass(res, vp, casters, |s| unsafe { (s.fns.framebuffer_texture_2d.unwrap())(
                        GL_FRAMEBUFFER,
                        GL_DEPTH_ATTACHMENT,
                        GL_TEXTURE_CUBE_MAP,
                        s.shadow_tex_cube,
                        i as i32,
                    ); })?;
            }
            maps += 1;
        }

        unsafe {
            let f = &self.fns;
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, 0);
            glCullFace(GL_BACK);
            glFinish();
        }
        self.stats.shadow_maps = maps;
        self.stats.shadow_ms = shadow_t0.elapsed().as_secs_f32() * 1000.0;
        Ok(())
    }

    fn draw_shadow_pass<F: Fn(&Self)>(
        &mut self,
        res: i32,
        vp: Mat4,
        casters: &[(u64, GpuMesh, Mat4, Option<Vec<[f32; 16]>>)],
        attach: F,
    ) -> Result<(), String> {
        attach(self);
        self.set_mat4_prog(self.shadow_prog, "u_viewproj", &vp);
        unsafe {
            let f = &self.fns;
            let st = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
            if st != GL_FRAMEBUFFER_COMPLETE {
                return Err(format!("阴影 FBO 不完整：0x{st:04X}"));
            }
            glViewport(0, 0, res, res);
            glClearDepth(1.0);
            glClear(GL_DEPTH_BUFFER_BIT);
        }
        for (key, mesh, model, bones) in casters {
            self.mesh_buffers(*key, mesh)?;
            let b = &self.meshes[key];
            unsafe {
                let f = &self.fns;
                self.set_mat4_prog(self.shadow_prog, "u_model", model);
                self.apply_skin_uniforms(self.shadow_prog, "u_skinned", bones.as_deref());
                (f.bind_vertex_array.unwrap())(b.vao);
                glDrawElements(GL_TRIANGLES, b.index_count, GL_UNSIGNED_INT, std::ptr::null());
                (f.bind_vertex_array.unwrap())(0);
            }
            self.stats.shadow_tris += (b.index_count / 3) as u64;
        }
        Ok(())
    }

    /// 结束一帧：MSAA 解析 → 回读 RGBA（0x00RRGGBB，左上原点）。
    pub fn end_frame(&mut self) -> Result<Vec<u32>, String> {
        // 水面未画时（或未启用），在这里把延迟的不透明命令补画完。
        self.flush_opaque();
        // 环境光遮蔽（render.ao）：linear_debug 时强制关（对拍要求逐像素一致）。
        let ao_on = self.ao_enabled
            && self.ao_strength > 0.0
            && !self.linear_debug
            && self.ao_available();
        self.ao_applied = false;
        unsafe {
            let f = &self.fns;
            if self.samples > 1 {
                (f.bind_framebuffer.unwrap())(GL_READ_FRAMEBUFFER, self.fbo_ms);
                (f.bind_framebuffer.unwrap())(GL_DRAW_FRAMEBUFFER, self.fbo_resolve);
                (f.blit_framebuffer.unwrap())(
                    0,
                    0,
                    self.width,
                    self.height,
                    0,
                    0,
                    self.width,
                    self.height,
                    GL_COLOR_BUFFER_BIT,
                    GL_NEAREST,
                );
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.fbo_resolve);
            } else {
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.fbo_resolve);
            }
            if ao_on {
                // ── 环境光遮蔽：深度 resolve → pass1 半分辨率 AO → pass2 全分辨率合成 ──
                let (w, h) = (self.width, self.height);
                let (aw, ah) = (w / 2, h / 2);
                // 1) 深度 resolve（fbo_ms.rb_depth → ao_depth_fbo，同为 GL_DEPTH24_STENCIL8，GL_NEAREST）
                (f.bind_framebuffer.unwrap())(GL_READ_FRAMEBUFFER, self.fbo_ms);
                (f.bind_framebuffer.unwrap())(GL_DRAW_FRAMEBUFFER, self.ao_depth_fbo);
                (f.blit_framebuffer.unwrap())(0, 0, w, h, 0, 0, w, h, GL_DEPTH_BUFFER_BIT, GL_NEAREST);
                // 2) pass1：半分辨率世界空间重建 AO
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.ao_raw_fbo);
                glViewport(0, 0, aw, ah);
                glDisable(GL_DEPTH_TEST);
                glDepthMask(0);
                glDisable(GL_BLEND);
                glDisable(GL_CULL_FACE);
                (f.use_program.unwrap())(self.ao_prog);
                (f.active_texture.unwrap())(GL_TEXTURE6);
                glBindTexture(GL_TEXTURE_2D, self.ao_depth_tex);
                self.set_i_prog(self.ao_prog, "uDepth", 6);
                let inv_vp = self.inv_vp;
                self.set_mat4_prog(self.ao_prog, "uInvVp", &inv_vp);
                let vp = self.view_proj;
                self.set_mat4_prog(self.ao_prog, "uViewProj", &vp);
                self.set_vec3_prog(self.ao_prog, "uCamPos", self.cam_pos);
                self.set_vec3_prog(self.ao_prog, "uRes", [w as f32, h as f32, 0.0]);
                self.set_vec3_prog(self.ao_prog, "uResHalf", [aw as f32, ah as f32, 0.0]);
                (f.bind_vertex_array.unwrap())(self.vao_full);
                glDrawArrays(GL_TRIANGLES, 0, 3);
                (f.bind_vertex_array.unwrap())(0);
                // 3) pass2：全分辨率 4 tap 轻模糊 AO + 线性空间 mix 合成
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.ao_out_fbo);
                glViewport(0, 0, w, h);
                (f.use_program.unwrap())(self.ao_comp_prog);
                (f.active_texture.unwrap())(GL_TEXTURE0);
                glBindTexture(GL_TEXTURE_2D, self.tex_color);
                (f.active_texture.unwrap())(GL_TEXTURE6);
                glBindTexture(GL_TEXTURE_2D, self.ao_raw_tex);
                self.set_i_prog(self.ao_comp_prog, "uColor", 0);
                self.set_i_prog(self.ao_comp_prog, "uAO", 6);
                self.set_vec3_prog(self.ao_comp_prog, "uRes", [w as f32, h as f32, 0.0]);
                self.set_f_prog(self.ao_comp_prog, "uStrength", self.ao_strength);
                (f.bind_vertex_array.unwrap())(self.vao_full);
                glDrawArrays(GL_TRIANGLES, 0, 3);
                (f.bind_vertex_array.unwrap())(0);
                (f.active_texture.unwrap())(GL_TEXTURE0);
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.ao_out_fbo);
                self.ao_applied = true;
                self.stats.draw_calls += 2;
            }
            glPixelStorei(GL_PACK_ALIGNMENT, 1);
            let mut rgba = vec![0u8; (self.width * self.height * 4) as usize];
            glReadPixels(
                0,
                0,
                self.width,
                self.height,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                rgba.as_mut_ptr() as *mut c_void,
            );
            glFinish();
            let mut out = vec![0u32; (self.width * self.height) as usize];
            // GL 原点在左下，引擎帧缓冲原点在左上：这里翻转行序。
            let w = self.width as usize;
            let h = self.height as usize;
            for y in 0..h {
                let src_row = h - 1 - y;
                for x in 0..w {
                    let i = (src_row * w + x) * 4;
                    let r = rgba[i] as u32;
                    let g = rgba[i + 1] as u32;
                    let b = rgba[i + 2] as u32;
                    out[y * w + x] = (r << 16) | (g << 8) | b;
                }
            }
            // 每帧统一渲染日志（PC stderr / Android logcat BECF）。
            let fbo_status = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
            let gl_err = glGetError();
            crate::render_log::frame_stats(
                1 + if self.stats.shadow_maps > 0 { 1 } else { 0 },
                self.stats.tris,
                self.stats.draw_calls,
                fbo_status,
                gl_err,
            );
            Ok(out)
        }
    }

    /// 回读深度（0..1，左上原点；诊断/对拍用）。
    pub fn read_depth(&mut self) -> Vec<f32> {
        unsafe {
            let f = &self.fns;
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.fbo_depth_only);
            glPixelStorei(GL_PACK_ALIGNMENT, 1);
            let mut buf = vec![0f32; (self.width * self.height) as usize];
            glReadPixels(
                0,
                0,
                self.width,
                self.height,
                GL_DEPTH_COMPONENT,
                GL_FLOAT,
                buf.as_mut_ptr() as *mut c_void,
            );
            glFinish();
            let w = self.width as usize;
            let h = self.height as usize;
            let mut out = vec![0f32; w * h];
            for y in 0..h {
                let src = (h - 1 - y) * w;
                out[y * w..(y + 1) * w].copy_from_slice(&buf[src..src + w]);
            }
            out
        }
    }

    /// 回读方向光阴影图（诊断用；返回 `(res, 深度 0..1)`）。
    pub fn read_shadow_map(&mut self) -> Option<(i32, Vec<f32>)> {
        if self.shadow_tex_2d == 0 {
            return None;
        }
        let res = self.shadow_quality.dir_res();
        unsafe {
            let st = (self.fns.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
            let _ = st;
            (self.fns.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.shadow_fbo);
            (self.fns.framebuffer_texture_2d.unwrap())(
                GL_FRAMEBUFFER,
                GL_DEPTH_ATTACHMENT,
                GL_TEXTURE_2D,
                self.shadow_tex_2d,
                0,
            );
            glPixelStorei(GL_PACK_ALIGNMENT, 1);
            let mut buf = vec![0f32; (res * res) as usize];
            glReadPixels(0, 0, res, res, GL_DEPTH_COMPONENT, GL_FLOAT, buf.as_mut_ptr() as *mut c_void);
            glFinish();
            (self.fns.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, 0);
            Some((res, buf))
        }
    }

    /// 直显：把离屏结果 blit 到默认帧缓冲（可见窗口），调用方随后 SwapBuffers。
    pub fn blit_to_default(&mut self) {
        unsafe {
            let f = &self.fns;
            // AO 开启时本帧结果在 ao_out_fbo（全分辨率合成），否则仍是 fbo_resolve。
            let src_fbo = if self.ao_applied { self.ao_out_fbo } else { self.fbo_resolve };
            (f.bind_framebuffer.unwrap())(GL_READ_FRAMEBUFFER, src_fbo);
            (f.bind_framebuffer.unwrap())(GL_DRAW_FRAMEBUFFER, 0);
    (f.blit_framebuffer.unwrap())(
                0,
                0,
                self.width,
                self.height,
                0,
                0,
                self.width,
                self.height,
                GL_COLOR_BUFFER_BIT,
                GL_LINEAR,
            );
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, 0);
        }
    }

    /// 等待 GPU 完成（诊断/基准用）。
    pub fn finish(&self) {
        unsafe {
            glFinish();
        }
    }

    /// 同线程切换到本管线的 WGL 上下文（引擎主 raster 是另一个上下文）。
    #[cfg(windows)]
    pub fn make_current(&self) {
        unsafe {
            if wglMakeCurrent(self.hdc, self.hglrc) == 0 {
                // 上下文绑不回来 = hdc 失效/窗口被销毁；只报一次避免逐帧刷屏。
                static LOGGED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("[scene-gl] wglMakeCurrent 失败：隐藏窗口/DC 可能已失效");
                }
            }
        }
    }

    /// 非 Windows（Android 等）本轮未接 EGL：空操作，避免引用 WGL 符号导致链接失败。
    #[cfg(not(windows))]
    pub fn make_current(&self) {
        let _ = self;
    }

    /// 重建尺寸相关 RT（MSAA/解析/深度/不透明快照/半分辨率反射）。
    /// 同尺寸直接返回；引擎在窗口 resize 后调用。
    pub fn resize(&mut self, w: i32, h: i32) -> Result<(), String> {
        let (w, h) = (w.max(16), h.max(16));
        if w == self.width && h == self.height {
            return Ok(());
        }
        unsafe {
            let f = &self.fns;
            for t in [
                self.tex_color,
                self.tex_depth,
                self.opaque_color,
                self.opaque_depth,
                self.wr_color,
                self.wr_depth,
                self.ao_depth_tex,
                self.ao_raw_tex,
                self.ao_out_tex,
            ] {
                if t != 0 {
                    glDeleteTextures(1, &t);
                }
            }
            for rb in [self.rb_color, self.rb_depth] {
                if rb != 0 {
                    (f.delete_renderbuffers.unwrap())(1, &rb);
                }
            }
            for fb in [
                self.fbo_ms,
                self.fbo_resolve,
                self.fbo_depth_only,
                self.opaque_fbo,
                self.wr_fbo,
                self.ao_depth_fbo,
                self.ao_raw_fbo,
                self.ao_out_fbo,
            ] {
                if fb != 0 {
                    (f.delete_framebuffers.unwrap())(1, &fb);
                }
            }
            self.tex_color = 0;
            self.tex_depth = 0;
            self.opaque_color = 0;
            self.opaque_depth = 0;
            self.wr_color = 0;
            self.wr_depth = 0;
            self.ao_depth_tex = 0;
            self.ao_raw_tex = 0;
            self.ao_out_tex = 0;
            self.ao_depth_fbo = 0;
            self.ao_raw_fbo = 0;
            self.ao_out_fbo = 0;
            self.rb_color = 0;
            self.rb_depth = 0;
            self.fbo_ms = 0;
            self.fbo_resolve = 0;
            self.fbo_depth_only = 0;
            self.opaque_fbo = 0;
            self.wr_fbo = 0;
            self.ao_applied = false;
        }
        self.width = w;
        self.height = h;
        self.stats.width = w;
        self.stats.height = h;
        self.create_targets(w, h)?;
        self.create_water_targets()?;
        Ok(())
    }

    /// 设置程序化天空（top/horizon/bottom 为线性色）。参数变化才重建 128³ 立方体贴图。
    pub fn set_sky(
        &mut self,
        top: [f32; 3],
        horizon: [f32; 3],
        bottom: [f32; 3],
        strength: f32,
    ) {
        let changed = match &self.sky_params {
            None => true,
            Some((t, h, b, s)) => {
                !approx3(t, &top)
                    || !approx3(h, &horizon)
                    || !approx3(b, &bottom)
                    || (s - strength).abs() > 1e-6
            }
        };
        self.sky_strength = strength.max(0.0);
        if changed && self.rebuild_sky(top, horizon, bottom).is_ok() {
            self.sky_params = Some((top, horizon, bottom, strength));
        }
    }

    /// 写入本帧水面参数（引擎在不透明绘制之后、`draw_water` 之前调用）。
    pub fn set_water(&mut self, cfg: WaterConfig) {
        self.water = cfg;
    }

    /// 设置焦散接收者（水下地板/河床的 mesh key）。
    pub fn set_caustic_receivers(&mut self, keys: &[u64]) {
        self.caustic_receivers = keys.to_vec();
    }

    /// 可选：显式传入本帧 view/proj（水面深度线性化备用；当前实现用 view_proj 逆矩阵，
    /// 不依赖此调用）。
    pub fn set_camera_matrices(&mut self, view: &Mat4, proj: &Mat4) {
        self.cam_view = *view;
        self.cam_proj = *proj;
    }

    /// 画水面（在不透明物体之后、`end_frame` 之前）。
    pub fn draw_water(&mut self) -> Result<(), String> {
        if !self.water.enabled {
            return Ok(());
        }
        // 引擎在 draw 之后才 set_water/set_caustic_receivers：这里统一 flush。
        self.flush_opaque();
        unsafe { glFinish() };
        let t0 = std::time::Instant::now();

        if self.water.reflect > 0.0 {
            self.render_reflection()?;
        }
        self.blit_opaque_snapshot();
        self.draw_water_pass()?;

        unsafe { glFinish() };
        self.stats.water_ms = t0.elapsed().as_secs_f32() * 1000.0;
        self.stats.water = true;
        Ok(())
    }

    // ── 水面内部 ──

    /// 半分辨率反射 RT（颜色+深度）与不透明颜色/深度快照。
    fn create_water_targets(&mut self) -> Result<(), String> {
        let w = self.width.max(1);
        let h = self.height.max(1);
        unsafe {
            let f = &self.fns;

            // 不透明快照（颜色 + 深度）
            if self.opaque_color == 0 {
                glGenTextures(1, &mut self.opaque_color);
            }
            glBindTexture(GL_TEXTURE_2D, self.opaque_color);
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                GL_RGBA8 as i32,
                w,
                h,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                std::ptr::null(),
            );
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);

            if self.opaque_depth == 0 {
                glGenTextures(1, &mut self.opaque_depth);
            }
            glBindTexture(GL_TEXTURE_2D, self.opaque_depth);
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                GL_DEPTH_COMPONENT24 as i32,
                w,
                h,
                0,
                GL_DEPTH_COMPONENT,
                GL_FLOAT,
                std::ptr::null(),
            );
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);

            if self.opaque_fbo == 0 {
                (f.gen_framebuffers.unwrap())(1, &mut self.opaque_fbo);
            }
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.opaque_fbo);
            (f.framebuffer_texture_2d.unwrap())(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                self.opaque_color,
                0,
            );
            (f.framebuffer_texture_2d.unwrap())(
                GL_FRAMEBUFFER,
                GL_DEPTH_ATTACHMENT,
                GL_TEXTURE_2D,
                self.opaque_depth,
                0,
            );
            let st = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
            if st != GL_FRAMEBUFFER_COMPLETE {
                return Err(format!("opaque 快照 FBO 不完整：0x{st:04X}"));
            }

            // 半分辨率平面反射 RT
            let rw = (w / 2).max(1);
            let rh = (h / 2).max(1);
            self.wr_w = rw;
            self.wr_h = rh;
            if self.wr_color == 0 {
                glGenTextures(1, &mut self.wr_color);
            }
            glBindTexture(GL_TEXTURE_2D, self.wr_color);
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                GL_RGBA8 as i32,
                rw,
                rh,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                std::ptr::null(),
            );
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);

            if self.wr_depth == 0 {
                glGenTextures(1, &mut self.wr_depth);
            }
            glBindTexture(GL_TEXTURE_2D, self.wr_depth);
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                GL_DEPTH_COMPONENT24 as i32,
                rw,
                rh,
                0,
                GL_DEPTH_COMPONENT,
                GL_FLOAT,
                std::ptr::null(),
            );
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);

            if self.wr_fbo == 0 {
                (f.gen_framebuffers.unwrap())(1, &mut self.wr_fbo);
            }
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.wr_fbo);
            (f.framebuffer_texture_2d.unwrap())(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                self.wr_color,
                0,
            );
            (f.framebuffer_texture_2d.unwrap())(
                GL_FRAMEBUFFER,
                GL_DEPTH_ATTACHMENT,
                GL_TEXTURE_2D,
                self.wr_depth,
                0,
            );
            let st = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
            if st != GL_FRAMEBUFFER_COMPLETE {
                return Err(format!("反射 FBO 不完整：0x{st:04X}"));
            }
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, 0);
            glBindTexture(GL_TEXTURE_2D, 0);
        }
        Ok(())
    }

    /// 64×64 细分单位水面网格（[-1,1] XZ，y=0，法线 +Y）；用 model 缩放/平移。
    fn build_water_mesh(&mut self) -> Result<(), String> {
        const N: usize = 64;
        let mut positions = Vec::with_capacity((N + 1) * (N + 1));
        let mut normals = Vec::with_capacity((N + 1) * (N + 1));
        let mut uvs = Vec::with_capacity((N + 1) * (N + 1));
        let mut indices = Vec::with_capacity(N * N * 6);
        for j in 0..=N {
            for i in 0..=N {
                let x = -1.0 + 2.0 * i as f32 / N as f32;
                let z = -1.0 + 2.0 * j as f32 / N as f32;
                positions.push([x, 0.0, z]);
                normals.push([0.0, 1.0, 0.0]);
                uvs.push([i as f32 / N as f32, j as f32 / N as f32]);
            }
        }
        let row = (N + 1) as u32;
        for j in 0..N as u32 {
            for i in 0..N as u32 {
                let a = j * row + i;
                let b = a + 1;
                let c = a + row;
                let d = c + 1;
                indices.extend_from_slice(&[a, c, b, b, c, d]);
            }
        }
        unsafe {
            let f = &self.fns;
            (f.gen_vertex_arrays.unwrap())(1, &mut self.water_vao);
            (f.bind_vertex_array.unwrap())(self.water_vao);
            (f.gen_buffers.unwrap())(1, &mut self.water_vbo);
            (f.bind_buffer.unwrap())(GL_ARRAY_BUFFER, self.water_vbo);
            let mut data = Vec::with_capacity(positions.len() * 8);
            for i in 0..positions.len() {
                data.extend_from_slice(&[
                    positions[i][0],
                    positions[i][1],
                    positions[i][2],
                    normals[i][0],
                    normals[i][1],
                    normals[i][2],
                    uvs[i][0],
                    uvs[i][1],
                ]);
            }
            (f.buffer_data.unwrap())(
                GL_ARRAY_BUFFER,
                (data.len() * 4) as isize,
                data.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );
            (f.gen_buffers.unwrap())(1, &mut self.water_ebo);
            (f.bind_buffer.unwrap())(GL_ELEMENT_ARRAY_BUFFER, self.water_ebo);
            (f.buffer_data.unwrap())(
                GL_ELEMENT_ARRAY_BUFFER,
                (indices.len() * 4) as isize,
                indices.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );
            let stride = (8 * 4) as i32;
            (f.enable_vertex_attrib_array.unwrap())(0);
            (f.vertex_attrib_pointer.unwrap())(0, 3, GL_FLOAT, 0, stride, std::ptr::null());
            (f.enable_vertex_attrib_array.unwrap())(1);
            (f.vertex_attrib_pointer.unwrap())(1, 3, GL_FLOAT, 0, stride, 12 as *const c_void);
            (f.enable_vertex_attrib_array.unwrap())(2);
            (f.vertex_attrib_pointer.unwrap())(2, 2, GL_FLOAT, 0, stride, 24 as *const c_void);
            (f.bind_vertex_array.unwrap())(0);
        }
        self.water_index_count = indices.len() as i32;
        Ok(())
    }

    /// 镜像相机重画本帧不透明列表到半分辨率反射 RT。
    fn render_reflection(&mut self) -> Result<(), String> {
        if self.wr_fbo == 0 || self.opaque_list.is_empty() {
            return Ok(());
        }
        unsafe { glFinish() };
        let t0 = std::time::Instant::now();

        let cfg = self.water;
        let mirror = mirror_matrix(cfg.plane_y);
        let reflect_vp = self.view_proj.mul(&mirror);
        let mirror_eye = [
            self.cam_pos[0],
            2.0 * cfg.plane_y - self.cam_pos[1],
            self.cam_pos[2],
        ];

        unsafe {
            let f = &self.fns;
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.wr_fbo);
            glViewport(0, 0, self.wr_w, self.wr_h);
            glEnable(GL_DEPTH_TEST);
            glDepthFunc(GL_LEQUAL);
            glDepthMask(1);
            glEnable(GL_CULL_FACE);
            glCullFace(GL_BACK);
            glFrontFace(GL_CCW);
            glDisable(GL_BLEND);
            glClearColor(0.45, 0.55, 0.68, 1.0);
            glClearDepth(1.0);
            glClear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
        }

        self.bind_main_program(&reflect_vp, mirror_eye);
        let mut tris = 0u64;
        for cmd in &self.opaque_list {
            // LOD 溶解中的半透明片不进平面反射（反射 pass 不做排序/混合，
            // 画进去会是硬边 alpha 片）；过渡仅 0.3s，反射里短暂缺这一档可接受。
            if cmd.alpha < 0.999 {
                continue;
            }
            // 反射里不重复加焦散（镜像地板的焦散无意义且会污染反射色）。
            self.draw_opaque_cmd(cmd, false);
            if let Some(b) = self.meshes.get(&cmd.key) {
                tris += (b.index_count / 3) as u64;
            }
        }

        unsafe {
            let f = &self.fns;
            glFinish();
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.fbo_ms);
            glViewport(0, 0, self.width, self.height);
        }
        self.stats.reflect_tris = tris;
        self.stats.reflect_ms = t0.elapsed().as_secs_f32() * 1000.0;
        Ok(())
    }

    /// 把 MSAA 不透明颜色+深度 blit 到独立快照纹理（水面折射/深度用）。
    fn blit_opaque_snapshot(&mut self) {
        unsafe {
            let f = &self.fns;
            (f.bind_framebuffer.unwrap())(GL_READ_FRAMEBUFFER, self.fbo_ms);
            (f.bind_framebuffer.unwrap())(GL_DRAW_FRAMEBUFFER, self.opaque_fbo);
            (f.blit_framebuffer.unwrap())(
                0,
                0,
                self.width,
                self.height,
                0,
                0,
                self.width,
                self.height,
                GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT,
                GL_NEAREST,
            );
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.fbo_ms);
        }
    }

    /// 画水面网格（反射采样 + 折射吸收 + GGX 高光）。
    fn draw_water_pass(&mut self) -> Result<(), String> {
        if self.water_prog == 0 {
            return Err("water program 未初始化".into());
        }
        let cfg = self.water;
        let model = water_model(&cfg);
        let mirror = mirror_matrix(cfg.plane_y);
        let reflect_vp = self.view_proj.mul(&mirror);

        unsafe {
            let f = &self.fns;
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.fbo_ms);
            glViewport(0, 0, self.width, self.height);
            glEnable(GL_DEPTH_TEST);
            glDepthFunc(GL_LEQUAL);
            glDepthMask(1);
            glEnable(GL_CULL_FACE);
            glCullFace(GL_BACK);
            glFrontFace(GL_CCW);
            glDisable(GL_BLEND);

            (f.use_program.unwrap())(self.water_prog);
            self.set_mat4_prog(self.water_prog, "u_model", &model);
            self.set_mat4_prog(self.water_prog, "u_viewproj", &self.view_proj);
            self.set_mat4_prog(self.water_prog, "u_reflect_vp", &reflect_vp);
            self.set_mat4_prog(self.water_prog, "u_inv_vp", &self.inv_vp);
            self.set_vec3_prog(self.water_prog, "u_cam_pos", self.cam_pos);
            self.set_f_prog(self.water_prog, "u_time", cfg.time);
            self.set_f_prog(self.water_prog, "u_plane_y", cfg.plane_y);
            self.set_vec3_prog(self.water_prog, "u_color", cfg.color);
            self.set_f_prog(self.water_prog, "u_absorption", cfg.absorption);
            self.set_f_prog(self.water_prog, "u_wave_strength", cfg.wave_strength);
            self.set_f_prog(self.water_prog, "u_wave_speed", cfg.wave_speed);
            self.set_f_prog(self.water_prog, "u_wave_scale", cfg.wave_scale);
            self.set_f_prog(self.water_prog, "u_reflect", cfg.reflect);
            self.set_vec3_prog(self.water_prog, "u_sun_dir", self.sun_dir);
            self.set_vec3_prog(self.water_prog, "u_sun_color", [1.0, 0.96, 0.88]);
            self.set_f_prog(self.water_prog, "u_sun_intensity", 1.15);
            let loc = (f.get_uniform_location.unwrap())(
                self.water_prog,
                cstr("u_resolution").as_ptr(),
            );
            if loc >= 0 {
                (f.uniform2f.unwrap())(loc, self.width as f32, self.height as f32);
            }

            // 单元 6=反射色，7=不透明色，8=不透明深度。
            (f.active_texture.unwrap())(GL_TEXTURE6);
            glBindTexture(GL_TEXTURE_2D, self.wr_color);
            (f.active_texture.unwrap())(GL_TEXTURE7);
            glBindTexture(GL_TEXTURE_2D, self.opaque_color);
            (f.active_texture.unwrap())(GL_TEXTURE8);
            glBindTexture(GL_TEXTURE_2D, self.opaque_depth);
            (f.active_texture.unwrap())(GL_TEXTURE0);
            self.set_i_prog(self.water_prog, "u_reflect_tex", 6);
            self.set_i_prog(self.water_prog, "u_opaque_color", 7);
            self.set_i_prog(self.water_prog, "u_opaque_depth", 8);

            (f.bind_vertex_array.unwrap())(self.water_vao);
            glDrawElements(
                GL_TRIANGLES,
                self.water_index_count,
                GL_UNSIGNED_INT,
                std::ptr::null(),
            );
            (f.bind_vertex_array.unwrap())(0);
        }
        self.stats.water_tris = (self.water_index_count / 3) as u64;
        Ok(())
    }

    /// 程序化 128² 渐变立方体贴图（GL_RGB16F + mip 链）。
    fn rebuild_sky(
        &mut self,
        top: [f32; 3],
        horizon: [f32; 3],
        bottom: [f32; 3],
    ) -> Result<(), String> {
        const S: usize = 128;
        if self.sky_tex == 0 {
            let mut tex = 0u32;
            unsafe { glGenTextures(1, &mut tex) };
            self.sky_tex = tex;
        }
        let mut data = vec![0f32; S * S * 3];
        unsafe {
            let f = &self.fns;
            glBindTexture(GL_TEXTURE_CUBE_MAP, self.sky_tex);
            for face in 0..6u32 {
                for y in 0..S {
                    for x in 0..S {
                        let dir = cube_face_dir(face, x as f32, y as f32, S as f32);
                        let c = sky_gradient(dir[1], top, horizon, bottom);
                        let i = (y * S + x) * 3;
                        data[i] = c[0];
                        data[i + 1] = c[1];
                        data[i + 2] = c[2];
                    }
                }
                glTexImage2D(
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X + face,
                    0,
                    GL_RGB16F as i32,
                    S as i32,
                    S as i32,
                    0,
                    GL_RGB,
                    GL_FLOAT,
                    data.as_ptr() as *const c_void,
                );
            }
            (f.generate_mipmap.unwrap())(GL_TEXTURE_CUBE_MAP);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_MIN_FILTER, GL_LINEAR_MIPMAP_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_WRAP_R, GL_CLAMP_TO_EDGE as i32);
            // 立方体贴图面间无缝过滤（GL 3.2 核心；失败也不影响正确性）。
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_CUBE_MAP_SEAMLESS, 1);
            glBindTexture(GL_TEXTURE_CUBE_MAP, 0);
        }
        self.sky_max_lod = (S as f32).log2();
        Ok(())
    }

    /// 绑定阴影采样器到固定纹理单元（必须在 `self.prog` 赋值后调用，否则
    /// `getUniformLocation(0, ..)` 返回 -1，采样器全落回 0 号单元 → 全场判为阴影）。
    fn bind_samplers(&self) {
        unsafe {
            (self.fns.use_program.unwrap())(self.prog);
        }
        self.set_i("u_shadow_dir", 1);
        self.set_i("u_shadow_spot", 2);
        self.set_i("u_shadow_point", 3);
        // 环境立方体贴图单元 4，albedo 单元 5。
        self.set_i("u_env", 4);
        self.set_i("u_albedo", 5);
    }

    fn set_f_prog(&self, prog: u32, name: &str, v: f32) {
        unsafe {
            let f = &self.fns;
            let loc = (f.get_uniform_location.unwrap())(prog, cstr(name).as_ptr());
            if loc >= 0 {
                (f.uniform1f.unwrap())(loc, v);
            }
        }
    }

    fn set_vec3_prog(&self, prog: u32, name: &str, v: [f32; 3]) {
        unsafe {
            let f = &self.fns;
            let loc = (f.get_uniform_location.unwrap())(prog, cstr(name).as_ptr());
            if loc >= 0 {
                (f.uniform3f.unwrap())(loc, v[0], v[1], v[2]);
            }
        }
    }

    fn set_i_prog(&self, prog: u32, name: &str, v: i32) {
        unsafe {
            let f = &self.fns;
            let loc = (f.get_uniform_location.unwrap())(prog, cstr(name).as_ptr());
            if loc >= 0 {
                (f.uniform1i.unwrap())(loc, v);
            }
        }
    }

    /// 切回固定管线（**仅供回归对拍基线**：把"谁算颜色"换回 CPU，光栅仍在 GPU）。
    pub fn set_fixed_pipeline(&self) {
        unsafe {
            (self.fns.use_program.unwrap())(0);
        }
    }

    pub fn size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    // ── 内部 ──

    fn set_mat4(&self, name: &str, m: &Mat4) {
        self.set_mat4_prog(self.prog, name, m);
    }

    fn set_mat4_prog(&self, prog: u32, name: &str, m: &Mat4) {
        unsafe {
            let f = &self.fns;
            let loc = (f.get_uniform_location.unwrap())(prog, cstr(name).as_ptr());
            if loc < 0 {
                return;
            }
            let mut flat = [0f32; 16];
            for c in 0..4 {
                for r in 0..4 {
                    flat[c * 4 + r] = m.m[c][r];
                }
            }
            (f.uniform_matrix4fv.unwrap())(loc, 1, 0, flat.as_ptr());
        }
    }

    fn set_vec3(&self, name: &str, v: [f32; 3]) {
        unsafe {
            let f = &self.fns;
            let loc = (f.get_uniform_location.unwrap())(self.prog, cstr(name).as_ptr());
            if loc >= 0 {
                (f.uniform3f.unwrap())(loc, v[0], v[1], v[2]);
            }
        }
    }

    fn set_f(&self, name: &str, v: f32) {
        unsafe {
            let f = &self.fns;
            let loc = (f.get_uniform_location.unwrap())(self.prog, cstr(name).as_ptr());
            if loc >= 0 {
                (f.uniform1f.unwrap())(loc, v);
            }
        }
    }

    fn set_i(&self, name: &str, v: i32) {
        unsafe {
            let f = &self.fns;
            let loc = (f.get_uniform_location.unwrap())(self.prog, cstr(name).as_ptr());
            if loc >= 0 {
                (f.uniform1i.unwrap())(loc, v);
            }
        }
    }

    /// 设置 GPU 蒙皮 uniform：`flag_name`（int 0/1，0=按 bind 顶点直出）与
    /// `u_bones[0]`（mat4 数组，列主序，与 `deform_positions` 同布局）。
    ///
    /// `bones=None` / 空 时必须显式写 0：着色器不保证跨 draw 的 uniform 初值。
    fn apply_skin_uniforms(&self, prog: u32, flag_name: &str, bones: Option<&[[f32; 16]]>) {
        unsafe {
            let f = &self.fns;
            let n = bones.map(|b| b.len().min(MAX_SKIN_BONES)).unwrap_or(0);
            let floc = (f.get_uniform_location.unwrap())(prog, cstr(flag_name).as_ptr());
            if floc >= 0 {
                (f.uniform1i.unwrap())(floc, if n > 0 { 1 } else { 0 });
            }
            if n == 0 {
                return;
            }
            let mut loc = (f.get_uniform_location.unwrap())(prog, cstr("u_bones[0]").as_ptr());
            if loc < 0 {
                // 驱动差异：有的实现只认数组名本身。
                loc = (f.get_uniform_location.unwrap())(prog, cstr("u_bones").as_ptr());
            }
            if loc < 0 {
                if std::env::var_os("BECF_SKIN_DIAG").is_some() {
                    eprintln!("[gpu-skin] u_bones 位置查询失败（loc=-1）");
                }
                return;
            }
            if std::env::var_os("BECF_SKIN_DIAG").is_some() {
                eprintln!("[gpu-skin] u_bones loc={loc} n={n} flag_loc={floc}");
            }
            let b = bones.expect("n>0 implies Some");
            let mut flat: Vec<f32> = Vec::with_capacity(n * 16);
            for m in &b[..n] {
                flat.extend_from_slice(m);
            }
            (f.uniform_matrix4fv.unwrap())(loc, n as i32, 0, flat.as_ptr());
        }
    }

    /// 灯光数组 → UBO（std140：每盏 4×vec4 = 64B，最多 8 盏进阴影）。
    fn upload_lights(&mut self) {
        let mut dirs = 0i32;
        let mut points = 0i32;
        let mut spots = 0i32;
        let mut ambient = self.ambient;
        let mut packed: Vec<[f32; 16]> = Vec::new();
        let mut shadow_mats: Vec<Mat4> = Vec::new();
        // 焦散可见度复用第一盏方向光的阴影槽与光照方向。
        let mut dir_shadow_slot = -1i32;
        let mut sun_dir = [0.0f32, -1.0, 0.0];
        for l in &self.lights {
            if l.kind == 3 {
                ambient = [
                    ambient[0] + l.color[0] * l.intensity,
                    ambient[1] + l.color[1] * l.intensity,
                    ambient[2] + l.color[2] * l.intensity,
                ];
                continue;
            }
            if l.kind == 0 {
                // FS 里 l = normalize(-travel_dir)（从表面指向光源）。
                sun_dir = norm3([-l.dir[0], -l.dir[1], -l.dir[2]]);
            }
            let cone = (l.cone_deg.clamp(2.0, 179.0) * 0.5).to_radians();
            let cos_out = cone.cos();
            let cos_in = (cone * 0.72).cos();
            let shadow_slot = if l.cast_shadow && self.shadow_quality != ShadowQuality::Off {
                let slot = shadow_mats.len() as f32;
                match l.kind {
                    0 => {
                        shadow_mats.push(self.shadow_dir_mvp);
                        dir_shadow_slot = slot as i32;
                    }
                    2 => shadow_mats.push(self.shadow_spot_mvp),
                    1 => shadow_mats.push(self.shadow_point_mvp[0]),
                    _ => {}
                }
                slot
            } else {
                -1.0
            };
            packed.push([
                l.pos[0], l.pos[1], l.pos[2], l.range,
                l.dir[0], l.dir[1], l.dir[2], cos_out,
                l.color[0], l.color[1], l.color[2], l.intensity,
                l.kind as f32, shadow_slot, cos_in, if l.cast_shadow { 1.0 } else { 0.0 },
            ]);
            match l.kind {
                0 => dirs += 1,
                1 => points += 1,
                _ => spots += 1,
            }
        }
        unsafe {
            let f = &self.fns;
            if !packed.is_empty() {
                (f.bind_buffer.unwrap())(GL_UNIFORM_BUFFER, self.ubo);
                (f.buffer_sub_data.unwrap())(
                    GL_UNIFORM_BUFFER,
                    0,
                    (packed.len() * 64) as isize,
                    packed.as_ptr() as *const c_void,
                );
                (f.bind_buffer.unwrap())(GL_UNIFORM_BUFFER, 0);
            }
        }
        self.set_i("u_light_count", packed.len() as i32);
        self.set_i("u_dir_count", dirs);
        self.set_i("u_point_count", points);
        self.set_i("u_spot_count", spots);
        self.set_vec3("u_ambient", ambient);
        self.set_i("u_shadow_count", shadow_mats.len() as i32);
        for (i, m) in self.shadow_point_mvp.iter().enumerate() {
            unsafe {
                let f = &self.fns;
                let name = format!("u_point_mat[{i}]");
                let loc = (f.get_uniform_location.unwrap())(self.prog, cstr(&name).as_ptr());
                if loc >= 0 {
                    let mut flat = [0f32; 16];
                    for c in 0..4 {
                        for r in 0..4 {
                            flat[c * 4 + r] = m.m[c][r];
                        }
                    }
                    (f.uniform_matrix4fv.unwrap())(loc, 1, 0, flat.as_ptr());
                }
            }
        }
        // 阴影矩阵：u_shadow_mat[0..8]
        for (i, m) in shadow_mats.iter().take(8).enumerate() {
            unsafe {
                let f = &self.fns;
                let name = format!("u_shadow_mat[{i}]");
                let loc = (f.get_uniform_location.unwrap())(self.prog, cstr(&name).as_ptr());
                if loc >= 0 {
                    let mut flat = [0f32; 16];
                    for c in 0..4 {
                        for r in 0..4 {
                            flat[c * 4 + r] = m.m[c][r];
                        }
                    }
                    (f.uniform_matrix4fv.unwrap())(loc, 1, 0, flat.as_ptr());
                }
            }
        }
        self.dir_shadow_slot = dir_shadow_slot;
        self.sun_dir = sun_dir;
    }

    fn build_program(&mut self) -> Result<u32, String> {
        let vs = compile_shader(&self.fns, GL_VERTEX_SHADER, VS_SRC)?;
        let fs = compile_shader(&self.fns, GL_FRAGMENT_SHADER, FS_SRC)?;
        let prog = link_program(&self.fns, vs, fs)?;
        unsafe {
            let f = &self.fns;
            (f.use_program.unwrap())(prog);
            // 灯光 UBO（32 盏 × 64B，std140）
            let mut ubo = 0u32;
            (f.gen_buffers.unwrap())(1, &mut ubo);
            (f.bind_buffer.unwrap())(GL_UNIFORM_BUFFER, ubo);
            (f.buffer_data.unwrap())(
                GL_UNIFORM_BUFFER,
                (32 * 64) as isize,
                std::ptr::null(),
                GL_DYNAMIC_DRAW,
            );
            (f.bind_buffer.unwrap())(GL_UNIFORM_BUFFER, 0);
            self.ubo = ubo;
            let block = (f.uniform_block_index.unwrap())(prog, cstr("Lights").as_ptr());
            if block != 0xFFFF_FFFF {
                (f.uniform_block_binding.unwrap())(prog, block, 0);
            }
            (f.bind_buffer_base.unwrap())(GL_UNIFORM_BUFFER, 0, ubo);
        }
        // 阴影 pass 只需 viewproj + model 的极简程序。
        let svs = compile_shader(&self.fns, GL_VERTEX_SHADER, SHADOW_VS_SRC)?;
        let sfs = compile_shader(&self.fns, GL_FRAGMENT_SHADER, SHADOW_FS_SRC)?;
        self.shadow_prog = link_program(&self.fns, svs, sfs)?;
        Ok(prog)
    }

    // ── 环境光遮蔽（render.ao）程序 ──
    /// 编译 AO 两遍程序（深度重建 AO + 全分辨率合成）；失败只把 AO 降级为关。
    fn build_ao_programs(&mut self) {
        unsafe {
            let f = &self.fns;
            (f.gen_vertex_arrays.unwrap())(1, &mut self.vao_full);
            (f.bind_vertex_array.unwrap())(0);
        }
        let pre_fs = ao_pre_fs_src();
        let comp_fs = AO_COMP_FS_SRC.to_string();
        let build = |fs_src: &str| -> Result<u32, String> {
            let vs = compile_shader(&self.fns, GL_VERTEX_SHADER, AO_VS_SRC)?;
            let fs = compile_shader(&self.fns, GL_FRAGMENT_SHADER, fs_src)?;
            link_program(&self.fns, vs, fs)
        };
        let pre = build(&pre_fs);
        let comp = build(&comp_fs);
        match (pre, comp) {
            (Ok(p), Ok(c)) => {
                self.ao_prog = p;
                self.ao_comp_prog = c;
            }
            (Err(e), _) | (_, Err(e)) => {
                self.ao_prog = 0;
                self.ao_comp_prog = 0;
                eprintln!("[scene-gl] AO 着色器编译失败，环境光遮蔽降级为关：{e}");
            }
        }
    }

    fn build_water_program(&mut self) -> Result<u32, String> {
        let vs = compile_shader(&self.fns, GL_VERTEX_SHADER, WATER_VS_SRC)?;
        let fs = compile_shader(&self.fns, GL_FRAGMENT_SHADER, WATER_FS_SRC)?;
        let prog = link_program(&self.fns, vs, fs)?;
        unsafe {
            let f = &self.fns;
            (f.use_program.unwrap())(prog);
        }
        self.set_i_prog(prog, "u_reflect_tex", 6);
        self.set_i_prog(prog, "u_opaque_color", 7);
        self.set_i_prog(prog, "u_opaque_depth", 8);
        Ok(prog)
    }

    fn create_targets(&mut self, w: i32, h: i32) -> Result<(), String> {
        unsafe {
            let f = &self.fns;
            // 颜色纹理（解析目标）
            glGenTextures(1, &mut self.tex_color);
            glBindTexture(GL_TEXTURE_2D, self.tex_color);
            glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8 as i32, w, h, 0, GL_BGRA, GL_UNSIGNED_BYTE, std::ptr::null());
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);
            // 深度纹理（供反射/水面采样）
            glGenTextures(1, &mut self.tex_depth);
            glBindTexture(GL_TEXTURE_2D, self.tex_depth);
            glTexImage2D(GL_TEXTURE_2D, 0, GL_DEPTH_COMPONENT24 as i32, w, h, 0, GL_DEPTH_COMPONENT, GL_FLOAT, std::ptr::null());
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
            glBindTexture(GL_TEXTURE_2D, 0);

            // 解析 FBO：颜色纹理 + 深度纹理
            (f.gen_framebuffers.unwrap())(1, &mut self.fbo_resolve);
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.fbo_resolve);
            (f.framebuffer_texture_2d.unwrap())(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, self.tex_color, 0);
            (f.framebuffer_texture_2d.unwrap())(GL_FRAMEBUFFER, GL_DEPTH_ATTACHMENT, GL_TEXTURE_2D, self.tex_depth, 0);
            let st = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
            if st != GL_FRAMEBUFFER_COMPLETE {
                return Err(format!("resolve FBO 不完整：0x{st:04X}"));
            }

            // 深度-only FBO（回读深度）
            (f.gen_framebuffers.unwrap())(1, &mut self.fbo_depth_only);
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.fbo_depth_only);
            (f.framebuffer_texture_2d.unwrap())(GL_FRAMEBUFFER, GL_DEPTH_ATTACHMENT, GL_TEXTURE_2D, self.tex_depth, 0);
            let _ = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);

            // MSAA FBO（颜色/深度 renderbuffer）
            let mut samples = self.samples;
            loop {
                (f.gen_framebuffers.unwrap())(1, &mut self.fbo_ms);
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.fbo_ms);
                (f.gen_renderbuffers.unwrap())(1, &mut self.rb_color);
                (f.bind_renderbuffer.unwrap())(GL_RENDERBUFFER, self.rb_color);
                if samples > 1 {
                    (f.renderbuffer_storage_ms.unwrap())(GL_RENDERBUFFER, samples, GL_RGBA8, w, h);
                } else {
                    (f.renderbuffer_storage.unwrap())(GL_RENDERBUFFER, GL_RGBA8, w, h);
                }
                (f.framebuffer_renderbuffer.unwrap())(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_RENDERBUFFER, self.rb_color);
                (f.gen_renderbuffers.unwrap())(1, &mut self.rb_depth);
                (f.bind_renderbuffer.unwrap())(GL_RENDERBUFFER, self.rb_depth);
                if samples > 1 {
                    (f.renderbuffer_storage_ms.unwrap())(GL_RENDERBUFFER, samples, GL_DEPTH24_STENCIL8, w, h);
                } else {
                    (f.renderbuffer_storage.unwrap())(GL_RENDERBUFFER, GL_DEPTH24_STENCIL8, w, h);
                }
                (f.framebuffer_renderbuffer.unwrap())(GL_FRAMEBUFFER, GL_DEPTH_ATTACHMENT, GL_RENDERBUFFER, self.rb_depth);
                let s = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
                if s == GL_FRAMEBUFFER_COMPLETE {
                    self.samples = samples;
                    self.stats.msaa = samples as u32;
                    break;
                }
                if samples <= 1 {
                    return Err(format!("MSAA FBO 不完整：0x{s:04X}"));
                }
                samples /= 2;
            }

            // ── 环境光遮蔽目标（render.ao）：深度 resolve + 半分辨率 raw + 全分辨率 out ──
            let (aw, ah) = ((w / 2).max(1), (h / 2).max(1));
            glGenTextures(1, &mut self.ao_depth_tex);
            glBindTexture(GL_TEXTURE_2D, self.ao_depth_tex);
            glTexImage2D(
                GL_TEXTURE_2D, 0, GL_DEPTH24_STENCIL8 as i32, w, h, 0,
                GL_DEPTH_STENCIL, GL_UNSIGNED_INT_24_8, std::ptr::null(),
            );
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
            glBindTexture(GL_TEXTURE_2D, 0);
            (f.gen_framebuffers.unwrap())(1, &mut self.ao_depth_fbo);
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.ao_depth_fbo);
            (f.framebuffer_texture_2d.unwrap())(
                GL_FRAMEBUFFER, GL_DEPTH_STENCIL_ATTACHMENT, GL_TEXTURE_2D, self.ao_depth_tex, 0,
            );
            (f.draw_buffers.unwrap())(1, &GL_NONE);
            let s_d = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
            if s_d != GL_FRAMEBUFFER_COMPLETE {
                (f.delete_framebuffers.unwrap())(1, &self.ao_depth_fbo);
                self.ao_depth_fbo = 0;
                glDeleteTextures(1, &self.ao_depth_tex);
                self.ao_depth_tex = 0;
                eprintln!("[scene-gl] AO 深度 FBO 不完整（0x{s_d:04X}），AO 降级为关");
            }
            // raw（半分辨率）/ out（全分辨率）：RGBA8 线性过滤
            for (which, tw, th) in [(0u8, aw, ah), (1u8, w, h)] {
                let mut tex = 0u32;
                let mut fbo = 0u32;
                glGenTextures(1, &mut tex);
                glBindTexture(GL_TEXTURE_2D, tex);
                glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8 as i32, tw, th, 0, GL_RGBA, GL_UNSIGNED_BYTE, std::ptr::null());
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
                glBindTexture(GL_TEXTURE_2D, 0);
                (f.gen_framebuffers.unwrap())(1, &mut fbo);
                (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, fbo);
                (f.framebuffer_texture_2d.unwrap())(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
                let s = (f.check_framebuffer_status.unwrap())(GL_FRAMEBUFFER);
                if s != GL_FRAMEBUFFER_COMPLETE {
                    (f.delete_framebuffers.unwrap())(1, &fbo);
                    glDeleteTextures(1, &tex);
                    fbo = 0;
                    tex = 0;
                    eprintln!("[scene-gl] AO 颜色 FBO 不完整（0x{s:04X}），AO 降级为关");
                }
                if which == 0 {
                    self.ao_raw_tex = tex;
                    self.ao_raw_fbo = fbo;
                } else {
                    self.ao_out_tex = tex;
                    self.ao_out_fbo = fbo;
                }
            }
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, 0);
            (f.bind_renderbuffer.unwrap())(GL_RENDERBUFFER, 0);
        }
        Ok(())
    }

    fn recreate_shadow_targets(&mut self) -> Result<(), String> {
        let q = self.shadow_quality;
        if q == ShadowQuality::Off {
            return Ok(());
        }
        unsafe {
            let f = &self.fns;
            let res = q.dir_res().max(q.local_res());
            if self.shadow_tex_2d == 0 {
                glGenTextures(1, &mut self.shadow_tex_2d);
                glGenTextures(1, &mut self.shadow_tex_spot);
                glGenTextures(1, &mut self.shadow_tex_cube);
                (f.gen_framebuffers.unwrap())(1, &mut self.shadow_fbo);
            }
            // 深度-only FBO：必须显式声明不画颜色，否则兼容上下文默认期望
            // GL_COLOR_ATTACHMENT0，FBO 判为不完整 → 深度图保持未定义（全 0）→ 全场变黑。
            (f.bind_framebuffer.unwrap())(GL_FRAMEBUFFER, self.shadow_fbo);
            (f.draw_buffers.unwrap())(1, &GL_NONE);
            // 2D 阴影纹理（方向光）
            glBindTexture(GL_TEXTURE_2D, self.shadow_tex_2d);
            glTexImage2D(GL_TEXTURE_2D, 0, GL_DEPTH_COMPONENT24 as i32, res, res, 0, GL_DEPTH_COMPONENT, GL_FLOAT, std::ptr::null());
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_BORDER as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_BORDER as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_COMPARE_MODE, GL_COMPARE_REF_TO_TEXTURE as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_COMPARE_FUNC, GL_LEQUAL as i32);
            // 聚光 2D 阴影纹理
            let spot_res = q.local_res();
            glBindTexture(GL_TEXTURE_2D, self.shadow_tex_spot);
            glTexImage2D(GL_TEXTURE_2D, 0, GL_DEPTH_COMPONENT24 as i32, spot_res, spot_res, 0, GL_DEPTH_COMPONENT, GL_FLOAT, std::ptr::null());
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_BORDER as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_BORDER as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_COMPARE_MODE, GL_COMPARE_REF_TO_TEXTURE as i32);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_COMPARE_FUNC, GL_LEQUAL as i32);
            // cube（点光 6 面）
            glBindTexture(GL_TEXTURE_CUBE_MAP, self.shadow_tex_cube);
            for face in 0..6u32 {
                glTexImage2D(
                    0x8515 + face,
                    0,
                    GL_DEPTH_COMPONENT24 as i32,
                    res,
                    res,
                    0,
                    GL_DEPTH_COMPONENT,
                    GL_FLOAT,
                    std::ptr::null(),
                );
            }
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_WRAP_R, GL_CLAMP_TO_EDGE as i32);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_COMPARE_MODE, GL_COMPARE_REF_TO_TEXTURE as i32);
            glTexParameteri(GL_TEXTURE_CUBE_MAP, GL_TEXTURE_COMPARE_FUNC, GL_LEQUAL as i32);
            glBindTexture(GL_TEXTURE_CUBE_MAP, 0);
            glBindTexture(GL_TEXTURE_2D, 0);
        }
        Ok(())
    }
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

fn norm3(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if l > 1e-9 {
        [v[0] / l, v[1] / l, v[2] / l]
    } else {
        [0.0, -1.0, 0.0]
    }
}

fn approx3(a: &[f32; 3], b: &[f32; 3]) -> bool {
    (a[0] - b[0]).abs() < 1e-6
        && (a[1] - b[1]).abs() < 1e-6
        && (a[2] - b[2]).abs() < 1e-6
}

fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn smoothstep_f(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 关于水平面 y=plane_y 的世界空间镜像矩阵：y' = -y + 2*plane_y。
fn mirror_matrix(plane_y: f32) -> Mat4 {
    let mut m = Mat4::identity();
    m.m[1][1] = -1.0;
    m.m[3][1] = 2.0 * plane_y;
    m
}

/// 单位水面网格 → 实际尺寸/高度（非均匀缩放只影响 XZ，法线仍为 +Y）。
fn water_model(cfg: &WaterConfig) -> Mat4 {
    let mut m = Mat4::identity();
    m.m[0][0] = cfg.half_x.max(0.001);
    m.m[2][2] = cfg.half_z.max(0.001);
    m.m[3][1] = cfg.plane_y;
    m
}

/// 立方体贴图某面某像素的世界方向（仅 y 分量用于天空渐变，朝向约定不影响渐变）。
fn cube_face_dir(face: u32, x: f32, y: f32, size: f32) -> [f32; 3] {
    let u = (x + 0.5) / size * 2.0 - 1.0;
    let v = (y + 0.5) / size * 2.0 - 1.0;
    let d = match face {
        0 => [1.0, -v, -u],
        1 => [-1.0, -v, u],
        2 => [u, 1.0, v],
        3 => [u, -1.0, -v],
        4 => [u, -v, 1.0],
        _ => [-u, -v, -1.0],
    };
    norm3(d)
}

/// 天空渐变：地平线附近平滑过渡到 top/bottom。
fn sky_gradient(y: f32, top: [f32; 3], horizon: [f32; 3], bottom: [f32; 3]) -> [f32; 3] {
    if y >= 0.0 {
        mix3(horizon, top, smoothstep_f(0.0, 0.55, y))
    } else {
        mix3(horizon, bottom, smoothstep_f(0.0, 0.55, -y))
    }
}

/// 4×4 矩阵求逆（列主序输入/输出；奇异时返回单位阵）。
fn invert_mat4(m: &Mat4) -> Mat4 {
    // m.m[col][row]（列主序）；用 3×3 余子式求逆（行主序计算，再写回列主序）。
    // 注意：旧实现（第四轮 AO 首次接线时）索引口径写错，逆矩阵并不满足 M × M⁻¹ = I；
    // 只有 AO 世界空间重建用到它，已由单测 `invert_mat4_inverts_projection_view_and_roundtrips_world_points` 锁定。
    let a = |r: usize, c: usize| m.m[c][r];
    let det3 = |r0: usize, r1: usize, r2: usize, c0: usize, c1: usize, c2: usize| -> f32 {
        a(r0, c0) * (a(r1, c1) * a(r2, c2) - a(r1, c2) * a(r2, c1))
            - a(r0, c1) * (a(r1, c0) * a(r2, c2) - a(r1, c2) * a(r2, c0))
            + a(r0, c2) * (a(r1, c0) * a(r2, c1) - a(r1, c1) * a(r2, c0))
    };
    let mut cof = [[0f32; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            let rows: Vec<usize> = (0..4).filter(|&i| i != r).collect();
            let cols: Vec<usize> = (0..4).filter(|&j| j != c).collect();
            let minor = det3(rows[0], rows[1], rows[2], cols[0], cols[1], cols[2]);
            let sign = if (r + c) % 2 == 0 { 1.0 } else { -1.0 };
            cof[r][c] = sign * minor;
        }
    }
    let det = a(0, 0) * cof[0][0] + a(0, 1) * cof[0][1] + a(0, 2) * cof[0][2] + a(0, 3) * cof[0][3];
    if det.abs() < 1e-12 {
        return Mat4::identity();
    }
    let inv_det = 1.0 / det;
    let mut out = Mat4::identity();
    for row in 0..4 {
        for col in 0..4 {
            // 逆矩阵 inv[row][col] = cof[col][row] / det；存回 m[col][row]
            out.m[col][row] = cof[col][row] * inv_det;
        }
    }
    out
}
fn compile_shader(f: &GlFns, kind: u32, src: &str) -> Result<u32, String> {
    unsafe {
        let sh = (f.create_shader.unwrap())(kind);
        if sh == 0 {
            return Err("glCreateShader 返回 0".into());
        }
        let c = cstr(src);
        let ptr = c.as_ptr();
        let len = src.len() as i32;
        (f.shader_source.unwrap())(sh, 1, &ptr, &len);
        (f.compile_shader.unwrap())(sh);
        let mut ok = 0i32;
        (f.get_shaderiv.unwrap())(sh, GL_COMPILE_STATUS, &mut ok);
        let stage = if kind == GL_VERTEX_SHADER {
            "vertex"
        } else {
            "fragment"
        };
        if ok == 0 {
            let mut len = 0i32;
            (f.get_shaderiv.unwrap())(sh, GL_INFO_LOG_LENGTH, &mut len);
            let mut buf = vec![0 as c_char; (len.max(1)) as usize];
            (f.get_shader_info_log.unwrap())(sh, len, &mut len, buf.as_mut_ptr());
            let msg = CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned();
            crate::render_log::shader_log(stage, "scene_gl", false, &msg);
            #[cfg(target_os = "android")]
            becf_platform::android_log::error(&format!(
                "[shader] compile FAIL stage={stage} log={msg}"
            ));
            return Err(format!("着色器编译失败（{stage}）：{msg}"));
        }
        crate::render_log::shader_log(stage, "scene_gl", true, "");
        #[cfg(target_os = "android")]
        becf_platform::android_log::info(&format!("[shader] compile ok stage={stage}"));
        Ok(sh)
    }
}

fn link_program(f: &GlFns, vs: u32, fs: u32) -> Result<u32, String> {
    unsafe {
        let p = (f.create_program.unwrap())();
        (f.attach_shader.unwrap())(p, vs);
        (f.attach_shader.unwrap())(p, fs);
        (f.link_program.unwrap())(p);
        let mut ok = 0i32;
        (f.get_programiv.unwrap())(p, GL_LINK_STATUS, &mut ok);
        if ok == 0 {
            let mut len = 0i32;
            (f.get_programiv.unwrap())(p, GL_INFO_LOG_LENGTH, &mut len);
            let mut buf = vec![0 as c_char; (len.max(1)) as usize];
            (f.get_program_info_log.unwrap())(p, len, &mut len, buf.as_mut_ptr());
            let msg = CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned();
            crate::render_log::shader_log("program", "scene_gl", false, &msg);
            #[cfg(target_os = "android")]
            becf_platform::android_log::error(&format!("[shader] link FAIL program log={msg}"));
            return Err(format!("链接失败：{msg}"));
        }
        crate::render_log::shader_log("program", "scene_gl", true, "");
        #[cfg(target_os = "android")]
        becf_platform::android_log::info("[shader] link ok program=scene_gl");
        (f.delete_shader.unwrap())(vs);
        (f.delete_shader.unwrap())(fs);
        Ok(p)
    }
}

#[cfg(windows)]
fn choose_and_set_pixel_format(hdc: Hdc) -> bool {
    #[repr(C)]
    struct PixelFormatDescriptor {
        n_size: u16,
        n_version: u16,
        dw_flags: u32,
        i_pixel_type: u8,
        c_color_bits: u8,
        c_red_bits: u8,
        c_red_shift: u8,
        c_green_bits: u8,
        c_green_shift: u8,
        c_blue_bits: u8,
        c_blue_shift: u8,
        c_alpha_bits: u8,
        c_alpha_shift: u8,
        c_accum_bits: u8,
        c_accum_red_bits: u8,
        c_accum_green_bits: u8,
        c_accum_blue_bits: u8,
        c_accum_alpha_bits: u8,
        c_depth_bits: u8,
        c_stencil_bits: u8,
        c_aux_bits: u8,
        i_layer_type: u8,
        b_reserved: u8,
        dw_layer_mask: u32,
        dw_visible_mask: u32,
        dw_damage_mask: u32,
    }
    #[link(name = "gdi32")]
    extern "system" {
        fn ChoosePixelFormat(hdc: Hdc, pfd: *const PixelFormatDescriptor) -> i32;
        fn SetPixelFormat(hdc: Hdc, fmt: i32, pfd: *const PixelFormatDescriptor) -> i32;
    }
    const PFD_DRAW_TO_WINDOW: u32 = 0x0000_0004;
    const PFD_SUPPORT_OPENGL: u32 = 0x0000_0020;
    const PFD_DOUBLEBUFFER: u32 = 0x0000_0001;
    let pfd = PixelFormatDescriptor {
        n_size: std::mem::size_of::<PixelFormatDescriptor>() as u16,
        n_version: 1,
        dw_flags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
        i_pixel_type: 0,
        c_color_bits: 32,
        c_red_bits: 8,
        c_red_shift: 16,
        c_green_bits: 8,
        c_green_shift: 8,
        c_blue_bits: 8,
        c_blue_shift: 0,
        c_alpha_bits: 8,
        c_alpha_shift: 24,
        c_accum_bits: 0,
        c_accum_red_bits: 0,
        c_accum_green_bits: 0,
        c_accum_blue_bits: 0,
        c_accum_alpha_bits: 0,
        c_depth_bits: 24,
        c_stencil_bits: 8,
        c_aux_bits: 0,
        i_layer_type: 0,
        b_reserved: 0,
        dw_layer_mask: 0,
        dw_visible_mask: 0,
        dw_damage_mask: 0,
    };
    unsafe {
        let fmt = ChoosePixelFormat(hdc, &pfd);
        if fmt == 0 {
            return false;
        }
        SetPixelFormat(hdc, fmt, &pfd) != 0
    }
}

// ───────────────────────────── 着色器 ─────────────────────────────

const AO_VS_SRC: &str = r#"#version 330
// 全屏三角：gl_VertexID 0/1/2 → (-1,-1) (3,-1) (-1,3)，不需要顶点缓冲/属性。
void main() {
    vec2 p = vec2(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0);
    gl_Position = vec4(p, 0.0, 1.0);
}
"#;

/// 半分辨率 AO 计算：从深度纹理用 uInvVp 重建世界坐标，法线用相邻像素世界位置叉积，
/// 16 tap 黄金角螺旋（半径 __RADIUS__ m、增益 __GAIN__）；半径像素数按 dFdx(P) 的世界像素尺寸换算并夹到 1..48 px。
/// 数值与 Ocean 后端（scene_ocean.rs ao_fs）同一套，只把视图空间换成世界空间。
fn ao_pre_fs_src() -> String {
    AO_PRE_FS_SRC_T
        .replace("__TAPS__", &crate::scene_ocean::AO_TAPS.to_string())
        .replace("__RADIUS__", &format!("{:.4}", crate::scene_ocean::AO_RADIUS))
        .replace("__GAIN__", &format!("{:.4}", crate::scene_ocean::AO_GAIN))
}

const AO_PRE_FS_SRC_T: &str = r#"#version 330
uniform sampler2D uDepth;   // 单元 6：resolve 后的 GL_DEPTH24_STENCIL8 深度
uniform mat4 uInvVp;        // 逆 view_proj（世界空间重建）
uniform mat4 uViewProj;     // view_proj（半球采样点投影回屏幕）
uniform vec3 uCamPos;       // 世界空间相机位置
uniform vec3 uRes;          // 全分辨率 (w, h)
uniform vec3 uResHalf;      // 本 pass 目标 (aw, ah)
out vec4 frag_color;

const int AO_TAPS = __TAPS__;
const float AO_RADIUS = __RADIUS__;
const float AO_GAIN = __GAIN__;
const float AO_BIAS = 0.04;   // 采样点判定的世界空间深度偏差（m）

vec3 ao_world_pos(vec2 uv, float d) {
    vec2 ndc = uv * 2.0 - 1.0;
    vec4 w = uInvVp * vec4(ndc, d * 2.0 - 1.0, 1.0);
    return w.xyz / (abs(w.w) < 1e-6 ? 1e-6 : w.w);
}
float ao_hash12(vec2 p) {
    vec3 p3 = fract(vec3(p.xyx) * 0.1031);
    p3 += dot(p3, p3.yzx + 33.33);
    return fract((p3.x + p3.y) * p3.z);
}
void main() {
    // 当前半分辨率纹素中心（uv 归一化后同比例映射到全分辨率深度纹理）
    vec2 cell = floor(gl_FragCoord.xy);
    vec2 uv = (cell + 0.5) / uResHalf.xy;
    float d0 = texture(uDepth, uv).r;
    if (d0 >= 1.0) { frag_color = vec4(1.0); return; }
    vec3 P = ao_world_pos(uv, d0);
    vec2 h = 1.0 / uResHalf.xy;                                // 半分辨率纹素步长（uv 空间）
    // 法线：显式取 4 邻居重建世界位置做差分；优先用「更近的那一侧」，
    // 避免轮廓处把背景的巨大重建点带进导数（dFdx 跨深度断崖 → 轮廓黑边）。
    float dL = texture(uDepth, uv - vec2(h.x, 0.0)).r;
    float dR = texture(uDepth, uv + vec2(h.x, 0.0)).r;
    float dD = texture(uDepth, uv - vec2(0.0, h.y)).r;
    float dU = texture(uDepth, uv + vec2(0.0, h.y)).r;
    vec3 PL = ao_world_pos(uv - vec2(h.x, 0.0), dL);
    vec3 PR = ao_world_pos(uv + vec2(h.x, 0.0), dR);
    vec3 PD = ao_world_pos(uv - vec2(0.0, h.y), dD);
    vec3 PU = ao_world_pos(uv + vec2(0.0, h.y), dU);
    vec3 dx = P - PL;
    if (dL >= 1.0 || (dR < 1.0 && length(PR - P) < length(P - PL))) { dx = PR - P; }
    if (dL >= 1.0 && dR >= 1.0) { dx = vec3(0.0); }
    vec3 dy = P - PD;
    if (dD >= 1.0 || (dU < 1.0 && length(PU - P) < length(P - PD))) { dy = PU - P; }
    if (dD >= 1.0 && dU >= 1.0) { dy = vec3(0.0); }
    vec3 N = vec3(0.0);
    if (dot(dx, dx) > 1e-12 && dot(dy, dy) > 1e-12) {
        N = normalize(cross(dx, dy));
    } else if (dot(dx, dx) > 1e-12) {
        N = normalize(cross(dx, uCamPos - P));
    } else if (dot(dy, dy) > 1e-12) {
        N = normalize(cross(uCamPos - P, dy));
    } else {
        N = normalize(uCamPos - P);
    }
    if (dot(N, uCamPos - P) < 0.0) { N = -N; }
    // 半球切空间基（tangent/bitangent）
    vec3 up = abs(N.y) < 0.99 ? vec3(0.0, 1.0, 0.0) : vec3(1.0, 0.0, 0.0);
    vec3 T = normalize(cross(up, N));
    vec3 B = cross(N, T);
    float rot = ao_hash12(cell) * 6.2831853;
    float occ = 0.0;
    for (int i = 0; i < AO_TAPS; i++) {
        // 16 tap：半球内按面积均匀分布（sqrt 半径 + 黄金角），带每像素旋转去带状
        float fi = float(i) + 0.5;
        float rr = sqrt(fi / float(AO_TAPS));                 // 0..1（半径比例）
        float a = fi * 2.39996323 + rot;
        vec2 disc = vec2(cos(a), sin(a)) * rr;
        float z = sqrt(max(1.0 - dot(disc, disc), 0.0));
        vec3 dir = T * disc.x + B * disc.y + N * z;           // 法线朝向半球单位方向
        vec3 S = P + dir * (AO_RADIUS * rr);                  // 采样点（半球内半径 AO_RADIUS）
        // 采样点投影回屏幕：若该像素的真实几何比采样点更靠近相机 → 采样点被遮挡
        // （「采样点穿进几何体内」判据，背景墙在轮廓后方不会被误判成遮蔽 → 无轮廓黑边）
        vec4 clip = uViewProj * vec4(S, 1.0);
        if (clip.w <= 1e-4) { continue; }
        vec2 suv = clip.xy / clip.w * 0.5 + 0.5;
        if (suv.x < 0.0 || suv.x > 1.0 || suv.y < 0.0 || suv.y > 1.0) { continue; }
        float ds = texture(uDepth, suv).r;
        if (ds >= 1.0) { continue; }
        vec3 Q = ao_world_pos(suv, ds);
        if (length(Q - uCamPos) < length(S - uCamPos) - AO_BIAS) {
            float t = clamp(length(Q - P) / AO_RADIUS, 0.0, 1.0);
            occ += 1.0 - t * t * (3.0 - 2.0 * t);
        }
    }
    float ao = clamp(1.0 - occ * AO_GAIN / float(AO_TAPS), 0.0, 1.0);
    frag_color = vec4(ao, ao, ao, 1.0);
}
"#;

/// 全分辨率合成：4 tap 双线性轻模糊 AO，线性空间 `color × mix(1, ao, strength)`。
const AO_COMP_FS_SRC: &str = r#"#version 330
uniform sampler2D uColor;   // 单元 0：resolve 后的主画面（sRGB 8 位）
uniform sampler2D uAO;      // 单元 6：半分辨率 AO raw（R=AO）
uniform vec3 uRes;          // 全分辨率 (w, h)
uniform float uStrength;    // render.ao.strength（0..1）
out vec4 frag_color;
void main() {
    vec2 uv = gl_FragCoord.xy / uRes.xy;
    vec3 c = texture(uColor, uv).rgb;
    // 9 tap（3x3，步长 1.5 全分辨率像素 = 0.75 AO 纹素）压半分辨率逐像素旋转噪声
    float a = 0.0;
    for (int yy = -1; yy <= 1; ++yy) {
        for (int xx = -1; xx <= 1; ++xx) {
            a += texture(uAO, uv + vec2(float(xx), float(yy)) * (1.5 / uRes.xy)).r;
        }
    }
    a /= 9.0;
    float k = mix(1.0, clamp(a, 0.0, 1.0), clamp(uStrength, 0.0, 1.0));
    vec3 lin = pow(max(c, vec3(0.0)), vec3(2.2)) * k;
    frag_color = vec4(pow(lin, vec3(1.0 / 2.2)), 1.0);
}
"#;

const VS_SRC: &str = r#"#version 330
layout(location = 0) in vec3 a_pos;
layout(location = 1) in vec3 a_normal;
layout(location = 2) in vec2 a_uv;
layout(location = 3) in vec3 a_albedo;
layout(location = 4) in vec4 a_weights;
layout(location = 5) in vec4 a_joints;

uniform mat4 u_model;
uniform mat4 u_viewproj;
// GPU 蒙皮（u_skinned==0 时保持原样；>0 时用 u_bones[] 按 4 权重线性混合）。
uniform int u_skinned;
uniform mat4 u_bones[64];

out vec3 v_world;
out vec3 v_normal;
out vec2 v_uv;
out vec3 v_albedo;

void main() {
    vec4 lp = vec4(a_pos, 1.0);
    vec3 ln = a_normal;
    if (u_skinned == 1) {
        float ws = a_weights.x + a_weights.y + a_weights.z + a_weights.w;
        if (ws > 1e-6) {
            int j0 = int(clamp(a_joints.x + 0.5, 0.0, 63.0));
            int j1 = int(clamp(a_joints.y + 0.5, 0.0, 63.0));
            int j2 = int(clamp(a_joints.z + 0.5, 0.0, 63.0));
            int j3 = int(clamp(a_joints.w + 0.5, 0.0, 63.0));
            mat4 bm = u_bones[j0] * a_weights.x
                    + u_bones[j1] * a_weights.y
                    + u_bones[j2] * a_weights.z
                    + u_bones[j3] * a_weights.w;
            bm = bm * (1.0 / ws);
            lp = bm * lp;
            ln = mat3(bm) * ln;
        }
    }
    vec4 w = u_model * lp;
    v_world = w.xyz;
    v_normal = mat3(u_model) * ln;
    v_uv = a_uv;
    v_albedo = a_albedo;
    gl_Position = u_viewproj * w;
}
"#;

const FS_SRC: &str = r#"#version 330
in vec3 v_world;
in vec3 v_normal;
in vec2 v_uv;
in vec3 v_albedo;

out vec4 frag_color;

uniform vec3 u_cam_pos;
uniform vec3 u_ambient;
uniform vec3 u_mat_albedo;
uniform float u_mat_roughness;
uniform float u_mat_metallic;
uniform vec3 u_mat_emissive;

// 逐绘制命令不透明度（LOD 交叉溶解）；不透明命令恒 1.0。
uniform float u_alpha;
uniform float u_linear_debug;
uniform int u_light_count;
uniform int u_dir_count;
uniform int u_point_count;
uniform int u_spot_count;
uniform int u_shadow_count;
uniform mat4 u_shadow_mat[8];
uniform mat4 u_point_mat[6];

uniform sampler2DShadow u_shadow_dir;
uniform sampler2DShadow u_shadow_spot;
uniform samplerCubeShadow u_shadow_point;

// albedo 贴图（单元 5）与环境 IBL 立方体贴图（单元 4）。
uniform sampler2D u_albedo;
uniform int u_has_albedo;
uniform samplerCube u_env;
uniform float u_env_strength;
uniform float u_env_max_lod;

// 水面 / 焦散（焦散只加到 caustic_receivers 的漫反射上）。
uniform float u_water_enabled;
uniform float u_water_plane_y;
uniform float u_water_time;
uniform float u_water_caustic;
uniform int u_caustic_receiver;
uniform vec3 u_sun_dir;
uniform int u_dir_shadow_slot;
// 程序化表面（render.surface）：0 无 / 1 木纹 / 2 墙面 / 3 布绒（能力位关时引擎传 0）。
uniform int u_surface_kind;

struct Light {
    vec4 pos_range;
    vec4 dir_cone;
    vec4 color_intensity;
    vec4 params;   // x kind, y shadow slot, z cosInner, w castShadow
};
layout(std140) uniform Lights {
    Light L[32];
};

// GGX 法线分布 + Smith 可见项 + Schlick 菲涅尔（Unity/URP 同族公式）
float distribution_ggx(vec3 n, vec3 h, float rough) {
    float a = rough * rough;
    float a2 = a * a;
    float ndh = max(dot(n, h), 0.0);
    float d = ndh * ndh * (a2 - 1.0) + 1.0;
    return a2 / max(3.14159265 * d * d, 1e-6);
}

float geometry_schlick(vec3 n, vec3 v, vec3 l, float rough) {
    float k = (rough + 1.0) * (rough + 1.0) / 8.0;
    float ndv = max(dot(n, v), 0.0);
    float ndl = max(dot(n, l), 0.0);
    return (ndv / (ndv * (1.0 - k) + k)) * (ndl / (ndl * (1.0 - k) + k));
}

vec3 fresnel_schlick(vec3 f0, float ct) {
    return f0 + (vec3(1.0) - f0) * pow(clamp(1.0 - ct, 0.0, 1.0), 5.0);
}

// 方向光阴影：3x3 PCF（硬件比较采样）
// 掠射角 slope-scaled bias：水平大平面在 ndl 很小时，固定 bias 会产生
// 块状/条纹自遮蔽。按 tan(theta)（theta=光与法线夹角）放大 bias，
// 并由 u_shadow_slope_scale 提供编辑器可调倍率（默认 1.0）。
uniform float u_shadow_slope_scale;
float shadow_dir(vec3 world, float ndl, int slot) {
    vec4 lp = u_shadow_mat[slot] * vec4(world, 1.0);
    if (lp.w <= 0.0) { return 1.0; }
    vec3 p = lp.xyz / lp.w * 0.5 + 0.5;
    if (p.x < 0.0 || p.x > 1.0 || p.y < 0.0 || p.y > 1.0 || p.z > 1.0) {
        return 1.0;
    }
    float bias = mix(0.0022, 0.0004, ndl);
    float slope = clamp(1.0 + tan(acos(clamp(ndl, 0.02, 1.0))), 1.0, 8.0);
    float sb = bias * slope * u_shadow_slope_scale;
    float sum = 0.0;
    vec2 texel = vec2(1.0 / 2048.0);
    for (int y = -1; y <= 1; ++y) {
        for (int x = -1; x <= 1; ++x) {
            sum += texture(u_shadow_dir, vec3(p.xy + vec2(x, y) * texel, p.z - sb));
        }
    }
    return sum / 9.0;
}

float shadow_spot(vec3 world, float ndl, int slot) {
    vec4 lp = u_shadow_mat[slot] * vec4(world, 1.0);
    vec3 p = lp.xyz / lp.w * 0.5 + 0.5;
    if (p.x < 0.0 || p.x > 1.0 || p.y < 0.0 || p.y > 1.0 || p.z > 1.0) {
        return 1.0;
    }
    float bias = mix(0.0016, 0.0003, ndl);
    return texture(u_shadow_spot, vec3(p.xy, p.z - bias));
}

// 点光：按 (frag - light) 的主轴选立方体面，用该面矩阵求参考深度
float shadow_point(vec3 world, vec3 light_pos, float ndl, int slot) {
    vec3 d = world - light_pos;
    vec3 a = abs(d);
    int face;
    if (a.x >= a.y && a.x >= a.z) { face = d.x >= 0.0 ? 0 : 1; }
    else if (a.y >= a.z) { face = d.y >= 0.0 ? 2 : 3; }
    else { face = d.z >= 0.0 ? 4 : 5; }
    vec4 lp = u_point_mat[face] * vec4(world, 1.0);
    float ref = lp.z / max(lp.w, 1e-5) * 0.5 + 0.5;
    float bias = mix(0.0045, 0.0012, ndl);
    return texture(u_shadow_point, vec4(d, ref - bias));
}

// 程序化焦散：两层流动脊线（亮网络），只依赖世界 XZ 与时间（同 t 逐像素可复现）。
float caustic_pattern(vec2 p, float t) {
    vec2 q = p * 0.55;
    float a = 1.0 - abs(sin(q.x * 1.35 + t * 0.9) * sin(q.y * 1.10 - t * 0.7));
    float b = 1.0 - abs(sin((q.x + q.y) * 1.75 - t * 1.2) * sin((q.x - q.y) * 1.55 + t * 0.5));
    float c1 = pow(clamp(a, 0.0, 1.0), 6.0);
    float c2 = pow(clamp(b, 0.0, 1.0), 6.0);
    return clamp(c1 * 0.75 + c2 * 0.55, 0.0, 1.0);
}

// ── 程序化表面（render.surface）：世界空间三平面程序化花纹，乘到 albedo ──
float surf_hash(vec2 p) {
    p = fract(p * vec2(123.34, 345.45));
    p += dot(p, p + 34.345);
    return fract(p.x * p.y);
}
float surf_noise(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    vec2 u = f * f * (3.0 - 2.0 * f);
    return mix(mix(surf_hash(i), surf_hash(i + vec2(1.0, 0.0)), u.x),
               mix(surf_hash(i + vec2(0.0, 1.0)), surf_hash(i + vec2(1.0, 1.0)), u.x), u.y);
}
float surf_fbm(vec2 p) {
    float s = 0.0;
    float a = 0.5;
    for (int i = 0; i < 4; ++i) { s += a * surf_noise(p); p = p * 2.03 + vec2(17.1, 9.2); a *= 0.5; }
    return s;
}
// 木纹：扭曲年轮环带（0..1 明暗）+ 纵向纤维条纹 → 约 0.72..1.16 倍
float surf_wood(vec2 p) {
    float warp = surf_fbm(p * vec2(0.9, 0.55)) * 1.6;
    float rings = 0.5 + 0.5 * sin((p.x * 0.55 + p.y * 1.1 + warp) * 7.0);
    rings = smoothstep(0.12, 0.88, rings);
    float fiber = surf_noise(vec2(p.x * 0.35 + p.y * 0.1, p.y * 9.0));
    return mix(0.72, 1.16, rings * (0.72 + 0.28 * fiber));
}
// 墙面（灰泥）：低频斑驳 + 中频麻点 → 约 0.70..1.16 倍
float surf_plaster(vec2 p) {
    float m = surf_fbm(p * 0.85);
    float pit = surf_noise(p * 7.0);
    return clamp(0.78 + 0.34 * m + 0.10 * (pit - 0.5), 0.70, 1.16);
}
// 布绒：经纬编织凸点 + 绒面低频起伏 → 约 0.72..1.14 倍
float surf_cloth(vec2 p) {
    float wx = 0.5 + 0.5 * sin(p.x * 38.0);
    float wy = 0.5 + 0.5 * sin(p.y * 38.0);
    float pile = surf_fbm(p * 3.2);
    return clamp(0.78 + 0.20 * (wx * wy) + 0.22 * (pile - 0.5), 0.72, 1.14);
}
float surf_eval(vec2 p, int kind) {
    if (kind == 1) { return surf_wood(p); }
    if (kind == 2) { return surf_plaster(p); }
    return surf_cloth(p);
}
// 三平面混合：按法线主轴权重在 YZ/XZ/XY 三个平面投影上采样（不依赖 UV）。
float surface_mod(vec3 world, vec3 n, int kind) {
    vec3 w = pow(abs(n), vec3(4.0));
    w /= max(w.x + w.y + w.z, 1e-4);
    return surf_eval(world.zy, kind) * w.x + surf_eval(world.xz, kind) * w.y + surf_eval(world.xy, kind) * w.z;
}

void main() {
    vec3 n = normalize(v_normal);
    if (u_linear_debug > 0.5) {
        // 线性调试：与 CPU 顶点着色基线严格同式（albedo*(amb + (1-amb)*NdotL)）。
        float ndl = 0.0;
        for (int i = 0; i < u_light_count && i < 32; ++i) {
            if (int(L[i].params.x) != 0) { continue; }
            ndl += max(dot(n, normalize(-L[i].dir_cone.xyz)), 0.0);
        }
        ndl = clamp(ndl, 0.0, 1.0);
        frag_color = vec4(u_mat_albedo * max(v_albedo, vec3(1e-4)) * (u_ambient + (1.0 - u_ambient) * ndl), u_alpha);
        return;
    }
    vec3 v = normalize(u_cam_pos - v_world);
    // 贴图 albedo（sRGB 已由硬件转线性）；无贴图走材质色。顶点色当前恒为白，保留乘法兼容。
    vec3 albedo = (u_has_albedo != 0) ? texture(u_albedo, v_uv).rgb : u_mat_albedo;
    albedo *= max(v_albedo, vec3(1e-4));
    // 程序化表面调制（木纹/墙面/布绒）：只改漫反射 albedo，不碰精度；线性调试路径不经过这里。
    if (u_surface_kind > 0) {
        albedo *= surface_mod(v_world, n, u_surface_kind);
    }
    float rough = clamp(u_mat_roughness, 0.03, 1.0);
    vec3 f0 = mix(vec3(0.04), albedo, u_mat_metallic);
    vec3 diffuse_color = albedo * (1.0 - u_mat_metallic);

    vec3 lit = vec3(0.0);
    for (int i = 0; i < u_light_count && i < 32; ++i) {
        Light lt = L[i];
        int kind = int(lt.params.x);
        if (kind == 3) { continue; }
        vec3 l;
        float atten = 1.0;
        if (kind == 0) {
            l = normalize(-lt.dir_cone.xyz);
        } else {
            vec3 to_light = lt.pos_range.xyz - v_world;
            float dist = length(to_light);
            l = to_light / max(dist, 1e-4);
            float range = max(lt.pos_range.w, 1e-4);
            float x = dist / range;
            // URP 口径：1/(1+25 x^2) * saturate(1 - x^4)^2
            float win = clamp(1.0 - x * x * x * x, 0.0, 1.0);
            atten = (1.0 / (1.0 + 25.0 * x * x)) * win * win;
            if (kind == 2) {
                float cos_angle = dot(-l, normalize(lt.dir_cone.xyz));
                float cos_out = lt.dir_cone.w;
                float cos_in = lt.params.z;
                atten *= smoothstep(cos_out, cos_in, cos_angle);
            }
            if (atten <= 0.0001) { continue; }
        }
        float ndl = max(dot(n, l), 0.0);
        if (ndl <= 0.0) { continue; }
        float shadow = 1.0;
        int slot = int(lt.params.y);
        if (lt.params.w > 0.5 && slot >= 0) {
            if (kind == 0) { shadow = shadow_dir(v_world, ndl, slot); }
            else if (kind == 2) { shadow = shadow_spot(v_world, ndl, slot); }
            else { shadow = shadow_point(v_world, lt.pos_range.xyz, ndl, slot); }
        }
        vec3 radiance = lt.color_intensity.rgb * lt.color_intensity.w * atten * shadow;
        vec3 h = normalize(l + v);
        float ndf = distribution_ggx(n, h, rough);
        float g = geometry_schlick(n, v, l, rough);
        vec3 fr = fresnel_schlick(f0, max(dot(h, v), 0.0));
        vec3 spec = (ndf * g * fr) / max(4.0 * max(dot(n, v), 0.0) * ndl, 1e-4);
        lit += (diffuse_color / 3.14159265 + spec) * radiance * ndl * 3.14159265;
    }

    vec3 ambient = u_ambient * diffuse_color * (0.55 + 0.45 * n.y);
    vec3 color = ambient + lit + u_mat_emissive;

    // ── 环境 IBL 近似 ──
    if (u_env_strength > 0.0) {
        float NoV = max(dot(n, v), 0.0);
        // 镜面：roughness 选 mip，Fresnel-Schlick。
        vec3 R = reflect(-v, n);
        float lod = clamp(rough * u_env_max_lod, 0.0, u_env_max_lod);
        vec3 env_spec = textureLod(u_env, R, lod).rgb;
        vec3 Fenv = f0 + (vec3(1.0) - f0) * pow(clamp(1.0 - NoV, 0.0, 1.0), 5.0);
        color += env_spec * Fenv * u_env_strength;
        // 漫反射半球：最低 mip 当 irradiance，乘漫反射色（弱一点）。
        vec3 irradiance = textureLod(u_env, n, u_env_max_lod).rgb;
        color += irradiance * diffuse_color * u_env_strength * 0.35;
    }

    // ── 水下焦散：只加到接收者的漫反射，乘方向光阴影可见度 × 水深 × 强度 ──
    if (u_caustic_receiver != 0 && u_water_enabled > 0.5 && u_water_caustic > 0.0) {
        float water_depth = u_water_plane_y - v_world.y;
        if (water_depth > 0.0) {
            float depth_clamped = clamp(water_depth, 0.0, 4.0);
            float sun_ndl = max(dot(n, normalize(u_sun_dir)), 0.0);
            float shadow_vis = 1.0;
            if (u_dir_shadow_slot >= 0) {
                shadow_vis = shadow_dir(v_world, sun_ndl, u_dir_shadow_slot);
            }
            float pattern = caustic_pattern(v_world.xz, u_water_time);
            color += pattern * shadow_vis * depth_clamped * u_water_caustic * 2.6;
        }
    }

    // 简单的 Reinhard 压缩，避免强光过曝成纯白块
    color = color / (color + vec3(1.0));
    color = pow(color, vec3(1.0 / 2.2));
    frag_color = vec4(color, u_alpha);
}
"#;

const SHADOW_VS_SRC: &str = r#"#version 330
layout(location = 0) in vec3 a_pos;
layout(location = 4) in vec4 a_weights;
layout(location = 5) in vec4 a_joints;
uniform mat4 u_model;
uniform mat4 u_viewproj;
uniform int u_skinned;
uniform mat4 u_bones[64];
void main() {
    vec4 lp = vec4(a_pos, 1.0);
    if (u_skinned == 1) {
        float ws = a_weights.x + a_weights.y + a_weights.z + a_weights.w;
        if (ws > 1e-6) {
            int j0 = int(clamp(a_joints.x + 0.5, 0.0, 63.0));
            int j1 = int(clamp(a_joints.y + 0.5, 0.0, 63.0));
            int j2 = int(clamp(a_joints.z + 0.5, 0.0, 63.0));
            int j3 = int(clamp(a_joints.w + 0.5, 0.0, 63.0));
            mat4 bm = u_bones[j0] * a_weights.x
                    + u_bones[j1] * a_weights.y
                    + u_bones[j2] * a_weights.z
                    + u_bones[j3] * a_weights.w;
            bm = bm * (1.0 / ws);
            lp = bm * lp;
        }
    }
    gl_Position = u_viewproj * u_model * lp;
}
"#;

const SHADOW_FS_SRC: &str = r#"#version 330
void main() { }
"#;

const WATER_VS_SRC: &str = r#"#version 330
layout(location = 0) in vec3 a_pos;
layout(location = 1) in vec3 a_normal;
layout(location = 2) in vec2 a_uv;

uniform mat4 u_model;
uniform mat4 u_viewproj;

out vec3 v_world;
out vec3 v_normal;
out vec2 v_uv;

void main() {
    vec4 w = u_model * vec4(a_pos, 1.0);
    v_world = w.xyz;
    v_normal = mat3(u_model) * a_normal;
    v_uv = a_uv;
    gl_Position = u_viewproj * w;
}
"#;

const WATER_FS_SRC: &str = r#"#version 330
in vec3 v_world;
in vec3 v_normal;
in vec2 v_uv;

out vec4 frag_color;

uniform vec3 u_cam_pos;
uniform float u_time;
uniform float u_plane_y;
uniform vec3 u_color;
uniform float u_absorption;
uniform float u_wave_strength;
uniform float u_wave_speed;
uniform float u_wave_scale;
uniform float u_reflect;
uniform mat4 u_reflect_vp;
uniform mat4 u_inv_vp;
uniform vec2 u_resolution;
uniform vec3 u_sun_dir;
uniform vec3 u_sun_color;
uniform float u_sun_intensity;

uniform sampler2D u_reflect_tex;
uniform sampler2D u_opaque_color;
uniform sampler2D u_opaque_depth;

// 两层方向/速度不同的正弦波（只依赖时间，同 t 逐像素可复现）。
float wave_height(vec2 p, float t) {
    float s = u_wave_scale;
    float h = 0.0;
    h += sin(dot(p, vec2(0.83, 0.55)) * s * 1.15 + t * 1.35) * 0.50;
    h += sin(dot(p, vec2(-0.47, 0.88)) * s * 1.90 + t * 0.90) * 0.30;
    h += sin(dot(p, vec2(0.95, -0.31)) * s * 2.70 - t * 1.70) * 0.18;
    return h;
}

vec3 wave_normal(vec2 p, float t) {
    float e = 0.18 / max(u_wave_scale, 0.2);
    float hx = wave_height(p + vec2(e, 0.0), t) - wave_height(p - vec2(e, 0.0), t);
    float hz = wave_height(p + vec2(0.0, e), t) - wave_height(p - vec2(0.0, e), t);
    float k = u_wave_strength * 0.35;
    return normalize(vec3(-hx / (2.0 * e) * k, 1.0, -hz / (2.0 * e) * k));
}

// 由屏幕 UV + 深度反投影世界坐标，再取到相机的射线距离（吸收路径长度）。
float ray_distance(vec2 uv, float depth) {
    vec4 ndc = vec4(uv * 2.0 - 1.0, depth * 2.0 - 1.0, 1.0);
    vec4 w = u_inv_vp * ndc;
    w /= w.w;
    return length(w.xyz - u_cam_pos);
}

void main() {
    vec2 screen_uv = gl_FragCoord.xy / u_resolution;
    float t = u_time * u_wave_speed;
    vec3 n = wave_normal(v_world.xz, t);
    vec3 v = normalize(u_cam_pos - v_world);
    float ndv = max(dot(n, v), 0.0);

    // ── 折射/吸收：波纹法线对背景采样做屏幕空间偏移；不透明深度 - 水面深度 = 路径长度 ──
    vec2 refr_uv = clamp(screen_uv + n.xz * 0.05, vec2(0.001), vec2(0.999));
    float opaque_depth = texture(u_opaque_depth, refr_uv).r;
    float surface_dist = length(v_world - u_cam_pos);
    float opaque_dist = ray_distance(refr_uv, opaque_depth);
    float water_depth = max(opaque_dist - surface_dist, 0.0);
    if (opaque_depth > 0.99999) {
        water_depth = 20.0; // 天空/无物体：按深水处理
    }

    vec3 opaque_lin = pow(texture(u_opaque_color, refr_uv).rgb, vec3(2.2));
    float transmittance = exp(-u_absorption * water_depth);
    // Beer-Lambert 吸收 + 水色散射（不是简单 alpha 混合）。
    vec3 refracted = opaque_lin * transmittance + u_color * (1.0 - transmittance);
    vec3 col = refracted;

    // ── 平面反射：反射裁剪空间投影纹理坐标（非屏幕 UV），波纹法线轻微扰动 ──
    if (u_reflect > 0.001) {
        vec4 rc = u_reflect_vp * vec4(v_world, 1.0);
        if (rc.w > 0.0) {
            vec2 ruv = rc.xy / rc.w * 0.5 + 0.5;
            ruv += n.xz * 0.025;
            if (ruv.x >= 0.0 && ruv.x <= 1.0 && ruv.y >= 0.0 && ruv.y <= 1.0) {
                vec3 refl_lin = pow(texture(u_reflect_tex, ruv).rgb, vec3(2.2));
                float fresnel = 0.02 + 0.98 * pow(clamp(1.0 - ndv, 0.0, 1.0), 5.0);
                col = mix(col, refl_lin, clamp(fresnel * u_reflect, 0.0, 1.0));
            }
        }
    }

    // ── GGX 太阳高光（随波纹法线抖动出碎金） ──
    vec3 l = normalize(u_sun_dir);
    vec3 h = normalize(l + v);
    float rough = 0.08;
    float a = rough * rough;
    float a2 = a * a;
    float ndh = max(dot(n, h), 0.0);
    float d = ndh * ndh * (a2 - 1.0) + 1.0;
    float D = a2 / max(3.14159265 * d * d, 1e-6);
    float k = (rough + 1.0) * (rough + 1.0) / 8.0;
    float gv = ndv / (ndv * (1.0 - k) + k);
    float ndl = max(dot(n, l), 0.0);
    float gl = ndl / (ndl * (1.0 - k) + k);
    float f0 = 0.02;
    float F = f0 + (1.0 - f0) * pow(clamp(1.0 - max(dot(h, v), 0.0), 0.0, 1.0), 5.0);
    float spec = (D * gv * gl * F) / max(4.0 * ndv * ndl, 1e-4);
    col += spec * u_sun_color * u_sun_intensity * ndl;

    col = col / (col + vec3(1.0));
    col = pow(col, vec3(1.0 / 2.2));
    frag_color = vec4(col, 1.0);
}
"#;















#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invert_mat4_inverts_projection_view_and_roundtrips_world_points() {
        // AO 世界空间重建依赖 `inv_vp = invert(view_proj)` 与 `uViewProj`（半球采样点投影回屏幕）
        // 严格互逆：这里用真实透视机位数值校验。
        let proj = Mat4::perspective(55f32.to_radians(), 984.0 / 582.0, 0.1, 200.0);
        let view = Mat4::look_at(
            becf_core::math::Vec3::new(3.2, 3.0, -5.0),
            becf_core::math::Vec3::new(2.556_765_8, 2.860_827, -4.247_085_6),
            becf_core::math::Vec3::new(0.0, 1.0, 0.0),
        );
        let vp = proj.mul(&view);
        let inv = invert_mat4(&vp);
        let id = vp.mul(&inv);
        for c in 0..4 {
            for r in 0..4 {
                let want = if c == r { 1.0 } else { 0.0 };
                assert!(
                    (id.m[c][r] - want).abs() < 2e-4,
                    "view_proj × inv_vp 应为单位阵：m[{c}][{r}] = {}",
                    id.m[c][r]
                );
            }
        }
        // world → clip(ndc) → inv_vp → world 往返
        for w in [
            becf_core::math::Vec3::new(-3.6, 2.0, 3.2),
            becf_core::math::Vec3::new(0.0, 0.0, 0.0),
            becf_core::math::Vec3::new(0.2, -0.6, -1.2),
        ] {
            let ndc = vp.transform_point(w);
            let back = inv.transform_point(ndc);
            assert!(
                (back.x - w.x).abs() < 1e-3
                    && (back.y - w.y).abs() < 1e-3
                    && (back.z - w.z).abs() < 1e-3,
                "重建应还原世界点：{w:?} → {ndc:?} → {back:?}"
            );
        }
    }

    #[test]
    fn face_normal_is_unit() {
        let n = face_normal([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]);
        assert!((n[2] - 1.0).abs() < 1e-6, "法线应朝 +Z，实际 {n:?}");
    }

    #[test]
    fn shadow_quality_tiers_grow() {
        assert_eq!(ShadowQuality::Off.dir_res(), 0);
        assert!(ShadowQuality::Low.dir_res() < ShadowQuality::Mid.dir_res());
        assert!(ShadowQuality::Mid.dir_res() < ShadowQuality::High.dir_res());
        assert_eq!(ShadowQuality::parse("MID"), Some(ShadowQuality::Mid));
        assert_eq!(ShadowQuality::parse("坏值"), None);
    }

    #[test]
    fn mesh_from_tris_has_indices_and_normals() {
        let m = GpuMesh::from_tris(&[
            [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            [[0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]],
        ]);
        assert_eq!(m.tri_count(), 2);
        assert_eq!(m.positions.len(), 6);
        assert_eq!(m.normals.len(), 6);
        assert!(m.normals.iter().all(|n| (n[0] * n[0] + n[1] * n[1] + n[2] * n[2] - 1.0).abs() < 1e-5));
    }

    #[test]
    fn gpu_light_defaults_are_sane() {
        let l = GpuLight::default();
        assert_eq!(l.kind, 0);
        assert!((l.dir[1] + 1.0).abs() < 1e-6, "默认方向光朝下");
        assert!(!l.cast_shadow);
    }

    #[test]
    fn water_defaults_and_param_parse() {
        let c = WaterConfig::default();
        assert!(!c.enabled);
        assert_eq!(c.plane_y, 0.0);
        assert!((c.half_x - 30.0).abs() < 1e-6);
        assert!((c.half_z - 30.0).abs() < 1e-6);
        assert!((c.absorption - 0.45).abs() < 1e-6);
        assert!((c.wave_strength - 1.0).abs() < 1e-6);
        assert!((c.reflect - 1.0).abs() < 1e-6);
        assert!((c.caustic - 1.0).abs() < 1e-6);
        assert_eq!(c.time, 0.0);

        let mut c = WaterConfig::default();
        assert!(parse_water_param(&mut c, "enabled", "1"));
        assert!(c.enabled);
        assert!(parse_water_param(&mut c, "plane_y", "-0.5"));
        assert!((c.plane_y + 0.5).abs() < 1e-6);
        assert!(parse_water_param(&mut c, "caustic", "0"));
        assert_eq!(c.caustic, 0.0);
        assert!(parse_water_param(&mut c, "reflect", "2"));
        assert_eq!(c.reflect, 1.0, "reflect 应夹到 1");
        assert!(parse_water_param(&mut c, "absorption", "0.25"));
        assert!((c.absorption - 0.25).abs() < 1e-6);
        assert!(parse_water_param(&mut c, "color", "0.1,0.2,0.3"));
        assert!((c.color[1] - 0.2).abs() < 1e-6);
        assert!(parse_water_param(&mut c, "color", "0x112233"));
        assert!((c.color[0] - 0x11 as f32 / 255.0).abs() < 1e-6);
        assert!(!parse_water_param(&mut c, "bogus_key", "x"));
        assert!(!parse_water_param(&mut c, "plane_y", "not_a_number"));
    }

    #[test]
    fn caustic_zero_strength_outputs_zero() {
        // 强度 0：无论阴影/水深如何都必须严格为 0。
        assert_eq!(caustic_amount(1.0, 2.0, 0.0), 0.0);
        assert_eq!(caustic_amount(0.0, 2.0, 1.0), 0.0);
        assert_eq!(caustic_amount(1.0, 0.0, 1.0), 0.0);
        // 正常路径：可见度 × 水深 × 强度。
        assert!((caustic_amount(1.0, 2.0, 1.0) - 2.0).abs() < 1e-6);
        // 水深夹到 4。
        assert!((caustic_amount(1.0, 9.0, 1.0) - 4.0).abs() < 1e-6);
        // 阴影可见度夹到 0..1。
        assert!((caustic_amount(2.0, 1.0, 1.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn wave_height_is_deterministic_and_time_varying() {
        let a = water_wave_height(1.3, -2.1, 0.5, 1.0, 1.0);
        let b = water_wave_height(1.3, -2.1, 0.5, 1.0, 1.0);
        assert_eq!(a, b, "同一 t 必须逐位一致");
        let c = water_wave_height(1.3, -2.1, 0.5001, 1.0, 1.0);
        assert_ne!(a, c, "时间推进后波高应变化");
    }
}

