# 启动 becf：不带参数进编辑器，--play 直接进游戏
# 用法：powershell -ExecutionPolicy Bypass -File tools\run.ps1 -Play
param([switch]$Play)

$root = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $root 'dist\becf.exe'
if (-not (Test-Path $exe)) { throw '先跑 tools\build.ps1 生成 dist' }

$argv = @()
if ($Play) { $argv += '--play' }
Push-Location (Join-Path $root 'dist')
try {
    & $exe @argv
} finally {
    Pop-Location
}
