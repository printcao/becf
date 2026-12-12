param(
    [int]$Samples = 3,
    [int]$Interval = 1,
    [int]$Top = 12,
    [switch]$Log
)

$ErrorActionPreference = 'Stop'
$cores = [Environment]::ProcessorCount
$logDir = Join-Path (Split-Path -Parent $PSScriptRoot) 'logs'
if ($Log -and -not (Test-Path -LiteralPath $logDir)) { New-Item -ItemType Directory -Path $logDir | Out-Null }
$logPath = Join-Path $logDir ('cpu-load-{0}.log' -f (Get-Date -Format 'yyyyMMdd'))

function Out-Line([string]$s) {
    Write-Output $s
    if ($Log) { Add-Content -LiteralPath $logPath -Value $s -Encoding UTF8 }
}

$stamp = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
Out-Line ("=== {0}  cores={1} samples={2}x{3}s ===" -f $stamp, $cores, $Samples, $Interval)

# 整机 CPU
try {
    $vals = (Get-Counter '\Processor(_Total)\% Processor Time' -SampleInterval $Interval -MaxSamples $Samples -ErrorAction Stop).CounterSamples |
        Select-Object -ExpandProperty CookedValue
    $avg = ($vals | Measure-Object -Average).Average
    $min = ($vals | Measure-Object -Minimum).Minimum
    $max = ($vals | Measure-Object -Maximum).Maximum
    Out-Line ("cpu_total_avg={0}%  min={1}%  max={2}%" -f [math]::Round($avg,1), [math]::Round($min,1), [math]::Round($max,1))
} catch {
    Out-Line ("cpu_total_avg=unavailable ({0})" -f $_.Exception.Message)
}

# 按 2 秒内 CPU 增量排前 N
$s1 = @{}
Get-Process | ForEach-Object { $s1[$_.Id] = $_.CPU }
Start-Sleep -Seconds 2
$rows = foreach ($p in Get-Process) {
    $prev = if ($s1.ContainsKey($p.Id)) { $s1[$p.Id] } else { 0 }
    [pscustomobject]@{
        Id      = $p.Id
        Name    = $p.ProcessName
        CPUpct  = [math]::Round((($p.CPU - $prev) / 2 / $cores) * 100, 1)
        CPUTotal= [math]::Round($p.CPU, 1)
    }
}
Out-Line ("--- top {0} by CPU delta ---" -f $Top)
$rows | Sort-Object CPUpct -Descending | Select-Object -First $Top |
    ForEach-Object { Out-Line ("{0,6} {1,-22} cpu={2,5}%  cpu_total={3}s" -f $_.Id, $_.Name, $_.CPUpct, $_.CPUTotal) }

# 内存
$os = Get-CimInstance Win32_OperatingSystem
$freeMB = [math]::Round($os.FreePhysicalMemory / 1KB, 0)
$totalMB = [math]::Round($os.TotalVisibleMemorySize / 1KB, 0)
$commitUsedMB = [math]::Round(($os.TotalVirtualMemorySize - $os.FreeVirtualMemory) / 1KB, 0)
$commitLimitMB = [math]::Round($os.TotalVirtualMemorySize / 1KB, 0)
Out-Line ("mem_free_MB={0}  mem_total_MB={1}  commit_used_MB={2}  commit_limit_MB={3}" -f $freeMB, $totalMB, $commitUsedMB, $commitLimitMB)

Out-Line ("--- top 5 by RAM ---")
Get-Process | Sort-Object WorkingSet64 -Descending | Select-Object -First 5 |
    ForEach-Object { Out-Line ("{0,6} {1,-22} ram={2}MB  private={3}MB" -f $_.Id, $_.ProcessName, [math]::Round($_.WorkingSet64/1MB,0), [math]::Round($_.PrivateMemorySize64/1MB,0)) }

if ($Log) { Out-Line ("log={0}" -f $logPath) }
