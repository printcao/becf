$ErrorActionPreference = 'Stop'
$pkg = 'E:\火线突袭HTML验证_修复版'
$exe = Join-Path $pkg '火线突袭HTML验证.exe'
$log = 'E:\becf\logs\fixed-package-mouse-foreground.log'
if (Test-Path -LiteralPath $log) { Remove-Item -LiteralPath $log -Force }

Get-Process -Name '火线突袭HTML验证' -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300

$env:BECF_LEVEL_GAME_TRACE = '1'
$env:BECF_INPUT_TRACE = '1'
$p = Start-Process -FilePath $exe -WorkingDirectory $pkg -PassThru -RedirectStandardError $log
Start-Sleep -Seconds 3
$p.Refresh()
$hwnd = $p.MainWindowHandle
if ($hwnd -eq 0) { throw 'no main window' }

Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class W {
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int n);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
  [DllImport("user32.dll")] public static extern uint SendInput(uint n, INPUT[] inputs, int cb);
  [StructLayout(LayoutKind.Sequential)] public struct INPUT { public uint type; public MOUSEINPUT mi; }
  [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT { public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
}
"@
[W]::ShowWindow($hwnd, 9) | Out-Null
[W]::BringWindowToTop($hwnd) | Out-Null
[W]::SetForegroundWindow($hwnd) | Out-Null
Start-Sleep -Milliseconds 800
$fg = [W]::GetForegroundWindow()
"hwnd=$hwnd fg=$fg same=$($fg -eq $hwnd)" | Tee-Object -FilePath E:\becf\logs\fixed-package-mouse-foreground-meta.txt

function Send-Rel([int]$dx, [int]$dy) {
  $inp = New-Object 'W+INPUT[]' 1
  $inp[0].type = 0
  $inp[0].mi.dx = $dx
  $inp[0].mi.dy = $dy
  $inp[0].mi.dwFlags = 0x0001
  [W]::SendInput(1, $inp, [Runtime.InteropServices.Marshal]::SizeOf([type][W+INPUT])) | Out-Null
}
# 横向 60 次 + 纵向 60 次，每次少量相对位移；每次之间留时间让事件循环消费。
for ($i=0; $i -lt 60; $i++) { Send-Rel 6 0; Start-Sleep -Milliseconds 20 }
Start-Sleep -Milliseconds 300
for ($i=0; $i -lt 60; $i++) { Send-Rel 0 -6; Start-Sleep -Milliseconds 20 }
Start-Sleep -Seconds 3
"alive=$(-not $p.HasExited) fg2=$([W]::GetForegroundWindow())" | Tee-Object -FilePath E:\becf\logs\fixed-package-mouse-foreground-meta.txt -Append
Get-Content -LiteralPath $log -Tail 30
if (-not $p.HasExited) { $p.Kill() }
