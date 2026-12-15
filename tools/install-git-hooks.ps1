# install-git-hooks.ps1 — 安装版本化的 git 钩子（权威副本：.githooks/）
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File tools\install-git-hooks.ps1
#   powershell -ExecutionPolicy Bypass -File tools\install-git-hooks.ps1 -NoHooksPath
#
# 行为：
#   1. 把 .githooks\pre-push 复制到 .git\hooks\pre-push（兼容不读 core.hooksPath 的工具）；
#   2. 默认设置 core.hooksPath=.githooks，让 git 直接使用版本化钩子（-NoHooksPath 可跳过）；
#   3. 复制后做哈希校验，并打印当前 core.hooksPath。
#
# 说明：本脚本只改本机 .git 配置与 .git/hooks，不提交、不推送。

[CmdletBinding()]
param(
    [switch]$NoHooksPath
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo

$src = Join-Path $repo '.githooks\pre-push'
$hooksDir = Join-Path $repo '.git\hooks'
$dst = Join-Path $hooksDir 'pre-push'

if (-not (Test-Path -LiteralPath $src)) {
    throw "找不到权威钩子：$src"
}
if (-not (Test-Path -LiteralPath $hooksDir)) {
    throw "找不到 .git\hooks：$hooksDir（是否在仓库根目录运行？）"
}

# 备份旧钩子（若存在且与新版本不同），仅保留一份 .bak，不删除任何东西。
if (Test-Path -LiteralPath $dst) {
    $oldHash = (Get-FileHash -LiteralPath $dst -Algorithm SHA256).Hash
    $newHash = (Get-FileHash -LiteralPath $src -Algorithm SHA256).Hash
    if ($oldHash -ne $newHash) {
        $backup = Join-Path $hooksDir ("pre-push.bak-{0}" -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
        Copy-Item -LiteralPath $dst -Destination $backup -Force
        Write-Host "[hooks] 旧钩子已备份：$backup" -ForegroundColor Yellow
    }
}

Copy-Item -LiteralPath $src -Destination $dst -Force

$srcHash = (Get-FileHash -LiteralPath $src -Algorithm SHA256).Hash
$dstHash = (Get-FileHash -LiteralPath $dst -Algorithm SHA256).Hash
if ($srcHash -ne $dstHash) {
    throw '复制后哈希不一致，安装失败。'
}
Write-Host "[hooks] 已复制：$dst" -ForegroundColor Green

if (-not $NoHooksPath) {
    git config core.hooksPath .githooks
    if ($LASTEXITCODE -ne 0) {
        throw 'git config core.hooksPath 失败。'
    }
    Write-Host "[hooks] 已设置 core.hooksPath=.githooks" -ForegroundColor Green
}

$current = (git config --get core.hooksPath)
if ($LASTEXITCODE -ne 0) { $current = '(未设置)' }
Write-Host "[hooks] 当前 core.hooksPath = $current"
Write-Host "[hooks] 完成。推送公开仓时将自动执行 .githooks/pre-push；internal 远端直接放行。"
