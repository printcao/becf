# sample-frame-regions.ps1
# 对一张渲染帧的若干矩形区域求平均 RGB 与 Rec.709 亮度（0-255 / 0-1）。
# 用途：卷成功装载后的光照区域基线（墙面/地毯/天花板/壁炉口）。
# 用法：
#   .\tools\sample-frame-regions.ps1 -Image docs\shots\cap_gl_f0060.png `
#     -Region "wall=420,130,160,110" "carpet=300,650,150,130"
# 每个 -Region 形如 名称=x,y,宽,高（像素，左上角原点）。
# 输出：每行 name x,y,w,h R,G,B luminance(0-255) lum01。
param(
    [Parameter(Mandatory = $true)][string]$Image,
    [Parameter(Mandatory = $true)][string[]]$Region
)

Add-Type -AssemblyName System.Drawing

if (-not (Test-Path -LiteralPath $Image)) {
    Write-Error "找不到图像：$Image"
    exit 1
}

$src = [System.Drawing.Image]::FromFile((Resolve-Path -LiteralPath $Image))
# 统一转 24bppRGB，避免 32bpp/索引格式差异。
$bmp = New-Object System.Drawing.Bitmap($src.Width, $src.Height, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.DrawImage($src, 0, 0, $src.Width, $src.Height)
$g.Dispose()
$src.Dispose()

$rect = New-Object System.Drawing.Rectangle(0, 0, $bmp.Width, $bmp.Height)
$data = $bmp.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
$stride = $data.Stride
$bytes = New-Object byte[] ($stride * $bmp.Height)
[System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $bytes, 0, $bytes.Length)
$bmp.UnlockBits($data)
$imgW = $bmp.Width; $imgH = $bmp.Height
$bmp.Dispose()

foreach ($r in $Region) {
    $parts = $r.Split('=', 2)
    if ($parts.Count -ne 2) { Write-Error "区域格式错误（应为 name=x,y,w,h）：$r"; continue }
    $name = $parts[0].Trim()
    $xy = $parts[1].Split(',')
    if ($xy.Count -ne 4) { Write-Error "区域需要 4 个整数 x,y,w,h：$r"; continue }
    $x = [int]$xy[0]; $y = [int]$xy[1]; $w = [int]$xy[2]; $h = [int]$xy[3]
    if ($x -lt 0 -or $y -lt 0 -or $w -le 0 -or $h -le 0 -or ($x + $w) -gt $imgW -or ($y + $h) -gt $imgH) {
        Write-Error "区域越界：$name x=$x y=$y w=$w h=$h（图 ${imgW}x${imgH}）"
        continue
    }
    $sumR = [long]0; $sumG = [long]0; $sumB = [long]0; $n = [long]0
    for ($yy = $y; $yy -lt ($y + $h); $yy++) {
        $row = $yy * $stride
        for ($xx = $x; $xx -lt ($x + $w); $xx++) {
            $i = $row + $xx * 3
            # 24bpp 内存顺序 B,G,R
            $sumB += $bytes[$i]
            $sumG += $bytes[$i + 1]
            $sumR += $bytes[$i + 2]
            $n++
        }
    }
    $rAvg = [math]::Round($sumR / $n, 2)
    $gAvg = [math]::Round($sumG / $n, 2)
    $bAvg = [math]::Round($sumB / $n, 2)
    $lum = [math]::Round(0.2126 * $rAvg + 0.7152 * $gAvg + 0.0722 * $bAvg, 2)
    "{0,-22} x={1,4} y={2,4} w={3,3} h={4,3} R={5,6} G={6,6} B={7,6} Y={8,6} ({9:F3})" -f `
        $name, $x, $y, $w, $h, $rAvg, $gAvg, $bAvg, $lum, ($lum / 255.0)
}
