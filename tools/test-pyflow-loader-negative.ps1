# pyhost 六符号加载负例：DLL 缺失 / 导出缺失 / 版本不匹配。
# 每个用例独立进程；不回退 runtime\python 或 third_party\python。
param(
    [Parameter(Mandatory = $true)]
    [string]$ExePath,
    [Parameter(Mandatory = $true)]
    [string]$DllPath,
    [Parameter(Mandatory = $true)]
    [string]$EvidenceDir
)

$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force -Path $EvidenceDir | Out-Null
$ExePath = [IO.Path]::GetFullPath($ExePath)
$DllPath = [IO.Path]::GetFullPath($DllPath)

function Invoke-Case {
    param(
        [string]$Name,
        [string]$DllOverride,
        [string[]]$Arguments,
        [int]$ExpectedExit
    )
    $out = Join-Path $EvidenceDir "$Name.stdout.log"
    $err = Join-Path $EvidenceDir "$Name.stderr.log"
    $json = Join-Path $EvidenceDir "$Name.dump.json"
    Remove-Item $out,$err,$json -ErrorAction SilentlyContinue

    $oldEnv = $env:BECF_PYFLOW_DLL
    try {
        if ($DllOverride) { $env:BECF_PYFLOW_DLL = $DllOverride } else { Remove-Item Env:BECF_PYFLOW_DLL -ErrorAction SilentlyContinue }
        $argList = @($Arguments)
        if ($Arguments -contains '--dump-scripts') {
            $idx = [Array]::IndexOf($argList, '--dump-scripts')
            $argList[$idx + 1] = $json
        }
        $p = Start-Process -FilePath $ExePath -ArgumentList $argList -WorkingDirectory (Split-Path $ExePath) `
            -RedirectStandardOutput $out -RedirectStandardError $err -PassThru
        if (-not $p.WaitForExit(20000)) {
            try { $p.Kill($true) } catch {}
            throw "$Name 超时未退出"
        }
        $code = $p.ExitCode
        $stderrText = if (Test-Path $err) { Get-Content $err -Raw } else { '' }
        $stdoutText = if (Test-Path $out) { Get-Content $out -Raw } else { '' }
        Write-Host "=== $Name exit=$code ==="
        Write-Host $stderrText
        if ($code -ne $ExpectedExit) {
            throw "$Name 期望 exit=$ExpectedExit，实际=$code"
        }
        return [pscustomobject]@{ Name=$Name; Exit=$code; Stdout=$stdoutText; Stderr=$stderrText; Json=$json }
    } finally {
        if ($oldEnv) { $env:BECF_PYFLOW_DLL = $oldEnv } else { Remove-Item Env:BECF_PYFLOW_DLL -ErrorAction SilentlyContinue }
    }
}

# 1) DLL 路径不存在：Unsupported，不崩、不回退。
$missing = Join-Path $EvidenceDir '__missing_pyflow__.dll'
Remove-Item $missing -ErrorAction SilentlyContinue
$r1 = Invoke-Case -Name 'missing-dll' -DllOverride $missing -Arguments @('--dump-scripts', (Join-Path $EvidenceDir 'missing.json')) -ExpectedExit 0
if ($r1.Stderr -notmatch '\[Unsupported\].*pyflow\.dll 加载失败' -or $r1.Stderr -notmatch '期望 ABI=1\.0\.0 abi3\.11-becf1') {
    throw 'missing-dll 未输出期望 Unsupported/ABI 文本'
}
if (-not (Test-Path $r1.Json)) { throw 'missing-dll 未生成 dump JSON' }
$j1 = Get-Content $r1.Json -Raw | ConvertFrom-Json
if ($j1.compile[0].status -ne 'py-off') { throw "missing-dll dump status 非 py-off: $($j1.compile[0].status)" }

# 2) 模块能加载但六个 pyflow_* 导出缺失：Unsupported。
$r2 = Invoke-Case -Name 'missing-symbols' -DllOverride 'C:\Windows\System32\kernel32.dll' -Arguments @('--dump-scripts', (Join-Path $EvidenceDir 'symbols.json')) -ExpectedExit 0
if ($r2.Stderr -notmatch '\[Unsupported\].*缺少导出' -or $r2.Stderr -notmatch 'pyflow_version') {
    throw 'missing-symbols 未输出缺失符号 Unsupported'
}
if (-not (Test-Path $r2.Json)) { throw 'missing-symbols 未生成 dump JSON' }
$j2 = Get-Content $r2.Json -Raw | ConvertFrom-Json
if ($j2.compile[0].status -ne 'py-off') { throw "missing-symbols dump status 非 py-off" }

# 3) 版本串不匹配：启动致命错误，非 0 退出。
$bad = Join-Path $EvidenceDir 'pyflow-bad-version.dll'
Copy-Item -Force $DllPath $bad
$bytes = [IO.File]::ReadAllBytes($bad)
$old = [Text.Encoding]::ASCII.GetBytes('1.0.0 abi3.11-becf1')
$new = [Text.Encoding]::ASCII.GetBytes('9.9.9 abi3.11-becf1')
$found = -1
for ($i = 0; $i -le $bytes.Length - $old.Length; $i++) {
    $match = $true
    for ($j = 0; $j -lt $old.Length; $j++) { if ($bytes[$i + $j] -ne $old[$j]) { $match = $false; break } }
    if ($match) { $found = $i; break }
}
if ($found -lt 0) { throw '未在 DLL 中找到版本串，无法构造负例' }
for ($j = 0; $j -lt $new.Length; $j++) { $bytes[$found + $j] = $new[$j] }
[IO.File]::WriteAllBytes($bad, $bytes)
$r3 = Invoke-Case -Name 'version-mismatch' -DllOverride $bad -Arguments @('--dump-scripts', (Join-Path $EvidenceDir 'version.json')) -ExpectedExit 1
if ($r3.Stderr -notmatch '\[py\] fatal: pyflow version mismatch actual=9\.9\.9 abi3\.11-becf1 expect=1\.0\.0 abi3\.11-becf1') {
    throw 'version-mismatch 致命文本不匹配'
}
if (Test-Path $r3.Json) { throw '版本不匹配时不应进入 dump' }

Write-Host 'PYFLOW_LOADER_NEGATIVE_TESTS_OK'
