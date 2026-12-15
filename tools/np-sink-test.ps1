param(
  [string]$pkg = 'E:\gu_gunfix',
  [string]$exeName = 'gun.exe',
  [int]$watchSeconds = 12
)
$ErrorActionPreference = 'Stop'
$exe = Join-Path $pkg $exeName
$env:BECF_RENDER_STATS = '1'
Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($exeName)) -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 400
$errLog = 'E:\becf\logs\np-sink-test.err.txt'
$p = Start-Process -FilePath $exe -WorkingDirectory $pkg -PassThru -RedirectStandardError $errLog
Start-Sleep -Seconds 3
$p.Refresh(); $hwnd = $p.MainWindowHandle
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class NP {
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
[NP]::SetWindowPos($hwnd, [IntPtr](-1), 0, 0, 0, 0, 0x0001 -bor 0x0002 -bor 0x0040) | Out-Null
function Focus {
  $fg = [NP]::GetForegroundWindow(); if ($fg -eq $hwnd) { return }
  $ft = [NP]::GetWindowThreadProcessId($fg, [IntPtr]::Zero); $mt = [NP]::GetCurrentThreadId()
  [NP]::AttachThreadInput($mt, $ft, $true) | Out-Null; [NP]::SetForegroundWindow($hwnd) | Out-Null; [NP]::AttachThreadInput($mt, $ft, $false) | Out-Null
}
function Shot([string]$n) {
  Focus; Start-Sleep -Milliseconds 220
  $r = New-Object 'NP+RECT'; [NP]::GetWindowRect($hwnd, [ref]$r) | Out-Null
  $w = $r.Right - $r.Left; $h = $r.Bottom - $r.Top
  $bmp = New-Object System.Drawing.Bitmap $w, $h; $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($r.Left, $r.Top, 0, 0, $bmp.Size)
  $path = "E:\becf\logs\sink-$n.png"; $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
  $g.Dispose(); $bmp.Dispose()
  "shot=$path" | Tee-Object E:\becf\logs\sink-meta.txt -Append
}
function Rel([int]$dx, [int]$dy) { [NP]::mouse_event(0x0001, $dx, $dy, 0, [UIntPtr]::Zero) }

Focus
Shot 't0'
Start-Sleep -Seconds 4; Shot 't4'
Start-Sleep -Seconds 4; Shot 't8'
Start-Sleep -Seconds ([Math]::Max(0, $watchSeconds - 8)); Shot 'tW'

# 粗瞄 + 点射
for ($i = 0; $i -lt 30; $i++) { Rel -8 2; Start-Sleep -Milliseconds 12 }
Shot 'aim'
for ($i = 0; $i -lt 5; $i++) {
  [NP]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60
  [NP]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 260
}
Shot 'hit'
Start-Sleep -Milliseconds 500;  Shot 'd05'
Start-Sleep -Milliseconds 700;  Shot 'd12'
Start-Sleep -Milliseconds 1500; Shot 'd27'
Start-Sleep -Seconds 3;         Shot 'd60'
if (-not $p.HasExited) { $p.Kill() }
"== err tail =="
Select-String -LiteralPath $errLog -Pattern 'DEAD|enemy_ai|HIT|fps=|KILL' -ErrorAction SilentlyContinue | Select-Object -Last 20 | ForEach-Object { $_.Line }
