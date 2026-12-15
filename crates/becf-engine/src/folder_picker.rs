//! 原生「选择文件夹 / 选择文件」对话框。
//!
//! - 文件夹：Win32 `SHBrowseForFolderW`（shell32）+ `SHGetPathFromIDListW`；
//! - 文件：`comdlg32!GetOpenFileNameW`（支持多选）。
//!
//! 两条硬约束（2026-12-14 修）：
//! 1. `OPENFILENAMEW` 的字段**必须一个不少**。缺 `lpfnHook` / `lpTemplateName`
//!    会让 `lStructSize` 少 16 字节（x64 应为 152），`GetOpenFileNameW` 直接返回 0，
//!    表现成"点了没反应"。结构体已提到模块级，并有一条 size 断言测试兜底。
//! 2. **失败 ≠ 取消**。`GetOpenFileNameW` 返回 0 时再看 `CommDlgExtendedError()`：
//!    非 0 是失败（打印错误码 + 返回 `Err`，调用方打红字），0 才是用户取消。
//!
//! 线程：阻塞式模态对话框，只能在 UI 线程（点击那一刻）调用。

use std::path::PathBuf;

#[cfg(windows)]
use std::os::raw::{c_int, c_void};

/// `OPENFILENAMEW`（commdlg.h 原样布局）。x64 上 `size_of` 必须等于 152。
#[cfg(windows)]
#[repr(C)]
pub struct OpenFileNameW {
    l_struct_size: u32,
    hwnd_owner: *mut c_void,
    h_instance: *mut c_void,
    lpstr_filter: *const u16,
    lpstr_custom_filter: *mut u16,
    n_max_cust_filter: u32,
    n_filter_index: u32,
    lpstr_file: *mut u16,
    n_max_file: u32,
    lpstr_file_title: *mut u16,
    n_max_file_title: u32,
    lpstr_initial_dir: *const u16,
    lpstr_title: *const u16,
    flags: u32,
    n_file_offset: u16,
    n_file_extension: u16,
    lpstr_def_ext: *const u16,
    l_cust_data: isize,
    /// `LPOFNHOOKPROC`（本引擎不用钩子，给 null，但字段必须在）。
    lpfn_hook: *const c_void,
    /// `LPCWSTR` 模板名（同上，null）。
    lpstr_template: *const u16,
    pv_reserved: *mut c_void,
    dw_reserved: u32,
    flags_ex: u32,
}

/// 当前线程的活动窗口（给原生对话框当 owner，避免被压到编辑器后面）。
#[cfg(windows)]
fn owner_hwnd() -> *mut c_void {
    #[link(name = "user32")]
    extern "system" {
        fn GetActiveWindow() -> *mut c_void;
        fn GetForegroundWindow() -> *mut c_void;
    }
    unsafe {
        let a = GetActiveWindow();
        if !a.is_null() {
            a
        } else {
            GetForegroundWindow()
        }
    }
}

/// `CommDlgExtendedError()` 错误码 → 人话（只覆盖常见项，其余给错误码）。
#[cfg(windows)]
fn comdlg_error_text(code: u32) -> &'static str {
    match code {
        0x0001 => "对话框初始化失败（CDERR_DIALOGFAILURE）",
        0x0002 => "内存不足 / 初始化失败（CDERR_INITIALIZATION）",
        0x0003 => "找不到窗口句柄（CDERR_FINDRESFAILURE）",
        0x0004 => "加载字符串资源失败（CDERR_LOADRESFAILURE）",
        0x0005 => "加载对话框模板失败（CDERR_LOADTPLFAILURE）",
        0x0006 => "锁定资源失败（CDERR_LOCKRESFAILURE）",
        0x0007 => "对话框创建失败（CDERR_CREATEICFAILURE）",
        0x3001 => "通用错误（FNERR_SUBCLASSFAILURE 之前）",
        0x3002 => "文件名缓冲区太小（FNERR_BUFFERTOOSMALL）",
        0x3003 => "文件名非法（FNERR_INVALIDFILENAME）",
        0x3004 => "文件对话框子类化失败（FNERR_SUBCLASSFAILURE）",
        _ => "未知错误（见 commdlg.h 的 CDERR_*/FNERR_*）",
    }
}

#[cfg(windows)]
pub fn pick_folder(title: &str, _initial: &str) -> Option<PathBuf> {
    use std::os::raw::c_int as CInt;

    #[repr(C)]
    struct BrowseInfoW {
        hwnd_owner: *mut c_void,
        pidl_root: *const c_void,
        psz_display_name: *mut u16,
        lpsz_title: *const u16,
        ul_flags: u32,
        lpfn: *const c_void,
        l_param: isize,
        i_image: CInt,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHBrowseForFolderW(bi: *mut BrowseInfoW) -> *mut c_void;
        fn SHGetPathFromIDListW(pidl: *const c_void, path: *mut u16) -> CInt;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(p: *mut c_void);
    }

    const BIF_RETURNONLYFSDIRS: u32 = 0x0001;
    const BIF_EDITBOX: u32 = 0x0010;
    const BIF_NEWDIALOGSTYLE: u32 = 0x0080;

    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let mut display = [0u16; 260];
    let mut bi = BrowseInfoW {
        // 2026-12-14：挂到当前窗口上，否则新式选择器会跑到编辑器后面去。
        hwnd_owner: owner_hwnd(),
        pidl_root: std::ptr::null(),
        psz_display_name: display.as_mut_ptr(),
        lpsz_title: title_w.as_ptr(),
        ul_flags: BIF_RETURNONLYFSDIRS | BIF_EDITBOX | BIF_NEWDIALOGSTYLE,
        lpfn: std::ptr::null(),
        l_param: 0,
        i_image: 0,
    };

    unsafe {
        let pidl = SHBrowseForFolderW(&mut bi as *mut BrowseInfoW);
        if pidl.is_null() {
            eprintln!("[picker] SHBrowseForFolderW 返回空（用户取消或失败）");
            return None; // 用户取消（该 API 不区分错误码）
        }
        let mut out = [0u16; 1024];
        let ok = SHGetPathFromIDListW(pidl, out.as_mut_ptr());
        CoTaskMemFree(pidl);
        if ok == 0 {
            eprintln!("[picker] SHGetPathFromIDListW 失败");
            return None;
        }
        let len = out.iter().position(|c| *c == 0).unwrap_or(out.len());
        let s = String::from_utf16_lossy(&out[..len]);
        if s.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(s))
        }
    }
}

#[cfg(not(windows))]
pub fn pick_folder(_title: &str, _initial: &str) -> Option<PathBuf> {
    None
}

/// 选择**文件**（可多选）的原生对话框。
///
/// `filters` 是 `(显示名, 通配)` 列表，例如 `[("图片", "*.png;*.jpg")]`；空 = 所有文件。
///
/// 返回值三态：`Ok(Some(v))` 选了文件 / `Ok(None)` 用户取消 / `Err(msg)` 对话框本身失败
/// （例如 `lStructSize` 不对、资源加载失败）——失败绝不当成取消静默吞掉。
#[cfg(windows)]
pub fn pick_files(title: &str, filters: &[(&str, &str)]) -> Result<Option<Vec<PathBuf>>, String> {
    #[link(name = "comdlg32")]
    extern "system" {
        fn GetOpenFileNameW(ofn: *mut OpenFileNameW) -> c_int;
        fn CommDlgExtendedError() -> u32;
    }

    const OFN_HIDEREADONLY: u32 = 0x0000_0004;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
    const OFN_ALLOWMULTISELECT: u32 = 0x0000_0200;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    const OFN_EXPLORER: u32 = 0x0008_0000;

    // 过滤器：`名\0通配\0…\0\0`
    let mut filter: Vec<u16> = Vec::new();
    if filters.is_empty() {
        filter.extend("所有文件 (*.*)".encode_utf16());
        filter.push(0);
        filter.extend("*.*".encode_utf16());
        filter.push(0);
    } else {
        for (label, pat) in filters {
            filter.extend(label.encode_utf16());
            filter.push(0);
            filter.extend(pat.encode_utf16());
            filter.push(0);
        }
    }
    filter.push(0);

    let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let mut buf = vec![0u16; 64 * 1024];
    let mut ofn = OpenFileNameW {
        l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
        hwnd_owner: owner_hwnd(),
        h_instance: std::ptr::null_mut(),
        lpstr_filter: filter.as_ptr(),
        lpstr_custom_filter: std::ptr::null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: buf.as_mut_ptr(),
        n_max_file: buf.len() as u32,
        lpstr_file_title: std::ptr::null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: std::ptr::null(),
        lpstr_title: title_w.as_ptr(),
        flags: OFN_HIDEREADONLY
            | OFN_NOCHANGEDIR
            | OFN_PATHMUSTEXIST
            | OFN_FILEMUSTEXIST
            | OFN_ALLOWMULTISELECT
            | OFN_EXPLORER,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: std::ptr::null(),
        l_cust_data: 0,
        lpfn_hook: std::ptr::null(),
        lpstr_template: std::ptr::null(),
        pv_reserved: std::ptr::null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };

    let ok = unsafe { GetOpenFileNameW(&mut ofn as *mut OpenFileNameW) };
    if ok == 0 {
        let code = unsafe { CommDlgExtendedError() };
        if code != 0 {
            eprintln!(
                "[picker] GetOpenFileNameW failed code={code:#06x} lStructSize={}",
                ofn.l_struct_size
            );
            return Err(format!(
                "原生文件对话框打开失败：{code:#06x} {}",
                comdlg_error_text(code)
            ));
        }
        eprintln!("[picker] 用户取消（GetOpenFileNameW=0, CommDlgExtendedError=0）");
        return Ok(None);
    }

    // 解析：目录 + 若干文件名；只有一段 = 单选完整路径。
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < buf.len() {
        let start = i;
        while i < buf.len() && buf[i] != 0 {
            i += 1;
        }
        if i == start {
            break; // 双 NUL 结束
        }
        parts.push(String::from_utf16_lossy(&buf[start..i]));
        i += 1;
    }
    if parts.is_empty() {
        return Ok(None);
    }
    if parts.len() == 1 {
        return Ok(Some(vec![PathBuf::from(&parts[0])]));
    }
    let dir = PathBuf::from(&parts[0]);
    Ok(Some(parts[1..].iter().map(|n| dir.join(n)).collect()))
}

#[cfg(not(windows))]
pub fn pick_files(_title: &str, _filters: &[(&str, &str)]) -> Result<Option<Vec<PathBuf>>, String> {
    Ok(None)
}

/// 选择文件夹后写回文本框的字符串（统一反斜杠、去掉尾分隔符）。
pub fn normalize_dir(p: &std::path::Path) -> String {
    let mut s = p.to_string_lossy().replace('/', "\\");
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// 回归：`OPENFILENAMEW` 少了 `lpfnHook`/`lpTemplateName` 就会算成 136，
    /// Windows 直接拒绝（返回 0），UI 表现成"点了没反应"。
    #[test]
    fn open_file_name_w_has_expected_size() {
        let want = if std::mem::size_of::<usize>() == 8 { 152 } else { 76 };
        assert_eq!(std::mem::size_of::<OpenFileNameW>(), want);
    }

    /// 端到端自检（需要真实桌面会话，默认跳过）：
    /// 真的把 `GetOpenFileNameW` 弹出来，用 `FindWindowW("#32770", 标题)` 确认窗口存在，
    /// 再 `WM_CLOSE` 收掉，并断言"取消"返回 `Ok(None)`（而不是 `Err`）。
    ///
    /// 跑法：`cargo test -p becf-engine --lib open_file_dialog_actually_appears -- --ignored`
    #[test]
    #[ignore = "会真的弹出原生对话框（需要桌面会话）"]
    fn open_file_dialog_actually_appears() {
        #[link(name = "user32")]
        extern "system" {
            fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
            fn PostMessageW(hwnd: *mut c_void, msg: u32, w: usize, l: isize) -> i32;
        }
        const WM_CLOSE: u32 = 0x0010;
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let title = "BECF 对话框自检";
        let class = wide("#32770");

        let t = std::thread::spawn(move || pick_files(title, &[("所有文件", "*.*")]));

        let title_w = wide(title);
        let mut found = false;
        for _ in 0..80 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            unsafe {
                let h = FindWindowW(class.as_ptr(), title_w.as_ptr());
                if !h.is_null() {
                    found = true;
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    PostMessageW(h, WM_CLOSE, 0, 0);
                    break;
                }
            }
        }
        let res = t.join().expect("picker 线程 panic");
        assert!(found, "GetOpenFileNameW 没有弹出对话框窗口");
        match res {
            Ok(None) => {}
            other => panic!("关闭对话框应得到 Ok(None)（用户取消），实际 {other:?}"),
        }
    }
}