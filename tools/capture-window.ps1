<#
.SYNOPSIS
    用「窗口 dump」路径抓编辑器 Scene 视口帧（BECF_EDITOR_DUMP_DIR），
    抓完打印 PNG 路径/字节/SHA256 前 16 位，并从日志提取同时刻的
    [frame] fps 与 [gizmo-debug] 行。

.DESCRIPTION
    为什么不用 --play --capture：那条离屏 capture 路径在 Play 下已知失效
    （全黑）。本脚本走 BECF_EDITOR_DUMP_DIR 窗口回读 dump：
      * BECF_DIRECT_PRESENT=0  强制 CPU 回读（直显模式不回读，dump 会被跳过）
      * BECF_EDITOR_DUMP_VIEW=scene  仅对 --capture 视图切换生效；窗口 dump
        默认就在 Scene 标签（2D 项目启动即 2D 正交 Scene），这里显式设置仅为
        与文档口径一致。
      * BECF_GIZMO_DEBUG=1  每帧输出一条碰撞线框链路诊断。
      * BECF_FRAME_SECTIONS=1 强制逐帧写 [frame]（默认开，-NoFrameSections 关闭），
        保证目标帧附近有 fps；runlog 位于 <项目>\logs\run\<stem>.log。
    帧号是编辑器桌面帧计数（从 1 开始，含加载场景的帧）；若目标帧 PNG 一直不出现，
    说明帧号落在场景加载完成前，把 -Frames 调大（如 120/150）重试。
    选中实体：-Select 传纯数字按 EntityId（BECF_EDITOR_AUTOSELECT_ID）；
    传名字按实体名（BECF_EDITOR_AUTOSELECT_NAME，需含该钩子的新 dll）。
    注意：场景 node 序号 != 运行时 EntityId（prefab/插入顺序会重排），
    不要用 .bscene 里的 node 下标当 id。

.EXAMPLE
    # wire ON（全新进程，UI「碰撞」默认开），选中 DragDemo，抓第 90 帧
    .\capture-window.ps1 -Project 'E:\becf\projects\物理验收2D' `
        -Scene 'scenes\main.bscene' -Tag wire-on -Frames 90 `
        -Select DragDemo -GizmoOn

.EXAMPLE
    # wire OFF（env 硬关，与 UI 状态无关）
    .\capture-window.ps1 -Project 'E:\becf\projects\物理验收2D' `
        -Tag wire-off -Frames 90 -Select DragDemo -GizmoOff

.EXAMPLE
    # 不启动 exe，只校验参数/环境变量/输出路径解析
    .\capture-window.ps1 -Project 'E:\becf\projects\物理验收2D' `
        -Tag selftest -Frames 90 -Select DragDemo -DryRun
#>
[CmdletBinding()]
param(
    # 项目目录（含 project.json）。
    [Parameter(Mandatory = $true)]
    [string]$Project,

    # 相对 Project 的场景路径；默认 main.bscene。
    [string]$Scene = 'scenes\main.bscene',

    # 输出标签：决定默认 DumpDir 子目录名。
    [string]$Tag = 'shot',

    # 要抓的帧号（对应 dump_f{nnnnn}.png）。可传多个，如 90,91。
    [int[]]$Frames = @(90),

    # 线框开关：-GizmoOn 显式 env=1（全新进程 UI 默认开）；
    # -GizmoOff 用 BECF_EDITOR_COLLIDER_GIZMO=0 硬关。二者互斥。
    [switch]$GizmoOn,
    [switch]$GizmoOff,

    # dump 输出目录；默认 E:\becf\tmp\wire-capture\<Tag>。
    [string]$DumpDir,

    # 选中实体：纯数字=EntityId，否则按名字。
    [string]$Select,

    # 编辑器可执行文件。
    [string]$Exe = 'E:\becf\target\debug\becf.exe',

    # 等待目标 PNG 落盘的最长秒数（含启动/加载场景）。
    [int]$TimeoutSec = 180,

    # 只解析参数与环境变量、打印将执行的命令，不启动 exe。
    [switch]$DryRun,

    # 关闭 BECF_FRAME_SECTIONS=1（默认开启，强制逐帧写 [frame]，
    # 这样目标帧附近一定有 fps 行；代价是少量分段计时开销）。
    [switch]$NoFrameSections
)

$ErrorActionPreference = 'Stop'

function Write-Info([string]$msg) { Write-Host "[capture] $msg" }

# ---------- 参数校验 ----------
if ($GizmoOn -and $GizmoOff) {
    throw '-GizmoOn 与 -GizmoOff 互斥，只能指定一个。'
}
if (-not (Test-Path -LiteralPath $Project -PathType Container)) {
    throw "项目目录不存在：$Project"
}
# 场景路径：接受绝对路径、相对项目根、或仅文件名（自动补 scenes\ 前缀）。
$sceneCandidates = @()
if ([System.IO.Path]::IsPathRooted($Scene)) {
    $sceneCandidates += $Scene
} else {
    $sceneCandidates += (Join-Path $Project $Scene)
    $sceneCandidates += (Join-Path $Project (Join-Path 'scenes' $Scene))
}
$sceneFull = $sceneCandidates | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
if (-not $sceneFull) {
    throw ("场景文件不存在，已尝试：`n  " + ($sceneCandidates -join "`n  "))
}
$sceneFull = [System.IO.Path]::GetFullPath($sceneFull)
if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) {
    throw "编辑器 exe 不存在：$Exe（先 cargo build）"
}
if ($Frames.Count -eq 0) { throw '-Frames 至少给一个帧号。' }

if (-not $DumpDir) {
    $DumpDir = Join-Path 'E:\becf\tmp\wire-capture' $Tag
}
$DumpDir = [System.IO.Path]::GetFullPath($DumpDir)
$logDir  = Join-Path $DumpDir '_logs'

# 选中方式：数字 id 或名字。
$selectKind = 'none'
$selectId   = $null
$selectName = $null
if ($Select) {
    if ($Select -match '^\d+$') {
        $selectKind = 'id'
        $selectId = $Select
    } else {
        $selectKind = 'name'
        $selectName = $Select
    }
}

$frameSpec = ($Frames | ForEach-Object { [string]$_ }) -join ','

# ---------- 环境变量（保存原值，结束恢复） ----------
$envKeys = @(
    'BECF_AUTO_OPEN_PROJECT', 'BECF_EDITOR_OPEN_SCENE',
    'BECF_EDITOR_DUMP_DIR', 'BECF_EDITOR_DUMP_FRAMES',
    'BECF_EDITOR_DUMP_VIEW', 'BECF_DIRECT_PRESENT',
    'BECF_GIZMO_DEBUG', 'BECF_EDITOR_COLLIDER_GIZMO',
    'BECF_EDITOR_AUTOSELECT_ID', 'BECF_EDITOR_AUTOSELECT_NAME',
    'BECF_FRAME_SECTIONS'
)
$saved = @{}
foreach ($k in $envKeys) { $saved[$k] = [System.Environment]::GetEnvironmentVariable($k) }

function Set-Env([string]$k, [string]$v) {
    if ($null -eq $v) {
        [System.Environment]::SetEnvironmentVariable($k, $null)
    } else {
        [System.Environment]::SetEnvironmentVariable($k, $v)
    }
}

try {
    Set-Env 'BECF_AUTO_OPEN_PROJECT' $Project
    Set-Env 'BECF_EDITOR_OPEN_SCENE' $sceneFull
    Set-Env 'BECF_EDITOR_DUMP_DIR' $DumpDir
    Set-Env 'BECF_EDITOR_DUMP_FRAMES' $frameSpec
    Set-Env 'BECF_EDITOR_DUMP_VIEW' 'scene'
    Set-Env 'BECF_DIRECT_PRESENT' '0'
    Set-Env 'BECF_GIZMO_DEBUG' '1'
    if ($GizmoOff) {
        Set-Env 'BECF_EDITOR_COLLIDER_GIZMO' '0'
    } else {
        # ON（含未显式指定）：显式允许；全新进程 UI 开关默认 true。
        Set-Env 'BECF_EDITOR_COLLIDER_GIZMO' '1'
    }
    Set-Env 'BECF_EDITOR_AUTOSELECT_ID' $null
    Set-Env 'BECF_EDITOR_AUTOSELECT_NAME' $null
    if ($selectKind -eq 'id')   { Set-Env 'BECF_EDITOR_AUTOSELECT_ID' $selectId }
    if ($selectKind -eq 'name') { Set-Env 'BECF_EDITOR_AUTOSELECT_NAME' $selectName }
    if ($NoFrameSections) {
        Set-Env 'BECF_FRAME_SECTIONS' $null
    } else {
        Set-Env 'BECF_FRAME_SECTIONS' '1'
    }

    Write-Info "Project = $Project"
    Write-Info "Scene   = $sceneFull (input: $Scene)"
    Write-Info "DumpDir = $DumpDir"
    Write-Info "Frames  = $frameSpec"
    Write-Info "Gizmo   = $(if ($GizmoOff) { 'OFF(env=0)' } else { 'ON(env=1)' })"
    Write-Info "Select  = ${selectKind}:$Select"
    Write-Info "Exe     = $Exe"

    if ($DryRun) {
        Write-Info 'DryRun：不启动 exe。将设置的环境变量：'
        foreach ($k in $envKeys) {
            $v = [System.Environment]::GetEnvironmentVariable($k)
            if ($null -ne $v) { Write-Host ("  {0}={1}" -f $k, $v) }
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

    # ---------- 启动并等待目标帧 ----------
    Write-Info '启动编辑器（窗口 dump 模式）...'
    $proc = Start-Process -FilePath $Exe `
        -WorkingDirectory (Split-Path -Parent $Exe) `
        -RedirectStandardOutput $outLog `
        -RedirectStandardError $errLog `
        -PassThru

    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    $expected = @{}
    foreach ($fr in $Frames) { $expected[$fr] = $false }
    while ((Get-Date) -lt $deadline -and -not $proc.HasExited) {
        Start-Sleep -Milliseconds 500
        foreach ($fr in @($expected.Keys)) {
            if ($expected[$fr]) { continue }
            $png = Join-Path $DumpDir ("dump_f{0:D5}.png" -f $fr)
            if (Test-Path -LiteralPath $png) {
                # 等文件大小稳定（写入完成）。
                $len1 = (Get-Item -LiteralPath $png).Length
                Start-Sleep -Milliseconds 300
                $len2 = (Get-Item -LiteralPath $png).Length
                if ($len1 -eq $len2 -and $len1 -gt 0) { $expected[$fr] = $true }
            }
        }
        if ($expected.Values -notcontains $false) { break }
    }

    # 优雅关闭，超时强杀。
    if (-not $proc.HasExited) {
        Write-Info '关闭编辑器进程...'
        try { [void]$proc.CloseMainWindow() } catch {}
        if (-not $proc.WaitForExit(5000)) {
            try { $proc.Kill() } catch {}
            $proc.WaitForExit(3000) | Out-Null
        }
    }

    # ---------- 汇总 PNG ----------
    Write-Host ''
    Write-Info '===== 抓取结果 ====='
    $pngs = Get-ChildItem -LiteralPath $DumpDir -Filter 'dump_f*.png' -File |
        Sort-Object Name
    if (-not $pngs) {
        Write-Warning "未在 $DumpDir 找到 dump_f*.png；请查 $errLog"
    }
    foreach ($p in $pngs) {
        $hash = (Get-FileHash -LiteralPath $p.FullName -Algorithm SHA256).Hash
        Write-Host ("PNG  {0}" -f $p.FullName)
        Write-Host ("     bytes={0} sha256={1}" -f $p.Length, $hash.Substring(0,16))
    }

    # ---------- 提取 gizmo-debug / frame fps ----------
    Write-Host ''
    Write-Info '===== [gizmo-debug]（目标帧就近） ====='
    $gizmoLines = @()
    if (Test-Path -LiteralPath $errLog) {
        $gizmoLines = Get-Content -LiteralPath $errLog -Encoding UTF8 |
            Where-Object { $_ -match '\[gizmo-debug\]' }
    }
    if ($gizmoLines.Count -eq 0) {
        Write-Warning "stderr 中没有 [gizmo-debug] 行（确认新 dll 且 BECF_GIZMO_DEBUG=1）。"
    } else {
        foreach ($fr in $Frames) {
            $best = $null; $bestDist = [int]::MaxValue
            foreach ($line in $gizmoLines) {
                if ($line -match 'f=(\d+)') {
                    $d = [Math]::Abs([int]$Matches[1] - $fr)
                    if ($d -lt $bestDist) { $bestDist = $d; $best = $line }
                }
            }
            if ($best) { Write-Host $best }
        }
        if ($Frames.Count -eq 0) { $gizmoLines | Select-Object -Last 5 | ForEach-Object { Write-Host $_ } }
    }

    Write-Host ''
    Write-Info '===== [frame] fps（runlog 就近采样） ====='
    $runlogPath = $null
    $runlogStem = $null
    if (Test-Path -LiteralPath $errLog) {
        # runlog.rs:331 打印 "[runlog] 本次运行日志：{stem}.log"（仅文件名，非绝对路径）。
        $rl = Get-Content -LiteralPath $errLog -Encoding UTF8 |
            Where-Object { $_ -match '\[runlog\].*\.log' } | Select-Object -Last 1
        # 注意：启动行是「本次运行日志：<stem>.log」，全角冒号不是空白，
        # 不能用 [^\s]+（会把中文前缀一起吃进文件名）；stem 仅 ASCII 字符。
        if ($rl -and $rl -match '([A-Za-z0-9._-]+\.log)') {
            $tok = $Matches[1]
            if ([System.IO.Path]::IsPathRooted($tok) -and (Test-Path -LiteralPath $tok -PathType Leaf)) {
                $runlogPath = $tok
            } else {
                $runlogStem = Split-Path -Leaf $tok
            }
        }
    }
    if (-not $runlogPath) {
        # runlog.rs:224-237：BECF_RUNLOG_DIR > <项目>\logs\run > <exe目录>\logs\run > 旧全局目录。
        $runlogDirs = @()
        $envRunlogDir = [System.Environment]::GetEnvironmentVariable('BECF_RUNLOG_DIR')
        if ($envRunlogDir) { $runlogDirs += $envRunlogDir }
        $runlogDirs += (Join-Path $Project 'logs\run')
        $runlogDirs += (Join-Path (Split-Path -Parent $Exe) 'logs\run')
        $runlogDirs += 'E:\becf\tmp\runlogs'
        foreach ($d in $runlogDirs) {
            if (-not (Test-Path -LiteralPath $d -PathType Container)) { continue }
            if ($runlogStem) {
                $stemCandidate = Join-Path $d $runlogStem
                if (Test-Path -LiteralPath $stemCandidate -PathType Leaf) {
                    $runlogPath = $stemCandidate
                    break
                }
            }
            $newest = Get-ChildItem -LiteralPath $d -Filter '*.log' -File -ErrorAction SilentlyContinue |
                Sort-Object LastWriteTime -Descending | Select-Object -First 1
            if ($newest) {
                $runlogPath = $newest.FullName
                break
            }
        }
    }
    if ($runlogPath -and (Test-Path -LiteralPath $runlogPath)) {
        $frameLines = Get-Content -LiteralPath $runlogPath -Encoding UTF8 |
            Where-Object { $_ -match '\[frame\]' }
        foreach ($fr in $Frames) {
            $best = $null; $bestDist = [int]::MaxValue
            foreach ($line in $frameLines) {
                if ($line -match 'frame=(\d+)') {
                    $d = [Math]::Abs([int]$Matches[1] - $fr)
                    if ($d -lt $bestDist) { $bestDist = $d; $best = $line }
                }
            }
            if ($best) { Write-Host $best }
        }
    } else {
        Write-Warning '未找到 runlog .log（[frame] fps 缺失）；不影响 PNG 与 gizmo 日志。'
    }

    Write-Host ''
    Write-Info "日志目录：$logDir"
}
finally {
    foreach ($k in $envKeys) {
        if ($saved.ContainsKey($k)) {
            [System.Environment]::SetEnvironmentVariable($k, $saved[$k])
        }
    }
}
