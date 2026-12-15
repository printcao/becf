param(
  [Parameter(Mandatory=$true)][string]$A,
  [Parameter(Mandatory=$true)][string]$B,
  [Parameter(Mandatory=$true)][string]$Out,
  [int]$Thresh = 6
)
Add-Type -AssemblyName System.Drawing
$a = [System.Drawing.Bitmap]::FromFile($A)
$b = [System.Drawing.Bitmap]::FromFile($B)
if ($a.Width -ne $b.Width -or $a.Height -ne $b.Height) { throw "尺寸不同" }
$w = $a.Width; $h = $a.Height
Write-Host "DBG w=$w ($($w.GetType().Name)) h=$h ($($h.GetType().Name))"; $heat = [System.Drawing.Bitmap]::new([int]$w, [int]$h)
$cnt = 0; $sum = 0.0; $max = 0; $maxx = 0; $maxy = 0
$rc = New-Object System.Drawing.Rectangle 0,0,$w,$h
$da = $a.LockBits($rc, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$db = $b.LockBits($rc, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$n = $w * $h * 4
$ba = New-Object byte[] $n; $bb = New-Object byte[] $n
[System.Runtime.InteropServices.Marshal]::Copy($da.Scan0, $ba, 0, $n)
[System.Runtime.InteropServices.Marshal]::Copy($db.Scan0, $bb, 0, $n)
$dh = $heat.LockBits($rc, [System.Drawing.Imaging.ImageLockMode]::WriteOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$bh = New-Object byte[] $n
for ($i = 0; $i -lt $n; $i += 4) {
  $d0 = [Math]::Abs([int]$ba[$i]   - [int]$bb[$i])
  $d1 = [Math]::Abs([int]$ba[$i+1] - [int]$bb[$i+1])
  $d2 = [Math]::Abs([int]$ba[$i+2] - [int]$bb[$i+2])
  $d = [Math]::Max($d0, [Math]::Max($d1, $d2))
  $sum += ($d0 + $d1 + $d2) / 3.0
  if ($d -gt $max) { $max = $d; $p = $i / 4; $maxx = $p % $w; $maxy = [int][Math]::Floor($p / $w) }
  if ($d -gt $Thresh) {
    $cnt++
    $bh[$i] = 255; $bh[$i+1] = [byte](255 - [Math]::Min(255, $d * 2)); $bh[$i+2] = 0; $bh[$i+3] = 255
  } else {
    $v = [byte]([Math]::Min(255, 30 + $d * 8))
    $bh[$i] = $v; $bh[$i+1] = $v; $bh[$i+2] = $v; $bh[$i+3] = 255
  }
}
[System.Runtime.InteropServices.Marshal]::Copy($bh, 0, $dh.Scan0, $n)
$a.UnlockBits($da); $b.UnlockBits($db); $heat.UnlockBits($dh)
$heat.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$a.Dispose(); $b.Dispose(); $heat.Dispose()
$px = $w * $h
"size            = ${w}x${h}"
"diff_mean       = {0:N3}" -f ($sum / $px)
"diff_max        = $max  @ ($maxx,$maxy)"
"changed_pixels  = $cnt  ({0:N2}%)" -f (100.0 * $cnt / $px)
"heat            = $Out"
