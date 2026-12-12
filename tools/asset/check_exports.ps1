# check_exports.ps1
# 不依赖 dumpbin/link，直接解析 PE 导出表，列出匹配前缀（默认 mfp_）的导出函数。
# 用法: powershell -File check_exports.ps1 <dll路径> [-Prefix mfp_]
param(
    [Parameter(Mandatory = $true)][string]$Path,
    [string]$Prefix = "mfp_"
)

$bytes = [System.IO.File]::ReadAllBytes($Path)
function U16($o) { [BitConverter]::ToUInt16($bytes, $o) }
function U32($o) { [BitConverter]::ToUInt32($bytes, $o) }

$pe = U32 0x3C
if ($bytes[$pe] -ne 0x50 -or $bytes[$pe + 1] -ne 0x45) { throw "不是 PE 文件" }
$coff = $pe + 4
$numSec = U16 ($coff + 2)
$sizeOpt = U16 ($coff + 16)
$opt = $coff + 20
$magic = U16 $opt
$ddOff = if ($magic -eq 0x20b) { $opt + 112 } else { $opt + 96 }
$exportRva = U32 $ddOff
$exportSize = U32 ($ddOff + 4)

$secStart = $opt + $sizeOpt
$sections = @()
for ($i = 0; $i -lt $numSec; $i++) {
    $s = $secStart + $i * 40
    $sections += [pscustomobject]@{
        VAddr = U32 ($s + 12)
        VSize = U32 ($s + 8)
        RawPtr = U32 ($s + 20)
        RawSize = U32 ($s + 16)
    }
}
function RvaToOff($rva) {
    foreach ($s in $sections) {
        if ($rva -ge $s.VAddr -and $rva -lt ($s.VAddr + [Math]::Max($s.VSize, $s.RawSize))) {
            return [int]($s.RawPtr + ($rva - $s.VAddr))
        }
    }
    return -1
}
function ReadCStr($off) {
    $end = $off
    while ($bytes[$end] -ne 0) { $end++ }
    return [System.Text.Encoding]::ASCII.GetString($bytes, $off, $end - $off)
}

if ($exportRva -eq 0) { Write-Host "（无导出表）"; exit 2 }
$expOff = RvaToOff $exportRva
$numNames = U32 ($expOff + 24)
$namesRva = U32 ($expOff + 32)
$namesOff = RvaToOff $namesRva

$found = @()
for ($i = 0; $i -lt $numNames; $i++) {
    $nameRva = U32 ($namesOff + $i * 4)
    $name = ReadCStr (RvaToOff $nameRva)
    if ($name.StartsWith($Prefix)) { $found += $name }
}

Write-Host "文件: $Path"
Write-Host "导出函数总数(按名): $numNames；前缀 '$Prefix' 匹配: $($found.Count)"
$found | Sort-Object | ForEach-Object { Write-Host "  $_" }
if ($found.Count -eq 0) { exit 1 }
