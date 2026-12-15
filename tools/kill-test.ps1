param([string]$pkg = 'E:\火线突袭HTML验证')
$ErrorActionPreference='Stop'
$exe=Join-Path $pkg '火线突袭HTML验证.exe'
$env:BECF_RENDER_STATS='1'
Get-Process -Name '火线突袭HTML验证' -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300
$p=Start-Process -FilePath $exe -WorkingDirectory $pkg -PassThru -RedirectStandardError E:\becf\logs\kill-test.err.txt
Start-Sleep -Seconds 3
$p.Refresh(); $hwnd=$p.MainWindowHandle
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class KT {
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
[KT]::SetWindowPos($hwnd,[IntPtr](-1),0,0,0,0,0x0001 -bor 0x0002 -bor 0x0040)|Out-Null
function Focus {
 $fg=[KT]::GetForegroundWindow(); if($fg -eq $hwnd){return}
 $ft=[KT]::GetWindowThreadProcessId($fg,[IntPtr]::Zero); $mt=[KT]::GetCurrentThreadId()
 [KT]::AttachThreadInput($mt,$ft,$true)|Out-Null; [KT]::SetForegroundWindow($hwnd)|Out-Null; [KT]::AttachThreadInput($mt,$ft,$false)|Out-Null
}
function Shot([string]$n){
 Focus; Start-Sleep -Milliseconds 250
 $r=New-Object 'KT+RECT'; [KT]::GetWindowRect($hwnd,[ref]$r)|Out-Null
 $w=$r.Right-$r.Left; $h=$r.Bottom-$r.Top
 $bmp=New-Object System.Drawing.Bitmap $w,$h; $g=[System.Drawing.Graphics]::FromImage($bmp)
 $g.CopyFromScreen($r.Left,$r.Top,0,0,$bmp.Size)
 $path="E:\becf\logs\kill-$n.png"; $bmp.Save($path,[System.Drawing.Imaging.ImageFormat]::Png)
 $g.Dispose(); $bmp.Dispose(); "shot=$path fg=$([KT]::GetForegroundWindow())" | Tee-Object E:\becf\logs\kill-meta.txt -Append
}
function Rel([int]$dx,[int]$dy){ [KT]::mouse_event(0x0001,$dx,$dy,0,[UIntPtr]::Zero) }
Focus
Shot 'before'
# 粗瞄左侧最近敌人（小步重复，避免 Windows 指针加速把一次大位移放大）
for($i=0;$i -lt 30;$i++){ Rel -8 2; Start-Sleep -Milliseconds 12 }
Shot 'aim'
for($i=0;$i -lt 4;$i++){
  [KT]::mouse_event(0x0002,0,0,0,[UIntPtr]::Zero); Start-Sleep -Milliseconds 60
  [KT]::mouse_event(0x0004,0,0,0,[UIntPtr]::Zero); Start-Sleep -Milliseconds 300
}
Shot 'hit'
Start-Sleep -Milliseconds 800; Shot 'dead-1s'
Start-Sleep -Seconds 2; Shot 'dead-3s'
if(-not $p.HasExited){$p.Kill()}
Select-String -LiteralPath E:\becf\logs\kill-test.err.txt -Pattern 'fps=|HIT|DEAD|enemy_ai|\[ctrl\]|error' | Select-Object -Last 30
