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

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::backend::BackendError;

/// harness 模板版本：模板内容（含 `BecfHost` 信箱 / `Becf.Host` P/Invoke）变化时
/// 必须 bump，否则 `source_hash` 命中旧缓存 DLL，新 harness 不会被重新编译。
const HARNESS_VERSION: &str = "harness-v10-skip-null-result-20261214";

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
pub fn harness_source() -> String {
    let dll = std::env::var("BECF_CSHARP_HOST_DLL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "mainstream.dll".to_string());
    HARNESS_TEMPLATE.replace("__HOST_DLL__", &dll)
}

const HARNESS_TEMPLATE: &str = r#"using System;
using System.IO;
using System.Reflection;
using System.Globalization;
using System.Text;
using System.Threading;
using System.Runtime.InteropServices;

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

                // 预编译包只带 DLL，不带 .cs；Rust 侧在装载时用这个保留事件
                // 查询程序集里所有 `on_<event>` 静态方法，避免再依赖源码扫描。
                if (ev == "__becf_events")
                {
                    StringBuilder names = new StringBuilder();
                    Type[] allTypes = asm.GetTypes();
                    for (int ti = 0; ti < allTypes.Length; ti++)
                    {
                        Type et = allTypes[ti];
                        if (et == null || !et.IsClass) continue;
                        MethodInfo[] ms = et.GetMethods(
                            BindingFlags.Public | BindingFlags.NonPublic |
                            BindingFlags.Static | BindingFlags.DeclaredOnly);
                        for (int mi = 0; mi < ms.Length; mi++)
                        {
                            string mn = ms[mi].Name;
                            if (mn.StartsWith("on_", StringComparison.Ordinal) && mn.Length > 3)
                            {
                                names.Append(mn.Substring(3));
                                names.Append("\n");
                            }
                        }
                    }
                    WriteResult(resultPath, names.ToString());
                    return 0;
                }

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
                // 性能：update/tick 事件通常返回 null。旧实现写 "N" 结果文件，
                // 8 个 C# 敌人脚本每帧 8 次磁盘写（Defender 实时扫描下可达数十 ms）。
                // Rust 把「文件不存在/空内容」解码为 Nil，语义等价，因此 null 不落盘。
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

        // internal：供同程序集的全局 BecfHost 文件信箱复用同一套转义。
        internal static string Escape(string s)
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

        internal static string Unescape(string s)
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

namespace Becf
{
    /// 引擎宿主反向调用入口（2026-12-13）。
    ///
    /// 事件执行期间，Rust 侧在本线程安装了 Host 指针；这里导出的
    /// `becf_cs_host_call` 由宿主 cdylib（默认 mainstream.dll，可编译期用
    /// BECF_CSHARP_HOST_DLL 覆盖）导出，函数名与 BECF 脚本同一套
    /// （set_pos / spawn_empty / ui_text …），参数是 JSON 数组字符串。
    ///
    /// 返回形如 {"ok":true,"v":<JSON>} 或 {"ok":false,"err":"..."}。
    public static class Host
    {
        // UTF-8 编组：`CharSet.Ansi` 会走系统 ANSI 代码页，中文参数到 Rust 侧变成
        // '?'/替换符（实测 HUD 中文全部显示成方框）；LPUTF8Str 保住 UTF-8 字节。
        [DllImport("__HOST_DLL__", CallingConvention = CallingConvention.Cdecl)]
        private static extern IntPtr becf_cs_host_call(
            [MarshalAs(UnmanagedType.LPUTF8Str)] string name,
            [MarshalAs(UnmanagedType.LPUTF8Str)] string argsJson);

        /// 读取宿主返回的 UTF-8 零结尾字符串（Framework 没有 PtrToStringUTF8）。
        private static string Utf8FromPtr(IntPtr p)
        {
            if (p == IntPtr.Zero) return null;
            int len = 0;
            while (Marshal.ReadByte(p, len) != 0) len++;
            if (len == 0) return "";
            byte[] buf = new byte[len];
            Marshal.Copy(p, buf, 0, len);
            return Encoding.UTF8.GetString(buf);
        }

        /// 原始调用：返回 JSON 信封字符串；失败也返回字符串，不抛异常。
        public static string Call(string name, string argsJson)
        {
            try
            {
                IntPtr p = becf_cs_host_call(name, string.IsNullOrEmpty(argsJson) ? "[]" : argsJson);
                if (p == IntPtr.Zero) return "{\"ok\":false,\"err\":\"host returned null\"}";
                return Utf8FromPtr(p);
            }
            catch (Exception ex)
            {
                return "{\"ok\":false,\"err\":\"" + ex.GetType().FullName + ": " +
                       ex.Message.Replace("\\", "\\\\").Replace("\"", "\\\"") + "\"}";
            }
        }

        /// 是否成功（信封里 ok=true）。
        public static bool Ok(string reply)
        {
            return reply != null && reply.IndexOf("\"ok\":true", StringComparison.Ordinal) >= 0;
        }

        /// 数值返回值的快捷读取：取 "v": 后面的数字；失败返回 fallback。
        public static double Num(string reply, double fallback)
        {
            if (reply == null) return fallback;
            int at = reply.IndexOf("\"v\":", StringComparison.Ordinal);
            if (at < 0) return fallback;
            int i = at + 4;
            int end = i;
            while (end < reply.Length)
            {
                char c = reply[end];
                if (c == ',' || c == '}') break;
                end++;
            }
            if (end <= i) return fallback;
            double d;
            if (double.TryParse(reply.Substring(i, end - i), NumberStyles.Float,
                    CultureInfo.InvariantCulture, out d))
            {
                return d;
            }
            return fallback;
        }

        /// 布尔返回：`"v":true` / `"v":false`；失败返回 fallback。
        public static bool Bool(string reply, bool fallback)
        {
            if (reply == null) return fallback;
            int at = reply.IndexOf("\"v\":", StringComparison.Ordinal);
            if (at < 0) return fallback;
            int i = at + 4;
            if (string.CompareOrdinal(reply, i, "true", 0, 4) == 0) return true;
            if (string.CompareOrdinal(reply, i, "false", 0, 5) == 0) return false;
            return fallback;
        }

        /// 字符串返回：取 `"v":"..."`（按 harness 自己的转义还原）。
        public static string Str(string reply, string fallback)
        {
            if (reply == null) return fallback;
            int at = reply.IndexOf("\"v\":\"", StringComparison.Ordinal);
            if (at < 0) return fallback;
            int i = at + 5;
            StringBuilder sb = new StringBuilder();
            while (i < reply.Length)
            {
                char c = reply[i];
                if (c == '\\' && i + 1 < reply.Length)
                {
                    char n = reply[i + 1];
                    if (n == 'n') { sb.Append('\n'); i += 2; continue; }
                    if (n == 'r') { sb.Append('\r'); i += 2; continue; }
                    if (n == 't') { sb.Append('\t'); i += 2; continue; }
                    if (n == '"') { sb.Append('"'); i += 2; continue; }
                    if (n == '\\') { sb.Append('\\'); i += 2; continue; }
                    sb.Append(c);
                    i++;
                    continue;
                }
                if (c == '"') break;
                sb.Append(c);
                i++;
            }
            return sb.ToString();
        }

        /// 三维数组返回：`"v":[x,y,z]`；非数组/失败返回 fallback。
        public static Vec3 Vec(string reply, Vec3 fallback)
        {
            if (reply == null) return fallback;
            int at = reply.IndexOf("\"v\":[", StringComparison.Ordinal);
            if (at < 0) return fallback;
            int i = at + 5;
            int end = i;
            while (end < reply.Length && reply[end] != ']') end++;
            string[] parts = reply.Substring(i, end - i).Split(',');
            if (parts.Length != 3) return fallback;
            double a;
            double b;
            double c;
            if (!double.TryParse(parts[0], NumberStyles.Float, CultureInfo.InvariantCulture, out a)) return fallback;
            if (!double.TryParse(parts[1], NumberStyles.Float, CultureInfo.InvariantCulture, out b)) return fallback;
            if (!double.TryParse(parts[2], NumberStyles.Float, CultureInfo.InvariantCulture, out c)) return fallback;
            return new Vec3((float)a, (float)b, (float)c);
        }

        /// 错误文本（`ok:false` 时取 `err`，已带 `E_` 前缀）；成功返回空串。
        public static string Error(string reply)
        {
            if (reply == null) return "E_NULL_REPLY: host returned nothing";
            if (Ok(reply)) return "";
            int at = reply.IndexOf("\"err\":\"", StringComparison.Ordinal);
            if (at < 0) return "E_BAD_ENVELOPE: " + reply;
            int i = at + 7;
            int end = i;
            while (end < reply.Length && reply[end] != '"') end++;
            return reply.Substring(i, end - i);
        }

        /// 把一个字符串包成 JSON 字面量（实参数组用），脚本不必手拼转义。
        public static string Quote(string s)
        {
            return "\"" + BecfGenerated.Bridge.Escape(s) + "\"";
        }

        /// `[id, x, y, z]`：宿主三元向量函数的统一实参形状。
        public static string IdVecArgs(int id, Vec3 v)
        {
            return "[" + id.ToString(CultureInfo.InvariantCulture) + "," +
                   v.x.ToString("R", CultureInfo.InvariantCulture) + "," +
                   v.y.ToString("R", CultureInfo.InvariantCulture) + "," +
                   v.z.ToString("R", CultureInfo.InvariantCulture) + "]";
        }
    }
}

// ── Unity 风格组件层（2026-12-13，物理/动态加组件收尾）────────────────────
//
// 设计口径：**这些类不保存任何语义状态**。每个属性读写都立刻落到宿主
// （`add_component` / `get_component` / `remove_component` / `component_field` /
// `set_component` / `rigidbody_velocity` / `add_force` / `is_grounded` /
// `character_move` / `pos_of` / `set_pos_of` / `yaw_of` / `set_yaw_of` /
// `set_scale_of`）。宿主没声明某函数时，桥回 `E_UNKNOWN_FN`，这里只记日志、
// 返回 fallback/null，绝不抛异常、绝不「假装成功」。
namespace Becf
{
    /// 三维向量（Unity 字段名：x/y/z；方法沿用 Unity 的 zero/up/forward）。
    public struct Vec3
    {
        public float x;
        public float y;
        public float z;

        public Vec3(float x, float y, float z)
        {
            this.x = x;
            this.y = y;
            this.z = z;
        }

        public static Vec3 zero { get { return new Vec3(0f, 0f, 0f); } }
        public static Vec3 one { get { return new Vec3(1f, 1f, 1f); } }
        public static Vec3 up { get { return new Vec3(0f, 1f, 0f); } }
        public static Vec3 forward { get { return new Vec3(0f, 0f, 1f); } }
        public static Vec3 right { get { return new Vec3(1f, 0f, 0f); } }

        public float magnitude
        {
            get { return (float)Math.Sqrt((double)(x * x + y * y + z * z)); }
        }

        public static Vec3 operator +(Vec3 a, Vec3 b) { return new Vec3(a.x + b.x, a.y + b.y, a.z + b.z); }
        public static Vec3 operator -(Vec3 a, Vec3 b) { return new Vec3(a.x - b.x, a.y - b.y, a.z - b.z); }
        public static Vec3 operator *(Vec3 a, float k) { return new Vec3(a.x * k, a.y * k, a.z * k); }

        public override string ToString()
        {
            return "(" + x.ToString("0.###", CultureInfo.InvariantCulture) + ", " +
                   y.ToString("0.###", CultureInfo.InvariantCulture) + ", " +
                   z.ToString("0.###", CultureInfo.InvariantCulture) + ")";
        }
    }

    /// 组件基类：只持有「实体 id + 组件实例下标」。
    public abstract class Component
    {
        public GameObject gameObject;
        public int componentIndex = -1;

        public abstract string kind { get; }

        internal virtual bool Attach()
        {
            if (gameObject == null) return false;
            string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) +
                          "," + Host.Quote(kind) + "]";
            string r = Host.Call("add_component", args);
            if (!Host.Ok(r))
            {
                gameObject.LogError("AddComponent " + kind + " failed: " + Host.Error(r));
                return false;
            }
            double idx = Host.Num(r, -1.0);
            if (idx < 0.0)
            {
                gameObject.LogError("AddComponent " + kind + " rejected by host");
                return false;
            }
            componentIndex = (int)idx;
            return true;
        }

        internal bool Detach()
        {
            if (gameObject == null || componentIndex < 0) return false;
            string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) +
                          "," + Host.Quote(kind) + "," +
                          componentIndex.ToString(CultureInfo.InvariantCulture) + "]";
            string r = Host.Call("remove_component", args);
            if (!Host.Ok(r))
            {
                gameObject.LogError("RemoveComponent " + kind + " failed: " + Host.Error(r));
                return false;
            }
            componentIndex = -1;
            return true;
        }

        /// 读一个组件字段：引擎 `get_component(entity, kind, index, field)` 返回字段 display 串。
        protected string ReadField(string field)
        {
            if (gameObject == null || componentIndex < 0) return "";
            return Host.Call("get_component", HeadArgs(field) + "]");
        }

        /// 写一个组件字段：引擎 `set_component(entity, kind, index, field, value)`。
        protected void WriteField(string field, string jsonValue)
        {
            if (gameObject == null || componentIndex < 0) return;
            string r = Host.Call("set_component", HeadArgs(field) + jsonValue);
            if (!Host.Ok(r)) gameObject.LogError("set " + kind + "." + field + " failed: " + Host.Error(r));
        }

        /// `[id,"Kind",index,"field"`（末尾不带 `]`，便于追加值或直接补 `]`）。
        protected string HeadArgs(string field)
        {
            return "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) +
                   "," + Host.Quote(kind) + "," +
                   componentIndex.ToString(CultureInfo.InvariantCulture) +
                   "," + Host.Quote(field);
        }

        /// 字段读的文本形态（引擎 `get_component` 返回的是 display 串）。
        protected string ReadText(string field)
        {
            string r = ReadField(field);
            if (r.Length == 0 || !Host.Ok(r)) return "";
            return Host.Str(r, "");
        }

        protected float ReadFloat(string field, float fallback)
        {
            double d;
            if (double.TryParse(ReadText(field), NumberStyles.Float, CultureInfo.InvariantCulture, out d))
            {
                return (float)d;
            }
            return fallback;
        }

        protected bool ReadBool(string field, bool fallback)
        {
            string t = ReadText(field).Trim().ToLowerInvariant();
            if (t == "true" || t == "1") return true;
            if (t == "false" || t == "0") return false;
            return fallback;
        }

        public bool enabled
        {
            get { return ReadBool("enabled", true); }
            set { WriteField("enabled", value ? ",true]" : ",false]"); }
        }
    }

    /// 对象：C# 侧只持有宿主实体 id。
    public class GameObject
    {
        public int id;
        public string name;
        public static int selfId = -1;

        private Transform _transform;

        public GameObject(int id, string name)
        {
            this.id = id;
            this.name = name;
        }

        /// 当前脚本挂载的实体（宿主 `entity_id` / `self_name`）。
        public static GameObject Self()
        {
            int id = (int)Host.Num(Host.Call("entity_id", "[]"), -1.0);
            selfId = id;
            string nm = Host.Str(Host.Call("self_name", "[]"), "");
            return new GameObject(id, nm);
        }

        public Transform transform
        {
            get
            {
                if (_transform == null)
                {
                    _transform = new Transform();
                    _transform.gameObject = this;
                    _transform.componentIndex = 0;
                }
                return _transform;
            }
        }

        /// Unity 语义：唯一组件已存在时返回**已有实例**（不重复添加、不返回 null）。
        public T AddComponent<T>() where T : Component, new()
        {
            T existing = GetComponent<T>();
            if (existing != null) return existing;
            T c = new T();
            c.gameObject = this;
            if (!c.Attach()) return null;
            return c;
        }

        /// 字符串入口：新增组件类型时脚本无需重新编译（回退路径）。
        public ComponentRef AddComponent(string kind)
        {
            ComponentRef existing = GetComponent(kind);
            if (existing != null) return existing;
            ComponentRef c = new ComponentRef(kind, 0);
            c.gameObject = this;
            if (!c.Attach()) return null;
            return c;
        }

        /// Unity 语义：不存在返回 null。
        public T GetComponent<T>() where T : Component, new()
        {
            T probe = new T();
            probe.gameObject = this;
            return (T)Resolve(probe, resolveFirst: true);
        }

        /// Unity 语义：存在返回 true 并回填 out 参数。
        public bool TryGetComponent<T>(out T component) where T : Component, new()
        {
            component = GetComponent<T>();
            return component != null;
        }

        /// 同类型多实例全部返回（`components(id)` 列表过滤）；宿主没这函数时返回空数组。
        public T[] GetComponents<T>() where T : Component, new()
        {
            T probe = new T();
            probe.gameObject = this;
            string r = Host.Call("components", "[" + id.ToString(CultureInfo.InvariantCulture) + "]");
            if (!Host.Ok(r))
            {
                LogError("GetComponents " + probe.kind + " failed: " + Host.Error(r));
                return new T[0];
            }
            string list = Host.Str(r, "");
            string[] items = list.Split(';');
            System.Collections.Generic.List<T> found = new System.Collections.Generic.List<T>();
            for (int i = 0; i < items.Length; i++)
            {
                string it = items[i].Trim();
                if (it.Length == 0) continue;
                // 期望线格式：`Kind#index#display`
                int a = it.IndexOf('#');
                if (a <= 0) continue;
                if (!string.Equals(it.Substring(0, a), probe.kind, StringComparison.Ordinal)) continue;
                int b = it.IndexOf('#', a + 1);
                string idxText = b > a ? it.Substring(a + 1, b - a - 1) : it.Substring(a + 1);
                int idx;
                if (!int.TryParse(idxText, NumberStyles.Integer, CultureInfo.InvariantCulture, out idx)) continue;
                T one = new T();
                one.gameObject = this;
                one.componentIndex = idx;
                found.Add(one);
            }
            return found.ToArray();
        }

        /// 字符串入口（未注册的类型也能引用；字段读写走 ComponentRef.Get/Set）。
        public ComponentRef GetComponent(string kind)
        {
            ComponentRef probe = new ComponentRef(kind, 0);
            probe.gameObject = this;
            return (ComponentRef)Resolve(probe, resolveFirst: true);
        }

        private Component Resolve(Component probe, bool resolveFirst)
        {
            if (string.IsNullOrEmpty(probe.kind))
            {
                LogError("GetComponent: empty component kind");
                return null;
            }
            // 引擎的稳定签名不提供「只查下标」的入口：用 index=0 的字段读当存在性探针
            // （`enabled` 是所有组件 schema 都有的通用字段；多实例组件取第 0 个）。
            string args = "[" + id.ToString(CultureInfo.InvariantCulture) + "," +
                          Host.Quote(probe.kind) + ",0," + Host.Quote("enabled") + "]";
            string r = Host.Call("get_component", args);
            if (!Host.Ok(r))
            {
                LogError("GetComponent " + probe.kind + " failed: " + Host.Error(r));
                return null;
            }
            probe.componentIndex = 0;
            return probe;
        }

        public bool RemoveComponent<T>() where T : Component, new()
        {
            T probe = new T();
            probe.gameObject = this;
            return probe.Detach();
        }

        public bool RemoveComponent(string kind)
        {
            ComponentRef probe = new ComponentRef(kind, 0);
            probe.gameObject = this;
            return probe.Detach();
        }

        /// Destroy：整对象销毁（对应无头层 `destroy_entity`）。属于结构性改动，
        /// 运行期只登记删除，Stop 由场景快照整体回滚。
        public bool Destroy()
        {
            string args = "[" + id.ToString(CultureInfo.InvariantCulture) + "]";
            string r = Host.Call("destroy_entity", args);
            if (!Host.Ok(r))
            {
                LogError("Destroy failed: " + Host.Error(r));
                return false;
            }
            return Host.Num(r, 0.0) > 0.5;
        }

        public void Log(string msg)
        {
            Host.Call("log", "[" + Host.Quote("[" + name + "] " + msg) + "]");
        }

        public void LogError(string msg)
        {
            Host.Call("log", "[" + Host.Quote("[" + name + "] ERROR " + msg) + "]");
        }
    }

    /// 变换：position / yaw / localScale，全部走宿主，不在 C# 缓存。
    public class Transform : Component
    {
        public override string kind { get { return "Transform"; } }

        public Vec3 position
        {
            get
            {
                if (gameObject == null) return Vec3.zero;
                if (gameObject.id == GameObject.selfId)
                {
                    return Host.Vec(Host.Call("self_pos", "[]"), Vec3.zero);
                }
                string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) + "]";
                return Host.Vec(Host.Call("pos_of", args), Vec3.zero);
            }
            set
            {
                if (gameObject == null) return;
                string r = Host.Call("set_pos_of", Host.IdVecArgs(gameObject.id, value));
                if (!Host.Ok(r)) gameObject.LogError("Transform.position set failed: " + Host.Error(r));
            }
        }

        public float yaw
        {
            get
            {
                if (gameObject == null) return 0f;
                string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) + "]";
                if (gameObject.id == GameObject.selfId) return (float)Host.Num(Host.Call("self_yaw", "[]"), 0.0);
                return (float)Host.Num(Host.Call("yaw_of", args), 0.0);
            }
            set
            {
                if (gameObject == null) return;
                string a = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) + "," +
                           value.ToString("R", CultureInfo.InvariantCulture) + "]";
                string r = Host.Call("set_yaw_of", a);
                if (!Host.Ok(r)) gameObject.LogError("Transform.yaw set failed: " + Host.Error(r));
            }
        }

        public Vec3 localScale
        {
            set
            {
                if (gameObject == null) return;
                string r = Host.Call("set_scale_of", Host.IdVecArgs(gameObject.id, value));
                if (!Host.Ok(r)) gameObject.LogError("Transform.localScale set failed: " + Host.Error(r));
            }
        }

        public void Translate(Vec3 delta)
        {
            position = position + delta;
        }
    }

    /// 刚体：velocity 走运行期速度表，gravity/kinematic/mass 走组件字段。
    public class Rigidbody : Component
    {
        public override string kind { get { return "Rigidbody"; } }

        public Vec3 velocity
        {
            get
            {
                if (gameObject == null) return Vec3.zero;
                string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) + "]";
                return Host.Vec(Host.Call("rigidbody_velocity", args), Vec3.zero);
            }
            set
            {
                if (gameObject == null) return;
                string r = Host.Call("set_rigidbody_velocity", Host.IdVecArgs(gameObject.id, value));
                if (!Host.Ok(r)) gameObject.LogError("Rigidbody.velocity set failed: " + Host.Error(r));
            }
        }

        /// Unity 字段名 useGravity ↔ 组件字段 gravity。
        public bool useGravity
        {
            get { return ReadBool("gravity", true); }
            set { WriteField("gravity", value ? ",true]" : ",false]"); }
        }

        /// Unity 字段名 isKinematic ↔ 组件字段 kinematic。
        public bool isKinematic
        {
            get { return ReadBool("kinematic", false); }
            set { WriteField("kinematic", value ? ",true]" : ",false]"); }
        }

        public float mass
        {
            get { return ReadFloat("mass", 1f); }
            set { WriteField("mass", "," + value.ToString("R", CultureInfo.InvariantCulture) + "]"); }
        }

        public float drag
        {
            get { return ReadFloat("drag", 0f); }
            set { WriteField("drag", "," + value.ToString("R", CultureInfo.InvariantCulture) + "]"); }
        }

        /// 冲量语义（与无头 `add_force` 一致：v += f / m）。
        public void AddForce(Vec3 force)
        {
            if (gameObject == null) return;
            string r = Host.Call("add_force", Host.IdVecArgs(gameObject.id, force));
            if (!Host.Ok(r)) gameObject.LogError("Rigidbody.AddForce failed: " + Host.Error(r));
        }

        public void AddForce(float x, float y, float z)
        {
            AddForce(new Vec3(x, y, z));
        }
    }

    /// 碰撞体基类：shape 0=box 1=sphere 2=capsule 3=mesh（与无头层同一编码）。
    public class Collider : Component
    {
        internal int shape = 0;

        public override string kind { get { return "Collider"; } }

        internal override bool Attach()
        {
            if (!base.Attach()) return false;
            WriteField("shape", "," + shape.ToString(CultureInfo.InvariantCulture) + "]");
            return true;
        }

        public bool isTrigger
        {
            get { return ReadBool("is_trigger", false); }
            set { WriteField("is_trigger", value ? ",true]" : ",false]"); }
        }
    }

    public class BoxCollider : Collider
    {
        public BoxCollider() { shape = 0; }
    }

    public class SphereCollider : Collider
    {
        public SphereCollider() { shape = 1; }

        public float radius
        {
            get { return ReadFloat("radius", 0.5f); }
            set { WriteField("radius", "," + value.ToString("R", CultureInfo.InvariantCulture) + "]"); }
        }
    }

    public class CapsuleCollider : Collider
    {
        public CapsuleCollider() { shape = 2; }

        public float height
        {
            get { return ReadFloat("height", 2f); }
            set { WriteField("height", "," + value.ToString("R", CultureInfo.InvariantCulture) + "]"); }
        }
    }

    /// 角色控制器：胶囊碰撞 + 宿主位移积分（Unity `Move`/`isGrounded` 语义）。
    public class CharacterController : Collider
    {
        public CharacterController() { shape = 2; }

        public bool isGrounded
        {
            get
            {
                if (gameObject == null) return false;
                string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) + "]";
                return Host.Bool(Host.Call("is_grounded", args), false);
            }
        }

        public void Move(Vec3 motion)
        {
            if (gameObject == null) return;
            string r = Host.Call("character_move", Host.IdVecArgs(gameObject.id, motion));
            if (!Host.Ok(r)) gameObject.LogError("CharacterController.Move failed: " + Host.Error(r));
        }

        public void Move(float x, float y, float z)
        {
            Move(new Vec3(x, y, z));
        }
    }

    /// 字符串型组件句柄：**不需要**为每个 ComponentKind 写一个 C# 类。
    ///
    /// 字段名由宿主 `component_schema` 提供（无该函数时 `FieldNames()` 返回空数组），
    /// 读写一律走 `component_field` / `set_component`。新增组件类型时脚本零改动。
    public class ComponentRef : Component
    {
        private string _kind;

        public ComponentRef(string kind, int index)
        {
            _kind = kind;
            componentIndex = index;
        }

        public override string kind { get { return _kind; } }

        /// 该组件类型在引擎里注册的字段名（`component_schema`）；未实现时为空。
        public string[] FieldNames()
        {
            string r = Host.Call("component_schema", "[" + Host.Quote(_kind) + "]");
            if (!Host.Ok(r)) return new string[0];
            string s = Host.Str(r, "");
            if (s.Length == 0) return new string[0];
            string[] parts = s.Split('|');
            for (int i = 0; i < parts.Length; i++) parts[i] = parts[i].Trim();
            return parts;
        }

        /// 原始字段读（数字返回文本、布尔 "true"/"false"、字符串原样；失败返回 ""）。
        public string Get(string field)
        {
            string r = ReadField(field);
            if (r.Length == 0) return "";
            if (!Host.Ok(r))
            {
                if (gameObject != null) gameObject.LogError("Get " + _kind + "." + field + ": " + Host.Error(r));
                return "";
            }
            string s = Host.Str(r, null);
            if (s != null) return s;
            if (Host.Bool(r, false)) return "true";
            if (r.IndexOf("\"v\":false", StringComparison.Ordinal) >= 0) return "false";
            return r;
        }

        public float GetFloat(string field)
        {
            string r = ReadField(field);
            return (float)Host.Num(r, 0.0);
        }

        public int GetInt(string field)
        {
            return (int)ReadFloat(field, 0f);
        }

        public bool GetBool(string field)
        {
            return ReadBool(field, false);
        }

        public void Set(string field, string text)
        {
            WriteField(field, "," + Host.Quote(text == null ? "" : text) + "]");
        }

        public void Set(string field, float value)
        {
            WriteField(field, "," + value.ToString("R", CultureInfo.InvariantCulture) + "]");
        }

        public void Set(string field, int value)
        {
            WriteField(field, "," + value.ToString(CultureInfo.InvariantCulture) + "]");
        }

        public void Set(string field, bool value)
        {
            WriteField(field, value ? ",true]" : ",false]");
        }
    }

    // ── 各 ComponentKind 的薄壳（只声明 kind；字段读写统一走基类/ComponentRef）──
    // 为什么不全写成强类型属性：字段表在引擎 `component::schema()` 里，C# 侧再抄
    // 一份会与引擎分叉。只有**已验证字段名**的组件（Transform/Rigidbody/Collider）
    // 才给强类型属性，其余用 `ComponentRef.Get/Set` + `FieldNames()` 发现。

    public class Mesh : ComponentRef
    {
        public Mesh() : base("Mesh", 0) { }

        public string volume
        {
            get { return Get("volume"); }
            set { Set("volume", value); }
        }

        public string material
        {
            get { return Get("material"); }
            set { Set("material", value); }
        }

        public bool visible
        {
            get { return GetBool("visible"); }
            set { Set("visible", value); }
        }
    }

    /// 2D 精灵（契约第 1 节）。字段读写走基类 Get/Set（texture/frame/flip_x/
    /// flip_y/sorting_layer/order/color/... 均为契约字段，不另抄一份）；播放控制
    /// 对应契约第 5 节的 sprite_* 宿主函数。entity 由本组件自带，脚本无需手传。
    public class Sprite : ComponentRef
    {
        public Sprite() : base("Sprite", 0) { }

        /// 当前帧号（行优先）；宿主 sprite_frame(entity)。失败返回 0 并记日志。
        public int Frame()
        {
            if (gameObject == null) return 0;
            string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) + "]";
            string r = Host.Call("sprite_frame", args);
            if (!Host.Ok(r))
            {
                gameObject.LogError("Sprite.Frame failed: " + Host.Error(r));
                return 0;
            }
            return (int)Host.Num(r, 0.0);
        }

        /// 播放剪辑；loop/speed 省略时由引擎按剪辑配置/默认值处理。
        public bool Play(string clip)
        {
            return Play(clip, true, 1.0f);
        }

        public bool Play(string clip, bool loop)
        {
            return Play(clip, loop, 1.0f);
        }

        public bool Play(string clip, bool loop, float speed)
        {
            if (gameObject == null) return false;
            if (string.IsNullOrEmpty(clip))
            {
                gameObject.LogError("Sprite.Play: empty clip");
                return false;
            }
            string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) + "," +
                          Host.Quote(clip) + "," +
                          (loop ? "true" : "false") + "," +
                          speed.ToString("R", CultureInfo.InvariantCulture) + "]";
            string r = Host.Call("sprite_play", args);
            if (!Host.Ok(r))
            {
                gameObject.LogError("Sprite.Play failed: " + Host.Error(r));
                return false;
            }
            return Host.Num(r, 0.0) > 0.5;
        }

        public bool Stop() { return Emit("sprite_stop"); }

        public bool Pause() { return Emit("sprite_pause"); }

        public bool Resume() { return Emit("sprite_resume"); }

        /// 仅带 entity 的 sprite_* 控制调用；失败只记日志、返回 false，不抛异常。
        private bool Emit(string fn)
        {
            if (gameObject == null) return false;
            string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) + "]";
            string r = Host.Call(fn, args);
            if (!Host.Ok(r))
            {
                gameObject.LogError("Sprite." + fn + " failed: " + Host.Error(r));
                return false;
            }
            return Host.Num(r, 0.0) > 0.5;
        }
    }

    /// Unity 名 SpriteRenderer：契约 4.4 明确归一到引擎组件 "Sprite"（不是 Mesh）。
    /// 泛型 GetComponent<SpriteRenderer>()/AddComponent<SpriteRenderer>() 因此
    /// 拿到 kind="Sprite" 的句柄；需要 3D 网格请用 MeshRenderer/Mesh。
    public class SpriteRenderer : Sprite
    {
        public SpriteRenderer() : base() { }
    }

    /// 2D 逐帧动画剪辑（契约第 2 节）。clip/row/frames/fps/loop/playing/speed/
    /// sequence/autoplay/events 等字段用 Get/Set 读写；播放控制走 Sprite.Play/
    /// Stop/Pause（宿主函数统一是 sprite_*，没有单独的 anim_play）。
    public class SpriteAnimation : ComponentRef
    {
        public SpriteAnimation() : base("SpriteAnimation", 0) { }
    }

    public class Camera : ComponentRef
    {
        public Camera() : base("Camera", 0) { }

        public float fov
        {
            get { return GetFloat("fov"); }
            set { Set("fov", value); }
        }
    }

    public class Light : ComponentRef
    {
        public Light() : base("Light", 0) { }
    }

    public class Script : ComponentRef
    {
        public Script() : base("Script", 0) { }
    }

    public class Ui : ComponentRef
    {
        public Ui() : base("Ui", 0) { }
    }

    public class Audio : ComponentRef
    {
        public Audio() : base("Audio", 0) { }
    }

    /// Unity 风格音频源。字段名映射到引擎 `AudioComp`（`clip` / `volume` / `looping` /
    /// `spatial` / `min_dist` / `enabled`）；Unity 里没有对应字段的参数**不假装支持**：
    /// 读到的是 fallback、写会拿到宿主错误并记日志（见 GAP-A*）。
    public class AudioSource : ComponentRef
    {
        public AudioSource() : base("Audio", 0) { }

        /// `clip`：工程内 WAV/OGG 相对路径（空串 = 没挂音源）。
        public string clip
        {
            get { return Get("clip"); }
            set { Set("clip", value); }
        }

        public float volume
        {
            get { return GetFloat("volume"); }
            set { Set("volume", value); }
        }

        /// Unity `loop` ↔ 引擎字段 `looping`。
        public bool loop
        {
            get { return GetBool("looping"); }
            set { Set("looping", value); }
        }

        /// Unity `spatialBlend`（0=2D，1=3D）↔ 引擎 `spatial`（bool）。只支持 0/1 两档。
        public float spatialBlend
        {
            get { return GetBool("spatial") ? 1f : 0f; }
            set { Set("spatial", value > 0.5f); }
        }

        public float minDistance
        {
            get { return GetFloat("min_dist"); }
            set { Set("min_dist", value); }
        }

        public bool mute
        {
            get { return GetBool("mute"); }
            set { Set("mute", value); }
        }

        public float pitch
        {
            get { return GetFloat("pitch"); }
            set { Set("pitch", value); }
        }

        public float maxDistance
        {
            get { return GetFloat("max_distance"); }
            set { Set("max_distance", value); }
        }

        public bool playOnAwake
        {
            get { return GetBool("play_on_awake"); }
            set { Set("play_on_awake", value); }
        }

        public void Play()
        {
            Emit("audio_play");
        }

        public void Stop()
        {
            Emit("audio_stop");
        }

        public void Pause()
        {
            Emit("audio_pause");
        }

        public void Resume()
        {
            Emit("audio_resume");
        }

        /// `PlayOneShot(clip)` / `PlayOneShot(clip, volume)`：不打断当前 clip。
        public void PlayOneShot(string oneShotClip)
        {
            PlayOneShot(oneShotClip, 1f);
        }

        public void PlayOneShot(string oneShotClip, float oneShotVolume)
        {
            if (string.IsNullOrEmpty(oneShotClip))
            {
                if (gameObject != null) gameObject.LogError("AudioSource.PlayOneShot: empty clip");
                return;
            }
            string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) + "," +
                          Host.Quote(oneShotClip) + "," +
                          oneShotVolume.ToString("R", CultureInfo.InvariantCulture) + "]";
            string r = Host.Call("audio_play_oneshot", args);
            if (!Host.Ok(r)) gameObject.LogError("AudioSource.PlayOneShot failed: " + Host.Error(r));
        }

        /// 带 id 的通用音频调用（Play/Stop/Pause/Resume 共用），失败只记日志不抛。
        private void Emit(string fn)
        {
            if (gameObject == null) return;
            string args = "[" + gameObject.id.ToString(CultureInfo.InvariantCulture) + "]";
            string r = Host.Call(fn, args);
            if (!Host.Ok(r)) gameObject.LogError("AudioSource." + fn + " failed: " + Host.Error(r));
        }
    }

    /// Unity 的 `AudioListener`：BECF 里**没有**它的组件位（`ComponentKind` 不含 AudioListener），
    /// 侦听器是全局的，所以这里只暴露全局 `volume`。
    /// `AddComponent<AudioListener>()` 会走宿主并被拒（返回 null + 日志），不崩。
    public class AudioListener : ComponentRef
    {
        public AudioListener() : base("AudioListener", 0) { }

        public static float volume
        {
            get { return (float)Host.Num(Host.Call("audio_listener_volume", "[]"), 1.0); }
            set
            {
                string r = Host.Call("audio_listener_volume",
                    "[" + value.ToString("R", CultureInfo.InvariantCulture) + "]");
                if (!Host.Ok(r)) Host.Call("log", "[" + Host.Quote("AudioListener.volume set failed: " + Host.Error(r)) + "]");
            }
        }
    }

    public class Terrain : ComponentRef
    {
        public Terrain() : base("Terrain", 0) { }
    }

    public class Particle : ComponentRef
    {
        public Particle() : base("Particle", 0) { }
    }

    public class VolumeCloud : ComponentRef
    {
        public VolumeCloud() : base("VolumeCloud", 0) { }
    }

    /// 静态物理：**重力不是组件**，是全局设置（Unity 的 `Physics.gravity`）。
    /// 想在某个刚体上关重力用 `Rigidbody.useGravity = false`（组件字段 gravity）。
    public static class Physics
    {
        public static bool IsGrounded(GameObject go)
        {
            if (go == null) return false;
            string args = "[" + go.id.ToString(CultureInfo.InvariantCulture) + "]";
            return Host.Bool(Host.Call("is_grounded", args), false);
        }

        public static Vec3 gravity
        {
            get
            {
                Vec3 fallback = new Vec3(0f, -9.81f, 0f);
                return Host.Vec(Host.Call("get_gravity", "[]"), fallback);
            }
            set
            {
                string a = "[" + value.x.ToString("R", CultureInfo.InvariantCulture) + "," +
                           value.y.ToString("R", CultureInfo.InvariantCulture) + "," +
                           value.z.ToString("R", CultureInfo.InvariantCulture) + "]";
                string r = Host.Call("set_gravity", a);
                if (!Host.Ok(r)) Host.Call("log", "[" + Host.Quote("Physics.gravity set failed: " + Host.Error(r)) + "]");
            }
        }

        public static void Destroy(GameObject go)
        {
            if (go != null) go.Destroy();
        }
    }
}

// 文件信箱反向调用（2026-12-13，Experimental）。
//
// 与上面的 P/Invoke `Becf.Host` 不同：这里不依赖 mainstream.dll 导出符号，
// 而是把请求写成工作目录下的 becf_host_req.txt，等待 Rust 服务线程写
// becf_host_resp.txt。Rust 侧见 csharp/hostcall.rs。
//
// 严格 C#5：无字符串插值/元组/nameof/表达式体成员。
public static class BecfHost
{
    private const string ReqFile = "becf_host_req.txt";
    private const string RespFile = "becf_host_resp.txt";
    private const int TimeoutMs = 5000;
    private const int PollMs = 10;
    private const int IoRetries = 50;

    /// 调用一个 Rust 宿主函数，返回解码后的字符串：
    /// S→转义还原；F→数字文本；B1/B0→"true"/"false"；N→""；
    /// E...（宿主错误/未知名）按原样返回整行，不抛异常。
    public static string Call(string name, string arg)
    {
        string line = BecfGenerated.Bridge.Escape(name ?? "") + "\t" +
                      BecfGenerated.Bridge.Escape(arg ?? "");

        // 清掉上一次可能残留的响应，避免读到旧结果。
        TryDelete(RespFile);
        WriteWithRetry(ReqFile, line);

        DateTime deadline = DateTime.UtcNow.AddMilliseconds(TimeoutMs);
        while (DateTime.UtcNow < deadline)
        {
            if (File.Exists(RespFile))
            {
                string text = ReadWithRetry(RespFile);
                TryDelete(RespFile);
                return Decode(text);
            }
            Thread.Sleep(PollMs);
        }

        // 超时不抛异常：返回 E 行，让事件方法仍能正常结束（Dispatch 状态 0）。
        return "E" + BecfGenerated.Bridge.Escape(
            "host call timeout after " + TimeoutMs + "ms: " + (name ?? ""));
    }

    /// 便捷日志：等价于 Call("log", msg)，忽略返回值。
    public static void Log(string msg)
    {
        Call("log", msg ?? "");
    }

    private static string Decode(string text)
    {
        if (text == null || text.Length == 0) return "";
        char tag = text[0];
        string rest = text.Length > 1 ? text.Substring(1) : "";
        if (tag == 'S') return BecfGenerated.Bridge.Unescape(rest);
        if (tag == 'F') return rest;
        if (tag == 'B') return rest == "1" ? "true" : "false";
        if (tag == 'N') return "";
        // E<message> 以及任何未知标签：原样返回整行（含 E 前缀与转义），
        // 由脚本自行判断/展示，绝不在 C# 侧吞掉或改成异常。
        return text;
    }

    private static void WriteWithRetry(string path, string content)
    {
        for (int i = 0; i < IoRetries; i++)
        {
            try
            {
                File.WriteAllText(path, content, new UTF8Encoding(false));
                return;
            }
            catch (IOException)
            {
                Thread.Sleep(PollMs);
            }
        }
        // 重试耗尽后最后一次直接写：若仍失败则抛出，由 Dispatch 的 catch 记为托管异常。
        File.WriteAllText(path, content, new UTF8Encoding(false));
    }

    private static string ReadWithRetry(string path)
    {
        for (int i = 0; i < IoRetries; i++)
        {
            try
            {
                return File.ReadAllText(path, new UTF8Encoding(false));
            }
            catch (IOException)
            {
                Thread.Sleep(PollMs);
            }
        }
        return File.ReadAllText(path, new UTF8Encoding(false));
    }

    private static void TryDelete(string path)
    {
        for (int i = 0; i < IoRetries; i++)
        {
            try
            {
                if (File.Exists(path)) File.Delete(path);
                return;
            }
            catch (IOException)
            {
                Thread.Sleep(PollMs);
            }
            catch (UnauthorizedAccessException)
            {
                Thread.Sleep(PollMs);
            }
        }
    }
}
"#;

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

/// 一条 C# 编译诊断（文件 / 行 / 列 / CS 码 / 消息）。
///
/// 打包预检查（`becf-engine` 的 `--precompile-csharp`）逐条消费它，
/// 输出 `file:line:col: code message`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsDiag {
    /// csc 报告的文件路径；用户源文件会被规范化回调用方传入的 `file_name`。
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub code: String,
    pub message: String,
}

/// 解析一条 csc 诊断：`path(line,col): error CSxxxx: message`。
/// 解析失败返回 `None`（例如警告行、非诊断输出）。
pub fn parse_csc_diagnostic_full(line: &str) -> Option<CsDiag> {
    let trimmed = line.trim();
    let err_idx = trimmed.find(": error ")?;
    let head = &trimmed[..err_idx];
    let rest = &trimmed[err_idx + 7..]; // 跳过 ": error "
    // head 形如 `E:\...\Bad.cs(5,14)`；路径本身可能含括号（如 Program Files (x86)），
    // 因此用最后一对括号定位行列。
    let open = head.rfind('(')?;
    let close = head.rfind(')')?;
    let file = head[..open].trim().to_string();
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
    Some(CsDiag {
        file,
        line: ln,
        col,
        code,
        message: msg,
    })
}

/// 兼容旧调用：解析一条 csc 诊断并丢弃文件路径。
/// 返回 (line, col, code, message)。解析失败时 line/col=0。
pub fn parse_csc_diagnostic(line: &str) -> Option<(u32, u32, String, String)> {
    parse_csc_diagnostic_full(line)
        .map(|d| (d.line, d.col, d.code, d.message))
}

/// 本机 csc 是否可用（找不到编译器时返回 false，调用方据此 skip 而不是假装通过）。
pub fn csc_available() -> bool {
    csc_path().is_some()
}

/// 只做编译检查、不执行：成功返回 `Ok(())`；失败返回**逐条**诊断。
///
/// `file_name` 仅用于诊断文件名与用户源文件回显（可以是绝对路径）。
///
/// 行号口径：用户源码与生成的 harness 是**两个独立文件**一起传给 csc，
/// 用户文件从第 1 行开始，因此这里不需要做任何行号偏移/减法。
/// （若将来改成把 harness 拼在用户源码前面，必须把用户诊断行号减去
/// harness 行数。）
pub fn check_source(source: &str, file_name: &str) -> Result<(), Vec<CsDiag>> {
    let csc = match csc_path() {
        Some(p) => p,
        None => {
            return Err(vec![CsDiag {
                file: file_name.to_string(),
                line: 0,
                col: 0,
                code: "CS0000".to_string(),
                message: "未找到 .NET Framework 4.0 csc.exe（C:\\Windows\\Microsoft.NET\\Framework64\\v4.0.30319\\csc.exe）；可设置 BECF_CSC 指定。".to_string(),
            }]);
        }
    };

    let logical_name = file_name.to_string();
    let safe_name = sanitize_file_name(file_name);

    // 每次检查用独立临时目录（进程内自增序号 + 源码哈希），避免并发检查互相覆盖。
    static CHECK_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = CHECK_SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "becf_cs_check_{}_{}_{}",
        std::process::id(),
        seq,
        source_hash(source)
    ));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Err(vec![CsDiag {
            file: logical_name,
            line: 0,
            col: 0,
            code: "CS0000".to_string(),
            message: format!("创建临时检查目录失败 {}: {e}", dir.display()),
        }]);
    }

    let user_path = dir.join(&safe_name);
    let harness_path = dir.join("becf_harness.cs");
    let out_dll = dir.join("check.dll");

    let write_user = std::fs::write(&user_path, source);
    let write_harness = std::fs::write(&harness_path, harness_source());
    if let Err(e) = write_user.or(write_harness) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(vec![CsDiag {
            file: logical_name,
            line: 0,
            col: 0,
            code: "CS0000".to_string(),
            message: format!("写检查源码失败: {e}"),
        }]);
    }

    let output = Command::new(&csc)
        .arg("/nologo")
        .arg("/utf8output")
        .arg("/target:library")
        .arg(format!("/out:{}", out_dll.display()))
        .arg(&user_path)
        .arg(&harness_path)
        .output();

    let result = match output {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
            let stdout = String::from_utf8_lossy(&out.stdout);
            if !stdout.trim().is_empty() {
                text.push('\n');
                text.push_str(&stdout);
            }

            if out.status.success() && out_dll.exists() {
                Ok(())
            } else {
                let mut diags: Vec<CsDiag> = text
                    .lines()
                    .filter_map(parse_csc_diagnostic_full)
                    .map(|mut d| {
                        // 用户文件诊断：把临时路径规范化回调用方给的逻辑文件名；
                        // harness 等其它文件保留 csc 原始路径。
                        let base = Path::new(&d.file)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("");
                        if base == safe_name {
                            d.file = logical_name.clone();
                        }
                        d
                    })
                    .collect();

                if diags.is_empty() {
                    diags.push(CsDiag {
                        file: logical_name,
                        line: 0,
                        col: 0,
                        code: "CS0000".to_string(),
                        message: if text.trim().is_empty() {
                            "csc 编译失败且无结构化诊断（退出码非 0）".to_string()
                        } else {
                            format!("csc 编译失败（无结构化诊断）：{}", text.trim())
                        },
                    });
                }
                Err(diags)
            }
        }
        Err(e) => Err(vec![CsDiag {
            file: logical_name,
            line: 0,
            col: 0,
            code: "CS0000".to_string(),
            message: format!("启动 csc 失败: {e}"),
        }]),
    };

    // 检查目录是临时的，无论成败都清理（DLL 不执行、不留缓存）。
    let _ = std::fs::remove_dir_all(&dir);
    result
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

    // 哈希同时纳入 harness 版本，避免模板升级后复用旧 DLL。
    let hash = source_hash(&format!("{HARNESS_VERSION}\n{source}"));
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
        .arg("/utf8output")
        .arg("/target:library")
        // 正式包：不产 PDB、不嵌源码路径、优化 IL、确定性构建。
        .arg("/debug-")
        .arg("/optimize+")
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

    #[test]
    fn harness_placeholder_is_substituted_and_namespace_present() {
        let h = harness_source();
        // 占位符必须已被替换成实际 dll 名，否则 DllImport 解析不到（0x8007007E 类故障）。
        assert!(!h.contains("__HOST_DLL__"), "占位符未替换");
        assert!(h.contains("DllImport(\""), "缺 DllImport");
        // 脚本侧门面：namespace Becf / class Host / Call/Ok/Num（pack 侧 HARNESS_SHIM 同名）。
        assert!(h.contains("namespace Becf"), "缺 Becf 命名空间");
        assert!(h.contains("public static class Host"), "缺 Becf.Host");
        assert!(h.contains("LPUTF8Str"), "参数必须按 UTF-8 编组（否则中文变 ?）");
    }

    #[test]
    fn harness_exposes_unity_component_surface() {
        let h = harness_source();
        for needle in [
            "class GameObject",
            "class Component",
            "class ComponentRef",
            "class Transform",
            "class Rigidbody",
            "class BoxCollider",
            "class SphereCollider",
            "class CapsuleCollider",
            "class CharacterController",
            "class Mesh",
            "class Sprite",
            "class SpriteRenderer",
            "class SpriteAnimation",
            "sprite_play",
            "sprite_frame",
            "class Camera",
            "class Light",
            "class Script",
            "class Ui",
            "class Audio",
            "class Terrain",
            "class Particle",
            "class VolumeCloud",
            "class AudioSource",
            "class AudioListener",
            "static class Physics",
            "\"audio_play\"",
            "\"audio_play_oneshot\"",
            "\"audio_listener_volume\"",
            "TryGetComponent<T>",
            "GetComponents<T>",
            "AddComponent(string kind)",
            "GetComponent(string kind)",
            "\"add_component\"",
            "\"get_component\"",
            "\"set_rigidbody_velocity\"",
            "\"set_component\"",
            "\"remove_component\"",
            "\"components\"",
            "\"rigidbody_velocity\"",
            "\"add_force\"",
            "\"is_grounded\"",
            "\"set_gravity\"",
        ] {
            assert!(h.contains(needle), "harness 缺少 {needle}");
        }
    }

    /// 回归：一段典型「运行时自动加组件 + 起跳」的脚本必须能编过。
    /// 若 harness 的泛型约束/命名空间出问题，这里会先炸，而不是等到用户工程。
    #[test]
    fn unity_style_script_compiles_against_harness() {
        if !csc_available() {
            eprintln!("skip：未找到 csc.exe");
            return;
        }
        let src = "using System;\nusing Becf;\n\npublic static class Jump\n{\n    private static GameObject go;\n    private static Rigidbody rb;\n\n    public static string on_start(string arg)\n    {\n        go = GameObject.Self();\n        rb = go.AddComponent<Rigidbody>();\n        BoxCollider box = go.AddComponent<BoxCollider>();\n        rb.useGravity = true;\n        rb.mass = 1.0f;\n        Mesh m = go.GetComponent<Mesh>();\n        bool has = go.TryGetComponent<BoxCollider>(out box);\n        Light[] lights = go.GetComponents<Light>();\n        ComponentRef cloud = go.AddComponent(\"VolumeCloud\");\n        string[] fields = cloud.FieldNames();\n        Physics.gravity = new Vec3(0f, -9.81f, 0f);\n        return has ? \"ok\" + m.ToString() + lights.Length + fields.Length : \"no\";\n    }\n\n    public static string on_update(string dt)\n    {\n        if (Physics.IsGrounded(go))\n        {\n            Vec3 v = rb.velocity;\n            v.y = 6.5f;\n            rb.velocity = v;\n        }\n        return rb.velocity.ToString();\n    }\n}\n";
        check_source(src, "proj/scripts/jump.cs").unwrap();
    }

    /// 音频脚本（AudioSource/AudioListener）也必须能编过。
    #[test]
    fn audio_script_compiles_against_harness() {
        if !csc_available() {
            eprintln!("skip：未找到 csc.exe");
            return;
        }
        let src = "using Becf;\n\npublic static class SfxDemo\n{\n    public static string on_start(string a)\n    {\n        GameObject go = GameObject.Self();\n        AudioSource src = go.AddComponent<AudioSource>();\n        if (src == null) return \"no-audio\";\n        src.clip = \"assets/audio/hit.wav\";\n        src.volume = 0.8f;\n        src.loop = false;\n        src.spatialBlend = 0f;\n        src.minDistance = 1f;\n        src.Play();\n        src.PlayOneShot(\"assets/audio/hit.wav\", 0.5f);\n        AudioListener.volume = 0.9f;\n        AudioSource again = go.GetComponent<AudioSource>();\n        return again == null ? \"no-get\" : again.clip;\n    }\n}\n";
        check_source(src, "proj/scripts/sfx.cs").unwrap();
    }

    /// 2D 精灵：Sprite 便捷方法 + SpriteRenderer 别名映射 + SpriteAnimation 壳必须能编过。
    #[test]
    fn sprite_script_compiles_against_harness() {
        if !csc_available() {
            eprintln!("skip：未找到 csc.exe");
            return;
        }
        let src = "using Becf;\n\npublic static class SpriteDemo\n{\n    public static string on_start(string a)\n    {\n        GameObject go = GameObject.Self();\n        Sprite s = go.AddComponent<Sprite>();\n        if (s == null) return \"no-sprite\";\n        s.Set(\"texture\", \"assets/art/chars/adv_a.png\");\n        bool ok = s.Play(\"walk\", true, 1.0f);\n        int frame = s.Frame();\n        s.Pause();\n        s.Resume();\n        s.Stop();\n        SpriteRenderer sr = go.GetComponent<SpriteRenderer>();\n        SpriteAnimation anim = go.AddComponent<SpriteAnimation>();\n        return ok ? (\"ok\" + frame + (sr != null) + (anim != null)) : \"fail\";\n    }\n}\n";
        check_source(src, "proj/scripts/sprite.cs").unwrap();
    }

    /// 真实项目脚本（`E:\飞机大战\scripts\jump.cs`）必须能编过。
    /// 环境里没有这个文件时跳过（CI/别的机器不因此变红）。
    #[test]
    fn project_jump_script_compiles_when_present() {
        if !csc_available() {
            eprintln!("skip：未找到 csc.exe");
            return;
        }
        let path = std::env::var("BECF_JUMP_SCRIPT").unwrap_or_else(|_| {
            r"E:\飞机大战\art\dev\physics\jump.cs.txt".to_string()
        });
        let p = std::path::Path::new(&path);
        if !p.exists() {
            eprintln!("skip：{} 不存在", p.display());
            return;
        }
        let src = std::fs::read_to_string(p).expect("读 jump.cs");
        match check_source(&src, "proj/scripts/jump.cs") {
            Ok(()) => {}
            Err(diags) => panic!("jump.cs 编译失败：{diags:?}"),
        }

        let audio = std::path::Path::new(r"E:\飞机大战\art\dev\audio\audio_demo.cs.txt");
        if audio.exists() {
            let src2 = std::fs::read_to_string(audio).expect("读 audio_demo.cs");
            match check_source(&src2, "proj/scripts/audio_demo.cs") {
                Ok(()) => {}
                Err(diags) => panic!("audio_demo.cs 编译失败：{diags:?}"),
            }
        }
    }

    #[test]
    fn script_using_becf_host_compiles_against_harness() {
        if !csc_available() {
            eprintln!("skip：未找到 csc.exe");
            return;
        }
        // 回归用例：曾因 harness 缺 `namespace Becf` 导致「合法脚本被判 CS0103」。
        let src = "public static class P\n{\n    public static string on_start(string a)\n    {\n        Becf.Host.Call(\"log\", \"[P] hi\");\n        string r = Becf.Host.Call(\"self_name\", \"[]\");\n        double n = Becf.Host.Num(r, 0.0);\n        bool ok = Becf.Host.Ok(r);\n        return ok ? \"y\" : \"n\" + n.ToString();\n    }\n}\n";
        check_source(src, "proj/scripts/p_host.cs").unwrap();
    }

    #[test]
    fn check_source_reports_user_line_numbers() {
        if !csc_available() {
            eprintln!("skip check_source 真实编译：未找到 csc.exe");
            return;
        }
        // 合法源码：只检查不执行，应 Ok。
        check_source(
            "public static class Ok { public static string on_x(string s) { return s; } }",
            "script.cs",
        )
        .unwrap();

        // 非法源码：必须带真实用户文件行号（第 2 行）与 CS 码。
        let src = "public static class Bad {\n    public static void on_x() { undefinedName(); }\n}\n";
        let diags = check_source(src, "proj/scripts/bad.cs").unwrap_err();
        assert!(!diags.is_empty(), "应至少一条诊断");
        let d = diags
            .iter()
            .find(|d| d.line >= 1 && d.code.starts_with("CS"))
            .expect("应含带行号的 CS 诊断");
        assert_eq!(d.line, 2, "用户源码第 2 行，实际 {}", d.line);
        assert!(d.col >= 1);
        assert!(d.file.ends_with("bad.cs"), "file 应规范化为逻辑名：{}", d.file);
        assert!(d.message.contains("undefinedName") || d.message.contains("不存在"));
    }

    #[test]
    fn check_source_missing_compiler_is_explicit() {
        // 直接验证“无编译器”分支的结构（本机有 csc 时不会走到，仅保证类型/字段完整）。
        if csc_available() {
            return;
        }
        let err = check_source("class A {}", "a.cs").unwrap_err();
        assert_eq!(err.len(), 1);
        assert_eq!(err[0].code, "CS0000");
        assert!(err[0].message.contains("csc"));
    }
}
