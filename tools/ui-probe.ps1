# 编辑器 UI 交互取证脚本：启动 becf.exe（带环境变量），按步骤点击/按键/截图。
# 用法：
#   & .\tools\ui-probe.ps1 -Exe 'E:\becf\target_ed\debug\becf.exe' -WorkDir 'E:\becf' `
#       -Env @{ BECF_GAMES_ROOT='E:\becf' } -OutDir 'E:\becf\logs\gui' -Steps @(
#         @{ act='wait'; ms=1200 },
#         @{ act='shot'; name='hub' },
#         @{ act='click'; x=200; y=120 },
#         @{ act='shot'; name='editor' })
# 说明：PostMessage 注入（WM_MOUSEMOVE + WM_LBUTTONDOWN/UP、WM_RBUTTONDOWN/UP、WM_KEYDOWN/UP），
# 坐标是客户区像素；PrintWindow 截图。全部只用于本地验收。
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$WorkDir = '',
    [hashtable]$Env = @{},
    [string]$OutDir = 'E:\becf\logs\gui',
    [object[]]$Steps = @(),
    [int]$ReadyMs = 2500
)

$ErrorActionPreference = 'Stop'
if ($WorkDir -eq '') { $WorkDir = Split-Path -Parent $Exe }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

Add-Type -AssemblyName System.Drawing
Add-Type @'
using System;
using System.Runtime.InteropServices;
public class UiProbe {
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetParent(IntPtr h);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int x, y; }
    [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
    public static IntPtr FindTopWindow(uint pid) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, l) => {
            uint p; GetWindowThreadProcessId(h, out p);
            if (p == pid && IsWindowVisible(h)) {
                RECT r; GetWindowRect(h, out r);
                long best = 0;
                if (found != IntPtr.Zero) { RECT o; GetWindowRect(found, out o); best = (long)(o.Right - o.Left) * (o.Bottom - o.Top); }
                long area = (long)(r.Right - r.Left) * (r.Bottom - r.Top);
                if (area >= 40000 && area > best) found = h;
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }
    public static IntPtr LP(int x, int y) { return (IntPtr)((y << 16) | (x & 0xFFFF)); }
}
'@

$logPath = Join-Path $OutDir ("probe-" + [DateTime]::Now.ToString('HHmmss') + ".log")
$errPath = Join-Path $OutDir ("probe-" + [DateTime]::Now.ToString('HHmmss') + ".err.log")
$startArgs = @{
    FilePath               = $Exe
    WorkingDirectory       = $WorkDir
    PassThru               = $true
    RedirectStandardOutput = $logPath
    RedirectStandardError  = $errPath
}
if ($Env.Count -gt 0) { $startArgs['Environment'] = $Env }
$proc = Start-Process @startArgs

$hwnd = [IntPtr]::Zero
$deadline = [DateTime]::Now.AddMilliseconds($ReadyMs)
while ([DateTime]::Now -lt $deadline) {
    Start-Sleep -Milliseconds 200
    $hwnd = [UiProbe]::FindTopWindow([uint32]$proc.Id)
    if ($hwnd -ne [IntPtr]::Zero) { break }
}
if ($hwnd -eq [IntPtr]::Zero) { throw "没找到窗口（pid=$($proc.Id)）" }
Start-Sleep -Milliseconds 800
[void][UiProbe]::ShowWindow($hwnd, 9)
[void][UiProbe]::SetForegroundWindow($hwnd)

function Shot([string]$name) {
    $r = New-Object UiProbe+RECT
    [void][UiProbe]::GetClientRect($hwnd, [ref]$r)
    $w = $r.Right - $r.Left; $h = $r.Bottom - $r.Top
    if ($w -le 0 -or $h -le 0) {
        $wr = New-Object UiProbe+RECT
        [void][UiProbe]::GetWindowRect($hwnd, [ref]$wr)
        $w = $wr.Right - $wr.Left; $h = $wr.Bottom - $wr.Top
    }
    $bmp = New-Object System.Drawing.Bitmap($w, $h)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    [void][UiProbe]::PrintWindow($hwnd, $hdc, 1)
    $g.ReleaseHdc($hdc); $g.Dispose()
    $path = Join-Path $OutDir "$name.png"
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    Write-Output "shot $path (${w}x${h})"
}


# 屏幕直读截图：窗口在前台时取真实上屏像素（PrintWindow 在部分后端会返回陈旧帧）。
function ShotScreen([string]$name) {
    $r = New-Object UiProbe+RECT
    [void][UiProbe]::GetClientRect($hwnd, [ref]$r)
    $pt = New-Object UiProbe+POINT
    [void][UiProbe]::ClientToScreen($hwnd, [ref]$pt)
    $w = $r.Right - $r.Left; $h = $r.Bottom - $r.Top
    $bmp = New-Object System.Drawing.Bitmap($w, $h)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($pt.x, $pt.y, 0, 0, (New-Object System.Drawing.Size($w, $h)))
    $g.Dispose()
    $path = Join-Path $OutDir "$name.png"
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    Write-Output "shotscreen $path (${w}x${h})"
}$WM_MOUSEMOVE = 0x0200; $WM_LBUTTONDOWN = 0x0201; $WM_LBUTTONUP = 0x0202
$WM_RBUTTONDOWN = 0x0204; $WM_RBUTTONUP = 0x0205
$WM_KEYDOWN = 0x0100; $WM_KEYUP = 0x0101; $WM_CHAR = 0x0102

foreach ($s in $Steps) {
    $act = [string]$s.act
    switch ($act) {
        'wait' { Start-Sleep -Milliseconds ([int]$s.ms) }
        'shot' { Shot ([string]$s.name) }
        'shotscreen' { ShotScreen ([string]$s.name) }
        'move' {
            [void][UiProbe]::PostMessage($hwnd, $WM_MOUSEMOVE, [IntPtr]::Zero, [UiProbe]::LP([int]$s.x, [int]$s.y))
            Start-Sleep -Milliseconds 120
        }
        'click' {
            [void][UiProbe]::PostMessage($hwnd, $WM_MOUSEMOVE, [IntPtr]::Zero, [UiProbe]::LP([int]$s.x, [int]$s.y))
            Start-Sleep -Milliseconds 60
            [void][UiProbe]::PostMessage($hwnd, $WM_LBUTTONDOWN, [IntPtr]1, [UiProbe]::LP([int]$s.x, [int]$s.y))
            Start-Sleep -Milliseconds 60
            [void][UiProbe]::PostMessage($hwnd, $WM_LBUTTONUP, [IntPtr]0, [UiProbe]::LP([int]$s.x, [int]$s.y))
            Start-Sleep -Milliseconds ([int]($s.afterMs ? $s.afterMs : 260))
        }
        'rclick' {
            [void][UiProbe]::PostMessage($hwnd, $WM_MOUSEMOVE, [IntPtr]::Zero, [UiProbe]::LP([int]$s.x, [int]$s.y))
            Start-Sleep -Milliseconds 60
            [void][UiProbe]::PostMessage($hwnd, $WM_RBUTTONDOWN, [IntPtr]2, [UiProbe]::LP([int]$s.x, [int]$s.y))
            Start-Sleep -Milliseconds 60
            [void][UiProbe]::PostMessage($hwnd, $WM_RBUTTONUP, [IntPtr]0, [UiProbe]::LP([int]$s.x, [int]$s.y))
            Start-Sleep -Milliseconds ([int]($s.afterMs ? $s.afterMs : 260))
        }
        'dblclick' {
            foreach ($i in 1..2) {
                [void][UiProbe]::PostMessage($hwnd, $WM_MOUSEMOVE, [IntPtr]::Zero, [UiProbe]::LP([int]$s.x, [int]$s.y))
                [void][UiProbe]::PostMessage($hwnd, $WM_LBUTTONDOWN, [IntPtr]1, [UiProbe]::LP([int]$s.x, [int]$s.y))
                Start-Sleep -Milliseconds 40
                [void][UiProbe]::PostMessage($hwnd, $WM_LBUTTONUP, [IntPtr]0, [UiProbe]::LP([int]$s.x, [int]$s.y))
                Start-Sleep -Milliseconds 60
            }
            Start-Sleep -Milliseconds ([int]($s.afterMs ? $s.afterMs : 300))
        }
        'key' {
            $vk = [int]$s.vk
            [void][UiProbe]::PostMessage($hwnd, $WM_KEYDOWN, [IntPtr]$vk, [IntPtr]0)
            Start-Sleep -Milliseconds 40
            [void][UiProbe]::PostMessage($hwnd, $WM_KEYUP, [IntPtr]$vk, [IntPtr]0)
            Start-Sleep -Milliseconds ([int]($s.afterMs ? $s.afterMs : 200))
        }
        'combo' {
            # Ctrl/Shift + 单键（如 Ctrl+S）。
            $mod = [int]$s.mod
            $vk = [int]$s.vk
            [void][UiProbe]::PostMessage($hwnd, $WM_KEYDOWN, [IntPtr]$mod, [IntPtr]0)
            Start-Sleep -Milliseconds 60
            [void][UiProbe]::PostMessage($hwnd, $WM_KEYDOWN, [IntPtr]$vk, [IntPtr]0)
            Start-Sleep -Milliseconds 60
            [void][UiProbe]::PostMessage($hwnd, $WM_KEYUP, [IntPtr]$vk, [IntPtr]0)
            Start-Sleep -Milliseconds 40
            [void][UiProbe]::PostMessage($hwnd, $WM_KEYUP, [IntPtr]$mod, [IntPtr]0)
            Start-Sleep -Milliseconds ([int]($s.afterMs ? $s.afterMs : 400))
        }
        'type' {
            foreach ($ch in ([string]$s.text).ToCharArray()) {
                [void][UiProbe]::PostMessage($hwnd, $WM_CHAR, [IntPtr][int][char]$ch, [IntPtr]0)
                Start-Sleep -Milliseconds 15
            }
            Start-Sleep -Milliseconds 120
        }
    }
}

$proc.Kill()
$proc.WaitForExit(3000) | Out-Null
Write-Output "log $logPath"
Write-Output "err $errPath"



