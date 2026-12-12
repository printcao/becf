# 构建静态 pyflow.dll（独立 target）并 stage 到 cargo test/run 常用目录。
# 正式发布目录 dist_pyflow 由打包流程单独复制；本脚本不写发布目录。
#
# 用法：
#   pwsh -File .\tools\stage-pyflow.ps1
#   pwsh -File .\tools\stage-pyflow.ps1 -Check
#
# 说明：BECF_PYFLOW_DLL 仅用于测试/诊断；显式设置时作为唯一候选，避免负例被
# deps 目录中的真实 DLL 掩盖。正式包不设置该环境变量，pyhost 查找顺序为
# <exe_dir>\pyflow.dll，其次 mainstream.dll 所在目录。

param(
    [switch]$Check,
    [string]$RepoRoot = '',
    [string]$PyflowTargetDir = ''
)

$ErrorActionPreference = 'Stop'
if (-not $RepoRoot) { $RepoRoot = Split-Path -Parent $PSScriptRoot }
if (-not $PyflowTargetDir) { $PyflowTargetDir = Join-Path $RepoRoot 'target_pyflow' }
$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargoCmd) {
    throw '找不到 cargo，请先安装 Rust 工具链。'
}
$cargo = $cargoCmd.Source

$source = Join-Path $PyflowTargetDir 'release\pyflow.dll'

if (-not $Check) {
    Write-Host "[stage-pyflow] cargo build -p pyflow --release (CARGO_TARGET_DIR=$PyflowTargetDir)"
    $env:CARGO_TARGET_DIR = $PyflowTargetDir
    $env:RUSTFLAGS = '-C target-feature=+crt-static'
    & $cargo build --manifest-path (Join-Path $RepoRoot 'crates\pyflow\Cargo.toml') --release
    if ($LASTEXITCODE -ne 0) {
        throw "pyflow release build failed: exit=$LASTEXITCODE"
    }
}

if (-not (Test-Path -LiteralPath $source)) {
    throw "缺少构建产物: $source；请先不带 -Check 运行本脚本。"
}

$sourceItem = Get-Item -LiteralPath $source
$sourceHash = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
Write-Host ("[source] {0} {1} B {2}" -f $source, $sourceItem.Length, $sourceHash)

$destDirs = @(
    (Join-Path $RepoRoot 'target\debug'),
    (Join-Path $RepoRoot 'target\debug\deps'),
    (Join-Path $RepoRoot 'target\release'),
    (Join-Path $RepoRoot 'target\release\deps')
)

$failures = 0
foreach ($dir in $destDirs) {
    if (-not (Test-Path -LiteralPath $dir -PathType Container)) {
        Write-Host "[skip] 目录不存在: $dir"
        continue
    }

    $dest = Join-Path $dir 'pyflow.dll'
    if ($Check) {
        if (-not (Test-Path -LiteralPath $dest)) {
            Write-Warning "[missing] $dest"
            $failures++
            continue
        }
        $item = Get-Item -LiteralPath $dest
        $hash = (Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash
        $ok = ($hash -eq $sourceHash -and $item.Length -eq $sourceItem.Length)
        Write-Host ("[{0}] {1} {2} B {3}" -f ($(if ($ok) { 'ok' } else { 'mismatch' })), $dest, $item.Length, $hash)
        if (-not $ok) { $failures++ }
        continue
    }

    try {
        Copy-Item -LiteralPath $source -Destination $dest -Force -ErrorAction Stop
        $item = Get-Item -LiteralPath $dest
        $hash = (Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash
        Write-Host ("[copied] {0} {1} B {2}" -f $dest, $item.Length, $hash)
    }
    catch {
        $failures++
        Write-Warning "[locked] 复制失败（通常是 becf.exe/测试进程仍占用旧 DLL）: $dest :: $($_.Exception.Message)"
    }
}

if ($failures -gt 0) {
    throw "stage-pyflow 有 $failures 个目标缺失/不一致/被占用；请关闭占用进程后重跑。"
}

Write-Host '[stage-pyflow] done'
