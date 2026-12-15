//! Android GLES3 立即模式三角形流的 shader 化提交（路线 A）。
//!
//! 背景：`gl_fixed.rs` 的 CPU 端已经把关卡 mesh 做了近平面裁剪、透视除并投影到
//! 屏幕像素坐标（`tri_flat3`/`tri_uv`），顶点布局为 `position(3f) + color(4ub)
//! + uv(2f)`。桌面 GL3.3 用固定管线客户端数组 + `glOrtho` 提交；GLES3 移除了
//! 全部固定管线入口，因此这里用一个最小 shader（MVP uniform + VAO/VBO）复刻
//! 同一套提交，**不改变几何来源**：传入的仍是关卡真实顶点，不做任何硬编码三角形。
//!
//! 仅在 `target_os = "android"` 编译；PC 路径完全不引用本模块。

use std::ffi::c_void;

use becf_platform::android_log;

// ---- GLES3 常量（与 gl_fixed 中桌面常量同值，独立声明避免跨模块私有项）----
const GL_FALSE: u32 = 0;
const GL_TRUE: u32 = 1;
const GL_TRIANGLES: u32 = 0x0004;
const GL_TRIANGLE_STRIP: u32 = 0x0005;
const GL_FLOAT: u32 = 0x1406;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_ARRAY_BUFFER: u32 = 0x8892;
const GL_DYNAMIC_DRAW: u32 = 0x88E8;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE0: u32 = 0x84C0;
const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;
const GL_INFO_LOG_LENGTH: u32 = 0x8B84;

#[link(name = "GLESv2")]
extern "C" {
    fn glCreateShader(ty: u32) -> u32;
    fn glShaderSource(sh: u32, count: i32, src: *const *const u8, len: *const i32);
    fn glCompileShader(sh: u32);
    fn glGetShaderiv(sh: u32, pname: u32, params: *mut i32);
    fn glGetShaderInfoLog(sh: u32, bufsize: i32, length: *mut i32, info: *mut u8);
    fn glDeleteShader(sh: u32);
    fn glCreateProgram() -> u32;
    fn glAttachShader(prog: u32, sh: u32);
    fn glLinkProgram(prog: u32);
    fn glGetProgramiv(prog: u32, pname: u32, params: *mut i32);
    fn glGetProgramInfoLog(prog: u32, bufsize: i32, length: *mut i32, info: *mut u8);
    fn glDeleteProgram(prog: u32);
    fn glGetAttribLocation(prog: u32, name: *const u8) -> i32;
    fn glGetUniformLocation(prog: u32, name: *const u8) -> i32;
    // minSdk26 的 NDK libGLESv2 桩只导出 OES 扩展名（ES3 核心名不进导入库）；
    // ES3 上下文下 OES_vertex_array_object 语义与核心 VAO 完全一致。
    fn glGenVertexArraysOES(n: i32, arrays: *mut u32);
    fn glBindVertexArrayOES(array: u32);
    fn glGenBuffers(n: i32, buffers: *mut u32);
    fn glBindBuffer(target: u32, buffer: u32);
    fn glBufferData(target: u32, size: isize, data: *const c_void, usage: u32);
    fn glEnableVertexAttribArray(index: u32);
    fn glDisableVertexAttribArray(index: u32);
    fn glVertexAttribPointer(
        index: u32,
        size: i32,
        ty: u32,
        normalized: u8,
        stride: i32,
        ptr: *const c_void,
    );
    fn glUseProgram(prog: u32);
    fn glUniformMatrix4fv(loc: i32, count: i32, transpose: u8, value: *const f32);
    fn glUniform1i(loc: i32, v: i32);
    fn glUniform4f(loc: i32, x: f32, y: f32, z: f32, w: f32);
    fn glActiveTexture(texture: u32);
    fn glBindTexture(target: u32, texture: u32);
    fn glDrawArrays(mode: u32, first: i32, count: i32);
}

const VS_SRC: &str = r#"#version 300 es
precision highp float;
precision highp int;
in vec3 a_position;
in vec4 a_color;
in vec2 a_uv;
uniform mat4 u_mvp;
out vec4 v_color;
out vec2 v_uv;
void main() {
    v_color = a_color;
    v_uv = a_uv;
    gl_Position = u_mvp * vec4(a_position, 1.0);
}
"#;

const FS_SRC: &str = r#"#version 300 es
precision highp float;
precision highp sampler2D;
in vec4 v_color;
in vec2 v_uv;
uniform sampler2D u_tex;
uniform int u_use_tex;
uniform vec4 u_tint;
out vec4 frag_color;
void main() {
    // 顶点色已在 CPU 端烘焙为漫反射（含 Gouraud 光照）。GLES3 移除了固定管线
    // 光照/环境项，而背光面或贴图上传失败的像素会接近纯黑；这里补一个最小环境
    // 光：只对暗部做平滑抬升（shadow lift），亮部保持原值，不新增几何、不改色相。
    // 系数与父方案 mix(0.35,1.0,Lambert) 同量级：暗部反照率额外保留约 35%，
    // 并叠加约 0.10 的环境底，使纯黑表面也能越过非黑阈值；高光区不受影响。
    vec3 albedo = v_color.rgb * u_tint.rgb;
    if (u_use_tex == 1) {
        albedo *= texture(u_tex, v_uv).rgb;
    }
    float lum = dot(albedo, vec3(0.299, 0.587, 0.114));
    float dark = 1.0 - smoothstep(0.08, 0.45, lum);
    vec3 ambient = albedo * 0.35 * dark + vec3(0.10) * dark;
    vec3 lit = clamp(albedo + ambient, 0.0, 1.0);
    frag_color = vec4(lit, v_color.a * u_tint.a);
}
"#;

/// 一次帧内复用的 GLES3 立即模式提交器（一个 program + 一个 VAO + 三个 VBO）。
pub struct AndroidImmediate {
    program: u32,
    vao: u32,
    vbo_pos: u32,
    vbo_col: u32,
    vbo_uv: u32,
    loc_pos: i32,
    loc_col: i32,
    loc_uv: i32,
    loc_mvp: i32,
    loc_tex: i32,
    loc_use_tex: i32,
    loc_tint: i32,
    /// 当前帧正交 MVP（列主序），由 `set_ortho` 按逻辑像素尺寸写入。
    mvp: [f32; 16],
    /// 已提交 draw 次数（诊断用）。
    pub draws: u64,
    /// 已提交顶点数（诊断用）。
    pub verts: u64,
}

impl AndroidImmediate {
    /// 编译/链接 shader、建 VAO/VBO。必须在 EGL 上下文 current 的线程调用。
    pub fn new() -> Result<Self, String> {
        unsafe {
            let vs = compile_shader(GL_VERTEX_SHADER, VS_SRC)?;
            let fs = compile_shader(GL_FRAGMENT_SHADER, FS_SRC)?;
            let program = glCreateProgram();
            if program == 0 {
                return Err("glCreateProgram 返回 0".into());
            }
            glAttachShader(program, vs);
            glAttachShader(program, fs);
            glLinkProgram(program);

            let mut linked = 0i32;
            glGetProgramiv(program, GL_LINK_STATUS, &mut linked);
            if linked == 0 {
                let log = program_info_log(program);
                return Err(format!("shader 链接失败: {log}"));
            }
            glDeleteShader(vs);
            glDeleteShader(fs);

            let loc_pos = attrib(program, b"a_position\0");
            let loc_col = attrib(program, b"a_color\0");
            let loc_uv = attrib(program, b"a_uv\0");
            let loc_mvp = uniform(program, b"u_mvp\0");
            let loc_tex = uniform(program, b"u_tex\0");
            let loc_use_tex = uniform(program, b"u_use_tex\0");
            let loc_tint = uniform(program, b"u_tint\0");

            let mut vao = 0u32;
            glGenVertexArraysOES(1, &mut vao);
            if vao == 0 {
                return Err("glGenVertexArrays 返回 0".into());
            }
            let mut vbo_pos = 0u32;
            let mut vbo_col = 0u32;
            let mut vbo_uv = 0u32;
            glGenBuffers(1, &mut vbo_pos);
            glGenBuffers(1, &mut vbo_col);
            glGenBuffers(1, &mut vbo_uv);
            if vbo_pos == 0 || vbo_col == 0 || vbo_uv == 0 {
                return Err("glGenBuffers 失败".into());
            }

            // 初始 MVP：单位矩阵（首帧 begin 前若误 draw 也不会崩）。
            let mvp = [
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            ];

            android_log::info(&format!(
                "[gl-shader] GLES3 立即模式 program={program} vao={vao} \
                 loc(pos={loc_pos},col={loc_col},uv={loc_uv},mvp={loc_mvp},tex={loc_tex},use={loc_use_tex},tint={loc_tint})"
            ));

            Ok(Self {
                program,
                vao,
                vbo_pos,
                vbo_col,
                vbo_uv,
                loc_pos,
                loc_col,
                loc_uv,
                loc_mvp,
                loc_tex,
                loc_use_tex,
                loc_tint,
                mvp,
                draws: 0,
                verts: 0,
            })
        }
    }

    /// 复刻桌面 `glOrtho(0, w, h, 0, 8, -8)`（注意 near=8/far=-8 为反向，
    /// 与 `gl_fixed::begin` 完全一致，保证深度行为不变）。
    pub fn set_ortho(&mut self, w: f32, h: f32) {
        let (l, r, b, t, n, f) = (0.0f32, w, h, 0.0f32, 8.0f32, -8.0f32);
        let sx = 2.0 / (r - l);
        let sy = 2.0 / (t - b);
        let sz = -2.0 / (f - n);
        let tx = -(r + l) / (r - l);
        let ty = -(t + b) / (t - b);
        let tz = -(f + n) / (f - n);
        // 列主序：前 4 列依次写入。
        self.mvp = [
            sx, 0.0, 0.0, 0.0,
            0.0, sy, 0.0, 0.0,
            0.0, 0.0, sz, 0.0,
            tx, ty, tz, 1.0,
        ];
    }

    /// 提交一批顶点。
    ///
    /// * `pos`：每顶点 3 个 f32（屏幕像素 x/y + 深度 z）；
    /// * `col`：每顶点 4 个 u8（RGBA，normalized）；
    /// * `uv`：`Some` 时每顶点 2 个 f32 并采样 `tex`；`None` 时不启用 UV/纹理；
    /// * `mode`：`GL_TRIANGLES` 或 `GL_TRIANGLE_STRIP`；
    /// * `tex`：GL 纹理 id（0 表示无纹理）；
    /// * `tint`：额外乘色（HUD 用白色；世界批传 `[1,1,1,1]`）。
    pub fn draw(
        &mut self,
        pos: &[f32],
        col: &[u8],
        uv: Option<&[f32]>,
        count: i32,
        mode: u32,
        tex: u32,
        tint: [f32; 4],
    ) {
        if count <= 0 || pos.is_empty() || col.is_empty() {
            return;
        }
        unsafe {
            glBindVertexArrayOES(self.vao);

            // 位置（3f，不归一化）。
            glBindBuffer(GL_ARRAY_BUFFER, self.vbo_pos);
            glBufferData(
                GL_ARRAY_BUFFER,
                (pos.len() * std::mem::size_of::<f32>()) as isize,
                pos.as_ptr() as *const c_void,
                GL_DYNAMIC_DRAW,
            );
            if self.loc_pos >= 0 {
                glEnableVertexAttribArray(self.loc_pos as u32);
                glVertexAttribPointer(
                    self.loc_pos as u32,
                    3,
                    GL_FLOAT,
                    GL_FALSE as u8,
                    0,
                    std::ptr::null(),
                );
            }

            // 颜色（4ub，归一化到 0..1）。
            glBindBuffer(GL_ARRAY_BUFFER, self.vbo_col);
            glBufferData(
                GL_ARRAY_BUFFER,
                (col.len() * std::mem::size_of::<u8>()) as isize,
                col.as_ptr() as *const c_void,
                GL_DYNAMIC_DRAW,
            );
            if self.loc_col >= 0 {
                glEnableVertexAttribArray(self.loc_col as u32);
                glVertexAttribPointer(
                    self.loc_col as u32,
                    4,
                    GL_UNSIGNED_BYTE,
                    GL_TRUE as u8,
                    0,
                    std::ptr::null(),
                );
            }

            // UV（可选）。
            if let Some(uv) = uv {
                if !uv.is_empty() && self.loc_uv >= 0 {
                    glBindBuffer(GL_ARRAY_BUFFER, self.vbo_uv);
                    glBufferData(
                        GL_ARRAY_BUFFER,
                        (uv.len() * std::mem::size_of::<f32>()) as isize,
                        uv.as_ptr() as *const c_void,
                        GL_DYNAMIC_DRAW,
                    );
                    glEnableVertexAttribArray(self.loc_uv as u32);
                    glVertexAttribPointer(
                        self.loc_uv as u32,
                        2,
                        GL_FLOAT,
                        GL_FALSE as u8,
                        0,
                        std::ptr::null(),
                    );
                }
            } else if self.loc_uv >= 0 {
                glDisableVertexAttribArray(self.loc_uv as u32);
            }

            glUseProgram(self.program);
            if self.loc_mvp >= 0 {
                glUniformMatrix4fv(
                    self.loc_mvp,
                    1,
                    GL_FALSE as u8,
                    self.mvp.as_ptr(),
                );
            }
            if self.loc_tint >= 0 {
                glUniform4f(self.loc_tint, tint[0], tint[1], tint[2], tint[3]);
            }
            if tex != 0 {
                glActiveTexture(GL_TEXTURE0);
                glBindTexture(GL_TEXTURE_2D, tex);
                if self.loc_tex >= 0 {
                    glUniform1i(self.loc_tex, 0);
                }
                if self.loc_use_tex >= 0 {
                    glUniform1i(self.loc_use_tex, 1);
                }
            } else if self.loc_use_tex >= 0 {
                glUniform1i(self.loc_use_tex, 0);
            }

            glDrawArrays(mode, 0, count);
            self.draws += 1;
            self.verts += count as u64;

            glBindVertexArrayOES(0);
        }
    }
}

// 注：VAO/VBO/program 在进程生命周期内只建一次，EGL 上下文销毁时由驱动回收，
// 因此不实现 Drop（避免再声明 glDelete* 符号）。

unsafe fn compile_shader(ty: u32, src: &str) -> Result<u32, String> {
    let sh = glCreateShader(ty);
    if sh == 0 {
        return Err("glCreateShader 返回 0".into());
    }
    let bytes = src.as_bytes();
    let ptr = bytes.as_ptr();
    let len = bytes.len() as i32;
    glShaderSource(sh, 1, &ptr, &len);
    glCompileShader(sh);
    let mut status = 0i32;
    glGetShaderiv(sh, GL_COMPILE_STATUS, &mut status);
    if status == 0 {
        let log = shader_info_log(sh);
        glDeleteShader(sh);
        return Err(format!("shader 编译失败(ty={ty:#x}): {log}"));
    }
    Ok(sh)
}

unsafe fn shader_info_log(sh: u32) -> String {
    let mut len = 0i32;
    glGetShaderiv(sh, GL_INFO_LOG_LENGTH, &mut len);
    if len <= 1 {
        return String::new();
    }
    let mut buf = vec![0u8; len as usize];
    glGetShaderInfoLog(sh, len, &mut len, buf.as_mut_ptr());
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

unsafe fn program_info_log(prog: u32) -> String {
    let mut len = 0i32;
    glGetProgramiv(prog, GL_INFO_LOG_LENGTH, &mut len);
    if len <= 1 {
        return String::new();
    }
    let mut buf = vec![0u8; len as usize];
    glGetProgramInfoLog(prog, len, &mut len, buf.as_mut_ptr());
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn attrib(prog: u32, name: &[u8]) -> i32 {
    unsafe { glGetAttribLocation(prog, name.as_ptr()) }
}

fn uniform(prog: u32, name: &[u8]) -> i32 {
    unsafe { glGetUniformLocation(prog, name.as_ptr()) }
}
