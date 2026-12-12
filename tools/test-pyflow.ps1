# 直接加载 pyflow.dll 做最小验收。不依赖 runtime\python、python311.dll 或外部 Lib。
param(
    [Parameter(Mandatory = $true)]
    [string]$DllPath,
    [string]$PybePath,
    [switch]$KeepPybe
)

$ErrorActionPreference = 'Stop'
$DllPath = [System.IO.Path]::GetFullPath($DllPath)
if (-not (Test-Path -LiteralPath $DllPath)) { throw "找不到 pyflow.dll: $DllPath" }

$cs = @'
using System;
using System.Runtime.InteropServices;

public static class PyFlowNative {
    [DllImport("kernel32.dll", SetLastError=true)]
    public static extern IntPtr LoadLibraryEx(string path, IntPtr file, uint flags);

    [DllImport("kernel32.dll")]
    public static extern IntPtr GetProcAddress(IntPtr module, string name);

    [DllImport("kernel32.dll")]
    public static extern IntPtr LocalFree(IntPtr p);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    public delegate IntPtr VersionFn();

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    public delegate int InitFn();

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    public delegate int RunSourceFn(string source, string filename, int mode, out IntPtr output);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    public delegate int RunPybeFn(string pathOrBlob, UIntPtr len, out IntPtr output);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    public delegate int RegisterHostFn(IntPtr vtable);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    public delegate void ShutdownFn();

    public static T Delegate<T>(IntPtr module, string name) where T : Delegate {
        IntPtr p = GetProcAddress(module, name);
        if (p == IntPtr.Zero) throw new Exception("缺少导出: " + name);
        return (T)(object)Marshal.GetDelegateForFunctionPointer(p, typeof(T));
    }
}
'@
Add-Type -TypeDefinition $cs -Language CSharp

$LOAD_WITH_ALTERED_SEARCH_PATH = 0x8
$h = [PyFlowNative]::LoadLibraryEx($DllPath, [IntPtr]::Zero, $LOAD_WITH_ALTERED_SEARCH_PATH)
if ($h -eq [IntPtr]::Zero) {
    $err = [System.Runtime.InteropServices.Marshal]::GetLastWin32Error()
    throw "LoadLibraryEx 失败 Win32Error=$err"
}

function Get-PyDelegate([Type]$FnType, [IntPtr]$Module, [string]$Name) {
    $m = [PyFlowNative].GetMethod('Delegate').MakeGenericMethod($FnType)
    $m.Invoke($null, @($Module, $Name))
}
$version = Get-PyDelegate ([PyFlowNative+VersionFn]) $h 'pyflow_version'
$init = Get-PyDelegate ([PyFlowNative+InitFn]) $h 'pyflow_init'
$runSource = Get-PyDelegate ([PyFlowNative+RunSourceFn]) $h 'pyflow_run_source'
$runPybe = Get-PyDelegate ([PyFlowNative+RunPybeFn]) $h 'pyflow_run_pybe'
$register = Get-PyDelegate ([PyFlowNative+RegisterHostFn]) $h 'pyflow_register_host'
$shutdown = Get-PyDelegate ([PyFlowNative+ShutdownFn]) $h 'pyflow_shutdown'

function Read-Output([IntPtr]$p) {
    if ($p -eq [IntPtr]::Zero) { return $null }
    try { return [Runtime.InteropServices.Marshal]::PtrToStringAnsi($p) }
    finally { [void][PyFlowNative]::LocalFree($p) }
}

function Invoke-Source([string]$Source, [int]$Mode, [string]$Label) {
    $out = [IntPtr]::Zero
    $rc = $runSource.Invoke($Source, '<selftest>', $Mode, [ref]$out)
    $text = Read-Output $out
    Write-Host ("[{0}] rc={1} output={2}" -f $Label, $rc, $text)
    if ($rc -ne 0) { throw "$Label 失败: $text" }
    return $text
}

Write-Host ("version={0}" -f ([Runtime.InteropServices.Marshal]::PtrToStringAnsi($version.Invoke())))
$initRc = $init.Invoke()
Write-Host "init=$initRc"
if ($initRc -ne 0) { throw 'pyflow_init 失败' }

$onePlusTwo = Invoke-Source 'return 1+2' 258 'return-1+2'
if ($onePlusTwo -ne '3') { throw "1+2 返回不是 3: $onePlusTwo" }

Invoke-Source @'
import json, re, math, collections
assert json.dumps({"ok": True, "n": 3}) == '{"ok": true, "n": 3}'
assert re.search(r"a\d", "xa1") is not None
assert math.isclose(math.sqrt(4), 2.0)
assert collections.Counter("aab")["a"] == 2
'@ 257 'stdlib-json-re-math-collections' | Out-Null

$drawImport = Invoke-Source @'
import pyflow
import pyflow.draw
import pyflow.node
assert callable(pyflow.draw.rect)
assert callable(pyflow.node.create)
try:
    pyflow.node.create("bad3d", "Mesh")
except RuntimeError as ex:
    assert "3D" in str(ex)
else:
    raise AssertionError("3D 节点未被拒绝")
'@ 257 'frozen-pyflow-draw-node'
Write-Host "[frozen-pyflow-draw-node] $drawImport"

if ($PybePath) {
    if (-not (Test-Path -LiteralPath $PybePath)) { throw "PYBE 不存在: $PybePath" }
    $out = [IntPtr]::Zero
    $rc = $runPybe.Invoke($PybePath, [UIntPtr]::Zero, [ref]$out)
    $text = Read-Output $out
    Write-Host "[pybe-file] rc=$rc output=$text"
    if ($rc -ne 0) { throw "PYBE 加载失败: $text" }
} else {
    # 构造源码型 PYBE：magic/version/abi/sha/body_len/body/crc。
    $source = [Text.Encoding]::UTF8.GetBytes("return 40+2")
    $sha = [System.Security.Cryptography.SHA256]::Create().ComputeHash($source)
    $abi = [Text.Encoding]::ASCII.GetBytes('cp311-x64')
    $abiBuf = New-Object byte[] 16
    [Array]::Copy($abi, $abiBuf, [Math]::Min(15, $abi.Length))
    $ms = New-Object IO.MemoryStream
    $bw = New-Object IO.BinaryWriter($ms)
    $bw.Write([Text.Encoding]::ASCII.GetBytes('PYBE01'))
    $bw.Write([byte]0); $bw.Write([byte]0)
    $bw.Write([uint32]1)
    $bw.Write($abiBuf)
    $bw.Write($sha)
    $bw.Write([uint64]$source.Length)
    $bw.Write($source)
    # pyflow 当前不校验尾部 CRC；测试容器写 0 即可。
    $bw.Write([uint32]0)
    $bw.Flush()
    $tempPybe = Join-Path $env:TEMP ("pyflow-selftest-{0}.pybe" -f ([Guid]::NewGuid().ToString('N')))
    [IO.File]::WriteAllBytes($tempPybe, $ms.ToArray())
    $bw.Close(); $ms.Close()
    try {
        $out = [IntPtr]::Zero
        $rc = $runPybe.Invoke($tempPybe, [UIntPtr]::Zero, [ref]$out)
        $text = Read-Output $out
        Write-Host "[pybe-source] rc=$rc output=$text"
        if ($rc -ne 0 -or $text -ne '42') { throw "源码型 PYBE 失败: rc=$rc text=$text" }
    } finally {
        if (-not $KeepPybe) { Remove-Item -LiteralPath $tempPybe -Force -ErrorAction SilentlyContinue }
    }
}

$shutdown.Invoke()
Write-Host 'PYFLOW_SELFTEST_OK'
