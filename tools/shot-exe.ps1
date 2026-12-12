# 通用窗口截图：启动任意 exe（可带参数与环境变量），等待后抓主窗口存 PNG。
# 用法示例（编辑器 Play 态实机验收）：
#   $env:BECF_EDITOR_AUTOPLAY_MS=3000
#   pwsh -File tools\shot-exe.ps1 -Exe '.\target\debug\becf.exe' -WorkDir '.' `
#        -ArgumentList '--editor','.\projects\MyProject' -WaitMs 9000 -Out logs\gui\play_desktop.png -CropClient
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$WorkDir = '',
    [string[]]$ArgumentList = @(),
    [int]$WaitMs = 4000,
    [string]$Out = 'logs\gui\shot.png',
    [switch]$CropClient,
    [hashtable]$Env = @{},
    # 非空时把子进程 stdout/stderr 落到该文件（退出/被 kill 后写入）
    [string]$LogFile = ''
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if ($WorkDir -eq '') { $WorkDir = Split-Path -Parent $Exe }

Add-Type -AssemblyName System.Drawing
Add-Type @'
using System;
using System.Runtime.InteropServices;
public class BecfShotWin {
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref POINT p);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetParent(IntPtr h);
    public static IntPtr FindTopWindow(uint pid) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, l) => {
            uint p; GetWindowThreadProcessId(h, out p);
            if (p == pid && IsWindowVisible(h) && GetParent(h) == IntPtr.Zero) { found = h; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
'@

foreach ($k in $Env.Keys) { Set-Item -Path "env:$k" -Value ([string]$Env[$k]) }

$argStr = ($ArgumentList | ForEach-Object { if ($_ -match '\s') { '"' + $_ + '"' } else { $_ } }) -join ' '
$psi = New-Object System.Diagnostics.ProcessStartInfo
$psi.FileName = $Exe
$psi.WorkingDirectory = $WorkDir
$psi.Arguments = $argStr
$psi.UseShellExecute = $false
if ($LogFile -ne '') {
    $logPathFull = $LogFile
    if (-not [System.IO.Path]::IsPathRooted($logPathFull)) { $logPathFull = Join-Path $root $logPathFull }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $logPathFull) | Out-Null
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
}
$p = New-Object System.Diagnostics.Process
$p.StartInfo = $psi
[void]$p.Start()
$script:logPathFull = if ($LogFile -ne '') { $logPathFull } else { '' }
try {
    Start-Sleep -Milliseconds $WaitMs
    $h = $p.MainWindowHandle
    for ($i = 0; $i -lt 25 -and $h -eq 0; $i++) {
        Start-Sleep -Milliseconds 200
        $p.Refresh()
        $h = $p.MainWindowHandle
    }
    if ($h -eq 0) { $h = [BecfShotWin]::FindTopWindow([uint32]$p.Id) }
    if ($h -eq 0) { throw '窗口句柄未获取到（可能启动失败）' }
    [void][BecfShotWin]::ShowWindow($h, 9)
    [void][BecfShotWin]::SetWindowPos($h, [IntPtr](-1), 0, 0, 0, 0, 0x0043)
    Start-Sleep -Milliseconds 400

    $r = New-Object BecfShotWin+RECT
    [void][BecfShotWin]::GetWindowRect($h, [ref]$r)
    $w = $r.Right - $r.Left
    $ht = $r.Bottom - $r.Top
    if ($w -le 0 -or $ht -le 0) { throw "窗口尺寸异常 $w x $ht" }

    $bmp = New-Object System.Drawing.Bitmap $w, $ht
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $hdc = $g.GetHdc()
    $ok = [BecfShotWin]::PrintWindow($h, $hdc, 2)
    $g.ReleaseHdc($hdc)
    if (-not $ok) { $g.CopyFromScreen($r.Left, $r.Top, 0, 0, $bmp.Size) }
    $g.Dispose()
    # GL 直显 swap 出来的画面有时抓不到（PrintWindow 全黑）：采样若干点判定后改屏幕抓取。
    $allBlack = $true
    for ($sx = 1; $sx -lt 6 -and $allBlack; $sx++) {
        for ($sy = 1; $sy -lt 6; $sy++) {
            $c = $bmp.GetPixel([int]($w * $sx / 6), [int]($ht * $sy / 6))
            if ($c.R -ne 0 -or $c.G -ne 0 -or $c.B -ne 0) { $allBlack = $false; break }
        }
    }
    if ($allBlack) {
        Write-Host 'PrintWindow 全黑（GL 直显窗口），改用屏幕抓取'
        $g2 = [System.Drawing.Graphics]::FromImage($bmp)
        $g2.CopyFromScreen($r.Left, $r.Top, 0, 0, $bmp.Size)
        $g2.Dispose()
    }

    if ($CropClient) {
        $cr = New-Object BecfShotWin+RECT
        [void][BecfShotWin]::GetClientRect($h, [ref]$cr)
        $cw = $cr.Right - $cr.Left
        $ch = $cr.Bottom - $cr.Top
        $origin = New-Object BecfShotWin+POINT
        $origin.X = 0; $origin.Y = 0
        [void][BecfShotWin]::ClientToScreen($h, [ref]$origin)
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

    $outPath = $Out
    if (-not [System.IO.Path]::IsPathRooted($outPath)) { $outPath = Join-Path $root $outPath }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $outPath) | Out-Null
    $bmp.Save($outPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    Write-Host "已保存 $outPath ($w x $ht)"
}
finally {
    if (-not $p.HasExited) { Start-Sleep -Milliseconds 300; $p.Kill() }
    if ($script:logPathFull) {
        Start-Sleep -Milliseconds 200
        $txt = ''
        try { $txt += $p.StandardOutput.ReadToEnd() } catch {}
        try { $txt += $p.StandardError.ReadToEnd() } catch {}
        [System.IO.File]::WriteAllText($script:logPathFull, $txt, [System.Text.UTF8Encoding]::new($false))
        Write-Host "日志 $($script:logPathFull)"
    }
}
