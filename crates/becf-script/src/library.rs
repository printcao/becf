//! BECF 脚本库容器与运行期解析。
//!
//! 容器 `BECFLIB1`：
//! magic(8) | abi u32 | name str | version str | source_sha256[32] | flags u32 |
//! import_count u32 + imports[str] | symbol_count u32 + symbols[...] |
//! bytecode_len u32 + BECFBC 字节码。
//!
//! `bfpack` 生成的 `BECFLIBS` 是多个 `BECFLIB1` 的长度前缀打包：
//! magic(8) | abi u32 | count u32 | name str | lib_len u32 | lib_bytes。

use crate::compiler::{compile_library_source, CompileOptions, CompiledModule, Program};
use crate::container::sha256;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const LIB_MAGIC: &[u8; 8] = b"BECFLIB1";
pub const PACK_MAGIC: &[u8; 8] = b"BECFLIBS";
pub const LIB_ABI: u32 = 1;
pub const FLAG_STRIPPED: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolKind {
    Func = 1,
    Let = 2,
}

impl SymbolKind {
    fn from_u8(v: u8) -> Result<Self, String> {
        match v {
            1 => Ok(Self::Func),
            2 => Ok(Self::Let),
            other => Err(format!("未知库符号类型 {other}")),
        }
    }
}

#[derive(Clone, Debug)]
pub struct LibSymbol {
    pub name: String,
    pub kind: SymbolKind,
    pub source_file: String,
    pub line: u32,
    pub col: u32,
    pub index: u32,
}

#[derive(Clone, Debug, Default)]
pub struct LibManifest {
    pub name: String,
    pub version: String,
    pub source_sha256: [u8; 32],
    pub flags: u32,
    pub imports: Vec<String>,
    pub symbols: Vec<LibSymbol>,
}

#[derive(Clone, Debug)]
pub struct LoadedLibrary {
    pub manifest: LibManifest,
    pub program: Program,
    pub source: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LibraryError {
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub msg: String,
}

impl LibraryError {
    pub fn new(file: impl Into<String>, line: u32, col: u32, msg: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            line,
            col,
            msg: msg.into(),
        }
    }
}

impl std::fmt::Display for LibraryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}: {}", self.file, self.line, self.col, self.msg)
    }
}

impl std::error::Error for LibraryError {}

pub trait LibraryResolver {
    fn resolve(
        &mut self,
        name: &str,
        version: Option<&str>,
        expected_abi: u32,
        line: u32,
        col: u32,
    ) -> Result<LoadedLibrary, LibraryError>;
}

fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_str(out: &mut Vec<u8>, s: &str) {
    put_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}
fn get_u8(b: &[u8], at: &mut usize) -> Result<u8, String> {
    let v = *b.get(*at).ok_or_else(|| "BECFLIB 越界：u8".to_string())?;
    *at += 1;
    Ok(v)
}
fn get_u32(b: &[u8], at: &mut usize) -> Result<u32, String> {
    if *at + 4 > b.len() {
        return Err("BECFLIB 越界：u32".into());
    }
    let v = u32::from_le_bytes([b[*at], b[*at + 1], b[*at + 2], b[*at + 3]]);
    *at += 4;
    Ok(v)
}
fn get_str(b: &[u8], at: &mut usize) -> Result<String, String> {
    let n = get_u32(b, at)? as usize;
    if *at + n > b.len() {
        return Err("BECFLIB 越界：string".into());
    }
    let s = std::str::from_utf8(&b[*at..*at + n])
        .map_err(|e| format!("BECFLIB 字符串不是 UTF-8：{e}"))?
        .to_string();
    *at += n;
    Ok(s)
}

pub fn encode_library(
    name: &str,
    version: &str,
    source: &str,
    program: &Program,
    imports: &[String],
    symbols: &[LibSymbol],
    strip: bool,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    out.extend_from_slice(LIB_MAGIC);
    put_u32(&mut out, LIB_ABI);
    put_str(&mut out, name);
    put_str(&mut out, version);
    out.extend_from_slice(&sha256(source.as_bytes()));
    put_u32(&mut out, if strip { FLAG_STRIPPED } else { 0 });

    put_u32(&mut out, imports.len() as u32);
    for spec in imports {
        put_str(&mut out, spec);
    }

    put_u32(&mut out, symbols.len() as u32);
    for s in symbols {
        put_u8(&mut out, s.kind as u8);
        put_str(&mut out, &s.name);
        put_str(&mut out, &s.source_file);
        put_u32(&mut out, s.line);
        put_u32(&mut out, s.col);
        put_u32(&mut out, s.index);
    }

    let bytecode = program.to_bytes(strip)?;
    put_u32(&mut out, bytecode.len() as u32);
    out.extend_from_slice(&bytecode);
    Ok(out)
}

pub fn decode_library(bytes: &[u8]) -> Result<LoadedLibrary, String> {
    if bytes.len() < 8 + 4 || &bytes[..8] != LIB_MAGIC {
        return Err("BECFLIB 魔数错误（不是 BECFLIB1 容器）".into());
    }
    let mut at = 8;
    let abi = get_u32(bytes, &mut at)?;
    if abi != LIB_ABI {
        return Err(format!("BECFLIB ABI 不匹配：期望 {LIB_ABI}，实际 {abi}"));
    }
    let name = get_str(bytes, &mut at)?;
    let version = get_str(bytes, &mut at)?;
    if at + 32 > bytes.len() {
        return Err("BECFLIB 越界：source_sha256".into());
    }
    let mut source_sha256 = [0u8; 32];
    source_sha256.copy_from_slice(&bytes[at..at + 32]);
    at += 32;
    let flags = get_u32(bytes, &mut at)?;

    let import_count = get_u32(bytes, &mut at)? as usize;
    let mut imports = Vec::with_capacity(import_count);
    for _ in 0..import_count {
        imports.push(get_str(bytes, &mut at)?);
    }

    let symbol_count = get_u32(bytes, &mut at)? as usize;
    let mut symbols = Vec::with_capacity(symbol_count);
    for _ in 0..symbol_count {
        let kind = SymbolKind::from_u8(get_u8(bytes, &mut at)?)?;
        let sym_name = get_str(bytes, &mut at)?;
        let source_file = get_str(bytes, &mut at)?;
        let line = get_u32(bytes, &mut at)?;
        let col = get_u32(bytes, &mut at)?;
        let index = get_u32(bytes, &mut at)?;
        symbols.push(LibSymbol {
            name: sym_name,
            kind,
            source_file,
            line,
            col,
            index,
        });
    }

    let bytecode_len = get_u32(bytes, &mut at)? as usize;
    if at + bytecode_len > bytes.len() {
        return Err("BECFLIB 越界：bytecode".into());
    }
    let program = Program::from_bytes(&bytes[at..at + bytecode_len])?;
    if at + bytecode_len != bytes.len() {
        return Err("BECFLIB 尾部存在多余字节".into());
    }

    Ok(LoadedLibrary {
        manifest: LibManifest {
            name,
            version,
            source_sha256,
            flags,
            imports,
            symbols,
        },
        program,
        source: None,
    })
}

pub fn pack_libraries(libs: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(PACK_MAGIC);
    put_u32(&mut out, LIB_ABI);
    put_u32(&mut out, libs.len() as u32);
    for (name, bytes) in libs {
        put_str(&mut out, name);
        put_u32(&mut out, bytes.len() as u32);
        out.extend_from_slice(bytes);
    }
    out
}

pub fn unpack_libraries(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    if bytes.len() < 12 || &bytes[..8] != PACK_MAGIC {
        return Err("BECFLIBS 魔数错误".into());
    }
    let mut at = 8;
    let abi = get_u32(bytes, &mut at)?;
    if abi != LIB_ABI {
        return Err(format!("BECFLIBS ABI 不匹配：期望 {LIB_ABI}，实际 {abi}"));
    }
    let count = get_u32(bytes, &mut at)? as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let name = get_str(bytes, &mut at)?;
        let len = get_u32(bytes, &mut at)? as usize;
        if at + len > bytes.len() {
            return Err("BECFLIBS 越界：库字节".into());
        }
        out.push((name, bytes[at..at + len].to_vec()));
        at += len;
    }
    if at != bytes.len() {
        return Err("BECFLIBS 尾部存在多余字节".into());
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibrarySourceMode {
    Dll,
    File,
    Source,
}

impl LibrarySourceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dll => "dll",
            Self::File => "file",
            Self::Source => "source",
        }
    }
}

static SESSION_MODE: OnceLock<Mutex<Option<LibrarySourceMode>>> = OnceLock::new();

/// 查找仓库根（包含 `Cargo.toml` 与 `crates/` 的目录）。
/// 优先级：`BECF_REPO_ROOT` → 当前工作目录及祖先 → 可执行文件目录及祖先。
pub fn find_repo_root() -> PathBuf {
    if let Ok(p) = std::env::var("BECF_REPO_ROOT") {
        let p = PathBuf::from(p);
        if p.join("Cargo.toml").is_file() && p.join("crates").is_dir() {
            return p;
        }
    }

    let mut starts = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            starts.push(dir.to_path_buf());
        }
    }

    for start in starts {
        let mut cur = Some(start.as_path());
        while let Some(dir) = cur {
            if dir.join("Cargo.toml").is_file() && dir.join("crates").is_dir() {
                return dir.to_path_buf();
            }
            cur = dir.parent();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn session_source_mode() -> Option<LibrarySourceMode> {
    SESSION_MODE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn set_session_source_mode(mode: LibrarySourceMode) {
    let mut g = SESSION_MODE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(old) = *g {
        if old != mode {
            // 同一会话只允许一种来源；不静默切换。
            eprintln!("[lib] source conflict old={} new={}", old.as_str(), mode.as_str());
        }
    } else {
        *g = Some(mode);
    }
}

/// 开发期文件/源码解析器。release 由 DLL 解析器接管。
pub struct FileLibraryResolver {
    base: PathBuf,
    mode: LibrarySourceMode,
    active: Vec<String>,
}

impl FileLibraryResolver {
    pub fn new(base: impl Into<PathBuf>) -> Self {
        let base = base.into();
        let lib_dir = base.join("libs");
        let mode = if std::env::var("BECF_LIB_SOURCE").as_deref() == Ok("dll") {
            LibrarySourceMode::Dll
        } else if std::env::var("BECF_LIB_SOURCE").as_deref() == Ok("source") {
            LibrarySourceMode::Source
        } else if std::env::var("BECF_LIB_SOURCE").as_deref() == Ok("file") {
            LibrarySourceMode::File
        } else if cfg!(debug_assertions)
            && lib_dir.read_dir().map(|it| {
                it.flatten().any(|e| {
                    e.path()
                        .extension()
                        .and_then(|x| x.to_str())
                        .map(|x| x.eq_ignore_ascii_case("becflib"))
                        .unwrap_or(false)
                })
            }).unwrap_or(false)
        {
            LibrarySourceMode::File
        } else if cfg!(debug_assertions)
            && lib_dir.read_dir().map(|it| {
                it.flatten().any(|e| {
                    e.path()
                        .extension()
                        .and_then(|x| x.to_str())
                        .map(|x| x.eq_ignore_ascii_case("becf"))
                        .unwrap_or(false)
                })
            }).unwrap_or(false)
        {
            LibrarySourceMode::Source
        } else if cfg!(debug_assertions) {
            LibrarySourceMode::File
        } else {
            LibrarySourceMode::Dll
        };
        let mode = session_source_mode().unwrap_or(mode);
        Self {
            base,
            mode,
            active: Vec::new(),
        }
    }

    pub fn mode(&self) -> LibrarySourceMode {
        self.mode
    }

    fn lib_dir(&self) -> PathBuf {
        self.base.join("libs")
    }

    fn find_file(&self, name: &str) -> Option<PathBuf> {
        let dir = self.lib_dir();
        // 命名口径：库名就是文件名，只认 `dr.<sub>`，不做 `lib_` 前缀别名。
        let stems = [name.to_string()];
        for stem in &stems {
            let direct = dir.join(format!("{stem}.becflib"));
            if direct.is_file() {
                return Some(direct);
            }
            let direct_source = dir.join(format!("{stem}.becf"));
            if direct_source.is_file() {
                return Some(direct_source);
            }
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                if stems.iter().any(|candidate| candidate == stem) && path.is_file() {
                    return Some(path);
                }
            }
        }
        None
    }
}

impl LibraryResolver for FileLibraryResolver {
    fn resolve(
        &mut self,
        name: &str,
        version: Option<&str>,
        expected_abi: u32,
        line: u32,
        col: u32,
    ) -> Result<LoadedLibrary, LibraryError> {
        let key = match version {
            Some(v) => format!("{name}@{v}"),
            None => name.to_string(),
        };
        if self.active.contains(&key) {
            return Err(LibraryError::new(
                "import",
                line,
                col,
                format!("检测到库循环依赖：{} -> {}", self.active.join(" -> "), key),
            ));
        }
        set_session_source_mode(self.mode);

        if self.mode == LibrarySourceMode::Dll {
            return DllLibraryResolver::resolve_name(name, version, expected_abi, line, col);
        }

        let path = self.find_file(name).ok_or_else(|| {
            LibraryError::new(
                "import",
                line,
                col,
                format!("找不到库 {key}（dev 目录：{}）", self.lib_dir().display()),
            )
        })?;
        let bytes = std::fs::read(&path).map_err(|e| {
            LibraryError::new(path.display().to_string(), line, col, format!("读取失败：{e}"))
        })?;

        if path.extension().and_then(|x| x.to_str()).map(|x| x.eq_ignore_ascii_case("becflib")).unwrap_or(false) {
            let lib = decode_library(&bytes).map_err(|e| {
                LibraryError::new(path.display().to_string(), line, col, e)
            })?;
            if lib.manifest.abi() != expected_abi {
                return Err(LibraryError::new(
                    path.display().to_string(),
                    line,
                    col,
                    format!(
                        "库 ABI 不匹配：import 期望 {expected_abi}，库为 {}",
                        lib.manifest.abi()
                    ),
                ));
            }
            println!(
                "[lib] source=file name={} abi={} path={}",
                lib.manifest.name,
                lib.manifest.abi(),
                path.display()
            );
            return Ok(lib);
        }

        let source = String::from_utf8(bytes).map_err(|e| {
            LibraryError::new(path.display().to_string(), line, col, format!("源码不是 UTF-8：{e}"))
        })?;
        self.active.push(key.clone());
        let mut opts = CompileOptions::library(
            name,
            version.unwrap_or("1"),
            &path.display().to_string(),
            expected_abi,
        );
        opts.resolver = Some(self);
        let compiled: CompiledModule = compile_library_source(&source, opts).map_err(|errs| {
            let e = errs.into_iter().next().unwrap_or_else(|| {
                crate::compiler::ScriptError { line: 0, col: 0, msg: "未知编译错误".into() }
            });
            LibraryError::new(path.display().to_string(), e.line, e.col, e.msg)
        })?;
        self.active.pop();
        println!("[lib] source=source name={name} abi={expected_abi} path={}", path.display());
        Ok(LoadedLibrary {
            manifest: LibManifest {
                name: name.to_string(),
                version: version.unwrap_or("1").to_string(),
                source_sha256: sha256(source.as_bytes()),
                flags: 0,
                imports: compiled.imports.iter().map(|i| i.spec.clone()).collect(),
                symbols: compiled
                    .exports
                    .iter()
                    .map(|e| LibSymbol {
                        name: e.name.clone(),
                        kind: if e.kind == crate::ast::ExportKind::Func {
                            SymbolKind::Func
                        } else {
                            SymbolKind::Let
                        },
                        source_file: path.display().to_string(),
                        line: e.line,
                        col: e.col,
                        index: e.index.unwrap_or(0) as u32,
                    })
                    .collect(),
            },
            program: compiled.program,
            source: Some(source),
        })
    }
}

impl LibManifest {
    pub fn abi(&self) -> u32 {
        // ABI 不单独落字段时，容器头固定 LIB_ABI；decode 已校验。
        LIB_ABI
    }
}

/// release 运行期：从 Secondaryflow.dll 内嵌 BECFLIBS 取库。
pub struct DllLibraryResolver;

impl DllLibraryResolver {
    #[cfg(windows)]
    pub fn resolve_name(
        name: &str,
        version: Option<&str>,
        expected_abi: u32,
        line: u32,
        col: u32,
    ) -> Result<LoadedLibrary, LibraryError> {
        use std::ffi::CString;
        #[link(name = "kernel32")]
        extern "system" {
            fn LoadLibraryA(name: *const u8) -> *mut std::ffi::c_void;
            fn GetProcAddress(handle: *mut std::ffi::c_void, name: *const u8) -> *const std::ffi::c_void;
        }

        unsafe {
            let dll = CString::new("Secondaryflow.dll").unwrap();
            let handle = LoadLibraryA(dll.as_ptr() as *const u8);
            if handle.is_null() {
                return Err(LibraryError::new(
                    "Secondaryflow.dll",
                    line,
                    col,
                    "无法加载 Secondaryflow.dll，release 库来源不可用",
                ));
            }
            let proc = GetProcAddress(handle, b"sf_lib_open\0".as_ptr() as *const u8);
            if proc.is_null() {
                return Err(LibraryError::new(
                    "Secondaryflow.dll",
                    line,
                    col,
                    "Secondaryflow.dll 未导出 sf_lib_open",
                ));
            }
            let open: extern "C" fn(*const u8, *mut u32) -> *const u8 =
                std::mem::transmute(proc);
            let cname = CString::new(name).unwrap();
            let mut len = 0u32;
            let ptr = open(cname.as_ptr() as *const u8, &mut len);
            if ptr.is_null() || len == 0 {
                return Err(LibraryError::new(
                    "Secondaryflow.dll",
                    line,
                    col,
                    format!("DLL 内嵌库不存在：{name}"),
                ));
            }
            let bytes = std::slice::from_raw_parts(ptr, len as usize);
            let lib = decode_library(bytes).map_err(|e| {
                LibraryError::new("Secondaryflow.dll", line, col, e)
            })?;
            if lib.manifest.abi() != expected_abi {
                return Err(LibraryError::new(
                    "Secondaryflow.dll",
                    line,
                    col,
                    format!("库 ABI 不匹配：期望 {expected_abi}，实际 {}", lib.manifest.abi()),
                ));
            }
            if let Some(v) = version {
                if lib.manifest.version != v {
                    return Err(LibraryError::new(
                        "Secondaryflow.dll",
                        line,
                        col,
                        format!("库版本不匹配：期望 {v}，实际 {}", lib.manifest.version),
                    ));
                }
            }
            set_session_source_mode(LibrarySourceMode::Dll);
            println!(
                "[lib] source=dll name={} abi={} version={}",
                lib.manifest.name, lib.manifest.abi(), lib.manifest.version
            );
            Ok(lib)
        }
    }

    #[cfg(not(windows))]
    pub fn resolve_name(
        _name: &str,
        _version: Option<&str>,
        _expected_abi: u32,
        line: u32,
        col: u32,
    ) -> Result<LoadedLibrary, LibraryError> {
        Err(LibraryError::new(
            "Secondaryflow.dll",
            line,
            col,
            "DLL 库解析仅支持 Windows",
        ))
    }
}

impl LibraryResolver for DllLibraryResolver {
    fn resolve(
        &mut self,
        name: &str,
        version: Option<&str>,
        expected_abi: u32,
        line: u32,
        col: u32,
    ) -> Result<LoadedLibrary, LibraryError> {
        Self::resolve_name(name, version, expected_abi, line, col)
    }
}

/// 编译期递归解析器：先查文件，再查 DLL。用于 `becfbc --lib`。
pub struct CliLibraryResolver {
    file: FileLibraryResolver,
    dll: DllLibraryResolver,
    prefer_dll: bool,
}

impl CliLibraryResolver {
    pub fn new(base: impl Into<PathBuf>, prefer_dll: bool) -> Self {
        Self {
            file: FileLibraryResolver::new(base),
            dll: DllLibraryResolver,
            prefer_dll,
        }
    }
}

impl LibraryResolver for CliLibraryResolver {
    fn resolve(
        &mut self,
        name: &str,
        version: Option<&str>,
        expected_abi: u32,
        line: u32,
        col: u32,
    ) -> Result<LoadedLibrary, LibraryError> {
        if self.prefer_dll {
            self.dll.resolve(name, version, expected_abi, line, col)
        } else {
            self.file.resolve(name, version, expected_abi, line, col)
        }
    }
}

/// 检查同一编译单元内的重复导出。
pub fn check_duplicate_exports(
    source_name: &str,
    module: &crate::ast::Module,
) -> Result<(), LibraryError> {
    let mut seen = HashSet::new();
    for e in &module.exports {
        if !seen.insert(e.name.clone()) {
            return Err(LibraryError::new(
                source_name,
                e.line,
                e.col,
                format!("重复导出符号 {}", e.name),
            ));
        }
    }
    Ok(())
}

/// 供引擎脚本注册表使用：按当前会话来源解析。
pub fn resolve_for_engine(
    base: &Path,
    name: &str,
    version: Option<&str>,
    expected_abi: u32,
    line: u32,
    col: u32,
) -> Result<LoadedLibrary, LibraryError> {
    let mode = session_source_mode().unwrap_or_else(|| {
        if cfg!(debug_assertions) {
            LibrarySourceMode::File
        } else {
            LibrarySourceMode::Dll
        }
    });
    match mode {
        LibrarySourceMode::Dll => {
            DllLibraryResolver::resolve_name(name, version, expected_abi, line, col)
        }
        LibrarySourceMode::File | LibrarySourceMode::Source => {
            let mut r = FileLibraryResolver::new(base);
            // 强制会话模式，避免构造函数按目录自动切换。
            r.mode = mode;
            r.resolve(name, version, expected_abi, line, col)
        }
    }
}

/// 从已编译模块生成容器符号表。
pub fn symbols_from_compiled(compiled: &CompiledModule, source_file: &str) -> Vec<LibSymbol> {
    compiled
        .exports
        .iter()
        .map(|e| LibSymbol {
            name: e.name.clone(),
            kind: if e.kind == crate::ast::ExportKind::Func {
                SymbolKind::Func
            } else {
                SymbolKind::Let
            },
            source_file: source_file.to_string(),
            line: e.line,
            col: e.col,
            index: e.index.unwrap_or(0) as u32,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::{compile, compile_library_source, CompileOptions};
    use std::collections::HashMap;

    struct MemResolver {
        libs: HashMap<String, LoadedLibrary>,
    }

    impl LibraryResolver for MemResolver {
        fn resolve(
            &mut self,
            name: &str,
            _version: Option<&str>,
            _expected_abi: u32,
            line: u32,
            col: u32,
        ) -> Result<LoadedLibrary, LibraryError> {
            self.libs.get(name).cloned().ok_or_else(|| {
                LibraryError::new("import", line, col, format!("missing {name}"))
            })
        }
    }

    fn empty_lib(name: &str, imports: &[&str]) -> LoadedLibrary {
        LoadedLibrary {
            manifest: LibManifest {
                name: name.to_string(),
                version: "1".into(),
                source_sha256: [0u8; 32],
                flags: 0,
                imports: imports.iter().map(|s| s.to_string()).collect(),
                symbols: vec![],
            },
            program: compile("").unwrap(),
            source: None,
        }
    }

    #[test]
    fn duplicate_export_reports_file_line() {
        let src = "export func foo() { return 1 }\nexport func foo() { return 2 }\n";
        let opts = CompileOptions::library("dup", "1", "dup.becf", LIB_ABI);
        let errs = compile_library_source(src, opts).unwrap_err();
        assert_eq!(errs.len(), 1);
        let msg = &errs[0].msg;
        eprintln!("DUP_EXPORT_ERROR: {msg}");
        assert!(msg.contains("dup.becf:2:"), "实际错误：{msg}");
        assert!(msg.contains("重复导出符号 foo"), "实际错误：{msg}");
    }

    #[test]
    fn cyclic_import_reports_file_line() {
        // 命名口径已统一到 `dr.*`（`lib:` 现在是编译期硬错），
        // 因此环检测用 `dr.a` / `dr.b` 构造，主模块名也取 `dr.a` 才能与依赖键对上。
        let mut resolver = MemResolver {
            libs: HashMap::from([
                ("dr.b".into(), empty_lib("dr.b", &["dr.a"])),
            ]),
        };
        let src = "import \"dr.b\"\nexport func a() { return 1 }\n";
        let mut opts = CompileOptions::library("dr.a", "1", "dr.a.becf", LIB_ABI);
        opts.resolver = Some(&mut resolver);
        let errs = compile_library_source(src, opts).unwrap_err();
        let msg = &errs[0].msg;
        eprintln!("CYCLE_IMPORT_ERROR: {msg}");
        assert!(msg.contains("dr.a.becf:1:"), "实际错误：{msg}");
        assert!(msg.contains("循环依赖"), "实际错误：{msg}");
        assert!(msg.contains("dr.a -> dr.b -> dr.a"), "实际错误：{msg}");
    }

    #[test]
    fn missing_symbol_reports_file_line() {
        let src = "export func a() { return does_not_exist(1) }\n";
        let opts = CompileOptions::library("miss", "1", "miss.becf", LIB_ABI);
        let errs = compile_library_source(src, opts).unwrap_err();
        let msg = &errs[0].msg;
        assert!(msg.contains("miss.becf:1:"), "实际错误：{msg}");
        assert!(msg.contains("找不到符号 does_not_exist"), "实际错误：{msg}");
    }

    #[test]
    fn library_container_roundtrip_and_abi() {
        let src = "export func answer() { return 42 }\nexport let version = 1\n";
        let opts = CompileOptions::library("demo", "1", "demo.becf", LIB_ABI);
        let compiled = compile_library_source(src, opts).unwrap();
        let symbols = symbols_from_compiled(&compiled, "demo.becf");
        let bytes = encode_library(
            "demo",
            "1",
            src,
            &compiled.program,
            &[],
            &symbols,
            false,
        )
        .unwrap();
        assert_eq!(&bytes[..8], LIB_MAGIC);
        let decoded = decode_library(&bytes).unwrap();
        assert_eq!(decoded.manifest.name, "demo");
        assert_eq!(decoded.manifest.abi(), LIB_ABI);
        assert_eq!(decoded.manifest.symbols.len(), 2);
        assert_eq!(decoded.manifest.symbols[0].line, 1);
        assert_eq!(decoded.manifest.symbols[1].line, 2);
    }

    #[test]
    fn abi_mismatch_is_rejected() {
        let src = "export func answer() { return 42 }\n";
        let opts = CompileOptions::library("demo", "1", "demo.becf", LIB_ABI);
        let compiled = compile_library_source(src, opts).unwrap();
        let symbols = symbols_from_compiled(&compiled, "demo.becf");
        let mut bytes =
            encode_library("demo", "1", src, &compiled.program, &[], &symbols, false).unwrap();
        // magic(8) 后第一个 u32 是 ABI；改成 999 模拟旧/新 ABI 不兼容。
        bytes[8..12].copy_from_slice(&999u32.to_le_bytes());
        let err = decode_library(&bytes).unwrap_err();
        assert!(err.contains("ABI 不匹配"), "实际错误：{err}");
        assert!(err.contains("期望 1"), "实际错误：{err}");
        assert!(err.contains("实际 999"), "实际错误：{err}");
    }
}
