<#
.SYNOPSIS
    给定 PNG、中心点和边长（源像素），裁出正方形并做 4× 最近邻放大，
    用于线框可见性目视判据。打印输出路径、字节数与 SHA256 前 16 位。

.DESCRIPTION
    裁剪框超出图像边界时会自动夹到图像内（边长在边界处可能略小于请求值）。
    输出为 32bpp PNG，最近邻插值，不做平滑，保证 1px 线不被糊掉。

.EXAMPLE
    .\crop4x.ps1 -Image 'E:\becf\tmp\wire-on\dump_f00090.png' `
        -CenterX 447 -CenterY 197 -Side 140

.EXAMPLE
    .\crop4x.ps1 -Image .\a.png -Center '447,197' -Side 140 -OutDir .\crops
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Image,

    # 中心点，两种写法二选一：-CenterX/-CenterY，或 -Center "x,y"。
    [double]$CenterX = [double]::NaN,
    [double]$CenterY = [double]::NaN,
    [string]$Center,

    # 裁剪正方形边长（源像素）。
    [Parameter(Mandatory = $true)]
    [int]$Side,

    # 输出目录；默认与原图同目录。
    [string]$OutDir,

    # 输出文件名；默认 <原名>_crop<Side>_4x.png。
    [string]$OutName,

    # 放大倍数，默认 4。
    [int]$Scale = 4
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $Image -PathType Leaf)) {
    throw "图片不存在：$Image"
}
$Image = [System.IO.Path]::GetFullPath($Image)

if ($Center) {
    $parts = $Center.Split(',')
    if ($parts.Count -ne 2) { throw "-Center 格式应为 `"x,y`"，收到：$Center" }
    $CenterX = [double]::Parse($parts[0].Trim(), [System.Globalization.CultureInfo]::InvariantCulture)
    $CenterY = [double]::Parse($parts[1].Trim(), [System.Globalization.CultureInfo]::InvariantCulture)
}
if ([double]::IsNaN($CenterX) -or [double]::IsNaN($CenterY)) {
    throw '必须提供中心点：-CenterX/-CenterY 或 -Center "x,y"。'
}
if ($Side -le 0) { throw '-Side 必须为正数。' }
if ($Scale -le 0) { throw '-Scale 必须为正数。' }

Add-Type -AssemblyName System.Drawing

$src = [System.Drawing.Image]::FromFile($Image)
try {
    $W = $src.Width
    $H = $src.Height
    $side = [Math]::Min($Side, [Math]::Min($W, $H))

    # 以中心为基准求左上角，再夹到 [0, W-side] / [0, H-side]。
    $x = [int][Math]::Round($CenterX - $side / 2.0)
    $y = [int][Math]::Round($CenterY - $side / 2.0)
    $x = [Math]::Max(0, [Math]::Min($x, $W - $side))
    $y = [Math]::Max(0, [Math]::Min($y, $H - $side))

    $cropRect = New-Object System.Drawing.Rectangle($x, $y, $side, $side)
    $crop = New-Object System.Drawing.Bitmap($side, $side, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    try {
        $g = [System.Drawing.Graphics]::FromImage($crop)
        $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::NearestNeighbor
        $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::Half
        $g.DrawImage($src, (New-Object System.Drawing.Rectangle(0, 0, $side, $side)), $cropRect, [System.Drawing.GraphicsUnit]::Pixel)
        $g.Dispose()

        # 先算成标量变量：New-Object 的括号参数表里直接写 $a*$b, $a*$b 会被
        # 逗号/乘法优先级坑到（数组参与 op_Multiply）。
        $bigW = [int]($side * $Scale)
        $big = New-Object System.Drawing.Bitmap($bigW, $bigW, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
        try {
            $g2 = [System.Drawing.Graphics]::FromImage($big)
            $g2.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::NearestNeighbor
            $g2.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::Half
            $g2.DrawImage($crop, 0, 0, $bigW, $bigW)
            $g2.Dispose()

            if (-not $OutDir) { $OutDir = Split-Path -Parent $Image }
            if (-not (Test-Path -LiteralPath $OutDir -PathType Container)) {
                [void][System.IO.Directory]::CreateDirectory($OutDir)
            }
            if (-not $OutName) {
                $base = [System.IO.Path]::GetFileNameWithoutExtension($Image)
                $OutName = "{0}_crop{1}_{2}x.png" -f $base, $side, $Scale
            }
            $outPath = Join-Path $OutDir $OutName
            $outPath = [System.IO.Path]::GetFullPath($outPath)
            $big.Save($outPath, [System.Drawing.Imaging.ImageFormat]::Png)
        }
        finally { $big.Dispose() }
    }
    finally { $crop.Dispose() }
}
finally { $src.Dispose() }

$fi = Get-Item -LiteralPath $outPath
$hash = (Get-FileHash -LiteralPath $outPath -Algorithm SHA256).Hash
Write-Host ("CROP  {0}" -f $outPath)
Write-Host ("      source=({0},{1}) side={2} scale={3} bytes={4} sha256={5}" -f `
    $x, $y, $side, $Scale, $fi.Length, $hash.Substring(0,16))
