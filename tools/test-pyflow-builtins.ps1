# 验证 pyflow.dll 静态内建模块可导入。
# 用法: pwsh -File test-pyflow-builtins.ps1 [-DllPath <path>]
param(
    [string]$DllPath = ''
)

$ErrorActionPreference = 'Stop'
if (-not (Test-Path -LiteralPath $DllPath)) { throw "DLL 不存在: $DllPath" }

$code = @"
using System;
using System.Runtime.InteropServices;
public static class PyFlowBuiltinsProbe {
    [DllImport(@"$DllPath")] public static extern int pyflow_init();
    [DllImport(@"$DllPath", CharSet=CharSet.Ansi)] public static extern int pyflow_run_source(string src, string filename, int mode, out IntPtr err);
    [DllImport("kernel32.dll")] public static extern IntPtr LocalFree(IntPtr p);
}
"@
Add-Type -TypeDefinition $code

$rc = [PyFlowBuiltinsProbe]::pyflow_init()
if ($rc -ne 0) { throw "pyflow_init failed: $rc" }

$src = @'
import _io,_abc,atexit,faulthandler,nt,_tracemalloc,_signal,_stat,_locale,_codecs,_weakref,_collections,_functools,_sre,_string,_random,math,time,errno,_thread,_warnings
'@
$err = [IntPtr]::Zero
$rc = [PyFlowBuiltinsProbe]::pyflow_run_source($src, '<builtins-probe>', 257, [ref]$err)
$text = if ($err -ne [IntPtr]::Zero) {
    [Runtime.InteropServices.Marshal]::PtrToStringAnsi($err)
} else { '' }
if ($err -ne [IntPtr]::Zero) { [void][PyFlowBuiltinsProbe]::LocalFree($err) }

Write-Host "rc=$rc output=$text"
if ($rc -ne 0) { exit 1 }
Write-Host 'PYFLOW_BUILTINS_OK'
