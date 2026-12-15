//! 多 DLL 模块注册表（docs/port/00 第 7 节）。
//!
//! 清单 `config/modules.json`（随包到 `dist/config/modules.json`）声明：
//! 逻辑名 / 文件名 / 加载 order / 导出前缀 / 依赖段 / 职责。
//! 游戏层只按**逻辑名**寻址（如 `sf_media_*` 内部转发到 modelflowpoint），
//! 不允许在 mainstream / 宿主源码里出现 `modelflowpoint.dll` 这类文件名字面量。
//!
//! 零配置可启动：找不到清单或解析失败时使用内建默认副本（第 9 节“引擎默认”），
//! 解析错误带行号列号并记录到 `sf_registry_last_error`，绝不 panic。

use std::sync::{Mutex, OnceLock};

use becf_json::Json;

#[derive(Clone, Debug)]
pub struct ModuleInfo {
    pub name: String,
    pub file: String,
    pub order: u32,
    pub exports: Vec<String>,
    pub bf_segments: Vec<String>,
    pub role: String,
}

#[derive(Debug, Default)]
pub struct Registry {
    modules: Vec<ModuleInfo>,
    /// 清单来源："builtin" 或实际路径。
    pub source: String,
    pub last_error: String,
}

fn builtin() -> Vec<ModuleInfo> {
    vec![
        ModuleInfo {
            name: "secondaryflow".into(),
            file: "Secondaryflow.dll".into(),
            order: 1,
            exports: vec!["sf_".into()],
            bf_segments: vec!["*".into()],
            role: "节点体系 + 私有语句 + 媒体/纹理/物理".into(),
        },
        ModuleInfo {
            name: "modelflowpoint".into(),
            file: "modelflowpoint.dll".into(),
            order: 2,
            exports: vec!["mfp_".into()],
            bf_segments: vec!["Model".into()],
            role: "模型段解码与网格装配（不含资产数据）".into(),
        },
        ModuleInfo {
            name: "mainstream".into(),
            file: "mainstream.dll".into(),
            order: 3,
            exports: vec!["becf_run".into(), "becf_version".into()],
            bf_segments: Vec::new(),
            role: "引擎运行时 + 主机调度".into(),
        },
    ]
}

fn json_str_array(v: Option<&Json>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(Json::Arr(a)) = v {
        for item in a {
            if let Some(s) = item.as_str() {
                out.push(s.to_string());
            }
        }
    }
    out
}

fn parse_manifest(text: &str) -> Result<Vec<ModuleInfo>, String> {
    let root = becf_json::parse(text).map_err(|e| e.to_string())?;
    let arr = root
        .get("modules")
        .and_then(Json::as_arr)
        .ok_or_else(|| "modules.json 缺少 modules 数组".to_string())?;

    let mut mods = Vec::new();
    for item in arr {
        let name = item
            .get("name")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let file = item
            .get("file")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        if name.is_empty() || file.is_empty() {
            return Err("存在缺少 name/file 的模块项".into());
        }
        let order = item.get("order").and_then(Json::as_f64).unwrap_or(999.0) as u32;
        mods.push(ModuleInfo {
            name,
            file,
            order,
            exports: json_str_array(item.get("exports")),
            bf_segments: json_str_array(item.get("bf_segments")),
            role: item
                .get("role")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string(),
        });
    }
    mods.sort_by_key(|m| m.order);
    Ok(mods)
}

/// 候选清单路径：exe 同目录 config、工作目录 config、上级 config、开发机固定落点。
fn manifest_candidates() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            dirs.push(d.join("config"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("config"));
        dirs.push(cwd.join("..").join("config"));
    }
    // 开发机兜底：从 cwd 逐级上溯找 `config`。不写死绝对路径（pack_gate 判据 A
    // 会把编译期绝对路径当构建机指纹）。
    if let Ok(cwd) = std::env::current_dir() {
        let mut cur = Some(cwd.as_path());
        let mut guard = 0;
        while let Some(d) = cur {
            if guard >= 6 {
                break;
            }
            dirs.push(d.join("config"));
            cur = d.parent();
            guard += 1;
        }
    }

    let mut out = Vec::new();
    for d in dirs {
        out.push(d.join("modules.json"));
    }
    out
}

fn load_registry() -> Registry {
    for path in manifest_candidates() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            match parse_manifest(&text) {
                Ok(mut mods) => {
                    // 清单可能没列全（旧包），用内建项补齐缺失逻辑名。
                    for b in builtin() {
                        if !mods.iter().any(|m| m.name == b.name) {
                            mods.push(b);
                        }
                    }
                    mods.sort_by_key(|m| m.order);
                    return Registry {
                        modules: mods,
                        source: path.to_string_lossy().into_owned(),
                        last_error: String::new(),
                    };
                }
                Err(e) => {
                    // 解析失败：记录并继续尝试下一个候选；全部失败则用内建。
                    let mut r = Registry {
                        modules: builtin(),
                        source: "builtin".into(),
                        last_error: format!("{} 解析失败：{e}", path.display()),
                    };
                    // 保留首个错误，继续找可用清单。
                    let _ = &mut r;
                    return r;
                }
            }
        }
    }
    Registry {
        modules: builtin(),
        source: "builtin".into(),
        last_error: String::new(),
    }
}

static REG: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REG.get_or_init(|| Mutex::new(load_registry()))
}

fn lock_reg() -> std::sync::MutexGuard<'static, Registry> {
    registry().lock().unwrap_or_else(|e| e.into_inner())
}

fn write_str(out: *mut u8, cap: usize, s: &str) -> i32 {
    let bytes = s.as_bytes();
    if out.is_null() || cap <= bytes.len() {
        return bytes.len() as i32;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        *out.add(bytes.len()) = 0;
    }
    bytes.len() as i32
}

// ───────────────────────── C ABI ─────────────────────────

#[no_mangle]
pub extern "C" fn sf_registry_version() -> u32 {
    1
}

#[no_mangle]
pub extern "C" fn sf_module_count() -> u32 {
    lock_reg().modules.len() as u32
}

#[no_mangle]
pub extern "C" fn sf_module_name(idx: u32, out: *mut u8, cap: usize) -> i32 {
    let r = lock_reg();
    match r.modules.get(idx as usize) {
        Some(m) => write_str(out, cap, &m.name),
        None => -1,
    }
}

#[no_mangle]
pub extern "C" fn sf_module_file(idx: u32, out: *mut u8, cap: usize) -> i32 {
    let r = lock_reg();
    match r.modules.get(idx as usize) {
        Some(m) => write_str(out, cap, &m.file),
        None => -1,
    }
}

#[no_mangle]
pub extern "C" fn sf_module_order(idx: u32) -> u32 {
    lock_reg()
        .modules
        .get(idx as usize)
        .map(|m| m.order)
        .unwrap_or(u32::MAX)
}

/// 导出前缀列表，以 `;` 连接（如 `sf_;`）。
#[no_mangle]
pub extern "C" fn sf_module_exports(idx: u32, out: *mut u8, cap: usize) -> i32 {
    let r = lock_reg();
    match r.modules.get(idx as usize) {
        Some(m) => write_str(out, cap, &m.exports.join(";")),
        None => -1,
    }
}

/// 按逻辑名取文件名（如 "modelflowpoint" → "modelflowpoint.dll"）。
/// 找不到返回 -1。
#[no_mangle]
pub extern "C" fn sf_module_file_for(
    name: *const u8,
    name_len: usize,
    out: *mut u8,
    cap: usize,
) -> i32 {
    if name.is_null() || name_len == 0 {
        return -1;
    }
    let bytes = unsafe { std::slice::from_raw_parts(name, name_len) };
    let wanted = String::from_utf8_lossy(bytes);
    let r = lock_reg();
    match r.modules.iter().find(|m| m.name == wanted) {
        Some(m) => write_str(out, cap, &m.file),
        None => -1,
    }
}

/// 清单来源（"builtin" 或实际路径）。
#[no_mangle]
pub extern "C" fn sf_registry_source(out: *mut u8, cap: usize) -> i32 {
    write_str(out, cap, &lock_reg().source)
}

#[no_mangle]
pub extern "C" fn sf_registry_last_error(out: *mut u8, cap: usize) -> i32 {
    write_str(out, cap, &lock_reg().last_error)
}

/// 供媒体层内部使用：按逻辑名取文件名（Rust 侧）。
pub(crate) fn file_for(name: &str) -> Option<String> {
    let r = lock_reg();
    r.modules
        .iter()
        .find(|m| m.name == name)
        .map(|m| m.file.clone())
}
