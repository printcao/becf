param(
    [string]$Root = '',
    [int]$StaleDays = 3,
    [switch]$Apply,
    [switch]$IncludeIncremental
)

$ErrorActionPreference = 'Stop'
if (-not $Root) { $Root = Split-Path -Parent $PSScriptRoot }
$cutoff = (Get-Date).AddDays(-$StaleDays)
$logDir = Join-Path $Root 'logs'
if (-not (Test-Path -LiteralPath $logDir)) { New-Item -ItemType Directory -Path $logDir | Out-Null }
$logPath = Join-Path $logDir ('cleanup-{0}.log' -f (Get-Date -Format 'yyyyMMdd-HHmmss'))

$lines = New-Object System.Collections.Generic.List[string]
function Get-FreeBytes {
    $drive = (Get-Item -LiteralPath $Root).PSDrive.Name
    (New-Object -TypeName System.IO.DriveInfo -ArgumentList $drive).AvailableFreeSpace
}
function Add-Line([string]$s) {
    $lines.Add($s)
    Write-Output $s
}

Add-Line ("cleanup root={0} staleDays={1} apply={2} includeIncremental={3}" -f $Root, $StaleDays, [bool]$Apply, [bool]$IncludeIncremental)
$before = Get-FreeBytes
Add-Line ("free-before={0:N2} GiB" -f ($before / 1GB))

$blocked = Get-Process -Name cargo, rustc, rustdoc -ErrorAction SilentlyContinue
if ($blocked) {
    Add-Line ("ABORT: build process running: " + (($blocked | ForEach-Object { $_.ProcessName + '#' + $_.Id }) -join ', '))
    $lines | Set-Content -LiteralPath $logPath -Encoding UTF8
    exit 2
}

$candidates = New-Object System.Collections.Generic.List[object]
function Add-Candidate([string]$kind, [string]$path, [long]$bytes) {
    $candidates.Add([PSCustomObject]@{ Kind=$kind; Path=$path; Bytes=$bytes })
}

# 1) Top-level disposable cargo target_* trees only. Never target/.
foreach ($d in Get-ChildItem -LiteralPath $Root -Directory -Force -ErrorAction SilentlyContinue) {
    if ($d.Name -match '^target_' -and $d.LastWriteTime -lt $cutoff) {
        $sum = (Get-ChildItem -LiteralPath $d.FullName -Recurse -File -Force -ErrorAction SilentlyContinue |
            Measure-Object -Property Length -Sum).Sum
        Add-Candidate 'target_*' $d.FullName ([long]$sum)
    }
}

# 2) Top-level project scratch dir.
$scratch = Join-Path $Root '_tmp'
if (Test-Path -LiteralPath $scratch) {
    $item = Get-Item -LiteralPath $scratch
    if ($item.LastWriteTime -lt $cutoff) {
        $sum = (Get-ChildItem -LiteralPath $scratch -Recurse -File -Force -ErrorAction SilentlyContinue |
            Measure-Object -Property Length -Sum).Sum
        Add-Candidate '_tmp' $scratch ([long]$sum)
    }
}

# 3) Test-generated subdirectories under target\tmp; keep the parent.
$targetTmp = Join-Path $Root 'target\tmp'
if (Test-Path -LiteralPath $targetTmp) {
    foreach ($d in Get-ChildItem -LiteralPath $targetTmp -Directory -Force -ErrorAction SilentlyContinue) {
        if ($d.Name -match '^(hub_test_|gate-test|ab-scan$|panicprobe$|strip-after-demo$)' -and $d.LastWriteTime -lt $cutoff) {
            $sum = (Get-ChildItem -LiteralPath $d.FullName -Recurse -File -Force -ErrorAction SilentlyContinue |
                Measure-Object -Property Length -Sum).Sum
            Add-Candidate 'target\tmp\test' $d.FullName ([long]$sum)
        }
    }
}

# 4) Python bytecode caches in project-owned tool/game directories.
foreach ($r in @('tools','crates','games')) {
    $p = Join-Path $Root $r
    if (Test-Path -LiteralPath $p) {
        foreach ($d in Get-ChildItem -LiteralPath $p -Recurse -Directory -Force -ErrorAction SilentlyContinue |
                 Where-Object { $_.Name -eq '__pycache__' -and $_.LastWriteTime -lt $cutoff }) {
            $sum = (Get-ChildItem -LiteralPath $d.FullName -Recurse -File -Force -ErrorAction SilentlyContinue |
                Measure-Object -Property Length -Sum).Sum
            Add-Candidate '__pycache__' $d.FullName ([long]$sum)
        }
    }
}

# 5) Editor/OS temp files in project-owned, non-source-heavy directories.
foreach ($r in @('tools','crates','docs','projects','user','config')) {
    $p = Join-Path $Root $r
    if (Test-Path -LiteralPath $p) {
        foreach ($f in Get-ChildItem -LiteralPath $p -Recurse -File -Force -ErrorAction SilentlyContinue |
                 Where-Object { $_.LastWriteTime -lt $cutoff -and $_.Name -match '(\.tmp$|\.swp$|\.orig$|\.rej$|~$|^Thumbs\.db$|^\.DS_Store$)' }) {
            Add-Candidate 'temp-file' $f.FullName ([long]$f.Length)
        }
    }
}

# 6) Optional debug incremental cache. Never release/deps or pyflow.
if ($IncludeIncremental) {
    $inc = Join-Path $Root 'target\debug\incremental'
    if (Test-Path -LiteralPath $inc) {
        $item = Get-Item -LiteralPath $inc
        if ($item.LastWriteTime -lt $cutoff) {
            $sum = (Get-ChildItem -LiteralPath $inc -Recurse -File -Force -ErrorAction SilentlyContinue |
                Measure-Object -Property Length -Sum).Sum
            Add-Candidate 'target\debug\incremental' $inc ([long]$sum)
        }
    }
}

if (-not $candidates.Count) {
    Add-Line 'no junk candidates'
    $after = Get-FreeBytes
    Add-Line ("free-after={0:N2} GiB" -f ($after / 1GB))
    Add-Line 'result=OK deleted=0'
    $lines | Set-Content -LiteralPath $logPath -Encoding UTF8
    exit 0
}

foreach ($c in $candidates) {
    Add-Line ("{0,-28} {1,10:N2} MiB  {2}" -f $c.Kind, ($c.Bytes / 1MB), $c.Path)
}

if (-not $Apply) {
    Add-Line 'DRY-RUN: nothing deleted; pass -Apply to delete'
    $lines | Set-Content -LiteralPath $logPath -Encoding UTF8
    exit 0
}

$failed = 0
foreach ($c in $candidates) {
    try {
        Remove-Item -LiteralPath $c.Path -Recurse -Force -ErrorAction Stop
        Add-Line ("DELETED {0}" -f $c.Path)
    } catch {
        $failed++
        Add-Line ("FAILED {0}: {1}" -f $c.Path, $_.Exception.Message)
    }
}

$after = Get-FreeBytes
Add-Line ("free-after={0:N2} GiB" -f ($after / 1GB))
Add-Line ("result={0} failed={1}" -f ($(if ($failed) { 'PARTIAL' } else { 'OK' })), $failed)
$lines | Set-Content -LiteralPath $logPath -Encoding UTF8
exit $(if ($failed) { 1 } else { 0 })
