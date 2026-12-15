# BECF 构建兼容 gate（2026-12-13）
#
# 一条命令跑完「引擎编译 + pack 单测 + 三个项目打包 + 运行冒烟」，并把结果写成
# docs\验收\gate-build-<时间>.json；任何一项不过 → 退出码 1。
#
# 口径（与 docs/port/构建兼容-20261213.md 一致）：
#   * 打包一律走 tools\pack-project.ps1（strip 默认开），不拿 -NoStrip 兜底；
#   * 可玩包必须有宿主 dll，run_smoke 必须 ok（exit=0 + 出帧 + 脚本跑起来）；
#   * 没有宿主的包（脚手架 gate4）只做结构门禁，run_smoke=skipped-no-host；
#   * 包内不允许 target/ logs/ *.tmp csharp_cache（pack 脚本自检已判失败）；
#   * 包内宿主必须与引擎 API 同代（HOST_STALE 预检）。
#
# 用法：
#   pwsh -NoProfile -File E:\becf\tools\gate-build.ps1
#   pwsh -NoProfile -File E:\becf\tools\gate-build.ps1 -SkipRust      # 只重跑打包段
#   pwsh -NoProfile -File E:\becf\tools\gate-build.ps1 -SkipPlane     # 只跑部分项目

param(
    [switch]$SkipRust,
    [switch]$SkipPlane,
    [switch]$SkipCoin,
    [switch]$SkipGate4,
    [string]$PlaneOut = 'E:\becf\_tmp_gate\plane_dist',
    [string]$CoinOut = 'E:\becf\projects\金币跑酷\dist_staging_gate',
    [string]$Gate4Dir = 'E:\becf\_tmp_gate\gate4',
    [string]$Gate4Out = 'E:\becf\_tmp_gate\gate4\dist_gate',
    [string]$PlaneHostDll = '',
    [string]$BecfExe = 'E:\becf\target\release\becf.exe',
    [string]$LevelOut = 'E:\becf\_tmp_level\plane.level',
    [switch]$SkipLevelCli
)

$ErrorActionPreference = 'Stop'
$env:RUSTUP_HOME = 'E:\rustup'
$env:CARGO_HOME = 'E:\cargo'
$env:RUSTFLAGS = '-Zlocation-detail=none'
$repo = 'E:\becf'
$packScript = Join-Path $repo 'tools\pack-project.ps1'
$targetDir = 'E:\becf\target_pack'
$rows = New-Object System.Collections.Generic.List[object]

function Add-Row([string]$name, [string]$step, [bool]$ok, [string]$detail) {
    $rows.Add([pscustomobject][ordered]@{ item = $name; step = $step; ok = $ok; detail = $detail })
    $color = if ($ok) { 'Green' } else { 'Red' }
    $tag = if ($ok) { ' OK ' } else { 'FAIL' }
    Write-Host ("[{0}] {1,-22} {2,-14} {3}" -f $tag, $name, $step, $detail) -ForegroundColor $color
}

function Read-Report([string]$dir) {
    $p = Join-Path $dir 'pack_report.json'
    if (-not (Test-Path -LiteralPath $p)) { return $null }
    return (Get-Content -LiteralPath $p -Raw -Encoding UTF8 | ConvertFrom-Json)
}

function Test-Pack([string]$name, [string]$project, [string]$outDir, [string[]]$extraArgs, [string[]]$requireLangs) {
    $log = Join-Path $repo ("docs\验收\gate-{0}.log" -f ($name -replace '[^\w]', '_'))
    $packArgs = @('-NoProfile', '-File', $packScript, '-Project', $project, '-Backend', 'gl', '-OutDir', $outDir) + $extraArgs
    & pwsh @packArgs *> $log
    $code = $LASTEXITCODE
    $r = Read-Report $outDir
    if (-not $r) {
        Add-Row $name 'pack' $false "exit=$code，无 pack_report.json（日志 docs\验收\$(Split-Path $log -Leaf)）"
        return
    }
    $problems = New-Object System.Collections.Generic.List[string]
    if ($code -ne 0) { $problems.Add("exit=$code") }
    if (-not $r.ok) { $problems.Add("ok=$($r.ok)") }
    if ($r.stage -ne 'done') { $problems.Add("stage=$($r.stage)") }
    if ($r.script_check.status -ne 'ok' -or [int]$r.script_check.failed -ne 0) { $problems.Add("script_check=failed") }
    if (@($r.errors).Count -gt 0) { $problems.Add("errors=$(@($r.errors).Count)") }
    if ([int]$r.files.count -le 0) { $problems.Add('files=0') }
    $smoke = $r.run_smoke
    if ($smoke.status -ne 'ok' -and $smoke.status -ne 'skipped-no-host') { $problems.Add("run_smoke=$($smoke.status)") }
    # §7.1 计数口径：models_expected=源 *.obj 数；models_in_level=.level 清单 models 数；
    # *.mtl 仅附属（model_files_expected），不参与比较。旧 models_in_pkg(obj+mtl) 口径废弃。
    $cl = $r.closure
    $levelRel = [string]$cl.level_file
    if ($levelRel) {
        if ([int]$cl.models_expected -ne [int]$cl.models_in_level) {
            $problems.Add("level models $($cl.models_in_level)/$($cl.models_expected)")
        }
        if ([int]$cl.models_in_level -lt 1) { $problems.Add('level models=0') }
        $levelDisk = Join-Path $outDir ($levelRel -replace '/', '\')
        if (-not (Test-Path -LiteralPath $levelDisk)) { $problems.Add("level 文件缺失 $levelRel") }
        if ($smoke.level_mounted -ne $true) { $problems.Add('冒烟缺少 [level] mounted') }
        if ([int]$smoke.models_loaded -lt 1) { $problems.Add("models_loaded=$($smoke.models_loaded)") }
    }
    elseif ($cl.policy -eq 'runtime-spawn') {
        # 无 main_scene 的旧 -AllAssets 逃生口：只比 obj（mtl 附属）。
        if ([int]$cl.models_expected -ne [int]$cl.models_in_pkg_obj) {
            $problems.Add("loose obj $($cl.models_in_pkg_obj)/$($cl.models_expected)")
        }
    }
    foreach ($lang in @($requireLangs)) {
        if ($lang -and (",$($smoke.language)," -notlike "*,$lang,*")) { $problems.Add("缺语言 $lang") }
    }
    $ok = $problems.Count -eq 0
    if ($levelRel) {
        $modelsTxt = "level=$levelRel models=$($cl.models_in_level)/$($cl.models_expected) mtl_files=$($cl.model_files_expected) mounted=$($smoke.level_mounted) loaded=$($smoke.models_loaded)"
    }
    elseif ($cl.policy -eq 'runtime-spawn') {
        $modelsTxt = "loose_obj=$($cl.models_in_pkg_obj)/$($cl.models_expected)"
    }
    else {
        $modelsTxt = "models=$($cl.models_in_pkg)"
    }
    $detail = "ok={0} stage={1} files={2}/{3}B smoke={4} {5} lang={6} scripts={7}" -f `
        $r.ok, $r.stage, $r.files.count, $r.files.bytes, $smoke.status,
        $modelsTxt, $smoke.language, $smoke.scripts_checked
    if (-not $ok) { $detail = ($problems -join '; ') + " | " + $detail }
    Add-Row $name 'pack+gate' $ok $detail
}

# §9.1：单文件编译 + inspect 段齐全（不依赖打包）。飞机大战 8 个 obj。
function Test-LevelCli {
    param([string]$Name, [string]$Project, [string]$Scene, [string]$Out, [string]$Exe)
    if (-not (Test-Path -LiteralPath $Exe)) {
        Add-Row $Name 'build-level' $false "becf.exe 不存在：$Exe（先 cargo build --release -p becf-cli）"
        return
    }
    $dir = Split-Path -Parent $Out
    if ($dir) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    $log = Join-Path $repo ("docs\验收\gate-{0}.log" -f ($Name -replace '[^\w]', '_'))
    $build = & $Exe --build-level --project $Project --scene $Scene --out $Out 2>&1 | ForEach-Object { $_.ToString() }
    $build | Set-Content -LiteralPath $log -Encoding UTF8
    $code = $LASTEXITCODE
    $problems = New-Object System.Collections.Generic.List[string]
    if ($code -ne 0) { $problems.Add("build exit=$code") }
    if (-not (Test-Path -LiteralPath $Out)) { $problems.Add('level 未生成') }
    $models = 0; $tris = 0
    if (($build -join "`n") -match '\[level\] ok=true.*models=(\d+).*triangles=(\d+)') {
        $models = [int]$Matches[1]; $tris = [int]$Matches[2]
    }
    if ($models -ne 8) { $problems.Add("models=$models != 8") }
    if ($tris -le 0) { $problems.Add("triangles=$tris") }

    $inspect = @(& $Exe --inspect-level $Out 2>&1 | ForEach-Object { $_.ToString() })
    $inspectText = $inspect -join "`n"
    if ($LASTEXITCODE -ne 0 -or $inspectText -notmatch 'schema=becf\.level/v1') { $problems.Add('inspect 失败/schema 不符') }
    if ($inspectText -notmatch 'name=level/manifest') { $problems.Add('缺 level/manifest 段') }
    if ($inspectText -notmatch 'name=scene/') { $problems.Add('缺 scene 段') }
    $modelSegs = ([regex]::Matches($inspectText, 'name=model/')).Count
    if ($modelSegs -ne 8) { $problems.Add("model 段=$modelSegs != 8") }

    $ok = $problems.Count -eq 0
    $detail = "models=$models tris=$tris model_segs=$modelSegs"
    if (-not $ok) { $detail = ($problems -join '; ') + " | " + $detail }
    Add-Row $Name 'level-cli' $ok $detail
}

Write-Host "== BECF 构建兼容 gate ==" -ForegroundColor Cyan
$sw = [System.Diagnostics.Stopwatch]::StartNew()

# 1. 引擎编译 + pack 单测
if (-not $SkipRust) {
    Push-Location $repo
    try {
        $out = & cargo +nightly check -p becf-engine --target-dir $targetDir 2>&1
        Add-Row 'becf-engine' 'cargo check' ($LASTEXITCODE -eq 0) ((($out | Select-String '^error' | Select-Object -First 3) -join ' ') )
        $out = & cargo +nightly test -p becf-engine --lib --target-dir $targetDir -- pack:: 2>&1
        $res = ($out | Select-String 'test result:' | Select-Object -Last 1).Line
        Add-Row 'becf-engine' 'pack:: tests' ($LASTEXITCODE -eq 0) $res
        $out = & cargo +nightly test -p becf-engine --lib --target-dir $targetDir -- level:: 2>&1
        $res = ($out | Select-String 'test result:' | Select-Object -Last 1).Line
        Add-Row 'becf-engine' 'level:: tests' ($LASTEXITCODE -eq 0) $res
        $out = & cargo +nightly test -p becf-assets --lib --target-dir $targetDir -- level:: 2>&1
        $res = ($out | Select-String 'test result:' | Select-Object -Last 1).Line
        Add-Row 'becf-assets' 'level:: tests' ($LASTEXITCODE -eq 0) $res
    }
    finally { Pop-Location }
}

# 1.5 关卡容器单文件编译/inspect（§9.1，飞机大战 8 obj）
if (-not $SkipLevelCli) {
    Test-LevelCli '飞机大战' 'E:\becf\projects\飞机大战' 'scenes/plane.bscene' $LevelOut $BecfExe
}

# 2. 项目打包（strip 默认；飞机大战/金币跑酷用各自宿主）
if (-not $SkipPlane) {
    $planeTxt = if ($PlaneHostDll) { $PlaneHostDll } else { '' }
    if ($planeTxt) { Test-Pack '飞机大战' 'E:\becf\projects\飞机大战' $PlaneOut @('-HostDll', $planeTxt, '-SkipBuild', '-TargetDir', 'E:\becf\target') @('cs') }
    else { Test-Pack '飞机大战' 'E:\becf\projects\飞机大战' $PlaneOut @('-SkipBuild', '-TargetDir', 'E:\becf\target') @('cs') }
}
if (-not $SkipCoin) {
    # 与飞机大战一致：使用已验证的 game_only release（E:\becf\target），
    # 宿主 dll 必须新于该目录 mainstream.dll，否则 pack 判 HOST_STALE。
    Test-Pack '金币跑酷' 'E:\becf\projects\金币跑酷' $CoinOut @('-HostDll', 'E:\becf\_target_coinrun_host\release\mainstream.dll', '-SkipBuild', '-TargetDir', 'E:\becf\target') @()
}
if (-not $SkipGate4) {
    # 四语言脚手架：--new-project 建出的项目，C#/BECF/Lua/Python 各一个脚本；
    # 用引擎侧 --build 入口（pack.rs + 统一 C# 预检），不再用脚本直调。
    $exe = Join-Path $targetDir 'debug\becf.exe'
    $o = Join-Path $repo 'docs\验收\gate_gate4_build.out.txt'
    $e = Join-Path $repo 'docs\验收\gate_gate4_build.err.txt'
    $p = Start-Process -FilePath $exe -ArgumentList @('--build', '--project', $Gate4Dir, '--out', $Gate4Out, '-SkipBuild') `
        -WorkingDirectory (Join-Path $targetDir 'debug') -PassThru -Wait -RedirectStandardOutput $o -RedirectStandardError $e
    $r = Read-Report $Gate4Out
    $langs = if ($r) { $r.run_smoke.language } else { '' }
    $ok = ($p.ExitCode -eq 0) -and $r -and $r.ok -and ($r.stage -eq 'done') -and
          (",$langs," -like '*,cs,*') -and (",$langs," -like '*,becf,*') -and
          (",$langs," -like '*,lua,*') -and (",$langs," -like '*,py,*') -and [int]$r.run_smoke.scripts_checked -ge 4
    $detail = "exit=$($p.ExitCode) ok=$($r.ok) stage=$($r.stage) lang=$langs scripts=$($r.run_smoke.scripts_checked) csfiles=$($r.script_check.checked) diags=$($r.script_check.failed) smoke=$($r.run_smoke.status)"
    Add-Row 'gate4(四语言)' '--build' ([bool]$ok) $detail
}

$elapsed = [int]$sw.ElapsedMilliseconds
$failed = @($rows | Where-Object { -not $_.ok })
Write-Host ""
$rows | Format-Table -AutoSize | Out-Host
if ($failed.Count -eq 0) { Write-Host "GATE: PASS（$($rows.Count) 项，$elapsed ms）" -ForegroundColor Green }
else { Write-Host "GATE: FAIL（$($failed.Count)/$($rows.Count) 项）" -ForegroundColor Red }

$dir = Join-Path $repo 'docs\验收'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$report = [ordered]@{
    schema   = 'becf.gate/v1'
    elapsed_ms = $elapsed
    pass     = ($failed.Count -eq 0)
    rows     = $rows.ToArray()
}
$rp = Join-Path $dir ("gate-build-{0}.json" -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
$report | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $rp -Encoding UTF8
Write-Host "报告：$rp" -ForegroundColor DarkGray
exit $(if ($failed.Count -eq 0) { 0 } else { 1 })
