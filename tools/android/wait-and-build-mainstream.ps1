# 等待 becf-engine/becf-gpu 源码静默（并行重构落定）后，交叉编译 libmainstream.so。
# 成功则复制到 dist_android\so-arm64-v8a，并写 build-result.txt；失败也写标记。
# 用法：powershell -File wait-and-build-mainstream.ps1 [-QuietSeconds 45] [-TimeoutSec 280]
param(
  [int]$QuietSeconds = 45,
  [int]$TimeoutSec   = 280
)

$ErrorActionPreference = 'Continue'
$bin = 'E:\AndroidSDK\ndk\27.0.12077973\toolchains\llvm\prebuilt\windows-x86_64\bin'
$env:PATH = "$bin;$env:PATH"
$env:CARGO_TARGET_DIR = 'E:\becf\target_android_probe'
$env:CC_aarch64_linux_android      = "$bin\clang.exe"
$env:CXX_aarch64_linux_android      = "$bin\clang++.exe"
$env:AR_aarch64_linux_android      = "$bin\llvm-ar.exe"

Set-Location E:\becf
$logDir = 'E:\becf\dist_android\probe'
$marker = Join-Path $logDir 'build-result.txt'
$watchDirs = @('crates\becf-engine\src', 'crates\becf-gpu\src')

function Get-Snapshot {
  $h = @{}
  foreach ($d in $watchDirs) {
    Get-ChildItem -Path $d -Recurse -Filter *.rs -File -ErrorAction SilentlyContinue |
      ForEach-Object { $h[$_.FullName] = $_.LastWriteTime.Ticks }
  }
  return $h
}

$deadline = (Get-Date).AddSeconds($TimeoutSec)
$last = Get-Snapshot
$quiet = 0
while ((Get-Date) -lt $deadline) {
  Start-Sleep -Seconds 10
  $cur = Get-Snapshot
  $changed = $false
  if ($cur.Count -ne $last.Count) { $changed = $true }
  else {
    foreach ($k in $cur.Keys) {
      if (-not $last.ContainsKey($k) -or $last[$k] -ne $cur[$k]) { $changed = $true; break }
    }
  }
  if ($changed) { $quiet = 0; $last = $cur } else { $quiet += 10 }
  if ($quiet -ge $QuietSeconds) { break }
}

$stamp = Get-Date -Format 'yyyy-MM-dd HH:mm:ss'
"[$stamp] quiet=${quiet}s, start cargo build" | Tee-Object -FilePath $marker
$log = Join-Path $logDir ("build-mainstream-wait-{0}.log" -f (Get-Date -Format 'HHmmss'))
cargo build -p mainstream --target aarch64-linux-android *> $log
$code = $LASTEXITCODE
"cargo_exit=$code log=$log" | Tee-Object -FilePath $marker -Append

if ($code -eq 0) {
  $src = 'E:\becf\target_android_probe\aarch64-linux-android\debug\libmainstream.so'
  $dst = 'E:\becf\dist_android\so-arm64-v8a\libmainstream.so'
  Copy-Item $src $dst -Force
  $fi = Get-Item $dst
  "COPIED $($fi.FullName) size=$($fi.Length) mtime=$($fi.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss'))" |
    Tee-Object -FilePath $marker -Append
} else {
  Select-String -Path $log -Pattern '^error\[|^error:' | Select-Object -First 15 |
    ForEach-Object { $_.Line } | Tee-Object -FilePath $marker -Append
}
"DONE $(Get-Date -Format 'HH:mm:ss')" | Tee-Object -FilePath $marker -Append
