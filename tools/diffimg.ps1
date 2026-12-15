param(
  [Parameter(Mandatory=$true)][string]$A,
  [Parameter(Mandatory=$true)][string]$B,
  [Parameter(Mandatory=$true)][string]$Out,
  [int]$Thresh = 6,
  # 可选：排除区域（HTML DOM 覆盖层等），像素坐标，闭区间。
  [int]$MaskX0 = -1,
  [int]$MaskY0 = -1,
  [int]$MaskX1 = -1,
  [int]$MaskY1 = -1,
  [switch]$Scaled
)
Add-Type -AssemblyName System.Drawing
$bmpA = [System.Drawing.Bitmap]::FromFile($A)
$bmpB = [System.Drawing.Bitmap]::FromFile($B)
$w = [int]$bmpA.Width
$h = [int]$bmpA.Height
if ($w -ne [int]$bmpB.Width -or $h -ne [int]$bmpB.Height) { throw "size mismatch" }
$heat = [System.Drawing.Bitmap]::new($w, $h)
$cnt = 0
$sum = 0.0
$max = 0
$maxx = 0
$maxy = 0
$rc = [System.Drawing.Rectangle]::new(0, 0, $w, $h)
$da = $bmpA.LockBits($rc, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$db = $bmpB.LockBits($rc, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$n = $w * $h * 4
$ba = New-Object byte[] $n
$bb = New-Object byte[] $n
[System.Runtime.InteropServices.Marshal]::Copy($da.Scan0, $ba, 0, $n)
[System.Runtime.InteropServices.Marshal]::Copy($db.Scan0, $bb, 0, $n)
$dh = $heat.LockBits($rc, [System.Drawing.Imaging.ImageLockMode]::WriteOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$bh = New-Object byte[] $n
$masked = 0
for ($i = 0; $i -lt $n; $i += 4) {
  $p = [int]($i / 4)
  $px_x = $p % $w
  $px_y = [int][Math]::Floor($p / $w)
  # 缩放到基准坐标（引擎图按 SSAA 2x 出图时用 -Scaled，两端等比缩放）
  if ($Scaled) {
    $px_x = [int][Math]::Floor($px_x * $w / [double]$w)
    $px_y = [int][Math]::Floor($px_y * $h / [double]$h)
  }
  $inMask = $false
  if ($MaskX0 -ge 0 -and $px_x -ge $MaskX0 -and $px_x -le $MaskX1 -and $px_y -ge $MaskY0 -and $px_y -le $MaskY1) {
    $inMask = $true
  }
  if ($inMask) {
    $masked++
    $bh[$i] = 90
    $bh[$i+1] = 90
    $bh[$i+2] = 90
    $bh[$i+3] = 255
    continue
  }
  $d0 = [Math]::Abs([int]$ba[$i] - [int]$bb[$i])
  $d1 = [Math]::Abs([int]$ba[$i+1] - [int]$bb[$i+1])
  $d2 = [Math]::Abs([int]$ba[$i+2] - [int]$bb[$i+2])
  $d = [Math]::Max($d0, [Math]::Max($d1, $d2))
  $sum += ($d0 + $d1 + $d2) / 3.0
  if ($d -gt $max) {
    $max = $d
    $maxx = $px_x
    $maxy = $px_y
  }
  if ($d -gt $Thresh) {
    $cnt++
    $bh[$i] = 255
    $bh[$i+1] = [byte](255 - [Math]::Min(255, $d * 2))
    $bh[$i+2] = 0
    $bh[$i+3] = 255
  } else {
    $v = [byte]([Math]::Min(255, 30 + $d * 8))
    $bh[$i] = $v
    $bh[$i+1] = $v
    $bh[$i+2] = $v
    $bh[$i+3] = 255
  }
}
[System.Runtime.InteropServices.Marshal]::Copy($bh, 0, $dh.Scan0, $n)
$bmpA.UnlockBits($da)
$bmpB.UnlockBits($db)
$heat.UnlockBits($dh)
$heat.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$bmpA.Dispose()
$bmpB.Dispose()
$heat.Dispose()
$px = $w * $h - $masked
"size           = ${w}x${h}"
"masked_pixels  = $masked"
"cmp_pixels     = $px"
"diff_mean      = {0:N3}" -f ($sum / [Math]::Max(1, $px))
"diff_max       = $max at ($maxx,$maxy)"
"changed_pixels = $cnt ({0:N3}%)" -f (100.0 * $cnt / [Math]::Max(1, $px))
"heat           = $Out"