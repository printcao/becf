//! BECFPKG1：按**项目相对路径**索引的全脚本发布包。
//!
//! 设计口径（2026-12-13，全局打包规则）：
//! * 一个项目的全部脚本在打包期编译，产物按原项目相对路径（如 `scripts/plane.cs`）
//!   索引，运行期从 mainstream.dll 尾块（见 [`crate::scripttail`]）取出后直接执行；
//! * BECF → 字节码（`.becfbc`，strip 调试信息）；
//! * Lua  → LUABE 容器（`LUABE01`，body 为源码载荷时置 SUBSET，运行期
//!   `LuaScript::compile_body` 自动识别真字节码/源码）；
//! * Python → PYBE 容器（`PYBE01`，ABI `cp311-x64`，与 pyflow 3.11 对齐）；
//! * C# → csc 产出的程序集 PE（harness 同版），运行期 `Assembly.Load(byte[])`。
//!
//! 二进制布局（小端）：
//!
//! ```text
//! magic[8] = "BECFPKG1" | version u32 (=1) | manifest_len u64
//! manifest JSON (UTF-8)
//! data section：各 entry 的产物按 manifest 顺序紧密拼接
//! ```
//!
//! manifest 是手写 JSON（不引 serde），每条：
//!
//! ```json
//! {"path":"scripts/x.cs","lang":"csharp","artifact":"assembly",
//!  "offset":1234,"len":5678}
//! ```
//!
//! 路径键规则（运行期/打包期同一套，见 [`normalize_key`]）：
//! 反斜杠统一为 `/`、去掉前导 `./` 与重复 `/`、拒绝绝对路径与 `..` 越界。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::container::{build_luabe, build_pybe, luabe_flags};

/// 包魔数（8 字节，含结尾 NUL 风格的填充）。
pub const PKG_MAGIC: &[u8; 8] = b"BECFPKG1";
/// 包格式版本。
pub const PKG_VERSION: u32 = 1;
/// Python 容器 ABI（与 pyflow 3.11 / pybec 默认值一致）。
pub const PY_ABI: &str = "cp311-x64";

/// 一种脚本语言。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptLang {
    Becf,
    Lua,
    Python,
    CSharp,
}

impl ScriptLang {
    pub fn as_str(self) -> &'static str {
        match self {
            ScriptLang::Becf => "becf",
            ScriptLang::Lua => "lua",
            ScriptLang::Python => "python",
            ScriptLang::CSharp => "csharp",
        }
    }

    /// 产物编码名（写进 manifest 的 `artifact` 字段）。
    pub fn artifact(self) -> &'static str {
        match self {
            ScriptLang::Becf => "bytecode",
            ScriptLang::Lua => "luabe",
            ScriptLang::Python => "pybe",
            ScriptLang::CSharp => "assembly",
        }
    }

    /// 按源文件扩展名判定语言；未知扩展名返回 None。
    pub fn from_ext(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "becf" => Some(ScriptLang::Becf),
            "lua" => Some(ScriptLang::Lua),
            "py" => Some(ScriptLang::Python),
            "cs" => Some(ScriptLang::CSharp),
            _ => None,
        }
    }
}

/// 一条待打包/已打包的脚本产物。
#[derive(Clone, Debug)]
pub struct ScriptEntry {
    /// 项目相对路径（规范化后的键，如 `scripts/plane.cs`）。
    pub path: String,
    pub lang: ScriptLang,
    /// 产物字节（字节码 / LUABE / PYBE / PE 程序集）。
    pub bytes: Vec<u8>,
}

impl ScriptEntry {
    pub fn new(path: impl Into<String>, lang: ScriptLang, bytes: Vec<u8>) -> Self {
        Self {
            path: path.into(),
            lang,
            bytes,
        }
    }
}

/// 解析后的清单条目（`offset` 为相对整个包文件的绝对偏移）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestEntry {
    pub path: String,
    pub lang: String,
    pub artifact: String,
    pub offset: u64,
    pub len: u64,
}

/// 一个已解析的 BECFPKG1 包（持有原始字节，`payload` 按偏移切片）。
#[derive(Clone, Debug)]
pub struct ScriptPackage {
    pub version: u32,
    pub entries: Vec<ManifestEntry>,
    /// manifest JSON 原文（inspect --json 用）。
    manifest: String,
    /// 原始包字节（含头/manifest/data）。
    raw: Vec<u8>,
    /// 路径键 → entries 下标（规范化后）。
    index: HashMap<String, usize>,
}

impl ScriptPackage {
    /// 按规范化路径取产物字节；找不到返回 None。
    pub fn payload(&self, path: &str) -> Option<&[u8]> {
        let key = normalize_key(path).ok()?;
        let i = self.index.get(&key)?;
        let e = &self.entries[*i];
        let start = e.offset as usize;
        let end = start.checked_add(e.len as usize)?;
        if end > self.raw.len() {
            return None;
        }
        Some(&self.raw[start..end])
    }

    /// 按路径取清单条目（含 len）。
    pub fn entry(&self, path: &str) -> Option<&ManifestEntry> {
        let key = normalize_key(path).ok()?;
        self.index.get(&key).map(|i| &self.entries[*i])
    }

    pub fn len(&self) -> usize {
        self.raw.len()
    }

    /// manifest JSON 原文。
    pub fn manifest_text(&self) -> &str {
        &self.manifest
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 包内全部产物字节总数（不含头/manifest）。
    pub fn payload_bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.len).sum()
    }
}

/// 路径键规范化：`\`→`/`、去 `./` 前缀、折叠重复 `/`、拒绝绝对路径与 `..`。
pub fn normalize_key(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("脚本路径为空".into());
    }
    let mut s = raw.replace('\\', "/");
    // Windows 盘符（C:/...）与 UNC 一律拒绝：键必须是项目内相对路径。
    if s.len() >= 2 && s.as_bytes()[1] == b':' {
        return Err(format!("拒绝绝对/盘符路径：{raw}"));
    }
    if s.starts_with('/') {
        return Err(format!("拒绝绝对路径：{raw}"));
    }
    let mut out: Vec<&str> = Vec::new();
    for part in s.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            // 不允许越出项目根；若当前栈为空则直接拒绝。
            if out.is_empty() {
                return Err(format!("路径越界（..）：{raw}"));
            }
            out.pop();
            continue;
        }
        out.push(part);
    }
    if out.is_empty() {
        return Err(format!("规范化后路径为空：{raw}"));
    }
    Ok(out.join("/"))
}

/// 把一批条目编码成 BECFPKG1。条目顺序即 data 区顺序。
pub fn build_package(entries: &[ScriptEntry]) -> Result<Vec<u8>, String> {
    // 先规范化 + 去重（同键后者覆盖，避免重复打包）。
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut norm: Vec<(String, ScriptLang, Vec<u8>)> = Vec::with_capacity(entries.len());
    for e in entries {
        let key = normalize_key(&e.path)?;
        if let Some(&idx) = seen.get(&key) {
            norm[idx] = (key, e.lang, e.bytes.clone());
        } else {
            seen.insert(key.clone(), norm.len());
            norm.push((key, e.lang, e.bytes.clone()));
        }
    }

    // data 区：顺序拼接，记录每条相对 data 起点的偏移。
    let mut data = Vec::new();
    let mut rel_offsets: Vec<u64> = Vec::with_capacity(norm.len());
    for (_, _, bytes) in &norm {
        rel_offsets.push(data.len() as u64);
        data.extend_from_slice(bytes);
    }

    // 头 = magic8 + version4 + manifest_len8 = 20。
    // manifest 里的绝对 offset 依赖 manifest 自身长度（数字位数可能变化），
    // 迭代到长度稳定（通常 1~2 次）。
    const HEADER_LEN: u64 = 20;
    let mut manifest = String::new();
    for _ in 0..8 {
        let data_start = HEADER_LEN + manifest.len() as u64;
        let mut parts = Vec::with_capacity(norm.len());
        for (i, (path, lang, bytes)) in norm.iter().enumerate() {
            let abs = data_start + rel_offsets[i];
            parts.push(format!(
                "{{\"path\":{},\"lang\":\"{}\",\"artifact\":\"{}\",\"offset\":{},\"len\":{}}}",
                json_escape(path),
                lang.as_str(),
                lang.artifact(),
                abs,
                bytes.len()
            ));
        }
        let next = format!(
            "{{\"format\":\"BECFPKG1\",\"version\":1,\"entries\":[{}]}}",
            parts.join(",")
        );
        if next.len() == manifest.len() {
            manifest = next;
            break;
        }
        manifest = next;
    }

    let mut out = Vec::with_capacity(HEADER_LEN as usize + manifest.len() + data.len());
    out.extend_from_slice(PKG_MAGIC);
    out.extend_from_slice(&PKG_VERSION.to_le_bytes());
    out.extend_from_slice(&(manifest.len() as u64).to_le_bytes());
    out.extend_from_slice(manifest.as_bytes());
    out.extend_from_slice(&data);
    Ok(out)
}

/// 解析 BECFPKG1 并校验边界；整包完整性由 BECFSCR1 尾块 CRC32 覆盖。
pub fn parse_package(bytes: &[u8]) -> Result<ScriptPackage, String> {
    if bytes.len() < 20 || &bytes[..8] != PKG_MAGIC {
        return Err("BECFPKG1 魔数错误或文件过短".into());
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if version != PKG_VERSION {
        return Err(format!("BECFPKG1 版本不符：期望 {PKG_VERSION} 实际 {version}"));
    }
    let manifest_len = u64::from_le_bytes(bytes[12..20].try_into().unwrap()) as usize;
    let manifest_end = 20usize.checked_add(manifest_len).ok_or("manifest 长度溢出")?;
    if manifest_end > bytes.len() {
        return Err("BECFPKG1 manifest 越界（截断）".into());
    }
    let manifest_text = std::str::from_utf8(&bytes[20..manifest_end])
        .map_err(|e| format!("manifest 不是 UTF-8: {e}"))?;
    let entries = parse_manifest(manifest_text)?;

    let mut index = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        // 边界校验；完整性由 BECFSCR1 尾块 CRC32 覆盖整包（不再逐条存 sha，
        // 尾块只保留执行必需元数据）。
        let start = e.offset as usize;
        let end = start.checked_add(e.len as usize).ok_or("条目长度溢出")?;
        if end > bytes.len() || start < manifest_end {
            return Err(format!("条目 {} 数据越界（offset={} len={}）", e.path, e.offset, e.len));
        }
        let key = normalize_key(&e.path)?;
        if index.insert(key.clone(), i).is_some() {
            return Err(format!("清单存在重复路径键：{key}"));
        }
    }

    Ok(ScriptPackage {
        version,
        entries,
        manifest: manifest_text.to_string(),
        raw: bytes.to_vec(),
        index,
    })
}

/// 解析 manifest JSON（只取本格式需要的字段，坏条目跳过/报错由调用方决定）。
fn parse_manifest(text: &str) -> Result<Vec<ManifestEntry>, String> {
    let v = becf_json::parse(text).map_err(|e| format!("manifest JSON 解析失败: {e}"))?;
    let arr = v
        .get("entries")
        .and_then(becf_json::Json::as_arr)
        .ok_or("manifest 缺少 entries 数组")?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let path = item
            .get("path")
            .and_then(becf_json::Json::as_str)
            .ok_or("manifest 条目缺少 path")?
            .to_string();
        let lang = item
            .get("lang")
            .and_then(becf_json::Json::as_str)
            .unwrap_or("")
            .to_string();
        let artifact = item
            .get("artifact")
            .and_then(becf_json::Json::as_str)
            .unwrap_or("")
            .to_string();
        let offset = item
            .get("offset")
            .and_then(becf_json::Json::as_f64)
            .map(|v| v as u64)
            .ok_or_else(|| format!("条目 {path} 缺少 offset"))?;
        let len = item
            .get("len")
            .and_then(becf_json::Json::as_f64)
            .map(|v| v as u64)
            .ok_or_else(|| format!("条目 {path} 缺少 len"))?;
        out.push(ManifestEntry {
            path,
            lang,
            artifact,
            offset,
            len,
        });
    }
    Ok(out)
}

/// JSON 字符串转义（路径可能含中文/反斜杠/引号）。
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 编译单个项目脚本文件为发布产物。
///
/// `project` 为项目根；`rel` 为相对路径（会先规范化并拒绝越界）。
/// C# 走本机 csc（与运行期同一 harness），其余为字节码/容器。
pub fn compile_source_file(project: &Path, rel: &str) -> Result<ScriptEntry, String> {
    let key = normalize_key(rel)?;
    let ext = Path::new(&key)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let lang = ScriptLang::from_ext(ext).ok_or_else(|| {
        format!("不支持的脚本扩展名 .{ext}（仅 .becf/.lua/.py/.cs）：{key}")
    })?;

    let full = project.join(&key);
    let source = std::fs::read(&full)
        .map_err(|e| format!("读取脚本失败 {}：{e}", full.display()))?;
    let source_text = std::str::from_utf8(&source)
        .map_err(|e| format!("脚本不是合法 UTF-8：{key}: {e}"))?;

    let bytes = match lang {
        ScriptLang::Becf => {
            let program = crate::compile_named(source_text, &key)
                .map_err(|errs| {
                    errs.iter()
                        .map(|e| format!("{}:{} {}", key, e.line, e.msg))
                        .collect::<Vec<_>>()
                        .join("; ")
                })?;
            program
                .to_bytes(true)
                .map_err(|e| format!("BECF 字节码序列化失败 {key}: {e}"))?
        }
        ScriptLang::Lua => {
            // 真 Lua 5.4 bytecode：编译成 function 后 string.dump(strip=true)，
            // body 以 \x1bLua 开头；LUABE 只存字节码，不再存源码载荷。
            let lua = mlua::Lua::new();
            let func: mlua::Function = lua
                .load(source_text)
                .set_name(key.clone())
                .into_function()
                .map_err(|e| format!("Lua 编译失败 {key}: {e}"))?;
            let dump: mlua::String = lua
                .globals()
                .get::<mlua::Table>("string")
                .and_then(|s| s.get::<mlua::Function>("dump"))
                .and_then(|dump| dump.call((func, true)))
                .map_err(|e| format!("Lua string.dump 失败 {key}: {e}"))?;
            let body = dump.as_bytes();
            build_luabe(source.as_slice(), body.as_ref(), luabe_flags::STRIPPED)
        }
        ScriptLang::Python => {
            // 真 CPython 3.11 marshal code object：优化 2 + 去调试信息；
            // body 不是 UTF-8 源文本，运行时由 pyflow 的 PyMarshal 路径执行。
            let body = crate::pyhost::marshal_source_ex(source_text, &key, 2, true)
                .map_err(|e| format!("Python 编译失败 {key}: {e}"))?;
            build_pybe(source.as_slice(), &body, PY_ABI)
        }
        ScriptLang::CSharp => {
            let compiled = crate::csharp::compile_source(source_text, &key)
                .map_err(|e| format!("C# 编译失败 {key}: {e}"))?;
            std::fs::read(&compiled.dll).map_err(|e| {
                format!("读取 C# 程序集失败 {}：{e}", compiled.dll.display())
            })?
        }
    };

    Ok(ScriptEntry::new(key, lang, bytes))
}

/// 解析 `--files` 清单 JSON。支持：
/// * `["scripts/a.cs", ...]`
/// * `{"files": ["scripts/a.cs", ...]}`
/// * `{"files": [{"path":"scripts/a.cs"}, ...]}`
/// * `{"project":"...","files":[...]}`（project 字段忽略，CLI 另传）
pub fn parse_files_list(json_text: &str) -> Result<Vec<String>, String> {
    let v = becf_json::parse(json_text).map_err(|e| format!("files JSON 解析失败: {e}"))?;
    let arr = if let Some(a) = v.as_arr() {
        a
    } else if let Some(a) = v.get("files").and_then(becf_json::Json::as_arr) {
        a
    } else {
        return Err("files 清单必须是数组或含 files 数组的对象".into());
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            out.push(s.to_string());
        } else if let Some(p) = item.get("path").and_then(becf_json::Json::as_str) {
            out.push(p.to_string());
        } else {
            return Err("files 数组元素必须是路径字符串或 {\"path\":...} 对象".into());
        }
    }
    if out.is_empty() {
        return Err("files 清单为空".into());
    }
    Ok(out)
}

/// 打包期宿主工具链描述（打印到 `[scripts] embedded ... host=`）。
pub fn host_descriptor() -> String {
    let mut parts = Vec::new();
    if let Some(csc) = crate::csharp::csc_path() {
        // 最佳努力读版本横幅；失败只报 available。
        let ver = csc_version(&csc).unwrap_or_else(|| "available".to_string());
        parts.push(format!("csc={ver}"));
    } else {
        parts.push("csc=missing".to_string());
    }
    parts.push("lua=5.4".to_string());
    parts.push(format!("py={PY_ABI}"));
    parts.join(";")
}

/// 跑 `csc /?` 抓第一行版本号（如 `4.8.9221.0`）。
fn csc_version(csc: &Path) -> Option<String> {
    let out = std::process::Command::new(csc)
        .arg("/?")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if line.contains("Compiler version") {
            if let Some(idx) = line.find("version") {
                let rest = line[idx + "version".len()..].trim();
                let token = rest.split_whitespace().next().unwrap_or("");
                if !token.is_empty() {
                    return Some(token.to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_key_normalization_and_traversal() {
        assert_eq!(normalize_key("scripts\\a.cs").unwrap(), "scripts/a.cs");
        assert_eq!(normalize_key("./scripts/./a.becf").unwrap(), "scripts/a.becf");
        assert_eq!(normalize_key("scripts//x.lua").unwrap(), "scripts/x.lua");
        assert!(normalize_key("/abs/x.cs").is_err());
        assert!(normalize_key("C:/x.cs").is_err());
        assert!(normalize_key("../escape.cs").is_err());
        assert!(normalize_key("scripts/../../x.cs").is_err());
        assert!(normalize_key("").is_err());
    }

    #[test]
    fn package_roundtrip_and_path_index() {
        let entries = vec![
            ScriptEntry::new("scripts/a.becf", ScriptLang::Becf, b"BCF".to_vec()),
            ScriptEntry::new("scripts/b.lua", ScriptLang::Lua, b"LUABE".to_vec()),
            ScriptEntry::new("scripts/c.py", ScriptLang::Python, b"PYBE".to_vec()),
            ScriptEntry::new("scripts/d.cs", ScriptLang::CSharp, b"PE".to_vec()),
        ];
        let pkg = build_package(&entries).unwrap();
        let parsed = parse_package(&pkg).unwrap();
        assert_eq!(parsed.entries.len(), 4);
        assert_eq!(parsed.payload("scripts/a.becf"), Some(&b"BCF"[..]));
        assert_eq!(parsed.payload("scripts\\b.lua"), Some(&b"LUABE"[..]));
        assert_eq!(parsed.payload("./scripts/c.py"), Some(&b"PYBE"[..]));
        assert_eq!(parsed.payload("scripts/d.cs"), Some(&b"PE"[..]));
        assert!(parsed.payload("scripts/missing").is_none());
        // 截断 → 条目越界必须报错（整包完整性另由 BECFSCR1 尾块 CRC 覆盖）。
        let mut bad = pkg.clone();
        bad.truncate(bad.len() - 1);
        assert!(parse_package(&bad).is_err());
    }

    #[test]
    fn duplicate_keys_collapse() {
        let entries = vec![
            ScriptEntry::new("a.becf", ScriptLang::Becf, b"one".to_vec()),
            ScriptEntry::new("./a.becf", ScriptLang::Becf, b"two".to_vec()),
        ];
        let pkg = build_package(&entries).unwrap();
        let parsed = parse_package(&pkg).unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.payload("a.becf"), Some(&b"two"[..]));
    }

    #[test]
    fn files_list_forms() {
        assert_eq!(
            parse_files_list(r#"["a.cs","b.lua"]"#).unwrap(),
            vec!["a.cs", "b.lua"]
        );
        assert_eq!(
            parse_files_list(r#"{"files":["a.cs"]}"#).unwrap(),
            vec!["a.cs"]
        );
        assert_eq!(
            parse_files_list(r#"{"files":[{"path":"a.cs"}]}"#).unwrap(),
            vec!["a.cs"]
        );
        assert!(parse_files_list(r#"{"nope":[]}"#).is_err());
        assert!(parse_files_list(r#"{"files":[]}"#).is_err());
    }

    #[test]
    fn compile_becf_and_containers() {
        let dir = std::env::temp_dir().join(format!("becf_pkg_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.becf"), "on update(dt) { log(\"hi\"); }\n").unwrap();
        std::fs::write(dir.join("x.lua"), "function on_update(dt) end\n").unwrap();
        std::fs::write(dir.join("x.py"), "def on_update(dt):\n    pass\n").unwrap();

        let b = compile_source_file(&dir, "x.becf").unwrap();
        assert_eq!(b.lang, ScriptLang::Becf);
        assert!(b.bytes.starts_with(b"BECFBC"));

        let l = compile_source_file(&dir, "x.lua").unwrap();
        assert!(l.bytes.starts_with(crate::container::LUABE_MAGIC));

        let p = compile_source_file(&dir, "x.py").unwrap();
        assert!(p.bytes.starts_with(crate::container::PYBE_MAGIC));

        std::fs::remove_dir_all(&dir).ok();
    }
}
