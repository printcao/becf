# 安卓交叉编译探针（2026-12-15）
# 只做一件事：对 5 个 crate 各跑一次 debug 交叉编译，记录成败/首错/readelf NEEDED。
# 不改任何源码、不删/合 so、不做引擎壳。失败原样记录，由用户决定下一步。
#
# 用法：
#   pwsh -NoProfile -File E:\becf\tools\android\probe-crates.ps1
# 产物：
#   E:\becf\dist_android\probe\logs\<crate>.log
#   E:\becf\dist_android\probe\readelf\<crate>.txt
#   E:\becf\dist_android\probe\summary.json

param(
    [string]$Ndk = 'E:\AndroidSDK\ndk\27.0.12077973',
    [string]$TargetDir = 'E:\becf\target_android_probe',
    [string]$OutDir = 'E:\becf\dist_android\probe',
    [string[]]$Crates = @('mainstream', 'pyflow', 'secondaryflow', 'modelflowpoint', 'renderflow')
)

$ErrorActionPreference = 'Continue'
$bin = Join-Path $Ndk 'toolchains\llvm\prebuilt\windows-x86_64\bin'
$readelf = Join-Path $bin 'llvm-readelf.exe'

New-Item -ItemType Directory -Force -Path (Join-Path $OutDir 'logs') | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $OutDir 'readelf') | Out-Null

# 独立 target 目录，避免与 Windows 构建抢 E:\becf\target 的 cargo 锁。
$env:CARGO_TARGET_DIR = $TargetDir
$env:PATH = "$bin;$env:PATH"
# cc crate（renderflow 等 C/C++ 构建脚本）用的工具链。
$env:CC_aarch64_linux_android = Join-Path $bin 'clang.exe'
$env:CXX_aarch64_linux_android = Join-Path $bin 'clang++.exe'
$env:AR_aarch64_linux_android = Join-Path $bin 'llvm-ar.exe'

Set-Location 'E:\becf'

$results = @()
foreach ($crate in $Crates) {
    $logPath = Join-Path $OutDir "logs\$crate.log"
    Write-Host "=== [$crate] cargo build --target aarch64-linux-android (debug) ==="
    $start = Get-Date

    # 记录构建前已存在的 so，便于只对本次新产物 readelf。
    $soDir = Join-Path $TargetDir 'aarch64-linux-android\debug'
    $before = @{}
    if (Test-Path $soDir) {
        Get-ChildItem $soDir -Filter '*.so' -ErrorAction SilentlyContinue | ForEach-Object {
            $before[$_.FullName] = $_.LastWriteTimeUtc
        }
    }

    & cargo build --target aarch64-linux-android -p $crate 2>&1 *> $logPath
    $code = $LASTEXITCODE
    $elapsed = (Get-Date) - $start

    # 提取第一个 error 块（error[E....] 或 error:），含其后 15 行。
    $lines = Get-Content -LiteralPath $logPath -ErrorAction SilentlyContinue
    $firstErr = $null
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match '^error(\[E\d+\])?:' -or $lines[$i] -match '^error:') {
            $end = [Math]::Min($i + 15, $lines.Count - 1)
            $firstErr = ($lines[$i..$end] -join "`n")
            break
        }
    }
    if (-not $firstErr -and $code -ne 0) {
        # 链接错误等可能不带 error: 前缀；取最后 20 行。
        $tail = [Math]::Max(0, $lines.Count - 20)
        $firstErr = ($lines[$tail..($lines.Count - 1)] -join "`n")
    }

    # 本次新生成/更新的 so -> readelf -d
    $soReports = @()
    if (Test-Path $soDir) {
        Get-ChildItem $soDir -Filter '*.so' -ErrorAction SilentlyContinue |
            Where-Object { -not $before.ContainsKey($_.FullName) -or $_.LastWriteTimeUtc -gt $before[$_.FullName] } |
            ForEach-Object {
                $soPath = $_.FullName
                $rePath = Join-Path $OutDir "readelf\$crate-$($_.Name).txt"
                & $readelf -d $soPath 2>&1 | Out-File -LiteralPath $rePath -Encoding utf8
                $needed = @()
                if (Test-Path $rePath) {
                    $needed = Select-String -Path $rePath -Pattern 'NEEDED' |
                        ForEach-Object { ($_.Line -replace '.*\[(.*)\].*', '$1').Trim() }
                }
                $soReports += [pscustomobject]@{
                    file = $_.Name
                    bytes = $_.Length
                    needed = $needed
                    readelf = $rePath
                }
            }
    }

    $results += [pscustomobject]@{
        crate = $crate
        exit_code = $code
        elapsed_s = [Math]::Round($elapsed.TotalSeconds, 1)
        log = $logPath
        first_error = $firstErr
        sos = $soReports
    }
    Write-Host "[$crate] exit=$code elapsed=$([Math]::Round($elapsed.TotalSeconds,1))s so=$($soReports.Count)"
}

$results | ConvertTo-Json -Depth 6 | Out-File -LiteralPath (Join-Path $OutDir 'summary.json') -Encoding utf8
Write-Host "`n=== summary ==="
$results | ForEach-Object {
    $first = if ($_.first_error) { ($_.first_error -split "`n")[0] } else { '' }
    "{0,-18} exit={1,-3} {2,7}s  {3}" -f $_.crate, $_.exit_code, $_.elapsed_s, $first
}
