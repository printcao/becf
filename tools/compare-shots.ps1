<#
.SYNOPSIS
    对比两张同尺寸 PNG（wireframe on/off）：字节数、SHA256、是否相同、
    采样差异像素数，并给出差异像素包围盒（用于判断差异是否集中在碰撞体
    轮廓附近）。可选输出差异热力图。

.DESCRIPTION
    逐像素 LockBits 扫描（默认全采样，保证 1px 线不被漏掉）。
    判定：任一通道绝对差 > -Threshold 即记为差异像素。
    两张图尺寸不同时只打印尺寸并退出（不做缩放，避免误判）。

.EXAMPLE
    .\compare-shots.ps1 -A .\wire-on\dump_f00090.png -B .\wire-off\dump_f00090.png

.EXAMPLE
    .\compare-shots.ps1 -A a.png -B b.png -SampleStep 2 -Threshold 20 `
        -DiffMapDir .\diffs
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$A,

    [Parameter(Mandatory = $true)]
    [string]$B,

    # 采样步长（1=全像素；2=隔点采样，更快但可能漏掉 1px 线）。
    [int]$SampleStep = 1,

    # 单通道差异阈值 0..255。
    [int]$Threshold = 16,

    # 若指定，输出差异热力图（红=差异）到该目录。
    [string]$DiffMapDir
)

$ErrorActionPreference = 'Stop'

foreach ($p in @($A, $B)) {
    if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { throw "图片不存在：$p" }
}
$A = [System.IO.Path]::GetFullPath($A)
$B = [System.IO.Path]::GetFullPath($B)
if ($SampleStep -lt 1) { throw '-SampleStep 必须 >=1。' }
if ($Threshold -lt 0 -or $Threshold -gt 255) { throw '-Threshold 必须在 0..255。' }

Add-Type -AssemblyName System.Drawing

function Get-Bitmap32([string]$path) {
    $img = [System.Drawing.Image]::FromFile($path)
    try {
        $bmp = New-Object System.Drawing.Bitmap($img.Width, $img.Height, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
        $g = [System.Drawing.Graphics]::FromImage($bmp)
        $g.DrawImage($img, 0, 0, $img.Width, $img.Height)
        $g.Dispose()
        return $bmp
    }
    finally { $img.Dispose() }
}

$bmpA = Get-Bitmap32 $A
$bmpB = Get-Bitmap32 $B
try {
    Write-Host ("A: {0}" -f $A)
    Write-Host ("   bytes={0} sha256={1}" -f (Get-Item -LiteralPath $A).Length,
        (Get-FileHash -LiteralPath $A -Algorithm SHA256).Hash.Substring(0,16))
    Write-Host ("B: {0}" -f $B)
    Write-Host ("   bytes={0} sha256={1}" -f (Get-Item -LiteralPath $B).Length,
        (Get-FileHash -LiteralPath $B -Algorithm SHA256).Hash.Substring(0,16))

    if ($bmpA.Width -ne $bmpB.Width -or $bmpA.Height -ne $bmpB.Height) {
        Write-Warning ("尺寸不同：A={0}x{1} B={2}x{3}，无法逐像素比较。" -f `
            $bmpA.Width, $bmpA.Height, $bmpB.Width, $bmpB.Height)
        exit 2
    }

    $W = $bmpA.Width; $H = $bmpA.Height
    $rect = New-Object System.Drawing.Rectangle(0, 0, $W, $H)
    $dataA = $bmpA.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly,
        [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $dataB = $bmpB.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly,
        [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    try {
        $stride = $dataA.Stride
        $bytes = $stride * $H
        $bufA = New-Object byte[] $bytes
        $bufB = New-Object byte[] $bytes
        [System.Runtime.InteropServices.Marshal]::Copy($dataA.Scan0, $bufA, 0, $bytes)
        [System.Runtime.InteropServices.Marshal]::Copy($dataB.Scan0, $bufB, 0, $bytes)

        $diffCount = 0
        $minX = $W; $minY = $H; $maxX = -1; $maxY = -1
        $sampled = 0
        # 热力图缓冲（可选）。
        $map = $null
        if ($DiffMapDir) {
            $map = New-Object byte[] $bytes
        }

        for ($y = 0; $y -lt $H; $y += $SampleStep) {
            $row = $y * $stride
            for ($x = 0; $x -lt $W; $x += $SampleStep) {
                $sampled++
                $i = $row + $x * 4
                $d = [Math]::Abs([int]$bufA[$i]   - [int]$bufB[$i])
                $d = [Math]::Max($d, [Math]::Abs([int]$bufA[$i+1] - [int]$bufB[$i+1]))
                $d = [Math]::Max($d, [Math]::Abs([int]$bufA[$i+2] - [int]$bufB[$i+2]))
                if ($d -gt $Threshold) {
                    $diffCount++
                    if ($x -lt $minX) { $minX = $x }
                    if ($x -gt $maxX) { $maxX = $x }
                    if ($y -lt $minY) { $minY = $y }
                    if ($y -gt $maxY) { $maxY = $y }
                    if ($map) {
                        $map[$i] = 0; $map[$i+1] = 0; $map[$i+2] = 255; $map[$i+3] = 255
                    }
                } elseif ($map) {
                    # 暗化底图：保留 A 的灰度轮廓。
                    $g = [int](($bufA[$i] + $bufA[$i+1] + $bufA[$i+2]) / 3)
                    $map[$i] = [byte]($g / 3)
                    $map[$i+1] = [byte]($g / 3)
                    $map[$i+2] = [byte]($g / 3)
                    $map[$i+3] = 255
                }
            }
        }

        Write-Host ''
        Write-Host ("尺寸={0}x{1} 采样步长={2} 阈值={3}" -f $W, $H, $SampleStep, $Threshold)
        Write-Host ("采样像素={0} 差异像素={1} ({2:P4})" -f `
            $sampled, $diffCount, ($diffCount / [double]$sampled))
        if ($diffCount -gt 0) {
            Write-Host ("差异包围盒=({0},{1})-({2},{3}) 尺寸={4}x{5}" -f `
                $minX, $minY, $maxX, $maxY, ($maxX - $minX + 1), ($maxY - $minY + 1))
            Write-Host '判读：若包围盒落在选中实体碰撞体轮廓附近（参考 crop4x 坐标），即线框差异。'
        } else {
            Write-Host '差异包围盒=无（两张图在阈值内完全一致）。'
        }

        if ($map -and $DiffMapDir) {
            if (-not (Test-Path -LiteralPath $DiffMapDir -PathType Container)) {
                [void][System.IO.Directory]::CreateDirectory($DiffMapDir)
            }
            $mapBmp = New-Object System.Drawing.Bitmap($W, $H, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
            $mapData = $mapBmp.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::WriteOnly,
                [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
            [System.Runtime.InteropServices.Marshal]::Copy($map, 0, $mapData.Scan0, $bytes)
            $mapBmp.UnlockBits($mapData)
            $outMap = Join-Path $DiffMapDir ('diff_{0}_vs_{1}.png' -f `
                [System.IO.Path]::GetFileNameWithoutExtension($A),
                [System.IO.Path]::GetFileNameWithoutExtension($B))
            $mapBmp.Save($outMap, [System.Drawing.Imaging.ImageFormat]::Png)
            $mapBmp.Dispose()
            Write-Host ("热力图: {0}" -f $outMap)
        }
    }
    finally {
        $bmpA.UnlockBits($dataA)
        $bmpB.UnlockBits($dataB)
    }
}
finally {
    $bmpA.Dispose()
    $bmpB.Dispose()
}
