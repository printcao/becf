//! C# 源码编译：本机 .NET Framework 4.0 自带 `csc.exe`（实测 4.8.9221.0 = C# 5）。
//!
//! 设计口径：
//! * 编译产物 DLL 一律缓存到 `<cwd|exe>/target/csharp_cache/<sha16>/`；
//! * 生成的最小 harness 与用户源码一起编译，**语法严格停在 C# 5**
//!   （无字符串插值/元组/`using static`/`nameof`/模式匹配/局部函数）；
//! * csc 诊断 `path(line,col): error CSxxxx: msg` 解析成
//!   [`BackendError::Compile`]，保留真实行列；
//! * 命中 C#6+ 语法版本错误（CS1644/CS8059 等）时，额外回传
//!   「目标语言版本 C# 5」提示，不吞成通用 compile failed。
//!
//! 注意：本模块只负责「把源码编成 DLL」，不负责 CLR 加载（见 [`super::hosting`]）。

use std::path::PathBuf;
use std::process::Command;

use crate::backend::BackendError;

/// 本机 csc 的已知位置（Framework64 优先，64 位进程必须用 Framework64）。
const CSC_CANDIDATES: &[&str] = &[
    r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
    r"C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe",
];

/// 找到可用的 csc.exe。可用 `BECF_CSC` 环境变量覆盖。
pub fn csc_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BECF_CSC") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    CSC_CANDIDATES.iter().map(PathBuf::from).find(|p| p.is_file())
}

/// 缓存根目录：`BECF_CSHARP_CACHE` 覆盖；否则运行期解析 `<cwd|exe>/target/csharp_cache`
/// （**不用 `env!("CARGO_MANIFEST_DIR")`**：那会把构建机绝对路径编进二进制，
///  `pack_gate` 判据 A 会当成构建机指纹）。
pub fn cache_root() -> PathBuf {
    if let Some(d) = std::env::var_os("BECF_CSHARP_CACHE") {
        return PathBuf::from(d);
    }
    becf_core::dev_dir(None, "target/csharp_cache")
}

/// 把用户给的源文件名清洗成纯文件名（去路径/非法字符），缺省 `script.cs`。
fn sanitize_file_name(name: &str) -> String {
    let replaced = name.replace('\\', "/");
    let base = replaced
        .split('/')
        .last()
        .unwrap_or("")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\' => '_',
            _ => c,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "script.cs".to_string()
    } else if !cleaned.to_lowercase().ends_with(".cs") {
        format!("{cleaned}.cs")
    } else {
        cleaned
    }
}

/// 源码内容的稳定短哈希（FNV-1a 64，零依赖；仅用于缓存目录命名，非安全用途）。
pub fn source_hash(src: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in src.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// 一次成功编译的产物。
#[derive(Debug, Clone)]
pub struct CompiledDll {
    /// DLL 绝对路径。
    pub dll: PathBuf,
    /// 缓存目录（含 user.cs / harness.cs，便于排错）。
    pub dir: PathBuf,
    /// 源码哈希。
    pub hash: String,
}

/// 生成的 C#5 事件桥接 harness 源码。
///
/// 约定（本轮 Experimental 子集，见报告「支持/不支持」表）：
/// * 用户脚本为静态类，事件方法名为 `on_<事件名>`（如 `on_tick`）；
/// * 事件参数以**单个字符串**传入（跨 CLR 边界只走 POD/字符串）；
/// * harness 用反射按名查找并调用，返回值经类型标签写入 result 文件，
///   托管异常写入 error 文件；`Dispatch` 自身只返回 int 状态码：
///   0=成功，1=托管异常，2=未找到静态事件方法，3=事件方法参数个数不支持（>1）。
///
/// result 文件线格式（首字符为类型标签，其余为转义后的负载）：
/// * `N`：null/void；`B1`/`B0`：布尔；`F<invariant 数字>`：数值；
/// * `S<转义字符串>`：字符串/其它对象的 ToString。
///
/// 严格 C#5：不用插值字符串、元组、nameof、局部函数、表达式体成员。
/// 字符串字面量保持 ASCII，避免旧 csc 对无 BOM UTF-8 源文件的编码误判；
/// 中文用户侧报错由 Rust 层组装。
pub fn harness_source() -> &'static str {
    r#"using System;
using System.IO;
using System.Reflection;
using System.Globalization;
using System.Text;

namespace BecfGenerated
{
    public static class Bridge
    {
        // payload 字段以字面制表符分隔；Rust 侧把字段内的 tab/newline/反斜杠
        // 做了转义，因此必须“先按 tab 切分，再逐字段 Unescape”。
        // 字段顺序：eventName \t arg \t resultPath \t errorPath
        public static int Dispatch(string payload)
        {
            string[] raw = (payload ?? "").Split('\t');
            string ev = raw.Length > 0 ? Unescape(raw[0]) : "";
            string arg = raw.Length > 1 ? Unescape(raw[1]) : "";
            string resultPath = raw.Length > 2 ? Unescape(raw[2]) : "";
            string errorPath = raw.Length > 3 ? Unescape(raw[3]) : "";

            try
            {
                Assembly asm = Assembly.GetExecutingAssembly();
                MethodInfo target = null;
                Type[] types = asm.GetTypes();
                for (int i = 0; i < types.Length; i++)
                {
                    Type t = types[i];
                    if (t == null || !t.IsClass) continue;
                    MethodInfo m = t.GetMethod("on_" + ev,
                        BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Static);
                    if (m != null) { target = m; break; }
                }

                if (target == null)
                {
                    WriteError(errorPath,
                        "static event method not found: on_" + ev +
                        " (must be static; 0 or 1 parameter)");
                    return 2;
                }

                ParameterInfo[] ps = target.GetParameters();
                if (ps.Length > 1)
                {
                    WriteError(errorPath,
                        "C# backend supports only 0/1 event parameters; method on_" + ev +
                        " declares " + ps.Length + " parameters");
                    return 3;
                }

                object[] invokeArgs;
                if (ps.Length == 0)
                {
                    invokeArgs = new object[0];
                }
                else
                {
                    invokeArgs = new object[] { ConvertArg(arg, ps[0].ParameterType) };
                }

                object ret = target.Invoke(null, invokeArgs);
                WriteResult(resultPath, ret);
                return 0;
            }
            catch (TargetInvocationException tie)
            {
                Exception inner = tie.InnerException ?? tie;
                WriteError(errorPath, inner.GetType().FullName + ": " + inner.Message);
                return 1;
            }
            catch (Exception ex)
            {
                WriteError(errorPath, ex.GetType().FullName + ": " + ex.Message);
                return 1;
            }
        }

        private static void WriteError(string path, string message)
        {
            if (path.Length > 0)
            {
                File.WriteAllText(path, message ?? "");
            }
        }

        private static void WriteResult(string path, object value)
        {
            if (path.Length == 0) return;
            if (value == null)
            {
                File.WriteAllText(path, "N");
                return;
            }
            if (value is bool)
            {
                File.WriteAllText(path, ((bool)value) ? "B1" : "B0");
                return;
            }
            if (value is int || value is long || value is short || value is byte ||
                value is double || value is float || value is decimal)
            {
                File.WriteAllText(path,
                    "F" + Convert.ToString(value, CultureInfo.InvariantCulture));
                return;
            }
            string s = Convert.ToString(value, CultureInfo.InvariantCulture);
            File.WriteAllText(path, "S" + Escape(s));
        }

        private static object ConvertArg(string s, Type ty)
        {
            if (ty == typeof(string)) return s;
            if (ty == typeof(double) || ty == typeof(float))
            {
                double d;
                return double.TryParse(s, NumberStyles.Float, CultureInfo.InvariantCulture, out d)
                    ? (object)d : 0.0;
            }
            if (ty == typeof(int) || ty == typeof(long) || ty == typeof(short))
            {
                long l;
                return long.TryParse(s, NumberStyles.Integer, CultureInfo.InvariantCulture, out l)
                    ? (object)l : 0L;
            }
            if (ty == typeof(bool))
            {
                return s == "1" || string.Equals(s, "true", StringComparison.OrdinalIgnoreCase);
            }
            return s;
        }

        private static string Escape(string s)
        {
            if (s == null) return "";
            StringBuilder sb = new StringBuilder(s.Length);
            for (int i = 0; i < s.Length; i++)
            {
                char c = s[i];
                if (c == '\\') { sb.Append("\\\\"); }
                else if (c == '\t') { sb.Append("\\t"); }
                else if (c == '\n') { sb.Append("\\n"); }
                else if (c == '\r') { sb.Append("\\r"); }
                else { sb.Append(c); }
            }
            return sb.ToString();
        }

        private static string Unescape(string s)
        {
            if (s == null) return "";
            StringBuilder sb = new StringBuilder(s.Length);
            for (int i = 0; i < s.Length; i++)
            {
                char c = s[i];
                if (c == '\\' && i + 1 < s.Length)
                {
                    char n = s[i + 1];
                    if (n == 't') { sb.Append('\t'); i++; }
                    else if (n == 'n') { sb.Append('\n'); i++; }
                    else if (n == 'r') { sb.Append('\r'); i++; }
                    else if (n == '\\') { sb.Append('\\'); i++; }
                    else { sb.Append(c); }
                }
                else
                {
                    sb.Append(c);
                }
            }
            return sb.ToString();
        }
    }
}
"#
}

/// Rust 侧对事件参数做转义（与 C# `Unescape` 对应）。
pub fn escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

/// 解析一条 csc 诊断：`path(line,col): error CSxxxx: message`。
/// 返回 (line, col, code, message)。解析失败时 line/col=0。
pub fn parse_csc_diagnostic(line: &str) -> Option<(u32, u32, String, String)> {
    let trimmed = line.trim();
    let err_idx = trimmed.find(": error ")?;
    let head = &trimmed[..err_idx];
    let rest = &trimmed[err_idx + 7..]; // 跳过 ": error "
    // head 形如 `E:\...\Bad.cs(5,14)`
    let open = head.rfind('(')?;
    let close = head.rfind(')')?;
    let loc = &head[open + 1..close];
    let mut parts = loc.split(',');
    let ln: u32 = parts.next()?.trim().parse().unwrap_or(0);
    let col: u32 = parts.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let mut code = String::new();
    let mut msg = rest.trim().to_string();
    if let Some(colon) = rest.find(':') {
        code = rest[..colon].trim().to_string();
        msg = rest[colon + 1..].trim().to_string();
    }
    Some((ln, col, code, msg))
}

/// 是否为「目标语言版本 C# 5 不支持」类错误（C#6+ 语法）。
fn is_csharp5_version_error(code: &str, msg: &str) -> bool {
    const CODES: &[&str] = &[
        "CS1644", // 功能在当前语言版本不可用
        "CS8059", // 功能在 C# 5 不可用（不同编译器文案可能不同）
        "CS8026", // 表达式体成员等版本限制
        "CS8019", // 不必要的 using（版本相关时可能出现）
        "CS8070", // 模式匹配相关
    ];
    if CODES.iter().any(|c| code == *c) {
        return true;
    }
    // 旧版 csc（C#5）遇到 C#6 字符串插值 `$"..."` 时直接报 CS1056
    // 「意外的字符"$"」，而不是 CS1644；这里按消息中的 `$` 特征识别。
    if code == "CS1056" && msg.contains('$') {
        return true;
    }
    let m = msg.to_lowercase();
    m.contains("language version")
        || m.contains("语言版本")
        || m.contains("c# 6")
        || m.contains("c# 7")
        || m.contains("c# 8")
        || m.contains("c# 9")
        || m.contains("c# 10")
        || m.contains("c# 11")
}

/// 把 csc 的 stderr/stdout 文本转成第一条 [`BackendError::Compile`]。
pub fn csc_output_to_error(output: &str) -> BackendError {
    for raw in output.lines() {
        if let Some((ln, col, code, msg)) = parse_csc_diagnostic(raw) {
            let mut full = if code.is_empty() {
                msg.clone()
            } else {
                format!("{code}: {msg}")
            };
            if is_csharp5_version_error(&code, &msg) {
                full = format!(
                    "目标语言版本 C# 5（本机 csc 4.8.9221.0）不支持该语法：{code} 第 {ln} 行；{msg}"
                );
            }
            return BackendError::Compile {
                backend: "csharp".into(),
                line: ln,
                col,
                msg: full,
            };
        }
    }
    BackendError::Compile {
        backend: "csharp".into(),
        line: 0,
        col: 0,
        msg: format!("csc 编译失败（无结构化诊断）：{}", output.trim()),
    }
}

/// 编译用户源码（连同生成的 harness）到缓存 DLL。
///
/// `source` 为用户 `.cs` 文本；`source_name` 仅用于诊断文件名（如 `script.cs`）。
pub fn compile_source(source: &str, source_name: &str) -> Result<CompiledDll, BackendError> {
    let csc = csc_path().ok_or_else(|| {
        BackendError::Unsupported(
            "未找到 .NET Framework 4.0 csc.exe（C:\\Windows\\Microsoft.NET\\Framework64\\v4.0.30319\\csc.exe）；\
             可设置 BECF_CSC 指定。C# 后端无法在本机编译。"
                .to_string(),
        )
    })?;

    let hash = source_hash(source);
    let dir = cache_root().join(&hash);
    std::fs::create_dir_all(&dir).map_err(|e| BackendError::Compile {
        backend: "csharp".into(),
        line: 0,
        col: 0,
        msg: format!("创建缓存目录失败 {}: {e}", dir.display()),
    })?;

    // 用户源码落盘（csc 诊断行号/文件名对应这个文件）。文件名只取末段并做清洗，
    // 避免 source_name 带路径分隔符或 `..` 时写到缓存目录之外。
    let file_name = sanitize_file_name(source_name);
    let user_path = dir.join(&file_name);
    std::fs::write(&user_path, source).map_err(|e| BackendError::Compile {
        backend: "csharp".into(),
        line: 0,
        col: 0,
        msg: format!("写用户源码失败: {e}"),
    })?;

    let harness_path = dir.join("becf_harness.cs");
    std::fs::write(&harness_path, harness_source()).map_err(|e| BackendError::Compile {
        backend: "csharp".into(),
        line: 0,
        col: 0,
        msg: format!("写 harness 失败: {e}"),
    })?;

    let dll = dir.join(format!("{hash}.dll"));
    if dll.exists() {
        // 内容哈希命中且 DLL 已存在，直接复用（缓存）。
        return Ok(CompiledDll { dll, dir, hash });
    }

    let out = Command::new(&csc)
        .arg("/nologo")
        .arg("/target:library")
        .arg(format!("/out:{}", dll.display()))
        .arg(&user_path)
        .arg(&harness_path)
        .output()
        .map_err(|e| BackendError::Compile {
            backend: "csharp".into(),
            line: 0,
            col: 0,
            msg: format!("启动 csc 失败: {e}"),
        })?;

    if !out.status.success() {
        let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&out.stdout);
        if !stdout.trim().is_empty() {
            text.push('\n');
            text.push_str(&stdout);
        }
        return Err(csc_output_to_error(&text));
    }

    if !dll.exists() {
        return Err(BackendError::Compile {
            backend: "csharp".into(),
            line: 0,
            col: 0,
            msg: "csc 退出码为 0 但未生成 DLL".to_string(),
        });
    }

    Ok(CompiledDll { dll, dir, hash })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_csc_diagnostic_with_line_col() {
        let line = r#"D:\cache\csharp\x\user.cs(5,14): error CS0103: 当前上下文中不存在名称"undefinedName""#;
        let (ln, col, code, msg) = parse_csc_diagnostic(line).unwrap();
        assert_eq!(ln, 5);
        assert_eq!(col, 14);
        assert_eq!(code, "CS0103");
        assert!(msg.contains("undefined") || msg.contains("不存在"));
    }

    #[test]
    fn csharp5_version_error_gets_hint() {
        let out = "user.cs(3,9): error CS1644: 功能“x”在 C# 5 中不可用";
        let err = csc_output_to_error(out);
        match err {
            BackendError::Compile { line, msg, .. } => {
                assert_eq!(line, 3);
                assert!(msg.contains("C# 5"), "实际: {msg}");
                assert!(msg.contains("CS1644"));
            }
            other => panic!("期望 Compile，得到 {other:?}"),
        }
    }

    #[test]
    fn interpolation_cs1056_gets_csharp5_hint() {
        // 本机旧 csc 对字符串插值报 CS1056（意外字符 $），也要给 C#5 提示。
        let out = r#"script.cs(1,40): error CS1056: 意外的字符"$""#;
        let err = csc_output_to_error(out);
        match err {
            BackendError::Compile { line, msg, .. } => {
                assert_eq!(line, 1);
                assert!(msg.contains("C# 5"), "实际: {msg}");
                assert!(msg.contains("CS1056"));
            }
            other => panic!("期望 Compile，得到 {other:?}"),
        }
    }

    #[test]
    fn hash_stable_and_hex() {
        assert_eq!(source_hash("abc"), source_hash("abc"));
        assert_ne!(source_hash("abc"), source_hash("abd"));
        assert_eq!(source_hash("abc").len(), 16);
    }

    #[test]
    fn escape_roundtrip_fields() {
        let s = "a\tb\nc\\d";
        let e = escape_field(s);
        assert!(e.contains("\\t"));
        assert!(e.contains("\\n"));
        assert!(e.contains("\\\\"));
    }

    #[test]
    fn harness_is_csharp5_only() {
        let h = harness_source();
        // 明确禁止 C#6+ 语法特征（字符串插值/表达式体/nameof/using static）。
        assert!(!h.contains("$\""), "harness 不得使用字符串插值");
        assert!(!h.contains("nameof("), "harness 不得使用 nameof");
        assert!(!h.contains("using static"), "harness 不得使用 using static");
        assert!(!h.contains("=>"), "harness 不得使用表达式体成员");
    }
}
