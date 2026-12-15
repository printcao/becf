# test-overlap-check.ps1
# 打包前穿模（AABB 相交）警告的自测脚本。
#
# 默认端到端：在 E 盘临时目录生成「重叠 0.5m」与「不重叠」两个最小 2D 工程，
# 用 -SkipBuild -NoStrip 跑 pack-project.ps1，断言：
#   1) 重叠场景 stdout 出现严格格式 WARN 行，且 [pack-json].ok=true、warnings 含 OVERLAP；
#   2) 不重叠场景 ok=true、warnings 为 []、没有 WARN 实体行。
#
# 用法：
#   pwsh -File E:\becf\tools\test-overlap-check.ps1                 # 端到端（两次打包）
#   pwsh -File E:\becf\tools\test-overlap-check.ps1 -UnitOnly      # 只做函数级快速断言
#   pwsh -File E:\becf\tools\test-overlap-check.ps1 -TmpRoot E:\becf\tmp -DistRoot E:\becf\dist
#
# 只在 E 盘写测试工程/日志/产物；不触碰 Rust 源码与 tools/lib/becf-closure.ps1。

[CmdletBinding()]
param(
    [string]$TmpRoot = 'E:\becf\tmp',
    [string]$DistRoot = 'E:\becf\dist',
    [switch]$UnitOnly
)

$ErrorActionPreference = 'Stop'
$packScript = Join-Path $PSScriptRoot 'pack-project.ps1'
if (-not (Test-Path -LiteralPath $packScript)) { throw "找不到打包脚本：$packScript" }

$script:failures = New-Object System.Collections.Generic.List[string]
function Assert-True {
    param([bool]$Cond, [string]$Message)
    if ($Cond) { Write-Host "  [PASS] $Message" -ForegroundColor Green }
    else { Write-Host "  [FAIL] $Message" -ForegroundColor Red; $script:failures.Add($Message) }
}

# 生成一个最小 2D 工程。$Overlap=$true 时两实体中心相距 0.5m、尺寸 1x1（x 重叠 0.5m）。
function New-MinimalProject {
    param([string]$Dir, [bool]$Overlap)

    $sceneDir = Join-Path $Dir 'scenes'
    New-Item -ItemType Directory -Force -Path $sceneDir | Out-Null

    $projectJson = @'
{
  "name": "overlap-test",
  "version": "1.0.0",
  "template": "2d",
  "main_scene": "scenes/main.bscene",
  "render_backend": "gl"
}
'@
    $buildJson = @'
{
  "schema": "becf.build/v1",
  "name": "overlap-test",
  "game": "empty",
  "backend": "gl",
  "profile": "release",
  "dlls": ["mainstream.dll", "Secondaryflow.dll", "modelflowpoint.dll", "renderflow.dll", "pyflow.dll"],
  "assets": ["scenes"],
  "out": "dist"
}
'@
    Set-Content -LiteralPath (Join-Path $Dir 'project.json') -Value $projectJson -Encoding UTF8
    Set-Content -LiteralPath (Join-Path $Dir 'build.json') -Value $buildJson -Encoding UTF8

    $bX = if ($Overlap) { '0.5' } else { '3' }
    $scene = @"
# becf scene v1
scene overlap-test

# becf prefab v1
prefab A
node 0 A kind Group parent -
component 0 Transform pos 0,0,0
component 0 Collider2D size_x 1 size_y 1

# becf prefab v1
prefab B
node 0 B kind Group parent -
component 0 Transform pos $bX,0,0
component 0 Collider2D size_x 1 size_y 1
"@
    Set-Content -LiteralPath (Join-Path $sceneDir 'main.bscene') -Value $scene -Encoding UTF8
}

# 从 pack-project.ps1 用 AST 抽取纯函数（不执行整个打包脚本）。
function Import-OverlapFunctions {
    $tokens = $null; $parseErrors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile($packScript, [ref]$tokens, [ref]$parseErrors)
    if ($parseErrors -and $parseErrors.Count -gt 0) {
        throw ("pack-project.ps1 语法错误：" + ($parseErrors | ForEach-Object { $_.Message }))
    }
    $names = @(
        'Get-BecfFieldNumber', 'Get-BecfVec3Pos',
        'Get-BecfSceneColliderEntities', 'Invoke-BecfOverlapCheck'
    )
    $sb = New-Object System.Text.StringBuilder
    foreach ($n in $names) {
        $fn = $ast.Find({
            param($x) $x -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $x.Name -eq $n
        }, $false)
        if (-not $fn) { throw "缺少函数：$n" }
        [void]$sb.AppendLine($fn.Extent.Text)
    }
    if (-not (Test-Path -LiteralPath $TmpRoot)) { New-Item -ItemType Directory -Force -Path $TmpRoot | Out-Null }
    $tmp = Join-Path $TmpRoot ("_overlap-funcs-{0}.ps1" -f (Get-Random))
    Set-Content -LiteralPath $tmp -Value $sb.ToString() -Encoding UTF8
    return $tmp
}

function Test-Unit {
    Write-Host '== 函数级快速断言 ==' -ForegroundColor Cyan
    $tmp = Import-OverlapFunctions
    try {
        # 在本函数作用域 dot-source，抽取的函数在下面的断言调用中可见。
        . $tmp
        $overlapDir = Join-Path $TmpRoot 'overlap-proj'
        $cleanDir = Join-Path $TmpRoot 'overlap-proj-clean'
        New-MinimalProject -Dir $overlapDir -Overlap $true
        New-MinimalProject -Dir $cleanDir -Overlap $false

        $w = @(Invoke-BecfOverlapCheck -ProjectFull $overlapDir -MainSceneRel 'scenes/main.bscene' -Closure $null 6>$null)
        Assert-True ($w.Count -eq 1) "重叠场景返回 1 条记录（实际 $($w.Count)）"
        if ($w.Count -eq 1) {
            Assert-True ($w[0].code -eq 'OVERLAP') 'code=OVERLAP'
            Assert-True (($w[0].entities -join ',') -eq 'A,B') 'entities=[A,B]'
            Assert-True ([math]::Abs([double]$w[0].overlap_m - 0.5) -lt 1e-9) 'overlap_m=0.5'
            Assert-True ($w[0].detail -eq '实体 A 与 B 穿模 overlap=0.50m') "detail 严格格式：$($w[0].detail)"
        }

        $w2 = @(Invoke-BecfOverlapCheck -ProjectFull $cleanDir -MainSceneRel 'scenes/main.bscene' -Closure $null 6>$null)
        Assert-True ($w2.Count -eq 0) "不重叠场景返回 0 条（实际 $($w2.Count)）"
    }
    finally {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
    }
}

function Test-FullPack {
    Write-Host '== 端到端打包断言（-SkipBuild -NoStrip） ==' -ForegroundColor Cyan

    $cases = @(
        [pscustomobject]@{ Name = 'overlap'; Dir = (Join-Path $TmpRoot 'overlap-proj'); Out = (Join-Path $DistRoot 'overlap-proj'); ExpectWarn = $true },
        [pscustomobject]@{ Name = 'clean';   Dir = (Join-Path $TmpRoot 'overlap-proj-clean'); Out = (Join-Path $DistRoot 'overlap-proj-clean'); ExpectWarn = $false }
    )

    foreach ($c in $cases) {
        Write-Host "-- $($c.Name): $($c.Dir)" -ForegroundColor DarkCyan
        New-MinimalProject -Dir $c.Dir -Overlap:$c.ExpectWarn

        $log = Join-Path $TmpRoot ("{0}-run.log" -f $c.Name)
        if (Test-Path -LiteralPath $log) { Remove-Item -LiteralPath $log -Force }

        & pwsh -NoProfile -File $packScript -Project $c.Dir -OutDir $c.Out -SkipBuild -NoStrip *> $log
        $exit = $LASTEXITCODE
        $text = Get-Content -LiteralPath $log -Raw -Encoding UTF8

        Assert-True ($exit -eq 0) "$($c.Name) 打包退出码 0（实际 $exit；日志 $log）"

        $jsonLine = ($text -split "`r?`n" | Where-Object { $_ -match '^\[pack-json\]' } | Select-Object -Last 1)
        Assert-True ([bool]$jsonLine) "$($c.Name) 输出了 [pack-json] 行"
        if (-not $jsonLine) { continue }

        $json = ($jsonLine -replace '^\[pack-json\]\s*', '')
        $report = $null
        try { $report = $json | ConvertFrom-Json } catch { Assert-True $false "$($c.Name) [pack-json] 可解析：$($_.Exception.Message)"; continue }

        Assert-True ($report.ok -eq $true) "$($c.Name) ok=true（stage=$($report.stage)）"
        Assert-True ($null -ne $report.warnings) "$($c.Name) 报告含 warnings 字段"

        if ($c.ExpectWarn) {
            Assert-True ($text -match 'WARN 实体 A 与 B 穿模 overlap=0\.50m') 'stdout 含严格 WARN 行：WARN 实体 A 与 B 穿模 overlap=0.50m'
            $raw = [regex]::Match($json, '"warnings":\[\{.*?\}\]').Value
            Assert-True ($raw -match '"code":"OVERLAP"') "warnings 含 OVERLAP：$raw"
            Assert-True ($raw -match '"entities":\["A","B"\]') 'warnings.entities=[A,B]'
            Assert-True ($raw -match '"overlap_m":0\.5') 'warnings.overlap_m=0.5'
            Assert-True ($raw -match '"detail":"实体 A 与 B 穿模 overlap=0\.50m"') 'warnings.detail 严格格式'
            Assert-True (@($report.warnings).Count -eq 1) "warnings 数组 1 条（实际 $(@($report.warnings).Count)）"
        }
        else {
            Assert-True ($json -match '"warnings":\[\]') '不重叠场景原始 JSON 为 "warnings":[]'
            Assert-True (@($report.warnings).Count -eq 0) 'warnings 数组为空'
            Assert-True ($text -notmatch 'WARN 实体 .* 穿模 overlap=') 'stdout 没有穿模 WARN 行'
        }
    }
}

Test-Unit
if (-not $UnitOnly) { Test-FullPack }

Write-Host ''
if ($script:failures.Count -gt 0) {
    Write-Host ("结果：{0} 项失败" -f $script:failures.Count) -ForegroundColor Red
    exit 1
}
Write-Host '结果：全部通过' -ForegroundColor Green
exit 0
