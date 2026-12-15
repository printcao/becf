//! renderflow.dll —— C++ 渲染后端（Rust 薄壳 + C++ 核心）。
//!
//! 分层（docs/port/00-资产与产物架构.md 第 15 节）：
//! * C++（`src/raster.cpp`，build.rs 用 cc crate `cpp(true)` 直编）承担光栅化
//!   热点：裁剪矩形、深度缓冲、顶点色/透视 UV、纹理采样与 alpha 混合、
//!   4 像素 SSE2 覆盖判定、按 tile 多线程分块。
//! * Rust 只做导出壳：把 `rf_*` 转发给 C++ 的 `rf_cpp_*`，不做任何算法。
//!
//! ABI 纪律：全部 `extern "C"`，参数只有 POD / 裸指针+长度；缓冲区由引擎
//! （Rust）持有，C++ 只写不分配；C++ 异常在入口内收敛为错误码。

use std::ffi::c_void;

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

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RfStats {
    pub tris: u64,
    pub pixels: u64,
    pub us: u64,
    pub threads: i32,
    pub _pad: i32,
}

pub const RF_OK: i32 = 0;

extern "C" {
    fn rf_cpp_version() -> i32;
    fn rf_cpp_begin(frame: *const RfFrame) -> i32;
    fn rf_cpp_tri_flat(a: *const f32, b: *const f32, c: *const f32, color: u32) -> i32;
    fn rf_cpp_tri_flat3(
        a: *const f32,
        b: *const f32,
        c: *const f32,
        c0: u32,
        c1: u32,
        c2: u32,
    ) -> i32;
    fn rf_cpp_tri_uv(
        a: *const f32,
        b: *const f32,
        c: *const f32,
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
    ) -> i32;
    fn rf_cpp_end() -> i32;
    fn rf_cpp_stats(out: *mut RfStats) -> i32;
}

#[no_mangle]
pub extern "C" fn rf_version() -> u32 {
    unsafe { rf_cpp_version() as u32 }
}

#[no_mangle]
pub extern "C" fn rf_begin_frame(frame: *const c_void) -> i32 {
    unsafe { rf_cpp_begin(frame as *const RfFrame) }
}

#[no_mangle]
pub extern "C" fn rf_tri_flat(a: *const c_void, b: *const c_void, c: *const c_void, color: u32) -> i32 {
    unsafe {
        rf_cpp_tri_flat(
            a as *const f32,
            b as *const f32,
            c as *const f32,
            color,
        )
    }
}

#[no_mangle]
pub extern "C" fn rf_tri_flat3(
    a: *const c_void,
    b: *const c_void,
    c: *const c_void,
    c0: u32,
    c1: u32,
    c2: u32,
) -> i32 {
    unsafe {
        rf_cpp_tri_flat3(
            a as *const f32,
            b as *const f32,
            c as *const f32,
            c0,
            c1,
            c2,
        )
    }
}

#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn rf_tri_uv(
    a: *const c_void,
    b: *const c_void,
    c: *const c_void,
    ua: f32,
    va: f32,
    ub: f32,
    vb: f32,
    uc: f32,
    vc: f32,
    tex: *const c_void,
    tw: i32,
    th: i32,
    filter: i32,
    wrap: i32,
    tint: u32,
) -> i32 {
    unsafe {
        rf_cpp_tri_uv(
            a as *const f32,
            b as *const f32,
            c as *const f32,
            ua,
            va,
            ub,
            vb,
            uc,
            vc,
            tex as *const u8,
            tw,
            th,
            filter,
            wrap,
            tint,
        )
    }
}

#[no_mangle]
pub extern "C" fn rf_end_frame() -> i32 {
    unsafe { rf_cpp_end() }
}

#[no_mangle]
pub extern "C" fn rf_frame_stats(out: *mut c_void) -> i32 {
    unsafe { rf_cpp_stats(out as *mut RfStats) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// C++ 侧帧状态是进程级全局，测试必须串行。
    static RF_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn version_and_empty_frame_ok() {
        let _g = RF_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(rf_version() >= 1);
        let w = 32usize;
        let h = 32usize;
        let mut px = vec![0u32; w * h];
        let mut depth = vec![0f32; w * h];
        let f = RfFrame {
            width: w as i32,
            height: h as i32,
            pixels: px.as_mut_ptr(),
            depth: depth.as_mut_ptr(),
            clip_x0: 0.0,
            clip_y0: 0.0,
            clip_x1: w as f32,
            clip_y1: h as f32,
        };
        assert_eq!(rf_begin_frame(&f as *const RfFrame as *const c_void), RF_OK);
        assert_eq!(rf_end_frame(), RF_OK);
        let mut st = RfStats::default();
        assert_eq!(rf_frame_stats(&mut st as *mut RfStats as *mut c_void), RF_OK);
        assert_eq!(st.tris, 0);
    }

    #[test]
    fn covers_center_pixel_with_depth() {
        let _g = RF_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = (16usize, 16usize);
        let mut px = vec![0u32; w * h];
        let mut depth = vec![0f32; w * h];
        let f = RfFrame {
            width: w as i32,
            height: h as i32,
            pixels: px.as_mut_ptr(),
            depth: depth.as_mut_ptr(),
            clip_x0: 0.0,
            clip_y0: 0.0,
            clip_x1: w as f32,
            clip_y1: h as f32,
        };
        assert_eq!(rf_begin_frame(&f as *const RfFrame as *const c_void), RF_OK);
        // 覆盖整个 NDC 的三角形（w=1 → inv=1）
        let a = [-1.0f32, -1.0, 0.0, 1.0];
        let b = [3.0f32, -1.0, 0.0, 1.0];
        let c = [-1.0f32, 3.0, 0.0, 1.0];
        assert_eq!(
            rf_tri_flat(
                a.as_ptr() as *const c_void,
                b.as_ptr() as *const c_void,
                c.as_ptr() as *const c_void,
                0x00FF0000
            ),
            RF_OK
        );
        assert_eq!(rf_end_frame(), RF_OK);
        assert_eq!(px[8 * w + 8], 0x00FF0000);
        assert!(depth[8 * w + 8] > 0.99);
    }
}
