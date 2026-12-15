// becf_memloader：把打包期编译好的 C# 脚本程序集（BECFPKG1 内的 PE 字节）
// 通过 Assembly.Load(byte[]) 载入默认 AppDomain，再反射调用脚本自带的
// BecfGenerated.Bridge.Dispatch(string)。
//
// 为什么需要这个引导器：ICLRRuntimeHost.ExecuteInDefaultAppDomain 只接受
// 磁盘程序集路径，无法直接传字节；正式包又不允许保留 scripts/*.dll。
// 因此本引导器是一个**引擎运行时二进制**（随 mainstream.dll 内嵌，首次使用
// 时释放到系统临时目录），不是游戏脚本，也不放在 scripts/ 下。
//
// 外层 payload（Rust 拼装）：
//   <base64(脚本程序集 PE)>\t<原始 Dispatch payload>
// 原始 Dispatch payload 仍为：eventName \t arg \t resultPath \t errorPath
// （字段内的 tab/换行/反斜杠已由 Rust escape_field 转义，故按真实 tab 切分安全）。
//
// 兼容 .NET Framework 4.x 自带 csc（C# 5）：不用表达式体、字符串插值、nameof。
using System;
using System.Globalization;
using System.IO;
using System.Reflection;
using System.Security.Cryptography;
using System.Text;

namespace BecfGenerated
{
    public static class MemLoader
    {
        // 进程内缓存：脚本程序集只 Load 一次，否则每次事件都是新 Assembly，
        // C# 静态字段（玩家坐标/冷却/游戏状态）会全部重置。
        private static readonly object Gate = new object();
        private static Assembly s_assembly;
        private static MethodInfo s_dispatch;
        private static int s_peLength;
        private static string s_peHash;

        public static int Dispatch(string payload)
        {
            if (payload == null) payload = "";

            int firstTab = payload.IndexOf('\t');
            string b64;
            string inner;
            if (firstTab < 0)
            {
                b64 = payload;
                inner = "";
            }
            else
            {
                b64 = payload.Substring(0, firstTab);
                inner = payload.Substring(firstTab + 1);
            }

            string errorPath = ExtractErrorPath(inner);

            try
            {
                byte[] pe = Convert.FromBase64String(b64);
                MethodInfo dispatch;

                lock (Gate)
                {
                    string hash = Sha256Hex(pe);
                    if (s_assembly == null || s_peLength != pe.Length ||
                        !string.Equals(s_peHash, hash, StringComparison.Ordinal))
                    {
                        // 关键：内存加载，绝不写脚本 DLL 到磁盘；同一 PE 只 Load 一次。
                        Assembly asm = Assembly.Load(pe);
                        Type bridge = asm.GetType("BecfGenerated.Bridge");
                        if (bridge == null)
                        {
                            WriteError(errorPath,
                                "内存程序集缺少 BecfGenerated.Bridge 类型（harness 版本不匹配？）");
                            return 1;
                        }

                        MethodInfo mi = bridge.GetMethod(
                            "Dispatch",
                            BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Static);
                        if (mi == null)
                        {
                            WriteError(errorPath,
                                "BecfGenerated.Bridge.Dispatch(string) 不存在（harness 版本不匹配？）");
                            return 1;
                        }

                        s_assembly = asm;
                        s_dispatch = mi;
                        s_peLength = pe.Length;
                        s_peHash = hash;
                    }
                    dispatch = s_dispatch;

                    // 脚本静态状态不是线程安全的；缓存查找、加载和事件调用在同一把锁内串行。
                    object ret = dispatch.Invoke(null, new object[] { inner });
                    if (ret is int)
                    {
                        return (int)ret;
                    }
                    return 0;
                }
            }
            catch (TargetInvocationException tie)
            {
                Exception real = tie.InnerException ?? (Exception)tie;
                WriteError(errorPath,
                    "MemLoader 反射调用失败：" + real.GetType().FullName + ": " + real.Message);
                return 1;
            }
            catch (Exception ex)
            {
                WriteError(errorPath,
                    "MemLoader 加载/调用失败：" + ex.GetType().FullName + ": " + ex.Message);
                return 1;
            }
        }

        private static string Sha256Hex(byte[] data)
        {
            using (SHA256 sha = SHA256.Create())
            {
                byte[] d = sha.ComputeHash(data);
                StringBuilder sb = new StringBuilder(d.Length * 2);
                for (int i = 0; i < d.Length; i++) sb.Append(d[i].ToString("x2", CultureInfo.InvariantCulture));
                return sb.ToString();
            }
        }

        // 从内层 payload 的第 4 个字段取 errorPath（仅用于引导器自身报错）。
        private static string ExtractErrorPath(string inner)
        {
            if (string.IsNullOrEmpty(inner)) return "";
            string[] fields = inner.Split('\t');
            if (fields.Length < 4) return "";
            return Unescape(fields[3]);
        }

        private static void WriteError(string path, string message)
        {
            if (string.IsNullOrEmpty(path)) return;
            try { File.WriteAllText(path, message ?? ""); }
            catch { /* 错误文件写失败时静默，Rust 侧会按空错误处理 */ }
        }

        // 与 harness 的 Unescape 保持一致（只处理 \t \n \r \\）。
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
