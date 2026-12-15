<#
.SYNOPSIS
    用「窗口 dump」路径抓 Play（独立播放态）帧：becf.exe --game <名> --play，
    走 BECF_EDITOR_DUMP_DIR 连续帧回读（BECF_DIRECT_PRESENT=0 强制 CPU 回读）。

.DESCRIPTION
    为什么不用 `--play --capture`：离屏 capture 路径在 Play 下已知全黑/失效。
    本脚本与 capture-window.ps1 的区别：
      * 启动参数带 `--game <项目名> --play`（launcher 据此 start_in_editor=false）；
      * BECF_EDITOR_DUMP_VIEW=game（窗口 dump 本身就是整窗，Play 无编辑器 chrome）；
      * 不设置 BECF_EDITOR_AUTOSELECT_*（Play 下选择无意义）。
    帧号是 App 主循环的全局呈现帧（含关卡加载后的首帧）；若目标帧没到，
    调大 -TimeoutSec 或把帧号降到软路径可达范围，并在报告里写实际帧号。
    抓完打印每个 PNG 的绝对路径/字节/SHA256 前16位，并从本次 runlog 提取
    目标帧就近的 [frame] fps 与 [phys2d]/HUD 关键行。

.EXAMPLE
    .\capture-play.ps1 -Project 'E:\becf\projects\物理验收2D' `
        -Game '物理验收2D' -Tag stack-f240 -Frames 240 -TimeoutSec 55

.EXAMPLE
    # 一次进程抓多帧（推荐：f15/f120/f150/f240 同一次 Play）
    .\capture-play.ps1 -Project 'E:\becf\projects\物理验收2D' `
        -Game '物理验收2D' -Tag phys2d-all -Frames 15,120,150,240 -TimeoutSec 55

.EXAMPLE
    # 不启动 exe，只校验参数/环境变量
    .\capture-play.ps1 -Project 'E:\becf\projects\物理验收2D' -Game '物理验收2D' `
        -Tag selftest -Frames 120 -DryRun
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Project,

    # --game 名称（通常等于 project.json 的 name）。
    [Parameter(Mandatory = $true)]
    [string]$Game,

    [string]$Tag = 'play',

    [int[]]$Frames = @(120),

    [string]$DumpDir,

    [string]$Exe = 'E:\becf\target\debug\becf.exe',

    [int]$TimeoutSec = 55,

    # 额外透传给 becf.exe 的参数（如 --aa msaa4）。
    [string[]]$ExtraArgs = @(),

    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
function Write-Info([string]$m) { Write-Host "[capture-play] $m" }

if (-not (Test-Path -LiteralPath $Project -PathType Container)) {
    throw "项目目录不存在：$Project"
}
if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) {
    throw "exe 不存在：$Exe"
}
if ($Frames.Count -eq 0) { throw '-Frames 至少一个帧号。' }

if (-not $DumpDir) {
    $DumpDir = Join-Path 'E:\becf\tmp\wire-capture' $Tag
}
$DumpDir = [System.IO.Path]::GetFullPath($DumpDir)
$logDir  = Join-Path $DumpDir '_logs'
$frameSpec = ($Frames | ForEach-Object { [string]$_ }) -join ','

$envKeys = @(
    'BECF_PROJECT_ROOT', 'BECF_AUTO_OPEN_PROJECT',
    'BECF_EDITOR_DUMP_DIR', 'BECF_EDITOR_DUMP_FRAMES', 'BECF_EDITOR_DUMP_VIEW',
    'BECF_DIRECT_PRESENT', 'BECF_FRAME_SECTIONS', 'BECF_PHYS2D_LOG',
    'BECF_EDITOR_AUTOSELECT_ID', 'BECF_EDITOR_AUTOSELECT_NAME',
    'BECF_GIZMO_DEBUG', 'BECF_EDITOR_COLLIDER_GIZMO'
)
$saved = @{}
foreach ($k in $envKeys) { $saved[$k] = [System.Environment]::GetEnvironmentVariable($k) }
function Set-Env([string]$k, [string]$v) {
    if ($null -eq $v) { [System.Environment]::SetEnvironmentVariable($k, $null) }
    else { [System.Environment]::SetEnvironmentVariable($k, $v) }
}

try {
    Set-Env 'BECF_PROJECT_ROOT' $Project
    Set-Env 'BECF_AUTO_OPEN_PROJECT' $Project
    Set-Env 'BECF_EDITOR_DUMP_DIR' $DumpDir
    Set-Env 'BECF_EDITOR_DUMP_FRAMES' $frameSpec
    Set-Env 'BECF_EDITOR_DUMP_VIEW' 'game'
    Set-Env 'BECF_DIRECT_PRESENT' '0'
    Set-Env 'BECF_FRAME_SECTIONS' '1'
    Set-Env 'BECF_PHYS2D_LOG' '1'
    Set-Env 'BECF_EDITOR_AUTOSELECT_ID' $null
    Set-Env 'BECF_EDITOR_AUTOSELECT_NAME' $null
    Set-Env 'BECF_GIZMO_DEBUG' $null
    Set-Env 'BECF_EDITOR_COLLIDER_GIZMO' $null

    $argList = @('--game', $Game, '--play') + $ExtraArgs
    Write-Info "Project=$Project Game=$Game"
    Write-Info "Frames=$frameSpec DumpDir=$DumpDir"
    Write-Info "Args=$($argList -join ' ')"

    if ($DryRun) {
        Write-Info 'DryRun：不启动 exe。环境变量：'
        foreach ($k in $envKeys) {
            $v = [System.Environment]::GetEnvironmentVariable($k)
            if ($null -ne $v) { Write-Host "  $k=$v" }
        }
        Write-Info 'DryRun OK。'
        return
    }

    [void][System.IO.Directory]::CreateDirectory($DumpDir)
    [void][System.IO.Directory]::CreateDirectory($logDir)
    $outLog = Join-Path $logDir 'stdout.log'
    $errLog = Join-Path $logDir 'stderr.log'
    foreach ($f in @($outLog, $errLog)) {
        if (Test-Path -LiteralPath $f) { Remove-Item -LiteralPath $f -Force }
    }

    Write-Info '启动 Play（窗口 dump，无 --capture）...'
    $proc = Start-Process -FilePath $Exe -ArgumentList $argList `
        -WorkingDirectory (Split-Path -Parent $Exe) `
        -RedirectStandardOutput $outLog -RedirectStandardError $errLog -PassThru

    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    $expected = @{}
    foreach ($fr in $Frames) { $expected[$fr] = $false }
    while ((Get-Date) -lt $deadline -and -not $proc.HasExited) {
        Start-Sleep -Milliseconds 400
        foreach ($fr in @($expected.Keys)) {
            if ($expected[$fr]) { continue }
            $png = Join-Path $DumpDir ("dump_f{0:D5}.png" -f $fr)
            if (Test-Path -LiteralPath $png) {
                $l1 = (Get-Item -LiteralPath $png).Length
                Start-Sleep -Milliseconds 250
                $l2 = (Get-Item -LiteralPath $png).Length
                if ($l1 -eq $l2 -and $l1 -gt 0) { $expected[$fr] = $true }
            }
        }
        if ($expected.Values -notcontains $false) { break }
    }

    if (-not $proc.HasExited) {
        Write-Info '到点关闭 Play 进程...'
        try { [void]$proc.CloseMainWindow() } catch {}
        if (-not $proc.WaitForExit(4000)) {
            try { $proc.Kill() } catch {}
            $proc.WaitForExit(3000) | Out-Null
        }
    }

    Write-Host ''
    Write-Info '===== PNG ====='
    $pngs = Get-ChildItem -LiteralPath $DumpDir -Filter 'dump_f*.png' -File | Sort-Object Name
    if (-not $pngs) { Write-Warning "未找到 dump_f*.png；查 $errLog" }
    foreach ($p in $pngs) {
        $h = (Get-FileHash -LiteralPath $p.FullName -Algorithm SHA256).Hash
        Write-Host ("PNG  {0}" -f $p.FullName)
        Write-Host ("     bytes={0} sha256={1}" -f $p.Length, $h.Substring(0,16))
    }

    # 本次 runlog（stderr 里的绝对路径优先）。
    $runlogPath = $null
    if (Test-Path -LiteralPath $errLog) {
        $rl = Get-Content -LiteralPath $errLog -Encoding UTF8 |
            Where-Object { $_ -match '\[runlog\].*\.log' } | Select-Object -Last 1
        if ($rl -and $rl -match '([A-Za-z]:\\[^\s"]+\.log)') {
            $cand = $Matches[1]
            if (Test-Path -LiteralPath $cand) { $runlogPath = $cand }
        }
        if (-not $runlogPath -and $rl -and $rl -match '([A-Za-z0-9._\-]+\.log)') {
            $stem = $Matches[1]
            $dirs = @(
                (Join-Path $Project 'logs\run'),
                (Join-Path (Split-Path -Parent $Exe) 'logs\run')
            )
            foreach ($d in $dirs) {
                $c = Join-Path $d $stem
                if (Test-Path -LiteralPath $c) { $runlogPath = $c; break }
            }
        }
    }

    Write-Host ''
    Write-Info '===== [frame] fps（就近） ====='
    if ($runlogPath) {
        Write-Info "runlog=$runlogPath"
        $frames = Get-Content -LiteralPath $runlogPath -Encoding UTF8 | Where-Object { $_ -match '\[frame\]' }
        foreach ($fr in $Frames) {
            $best = $null; $bd = [int]::MaxValue
            foreach ($line in $frames) {
                $m = [regex]::Match($line, 'frame=(\d+)')
                if ($m.Success) {
                    $fn = [int]($m.Groups[1].Value)
                    $d = [Math]::Abs($fn - $fr)
                    if ($d -lt $bd) { $bd = $d; $best = $line }
                }
            }
            if ($best) { Write-Host $best }
        }
    } else {
        Write-Warning '未定位本次 runlog。'
    }

    Write-Host ''
    Write-Info '===== phys2d / HUD 关键行（最后 12 条） ====='
    if (Test-Path -LiteralPath $errLog) {
        Get-Content -LiteralPath $errLog -Encoding UTF8 |
            Where-Object { $_ -match '\[phys2d\]|HUD_|ui_text|脚本|script' } |
            Select-Object -Last 12 | ForEach-Object { Write-Host $_ }
    }
    Write-Info "日志目录：$logDir"
}
finally {
    foreach ($k in $envKeys) {
        if ($saved.ContainsKey($k)) { Set-Env $k $saved[$k] }
    }
}
