#requires -Version 7
<#
  一键：force-stop -> install -r -> 清 logcat -> am start -> 等待 -> 抓 logcat/ps/截图/run-as
  用法（pwsh 7）：
    pwsh -File E:\becf\tools\android\run-and-capture.ps1
    pwsh -File ... -Device 192.168.124.52:5555 -WaitSec 12
  说明：vivo 等 ROM 若息屏/锁屏或未开“USB安装”，install 会报
  INSTALL_FAILED_ABORTED: User rejected permissions，需先在手机上解锁并点“继续安装”。
#>
[CmdletBinding()]
param(
    [string]$Device   = '192.168.124.52:5555',
    [string]$Apk      = 'E:\becf\dist_android\apk\becf-tank3d-run1.apk',
    [string]$Package  = 'com.becf.tank3d',
    [string]$Activity = 'android.app.NativeActivity',
    [int]$WaitSec     = 12,
    [string]$OutDir   = 'E:\becf\dist_android\evidence'
)

$ErrorActionPreference = 'Continue'
$adb = 'E:\AndroidSDK\platform-tools\adb.exe'
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$stamp = Get-Date -Format 'HHmmss'
$transcript = Join-Path $OutDir "run-$stamp-transcript.txt"
Start-Transcript -Path $transcript -Force | Out-Null

function Invoke-Adb {
    param([string[]]$ArgList, [string]$Tag)
    Write-Host "`n===== $Tag ====="
    Write-Host "adb -s $Device $($ArgList -join ' ')"
    $out = & $adb -s $Device @ArgList 2>&1
    $code = $LASTEXITCODE
    $out | ForEach-Object { Write-Host $_ }
    Write-Host "[exit=$code]"
    return [pscustomobject]@{ Code = $code; Out = ($out -join "`n") }
}

try {
    if (-not (Test-Path $Apk)) { throw "APK not found: $Apk" }

    # 0) 设备在线
    $dev = Invoke-Adb @('get-state') 'device state'
    if ($dev.Out -notmatch 'device') { throw "device $Device not online" }

    # 1) 唤醒（尽力，不保证解锁）
    & $adb -s $Device shell input keyevent KEYCODE_WAKEUP 2>&1 | Out-Null

    # 2) force-stop
    Invoke-Adb @('shell','am','force-stop',$Package) 'force-stop' | Out-Null

    # 3) install（若手机弹确认框，需人工点“继续安装”；本命令会等待）
    $inst = Invoke-Adb @('install','-r','-t',$Apk) 'install -r -t'
    if ($inst.Code -ne 0) {
        Write-Warning "INSTALL FAILED exit=$($inst.Code)。若为 User rejected permissions：请在手机解锁并允许安装，或开启开发者选项-USB安装，然后重跑本脚本。"
        # 仍尝试抓一份当前 logcat，便于判断
    }

    # 4) 清日志并启动
    Invoke-Adb @('logcat','-c') 'logcat -c' | Out-Null
    $start = Invoke-Adb @('shell','am','start','-n',"$Package/$Activity") 'am start'

    # 5) 等待首帧/解压/Python 冒烟
    Write-Host "`nwaiting $WaitSec s ..."
    Start-Sleep -Seconds $WaitSec

    # 6) 进程存活
    $ps = Invoke-Adb @('shell','ps','-A') 'ps -A (becf)'
    $ps.Out -split "`n" | Where-Object { $_ -match 'becf' } | ForEach-Object { Write-Host "PROC: $_" }

    # 7) logcat：全量 + 过滤关键行
    $fullLog = Join-Path $OutDir "run-$stamp-logcat-full.txt"
    $filtLog = Join-Path $OutDir "run-$stamp-logcat-key.txt"
    & $adb -s $Device logcat -d -v time > $fullLog 2>&1
    "=== key lines (AndroidRuntime|DEBUG|becf|libc|EGL|aaudio|dlopen|UnsatisfiedLink|FATAL|python) ===" |
        Out-File $filtLog -Encoding utf8
    Select-String -Path $fullLog -Pattern 'AndroidRuntime|DEBUG|becf|libc|EGL|aaudio|AAudio|oboe|dlopen|UnsatisfiedLink|FATAL|python|Py_' |
        Select-Object -Last 80 | ForEach-Object { $_.Line } |
        Tee-Object -FilePath $filtLog -Append

    # 8) 截图（shell 侧落盘再 pull，避免 PowerShell 重定向损坏二进制）
    $devPng = '/sdcard/_becf_run.png'
    $localPng = Join-Path $OutDir "run-$stamp.png"
    & $adb -s $Device shell screencap -p $devPng 2>&1 | Out-Null
    Start-Sleep -Milliseconds 500
    & $adb -s $Device pull $devPng $localPng 2>&1 | Out-Null
    if (Test-Path $localPng) { Write-Host "screenshot: $localPng ($((Get-Item $localPng).Length) B)" }

    # 9) 应用私有目录：解压结果 + Python 冒烟
    $files = Invoke-Adb @('shell','run-as',$Package,'ls','-R','files') 'run-as files'
    $smoke = Invoke-Adb @('shell','run-as',$Package,'cat','files/python_smoke.txt') 'python_smoke.txt'

    # 10) 汇总退出码
    Write-Host "`n===== SUMMARY ====="
    Write-Host "install_exit=$($inst.Code)"
    Write-Host "am_start_exit=$($start.Code)"
    Write-Host "logcat_full=$fullLog"
    Write-Host "logcat_key=$filtLog"
    Write-Host "screenshot=$localPng"
    Write-Host "transcript=$transcript"
}
finally {
    Stop-Transcript | Out-Null
}
