//! 媒体层：游戏层访问资产的唯一入口（docs/port/00 第 2、4.2、4.3 节）。
//!
//! 调用链：
//! ```text
//! mainstream（游戏层，只传逻辑卷名/段名）
//!   → sf_media_open / sf_media_*（本模块：.bf 容器解析、纹理像素）
//!     → 按模块注册表解析模型 loader 文件名并 LoadLibrary + mfp_*（模型装配）
//! ```
//!
//! 铁律：
//! - 本模块不内嵌任何顶点 / 纹理 / 音频字节；全部来自运行时读取的 `.bf`；
//! - 找不到 `modelflowpoint.dll`、`.bf` 损坏或段缺失时返回错误码 / 0 句柄，
//!   **绝不 panic**（release 为 panic=abort），游戏层据此降级为程序化占位盒；
//! - 真实文件路径只允许出现在本模块的“装载入口配置”（搜索目录 / 环境变量），
//!   游戏层只传逻辑卷名（如 `engine_home`）。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

// ───────────────────────── POD（00 文档 4.2） ─────────────────────────

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SfSegInfo {
    pub kind: u32,
    pub name_off: u32,
    pub name_len: u32,
    pub off: u64,
    pub len: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SfMeshInfo {
    pub name_off: u32,
    pub name_len: u32,
    pub vtx: u32,
    pub idx: u32,
    pub bounds: [f32; 6],
}

// ───────────────────────── .bf 容器解析（00 文档第 2 节） ─────────────────────────

const BF_MAGIC: &[u8; 8] = b"BECFBF01";
const HEADER_LEN: usize = 32;
const SEG_ENTRY_LEN: usize = 32;

#[derive(Clone, Debug)]
struct Seg {
    kind: u32,
    name_off: u32,
    name_len: u32,
    off: u64,
    len: u64,
    crc: u32,
}

struct Volume {
    /// 解析时使用的实际文件路径（仅本模块内部持有，不跨 ABI 暴露）。
    path: String,
    data: Vec<u8>,
    segs: Vec<Seg>,
    /// 名称表起始（00 文档未给独立偏移；约定紧跟段表之后）。
    name_table_off: usize,
    /// 交给 modelflowpoint 的卷句柄（懒加载）。
    mfp_handle: u64,
}

impl Volume {
    fn seg_name(&self, idx: usize) -> Option<&str> {
        let s = self.segs.get(idx)?;
        let start = self.name_table_off.checked_add(s.name_off as usize)?;
        let end = start.checked_add(s.name_len as usize)?;
        let bytes = self.data.get(start..end)?;
        std::str::from_utf8(bytes).ok()
    }

    fn seg_payload(&self, idx: usize) -> Option<&[u8]> {
        let s = self.segs.get(idx)?;
        let start = s.off as usize;
        let end = start.checked_add(s.len as usize)?;
        self.data.get(start..end)
    }
}

struct MediaState {
    volumes: HashMap<u64, Volume>,
    next_handle: u64,
    last_error: String,
    /// 项目配置（*.becfcfg 的 bf_dir）经 sf_media_add_search_dir 注入。
    extra_dirs: Vec<PathBuf>,
}

static MEDIA: OnceLock<Mutex<MediaState>> = OnceLock::new();

fn media() -> &'static Mutex<MediaState> {
    MEDIA.get_or_init(|| {
        Mutex::new(MediaState {
            volumes: HashMap::new(),
            next_handle: 1,
            last_error: String::new(),
            extra_dirs: Vec::new(),
        })
    })
}

fn lock_media() -> std::sync::MutexGuard<'static, MediaState> {
    media().lock().unwrap_or_else(|e| e.into_inner())
}

fn set_error(msg: &str) {
    let mut st = lock_media();
    st.last_error = msg.to_string();
}

fn rd_u32(buf: &[u8], at: usize) -> Option<u32> {
    let b = buf.get(at..at + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn rd_u64(buf: &[u8], at: usize) -> Option<u64> {
    let b = buf.get(at..at + 8)?;
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

/// 解析 .bf 字节。任何结构异常都返回 Err，不 panic。
fn parse_bf(data: &[u8]) -> Result<(Vec<Seg>, usize), String> {
    if data.len() < HEADER_LEN {
        return Err("bf too short".into());
    }
    if data.get(0..8) != Some(BF_MAGIC) {
        return Err("bad magic".into());
    }
    let version = rd_u32(data, 8).unwrap_or(0);
    if version != 1 {
        return Err(format!("unsupported bf version {version}"));
    }
    let seg_count = rd_u32(data, 16).unwrap_or(0) as usize;
    let table_off = rd_u64(data, 20).unwrap_or(0) as usize;
    let table_end = table_off
        .checked_add(seg_count.checked_mul(SEG_ENTRY_LEN).unwrap_or(0))
        .ok_or("table overflow")?;
    if table_end > data.len() {
        return Err("segment table out of range".into());
    }
    // 名称表紧跟段表（00 文档第 2 节未单列名称表偏移，此为实现约定）。
    let name_table_off = table_end;

    let mut segs = Vec::with_capacity(seg_count);
    for i in 0..seg_count {
        let at = table_off + i * SEG_ENTRY_LEN;
        let kind = rd_u32(data, at).ok_or("seg kind")?;
        let name_off = rd_u32(data, at + 4).ok_or("seg name_off")?;
        let name_len = rd_u32(data, at + 8).ok_or("seg name_len")?;
        let off = rd_u64(data, at + 12).ok_or("seg off")?;
        let len = rd_u64(data, at + 20).ok_or("seg len")?;
        let crc = rd_u32(data, at + 28).ok_or("seg crc")?;
        let payload_end = (off as usize)
            .checked_add(len as usize)
            .ok_or("payload overflow")?;
        if payload_end > data.len() {
            return Err("segment payload out of range".into());
        }
        segs.push(Seg {
            kind,
            name_off,
            name_len,
            off,
            len,
            crc,
        });
    }
    Ok((segs, name_table_off))
}

// ───────────────────────── 卷定位（显式 → 根直拼 → 专用资产目录递归） ─────────────────────────

/// 递归深度上限（与 becf-assets::runtime_model::find_recursive 对齐）。
const VOL_RECURSE_DEPTH: u32 = 6;
/// 单次递归访问文件数上限；超过即中止并在错误里说明（可解释失败，不静默跳过）。
const VOL_RECURSE_FILE_CAP: usize = 20_000;

/// 一个资产根的惰性 `.bf` 索引（仅完整扫描才缓存；截断不缓存，便于下次重试）。
#[derive(Debug, Clone)]
struct DirIndex {
    bf_files: Vec<PathBuf>,
    complete: bool,
}

static DIR_INDEX: OnceLock<Mutex<HashMap<PathBuf, DirIndex>>> = OnceLock::new();
/// 同名卷冲突告警去重（同进程同名只 eprintln 一次，避免刷屏）。
static CONFLICT_WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn dir_index_cache() -> &'static Mutex<HashMap<PathBuf, DirIndex>> {
    DIR_INDEX.get_or_init(|| Mutex::new(HashMap::new()))
}

fn conflict_warned() -> &'static Mutex<HashSet<String>> {
    CONFLICT_WARNED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// 命中结果。`via` 取 explicit/direct/recursive，供 `[media] resolve` 日志核对。
#[derive(Debug)]
struct VolumeResolution {
    path: PathBuf,
    via: &'static str,
    /// 本次实际检查过的根目录（去重、保序）。
    searched: Vec<PathBuf>,
    /// 同优先级下落选的同名卷（递归多命中时）。生产路径在 resolve_roots 内已
    /// eprintln 告警；字段保留给调用方/测试做结构化诊断。
    #[allow(dead_code)]
    conflicts: Vec<PathBuf>,
}

/// 找不到卷时的可解释错误：列出显式路径、已搜目录、被截断的递归根。
#[derive(Debug)]
struct VolumeResolveError {
    name: String,
    searched: Vec<PathBuf>,
    explicit: Option<PathBuf>,
    truncated: Vec<PathBuf>,
}

impl std::fmt::Display for VolumeResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "volume not found: {}", self.name)?;
        if let Some(p) = &self.explicit {
            write!(f, "；显式路径不存在: {}", p.display())?;
        }
        for r in &self.truncated {
            write!(
                f,
                "；递归扫描超上限（{} 文件）已中止，未找到 name={}（根={}）",
                VOL_RECURSE_FILE_CAP,
                self.name,
                r.display()
            )?;
        }
        if !self.searched.is_empty() {
            write!(f, "；已搜目录({}):", self.searched.len())?;
            for d in &self.searched {
                write!(f, " {}", d.display())?;
            }
        }
        Ok(())
    }
}

/// 专用资产根（允许递归）。顺序即根直拼优先级：
/// 项目配置 bf_dir（extra）→ BECF_BF_DIR → exe/assets/bf → cwd/assets/bf
/// → cwd/../assets/bf（开发态兜底，正式包不依赖）。
fn asset_roots(extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();

    // 项目配置 bf_dir（相对路径按 exe 目录解析）。
    if let Ok(exe) = std::env::current_exe() {
        if let Some(base) = exe.parent() {
            for d in extra {
                let p = if d.is_absolute() {
                    d.clone()
                } else {
                    base.join(d)
                };
                dirs.push(p);
            }
        }
    }
    if let Ok(d) = std::env::var("BECF_BF_DIR") {
        if !d.trim().is_empty() {
            dirs.push(PathBuf::from(d));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.join("assets").join("bf"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("assets").join("bf"));
        dirs.push(cwd.join("..").join("assets").join("bf"));
    }
    // 开发机兜底：从 cwd 逐级上溯找 `assets/bf`。不写死绝对路径——编译期路径会
    // 留在 `.rdata` 里成为构建机指纹（pack_gate 判据 A）。正式发布包必须自带
    // assets/bf（由 tools/sync-engine-assets.ps1 保证），不依赖这一兜底。
    if let Ok(cwd) = std::env::current_dir() {
        let mut cur = Some(cwd.as_path());
        let mut guard = 0;
        while let Some(d) = cur {
            if guard >= 6 {
                break;
            }
            dirs.push(d.join("assets").join("bf"));
            cur = d.parent();
            guard += 1;
        }
    }

    dedup_paths(dirs)
}

/// 根直拼目录：在专用资产根之外，再补 exe 根与 cwd 根（dist 顶层 .bf），
/// 与 becf-assets::runtime_model::resolve_volume_file 的 direct_roots 对齐。
fn direct_roots(extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = asset_roots(extra);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push(parent.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd);
    }
    dedup_paths(dirs)
}

fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        let key = p.to_string_lossy().to_string();
        if seen.insert(key) {
            out.push(p);
        }
    }
    out
}

/// 递归枚举一个根下的 `.bf`（深度/文件数双上限）。结果按完整路径字典序排序，
/// 保证不依赖 read_dir 的文件系统顺序。
fn build_dir_index(root: &std::path::Path, file_cap: usize) -> DirIndex {
    let mut bf_files = Vec::new();
    let mut visited = 0usize;
    let mut truncated = false;

    fn walk(
        dir: &std::path::Path,
        depth: u32,
        files: &mut Vec<PathBuf>,
        visited: &mut usize,
        cap: usize,
        truncated: &mut bool,
    ) {
        if *truncated || depth == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for ent in entries.flatten() {
            *visited += 1;
            if *visited > cap {
                *truncated = true;
                return;
            }
            let p = ent.path();
            if p.is_dir() {
                walk(&p, depth - 1, files, visited, cap, truncated);
                if *truncated {
                    return;
                }
            } else if p.is_file()
                && p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("bf"))
                    .unwrap_or(false)
            {
                files.push(p);
            }
        }
    }

    walk(
        root,
        VOL_RECURSE_DEPTH,
        &mut bf_files,
        &mut visited,
        file_cap,
        &mut truncated,
    );
    bf_files.sort();
    DirIndex {
        bf_files,
        complete: !truncated,
    }
}

/// 取（或惰性构建）某根的递归索引；截断的扫描不写入缓存。
fn dir_index_cached(
    root: &std::path::Path,
    file_cap: usize,
    cache: &mut HashMap<PathBuf, DirIndex>,
) -> DirIndex {
    if let Some(idx) = cache.get(root) {
        return idx.clone();
    }
    let idx = build_dir_index(root, file_cap);
    if idx.complete {
        cache.insert(root.to_path_buf(), idx.clone());
    }
    idx
}

fn log_resolve(name: &str, res: &VolumeResolution, elapsed: std::time::Duration) {
    eprintln!(
        "[media] resolve name={name} via={} path={} searched={} dirs elapsed={}ms",
        res.via,
        res.path.display(),
        res.searched.len(),
        elapsed.as_millis()
    );
}

/// 纯逻辑解析：direct/asset 根与缓存、告警集合均由调用方注入，便于单测。
fn resolve_roots(
    name: &str,
    direct: &[PathBuf],
    asset: &[PathBuf],
    file_cap: usize,
    cache: &mut HashMap<PathBuf, DirIndex>,
    warned: &mut HashSet<String>,
) -> Result<VolumeResolution, VolumeResolveError> {
    let started = std::time::Instant::now();
    let mut explicit: Option<PathBuf> = None;
    let mut logical = name.to_string();

    // ① 显式路径（含分隔符或以 .bf 结尾）。存在即最高优先；缺失则记录并派生
    //    文件主干继续走根/递归（显式路径不再直接吞掉后续搜索）。
    let looks_like_path = name.contains('/')
        || name.contains('\\')
        || name.to_ascii_lowercase().ends_with(".bf");
    if looks_like_path {
        let p = PathBuf::from(name);
        if p.is_file() {
            let searched = vec![p.parent().map(|x| x.to_path_buf()).unwrap_or_default()];
            let res = VolumeResolution {
                path: p,
                via: "explicit",
                searched,
                conflicts: Vec::new(),
            };
            log_resolve(name, &res, started.elapsed());
            return Ok(res);
        }
        explicit = Some(p.clone());
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
            if !stem.is_empty() {
                logical = stem.to_string();
            }
        }
    }

    let file = format!("{logical}.bf");
    let searched = direct.to_vec();

    // ② 根直拼（顺序即优先级，先命中先返回；旧行为不变）。
    for d in direct {
        let candidate = d.join(&file);
        if candidate.is_file() {
            let res = VolumeResolution {
                path: candidate,
                via: "direct",
                searched,
                conflicts: Vec::new(),
            };
            log_resolve(name, &res, started.elapsed());
            return Ok(res);
        }
    }

    // ③ 递归：仅专用资产根（不扫 exe/cwd 顶层大目录）。根全 miss 才走到这里；
    //    每个根的 .bf 索引惰性构建并缓存。
    let mut matches: Vec<PathBuf> = Vec::new();
    let mut truncated_roots: Vec<PathBuf> = Vec::new();
    for root in asset {
        if !root.is_dir() {
            continue;
        }
        let idx = dir_index_cached(root, file_cap, cache);
        if !idx.complete {
            truncated_roots.push(root.clone());
        }
        for f in &idx.bf_files {
            if f.file_name().and_then(|n| n.to_str()) == Some(file.as_str()) {
                matches.push(f.clone());
            }
        }
    }
    matches.sort();

    if let Some(winner) = matches.first() {
        let conflicts: Vec<PathBuf> = matches.iter().skip(1).cloned().collect();
        if !conflicts.is_empty() && warned.insert(name.to_string()) {
            eprintln!(
                "[media] conflict name={name} winner={} losers={}",
                winner.display(),
                conflicts
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" | ")
            );
        }
        let res = VolumeResolution {
            path: winner.clone(),
            via: "recursive",
            searched,
            conflicts,
        };
        log_resolve(name, &res, started.elapsed());
        return Ok(res);
    }

    let err = VolumeResolveError {
        name: name.to_string(),
        searched,
        explicit,
        truncated: truncated_roots,
    };
    eprintln!(
        "[media] resolve name={name} via=missing searched={} dirs elapsed={}ms",
        err.searched.len(),
        started.elapsed().as_millis()
    );
    Err(err)
}

/// 逻辑卷名 → 实际路径（生产入口，使用进程内目录索引与冲突告警去重）。
/// 搜索目录是 SF 媒体层的装载入口配置：
/// 项目配置注入目录（`sf_media_add_search_dir`）、环境变量 BECF_BF_DIR、
/// exe 同目录 assets/bf、工作目录 assets/bf、工作目录上级 assets/bf、
/// exe/cwd 顶层（dist 散放 .bf），以及开发态逐级上溯的 assets/bf。
fn resolve_volume(name: &str, extra: &[PathBuf]) -> Result<VolumeResolution, VolumeResolveError> {
    let direct = direct_roots(extra);
    let asset = asset_roots(extra);
    let mut cache = dir_index_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut warned = conflict_warned()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    resolve_roots(
        name,
        &direct,
        &asset,
        VOL_RECURSE_FILE_CAP,
        &mut cache,
        &mut warned,
    )
}

/// 追加一个 .bf 搜索目录（来自项目配置，路径只允许在 SF 装载入口出现）。
#[no_mangle]
pub extern "C" fn sf_media_add_search_dir(path: *const u8, len: usize) -> i32 {
    if path.is_null() || len == 0 {
        return -1;
    }
    let bytes = unsafe { std::slice::from_raw_parts(path, len) };
    let s = String::from_utf8_lossy(bytes).into_owned();
    if s.trim().is_empty() {
        return -1;
    }
    let mut st = lock_media();
    if !st.extra_dirs.iter().any(|d| d.as_os_str() == std::path::Path::new(&s).as_os_str()) {
        st.extra_dirs.push(PathBuf::from(s));
    }
    0
}

fn read_cstr(ptr: *const u8, len: usize) -> String {
    if ptr.is_null() || len == 0 {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf8_lossy(bytes).into_owned()
}

// ───────────────────────── modelflowpoint 运行时加载 ─────────────────────────

#[cfg(windows)]
mod mfp {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(name: *const u8) -> *mut c_void;
        fn GetProcAddress(handle: *mut c_void, name: *const u8) -> *const c_void;
    }

    pub type VersionFn = unsafe extern "C" fn() -> u32;
    pub type VolumeOpenFn = unsafe extern "C" fn(*const u8, usize) -> u64;
    pub type VolumeCloseFn = unsafe extern "C" fn(u64) -> i32;
    pub type ModelCountFn = unsafe extern "C" fn(u64) -> u32;
    pub type ModelBuildFn = unsafe extern "C" fn(u64, u32) -> u64;
    pub type MeshCountFn = unsafe extern "C" fn(u64) -> u32;
    pub type MeshInfoFn = unsafe extern "C" fn(u64, u32, *mut super::SfMeshInfo) -> i32;
    pub type MeshCopyFn = unsafe extern "C" fn(
        u64,
        u32,
        *mut f32,
        *mut f32,
        *mut f32,
        *mut u32,
    ) -> i32;

    #[allow(dead_code)]
    pub struct MfpLib {
        pub handle: *mut c_void,
        pub version: VersionFn,
        pub volume_open: VolumeOpenFn,
        pub volume_close: VolumeCloseFn,
        pub model_count: ModelCountFn,
        pub model_build: ModelBuildFn,
        pub mesh_count: MeshCountFn,
        pub mesh_info: MeshInfoFn,
        pub mesh_copy: MeshCopyFn,
    }

    unsafe impl Send for MfpLib {}
    unsafe impl Sync for MfpLib {}

    static LIB: OnceLock<Option<MfpLib>> = OnceLock::new();

    fn proc<T>(h: *mut c_void, name: &[u8]) -> Option<T> {
        let p = unsafe { GetProcAddress(h, name.as_ptr()) };
        if p.is_null() {
            None
        } else {
            // 函数指针与 *const c_void 同宽；transmute_copy 不要求编译期等宽断言。
            Some(unsafe { std::mem::transmute_copy::<*const c_void, T>(&p) })
        }
    }

    pub fn load() -> Option<&'static MfpLib> {
        LIB.get_or_init(|| unsafe {
            // 文件名来自模块注册表（config/modules.json），内建默认仅在清单缺失时使用。
            let file = crate::modules::file_for("modelflowpoint")
                .unwrap_or_else(|| "modelflowpoint.dll".to_string());
            let cstr = std::ffi::CString::new(file.as_str()).ok()?;
            let h = LoadLibraryA(cstr.as_ptr() as *const u8);
            if h.is_null() {
                return None;
            }
            let lib = MfpLib {
                handle: h,
                version: proc(h, b"mfp_version\0")?,
                volume_open: proc(h, b"mfp_volume_open\0")?,
                volume_close: proc(h, b"mfp_volume_close\0")?,
                model_count: proc(h, b"mfp_model_count\0")?,
                model_build: proc(h, b"mfp_model_build\0")?,
                mesh_count: proc(h, b"mfp_mesh_count\0")?,
                mesh_info: proc(h, b"mfp_mesh_info\0")?,
                mesh_copy: proc(h, b"mfp_mesh_copy\0")?,
            };
            Some(lib)
        })
        .as_ref()
    }
}

#[cfg(not(windows))]
mod mfp {
    pub fn load() -> Option<()> {
        None
    }
}

// ───────────────────────── C ABI（00 文档 4.2） ─────────────────────────

#[no_mangle]
pub extern "C" fn sf_media_version() -> u32 {
    1
}

/// 打开 .bf 卷。path 可为逻辑卷名（如 `engine_home`）或文件路径。
/// 成功返回非 0 句柄；失败返回 0（原因见 sf_media_last_error）。
#[no_mangle]
pub extern "C" fn sf_media_open(path: *const u8, len: usize) -> u64 {
    let name = read_cstr(path, len);
    if name.is_empty() {
        set_error("empty volume name");
        return 0;
    }
    let extra = lock_media().extra_dirs.clone();
    let resolved = match resolve_volume(&name, &extra) {
        Ok(found) => found.path,
        Err(e) => {
            set_error(&e.to_string());
            return 0;
        }
    };
    let Ok(data) = std::fs::read(&resolved) else {
        set_error(&format!("read failed: {}", resolved.display()));
        return 0;
    };
    let Ok((segs, name_table_off)) = parse_bf(&data) else {
        set_error("invalid bf container");
        return 0;
    };

    let mut st = lock_media();
    st.next_handle = st.next_handle.wrapping_add(1).max(1);
    let h = st.next_handle;
    st.volumes.insert(
        h,
        Volume {
            path: resolved.to_string_lossy().into_owned(),
            data,
            segs,
            name_table_off,
            mfp_handle: 0,
        },
    );
    h
}

#[no_mangle]
pub extern "C" fn sf_media_close(h: u64) -> i32 {
    let mut st = lock_media();
    if let Some(mut v) = st.volumes.remove(&h) {
        if v.mfp_handle != 0 {
            #[cfg(windows)]
            if let Some(lib) = mfp::load() {
                unsafe {
                    (lib.volume_close)(v.mfp_handle);
                }
            }
            v.mfp_handle = 0;
        }
        0
    } else {
        -1
    }
}

#[no_mangle]
pub extern "C" fn sf_media_seg_count(h: u64) -> u32 {
    lock_media()
        .volumes
        .get(&h)
        .map(|v| v.segs.len() as u32)
        .unwrap_or(0)
}

/// 取段信息。成功 0；句柄/索引非法 -1；out 为空 -2。
#[no_mangle]
pub extern "C" fn sf_media_seg_info(h: u64, idx: u32, out: *mut SfSegInfo) -> i32 {
    if out.is_null() {
        return -2;
    }
    let st = lock_media();
    let Some(v) = st.volumes.get(&h) else {
        return -1;
    };
    let Some(s) = v.segs.get(idx as usize) else {
        return -1;
    };
    unsafe {
        *out = SfSegInfo {
            kind: s.kind,
            name_off: s.name_off,
            name_len: s.name_len,
            off: s.off,
            len: s.len,
        };
    }
    0
}

/// 取段名（UTF-8）。返回不含 NUL 的字节长度；缓冲不足返回所需长度；
/// 句柄/索引非法返回 -1。
#[no_mangle]
pub extern "C" fn sf_media_seg_name(h: u64, idx: u32, out: *mut u8, cap: usize) -> i32 {
    let st = lock_media();
    let Some(v) = st.volumes.get(&h) else {
        return -1;
    };
    let Some(name) = v.seg_name(idx as usize) else {
        return -1;
    };
    let bytes = name.as_bytes();
    if out.is_null() || cap <= bytes.len() {
        return bytes.len() as i32;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        *out.add(bytes.len()) = 0;
    }
    bytes.len() as i32
}

/// 取纹理像素（Texture 段负载：u32 w, u32 h, u8 format, RGBA8 像素）。
/// dst 为空或容量不足时返回所需总字节数（正数）；成功返回 0；
/// 段不存在 / 非纹理 / 负载损坏返回负数。
#[no_mangle]
pub extern "C" fn sf_media_texture_get(
    h: u64,
    idx: u32,
    out_w: *mut u32,
    out_h: *mut u32,
    dst: *mut u8,
    cap: usize,
) -> i32 {
    let st = lock_media();
    let Some(v) = st.volumes.get(&h) else {
        return -1;
    };
    let Some(payload) = v.seg_payload(idx as usize) else {
        return -1;
    };
    if payload.len() < 9 {
        return -3;
    }
    let w = rd_u32(payload, 0).unwrap_or(0);
    let hh = rd_u32(payload, 4).unwrap_or(0);
    let format = payload[8];
    if format != 0 {
        // v1 只支持 RGBA8；其它格式由烘焙阶段转换，运行时不解码。
        return -4;
    }
    let pixel_len = (w as usize)
        .checked_mul(hh as usize)
        .and_then(|n| n.checked_mul(4))
        .unwrap_or(0);
    let total = 9 + pixel_len;
    if dst.is_null() || cap < total {
        return total as i32;
    }
    unsafe {
        if !out_w.is_null() {
            *out_w = w;
        }
        if !out_h.is_null() {
            *out_h = hh;
        }
        std::ptr::copy_nonoverlapping(payload.as_ptr(), dst, total);
    }
    0
}

/// 经 modelflowpoint 装配模型段，返回模型句柄；失败返回 0（游戏层降级占位盒）。
#[no_mangle]
pub extern "C" fn sf_media_model(h: u64, seg_idx: u32) -> u64 {
    #[cfg(windows)]
    {
        let Some(lib) = mfp::load() else {
            set_error("model loader (mfp) unavailable");
            return 0;
        };
        let mut st = lock_media();
        let Some(v) = st.volumes.get_mut(&h) else {
            return 0;
        };
        if v.mfp_handle == 0 {
            let path_bytes = v.path.as_bytes();
            let mh = unsafe { (lib.volume_open)(path_bytes.as_ptr(), path_bytes.len()) };
            if mh == 0 {
                set_error("mfp_volume_open failed");
                return 0;
            }
            v.mfp_handle = mh;
        }
        let model = unsafe { (lib.model_build)(v.mfp_handle, seg_idx) };
        if model == 0 {
            set_error("mfp_model_build failed");
        }
        model
    }
    #[cfg(not(windows))]
    {
        let _ = (h, seg_idx);
        0
    }
}

#[no_mangle]
pub extern "C" fn sf_media_model_mesh_count(mh: u64) -> u32 {
    #[cfg(windows)]
    if let Some(lib) = mfp::load() {
        return unsafe { (lib.mesh_count)(mh) };
    }
    0
}

#[no_mangle]
pub extern "C" fn sf_media_model_mesh_info(mh: u64, mesh: u32, out: *mut SfMeshInfo) -> i32 {
    if out.is_null() {
        return -2;
    }
    #[cfg(windows)]
    if let Some(lib) = mfp::load() {
        return unsafe { (lib.mesh_info)(mh, mesh, out) };
    }
    -1
}

/// 拷贝网格顶点 / 索引。缓冲由调用方按 mesh_info 的 vtx/idx 分配。
#[no_mangle]
pub extern "C" fn sf_media_model_mesh_copy(
    mh: u64,
    mesh: u32,
    pos: *mut f32,
    nrm: *mut f32,
    uv: *mut f32,
    idx: *mut u32,
) -> i32 {
    #[cfg(windows)]
    if let Some(lib) = mfp::load() {
        return unsafe { (lib.mesh_copy)(mh, mesh, pos, nrm, uv, idx) };
    }
    -1
}

/// 最近一次媒体层错误（UTF-8）。返回所需长度；缓冲不足返回长度。
#[no_mangle]
pub extern "C" fn sf_media_last_error(out: *mut u8, cap: usize) -> i32 {
    let msg = lock_media().last_error.clone();
    let bytes = msg.as_bytes();
    if out.is_null() || cap <= bytes.len() {
        return bytes.len() as i32;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        *out.add(bytes.len()) = 0;
    }
    bytes.len() as i32
}

/// 仅供内部测试：按段名查索引（游戏层不应直接用，保留给工具链）。
#[allow(dead_code)]
pub fn seg_index_by_name(h: u64, name: &str) -> Option<u32> {
    let st = lock_media();
    let v = st.volumes.get(&h)?;
    v.segs
        .iter()
        .enumerate()
        .find(|(i, _)| v.seg_name(*i).map(|n| n == name).unwrap_or(false))
        .map(|(i, _)| i as u32)
}

#[cfg(test)]
mod volume_resolve_tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut p = std::env::temp_dir();
        p.push(format!(
            "becf_media_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// 写一个能通过 parse_bf 的最小 .bf（magic + version1 + 0 段）。
    fn write_bf(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        let mut d = vec![0u8; 32];
        d[0..8].copy_from_slice(b"BECFBF01");
        d[8..12].copy_from_slice(&1u32.to_le_bytes());
        d[16..20].copy_from_slice(&0u32.to_le_bytes());
        d[20..28].copy_from_slice(&32u64.to_le_bytes());
        fs::write(&p, d).unwrap();
        p
    }

    fn fresh_cache() -> (
        HashMap<PathBuf, DirIndex>,
        HashSet<String>,
    ) {
        (HashMap::new(), HashSet::new())
    }

    fn last_err() -> String {
        let mut buf = vec![0u8; 512];
        let n = sf_media_last_error(buf.as_mut_ptr(), buf.len());
        let n = (n.max(0) as usize).min(buf.len());
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    #[test]
    fn direct_root_hit_is_direct() {
        let root = temp_dir("direct");
        let f = write_bf(&root, "engine_home.bf");
        let (mut cache, mut warned) = fresh_cache();
        let r = resolve_roots(
            "engine_home",
            &[root.clone()],
            &[root.clone()],
            VOL_RECURSE_FILE_CAP,
            &mut cache,
            &mut warned,
        )
        .unwrap();
        assert_eq!(r.via, "direct");
        assert_eq!(r.path, f);
        assert!(r.conflicts.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nested_hit_is_recursive() {
        let root = temp_dir("nested");
        let sub = root.join("models").join("glb").join("journey");
        fs::create_dir_all(&sub).unwrap();
        let f = write_bf(&sub, "elaina_apprentice.bf");
        let (mut cache, mut warned) = fresh_cache();
        let r = resolve_roots(
            "elaina_apprentice",
            &[root.clone()],
            &[root.clone()],
            VOL_RECURSE_FILE_CAP,
            &mut cache,
            &mut warned,
        )
        .unwrap();
        assert_eq!(r.via, "recursive");
        assert_eq!(r.path, f);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recursive_conflict_lex_smallest_and_reports_losers() {
        let root = temp_dir("conflict");
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let fa = write_bf(&a, "x.bf");
        let fb = write_bf(&b, "x.bf");
        let (mut cache, mut warned) = fresh_cache();
        let r = resolve_roots(
            "x",
            &[root.clone()],
            &[root.clone()],
            VOL_RECURSE_FILE_CAP,
            &mut cache,
            &mut warned,
        )
        .unwrap();
        // 字典序：.../a/x.bf 小于 .../b/x.bf
        assert_eq!(r.path, fa);
        assert_eq!(r.conflicts, vec![fb]);
        // 同进程同名告警只发一次：第二次调用 warned 已含该名（不影响结果）。
        let _ = resolve_roots(
            "x",
            &[root.clone()],
            &[root.clone()],
            VOL_RECURSE_FILE_CAP,
            &mut cache,
            &mut warned,
        )
        .unwrap();
        assert!(warned.contains("x"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn not_found_error_lists_searched_dirs() {
        let root = temp_dir("missing");
        let (mut cache, mut warned) = fresh_cache();
        let err = resolve_roots(
            "ghost",
            &[root.clone()],
            &[root.clone()],
            VOL_RECURSE_FILE_CAP,
            &mut cache,
            &mut warned,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("volume not found: ghost"), "{msg}");
        assert!(msg.contains("已搜目录"), "{msg}");
        assert!(msg.contains(&root.display().to_string()), "{msg}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_path_hit_and_missing_falls_back_to_stem() {
        let root = temp_dir("explicit");
        let direct = write_bf(&root, "stem.bf");

        // 存在的显式路径：via=explicit，不进根搜索。
        let (mut cache, mut warned) = fresh_cache();
        let r = resolve_roots(
            &direct.to_string_lossy(),
            &[root.clone()],
            &[root.clone()],
            VOL_RECURSE_FILE_CAP,
            &mut cache,
            &mut warned,
        )
        .unwrap();
        assert_eq!(r.via, "explicit");
        assert_eq!(r.path, direct);

        // 缺失的显式路径（带子目录与 .bf）：记录 explicit 并按主干回退到根直拼。
        let missing = root.join("sub").join("stem.bf");
        let (mut cache2, mut warned2) = fresh_cache();
        let r2 = resolve_roots(
            &missing.to_string_lossy(),
            &[root.clone()],
            &[root.clone()],
            VOL_RECURSE_FILE_CAP,
            &mut cache2,
            &mut warned2,
        )
        .unwrap();
        assert_eq!(r2.via, "direct");
        assert_eq!(r2.path, direct);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recursion_cap_failure_is_explained() {
        let root = temp_dir("cap");
        for i in 0..3 {
            write_bf(&root, &format!("f{i}.bf"));
        }
        let (mut cache, mut warned) = fresh_cache();
        // 极小上限：3 个文件即截断（cap=2）。
        let err = resolve_roots(
            "ghost",
            &[root.clone()],
            &[root.clone()],
            2,
            &mut cache,
            &mut warned,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("超上限"), "{msg}");
        assert!(msg.contains("ghost"), "{msg}");
        assert!(msg.contains(&root.display().to_string()), "{msg}");
        // 截断的索引不得缓存（complete=false）。
        assert!(!cache.contains_key(&root));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn non_bf_files_are_ignored_and_missing_fails_fast() {
        let root = temp_dir("ext");
        fs::write(root.join("data.txt"), b"not a bf").unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub").join("data.bin"), b"x").unwrap();
        let (mut cache, mut warned) = fresh_cache();
        let err = resolve_roots(
            "data",
            &[root.clone()],
            &[root.clone()],
            VOL_RECURSE_FILE_CAP,
            &mut cache,
            &mut warned,
        )
        .unwrap_err();
        assert!(err.to_string().contains("volume not found: data"));
        let _ = fs::remove_dir_all(&root);
    }

    /// 真实 FFI 入口：config bf_dir 指向“只含嵌套子目录”的根，
    /// sf_media_open 必须递归命中并打印 via=recursive。
    #[test]
    fn ffi_nested_bf_dir_resolves_recursive() {
        let root = temp_dir("ffi_nested");
        let nested = root.join("models").join("glb").join("journey");
        fs::create_dir_all(&nested).unwrap();
        let tag = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let vol = format!("zz_ffi_rec_{tag}");
        write_bf(&nested, &format!("{vol}.bf"));

        let dir = root.to_string_lossy().into_owned();
        assert_eq!(
            sf_media_add_search_dir(dir.as_ptr(), dir.len()),
            0
        );
        let h = sf_media_open(vol.as_ptr(), vol.len());
        assert_ne!(h, 0, "nested volume should open: {}", last_err());
        let _ = fs::remove_dir_all(&root);
    }

    /// 真实 FFI 入口：bf_dir 根直接放卷，必须仍是 via=direct（旧行为不变）。
    #[test]
    fn ffi_root_bf_dir_resolves_direct() {
        let root = temp_dir("ffi_direct");
        let tag = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let vol = format!("zz_ffi_dir_{tag}");
        write_bf(&root, &format!("{vol}.bf"));

        let dir = root.to_string_lossy().into_owned();
        assert_eq!(
            sf_media_add_search_dir(dir.as_ptr(), dir.len()),
            0
        );
        let h = sf_media_open(vol.as_ptr(), vol.len());
        assert_ne!(h, 0, "root volume should open: {}", last_err());
        let _ = fs::remove_dir_all(&root);
    }
}
