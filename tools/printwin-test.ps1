$ErrorActionPreference='Stop'
$pkg='E:\becf\_tmp_profile'; $exe=Join-Path $pkg '火线突袭HTML验证.exe'
Get-Process -Name '火线突袭HTML验证' -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300
$p=Start-Process -FilePath $exe -WorkingDirectory $pkg -PassThru -RedirectStandardError E:\becf\logs\printwin.err.txt
Start-Sleep -Seconds 3
$p.Refresh(); $hwnd=$p.MainWindowHandle
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class PW {
 [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr hdc, uint flags);
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
 [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
}
"@
$r=New-Object 'PW+RECT'; [PW]::GetWindowRect($hwnd,[ref]$r)|Out-Null
$w=$r.Right-$r.Left; $h=$r.Bottom-$r.Top
"hwnd=$hwnd size=${w}x${h}" | Tee-Object E:\becf\logs\printwin-meta.txt
$bmp=New-Object System.Drawing.Bitmap $w,$h
$g=[System.Drawing.Graphics]::FromImage($bmp); $hdc=$g.GetHdc()
$ok=[PW]::PrintWindow($hwnd,$hdc,2); $g.ReleaseHdc($hdc)
"PrintWindow=$ok" | Tee-Object E:\becf\logs\printwin-meta.txt -Append
$bmp.Save('E:\becf\logs\printwin.png',[System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $bmp.Dispose()
if(-not $p.HasExited){$p.Kill()}
