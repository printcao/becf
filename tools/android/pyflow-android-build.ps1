# pyflow Android arm64 一键构建（debug，可选 -Release）
#
# 用法：
#   pwsh -NoProfile -File E:\becf\tools\android\pyflow-android-build.ps1
#   pwsh -NoProfile -File E:\becf\tools\android\pyflow-android-build.ps1 -Release
#
# 产物：
#   $TargetDir\aarch64-linux-android\<profile>\libpyflow.so
#   并拷贝 libpyflow.so + libpython3.11.so 到 $OutLibs
#
# 说明：
# - pyflow 是独立 workspace，必须用 --manifest-path，不能在仓库根 cargo build -p pyflow。
# - build.rs 运行在 Windows host 上，目标平台由 CARGO_CFG_TARGET_OS 判断（不是 #[cfg]）。
# - 不依赖 E:\becf\.cargo\config.toml（cwd 不在 E:\becf 时也能复现），linker/rustflags 显式注入。

[CmdletBinding()]
param(
    [string]$NdkDir = 'E:\AndroidSDK\ndk\27.0.12077973',
    [string]$PythonRoot = 'E:\becf\third_party\python311-android',
    [string]$TargetDir = 'E:\becf\target_pyflow_android',
    [string]$Manifest = 'E:\becf\crates\pyflow\Cargo.toml',
    [string]$OutLibs = 'E:\becf\dist_android\libs',
    [switch]$Release
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

$ndkBin = Join-Path $NdkDir 'toolchains\llvm\prebuilt\windows-x86_64\bin'
$clang = Join-Path $ndkBin 'clang.exe'
$pythonSo = Join-Path $PythonRoot 'jniLibs\arm64-v8a\libpython3.11.so'
$pythonH = Join-Path $PythonRoot 'include\python3.11\Python.h'

foreach ($p in @($ndkBin, $clang, $Manifest, $pythonSo, $pythonH)) {
    if (-not (Test-Path -LiteralPath $p)) {
        throw "缺少必需路径：$p"
    }
}

$env:CARGO_TARGET_DIR = $TargetDir
$env:PATH = "$ndkBin;$env:PATH"
$env:CC_aarch64_linux_android = $clang
$env:CXX_aarch64_linux_android = (Join-Path $ndkBin 'clang++.exe')
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = $clang
# 与 E:\becf\.cargo\config.toml 对齐：minSdk 26。
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS = '-C link-arg=--target=aarch64-linux-android26'
$env:BECF_PYTHON311_ANDROID = $PythonRoot

$cargoArgs = @('build', '--manifest-path', $Manifest, '--target', 'aarch64-linux-android')
if ($Release) { $cargoArgs += '--release' }

Write-Host "==> cargo $($cargoArgs -join ' ')"
& cargo @cargoArgs
if ($LASTEXITCODE -ne 0) {
    throw "cargo build 失败，exit=$LASTEXITCODE"
}

$profile = if ($Release) { 'release' } else { 'debug' }
$builtSo = Join-Path $TargetDir "aarch64-linux-android\$profile\libpyflow.so"
if (-not (Test-Path -LiteralPath $builtSo)) {
    throw "未找到产物：$builtSo"
}

New-Item -ItemType Directory -Force -Path $OutLibs | Out-Null
Copy-Item -LiteralPath $builtSo -Destination (Join-Path $OutLibs 'libpyflow.so') -Force
Copy-Item -LiteralPath $pythonSo -Destination (Join-Path $OutLibs 'libpython3.11.so') -Force

$readelf = Join-Path $ndkBin 'llvm-readelf.exe'
$nm = Join-Path $ndkBin 'llvm-nm.exe'

Write-Host "`n==> NEEDED (libpyflow.so)"
& $readelf -d (Join-Path $OutLibs 'libpyflow.so') | Select-String 'NEEDED|RUNPATH|RPATH'

Write-Host "`n==> 六件套导出符号 (libpyflow.so)"
& $nm -D --defined-only (Join-Path $OutLibs 'libpyflow.so') |
    Select-String 'pyflow_(version|init|run_source|run_pybe|register_host|shutdown)$'

Write-Host "`n==> 产物"
Get-ChildItem $OutLibs -Filter '*.so' | Select-Object Name, Length, LastWriteTime
