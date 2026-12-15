$ErrorActionPreference = 'Stop'
$pkg = 'E:\火线突袭HTML验证_修复版'
$exe = Join-Path $pkg '火线突袭HTML验证.exe'
$log = 'E:\becf\logs\fixed-package-mouse-foreground2.log'
$meta = 'E:\becf\logs\fixed-package-mouse-foreground2-meta.txt'
foreach ($f in @($log, $meta)) { if (Test-Path -LiteralPath $f) { Remove-Item -LiteralPath $f -Force } }

Get-Process -Name '火线突袭HTML验证' -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300

$env:BECF_LEVEL_GAME_TRACE = '1'
$env:BECF_EDITOR_NO_CURSOR_LOCK = $null
$p = Start-Process -FilePath $exe -WorkingDirectory $pkg -PassThru -RedirectStandardError $log
Start-Sleep -Seconds 3
$p.Refresh()
$hwnd = $p.MainWindowHandle
if ($hwnd -eq 0) { throw 'no main window' }

Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class W2 {
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int n);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
  [DllImport("user32.dll")] public static extern bool GetCursorInfo(ref CURSORINFO ci);
  [DllImport("user32.dll")] public static extern uint SendInput(uint n, INPUT[] inputs, int cb);
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }
  [StructLayout(LayoutKind.Sequential)] public struct CURSORINFO { public int cbSize; public int flags; public IntPtr hCursor; public POINT pt; }
  [StructLayout(LayoutKind.Sequential)] public struct INPUT { public uint type; public MOUSEINPUT mi; }
  [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
}
"@
[W2]::ShowWindow($hwnd, 9) | Out-Null
[W2]::BringWindowToTop($hwnd) | Out-Null
[W2]::SetForegroundWindow($hwnd) | Out-Null
$focused = $false
for ($i=0; $i -lt 50; $i++) {
  Start-Sleep -Milliseconds 100
  if ([W2]::GetForegroundWindow() -eq $hwnd) { $focused = $true; break }
}
$ci = New-Object 'W2+CURSORINFO'
$ci.cbSize = [Runtime.InteropServices.Marshal]::SizeOf([type][W2+CURSORINFO])
[W2]::GetCursorInfo([ref]$ci) | Out-Null
$cp = New-Object 'W2+POINT'
[W2]::GetCursorPos([ref]$cp) | Out-Null
"hwnd=$hwnd focused=$focused fg=$([W2]::GetForegroundWindow()) cursor_showing=$($ci.flags -band 1) pos=$($cp.X),$($cp.Y)" | Tee-Object -FilePath $meta

function Send-Rel([int]$dx, [int]$dy) {
  $inp = New-Object 'W2+INPUT[]' 1
  $inp[0].type = 0
  $inp[0].mi.dx = $dx
  $inp[0].mi.dy = $dy
  $inp[0].mi.dwFlags = 0x0001
  [W2]::SendInput(1, $inp, [Runtime.InteropServices.Marshal]::SizeOf([type][W2+INPUT])) | Out-Null
}
function Last-Target {
  $line = Get-Content -LiteralPath $log | Select-String -Pattern '\[level-game-trace\].*target=' | Select-Object -Last 1
  if ($null -eq $line) { return 'none' }
  return $line.Line
}
"before: $(Last-Target)" | Tee-Object -FilePath $meta -Append
for ($i=0; $i -lt 45; $i++) { Send-Rel 6 0; Start-Sleep -Milliseconds 20 }
Start-Sleep -Milliseconds 400
"after_h: $(Last-Target)" | Tee-Object -FilePath $meta -Append
for ($i=0; $i -lt 45; $i++) { Send-Rel 0 -6; Start-Sleep -Milliseconds 20 }
Start-Sleep -Milliseconds 400
"after_v: $(Last-Target)" | Tee-Object -FilePath $meta -Append
[W2]::GetCursorInfo([ref]$ci) | Out-Null
[W2]::GetCursorPos([ref]$cp) | Out-Null
"final focused=$([W2]::GetForegroundWindow() -eq $hwnd) cursor_showing=$($ci.flags -band 1) pos=$($cp.X),$($cp.Y) alive=$(-not $p.HasExited)" | Tee-Object -FilePath $meta -Append
if (-not $p.HasExited) { $p.Kill() }
Get-Content -LiteralPath $meta
