# 按项目打包：读 <项目>\build.json，编译并装配一个可双击运行的产物目录。
# 产物名、game id、dll 清单、输出目录全部来自项目，引擎不写死任何玩法。
#
# 用法：
#   pwsh -File tools\pack-project.ps1 -Project '.\MyProject'
#   pwsh -File tools\pack-project.ps1 -Project '.\MyProject' -OutDir '.\MyProject\dist' -SkipBuild
#   pwsh -File tools\pack-project.ps1 -Project '.\MyProject' -FullBuild
#   pwsh -File tools\pack-project.ps1 -Project '.\MyProject' -NoStrip
#
# build.json（放项目根，新建项目时自动生成）：
# {
#   "schema": "becf.build/v1",
#   "name": "我的游戏",          # 产物 exe 名（<name>.exe）
#   "game": "empty",            # 正式版强制运行的游戏 id，写入 game.release
#   "backend": "gl",            # gl / vk
#   "profile": "release",       # release=game_only 编译（无编辑器）；full=开发版外壳
#   "dlls": ["mainstream.dll", "Secondaryflow.dll", "modelflowpoint.dll", "renderflow.dll", "pyflow.dll"],
#   "out": "dist"               # 相对项目根的默认输出目录
# }
param(
    [Parameter(Mandatory = $true)][string]$Project,
    [string]$OutDir = '',
    # 正式包后端固定 GL（GPU 直显）。允许显式 -Backend vk 出实验包，
    # 但不允许默认落到 rust/cpp 这类 CPU 后端；BECF_RENDER_BACKEND 仍可在运行期覆盖。
    [string]$Backend = 'gl',
    # 注入 mainstream 的特性清单；留空时正式包使用 game_only。
    [string]$Features = '',
    # 强制开发版外壳（含编辑器/项目中心），覆盖 build.json 的 profile。
    [switch]$FullBuild,
    [switch]$SkipBuild,
    [switch]$NoStrip
)

if ($PSVersionTable.PSVersion.Enginer -lt 7) {
    Write-Host '[FAIL] 必须使用 pwsh 7。' -ForegroundColor Red
    exit 1
}

function Fail([string]$msg) {
    Write-Host "[FAIL] $msg" -ForegroundColor Red
    exit 1
}

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$projFull = [System.IO.Path]::GetFullPath($Project).TrimEnd('\')
if (-not (Test-Path -LiteralPath $projFull)) { Fail "项目目录不存在：$projFull" }
if (-not (Test-Path -LiteralPath (Join-Path $projFull 'project.json'))) {
    Fail "$projFull 没有 project.json，不是有效 BECF 项目"
}

# ---- 1. 读构建配置（缺 build.json 时用项目清单兜底） ----
$buildFile = Join-Path $projFull 'build.json'
if (Test-Path -LiteralPath $buildFile) {
    try { $b = Get-Content -LiteralPath $buildFile -Raw -Encoding UTF8 | ConvertFrom-Json }
    catch { Fail "build.json 解析失败：$($_.Exception.Message)" }
} else {
    Write-Host '[WARN] 项目没有 build.json，按 project.json 兜底（name/template/backend）' -ForegroundColor Yellow
    $m = Get-Content -LiteralPath (Join-Path $projFull 'project.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    $b = [pscustomobject]@{
        name = $m.name; game = $m.template; backend = $m.backend
        profile = 'full'; dlls = @('mainstream.dll', 'Secondaryflow.dll', 'modelflowpoint.dll', 'renderflow.dll'); out = 'dist'
    }
}

$name = if ($b.name) { $b.name.Trim() } else { Split-Path -Leaf $projFull }
$gameId = if ($b.game) { $b.game.Trim().ToLower() } else { 'empty' }
# 口径（2026-12-13）：正式包后端以 GL 为准。-Backend 未显式传时用脚本默认 gl；
# build.json 只作兜底，且不允许是 rust/cpp（CPU 诊断后端不能作为发布形态）。
$backend = if ($PSBoundParameters.ContainsKey('Backend')) { $Backend.Trim().ToLower() }
           elseif ($b.backend) { $b.backend.Trim().ToLower() }
           else { 'gl' }
if ($backend -notin @('gl', 'vk')) { Fail "正式包后端只能是 gl/vk（默认 gl），实际：$backend" }
$profile = if ($b.profile) { $b.profile.Trim().ToLower() } else { 'release' }
if ($FullBuild) { $profile = 'full' }
$dlls = if ($b.dlls) { @($b.dlls) } else { @('mainstream.dll', 'Secondaryflow.dll', 'modelflowpoint.dll', 'renderflow.dll') }
# 需要随包发布的项目资源（相对项目根）。带真实 OBJ/MTL 的项目必须显式声明，
# 否则正式包只剩 dll、运行期找不到 assets/models。
$assets = if ($b.assets) { @($b.assets) } else { @() }
if ($profile -notin @('release', 'full')) { Fail "build.json profile 只能是 release/full，实际：$profile" }
if (-not $OutDir) {
    $rel = if ($b.out) { $b.out } else { 'dist' }
    $OutDir = Join-Path $projFull $rel
}
$outFull = [System.IO.Path]::GetFullPath($OutDir).TrimEnd('\')

$exeName = "$name.exe"
Write-Host "[0/5] 项目=$projFull  产物=$exeName  game=$gameId  backend=$backend  profile=$profile" -ForegroundColor Cyan

# ---- 2. 编译 ----
if (-not $SkipBuild) {
    Write-Host '[1/5] cargo +nightly build --release（含指纹剥离口径）' -ForegroundColor Cyan
    # 与 pack.ps1 同口径：nightly + -Zlocation-detail=none + 自有路径重映射到 `src`。
    # 缺这一套会让 mainstream.dll 的 .rdata 残留 `crates\...\src\*.rs`，判据 A 必挂。
    $remapArgs = @(
        "--remap-path-prefix=$root=src",
        "--remap-path-prefix=$($root.Replace('\','/'))=src"
    )
    # 使用当前 rustup 环境；nightly 由维护者自行安装。
    $env:RUSTFLAGS = (@($env:RUSTFLAGS) + $remapArgs + @('-Zlocation-detail=none') |
        Where-Object { $_ }) -join ' '
    $nv = (& rustc +nightly -V 2>&1) -join ' '
    if ($nv -notmatch 'nightly') { Fail "要求 nightly 工具链，请先执行 rustup toolchain install nightly；实际：$nv" }
    Write-Host "[INFO] $nv" -ForegroundColor DarkGray

    & cargo +nightly build --release -p becf -p secondaryflow -p modelflowpoint -p renderflow
    if ($LASTEXITCODE -ne 0) { Fail 'cargo build（loader/模块 dll）失败' }
    if ($profile -eq 'release') {
        # 正式版只编运行时：game_only。具体玩法由项目资源和脚本提供。
        $feat = if ($Features.Trim()) { $Features.Trim() } else { 'game_only' }
        Write-Host "[INFO] mainstream 特性：$feat" -ForegroundColor DarkGray
        & cargo +nightly build --release -p mainstream --no-default-features --features $feat
        if ($LASTEXITCODE -ne 0) { Fail 'cargo build（mainstream game_only）失败' }
    } else {
        & cargo +nightly build --release -p mainstream
        if ($LASTEXITCODE -ne 0) { Fail 'cargo build（mainstream）失败' }
    }
} else {
    Write-Host '[1/5] -SkipBuild：跳过编译' -ForegroundColor Yellow
}

$required = @('target\release\becf.exe', 'target\release\mainstream.dll',
    'target\release\Secondaryflow.dll', 'target\release\modelflowpoint.dll', 'target\release\renderflow.dll')
foreach ($f in $required) { if (-not (Test-Path -LiteralPath $f)) { Fail "缺少产物 $f" } }

# 正式版必须确认 mainstream 不含编辑器界面字样，避免把开发版 dll 打进包。
if ($profile -eq 'release') {
    $bytes = [System.IO.File]::ReadAllBytes('target\release\mainstream.dll')
    $u8 = [System.Text.Encoding]::UTF8.GetString($bytes)
    $u16 = [System.Text.Encoding]::Unicode.GetString($bytes)
    if ($u8.Contains('项目中心') -or $u16.Contains('项目中心')) {
        Fail 'target\release\mainstream.dll 是开发版（含项目中心代码）。去掉 -SkipBuild 重新编译。'
    }
}

# ---- 3. 准备目录 ----
Write-Host "[2/5] 准备目录 $outFull" -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $outFull | Out-Null

# 顶层资源目录白名单：build.json 显式声明要随包的资源才允许出现在产物里。
$assetTops = @($assets | ForEach-Object { ($_ -split '[\\/]')[0] } | Select-Object -Unique)

$generated = @($exeName, 'becf.exe') + $dlls + @('game.release', 'backend.txt', '说明.txt') + $assetTops
foreach ($n in $generated) {
    $p = Join-Path $outFull $n
    if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force }
}

$copyNames = @($exeName) + $dlls
foreach ($n in $copyNames) {
    $p = Join-Path $outFull $n
    if (Test-Path -LiteralPath $p) {
        try {
            $fs = [System.IO.File]::Open($p, 'Open', 'ReadWrite', 'None'); $fs.Close()
        } catch { Fail "$p 被占用，请先关闭正在运行的游戏（taskkill /F /IM `"$exeName`"）" }
    }
}

# ---- 4. 复制 + 标记 ----
Write-Host '[3/5] 复制产物' -ForegroundColor Cyan
Copy-Item 'target\release\becf.exe' (Join-Path $outFull $exeName) -Force
foreach ($f in $dlls) {
    $src = Join-Path 'target\release' $f
    if (Test-Path -LiteralPath $src) {
        Copy-Item $src (Join-Path $outFull $f) -Force
    } else {
        Write-Host "  [WARN] 缺 $f，跳过（游戏若依赖它会启动失败）" -ForegroundColor Yellow
    }
}
# 项目资源（assets/models、scenes 等）：按 build.json 的 assets 声明逐项拷到 exe 同级，
# 运行期由 resolve_project_dir 落到 exe 目录后按真实文件加载。
foreach ($a in $assets) {
    $src = Join-Path $projFull $a
    if (-not (Test-Path -LiteralPath $src)) { Fail "build.json 声明的资源不存在：$src" }
    $dst = Join-Path $outFull $a
    $dstParent = Split-Path -Parent $dst
    if ($dstParent -and -not (Test-Path -LiteralPath $dstParent)) {
        New-Item -ItemType Directory -Force -Path $dstParent | Out-Null
    }
    Copy-Item -LiteralPath $src -Destination $dst -Recurse -Force
    Write-Host "  [OK] 资源 $a → $a" -ForegroundColor DarkGray
}
# game.release 里写运行时 id：正式版据此选择项目运行入口。
Set-Content -LiteralPath (Join-Path $outFull 'game.release') -Value $gameId -Encoding UTF8
# backend.txt 记录本包的后端口径（默认 gl），供打包断言与运行期核对。
Set-Content -LiteralPath (Join-Path $outFull 'backend.txt') -Value $backend -Encoding UTF8

$readme = @"
BECF 项目包：$name
==================

双击「$exeName」直接进入游戏。本目录只包含运行所需文件，不含编辑器与项目中心。

game.release 里写着游戏 id「$gameId」，请勿删除或改写。
后端：$backend    构建档：$profile
"@
$readme | Set-Content -LiteralPath (Join-Path $outFull '说明.txt') -Encoding UTF8

# ---- 5. 断言 ----
Write-Host '[4/5] 断言产物完整性' -ForegroundColor Cyan
foreach ($n in @($exeName, 'mainstream.dll', 'game.release')) {
    if (-not (Test-Path -LiteralPath (Join-Path $outFull $n))) { Fail "缺少 $n" }
}
foreach ($bad in @('config', 'games', 'assets', 'scripts', 'docs')) {
    if ($bad -in $assetTops) { continue }   # build.json 显式声明的资源除外
    if (Test-Path -LiteralPath (Join-Path $outFull $bad)) { Fail "$outFull 里出现了开发期目录 $bad" }
}
$bf = @(Get-ChildItem -LiteralPath $outFull -Filter '*.bf' -File -Force -ErrorAction SilentlyContinue)
if ($bf.Count -gt 0) { Fail "$outFull 里出现了 .bf 资产卷" }
# 上次构建残留（如换过 dlls 清单）会让指纹扫描混入旧文件，正式包只允许本次产物。
$extra = @(Get-ChildItem -LiteralPath $outFull -File -Force |
    Where-Object { $_.Name -notin $generated })
if ($extra.Count -gt 0) {
    Fail ("目录里有多余文件（正式包不允许）：" + (($extra | ForEach-Object { $_.Name }) -join '、'))
}
$landed = (Get-Content -LiteralPath (Join-Path $outFull 'game.release') -Raw -Encoding UTF8).Trim()
if ($landed -ne $gameId) { Fail "game.release 内容不符：期望 $gameId 实际 $landed" }

# 后端断言：正式包默认必须是 GPU/GL；只有显式 -Backend vk 出实验包才允许 vk。
# 这里同时核对“落盘记录”和“本次生效值”，防止误打成 rust/cpp 之类的 CPU 后端。
$landedBackend = (Get-Content -LiteralPath (Join-Path $outFull 'backend.txt') -Raw -Encoding UTF8).Trim()
if ($landedBackend -ne $backend) { Fail "backend.txt 内容不符：期望 $backend 实际 $landedBackend" }
if ($landedBackend -notin @('gl', 'vk')) { Fail "正式包后端非法：$landedBackend（只允许 gl/vk，默认 gl）" }
if ($backend -ne 'gl' -and -not $PSBoundParameters.ContainsKey('Backend')) {
    Fail "默认包后端必须为 gl，实际 $backend（CPU 后端不得作为正式包）"
}
Write-Host "  [OK] 后端断言通过：backend=$landedBackend（GPU 直显默认路径）" -ForegroundColor Green

# ---- 6. 指纹剥离（正式包默认做） ----
# 6.0 先擦掉残留的 `*.rs` 文件名串：nightly 的 location-detail=none 只去掉行号，
#     panic 位置里的文件名（如 `game.rs`）仍留在 .rdata，会被判据 A 判为 Rust 指纹。
#     只处理前后是 NUL/空格/斜杠 的独立 C 串，避免误伤其它数据。
function Clear-RustFileNames([string]$path) {
    $bytes = [System.IO.File]::ReadAllBytes($path)
    $enc = [System.Text.Encoding]::GetEncoding(28591)
    $s = $enc.GetString($bytes)
    $rx = [regex]'[A-Za-z0-9_\-]{1,40}\.rs'
    $n = 0
    foreach ($m in $rx.Matches($s)) {
        $i = $m.Index
        $L = $m.Length
        $prev = if ($i -gt 0) { $bytes[$i - 1] } else { 0 }
        $next = if (($i + $L) -lt $bytes.Length) { $bytes[$i + $L] } else { 0 }
        $okPrev = ($prev -eq 0 -or $prev -eq 0x20 -or $prev -eq 0x2F -or $prev -eq 0x5C)
        $okNext = ($next -eq 0 -or $next -eq 0x20)
        if ($okPrev -and $okNext) {
            for ($k = 0; $k -lt $L; $k++) { $bytes[$i + $k] = 0 }
            $n++
        }
    }
    if ($n -gt 0) { [System.IO.File]::WriteAllBytes($path, $bytes) }
    return $n
}

if (-not $NoStrip -and $profile -eq 'release') {
    Write-Host '[5/5] 擦除 .rs 文件名串 + 剥离 Rust/MIR/LLVM 指纹并扫描' -ForegroundColor Cyan
    $erased = 0
    foreach ($f in @($exeName) + $dlls) {
        $p = Join-Path $outFull $f
        if (Test-Path -LiteralPath $p) {
            $c = Clear-RustFileNames $p
            if ($c -gt 0) { Write-Host "  $f 擦除 $c 处 .rs 文件名串" -ForegroundColor DarkGray }
            $erased += $c
        }
    }
    $stripScript = Join-Path $PSScriptRoot 'strip-rust-fingerprints.ps1'
    if (-not (Test-Path -LiteralPath $stripScript)) { Fail "缺少 $stripScript" }
    $reportDir = Join-Path $root 'docs\验收'
    New-Item -ItemType Directory -Force -Path $reportDir | Out-Null
    $report = Join-Path $reportDir ("strip-project-{0}.json" -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
    & pwsh -NoProfile -File $stripScript -Input $outFull -ReportJson $report
    if ($LASTEXITCODE -ne 0) { Fail "指纹剥离判据 A 未通过，报告：$report" }
} else {
    Write-Host '[5/5] 跳过指纹剥离（-NoStrip 或 profile=full）' -ForegroundColor Yellow
}

Get-ChildItem -LiteralPath $outFull -File -Force |
    Select-Object Name, @{n = 'KB'; e = { [math]::Round($_.Length / 1KB, 1) } }, LastWriteTime |
    Format-Table -AutoSize | Out-Host

# 正式版编译会覆盖 target\release\mainstream.dll；打包完成后恢复开发版，避免后续误用。
if (-not $SkipBuild -and $profile -eq 'release') {
    Write-Host '[6/6] 恢复开发版 mainstream.dll（target\release）' -ForegroundColor Cyan
    & cargo +nightly build --release -p mainstream | Out-Null
    if ($LASTEXITCODE -ne 0) { Write-Host '[WARN] 开发版 mainstream 恢复失败（包已完成，不影响交付）' -ForegroundColor Yellow }
}

Write-Host "`n[OK] 项目包已输出：$outFull" -ForegroundColor Green
exit 0
