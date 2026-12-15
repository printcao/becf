param([string]$pkg = 'E:\gu_gunfix', [string]$exeName = 'gun.exe')
$ErrorActionPreference = 'Stop'
$exe = Join-Path $pkg $exeName
$env:BECF_RENDER_STATS = '1'
Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($exeName)) -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 400
$p = Start-Process -FilePath $exe -WorkingDirectory $pkg -PassThru -RedirectStandardError E:\becf\logs\lookdown.err.txt
Start-Sleep -Seconds 3
$p.Refresh(); $hwnd = $p.MainWindowHandle
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class LD {
 [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
 [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, IntPtr pid);
 [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
 [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
 [DllImport("user32.dll")] public static extern void mouse_event(uint flags, int dx, int dy, uint data, UIntPtr extra);
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
 [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
}
"@
[LD]::SetWindowPos($hwnd, [IntPtr](-1), 0, 0, 0, 0, 0x0001 -bor 0x0002 -bor 0x0040) | Out-Null
function Focus {
  $fg = [LD]::GetForegroundWindow(); if ($fg -eq $hwnd) { return }
  $ft = [LD]::GetWindowThreadProcessId($fg, [IntPtr]::Zero); $mt = [LD]::GetCurrentThreadId()
  [LD]::AttachThreadInput($mt, $ft, $true) | Out-Null; [LD]::SetForegroundWindow($hwnd) | Out-Null; [LD]::AttachThreadInput($mt, $ft, $false) | Out-Null
}
function Shot([string]$n) {
  Focus; Start-Sleep -Milliseconds 250
  $r = New-Object 'LD+RECT'; [LD]::GetWindowRect($hwnd, [ref]$r) | Out-Null
  $w = $r.Right - $r.Left; $h = $r.Bottom - $r.Top
  $bmp = New-Object System.Drawing.Bitmap $w, $h; $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($r.Left, $r.Top, 0, 0, $bmp.Size)
  $path = "E:\becf\logs\ld-$n.png"; $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
  $g.Dispose(); $bmp.Dispose(); "shot=$path"
}
Focus
Shot '00'
for ($k = 1; $k -le 8; $k++) {
  for ($i = 0; $i -lt 6; $i++) { [LD]::mouse_event(0x0001, 0, 6, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 12 }
  Start-Sleep -Milliseconds 250
  Shot ("down{0}" -f $k)
}
if (-not $p.HasExited) { $p.Kill() }
