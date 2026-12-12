# 直接加载 pyflow.dll，注册 C vtable，验证 draw/node/becf.call 宿主回调。
# 不加载 runtime\python、python311.dll 或外部 Lib。
param(
    [Parameter(Mandatory = $true)]
    [string]$DllPath
)

$ErrorActionPreference = 'Stop'
$DllPath = [System.IO.Path]::GetFullPath($DllPath)
if (-not (Test-Path -LiteralPath $DllPath)) { throw "找不到 pyflow.dll: $DllPath" }

$cs = @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class PyFlowHostTest {
    public static readonly List<string> Calls = new List<string>();

    [DllImport("kernel32.dll", SetLastError=true)]
    public static extern IntPtr LoadLibraryEx(string path, IntPtr file, uint flags);
    [DllImport("kernel32.dll")]
    public static extern IntPtr GetProcAddress(IntPtr module, string name);
    [DllImport("kernel32.dll")]
    public static extern IntPtr LocalFree(IntPtr p);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate IntPtr VersionFn();
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int InitFn();
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int RunSourceFn(string source, string filename, int mode, out IntPtr output);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int RunPybeFn(string pathOrBlob, UIntPtr len, out IntPtr output);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int RegisterHostFn(IntPtr vtable);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate void ShutdownFn();

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int LogFn(int level, IntPtr message);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int RectFn(double x, double y, double w, double h, uint color);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int TextFn(double x, double y, IntPtr text, double size, uint color);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int SpriteFn(IntPtr id, double x, double y, double w, double h, double rotation, double alpha);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int TextureFn(IntPtr id, IntPtr path);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int HudCreateFn(IntPtr id, IntPtr kind, double x, double y, double w, double h);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int IdTextFn(IntPtr id, IntPtr text);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int IdBoolFn(IntPtr id, int visible);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int NodeCreateFn(IntPtr id, IntPtr kind, double x, double y);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int IdFn(IntPtr id);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int NodeXYFn(IntPtr id, double x, double y);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int NodeLayerFn(IntPtr id, int layer);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int EmitFn(IntPtr name, IntPtr payload);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] public delegate int HostCallFn(IntPtr name, IntPtr args, out IntPtr output);

    [StructLayout(LayoutKind.Sequential)]
    public struct VTable {
        public uint AbiVersion;
        public uint Size;
        public IntPtr Log;
        public IntPtr Rect;
        public IntPtr Text;
        public IntPtr Sprite;
        public IntPtr Texture;
        public IntPtr HudCreate;
        public IntPtr HudSetText;
        public IntPtr HudSetVisible;
        public IntPtr NodeCreate;
        public IntPtr NodeDestroy;
        public IntPtr NodeSetVisible;
        public IntPtr NodeSetPosition;
        public IntPtr NodeSetLayer;
        public IntPtr EmitEvent;
        public IntPtr HostCall;
    }

    static string S(IntPtr p) => p == IntPtr.Zero ? "" : Marshal.PtrToStringAnsi(p);
    static IntPtr P(string s) {
        byte[] b = Encoding.UTF8.GetBytes(s + "\0");
        IntPtr p = Marshal.AllocHGlobal(b.Length);
        Marshal.Copy(b, 0, p, b.Length);
        return p;
    }
    static void Free(IntPtr p) { if (p != IntPtr.Zero) Marshal.FreeHGlobal(p); }

    public static int OnLog(int level, IntPtr message) { Calls.Add("log:" + S(message)); return 0; }
    public static int OnRect(double x, double y, double w, double h, uint color) {
        Calls.Add($"rect:{x},{y},{w},{h},{color}"); return 0;
    }
    public static int OnText(double x, double y, IntPtr text, double size, uint color) {
        Calls.Add($"text:{x},{y},{S(text)},{size},{color}"); return 0;
    }
    public static int OnSprite(IntPtr id, double x, double y, double w, double h, double r, double a) {
        Calls.Add($"sprite:{S(id)}:{x},{y},{w},{h},{r},{a}"); return 0;
    }
    public static int OnTexture(IntPtr id, IntPtr path) { Calls.Add($"texture:{S(id)}:{S(path)}"); return 0; }
    public static int OnHudCreate(IntPtr id, IntPtr kind, double x, double y, double w, double h) {
        Calls.Add($"hud_create:{S(id)}:{S(kind)}:{x},{y},{w},{h}"); return 0;
    }
    public static int OnHudText(IntPtr id, IntPtr text) { Calls.Add($"hud_text:{S(id)}:{S(text)}"); return 0; }
    public static int OnHudVisible(IntPtr id, int visible) { Calls.Add($"hud_visible:{S(id)}:{visible}"); return 0; }
    public static int OnNodeCreate(IntPtr id, IntPtr kind, double x, double y) {
        Calls.Add($"node_create:{S(id)}:{S(kind)}:{x},{y}"); return 0;
    }
    public static int OnNodeDestroy(IntPtr id) { Calls.Add($"node_destroy:{S(id)}"); return 0; }
    public static int OnNodeVisible(IntPtr id, int visible) { Calls.Add($"node_visible:{S(id)}:{visible}"); return 0; }
    public static int OnNodePosition(IntPtr id, double x, double y) { Calls.Add($"node_position:{S(id)}:{x},{y}"); return 0; }
    public static int OnNodeLayer(IntPtr id, int layer) { Calls.Add($"node_layer:{S(id)}:{layer}"); return 0; }
    public static int OnEmit(IntPtr name, IntPtr payload) { Calls.Add($"emit:{S(name)}:{S(payload)}"); return 0; }
    public static int OnHostCall(IntPtr name, IntPtr args, out IntPtr output) {
        string n = S(name), a = S(args);
        Calls.Add($"host_call:{n}:{a}");
        string result = n == "ping" ? "3" : "null";
        byte[] b = Encoding.UTF8.GetBytes(result + "\0");
        output = Marshal.AllocHGlobal(b.Length);
        Marshal.Copy(b, 0, output, b.Length);
        return 0;
    }

    public static T Delegate<T>(IntPtr module, string name) where T : Delegate {
        IntPtr p = GetProcAddress(module, name);
        if (p == IntPtr.Zero) throw new Exception("缺少导出: " + name);
        return (T)(object)Marshal.GetDelegateForFunctionPointer(p, typeof(T));
    }

    public static IntPtr BuildVTable(out IntPtr storage, out Delegate[] keepAlive) {
        var d = new Delegate[] {
            new LogFn(OnLog), new RectFn(OnRect), new TextFn(OnText), new SpriteFn(OnSprite),
            new TextureFn(OnTexture), new HudCreateFn(OnHudCreate), new IdTextFn(OnHudText),
            new IdBoolFn(OnHudVisible), new NodeCreateFn(OnNodeCreate), new IdFn(OnNodeDestroy),
            new IdBoolFn(OnNodeVisible), new NodeXYFn(OnNodePosition), new NodeLayerFn(OnNodeLayer),
            new EmitFn(OnEmit), new HostCallFn(OnHostCall)
        };
        keepAlive = d;
        var vt = new VTable {
            AbiVersion = 1,
            Size = (uint)Marshal.SizeOf<VTable>(),
            Log = Marshal.GetFunctionPointerForDelegate(d[0]),
            Rect = Marshal.GetFunctionPointerForDelegate(d[1]),
            Text = Marshal.GetFunctionPointerForDelegate(d[2]),
            Sprite = Marshal.GetFunctionPointerForDelegate(d[3]),
            Texture = Marshal.GetFunctionPointerForDelegate(d[4]),
            HudCreate = Marshal.GetFunctionPointerForDelegate(d[5]),
            HudSetText = Marshal.GetFunctionPointerForDelegate(d[6]),
            HudSetVisible = Marshal.GetFunctionPointerForDelegate(d[7]),
            NodeCreate = Marshal.GetFunctionPointerForDelegate(d[8]),
            NodeDestroy = Marshal.GetFunctionPointerForDelegate(d[9]),
            NodeSetVisible = Marshal.GetFunctionPointerForDelegate(d[10]),
            NodeSetPosition = Marshal.GetFunctionPointerForDelegate(d[11]),
            NodeSetLayer = Marshal.GetFunctionPointerForDelegate(d[12]),
            EmitEvent = Marshal.GetFunctionPointerForDelegate(d[13]),
            HostCall = Marshal.GetFunctionPointerForDelegate(d[14])
        };
        storage = Marshal.AllocHGlobal(Marshal.SizeOf<VTable>());
        Marshal.StructureToPtr(vt, storage, false);
        return storage;
    }
}
'@
Add-Type -TypeDefinition $cs -Language CSharp

$h = [PyFlowHostTest]::LoadLibraryEx($DllPath, [IntPtr]::Zero, 0x8)
if ($h -eq [IntPtr]::Zero) { throw "LoadLibraryEx 失败 Win32=$([Runtime.InteropServices.Marshal]::GetLastWin32Error())" }
function Get-PyHostDelegate([Type]$FnType, [IntPtr]$Module, [string]$Name) {
    $m = [PyFlowHostTest].GetMethod('Delegate').MakeGenericMethod($FnType)
    $m.Invoke($null, @($Module, $Name))
}
$version = Get-PyHostDelegate ([PyFlowHostTest+VersionFn]) $h 'pyflow_version'
$init = Get-PyHostDelegate ([PyFlowHostTest+InitFn]) $h 'pyflow_init'
$run = Get-PyHostDelegate ([PyFlowHostTest+RunSourceFn]) $h 'pyflow_run_source'
$register = Get-PyHostDelegate ([PyFlowHostTest+RegisterHostFn]) $h 'pyflow_register_host'
$shutdown = Get-PyHostDelegate ([PyFlowHostTest+ShutdownFn]) $h 'pyflow_shutdown'

Write-Host "version=$([Runtime.InteropServices.Marshal]::PtrToStringAnsi($version.Invoke()))"
$initRc = $init.Invoke()
Write-Host "init=$initRc"
if ($initRc -ne 0) { throw 'pyflow_init failed' }

$storage = [IntPtr]::Zero
$keepAlive = $null
$vt = [PyFlowHostTest]::BuildVTable([ref]$storage, [ref]$keepAlive)
$regRc = $register.Invoke($vt)
Write-Host "register_host=$regRc"
if ($regRc -ne 0) { throw 'register_host failed' }

$source = @'
import becf
import pyflow.draw
import pyflow.node
assert becf.call("ping", 1, 2) == 3
pyflow.draw.rect(1.5, 2.5, 3.0, 4.0, 0xFF0000FF)
pyflow.draw.text(5.0, 6.0, "hello", 12.0, 0xFFFFFFFF)
pyflow.node.create("n1", "Node2D", 7.0, 8.0)
pyflow.node.set_position("n1", 9.0, 10.0)
try:
    pyflow.node.create("bad3d", "Mesh")
except RuntimeError as ex:
    assert "3D" in str(ex)
else:
    raise AssertionError("3D node was not rejected")
return "ok"
'@
$out = [IntPtr]::Zero
$rc = $run.Invoke($source, '<host-selftest>', 257, [ref]$out)
$text = if ($out -ne [IntPtr]::Zero) { [Runtime.InteropServices.Marshal]::PtrToStringAnsi($out) } else { '' }
if ($out -ne [IntPtr]::Zero) { [void][PyFlowHostTest]::LocalFree($out) }
Write-Host "run_source rc=$rc output=$text"
if ($rc -ne 0 -or $text -ne '"ok"') { throw "host script failed: rc=$rc text=$text" }

Write-Host '--- host calls ---'
[PyFlowHostTest]::Calls | ForEach-Object { Write-Host $_ }
$required = @(
    'host_call:ping:[1, 2]',
    'rect:1.5,2.5,3,4,4278190335',
    'text:5,6,hello,12,4294967295',
    'node_create:n1:Node2D:7,8',
    'node_position:n1:9,10'
)
foreach ($needle in $required) {
    if (-not ([PyFlowHostTest]::Calls -contains $needle)) {
        throw "缺少宿主回调: $needle"
    }
}
$shutdown.Invoke()
[Runtime.InteropServices.Marshal]::DestroyStructure($storage, [type][PyFlowHostTest+VTable])
[Runtime.InteropServices.Marshal]::FreeHGlobal($storage)
Write-Host 'PYFLOW_HOST_SELFTEST_OK'
