# becf 三产物打包：编译 → 复制到 dist\
# 用法：powershell -ExecutionPolicy Bypass -File tools\build.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

Write-Host '[1/3] cargo build --release' -ForegroundColor Cyan
cargo build --release -p becf -p mainstream -p secondaryflow
if ($LASTEXITCODE -ne 0) { throw "构建失败 ($LASTEXITCODE)" }

$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force -Path $dist | Out-Null

Write-Host '[2/3] 复制产物到 dist' -ForegroundColor Cyan
$files = @(
    'target\release\becf.exe',
    'target\release\mainstream.dll',
    'target\release\Secondaryflow.dll'
)
foreach ($f in $files) {
    if (-not (Test-Path $f)) { throw "缺少产物 $f" }
    Copy-Item $f $dist -Force
}

Write-Host '[3/3] 产物清单' -ForegroundColor Cyan
Get-ChildItem $dist -File | Select-Object Name, @{n='KB';e={[math]::Round($_.Length/1KB,1)}}, LastWriteTime | Format-Table -AutoSize
