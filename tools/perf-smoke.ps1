<#
.SYNOPSIS
  BECF 编辑器 / Play 帧率冒烟与取证脚本（P0 性能验收）。

.DESCRIPTION
  独占运行 becf.exe 跑指定帧数，解析 runlog 的 [frame] 行，输出：
    tmp\perf-<tag>\summary.json   （字段固定：name/ok/frames/last_fps/med_ms/fps60/fps600/present/draws/tris/ui/notes）
    控制台表格
    每个场景子目录下的 run.log / stderr.log / stdout.log / 截图 / 像素统计。

  编辑器场景默认走 Hub 自动打开项目（BECF_AUTO_OPEN_PROJECT），因为 `--game <proj>`
  直启编辑器不会把 main.bscene 装进编辑器世界（hierarchy 为空 = 空场景假高帧率）。
  Play 场景走 `--game <proj> --play`（LevelGame 真实渲染，含 tris/draws）。

.PARAMETER Tag
  输出目录名后缀；默认 perf-<yyyyMMdd-HHmmss>。实际目录 tmp\perf-<Tag>。

.PARAMETER Frames
  要求的稳态帧数（编辑器/Play 都至少跑这么多帧）。默认 600。

.PARAMETER Play
  只跑 Play（--play）场景。等价于 -Only play。

.PARAMETER Only
  只跑指定场景：editor | softbuffer | play | all（逗号分隔可多选）。
  默认 editor。softbuffer 是诊断场景（强制 BECF_DIRECT_PRESENT=0，不设通过阈值）。

.PARAMETER ProjectRoot
  工程根目录，默认 E:\becf\projects\物理验收2D。

.PARAMETER Exe
  becf.exe 路径，默认 E:\becf\target\debug\becf.exe。

.PARAMETER NoShot
  不在运行期间抓窗口截图（默认编辑器场景会在约第 4 秒抓一张用于像素取证）。

.EXAMPLE
  powershell -File tools\perf-smoke.ps1 -Tag fix1 -Frames 600
  powershell -File tools\perf-smoke.ps1 -Tag play1 -Play -Frames 600
  powershell -File tools\perf-smoke.ps1 -Tag diag -Only softbuffer -Frames 150
#>
[CmdletBinding()]
param(
    [string]$Tag = ("perf-" + (Get-Date -Format "yyyyMMdd-HHmmss")),
    [int]$Frames = 600,
    [switch]$Play,
    [string]$Only = "",
    [string]$ProjectRoot = "E:\becf\projects\物理验收2D",
    [string]$Exe = "E:\becf\target\debug\becf.exe",
    [switch]$NoShot
)

$ErrorActionPreference = "Stop"
$RepoRoot = "E:\becf"
$OutRoot = Join-Path $RepoRoot ("tmp\perf-" + $Tag)
New-Item -ItemType Directory -Force $OutRoot | Out-Null

# ---- 场景定义 ---------------------------------------------------------------
# kind: editor(Hub 自动开项目, 直显) / softbuffer(Hub + 强制回读) / play(--play)
function Get-Scenarios {
    param([string]$Only, [bool]$PlaySwitch = $false)
    $all = @(
        [pscustomobject]@{ Name = "editor";      Kind = "hub";   Direct = $true;  MinFps = 30.0; NeedFrames = $Frames },
        [pscustomobject]@{ Name = "softbuffer";  Kind = "hub";   Direct = $false; MinFps = 0.0;  NeedFrames = [Math]::Min($Frames, 200) },
        [pscustomobject]@{ Name = "play";         Kind = "play";  Direct = $true;  MinFps = 45.0; NeedFrames = $Frames }
    )
    if ($PlaySwitch) { return @($all | Where-Object Name -eq "play") }
    if ($Only -and $Only.Trim()) {
        $want = $Only.Split(",") | ForEach-Object { $_.Trim().ToLower() } | Where-Object { $_ }
        if ($want -contains "all") { return $all }
        return @($all | Where-Object { $want -contains $_.Name })
    }
    return @($all | Where-Object Name -eq "editor")
}

# ---- Win32 窗口截图（PrintWindow PW_RENDERFULLCONTENT=2） --------------------
$script:WinShotType = $null
function Ensure-WinShot {
    if ($script:WinShotType) { return }
    Add-Type -AssemblyName System.Drawing
    $cs = @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public class BECFWinShot {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L,T,R,B; }
  public static List<IntPtr> ForPid(uint pid) {
    var list = new List<IntPtr>();
    EnumWindows((h,l)=>{ uint p; GetWindowThreadProcessId(h,out p); if(p==pid && IsWindowVisible(h)) list.Add(h); return true; }, IntPtr.Zero);
    return list;
  }
  public static int ClientW(IntPtr h){ RECT r; return GetClientRect(h,out r)? r.R-r.L : 0; }
  public static int ClientH(IntPtr h){ RECT r; return GetClientRect(h,out r)? r.B-r.T : 0; }
}
'@
    Add-Type -TypeDefinition $cs -Language CSharp
    $script:WinShotType = $true
}

function Save-WindowShot {
    param([System.Diagnostics.Process]$Proc, [string]$Path)
    try {
        Ensure-WinShot
        $Proc.Refresh()
        $wins = [BECFWinShot]::ForPid([uint32]$Proc.Id)
        foreach ($h in $wins) {
            $w = [BECFWinShot]::ClientW($h); $hh = [BECFWinShot]::ClientH($h)
            if ($w -le 0 -or $hh -le 0) { continue }
            $bmp = New-Object System.Drawing.Bitmap $w, $hh
            $g = [System.Drawing.Graphics]::FromImage($bmp)
            $hdc = $g.GetHdc()
            $ok = [BECFWinShot]::PrintWindow($h, $hdc, 2)
            $g.ReleaseHdc($hdc); $g.Dispose()
            if ($ok) { $bmp.Save($Path, [System.Drawing.Imaging.ImageFormat]::Png); $bmp.Dispose(); return $true }
            $bmp.Dispose()
        }
    } catch { }
    return $false
}

function Get-PngStats {
    param([string]$Path)
    if (-not (Test-Path $Path)) { return $null }
    try {
        Add-Type -AssemblyName System.Drawing
        $bmp = [System.Drawing.Bitmap]::FromFile($Path)
        $w = $bmp.Width; $h = $bmp.Height
        $nonDark = 0; $sum = 0L; $cnt = 0
        $colors = New-Object 'System.Collections.Generic.HashSet[int]'
        # 中央 Scene 视口（按 1180x800 布局比例：x 0.21~0.76，y 0.115~0.74）。
        $vx0 = [int]($w * 0.21); $vx1 = [int]($w * 0.76)
        $vy0 = [int]($h * 0.115); $vy1 = [int]($h * 0.74)
        $vColorful = 0; $vCnt = 0
        $step = [Math]::Max(1, [int]($w * $h / 120000))
        for ($y = 0; $y -lt $h; $y += $step) {
            for ($x = 0; $x -lt $w; $x += $step) {
                $c = $bmp.GetPixel($x, $y)
                $sum += [int](0.299 * $c.R + 0.587 * $c.G + 0.114 * $c.B); $cnt++
                if (-not ($c.R -lt 14 -and $c.G -lt 16 -and $c.B -lt 20)) { $nonDark++ }
                [void]$colors.Add(($c.R -shl 16) -bor ($c.G -shl 8) -bor $c.B)
                if ($x -ge $vx0 -and $x -lt $vx1 -and $y -ge $vy0 -and $y -lt $vy1) {
                    $vCnt++
                    # 彩色像素：通道差足够大（精灵/碰撞线框/手柄），区别于灰色 UI 与深色背景。
                    $mx = [Math]::Max($c.R, [Math]::Max($c.G, $c.B))
                    $mn = [Math]::Min($c.R, [Math]::Min($c.G, $c.B))
                    if (($mx - $mn) -gt 35 -and $mx -gt 60) { $vColorful++ }
                }
            }
        }
        $bmp.Dispose()
        return [pscustomobject]@{
            W = $w; H = $h
            MeanLum = [Math]::Round($sum / [Math]::Max(1, $cnt), 1)
            NonDark = [Math]::Round($nonDark / [Math]::Max(1, $cnt), 4)
            Colors = $colors.Count
            ViewColorful = [Math]::Round($vColorful / [Math]::Max(1, $vCnt), 4)
        }
    } catch { return $null }
}

# ---- 帧日志解析 -------------------------------------------------------------
function Parse-Frames {
    param([string]$LogPath, [string]$ModeFilter)
    $rx = [regex]'\[(\d\d):(\d\d):(\d\d)\.(\d\d\d)\] \[frame\] frame=(\d+) mode=(\S+) present=(\S+) res=(\S+) tris=(\d+) draws=(\d+) fps=([\d.]+)(.*)$'
    $list = New-Object System.Collections.Generic.List[object]
    foreach ($line in [IO.File]::ReadLines($LogPath)) {
        $m = $rx.Match($line)
        if (-not $m.Success) { continue }
        $mode = $m.Groups[6].Value
        if ($ModeFilter -and $mode -ne $ModeFilter) { continue }
        $list.Add([pscustomobject]@{
            T = [TimeSpan]::FromSeconds([int]$m.Groups[1].Value * 3600 + [int]$m.Groups[2].Value * 60 + [int]$m.Groups[3].Value + [int]$m.Groups[4].Value / 1000.0)
            Fr = [int]$m.Groups[5].Value
            Mode = $mode
            Present = $m.Groups[7].Value
            Res = $m.Groups[8].Value
            Tris = [int]$m.Groups[9].Value
            Draws = [int]$m.Groups[10].Value
            Fps = [double]$m.Groups[11].Value
            Rest = $m.Groups[12].Value
        })
    }
    return $list
}

function Get-Median {
    param([double[]]$Values)
    if (-not $Values -or $Values.Count -eq 0) { return 0.0 }
    $s = @($Values | Sort-Object)
    return $s[[int]($s.Count / 2)]
}

function Get-WindowFps {
    param([System.Collections.IList]$Frames, [int]$Lo, [int]$Hi)
    # 用相邻帧时间戳差的中位值换算 fps；索引为 0 基，窗口 [Lo,Hi)。
    $d = New-Object System.Collections.Generic.List[double]
    $hi = [Math]::Min($Hi, $Frames.Count)
    for ($i = [Math]::Max(1, $Lo); $i -lt $hi; $i++) {
        $ms = ($Frames[$i].T - $Frames[$i - 1].T).TotalMilliseconds
        if ($ms -gt 0 -and $ms -lt 2000) { $d.Add($ms) }
    }
    $med = Get-Median $d.ToArray()
    if ($med -le 0) { return 0.0 }
    return [Math]::Round(1000.0 / $med, 1)
}

# ---- 单场景执行 -------------------------------------------------------------
function Invoke-Scenario {
    param($Sc)
    $name = $Sc.Name
    $dir = Join-Path $OutRoot $name
    $runDir = Join-Path $dir "runlogs"
    New-Item -ItemType Directory -Force $dir, $runDir | Out-Null

    $env:TMP = "E:\becf\target\tmp"; $env:TEMP = "E:\becf\target\tmp"
    $env:BECF_RENDER_BACKEND = "gl"
    $env:BECF_RUNLOG = "1"
    $env:BECF_RUNLOG_EVERY = "1"
    # 不打开逐帧 stderr 日志（ui-text/present 门控），避免重定向 I/O 抖动；
    # quads/glyphs/atlas 直接从 runlog 帧行解析。
    Remove-Item Env:BECF_UI_TEXT_LOG -ErrorAction SilentlyContinue
    $env:BECF_FRAME_LOG = "1"
    $env:BECF_PROJECT_ROOT = $ProjectRoot
    $env:BECF_RUNLOG_DIR = $runDir
    Remove-Item Env:BECF_DIRECT_PRESENT -ErrorAction SilentlyContinue
    Remove-Item Env:BECF_AUTO_OPEN_PROJECT -ErrorAction SilentlyContinue
    Remove-Item Env:BECF_AUTO_OPEN_BACKEND -ErrorAction SilentlyContinue
    Remove-Item Env:BECF_EDITOR_AUTO_PLAY_AFTER_MS -ErrorAction SilentlyContinue

    $argList = @()
    if ($Sc.Kind -eq "hub") {
        $env:BECF_AUTO_OPEN_PROJECT = $ProjectRoot
        $env:BECF_AUTO_OPEN_BACKEND = "gl"
        if (-not $Sc.Direct) { $env:BECF_DIRECT_PRESENT = "0" }
        # Hub 帧不进 runlog、不计入 BECF_MAX_FRAMES；给 30 帧余量覆盖场景加载。
        $env:BECF_MAX_FRAMES = [string]($Sc.NeedFrames + 30)
    }
    elseif ($Sc.Kind -eq "play") {
        $argList = @("--game", (Split-Path $ProjectRoot -Leaf), "--play")
        $env:BECF_EDITOR_AUTO_PLAY_AFTER_MS = "1200"
        $env:BECF_MAX_FRAMES = [string]($Sc.NeedFrames + 30)
    }

    Get-Process becf -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 600

    $errPath = Join-Path $dir "stderr.log"
    $outPath = Join-Path $dir "stdout.log"
    $start = Get-Date
    $p = Start-Process -FilePath $Exe -ArgumentList $argList -WorkingDirectory (Split-Path $Exe -Parent) `
        -RedirectStandardError $errPath -RedirectStandardOutput $outPath -PassThru -WindowStyle Normal

    # 超时：按帧数与最慢 2.5fps 估算，保底 240s。
    $timeoutSec = [Math]::Max(240, [int]($Sc.NeedFrames * 0.6) + 60)
    $shotPath = Join-Path $dir "shot.png"
    $shotDone = $false
    while (-not $p.HasExited) {
        if (-not $p.WaitForExit(300)) {
            $el = ((Get-Date) - $start).TotalSeconds
            if (-not $NoShot -and -not $shotDone -and $el -ge 4.0 -and $Sc.Kind -eq "hub") {
                if (Save-WindowShot $p $shotPath) { $shotDone = $true }
            }
            if ($el -gt $timeoutSec) {
                try { $p.Kill() } catch { }
                Start-Sleep -Milliseconds 500
                break
            }
        }
    }
    Start-Sleep -Milliseconds 700
    Get-Process becf -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue

    # 找最新 runlog
    $logFile = Get-ChildItem $runDir -Filter *.log -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    $runLogCopy = $null
    if ($logFile) {
        $runLogCopy = Join-Path $dir "run.log"
        Copy-Item $logFile.FullName $runLogCopy -Force
        $jsonl = Join-Path $runDir ($logFile.BaseName + ".jsonl")
        if (Test-Path $jsonl) { Copy-Item $jsonl (Join-Path $dir "run.jsonl") -Force }
    }

    $notes = New-Object System.Collections.Generic.List[string]
    if (-not $runLogCopy) {
        $notes.Add("未找到 runlog（进程可能启动失败）")
    }

    $frames = if ($runLogCopy) { Parse-Frames $runLogCopy $(if ($Sc.Kind -eq "play") { "play" } else { "editor" }) } else { @() }
    $n = $frames.Count
    $lastFps = 0.0; $medMs = 0.0; $fps60 = 0.0; $fps600 = 0.0
    $present = ""; $draws = 0; $tris = 0
    $ratio = 0.0; $medFps60 = 0.0; $medFps600 = 0.0; $medRatio = 0.0
    $uiQuads = 0; $uiGlyphs = 0; $uiAtlas = 0

    if ($n -gt 0) {
        $lastFps = [Math]::Round($frames[-1].Fps, 1)
        # 稳态窗口：跳过前 30 帧（首帧图集/着色器/场景加载），取末段。
        $tailLo = [Math]::Min(30, [Math]::Max(0, $n - 400))
        $tailD = New-Object System.Collections.Generic.List[double]
        for ($i = $tailLo + 1; $i -lt $n; $i++) {
            $ms = ($frames[$i].T - $frames[$i - 1].T).TotalMilliseconds
            if ($ms -gt 0 -and $ms -lt 2000) { $tailD.Add($ms) }
        }
        $medMs = [Math]::Round((Get-Median $tailD.ToArray()), 2)

        # 字面口径：fps60/fps600 = 引擎 EMA 在第 60 / 600 帧的报告值。
        if ($n -ge 60) { $fps60 = [Math]::Round($frames[59].Fps, 1) }
        if ($n -ge 600) { $fps600 = [Math]::Round($frames[599].Fps, 1) }
        else {
            $fps600 = $lastFps
            $notes.Add("帧数=$n 不足 600，fps600 取末帧 EMA")
        }
        if ($fps60 -gt 0) { $ratio = [Math]::Round($fps600 / $fps60, 3) }

        # 稳健口径（写进 notes）：相邻帧时间戳中位换算的窗口 fps，抗单帧 EMA 抖动。
        $medFps60 = Get-WindowFps $frames 40 80
        if ($n -ge 600) { $medFps600 = Get-WindowFps $frames 560 600 }
        else { $medFps600 = Get-WindowFps $frames ([Math]::Max(0, $n - 40)) $n }
        if ($medFps60 -gt 0) { $medRatio = [Math]::Round($medFps600 / $medFps60, 3) }

        # UI 统计直接取最后一帧 runlog（quads/glyphs/atlas_baked）。
        $qm = [regex]::Match($frames[-1].Rest, 'quads=(\d+) glyphs=(\d+) atlas_cells=(\d+) atlas_baked=(\d+)')
        if ($qm.Success) {
            $uiQuads = [int]$qm.Groups[1].Value; $uiGlyphs = [int]$qm.Groups[2].Value
            $uiAtlas = [int]$qm.Groups[4].Value
        }

        # present 分布（稳态，跳过前 10 帧启动 grace）
        $steady = @($frames | Select-Object -Skip 10)
        if ($steady.Count -eq 0) { $steady = $frames }
        $present = (($steady | Group-Object Present | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Count)" }) -join ";")
        $draws = [int](Get-Median (@($steady | ForEach-Object { [double]$_.Draws })))
        $tris = [int](Get-Median (@($steady | ForEach-Object { [double]$_.Tris })))

        if ($Sc.Kind -eq "hub" -and $n -lt $Sc.NeedFrames) {
            $notes.Add("稳态帧数 $n < 要求 $($Sc.NeedFrames)（可能超时或提前退出）")
        }
        if ($ratio -gt 0 -and $ratio -lt 0.8) {
            $notes.Add("EMA 稳定性不足：fps600/fps60=$ratio (<0.8)")
        }
        if ($medRatio -gt 0 -and $medRatio -lt 0.8) {
            $notes.Add("窗口中位稳定性偏低：medfps600/medfps60=$medRatio")
        }
        if ($Sc.MinFps -gt 0 -and $fps600 -lt $Sc.MinFps) {
            $notes.Add("第600帧 EMA fps=$fps600 低于阈值 $($Sc.MinFps)")
        }
    }

    # UI 字符串（来自 runlog）
    $ui = "glyphs=$uiGlyphs quads=$uiQuads atlas=$uiAtlas"

    # 致命错误 / panic 检测（排除 backtrace 里的 panicking 栈帧）
    if (Test-Path $errPath) {
        # 致命错误 / panic 检测（排除 backtrace 里的 panicking 栈帧）
        $fatal = Select-String -Path $errPath -Pattern '^\[render\] fatal|^\[mainstream\] 引擎启动失败|panicked at|thread .* panicked' | Select-Object -First 1
        if ($fatal) { $notes.Add("FATAL: " + $fatal.Line.Substring(0, [Math]::Min(200, $fatal.Line.Length))) }
        if ($Sc.Kind -eq "hub") {
            $loaded = Select-String -Path $errPath -Pattern '已载入主场景' | Select-Object -First 1
            if (-not $loaded) { $notes.Add("未发现 [hub] 已载入主场景（编辑器可能为空场景）") }
            else { $notes.Add("scene=" + ($loaded.Line -replace '^.*已载入主场景\s*', '')) }
        }
    }

    # 截图像素统计（含中央 Scene 视口的彩色像素占比，证明精灵/线框真的上屏）
    if (Test-Path $shotPath) {
        $st = Get-PngStats $shotPath
        if ($st) {
            $notes.Add(("shot={0} {1}x{2} meanLum={3} nonDark={4} colors={5} viewportColorful={6}" -f `
                (Split-Path $shotPath -Leaf), $st.W, $st.H, $st.MeanLum, $st.NonDark, $st.Colors, $st.ViewColorful))
        }
    }

    $ok = $true
    if ($n -lt $Sc.NeedFrames) { $ok = $false }
    if ($Sc.MinFps -gt 0 -and $fps600 -lt $Sc.MinFps) { $ok = $false }
    if ($ratio -gt 0 -and $ratio -lt 0.8) { $ok = $false }
    if ($notes | Where-Object { $_ -like "FATAL*" -or $_ -like "未发现*" }) { $ok = $false }

    $notes.Add("ema60=$fps60 ema600=$fps600 ratio=$ratio medFps60=$medFps60 medFps600=$medFps600 medRatio=$medRatio")
    if ($runLogCopy) { $notes.Add("runlog=$runLogCopy") }

    $result = [ordered]@{
        name      = $name
        ok        = [bool]$ok
        frames    = $n
        last_fps  = $lastFps
        med_ms    = $medMs
        fps60     = $fps60
        fps600    = $fps600
        present   = $present
        draws     = $draws
        tris      = $tris
        ui        = $ui
        notes     = ($notes -join " | ")
    }
    return [pscustomobject]$result
}

# ---- 主流程 -----------------------------------------------------------------
$scenarios = Get-Scenarios -Only $Only -PlaySwitch ([bool]$Play.IsPresent)
$results = @()
foreach ($sc in $scenarios) {
    Write-Host ("`n===== 场景 {0}（目标 {1} 帧, 阈值 {2} fps）=====" -f $sc.Name, $sc.NeedFrames, $(if ($sc.MinFps -gt 0) { $sc.MinFps } else { "诊断" }))
    $r = Invoke-Scenario $sc
    $results += $r
    Write-Host ("{0,-10} ok={1,-5} frames={2,-4} last={3,-6} med={4,-5}ms fps60={5,-6} fps600={6,-6} draws={7,-4} tris={8,-6} present={9}" -f `
        $r.name, $r.ok, $r.frames, $r.last_fps, $r.med_ms, $r.fps60, $r.fps600, $r.draws, $r.tris, $r.present)
    Write-Host ("           ui: {0}" -f $r.ui)
    Write-Host ("           notes: {0}" -f $r.notes)
}

# 控制台表格
$results | Format-Table name, ok, frames, last_fps, med_ms, fps60, fps600, draws, tris, present -AutoSize

# summary.json：单场景写对象；多场景写数组（每个元素字段固定）。
if ($results.Count -eq 1) {
    $results[0] | ConvertTo-Json -Depth 5 | Set-Content -Path (Join-Path $OutRoot "summary.json") -Encoding utf8
} else {
    $results | ConvertTo-Json -Depth 5 | Set-Content -Path (Join-Path $OutRoot "summary.json") -Encoding utf8
}
Write-Host "`nsummary -> $(Join-Path $OutRoot 'summary.json')"

# 退出码：全部 ok 才 0
if ($results | Where-Object { -not $_.ok }) { exit 1 } else { exit 0 }
