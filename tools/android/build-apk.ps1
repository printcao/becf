<#
.SYNOPSIS
  BECF 3D 坦克大战 Android 最小 APK 打包脚本（arm64-v8a，debug 签名）。

.DESCRIPTION
  流程：（可选）cargo 交叉编译 4 个业务 so -> 汇集 libc++_shared.so ->
  aapt2 compile/link（manifest + res + assets）-> 7z 以 STORE 方式塞 lib/<abi>/*.so ->
  zipalign -P 16（16KB 页对齐，兼容 4KB）-> apksigner 签名/校验 -> 可选 adb 装机。

  所有工具路径集中在下方 $C 常量表；脚本正文只引用常量，不散落硬编码。
  不执行 sdkmanager --licenses，不卸载/升级任何 SDK 组件。
  JDK 仅在本进程临时切换（系统 JAVA_HOME 是 HMCL 的 Minecraft 运行时，不可用）。

.PARAMETER SkipBuild
  跳过 cargo 编译，直接使用 dist_android\so-arm64-v8a 里的 so。

.PARAMETER Install
  打包后用 adb -s <Device> install -r 装机（只允许指定真机）。

.EXAMPLE
  pwsh -File E:\becf\tools\android\build-apk.ps1
  pwsh -File E:\becf\tools\android\build-apk.ps1 -SkipBuild -Install
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$Install,
    # B 阶段先出 4 业务 so 版；默认出 C 阶段 6 so（含 pyflow + libpython3.11）+ python 资产。
    [switch]$BaseOnly,
    [string]$Device = '192.168.124.52:5555'
)

$ErrorActionPreference = 'Stop'

# ============================ 常量表（换机只改这里） ============================
$C = [ordered]@{
    # SDK / NDK
    AndroidHome = 'E:\AndroidSDK'
    BuildTools  = '35.0.1'
    Platform    = 'android-35'          # 优先 android-35 + targetSdk 34（见文档环境基线）
    Ndk         = 'E:\AndroidSDK\ndk\27.0.12077973'
    NdkSysrootAbi = 'aarch64-linux-android'   # NDK sysroot 目录名（区别于 APK 的 arm64-v8a）
    # JDK（临时覆盖 JAVA_HOME，不改系统环境变量）
    Jdk         = 'E:\AndroidSim\tools\jdk-17.0.20.1+1'
    # 工具可执行
    Adb         = 'E:\AndroidSDK\platform-tools\adb.exe'
    SdkManager  = 'E:\AndroidSDK\cmdline-tools\latest\bin\sdkmanager.bat'
    SevenZip    = 'C:\Program Files\7-Zip\7z.exe'
    # 签名（debug.keystore 已存在；不存在才生成）
    Keystore    = Join-Path $env:USERPROFILE '.android\debug.keystore'
    KeyAlias    = 'androiddebugkey'
    StorePass   = 'android'
    KeyPass     = 'android'
    # 包 / 版本 / ABI
    Package     = 'com.becf.tank3d'
    LibName     = 'mainstream'          # android.app.lib_name 始终是入口 so，不是 pyflow
    MinSdk      = 26
    TargetSdk   = 34
    VersionCode = 1
    VersionName = '0.1.0'
    Abi         = 'arm64-v8a'
    # 工程 / 产物
    ProjectRoot = 'E:\becf'
    PlatformDir = 'E:\becf\platform\android'
    CargoTarget = 'E:\becf\target_android_probe'   # 独立 target，避免与 PC 构建抢锁
    SoStage     = 'E:\becf\dist_android\so-arm64-v8a'
    PyflowLibs  = 'E:\becf\dist_android\libs'      # libpyflow.so / libpython3.11.so
    PythonAssets = 'E:\becf\dist_android\python311-assets\python3.11'  # 818 文件，含 lib-dynload
    OutDir      = 'E:\becf\dist_android\apk'
    Intermediate = 'E:\tmp\becf_apk'               # 强制 ASCII，aapt2 不接受中文路径
    ApkName     = 'becf-tank3d-6so-debug.apk'
}
if ($BaseOnly) { $C.ApkName = 'becf-tank3d-4so-debug.apk' }

$btDir   = Join-Path $C.AndroidHome "build-tools\$($C.BuildTools)"
$aapt2   = Join-Path $btDir 'aapt2.exe'
$zipalign = Join-Path $btDir 'zipalign.exe'
$apksigner = Join-Path $btDir 'apksigner.bat'
$androidJar = Join-Path $C.AndroidHome "platforms\$($C.Platform)\android.jar"
$clangBin = Join-Path $C.Ndk 'toolchains\llvm\prebuilt\windows-x86_64\bin'
$cxxShared = Join-Path $C.Ndk "toolchains\llvm\prebuilt\windows-x86_64\sysroot\usr\lib\$($C.NdkSysrootAbi)\libc++_shared.so"

foreach ($p in @($aapt2, $zipalign, $apksigner, $androidJar, $C.Adb, $C.SevenZip, $C.Jdk)) {
    if (-not (Test-Path -LiteralPath $p)) { throw "缺少必需路径：$p" }
}

# ============================ 0. 临时 JDK 环境 ============================
$env:JAVA_HOME = $C.Jdk
$env:PATH = "$(Join-Path $C.Jdk 'bin');$env:PATH"
Write-Host "[env] JAVA_HOME=$env:JAVA_HOME"
& (Join-Path $C.Jdk 'bin\java.exe') -version 2>&1 | ForEach-Object { Write-Host "  $_" }

# ============================ 1. 交叉编译（可选） ============================
if (-not $SkipBuild) {
    Write-Host '[build] cargo build 4 business crates (aarch64-linux-android)'
    $env:CARGO_TARGET_DIR = $C.CargoTarget
    $env:PATH = "$clangBin;$env:PATH"
    $env:CC_aarch64_linux_android = Join-Path $clangBin 'clang.exe'
    $env:CXX_aarch64_linux_android = Join-Path $clangBin 'clang++.exe'
    $env:AR_aarch64_linux_android = Join-Path $clangBin 'llvm-ar.exe'
    Push-Location $C.ProjectRoot
    try {
        cargo build -p mainstream -p secondaryflow -p modelflowpoint -p renderflow `
            --target aarch64-linux-android
        if ($LASTEXITCODE -ne 0) { throw "cargo build 失败 exit=$LASTEXITCODE" }
    }
    finally { Pop-Location }
}

# ============================ 2. 汇集 so ============================
New-Item -ItemType Directory -Force -Path $C.SoStage | Out-Null
# 清掉旧 so，避免 4so/6so 变体互相污染。
Get-ChildItem $C.SoStage -Filter *.so -ErrorAction SilentlyContinue | Remove-Item -Force
$debugOut = Join-Path $C.CargoTarget "aarch64-linux-android\debug"
foreach ($n in 'libmainstream.so','libSecondaryflow.so','libmodelflowpoint.so','librenderflow.so') {
    $src = Join-Path $debugOut $n
    if (-not (Test-Path -LiteralPath $src)) { throw "缺少 $n（先去掉 -SkipBuild 编译）：$src" }
    Copy-Item -LiteralPath $src -Destination (Join-Path $C.SoStage $n) -Force
}
if (Test-Path -LiteralPath $cxxShared) {
    Copy-Item -LiteralPath $cxxShared -Destination (Join-Path $C.SoStage 'libc++_shared.so') -Force
} else {
    Write-Warning "未找到 libc++_shared.so：$cxxShared（renderflow 运行时会缺库）"
}
# C 阶段：pyflow + CPython 3.11（RUNPATH=$ORIGIN，与 libpython3.11.so 同目录）。
if (-not $BaseOnly) {
    foreach ($n in 'libpyflow.so','libpython3.11.so') {
        $src = Join-Path $C.PyflowLibs $n
        if (-not (Test-Path -LiteralPath $src)) { throw "缺少 pyflow 产物：$src" }
        Copy-Item -LiteralPath $src -Destination (Join-Path $C.SoStage $n) -Force
    }
}
Get-ChildItem $C.SoStage -Filter *.so | Sort-Object Name | ForEach-Object {
    Write-Host ("  so {0}  {1:N0} B" -f $_.Name, $_.Length)
}

# ============================ 3. 组装 ASCII 中间目录 ============================
if (Test-Path -LiteralPath $C.Intermediate) { Remove-Item -LiteralPath $C.Intermediate -Recurse -Force }
$stage = $C.Intermediate
New-Item -ItemType Directory -Force -Path "$stage\res","$stage\assets","$stage\lib\$($C.Abi)" | Out-Null
Copy-Item (Join-Path $C.PlatformDir 'AndroidManifest.xml') "$stage\AndroidManifest.xml" -Force
Copy-Item (Join-Path $C.PlatformDir 'res\*') "$stage\res\" -Recurse -Force
Copy-Item (Join-Path $C.PlatformDir 'assets\*') "$stage\assets\" -Recurse -Force
# C 阶段：python3.11 标准库（818 文件，含 lib-dynload），保持目录层级。
if (-not $BaseOnly) {
    if (-not (Test-Path -LiteralPath $C.PythonAssets)) {
        throw "缺少 Python 标准库素材：$($C.PythonAssets)"
    }
    $pyDst = "$stage\assets\python3.11"
    New-Item -ItemType Directory -Force -Path $pyDst | Out-Null
    & robocopy $C.PythonAssets $pyDst /E /NFL /NDL /NJH /NJS /NP | Out-Null
    if ($LASTEXITCODE -ge 8) { throw "robocopy python3.11 失败 code=$LASTEXITCODE" }
    $pyCount = (Get-ChildItem $pyDst -Recurse -File).Count
    Write-Host "[assets] python3.11 文件数=$pyCount"
}
Copy-Item (Join-Path $C.SoStage '*.so') "$stage\lib\$($C.Abi)\" -Force

# 生成资产清单 asset-manifest.txt：ndk0.9 AAssetDir 迭代器只返回文件、不返回子目录，
# 根目录枚举在部分 ROM 为空；android 端按此清单逐文件解压（支持任意层级）。
$assetRoot = Join-Path $stage 'assets'
$manifestPath = Join-Path $assetRoot 'asset-manifest.txt'
$manifestLines = Get-ChildItem -LiteralPath $assetRoot -Recurse -File |
    Where-Object { $_.FullName -ne $manifestPath } |
    ForEach-Object { $_.FullName.Substring($assetRoot.Length + 1).Replace('\', '/') } |
    Sort-Object
[System.IO.File]::WriteAllLines($manifestPath, $manifestLines, (New-Object System.Text.UTF8Encoding($false)))
Write-Host "[assets] manifest entries=$($manifestLines.Count)"

# ============================ 4. aapt2 compile + link ============================
$resZip = Join-Path $stage 'res.zip'
$baseApk = Join-Path $stage 'base.apk'
Write-Host '[aapt2] compile res'
& $aapt2 compile --dir "$stage\res" -o $resZip
if ($LASTEXITCODE -ne 0) { throw 'aapt2 compile 失败' }

Write-Host '[aapt2] link'
# 注意：主编译资源必须作为位置参数 files... 传入；-R 是 overlay 语义，
# 直接用 -R 会报 "resource string/app_name does not override an existing resource"。
& $aapt2 link `
    -o $baseApk `
    -I $androidJar `
    --manifest "$stage\AndroidManifest.xml" `
    -A "$stage\assets" `
    --min-sdk-version $C.MinSdk `
    --target-sdk-version $C.TargetSdk `
    --version-code $C.VersionCode `
    --version-name $C.VersionName `
    $resZip
if ($LASTEXITCODE -ne 0) { throw 'aapt2 link 失败' }

# ============================ 4b. 规范化 ZIP 条目分隔符 ============================
# 坑：Windows 上 aapt2 -A 递归加入的嵌套 assets 会把目录分隔符写成反斜杠
# （实测 assets/config\modules.json），AAssetManager 按正斜杠查找会读不到。
# 这里重写整个 zip，把条目名里的 '\' 统一成 '/'（C 阶段 python3.11 深层目录同样依赖）。
Write-Host '[normalize] zip entry separators -> /'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$normApk = Join-Path $stage 'base.norm.apk'
if (Test-Path -LiteralPath $normApk) { Remove-Item -LiteralPath $normApk -Force }
$srcZip = [System.IO.Compression.ZipFile]::OpenRead($baseApk)
$dstZip = [System.IO.Compression.ZipFile]::Open($normApk, [System.IO.Compression.ZipArchiveMode]::Create)
try {
    foreach ($e in $srcZip.Entries) {
        $safeName = $e.FullName -replace '\\', '/'
        # 保留原始压缩方式：resources.arsc 等原本 STORED 的条目必须继续不压缩
        # （targetSdk30+ 要求 resources.arsc 未压缩且 4 字节对齐，否则安装报 -124）。
        $level = if ($e.CompressedLength -eq $e.Length) {
            [System.IO.Compression.CompressionLevel]::NoCompression
        } else {
            [System.IO.Compression.CompressionLevel]::Optimal
        }
        $ne = $dstZip.CreateEntry($safeName, $level)
        $ne.LastWriteTime = $e.LastWriteTime
        $rs = $e.Open(); $ws = $ne.Open()
        try { $rs.CopyTo($ws) } finally { $ws.Dispose(); $rs.Dispose() }
    }
}
finally { $dstZip.Dispose(); $srcZip.Dispose() }
Move-Item -LiteralPath $normApk -Destination $baseApk -Force

# ============================ 5. 塞入 lib/<abi>（STORE，不压缩） ============================
Write-Host '[7z] add native libs (stored)'
Push-Location $stage
try {
    & $C.SevenZip a -tzip -mx=0 $baseApk "lib/$($C.Abi)/*.so" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw '7z 塞 so 失败' }
}
finally { Pop-Location }

# ============================ 6. zipalign（16KB 页对齐） ============================
$alignedApk = Join-Path $stage 'aligned.apk'
Write-Host '[zipalign] -P 16'
& $zipalign -f -P 16 4 $baseApk $alignedApk
if ($LASTEXITCODE -ne 0) { throw 'zipalign 失败' }

# ============================ 7. 签名（缺 keystore 才生成） ============================
if (-not (Test-Path -LiteralPath $C.Keystore)) {
    Write-Host '[keytool] 生成 debug.keystore'
    $keytool = Join-Path $C.Jdk 'bin\keytool.exe'
    & $keytool -genkeypair -v -keystore $C.Keystore `
        -storepass $C.StorePass -keypass $C.KeyPass -alias $C.KeyAlias `
        -keyalg RSA -keysize 2048 -validity 10000 `
        -dname 'CN=Android Debug,O=Android,C=US'
    if ($LASTEXITCODE -ne 0) { throw 'keytool 生成失败' }
}

New-Item -ItemType Directory -Force -Path $C.OutDir | Out-Null
$signedApk = Join-Path $C.OutDir $C.ApkName
Write-Host '[apksigner] sign'
& $apksigner sign `
    --ks $C.Keystore `
    --ks-key-alias $C.KeyAlias `
    --ks-pass "pass:$($C.StorePass)" `
    --key-pass "pass:$($C.KeyPass)" `
    --out $signedApk $alignedApk
if ($LASTEXITCODE -ne 0) { throw 'apksigner sign 失败' }

Write-Host '[apksigner] verify'
& $apksigner verify --verbose --print-certs $signedApk
if ($LASTEXITCODE -ne 0) { throw 'apksigner verify 失败' }

$fi = Get-Item $signedApk
Write-Host ("[OK] {0}  {1:N0} B" -f $fi.FullName, $fi.Length)

# ============================ 8. 可选装机 ============================
if ($Install) {
    Write-Host "[adb] install -s $Device"
    & $C.Adb -s $Device install -r $signedApk
    if ($LASTEXITCODE -ne 0) { throw 'adb install 失败' }
    Write-Host '[adb] 启动 NativeActivity'
    & $C.Adb -s $Device shell am start -n "$($C.Package)/android.app.NativeActivity"
}
