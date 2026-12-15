<#
.SYNOPSIS
  看门狗 / 慢回调 / hang.flag 自测（可重复运行）。

.DESCRIPTION
  临时把物理验收2D 的 TriggerDoor.on start() 改成超长忙等，自动进入 Play，
  断言 runlog 中出现看门狗 stall 行：
    [stall] ... stage=script_start entity=TriggerDoor path=scripts/door.becf ms=... mem_mb=... threads=...
  且相邻 stall 行的 ms 单调增长；空闲超过 8s 时应生成 <stem>.hang.flag。
  无论成功失败，finally 都会用备份还原 door.becf 并校验 SHA256，绝不留下被改的验收脚本。

  用法：
    powershell -ExecutionPolicy Bypass -File tools\stall-selftest.ps1
    powershell -ExecutionPolicy Bypass -File tools\stall-selftest.ps1 -MaxSec 20 -StallMs 2000

.NOTES
  依赖：target\debug\mainstream.dll（含 crate::stall 看门狗）。
  前台短跑，到点硬 kill，不做无人值守长跑。
#>
[CmdletBinding()]
param(
    [int]$MaxSec = 18,
    [int]$StallMs = 0,          # 0 = 不设置 BECF_STALL_MS，验证默认 2000ms
    [switch]$KeepLogs
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$door = Join-Path $root 'projects\物理验收2D\scripts\door.becf'
$dll  = Join-Path $root 'target\debug\mainstream.dll'
$exe  = Join-Path $root 'target\debug\becf.exe'
$bak  = Join-Path $env:TEMP ('door.becf.stall-selftest-{0}.bak' -f (Get-Date -Format 'yyyyMMddHHmmss'))
$runDir = Join-Path $env:TEMP 'becf-stall-selftest\runlogs'
$errLog = Join-Path $env:TEMP 'becf-stall-selftest\stderr.log'

function Fail($msg) { Write-Host "[FAIL] $msg" -ForegroundColor Red; exit 1 }
function Ok($msg)   { Write-Host "[PASS] $msg" -ForegroundColor Green }

if (-not (Test-Path -LiteralPath $door)) { Fail "找不到验收脚本：$door" }
if (-not (Test-Path -LiteralPath $dll))  { Fail "找不到 dll，请先 cargo +nightly build -p mainstream：$dll" }
if (-not (Test-Path -LiteralPath $exe))  { Fail "找不到 loader：$exe" }

# ---- 0) 若上次硬崩溃留下同目录 .selftest-bak，先还原，避免污染 ----
$sideBak = "$door.selftest-bak"
if (Test-Path -LiteralPath $sideBak) {
    Write-Host "[restore] 发现上次遗留备份，先还原：$sideBak"
    Copy-Item -LiteralPath $sideBak -Destination $door -Force
    Remove-Item -LiteralPath $sideBak -Force
}

$origHash = (Get-FileHash -LiteralPath $door -Algorithm SHA256).Hash
$injected = $false
$proc = $null

try {
    # ---- 1) 备份 + 注入忙等（保留 BOM/编码）----
    Copy-Item -LiteralPath $door -Destination $bak -Force
    Copy-Item -LiteralPath $door -Destination $sideBak -Force
    $bytes = [System.IO.File]::ReadAllBytes($door)
    $hasBom = ($bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF)
    $text = [System.Text.Encoding]::UTF8.GetString($bytes)

    $pattern = '(?m)(on\s+start\s*\(\s*\)\s*\{)'
    $busy = "`$1`r`n  var stall_i = 0;`r`n  while (stall_i < 20000000000) { stall_i = stall_i + 1; }`r`n"
    $newText = [regex]::Replace($text, $pattern, $busy, 1)
    if ($newText -eq $text) { Fail "未能在 door.becf 中匹配 on start()，未做任何修改。" }
    $enc = New-Object System.Text.UTF8Encoding($hasBom)
    [System.IO.File]::WriteAllText($door, $newText, $enc)
    $injected = $true
    Write-Host "[inject] 已在 on start() 开头插入超长忙等（BOM=$hasBom），备份：$bak"

    # ---- 2) 起编辑器并自动 Play ----
    New-Item -ItemType Directory -Force $runDir | Out-Null
    Get-ChildItem $runDir -Filter *.log -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
    Get-ChildItem $runDir -Filter *.hang.flag -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
    Get-Process becf -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 400

    $env:TMP = Join-Path $root 'target\tmp'; $env:TEMP = $env:TMP
    New-Item -ItemType Directory -Force $env:TMP | Out-Null
    $env:BECF_GAMES_ROOT = Join-Path $root 'projects'
    $env:BECF_PROJECT_ROOT = Join-Path $root 'projects\物理验收2D'
    $env:BECF_EDITOR_OPEN_SCENE = Join-Path $root 'projects\物理验收2D\scenes\main.bscene'
    $env:BECF_EDITOR_ENTITY_MODEL = '1'
    $env:BECF_EDITOR_NO_CURSOR_LOCK = '1'
    $env:BECF_EDITOR_AUTO_PLAY_AFTER_MS = '1500'
    $env:BECF_RUNLOG = '1'
    $env:BECF_RUNLOG_EVERY = '1'
    $env:BECF_FRAME_LOG = '1'
    $env:BECF_RUNLOG_DIR = $runDir
    $env:BECF_MAX_FRAMES = '4000'
    # on start 是事件回调，默认 40 万指令预算（约几十 ms）会提前报错；
    # 自测把预算调高，让忙等能持续 >8s 以触发看门狗与 hang.flag。
    $env:BECF_BUDGET = '1000000000000'
    if ($StallMs -gt 0) { $env:BECF_STALL_MS = "$StallMs" } else { Remove-Item Env:BECF_STALL_MS -ErrorAction SilentlyContinue }
    Remove-Item Env:BECF_PLAY_TRACE -ErrorAction SilentlyContinue

    $sw = [Diagnostics.Stopwatch]::StartNew()
    $proc = Start-Process -FilePath $exe `
        -ArgumentList @('--game','empty','--dll',$dll,'--aa','msaa4','--res','1600x900') `
        -WorkingDirectory (Join-Path $root 'target\debug') `
        -RedirectStandardError $errLog -PassThru -WindowStyle Minimized

    $killed = $false
    while (-not $proc.HasExited -and $sw.Elapsed.TotalSeconds -lt $MaxSec) {
        Start-Sleep -Milliseconds 200
    }
    if (-not $proc.HasExited) {
        $killed = $true
        try { $proc.Kill() } catch {}
        Start-Sleep -Milliseconds 400
    }
    $sw.Stop()
    Get-Process becf -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    Write-Host "[run] 前台运行 $([math]::Round($sw.Elapsed.TotalSeconds,1))s 后结束（hardKill=$killed）"

    # ---- 3) 断言 ----
    $log = Get-ChildItem $runDir -Filter *.log -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $log) { Fail "未找到 runlog（$runDir）。stderr：`n$(if(Test-Path $errLog){Get-Content $errLog -Raw})" }

    $lines = Get-Content -LiteralPath $log.FullName
    $matched = @($lines | Where-Object {
        $_ -match '\[stall\]' -and
        $_ -match 'stage=script_start' -and
        $_ -match 'entity=TriggerDoor' -and
        $_ -match 'path=.*door\.becf'
    })

    if ($matched.Count -lt 2) {
        Write-Host "---- 匹配到的 stall 行（$($matched.Count)）----"
        $matched | ForEach-Object { Write-Host $_ }
        Write-Host "---- 全部 stall/play_milestone 行 ----"
        $lines | Where-Object { $_ -match '\[stall\]|play_milestone' } | Select-Object -Last 30 | ForEach-Object { Write-Host $_ }
        Fail "期望至少 2 条 stage=script_start entity=TriggerDoor 的 [stall] 行，实际 $($matched.Count) 条。"
    }

    $msList = @()
    foreach ($l in $matched) {
        if ($l -match 'ms=(\d+)') { $msList += [int64]$Matches[1] }
        if ($l -notmatch 'mem_mb=\d+' -or $l -notmatch 'threads=\d+') {
            Fail "stall 行缺少 mem_mb=/threads= 字段：$l"
        }
    }
    for ($i = 1; $i -lt $msList.Count; $i++) {
        if ($msList[$i] -le $msList[$i-1]) {
            Fail "ms 未单调增长：$($msList[$i-1]) -> $($msList[$i])。行：$($matched[$i])"
        }
    }
    Ok "看门狗 stall 行 $($matched.Count) 条，ms 单调增长：$($msList -join ' -> ')"
    $matched | Select-Object -First 3 | ForEach-Object { Write-Host "    $_" }

    # hang.flag（>8s 仍挂死）
    $flag = Get-ChildItem $runDir -Filter *.hang.flag -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $flag) {
        Fail "未生成 hang.flag（忙等应超过 8s）。runDir=$runDir"
    }
    $flagBody = Get-Content -LiteralPath $flag.FullName -Raw
    if ($flagBody -notmatch 'stage=script_start' -or $flagBody -notmatch 'entity=TriggerDoor') {
        Fail "hang.flag 内容缺少 stage/entity：`n$flagBody"
    }
    Ok "hang.flag 已生成：$($flag.Name)"
    Write-Host "    $($flagBody -replace "`r?`n", "`n    ")"

    if ($KeepLogs) { Write-Host "[keep] 日志保留在 $runDir" }
    else { Write-Host "[info] 日志目录：$runDir（可用 -KeepLogs 保留）" }

    Write-Host ""
    Ok "stall 自测通过。"
    exit 0
}
finally {
    # ---- 4) 无条件还原 door.becf 并校验 ----
    Get-Process becf -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    if ($injected -and (Test-Path -LiteralPath $bak)) {
        Copy-Item -LiteralPath $bak -Destination $door -Force
    }
    if (Test-Path -LiteralPath $sideBak) {
        Copy-Item -LiteralPath $sideBak -Destination $door -Force
        Remove-Item -LiteralPath $sideBak -Force -ErrorAction SilentlyContinue
    }
    $restoredHash = (Get-FileHash -LiteralPath $door -Algorithm SHA256).Hash
    if ($restoredHash -ne $origHash) {
        Write-Host "[FATAL] door.becf 还原后哈希不一致！原=$origHash 现=$restoredHash 备份=$bak" -ForegroundColor Red
        exit 2
    }
    if (Test-Path -LiteralPath $bak) { Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue }
    Write-Host "[restore] door.becf 已还原并校验 SHA256 一致（$restoredHash）。" -ForegroundColor Cyan
}
