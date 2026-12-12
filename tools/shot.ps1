# 实机截图：启动 dist\becf.exe，抓主窗口，存 PNG。
# 用法：powershell -ExecutionPolicy Bypass -File tools\shot.ps1 -Play -Out docs\shots\2d.png
# 可选：
#   -BackendDir dist_gl            从指定产物目录启动（默认 dist）
#   -CropClient                    裁掉标题栏/边框，只保留客户区（1600x900）
#   -Clicks @(@{X=442;Y=53;Wait=600}, ...)
#                                  截图前按客户区坐标依次单击（用于打开面板/切换选项）
param(
    [switch]$Play,
    [string]$Out = 'docs\shots\shot.png',
    [int]$WaitMs = 3500,
    [string]$Keys = '',
    # 可选：--game <name>（不传时由 mainstream 进入项目中心）
    [string]$Game = '',
    # 可选：覆盖入口场景（项目内相对路径），经 BECF_SCENE 传入
    [string]$Scene = '',
    # 产物目录名（dist / dist_gl），或绝对路径
    [string]$BackendDir = 'dist',
    [switch]$CropClient,
    # 客户区点击序列：每项 @{ X=<int>; Y=<int>; Wait=<ms> }
    [object[]]$Clicks = @()
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if ([System.IO.Path]::IsPathRooted($BackendDir)) {
    $exeDir = $BackendDir
}
else {
    $exeDir = Join-Path $root $BackendDir
}
$exe = Join-Path $exeDir 'becf.exe'
if (-not (Test-Path $exe)) { throw "先跑 tools\pack-project.ps1（找不到 $exe）" }

Add-Type -AssemblyName System.Drawing

Add-Type @'
using System;
using System.Runtime.InteropServices;
public class BecfWin {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)]
    public struct POINT { public int X, Y; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
}
'@

function Invoke-ClientClick([IntPtr]$h, [int]$cx, [int]$cy, [int]$waitMs) {
    $pt = New-Object BecfWin+POINT
    $pt.X = $cx
    $pt.Y = $cy
    [void][BecfWin]::ClientToScreen($h, [ref]$pt)
    [void][BecfWin]::SetCursorPos($pt.X, $pt.Y)
    Start-Sleep -Milliseconds 120
    [BecfWin]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 60
    [BecfWin]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
    Write-Host "  click client($cx,$cy) -> screen($($pt.X),$($pt.Y))"
    if ($waitMs -gt 0) { Start-Sleep -Milliseconds $waitMs }
}

if ($Scene -ne '') { $env:BECF_SCENE = $Scene }
$argv = @()
if ($Play) { $argv += '--play' }
if ($Game -ne '') { $argv += @('--game', $Game) }
$spArgs = @{
    FilePath         = $exe
    WorkingDirectory = $exeDir
    PassThru         = $true
}
if ($argv.Count -gt 0) { $spArgs.ArgumentList = $argv }
$p = Start-Process @spArgs
try {
    Start-Sleep -Milliseconds $WaitMs
    $h = $p.MainWindowHandle
    if ($h -eq 0) {
        for ($i = 0; $i -lt 20 -and $h -eq 0; $i++) {
            Start-Sleep -Milliseconds 200
            $p.Refresh()
            $h = $p.MainWindowHandle
        }
    }
    if ($h -eq 0) { throw '窗口句柄未获取到（可能启动失败）' }

    [void][BecfWin]::SetForegroundWindow($h)
    Start-Sleep -Milliseconds 300
    if ($Keys -ne '') {
        $ws = New-Object -ComObject WScript.Shell
        $ws.SendKeys($Keys)
        Start-Sleep -Milliseconds 500
    }

    foreach ($c in $Clicks) {
        Invoke-ClientClick $h ([int]$c.X) ([int]$c.Y) ([int]($c.Wait))
    }

    $r = New-Object BecfWin+RECT
    [void][BecfWin]::GetWindowRect($h, [ref]$r)
    $w = $r.Right - $r.Left
    $ht = $r.Bottom - $r.Top
    if ($w -le 0 -or $ht -le 0) { throw "窗口尺寸异常 $w x $ht" }

    $bmp = New-Object System.Drawing.Bitmap $w, $ht
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    $ok = [BecfWin]::PrintWindow($h, $hdc, 2)
    $g.ReleaseHdc($hdc)
    if (-not $ok) {
        $g.CopyFromScreen($r.Left, $r.Top, 0, 0, $bmp.Size)
    }
    $g.Dispose()

    if ($CropClient) {
        $cr = New-Object BecfWin+RECT
        [void][BecfWin]::GetClientRect($h, [ref]$cr)
        $cw = $cr.Right - $cr.Left
        $ch = $cr.Bottom - $cr.Top
        $origin = New-Object BecfWin+POINT
        $origin.X = 0; $origin.Y = 0
        [void][BecfWin]::ClientToScreen($h, [ref]$origin)
        $ox = $origin.X - $r.Left
        $oy = $origin.Y - $r.Top
        if ($cw -gt 0 -and $ch -gt 0 -and $ox -ge 0 -and $oy -ge 0 -and ($ox + $cw) -le $w -and ($oy + $ch) -le $ht) {
            $crop = New-Object System.Drawing.Bitmap $cw, $ch
            $g2 = [System.Drawing.Graphics]::FromImage($crop)
            $dst = New-Object System.Drawing.Rectangle 0, 0, $cw, $ch
            $src = New-Object System.Drawing.Rectangle $ox, $oy, $cw, $ch
            $g2.DrawImage($bmp, $dst, $src, [System.Drawing.GraphicsUnit]::Pixel)
            $g2.Dispose()
            $bmp.Dispose()
            $bmp = $crop
            $w = $cw; $ht = $ch
        }
    }

    $outPath = Join-Path $root $Out
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $outPath) | Out-Null
    $bmp.Save($outPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    Write-Host "已保存 $outPath ($w x $ht)"
}
finally {
    if (-not $p.HasExited) { Start-Sleep -Milliseconds 200; $p.Kill() }
}
