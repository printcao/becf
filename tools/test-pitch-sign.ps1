param([int]$Dy = -30, [string]$Tag = 'neg')
$ErrorActionPreference = 'Stop'
$pkg = 'E:\火线突袭HTML验证_修复版'
$exe = Join-Path $pkg '火线突袭HTML验证.exe'
$log = "E:\becf\logs\pitch-$Tag.log"
$meta = "E:\becf\logs\pitch-$Tag-meta.txt"
foreach ($f in @($log, $meta)) { if (Test-Path -LiteralPath $f) { Remove-Item -LiteralPath $f -Force } }
Get-Process -Name '火线突袭HTML验证' -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300
$env:BECF_LEVEL_GAME_TRACE = '1'
$p = Start-Process -FilePath $exe -WorkingDirectory $pkg -PassThru -RedirectStandardError $log
Start-Sleep -Seconds 3
$p.Refresh()
$hwnd = $p.MainWindowHandle
if ($hwnd -eq 0) { throw 'no main window' }
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class W3 {
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int n);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
  [DllImport("user32.dll")] public static extern uint SendInput(uint n, INPUT[] inputs, int cb);
  [StructLayout(LayoutKind.Sequential)] public struct INPUT { public uint type; public MOUSEINPUT mi; }
  [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
}
"@
[W3]::ShowWindow($hwnd, 9) | Out-Null
[W3]::BringWindowToTop($hwnd) | Out-Null
[W3]::SetForegroundWindow($hwnd) | Out-Null
for ($i=0; $i -lt 50; $i++) { Start-Sleep -Milliseconds 100; if ([W3]::GetForegroundWindow() -eq $hwnd) { break } }
function Send-Rel([int]$dx, [int]$dy) {
  $inp = New-Object 'W3+INPUT[]' 1
  $inp[0].type = 0; $inp[0].mi.dx = $dx; $inp[0].mi.dy = $dy; $inp[0].mi.dwFlags = 0x0001
  [W3]::SendInput(1, $inp, [Runtime.InteropServices.Marshal]::SizeOf([type][W3+INPUT])) | Out-Null
}
function LastTarget {
  $l = Get-Content -LiteralPath $log | Select-String -Pattern '\[level-game-trace\].*target=' | Select-Object -Last 1
  if ($null -eq $l) { 'none' } else { $l.Line }
}
"before: $(LastTarget)" | Set-Content -LiteralPath $meta
for ($i=0; $i -lt 30; $i++) { Send-Rel 0 $Dy; Start-Sleep -Milliseconds 30 }
Start-Sleep -Seconds 2
"after: $(LastTarget)" | Add-Content -LiteralPath $meta
Get-Content -LiteralPath $meta
if (-not $p.HasExited) { $p.Kill() }
