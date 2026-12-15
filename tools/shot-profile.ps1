param([string]$pkg = 'E:\becf\_tmp_profile')
$ErrorActionPreference = 'Stop'
$exe = Join-Path $pkg '火线突袭HTML验证.exe'
$log = 'E:\becf\logs\depth-shot.err.txt'
Get-Process -Name '火线突袭HTML验证' -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300
$env:BECF_RENDER_STATS = '1'
$p = Start-Process -FilePath $exe -WorkingDirectory $pkg -PassThru -RedirectStandardError $log
Start-Sleep -Seconds 3
$p.Refresh()
$hwnd = $p.MainWindowHandle
if ($hwnd -eq 0) { throw 'no main window' }

Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class W3 {
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int n);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, IntPtr pid);
  [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
  [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern uint SendInput(uint n, INPUT[] inputs, int cb);
  [DllImport("user32.dll")] public static extern void mouse_event(uint flags, int dx, int dy, uint data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  // x64 原生 INPUT：type 在 0，联合体从 8 开始（不是 4）。
  // 旧写法 Sequential 未显式对齐，会把 dy 当成 dx，测试脚本自己制造“只能横看”。
  [StructLayout(LayoutKind.Explicit)] public struct INPUT { [FieldOffset(0)] public uint type; [FieldOffset(8)] public MOUSEINPUT mi; }
  [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
}
"@
[W3]::ShowWindow($hwnd, 9) | Out-Null
# 置顶，避免被豆包窗口盖住导致截屏只拍到上层 UI
[W3]::SetWindowPos($hwnd, [IntPtr](-1), 0, 0, 0, 0, 0x0001 -bor 0x0002 -bor 0x0040) | Out-Null
[W3]::SetForegroundWindow($hwnd) | Out-Null
for ($i=0; $i -lt 50; $i++) { Start-Sleep -Milliseconds 100; if ([W3]::GetForegroundWindow() -eq $hwnd) { break } }
if ([W3]::GetForegroundWindow() -ne $hwnd) {
  $r0 = New-Object 'W3+RECT'
  [W3]::GetWindowRect($hwnd, [ref]$r0) | Out-Null
  [W3]::SetCursorPos([int](($r0.Left + $r0.Right) / 2), [int](($r0.Top + $r0.Bottom) / 2)) | Out-Null
  Start-Sleep -Milliseconds 100
  $inp = New-Object 'W3+INPUT[]' 2
  $inp[0].type = 0; $inp[0].mi.dwFlags = 0x0002
  $inp[1].type = 0; $inp[1].mi.dwFlags = 0x0004
  [W3]::SendInput(2, $inp, [Runtime.InteropServices.Marshal]::SizeOf([type][W3+INPUT])) | Out-Null
  Start-Sleep -Milliseconds 300
}

function Focus-Game {
  $fg = [W3]::GetForegroundWindow()
  if ($fg -eq $hwnd) { return }
  $fgThread = [W3]::GetWindowThreadProcessId($fg, [IntPtr]::Zero)
  $myThread = [W3]::GetCurrentThreadId()
  [W3]::AttachThreadInput($myThread, $fgThread, $true) | Out-Null
  [W3]::SetForegroundWindow($hwnd) | Out-Null
  [W3]::AttachThreadInput($myThread, $fgThread, $false) | Out-Null
}
function Shot([string]$name) {
  Focus-Game
  Start-Sleep -Milliseconds 300
  "fg=$([W3]::GetForegroundWindow()) hwnd=$hwnd" | Tee-Object -FilePath E:\becf\logs\depth-shot-meta.txt -Append
  $r = New-Object 'W3+RECT'
  [W3]::GetWindowRect($hwnd, [ref]$r) | Out-Null
  $w = $r.Right - $r.Left; $h = $r.Bottom - $r.Top
  $bmp = New-Object System.Drawing.Bitmap $w, $h
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($r.Left, $r.Top, 0, 0, $bmp.Size)
  $path = "E:\becf\logs\$name.png"
  $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
  $g.Dispose(); $bmp.Dispose()
  "shot=$path size=${w}x${h}" | Tee-Object -FilePath E:\becf\logs\depth-shot-meta.txt -Append
}
function Send-Rel([int]$dx, [int]$dy) {
  # 用 mouse_event 而不是自建 INPUT 结构：x64 下 INPUT 联合体偏移易错，
  # 曾在测试脚本里把 dy 送成 dx，误判成“只能横看”。
  [W3]::mouse_event(0x0001, $dx, $dy, 0, [UIntPtr]::Zero)
}
Shot 'depth-before'
for ($i=0; $i -lt 30; $i++) { Send-Rel 0 10; Start-Sleep -Milliseconds 15 }
Shot 'depth-lookdown'
[W3]::keybd_event(0x57, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 1800
[W3]::keybd_event(0x57, 0, 2, [UIntPtr]::Zero)
Shot 'depth-forward'
if (-not $p.HasExited) { $p.Kill() }
Get-Content -LiteralPath E:\becf\logs\depth-shot-meta.txt
