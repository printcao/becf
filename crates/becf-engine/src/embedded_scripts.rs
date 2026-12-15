//! 运行期脚本内嵌存储：优先从 mainstream.dll 的 `BECFSCR1` 尾块读取
//! `BECFPKG1` 脚本发布包，按项目相对路径（如 `scripts/plane.cs`）取产物。
//!
//! 设计口径（2026-12-13，全局打包规则）：
//! * 正式包不再带 `scripts/` 源码或独立脚本 DLL；所有脚本在打包期编译后
//!   由 `bfpack embed-scripts` 写进 mainstream.dll 尾块。
//! * 本模块只负责「定位 DLL → 剥尾块 → 解析 BECFPKG1 → 按路径取字节」，
//!   具体语言产物的反序列化/执行在 [`crate::scene_runtime`] 完成。
//! * 尾块缺失/损坏时不 panic：返回 `None`，调用方回退磁盘加载（编辑器/
//!   开发工程仍可直接读源码）。
//! * 测试可用 [`set_override`] 注入一个内存包，无需真的写 DLL。

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use becf_script::scriptpkg::{self, ScriptPackage};
use becf_script::scripttail;

/// 一次命中的内嵌脚本产物。
#[derive(Clone, Debug)]
pub struct EmbeddedScript {
    /// 规范化后的项目相对路径键（`scripts/plane.cs`）。
    pub key: String,
    /// 调用方原始请求键（可能是旧打包改写后的 `scripts/plane.dll`）。
    pub requested: String,
    /// 语言：`becf` / `lua` / `python` / `csharp`。
    pub lang: String,
    /// 产物字节（BECF 字节码 / LUABE / PYBE / C# 程序集 PE）。
    pub bytes: Vec<u8>,
}

/// 进程级缓存：`None` 表示已尝试但没有可用尾块（或解析失败）。
static PACKAGE: OnceLock<Option<ScriptPackage>> = OnceLock::new();

/// 测试用线程局部覆盖（优先级高于真实 DLL 尾块）。
thread_local! {
    static OVERRIDE: RefCell<Option<ScriptPackage>> = const { RefCell::new(None) };
}

/// 显式指定 mainstream.dll 路径（测试/特殊宿主）；优先级高于自动定位。
static DLL_PATH_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// 注入一个内存脚本包（仅当前线程）。传 `None` 清除。
pub fn set_override(pkg: Option<ScriptPackage>) {
    OVERRIDE.with(|c| *c.borrow_mut() = pkg);
}

/// 显式指定要读取尾块的 DLL 路径（进程级，测试用）。
pub fn set_dll_path(path: impl Into<PathBuf>) {
    let _ = DLL_PATH_OVERRIDE.set(path.into());
}

/// 清除进程级 DLL 路径覆盖（测试用）。
pub fn clear_dll_path_override() {
    // OnceLock 不可重置；测试通过 set_dll_path 覆盖即可，这里保留接口语义。
}

/// 定位承载本引擎的 mainstream.dll。
///
/// 优先级：
/// 1. 环境变量 `BECF_SCRIPT_DLL`；
/// 2. 进程级测试覆盖 [`set_dll_path`]；
/// 3. `GetModuleHandleExW(FROM_ADDRESS)` 取本 crate 函数所在模块
///    （引擎静态链入 mainstream.dll 时即该 DLL）；
/// 4. 当前可执行文件目录下的 `mainstream.dll`；
/// 5. 当前工作目录下的 `mainstream.dll`。
pub fn locate_dll() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BECF_SCRIPT_DLL") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(p) = DLL_PATH_OVERRIDE.get() {
        if p.is_file() {
            return Some(p.clone());
        }
    }

    #[cfg(windows)]
    {
        if let Some(p) = module_path_of_current_fn() {
            if p.is_file() {
                return Some(p);
            }
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join("mainstream.dll");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let cwd_cand = PathBuf::from("mainstream.dll");
    if cwd_cand.is_file() {
        return Some(cwd_cand);
    }
    None
}

#[cfg(windows)]
fn module_path_of_current_fn() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleExW(
            flags: u32,
            module_name: *const u16,
            module: *mut *mut core::ffi::c_void,
        ) -> i32;
        fn GetModuleFileNameW(
            module: *mut core::ffi::c_void,
            filename: *mut u16,
            size: u32,
        ) -> u32;
    }

    // GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | UNCHANGED_REFCOUNT
    const FLAGS: u32 = 0x0000_0004 | 0x0000_0002;

    // 取本函数地址作为“当前模块内地址”。
    let addr = module_path_of_current_fn as *const () as *const core::ffi::c_void;
    let mut hmod: *mut core::ffi::c_void = std::ptr::null_mut();
    let ok = unsafe { GetModuleHandleExW(FLAGS, addr as *const u16, &mut hmod) };
    if ok == 0 || hmod.is_null() {
        return None;
    }

    let mut buf = vec![0u16; 32768];
    let len = unsafe { GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 {
        return None;
    }
    let path = OsString::from_wide(&buf[..len as usize]);
    Some(PathBuf::from(path))
}

/// 读取并解析当前 DLL 的脚本包（进程级缓存；失败只记录一次）。
fn package() -> Option<ScriptPackage> {
    if let Some(p) = OVERRIDE.with(|c| c.borrow().clone()) {
        return Some(p);
    }
    PACKAGE
        .get_or_init(|| {
            let dll = locate_dll()?;
            let data = match std::fs::read(&dll) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("[scripts] 读取脚本 DLL 失败 {}：{e}", dll.display());
                    return None;
                }
            };
            let payload = match scripttail::read_tail(&data) {
                Ok(Some(p)) => p,
                Ok(None) => return None,
                Err(e) => {
                    eprintln!("[scripts] mainstream.dll 尾块损坏：{e}（回退磁盘脚本）");
                    return None;
                }
            };
            match scriptpkg::parse_package(&payload) {
                Ok(pkg) => {
                    eprintln!(
                        "[scripts] embedded={} bytes={} dll={}",
                        pkg.entries.len(),
                        pkg.payload_bytes(),
                        dll.file_name().and_then(|s| s.to_str()).unwrap_or("mainstream.dll")
                    );
                    Some(pkg)
                }
                Err(e) => {
                    eprintln!("[scripts] BECFPKG1 解析失败：{e}（回退磁盘脚本）");
                    None
                }
            }
        })
        .clone()
}

/// 旧打包流程会把 C# 场景引用从 `scripts/x.cs` 改写成预编译的
/// `scripts/x.dll`；而 BECFPKG1 清单按**源码相对路径** `scripts/x.cs` 索引。
/// 这里把 `.dll` 请求别名回 `.cs` 源键，使旧场景在「无 scripts/ 目录」的
/// 正式包里也能从尾块取到 C# 程序集。仅对 `.dll` 生效（其它语言无预编译 DLL）。
fn cs_source_alias(key: &str) -> Option<String> {
    let lower = key.to_ascii_lowercase();
    let stem = lower.strip_suffix(".dll")?;
    // 避免把目录名里的 ".dll" 之类误判；只替换最后一个扩展名。
    if stem.is_empty() || stem.ends_with('/') {
        return None;
    }
    Some(format!("{stem}.cs"))
}

fn hit(pkg: &ScriptPackage, requested: &str, key: &str) -> Option<EmbeddedScript> {
    let entry = pkg.entry(key)?;
    let bytes = pkg.payload(key)?.to_vec();
    Some(EmbeddedScript {
        key: key.to_string(),
        requested: requested.to_string(),
        lang: entry.lang.clone(),
        bytes,
    })
}

/// 按项目相对路径取内嵌脚本；未命中/无尾块返回 `None`（调用方回退磁盘）。
///
/// 查找顺序：规范化原键 → （C# 旧 `.dll` 引用）别名 `.cs` 源键。
pub fn lookup(path: &str) -> Option<EmbeddedScript> {
    let key = scriptpkg::normalize_key(path).ok()?;
    let pkg = package()?;
    if let Some(found) = hit(&pkg, &key, &key) {
        return Some(found);
    }
    if let Some(src_key) = cs_source_alias(&key) {
        if let Some(found) = hit(&pkg, &key, &src_key) {
            return Some(found);
        }
    }
    None
}

/// 当前已加载包的条目数与产物字节数（启动摘要用；无包返回 0）。
pub fn summary() -> (usize, u64) {
    match package() {
        Some(p) => (p.entries.len(), p.payload_bytes()),
        None => (0, 0),
    }
}

/// 显式触发尾块读取/解析并缓存（进程级 OnceLock）。
///
/// 宿主在扫描场景清单（`runlog::inventory`）之前调用一次，保证清单阶段的
/// `lookup` 与后续 `SceneRuntime::play` 看到同一份已就绪的内嵌注册表，
/// 避免“清单扫描时尾块尚未装填 → 误判 file_missing”。返回是否成功加载到包。
pub fn preload() -> bool {
    package().is_some()
}

/// 仅供测试：直接从一段 BECFPKG1 字节解析（不经过 DLL）。
pub fn parse_package_bytes(bytes: &[u8]) -> Result<ScriptPackage, String> {
    scriptpkg::parse_package(bytes)
}

/// 供测试/外部工具：把任意 DLL 字节的尾块剥出并解析。
pub fn package_from_dll_bytes(dll: &[u8]) -> Result<Option<ScriptPackage>, String> {
    match scripttail::read_tail(dll) {
        Ok(Some(payload)) => Ok(Some(scriptpkg::parse_package(&payload)?)),
        Ok(None) => Ok(None),
        Err(e) => Err(e.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use becf_script::scriptpkg::{ScriptEntry, ScriptLang};

    fn sample_pkg() -> ScriptPackage {
        let entries = vec![
            ScriptEntry::new("scripts/a.becf", ScriptLang::Becf, b"BCF".to_vec()),
            ScriptEntry::new("scripts/b.cs", ScriptLang::CSharp, b"PE".to_vec()),
        ];
        let bytes = scriptpkg::build_package(&entries).unwrap();
        scriptpkg::parse_package(&bytes).unwrap()
    }

    #[test]
    fn override_lookup_normalizes_key() {
        set_override(Some(sample_pkg()));
        let hit = lookup("scripts\\a.becf").expect("应命中");
        assert_eq!(hit.key, "scripts/a.becf");
        assert_eq!(hit.lang, "becf");
        assert_eq!(hit.bytes, b"BCF");

        let cs = lookup("./scripts/b.cs").unwrap();
        assert_eq!(cs.lang, "csharp");
        assert_eq!(cs.bytes, b"PE");
        assert_eq!(cs.requested, "scripts/b.cs");

        assert!(lookup("scripts/missing.lua").is_none());
        set_override(None);
    }

    #[test]
    fn dll_request_aliases_to_cs_source_key() {
        set_override(Some(sample_pkg()));
        // 旧打包把场景引用改写成 scripts/b.dll；尾块按 scripts/b.cs 索引。
        let hit = lookup("scripts/b.dll").expect("dll 应别名到 cs 内嵌产物");
        assert_eq!(hit.key, "scripts/b.cs");
        assert_eq!(hit.requested, "scripts/b.dll");
        assert_eq!(hit.lang, "csharp");
        assert_eq!(hit.bytes, b"PE");

        // 非 C# 的 .dll 不做别名（没有对应 .cs 条目时仍为 None）。
        assert!(lookup("scripts/a.dll").is_none());
        set_override(None);
    }

    #[test]
    fn dll_tail_roundtrip_via_helper() {
        let pkg_bytes = scriptpkg::build_package(&[ScriptEntry::new(
            "scripts/x.lua",
            ScriptLang::Lua,
            b"LUABE".to_vec(),
        )])
        .unwrap();
        let dll = scripttail::append_tail(b"MZfake", &pkg_bytes);
        let parsed = package_from_dll_bytes(&dll).unwrap().unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.payload("scripts/x.lua"), Some(&b"LUABE"[..]));
    }
}
