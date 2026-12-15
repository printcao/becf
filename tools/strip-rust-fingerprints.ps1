# G14（2026-12-09，用户拍板“③ 分开判定”）：正式包指纹扫描 + 可选段剥离。
#
# 两类判据（分类规则显式写死，报告里重复）：
#
#   判据 A（必须 0；>0 则退出码 1，pack-sample 据此 FAIL）：
#     1) PE COFF 符号表条目（PointerToSymbolTable/NumberOfSymbols，strip=symbols 后应为 0）；
#     2) 残留段 .debug* / .comment* / .note* / .llvmbc / .llvmcmd；
#     3) mangled 名 _ZN...17h...E；
#     4) std 运行时符号 __rust_alloc / rust_eh_personality / rust_begin_unwind / core::panicking；
#     5) 项目自身源码路径：任何 .rs 命中，只要【不】属于下面 B 的 rustc/registry 两类，
#        包括构建机绝对路径、crates\... 相对路径、裸文件名 main.rs/dynworld.rs、
#        becf-engine/src/*.rs 等。
#
#   判据 B（不要求 0；只计数 + 去重清单 + 告警，不 FAIL、不中断打包）：
#     1) /rustc/<hash>/library/**/*.rs（std/alloc panic 位置串）；
#     2) .cargo\registry\src\... 第三方 crate 源码绝对/相对路径（含 remap 后的 index.crates.io）；
#     3) RUST_BACKTRACE、panicked at、library/std、rustc/cargo 字样，以及 mlua 的
#        catch_rust_panics / rust_panic 选项名（rust_panic 是 catch_rust_panics 的子串）。
#
#   关键：一条 .rs 路径要么 A 要么 B，不允许两边都算。
#   规则（2026-12-13 收紧，修 pyflow.dll 假阳性，不按文件白名单）：
#     1) 规范化斜杠后含 \rustc\ / .cargo\registry\ / <crate>-<semver>\src\ → B（std/第三方）；
#     2) 命中串里出现本项目可归属标识（crates\ / projects\ / becf* / mainstream /
#        secondaryflow / modelflowpoint / renderflow 之一，按路径分量前缀匹配）→ A；
#     3) 其余（无任何可归属信息，如孤立的 src\lib.rs、class.rs）→ B[unattributed-rs]：
#        仍计数、仍写清单、仍然告警，但不 FAIL —— 这类串不泄漏本项目任何源码信息。
#     A 的门槛是“能指认到本项目”，而不是“不是 rustc/registry 就一律 A”。
#
# 段剥离事实（实测，不是失败）：MSVC release + strip=symbols + debug=0 链接后，
#   段表通常只有 .text/.rdata/.data/.pdata/.reloc，本就没有 .debug*/.comment/.note/.llvmbc，
#   因此“二次剥离”无可删段，剥离前后字节数与 A/B 命中数不变。脚本仍保留 llvm-objcopy
#   物理删除能力（若本机装了 llvm-tools-preview）；没有 objcopy 且出现残留段时才报错。
#
# 用法：
#   pwsh -File tools\strip-rust-fingerprints.ps1 -Input <文件或目录> [-Scan] [-ReportJson <x.json>]
#   目录模式额外检查禁止扩展名 *.pdb/*.ll/*.bc/*.rmeta/*.rlib/*.d（硬门禁）。
#
# 诚实限制：本脚本只做段表/字符串层面的判定；行为特征、导入表、PE 结构等仍可能被指纹识别，
# 不宣称“完全不可识别/无法被检测”。

param(
    [Parameter(Mandatory = $true)]
    [string]$InputPath,

    # 只扫描不剥离（基线证据）。
    [switch]$Scan,

    # JSON 报告；同时在同目录写 <名>.B-hits.txt（B 类去重清单）。
    [string]$ReportJson,

    [switch]$NoRecurse,
    [switch]$SkipForbiddenFiles
)

$ErrorActionPreference = 'Stop'
if ($PSVersionTable.PSVersion.Major -lt 7) {
    Write-Host '[FAIL] 需要 pwsh 7。' -ForegroundColor Red
    exit 2
}

# A 类字面量（必须 0）：panic/分配器运行时符号（用户 2026-12-09 晚在 pack_gate 口径中明确归 A）。
$ALiteralTokens = @(
    '__rust_alloc',
    'rust_eh_personality',
    'rust_begin_unwind',
    'core::panicking'
)

# B 类：std/第三方 panic 位置与选项相关字面量（仅计数，不阻断）。
$BLiteralTokens = @(
    'rustc',
    'rust_panic',
    'catch_rust_panics',
    'library/std',
    'RUST_BACKTRACE',
    'panicked at',
    'cargo'
)

# A 类：mangled 名。
$MangledRegex = '_ZN[A-Za-z0-9_]+17h[0-9a-f]+E'
# 任意 .rs 路径/文件名（宽松匹配，宁可误报，再用 rustc/registry 规则分 B）。
$RsRegex = '[A-Za-z0-9_./\\:\-]{2,512}\.rs\b'

$ForbiddenExt = @('.pdb', '.ll', '.bc', '.rmeta', '.rlib', '.d')

# ---------- 工具定位 ----------
function Find-Objcopy {
    if ($env:LLVM_OBJCOPY -and (Test-Path -LiteralPath $env:LLVM_OBJCOPY)) { return $env:LLVM_OBJCOPY }
    $c = Get-Command llvm-objcopy.exe -ErrorAction SilentlyContinue
    if ($c) { return $c.Source }
    try {
        $rustc = Get-Command rustc.exe -ErrorAction SilentlyContinue
        if (-not $rustc) { return $null }
        $sysroot = & $rustc.Source --print sysroot 2>$null
        if ($sysroot) {
            $hit = Get-ChildItem -Path (Join-Path $sysroot 'lib\rustlib') -Recurse `
                -Filter 'llvm-objcopy.exe' -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($hit) { return $hit.FullName }
        }
    } catch { }
    return $null
}

# ---------- PE 解析：段表 + COFF 符号表 ----------
function Get-PeInfo {
    param([byte[]]$Bytes)
    $info = [ordered]@{ Sections = @(); SymbolPointer = 0; SymbolCount = 0; IsPe = $false }
    if ($Bytes.Length -lt 64) { return $info }
    $peOff = [BitConverter]::ToInt32($Bytes, 0x3C)
    if ($peOff + 24 -ge $Bytes.Length) { return $info }
    if ($Bytes[$peOff] -ne 0x50 -or $Bytes[$peOff + 1] -ne 0x45) { return $info }
    $info.IsPe = $true
    $coff = $peOff + 4
    $numSec = [BitConverter]::ToUInt16($Bytes, $coff + 2)
    $info.SymbolPointer = [BitConverter]::ToUInt32($Bytes, $coff + 8)
    $info.SymbolCount   = [BitConverter]::ToUInt32($Bytes, $coff + 12)
    $sizeOpt = [BitConverter]::ToUInt16($Bytes, $coff + 16)
    $secStart = $coff + 20 + $sizeOpt
    $strtab = $secStart + $numSec * 40
    for ($i = 0; $i -lt $numSec; $i++) {
        $off = $secStart + $i * 40
        if ($off + 40 -gt $Bytes.Length) { break }
        $nameRaw = [System.Text.Encoding]::ASCII.GetString($Bytes, $off, 8)
        $name = $nameRaw.TrimEnd([char]0)
        if ($name.StartsWith('/') -and $name.Length -gt 1) {
            $idx = 0
            if ([int]::TryParse($name.Substring(1), [ref]$idx)) {
                $p = $strtab + $idx
                $end = $p
                while ($end -lt $Bytes.Length -and $Bytes[$end] -ne 0) { $end++ }
                if ($end -gt $p) { $name = [System.Text.Encoding]::ASCII.GetString($Bytes, $p, $end - $p) }
            }
        }
        $info.Sections += [pscustomobject]@{
            Name       = $name
            VirtualSize = [BitConverter]::ToUInt32($Bytes, $off + 8)
            RawSize    = [BitConverter]::ToUInt32($Bytes, $off + 16)
            RawOffset  = [BitConverter]::ToUInt32($Bytes, $off + 20)
        }
    }
    return $info
}

function Test-RemovableSection {
    param([string]$Name)
    if ($Name -match '^\.debug') { return $true }
    if ($Name -eq '.comment' -or $Name.StartsWith('.comment')) { return $true }
    if ($Name -eq '.note' -or $Name.StartsWith('.note')) { return $true }
    if ($Name -eq '.llvmbc' -or $Name.StartsWith('.llvmbc')) { return $true }
    if ($Name -eq '.llvmcmd' -or $Name.StartsWith('.llvmcmd')) { return $true }
    return $false
}

function Get-SectionAt {
    param($Sections, [int]$ByteOffset)
    foreach ($s in $Sections) {
        if ($s.RawSize -gt 0 -and $ByteOffset -ge $s.RawOffset -and $ByteOffset -lt ($s.RawOffset + $s.RawSize)) {
            return $s.Name
        }
    }
    return '<header/other>'
}

# 一条 .rs 路径（或其前文上下文）是否属于 B：std/alloc/core/panic_abort 或 cargo registry/第三方 crate。
# 除用户指定的 /rustc/…/library/ 与 .cargo\registry\ 外，兼容构建期 --remap-path-prefix
# 把前缀裁掉后的形态（实测 2026-12-09 晚：/<hash>/library/std/...、\src\index.crates.io-...）。
function Test-BRsPath {
    param([string]$Value)
    if ([string]::IsNullOrEmpty($Value)) { return $false }
    $n = $Value -replace '/', '\'
    if ($n -match '\\rustc\\') { return $true }
    if ($n -match '\.cargo\\registry\\') { return $true }
    if ($n -match 'index\.crates\.io') { return $true }
    # 前缀被裁掉后，registry 依赖仍常保留为 <crate>-<semver>\src\...；
    # 工作区自身目录是 crates\<name>\src，名称后不带 semver，因此不会被这条规则误判。
    foreach ($part in $n.Split([char]92)) {
        if ($part -match '^[^/]+-[0-9]+\.[0-9]+\.[0-9]+') { return $true }
    }
    if ($n -match '\\registry\\src\\') { return $true }
    if ($n -match '\\library\\(std|alloc|core|panic_abort|test|proc_macro|std_detect|unwind)\\') { return $true }
    if ($n -match '\\rust\\deps\\') { return $true }
    # remap 剥掉 registry 前缀后，第三方 crate 常剩 <name>-<version>\src\...（如 -demangle-0.1.28）。
    if ($n -match '(?:^|[\\/])[A-Za-z0-9_.-]+-\d+\.\d+\.\d+[\\/]src[\\/]') { return $true }
    return $false
}

# 本项目可归属标识（A 类门槛）：路径分量以这些名字开头，才算“我们自己源码的路径”。
# crates\ / projects\ 覆盖工作区与宿主 crate；其余为仓库内 crate 名。
$OwnTokens = @('crates', 'projects', 'becf', 'mainstream', 'secondaryflow', 'modelflowpoint', 'renderflow')

# 裸文件名（无目录或只有 src\ 这类通用目录）时，用仓库内真实存在的 .rs 文件名做归属判定：
# 例如 game.rs / editor.rs 属本项目（A）；src\lib.rs / class.rs 不属（B[unattributed-rs]）。
# 这是“按名字形状 + 仓库事实”收紧，不是按 dll 白名单跳过。
$GenericDirs = @('src', 'lib', 'bin', 'tests', 'examples', 'benches', 'rust', 'deps')
$GenericBases = @('lib.rs', 'main.rs', 'mod.rs', 'build.rs')
$script:OwnRsBaseSet = $null

function Get-OwnRsBasenames {
    if ($null -ne $script:OwnRsBaseSet) { return $script:OwnRsBaseSet }
    $set = New-Object 'System.Collections.Generic.HashSet[string]' ([StringComparer]::OrdinalIgnoreCase)
    $repoRoot = Split-Path -Parent $PSScriptRoot
    $roots = @(
        (Join-Path $repoRoot 'crates'),
        (Join-Path $repoRoot 'projects'),
        'E:\becf游戏项目\crates'
    )
    foreach ($r in $roots) {
        if (-not (Test-Path -LiteralPath $r)) { continue }
        Get-ChildItem -LiteralPath $r -Recurse -Filter *.rs -File -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -notmatch '\\target' } |
            ForEach-Object { [void]$set.Add($_.Name) }
    }
    $script:OwnRsBaseSet = $set
    return $set
}

function Test-OwnProjectPath {
    param([string]$Value)
    if ([string]::IsNullOrEmpty($Value)) { return $false }
    $n = ($Value -replace '/', '\').TrimStart('\')
    $parts = $n.Split([char]92)
    $base = $parts[-1]
    $dirs = @()
    if ($parts.Count -gt 1) { $dirs = $parts[0..($parts.Count - 2)] }
    # 1) 目录名带本项目 crate 标识 → A
    foreach ($part in $dirs) {
        foreach ($t in $OwnTokens) {
            if ($part -ieq $t -or $part -ilike "$t*") { return $true }
        }
    }
    # 2) 只剩通用目录 + 文件名：靠仓库内真实文件名归属
    $onlyGenericDirs = $true
    foreach ($part in $dirs) {
        if ($GenericDirs -notcontains $part.ToLowerInvariant()) { $onlyGenericDirs = $false; break }
    }
    if ($onlyGenericDirs -and $GenericBases -notcontains $base.ToLowerInvariant()) {
        if ((Get-OwnRsBasenames).Contains($base)) { return $true }
    }
    return $false
}

# 过滤压缩/随机数据里的伪 .rs 命中：文件名必须是 <stem>.rs（仅一个点、stem 合法）。
# 这样 ab.pq.rs 这类噪声不计；main.rs / mod.rs / gl_fixed.rs / runner.rs 保留。
function Test-ValidRsBasename {
    param([string]$Value)
    $base = ($Value -split '[\\/]')[-1]
    return ($base -match '^[A-Za-z_][A-Za-z0-9_-]*\.rs$')
}

function New-Finding {
    param([string]$Kind, [string]$Value, [int]$Count, [string[]]$Sections, [string[]]$Samples)
    [pscustomobject]@{
        kind      = $Kind
        value     = $Value
        count     = $Count
        sections  = @($Sections | Select-Object -Unique)
        samples   = @($Samples | Select-Object -First 3)
    }
}

# 对一段解码文本做 A/B 扫描。$byteBase 用于把字符下标换算成字节偏移（ASCII=1，UTF16=2）。
function Invoke-TextScan {
    param([string]$Text, [int]$ByteBase, [byte[]]$Bytes, $PeInfo, [string]$EncodingLabel)

    $aFindings = New-Object System.Collections.Generic.List[object]
    $bFindings = New-Object System.Collections.Generic.List[object]

    # --- 字面量（A：运行时符号，必须 0） ---
    foreach ($tok in $ALiteralTokens) {
        $idx = 0; $count = 0; $secs = New-Object System.Collections.Generic.HashSet[string]
        $samples = New-Object System.Collections.Generic.List[string]
        while ($true) {
            $found = $Text.IndexOf($tok, $idx, [System.StringComparison]::Ordinal)
            if ($found -lt 0) { break }
            $count++
            [void]$secs.Add((Get-SectionAt $PeInfo.Sections ($found * $ByteBase)))
            if ($samples.Count -lt 3) {
                $st = [Math]::Max(0, $found - 20); $len = [Math]::Min(90, $Text.Length - $st)
                $snip = ($Text.Substring($st, $len).ToCharArray() | ForEach-Object {
                    if ([int]$_ -ge 32 -and [int]$_ -lt 127) { $_ } else { ' ' }
                }) -join ''
                $samples.Add(($snip -replace '\s+', ' ').Trim())
            }
            $idx = $found + $tok.Length
        }
        if ($count -gt 0) {
            $aFindings.Add((New-Finding 'runtime-symbol' $tok $count @($secs) @($samples)))
        }
    }

    # --- 字面量（B；rustc/cargo 只按独立词边界计数，避免 rustc_hash 等子串误计） ---
    $bWordTokens = @('rustc', 'cargo')
    foreach ($tok in $BLiteralTokens) {
        $hitIdx = New-Object System.Collections.Generic.List[int]
        if ($bWordTokens -contains $tok) {
            foreach ($mm in [regex]::Matches($Text, "\b$([regex]::Escape($tok))\b")) { [void]$hitIdx.Add($mm.Index) }
        } else {
            $idx = 0
            while ($true) {
                $found = $Text.IndexOf($tok, $idx, [System.StringComparison]::Ordinal)
                if ($found -lt 0) { break }
                [void]$hitIdx.Add($found)
                $idx = $found + $tok.Length
            }
        }
        $count = $hitIdx.Count
        if ($count -gt 0) {
            $secs = New-Object System.Collections.Generic.HashSet[string]
            $samples = New-Object System.Collections.Generic.List[string]
            foreach ($found in $hitIdx) {
                [void]$secs.Add((Get-SectionAt $PeInfo.Sections ($found * $ByteBase)))
                if ($samples.Count -lt 3) {
                    $st = [Math]::Max(0, $found - 20); $len = [Math]::Min(90, $Text.Length - $st)
                    $snip = ($Text.Substring($st, $len).ToCharArray() | ForEach-Object {
                        if ([int]$_ -ge 32 -and [int]$_ -lt 127) { $_ } else { ' ' }
                    }) -join ''
                    $samples.Add(($snip -replace '\s+', ' ').Trim())
                }
            }
            $bFindings.Add((New-Finding 'literal' $tok $count @($secs) @($samples)))
        }
    }

    # --- mangled（A） ---
    $mMatches = [regex]::Matches($Text, $MangledRegex)
    if ($mMatches.Count -gt 0) {
        $secs = New-Object System.Collections.Generic.HashSet[string]
        $vals = New-Object System.Collections.Generic.HashSet[string]
        $samples = New-Object System.Collections.Generic.List[string]
        foreach ($m in $mMatches) {
            [void]$secs.Add((Get-SectionAt $PeInfo.Sections ($m.Index * $ByteBase)))
            [void]$vals.Add($m.Value)
            if ($samples.Count -lt 3) { $samples.Add($m.Value) }
        }
        $aFindings.Add((New-Finding 'mangled' ($vals -join ' | ') $mMatches.Count @($secs) @($samples)))
    }

    # --- .rs 路径：rustc/registry → B；能归属到本项目 → A；其余 → B[unattributed-rs]，绝不双算 ---
    $rsMatches = [regex]::Matches($Text, $RsRegex)
    if ($rsMatches.Count -gt 0) {
        $aVals = New-Object System.Collections.Generic.HashSet[string]
        $bVals = New-Object System.Collections.Generic.HashSet[string]
        $b2Vals = New-Object System.Collections.Generic.HashSet[string]
        $aSecs = New-Object System.Collections.Generic.HashSet[string]
        $bSecs = New-Object System.Collections.Generic.HashSet[string]
        $b2Secs = New-Object System.Collections.Generic.HashSet[string]
        $aCount = 0; $bCount = 0; $b2Count = 0
        $aSamples = New-Object System.Collections.Generic.List[string]
        $bSamples = New-Object System.Collections.Generic.List[string]
        $b2Samples = New-Object System.Collections.Generic.List[string]
        foreach ($m in $rsMatches) {
            # 过滤随机字节产生的伪源码文件名（如 ab.pq.rs）。
            if (-not (Test-ValidRsBasename $m.Value)) { continue }
            $sec = Get-SectionAt $PeInfo.Sections ($m.Index * $ByteBase)
            # 只按命中路径自身分类；相邻字符串不能把项目自身路径误判成 B。
            if (Test-BRsPath $m.Value) {
                $bCount++; [void]$bVals.Add($m.Value); [void]$bSecs.Add($sec)
                if ($bSamples.Count -lt 3) { $bSamples.Add($m.Value) }
            }
            elseif (Test-OwnProjectPath $m.Value) {
                $aCount++; [void]$aVals.Add($m.Value); [void]$aSecs.Add($sec)
                if ($aSamples.Count -lt 3) { $aSamples.Add($m.Value) }
            }
            else {
                $b2Count++; [void]$b2Vals.Add($m.Value); [void]$b2Secs.Add($sec)
                if ($b2Samples.Count -lt 3) { $b2Samples.Add($m.Value) }
            }
        }
        if ($aCount -gt 0) {
            $aFindings.Add((New-Finding 'own-rs-path' (($aVals | Select-Object -First 50) -join "`n") $aCount @($aSecs) @($aSamples)))
        }
        if ($bCount -gt 0) {
            $bFindings.Add((New-Finding 'std-or-registry-rs' (($bVals | Select-Object -First 50) -join "`n") $bCount @($bSecs) @($bSamples)))
        }
        if ($b2Count -gt 0) {
            $bFindings.Add((New-Finding 'unattributed-rs' (($b2Vals | Select-Object -First 50) -join "`n") $b2Count @($b2Secs) @($b2Samples)))
        }
    }

    $aSum = ($aFindings | Measure-Object -Property count -Sum).Sum
    $bSum = ($bFindings | Measure-Object -Property count -Sum).Sum
    return [pscustomobject]@{
        Encoding = $EncodingLabel
        A = $aFindings
        B = $bFindings
        ACount = if ($null -eq $aSum) { 0 } else { [int]$aSum }
        BCount = if ($null -eq $bSum) { 0 } else { [int]$bSum }
    }
}

function Merge-Scan {
    param($Ascii, $Utf16)
    # 合并两种编码的同类 finding（按 kind+value 去重计数相加）。
    $aMap = @{}; $bMap = @{}
    foreach ($r in @($Ascii, $Utf16)) {
        foreach ($f in $r.A) {
            $key = $f.kind + '|' + $f.value
            if ($aMap.ContainsKey($key)) { $aMap[$key].count += $f.count }
            else { $aMap[$key] = $f }
        }
        foreach ($f in $r.B) {
            $key = $f.kind + '|' + $f.value
            if ($bMap.ContainsKey($key)) { $bMap[$key].count += $f.count }
            else { $bMap[$key] = $f }
        }
    }
    $aList = @($aMap.Values | Sort-Object count -Descending)
    $bList = @($bMap.Values | Sort-Object count -Descending)
    $aSum = ($aList | Measure-Object -Property count -Sum).Sum
    $bSum = ($bList | Measure-Object -Property count -Sum).Sum
    return [pscustomobject]@{
        A = $aList
        B = $bList
        ACount = if ($null -eq $aSum) { 0 } else { [int]$aSum }
        BCount = if ($null -eq $bSum) { 0 } else { [int]$bSum }
    }
}

# ---------- 主流程 ----------
$InputPath = (Resolve-Path -LiteralPath $InputPath).Path
$files = New-Object System.Collections.Generic.List[string]
if (Test-Path -LiteralPath $InputPath -PathType Container) {
    $gci = @{ Path = $InputPath; Filter = '*.dll'; File = $true }
    if (-not $NoRecurse) { $gci.Recurse = $true }
    Get-ChildItem @gci | ForEach-Object { $files.Add($_.FullName) }
    Get-ChildItem @gci -Filter '*.exe' | ForEach-Object { $files.Add($_.FullName) }
} else {
    $files.Add($InputPath)
}

$objcopy = Find-Objcopy
$report = [ordered]@{
    generatedAt  = (Get-Date).ToString('o')
    input        = $InputPath
    scanOnly     = [bool]$Scan
    llvmObjcopy  = $objcopy
    classification = 'A=必须0(符号表/调试段/mangled/自身.rs); B=仅计数(std rustc/registry panic串/RUST_BACKTRACE/第三方选项)'
    files        = New-Object System.Collections.Generic.List[object]
    forbiddenFiles = New-Object System.Collections.Generic.List[string]
    totals       = $null
}

if ((Test-Path -LiteralPath $InputPath -PathType Container) -and -not $SkipForbiddenFiles) {
    $all = Get-ChildItem -LiteralPath $InputPath -File -Recurse:$(-not $NoRecurse) -ErrorAction SilentlyContinue
    foreach ($f in $all) {
        if ($ForbiddenExt -contains $f.Extension.ToLowerInvariant()) { $report.forbiddenFiles.Add($f.FullName) }
    }
}

$totalA = 0; $totalB = 0; $totalRemoved = 0; $anyA = $false; $stripError = $false

foreach ($file in $files) {
    $bytesBefore = [System.IO.File]::ReadAllBytes($file)
    $sizeBefore = $bytesBefore.Length
    $peBefore = Get-PeInfo $bytesBefore
    $removable = @($peBefore.Sections | Where-Object { Test-RemovableSection $_.Name })

    # 剥离前扫描（用于“前后不变”事实）。
    $asciiB = [System.Text.Encoding]::GetEncoding('ISO-8859-1').GetString($bytesBefore)
    $utf16B = [System.Text.Encoding]::Unicode.GetString($bytesBefore)
    $before = Merge-Scan (Invoke-TextScan $asciiB 1 $bytesBefore $peBefore 'ascii') `
                         (Invoke-TextScan $utf16B 2 $bytesBefore $peBefore 'utf16')

    $removedNames = @(); $stripPerformed = $false; $stripNote = ''
    if (-not $Scan -and $removable.Count -gt 0) {
        if ($objcopy) {
            $args = @()
            foreach ($s in $removable) { $args += "--remove-section=$($s.Name)" }
            $tmp = "$file.strip-tmp"
            & $objcopy @args $file $tmp
            if ($LASTEXITCODE -eq 0 -and (Test-Path $tmp)) {
                Move-Item -LiteralPath $tmp -Destination $file -Force
                $removedNames = $removable | ForEach-Object { $_.Name }
                $stripPerformed = $true; $totalRemoved += $removedNames.Count
            } else {
                $stripNote = "llvm-objcopy 退出码 $LASTEXITCODE，未替换原文件"
                $stripError = $true
            }
        } else {
            $stripNote = '存在残留调试/注释/LLVM 段但本机无 llvm-objcopy（rustup component add llvm-tools-preview）；未做手工 PE 重写'
            $stripError = $true
        }
    } elseif ($removable.Count -eq 0) {
        $stripPerformed = $true
        $stripNote = '段表无 .debug*/.comment/.note*/.llvmbc/.llvmcmd（链接器 strip=symbols+debug=0 已移除）；无可删段'
    }

    $bytesAfter = [System.IO.File]::ReadAllBytes($file)
    $sizeAfter = $bytesAfter.Length
    $peAfter = Get-PeInfo $bytesAfter
    $asciiA = [System.Text.Encoding]::GetEncoding('ISO-8859-1').GetString($bytesAfter)
    $utf16A = [System.Text.Encoding]::Unicode.GetString($bytesAfter)
    $after = Merge-Scan (Invoke-TextScan $asciiA 1 $bytesAfter $peAfter 'ascii') `
                       (Invoke-TextScan $utf16A 2 $bytesAfter $peAfter 'utf16')

    # 符号表条目（A）。
    $symFinding = $null
    if ($peAfter.SymbolCount -gt 0 -or $peAfter.SymbolPointer -ne 0) {
        $symFinding = New-Finding 'coff-symbol-table' ("PointerToSymbolTable=$($peAfter.SymbolPointer),NumberOfSymbols=$($peAfter.SymbolCount)") `
            ([int]$peAfter.SymbolCount) @('<coff-header>') @()
        $after.A = @($after.A) + $symFinding
        $after.ACount += [int]$peAfter.SymbolCount
    }
    # 残留段（A）。
    $remAfter = @($peAfter.Sections | Where-Object { Test-RemovableSection $_.Name })
    if ($remAfter.Count -gt 0) {
        $secFinding = New-Finding 'removable-section' (($remAfter | ForEach-Object { $_.Name }) -join ',') $remAfter.Count `
            ($remAfter | ForEach-Object { $_.Name }) @()
        $after.A = @($after.A) + $secFinding
        $after.ACount += $remAfter.Count
    }

    $totalA += $after.ACount; $totalB += $after.BCount
    if ($after.ACount -gt 0) { $anyA = $true }

    $pass = ($after.ACount -eq 0) -and ($report.forbiddenFiles.Count -eq 0) -and -not $stripError

    $report.files.Add([pscustomobject]@{
        path            = $file
        sizeBefore      = $sizeBefore
        sizeAfter       = $sizeAfter
        sections        = @($peAfter.Sections | ForEach-Object { $_.Name })
        coffSymbolTable = [pscustomobject]@{ pointer = $peAfter.SymbolPointer; count = $peAfter.SymbolCount }
        removableBefore = @($removable | ForEach-Object { $_.Name })
        removedSections = $removedNames
        stripPerformed  = $stripPerformed
        stripNote       = $stripNote
        before          = [pscustomobject]@{ aHits = $before.ACount; bHits = $before.BCount }
        criteriaA       = [pscustomobject]@{ totalHits = $after.ACount; findings = @($after.A) }
        criteriaB       = [pscustomobject]@{ totalHits = $after.BCount; findings = @($after.B) }
        pass            = $pass
    })

    $tag = if ($after.ACount -gt 0) { 'A-FAIL' } else { 'A-OK  ' }
    Write-Host ("[{0}] {1} bytes={2} A={3} B={4} removed=[{5}] {6}" -f `
        $tag, (Split-Path $file -Leaf), $sizeAfter, $after.ACount, $after.BCount, `
        ($removedNames -join ','), $stripNote)
    foreach ($f in $after.A) {
        Write-Host ("    A[{0}] x{1} sec=[{2}] {3}" -f $f.kind, $f.count, ($f.sections -join ','), `
            (($f.value -split "`n" | Select-Object -First 3) -join ' || ')) -ForegroundColor Red
    }
    foreach ($f in $after.B) {
        Write-Host ("    B[{0}] x{1} sec=[{2}]" -f $f.kind, $f.count, ($f.sections -join ',')) -ForegroundColor DarkYellow
    }
}

$report.totals = [pscustomobject]@{
    fileCount       = $files.Count
    aHits           = $totalA
    bHits           = $totalB
    removedSections = $totalRemoved
    forbiddenCount  = $report.forbiddenFiles.Count
    pass            = (-not $anyA) -and $report.forbiddenFiles.Count -eq 0 -and -not $stripError
}

if ($ReportJson) {
    $dir = Split-Path -Parent $ReportJson
    if ($dir -and -not (Test-Path $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    $report | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $ReportJson -Encoding UTF8

    # B 类去重清单 txt（与 JSON 同目录、同名 .B-hits.txt）。
    $bTxt = $ReportJson -replace '\.json$', '.B-hits.txt'
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add("# B 类（std/第三方 panic 位置串，仅计数，不影响打包）生成于 $(Get-Date -Format o)")
    foreach ($fr in $report.files) {
        $lines.Add("")
        $lines.Add("== $(Split-Path $fr.path -Leaf)  B=$($fr.criteriaB.totalHits) ==")
        foreach ($f in $fr.criteriaB.findings) {
            $lines.Add(("  [{0}] x{1} sections=[{2}]" -f $f.kind, $f.count, ($f.sections -join ',')))
            foreach ($v in ($f.value -split "`n")) { if ($v) { $lines.Add("      $v") } }
        }
    }
    $lines | Set-Content -LiteralPath $bTxt -Encoding UTF8
    Write-Host "JSON 报告：$ReportJson"
    Write-Host "B 类清单：$bTxt"
}

if ($report.forbiddenFiles.Count -gt 0) {
    Write-Host '[FAIL] 目录含禁止扩展名文件：' -ForegroundColor Red
    $report.forbiddenFiles | ForEach-Object { Write-Host "  $_" -ForegroundColor Red }
}
if ($anyA) {
    Write-Host "[FAIL] 判据 A 命中总数=$totalA（自身源码路径/符号表/调试段/mangled）" -ForegroundColor Red
    exit 1
}
if ($stripError) { exit 1 }
Write-Host "[OK] 判据 A=0（B=$totalB 仅告警，不阻断）；禁止文件=$($report.forbiddenFiles.Count)。" -ForegroundColor Green
exit 0
