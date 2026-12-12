# 用 P/Invoke 直接调 modelflowpoint.dll，打开真实 .bf 卷并遍历 Model 段，
# 验证 mfp_version / volume_open / model_count / model_build / mesh_count /
# mesh_info / mesh_name / mesh_copy 全链路。
#
# 用法：
#   pwsh -File tools\asset\verify_mfp_bf.ps1 -Bf .\assets\bf\x.bf
#   [-Dll .\target\release\modelflowpoint.dll]
param(
    [Parameter(Mandatory = $true)][string]$Bf,
    [string]$Dll = (Join-Path $PSScriptRoot "..\..\target\release\modelflowpoint.dll")
)
$ErrorActionPreference = "Stop"
if (-not (Test-Path $Bf)) { throw "找不到 .bf：$Bf" }
if (-not (Test-Path $Dll)) { throw "找不到 dll：$Dll（先 cargo build --release -p modelflowpoint）" }

# C# verbatim 字符串（@"..."）中反斜杠按字面处理，直接插值即可。
$cs = @"
using System;
using System.Runtime.InteropServices;
public static class Mfp {
    [DllImport(@"$Dll")] public static extern uint mfp_version();
    [DllImport(@"$Dll")] public static extern ulong mfp_volume_open(byte[] path, UIntPtr len);
    [DllImport(@"$Dll")] public static extern int mfp_volume_close(ulong h);
    [DllImport(@"$Dll")] public static extern uint mfp_model_count(ulong h);
    [DllImport(@"$Dll")] public static extern ulong mfp_model_build(ulong h, uint seg_idx);
    [DllImport(@"$Dll")] public static extern uint mfp_mesh_count(ulong m);
    [DllImport(@"$Dll")] public static extern int mfp_mesh_info(ulong m, uint mesh, IntPtr outPtr);
    [DllImport(@"$Dll")] public static extern int mfp_mesh_name(ulong m, uint mesh, byte[] buf, UIntPtr cap);
    [DllImport(@"$Dll")] public static extern int mfp_mesh_copy(ulong m, uint mesh,
        float[] pos, float[] nrm, float[] uv, uint[] idx);
}
"@
Add-Type -TypeDefinition $cs -Language CSharp

$pathBytes = [Text.Encoding]::UTF8.GetBytes($Bf)
$ver = [Mfp]::mfp_version()
Write-Host "mfp_version=$ver"
$vh = [Mfp]::mfp_volume_open($pathBytes, [UIntPtr]::new([uint64]$pathBytes.Length))
if ($vh -eq 0) { throw "mfp_volume_open 失败（0）" }
Write-Host "volume handle=$vh  model_segments=$([Mfp]::mfp_model_count($vh))"

# 从 .bf 头读 seg_count（偏移 16，u32），按段表索引逐个尝试 build；
# 非 Model 段 build 返回 0，跳过。
$bfBytes = [IO.File]::ReadAllBytes($Bf)
$segTotal = [BitConverter]::ToUInt32($bfBytes, 16)
$modelSegs = [Mfp]::mfp_model_count($vh)
Write-Host "header seg_count=$segTotal  model_segments=$modelSegs"
$built = 0
for ($seg = 0; $seg -lt $segTotal; $seg++) {
    $mh = [Mfp]::mfp_model_build($vh, [uint32]$seg)
    if ($mh -eq 0) { continue }
    $built++
    $mc = [Mfp]::mfp_mesh_count($mh)
    Write-Host ("  seg[{0}] model handle={1} meshes={2}" -f $seg, $mh, $mc)
    for ($mesh = 0; $mesh -lt $mc; $mesh++) {
        $ptr = [Runtime.InteropServices.Marshal]::AllocHGlobal(40)
        try {
            $rc = [Mfp]::mfp_mesh_info($mh, [uint32]$mesh, $ptr)
            if ($rc -ne 0) { Write-Host "    mesh$mesh info rc=$rc"; continue }
            $nameOff = [uint32][Runtime.InteropServices.Marshal]::ReadInt32($ptr, 0)
            $nameLen = [uint32][Runtime.InteropServices.Marshal]::ReadInt32($ptr, 4)
            $vtx = [uint32][Runtime.InteropServices.Marshal]::ReadInt32($ptr, 8)
            $idx = [uint32][Runtime.InteropServices.Marshal]::ReadInt32($ptr, 12)
            $nameBuf = New-Object byte[] ([Math]::Max(1, $nameLen))
            $n = [Mfp]::mfp_mesh_name($mh, [uint32]$mesh, $nameBuf, [UIntPtr]::new([uint64]$nameLen))
            $name = [Text.Encoding]::UTF8.GetString($nameBuf, 0, [Math]::Max(0, $n))
            Write-Host ("    mesh{0} name='{1}' off={2} len={3} vtx={4} idx={5} name_rc={6}" -f `
                $mesh, $name, $nameOff, $nameLen, $vtx, $idx, $n)
            # 拷贝首个网格的全部顶点/索引，验证 mfp_mesh_copy 与缓冲尺寸
            if ($mesh -eq 0 -and $vtx -gt 0 -and $idx -gt 0) {
                $pos = New-Object float[] (3 * $vtx)
                $nrm = New-Object float[] (3 * $vtx)
                $uv  = New-Object float[] (2 * $vtx)
                $ix  = New-Object uint32[] $idx
                $crc = [Mfp]::mfp_mesh_copy($mh, [uint32]$mesh, $pos, $nrm, $uv, $ix)
                $bad = 0
                for ($i = 0; $i -lt $idx; $i++) { if ($ix[$i] -ge $vtx) { $bad++ } }
                Write-Host ("      copy rc={0} pos[0..2]=({1:F3},{2:F3},{3:F3}) idx0={4} out_of_range={5}" -f `
                    $crc, $pos[0], $pos[1], $pos[2], $ix[0], $bad)
            }
        }
        finally { [Runtime.InteropServices.Marshal]::FreeHGlobal($ptr) }
    }
}
$close = [Mfp]::mfp_volume_close($vh)
Write-Host "mfp_volume_close=$close  built_models=$built"
if ($built -lt 1) { throw "没有成功 build 任何 Model 段" }
Write-Host "OK"
