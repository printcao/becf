# becf 源码构建环境检查与一键构建
# 用法：powershell -ExecutionPolicy Bypass -File tools\bootstrap.ps1
#       powershell -ExecutionPolicy Bypass -File tools\bootstrap.ps1 -Release
param(
    [switch]$Release
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

function Fail([string]$Message) {
    Write-Host ''
    Write-Host ('[bootstrap] ' + $Message) -ForegroundColor Red
    exit 1
}

if ($env:OS -ne 'Windows_NT') {
    Fail 'becf 编辑器当前只支持 Windows 10/11 x64。'
}

Write-Host '[1/4] 检查 Rust 工具链' -ForegroundColor Cyan
if (-not (Get-Command rustup -ErrorAction SilentlyContinue)) {
    Fail '未找到 rustup。请先安装：winget install --id Rustlang.Rustup -e，然后重开终端。'
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Fail '未找到 cargo。请确认 rustup 安装完整，并重开终端。'
}

Write-Host '[2/4] 准备 Rust 1.88.0（rust-toolchain.toml 指定）' -ForegroundColor Cyan
& rustup toolchain install 1.88.0 --profile minimal --component rustfmt --component clippy
if ($LASTEXITCODE -ne 0) {
    Fail 'Rust 1.88.0 安装失败。检查网络或执行 rustup self update 后重试。'
}

Write-Host '[3/4] 检查 MSVC 链接器' -ForegroundColor Cyan
$useVsEnv = $false
$vcvars = ''
if (Get-Command link.exe -ErrorAction SilentlyContinue) {
    Write-Host '  link.exe 已就绪。' -ForegroundColor Green
} else {
    $programFilesX86 = [Environment]::GetFolderPath('ProgramFilesX86')
    $vswhere = Join-Path $programFilesX86 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vsPath = ''
    if (Test-Path $vswhere) {
        $vsPath = (& $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Select-Object -First 1)
    }
    if ($vsPath) {
        $candidate = Join-Path $vsPath 'VC\Auxiliary\Build\vcvars64.bat'
        if (Test-Path $candidate) {
            $vcvars = $candidate
            $useVsEnv = $true
        }
    }
    if (-not $useVsEnv) {
        Fail '未找到 link.exe。请安装 Visual Studio Build Tools 的“使用 C++ 的桌面开发”工作负载：winget install --id Microsoft.VisualStudio.2022.BuildTools -e --override "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"'
    }
    Write-Host '  未在当前 PATH 找到 link.exe，已定位 VS 环境，构建时自动加载。' -ForegroundColor Yellow
}

Write-Host '[4/4] 编译 becf / mainstream / Secondaryflow' -ForegroundColor Cyan
if ($Release) {
    $cargoArgs = @('build', '--release', '-p', 'becf', '-p', 'mainstream', '-p', 'secondaryflow')
    $profile = 'release'
} else {
    $cargoArgs = @('build', '-p', 'becf', '-p', 'mainstream', '-p', 'secondaryflow')
    $profile = 'debug'
}

if ($useVsEnv) {
    $cmdLine = 'call "' + $vcvars + '" >nul && cargo ' + ($cargoArgs -join ' ')
    & cmd.exe /d /s /c $cmdLine
} else {
    & cargo @cargoArgs
}
if ($LASTEXITCODE -ne 0) {
    Fail ('构建失败（退出码 ' + $LASTEXITCODE + '）。请查看上方 cargo 输出。')
}

$exe = Join-Path $root ('target\' + $profile + '\becf.exe')
Write-Host ''
Write-Host ('[bootstrap] 构建完成：' + $exe) -ForegroundColor Green
Write-Host '[bootstrap] 启动编辑器：cargo run -p becf' -ForegroundColor Green
