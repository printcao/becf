# 按项目打包：读 <项目>\build.json，编译并装配一个可双击运行的产物目录。
# 产物名、game id、dll 清单、输出目录全部来自项目，引擎不写死任何玩法。
#
# 用法：
#   pwsh -File tools\pack-project.ps1 -Project '.\MyProject'
#   pwsh -File tools\pack-project.ps1 -Project '.\MyProject' -OutDir '.\MyProject\dist' -SkipBuild
#   pwsh -File tools\pack-project.ps1 -Project '.\MyProject' -FullBuild
#   pwsh -File tools\pack-project.ps1 -Project '.\MyProject' -NoStrip
#
# 资源收集（默认闭包模式）：
#   以 project.json.main_scene 为唯一根，只复制场景里 Mesh segment 引用到的资产
#   （assets/models/<id>/ 目录或 <id>.obj+.mtl）与 Script path 引用到的脚本，
#   以及主场景本体。asset.json.test_only=true 的资产默认排除；
#   -IncludeTestOnly 强制包含；-AllAssets 恢复 build.json.assets 整目录复制（逃生口）。
#   禁名 unnamed_obj / unnamed_glb / p0i_obj_ 命中且未加 -IncludeTestOnly 直接失败。
#
# 打包前 C# 预检：
#   闭包模式把 main_scene 引用到的 .cs 清单交给
#   target\release\becf.exe --precompile-csharp-list <json>（引擎同一套 csc/harness）；
#   -AllAssets 时改用 --precompile-csharp <项目目录> 全项目加严闸。
#   becf.exe 不存在时降级为存在性/扩展名检查，并在报告标 skipped(no-engine-binary)。
#
# 打包期 C# 编译（正式包不带源码）：
#   staging 内所有 .cs 交给 becf.exe --pack-csharp-list <json> 编成同名 .dll，
#   再把 .bscene 的 `path ...cs` 改成 `...dll`，最后删除 .cs；
#   assert 阶段若仍发现任何 .cs，直接 Fail 'CS_SOURCE_IN_PACKAGE'。
#
# staging + 回滚：
#   先构建到同盘 <out>.__becf_tmp_<pid>；目标已存在时先改名为
#   <out>.__becf_bak_<pid>，全部成功后原子替换并删除备份；任一步失败清理 staging、
#   把备份改回原名。绝不删除无关 dist_*、用户源码或 target\release。
#
# 宿主 dll：
#   -HostDll <绝对路径> 覆盖 dist\mainstream.dll；或在 build.json 写
#   "host_dll": "<相对项目根路径>"。两者都没有时只告警「未注入宿主 dll，本包不可玩」。
#
# 产物：
#   assets_manifest.json  becf.dist-manifest/v1（闭包/排除/dll 哈希）
#   pack_report.json      becf.pack-report/v1（阶段、预检、回滚、清理、错误）
#   stdout 末尾单行 [pack-json] {...}
#
# build.json（放项目根，新建项目时自动生成）：
# {
#   "schema": "becf.build/v1",
#   "name": "我的游戏",
#   "game": "empty",
#   "backend": "gl",
#   "profile": "release",
#   "dlls": ["mainstream.dll", "Secondaryflow.dll", "modelflowpoint.dll", "renderflow.dll", "pyflow.dll"],
#   "assets": ["assets/models", "scenes", "scripts"],
#   "out": "dist",
#   "host_dll": "host/playable-mainstream.dll"
# }
param(
    [Parameter(Mandatory = $true)][string]$Project,
    [string]$OutDir = '',
    # 正式包后端固定 GL（GPU 直显）。允许显式 -Backend vk 出实验包。
    [string]$Backend = 'gl',
    # 注入 mainstream 的特性清单；留空时正式包使用 game_only。
    [string]$Features = '',
    # 强制开发版外壳（含编辑器/项目中心），覆盖 build.json 的 profile。
    [switch]$FullBuild,
    [switch]$SkipBuild,
    [switch]$NoStrip,
    # 闭包模式下强制包含 test_only 资产，并放行禁名（unnamed_*/p0i_obj_）。
    [switch]$IncludeTestOnly,
    # 逃生口：恢复 build.json.assets 整目录复制（旧行为）；同时对全项目 .cs 做加严预检。
    [switch]$AllAssets,
    # 可玩宿主 dll（绝对路径）；复制完引擎产物后覆盖 mainstream.dll。
    [string]$HostDll = '',
    # 引擎构建产物目录（cargo --target-dir）。默认 E:\becf\target_pack，避免正式编译覆盖开发版 target\release。
    # 传 'target' 即恢复旧行为（构建到仓库 target\release）。
    [string]$TargetDir = 'E:\becf\target_pack',
    # C# 编译方式：auto（读 build.json csharp.mode，缺省 il）/ il / native。
    # native 为实验项：当前 PoC 未接入正式包时明确 fallback 到 IL，并在报告记录。
    [string]$CSharpMode = 'auto',
    # BECF 脚本方式：auto（读 build.json becf.mode，缺省 bytecode）/ bytecode / native。
    # native=Cranelift AOT（实验）；未接入时明确 fallback 到字节码。
    [string]$BecfMode = 'auto'
)

if ($null -eq $PSVersionTable.PSVersion -or $PSVersionTable.PSVersion.Major -lt 7) {
    Write-Host '[FAIL] 必须使用 pwsh 7。' -ForegroundColor Red
    exit 1
}

# 闭包收集辅助（只读计算，不复制/删除）。
. (Join-Path $PSScriptRoot 'lib\becf-closure.ps1')

$ErrorActionPreference = 'Stop'
$sw = [System.Diagnostics.Stopwatch]::StartNew()

# ---- 结构化报告（阶段切换时落盘；失败也会写） ----
$packReport = [ordered]@{
    schema       = 'becf.pack-report/v1'
    ok           = $false
    project      = ''
    main_scene   = ''
    stage        = 'init'
    build_dir    = ''
    pyflow       = $null
    script_check = [ordered]@{ status = 'pending'; checked = 0; failed = 0; diagnostics = @(); reason = $null }
    csharp_pack  = [ordered]@{ status = 'pending'; compiled = 0; dlls = @(); sources_removed = 0; reason = $null }
    csharp       = [ordered]@{ requested = 'il'; mode = 'il'; fallback = $false; fallback_reason = $null; aot_bytes = 0; aot_artifact = $null; toolchain = 'csc-il' }
    becf         = [ordered]@{ requested = 'bytecode'; mode = 'bytecode'; fallback = $false; fallback_reason = $null; native_bytes = 0; toolchain = 'bytecode' }
    scripts_pack = [ordered]@{ status = 'pending'; embedded = 0; bytes = 0; entries = @(); scripts_removed = 0; dll = $null; reason = $null }
    audio_bundle = [ordered]@{ status = 'pending'; rel = 'assets'; clips = 0; bytes = 0; sha256 = $null; sources_removed = 0; reason = $null }
    files        = [ordered]@{ count = 0; bytes = 0 }
    closure      = [ordered]@{ policy = 'static'; kept = 0; excluded = 0; models_expected = 0; model_files_expected = 0; models_in_level = 0; models_in_pkg = 0; models_in_pkg_obj = 0; level_file = $null; level_bytes = 0; level_models = 0; level_meshes = 0; level_triangles = 0; unknown_components = @() }
    run_smoke    = [ordered]@{ status = 'pending'; exit = $null; frame_png = $null; frame_json = $null; script_started = 0; script_failed = 0; script_skipped_disabled = 0; script_skipped_inactive = 0; script_failed_reason = ''; language_cs_exec_ok = $false; models_loaded = 0; language = ''; scripts_checked = 0; detail = '' }
    kept         = @()
    excluded     = @()
    dlls         = @()
    staging      = $null
    rollback     = $null
    cleanup      = @()
    elapsed_ms   = 0
    errors       = @()
    # 打包前静态检查告警（当前仅 OVERLAP 穿模）；只记录/打印，不影响 ok 与后续装配。
    warnings     = @()
}
$cleanupLog = New-Object System.Collections.Generic.List[string]
$stageFull = $null
$backupFull = $null
$targetFull = $null
$script:reportStamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$manifestName = "assets_manifest_$($script:reportStamp).json"
$reportName = "pack_report_$($script:reportStamp).json"
# 正式包最小信息暴露：报告/清单一律写到包外 docs\验收\pack-reports，包内不落盘。
$reportDir = 'E:\becf\docs\验收\pack-reports'
New-Item -ItemType Directory -Force -Path $reportDir | Out-Null
# 2026-12-13 全局规则：脚本在打包期编译并内嵌 mainstream.dll，包内不留 scripts/ 与独立脚本 DLL。
$EmbedScripts = $true
$scriptSourceRels = @()
$script:failCode = $null
$script:failFile = $null
$script:failLine = 0

function Set-Stage([string]$name) {
    $packReport.stage = $name
    # 阶段切换只更新内存；落盘仅在 staging 存在时（避免在改名/回滚前创建目标目录）。
    $null = Save-PackReport -Quiet
}

function Add-Cleanup([string]$what) {
    $cleanupLog.Add($what)
    $packReport.cleanup = $cleanupLog.ToArray()
}

function Save-PackReport {
    param([switch]$Quiet)
    $packReport.elapsed_ms = [int]$sw.ElapsedMilliseconds
    $json = $packReport | ConvertTo-Json -Depth 10 -Compress
    # 报告只落包外（含绝对路径/构建细节），包内不生成 pack_report.json。
    $path = Join-Path $reportDir $reportName
    try { $json | Set-Content -LiteralPath $path -Encoding UTF8 }
    catch { if (-not $Quiet) { Write-Host "[WARN] 报告写入失败：$($_.Exception.Message)" -ForegroundColor Yellow } }
    return $json
}

function Emit-PackJson {
    $json = Save-PackReport
    Write-Host "[pack-json] $json"
}

# ── 打包前穿模（AABB 相交）检查 ─────────────────────────────────────────
# 口径（仅静态文本解析，不运行引擎、不做父子变换累积）：
#   * 2D：Collider2D 的 size_x/size_y（缺省 1.0/1.0），中心取实体自身 Transform.pos；
#     offset_x/offset_y 按需求忽略。
#   * 3D：Collider/BoxCollider/SphereCollider/CapsuleCollider 显式给了 radius（球）或
#     size 三元组 / size_x+size_y+size_z（盒）时近似成 AABB；拿不到显式尺寸的实体跳过
#     （不套用引擎默认 1,1,1，避免对裸 Collider 误报）。
#   * 只按实体自身 pos 计算，父节点位移/缩放不累积（日志会注明该近似）。
#   * 仅同维度两两求交（2D-2D、3D-3D）；重叠量取各轴正重叠的最小值，保留两位小数。
function Get-BecfFieldNumber {
    param([string]$Line, [string]$Name)
    $rx = '(?<![A-Za-z0-9_])' + [regex]::Escape($Name) + '\s*[= ]\s*([-+]?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)'
    $m = [regex]::Match($Line, $rx)
    if ($m.Success) { return [double]$m.Groups[1].Value }
    return $null
}

function Get-BecfVec3Pos {
    param([string]$Line)
    # pos x,y,z（z 可缺省，按 0 处理）；只取第一个三元组，后面的 yaw/scale 不影响。
    $m = [regex]::Match($Line, '(?<![A-Za-z0-9_])pos\s+([-+]?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)\s*,\s*([-+]?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)(?:\s*,\s*([-+]?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?))?')
    if (-not $m.Success) { return $null }
    return [pscustomobject]@{
        x = [double]$m.Groups[1].Value
        y = [double]$m.Groups[2].Value
        z = if ($m.Groups[3].Success) { [double]$m.Groups[3].Value } else { 0.0 }
    }
}

# 解析单个 .bscene，返回带 AABB 的碰撞实体列表（2D/3D 各一条记录）。
function Get-BecfSceneColliderEntities {
    param([Parameter(Mandatory)][string]$SceneAbs)

    $entities = New-Object System.Collections.Generic.List[object]
    if (-not (Test-Path -LiteralPath $SceneAbs -PathType Leaf)) { return $entities }

    # 每个 `prefab <name>` 块内 node 下标从 0 重新开始；用 $byId 累积本块节点，
    # 遇到下一个 prefab 头或文件结束时统一落成实体。
    $prefabName = ''
    $byId = $null

    $flushBlock = {
        if ($null -eq $byId) { return }
        # 直接 foreach 枚举字典值集合，避免 @(泛型集合) 在部分宿主上的展开异常。
        foreach ($e in $byId.Values) {
            $display = if ($e.name) { [string]$e.name }
                       elseif ($prefabName) { [string]$prefabName }
                       else { "node$($e.id)" }
            if ($null -ne $e.c2d) {
                $entities.Add([pscustomobject][ordered]@{
                    scene = $SceneAbs; name = $display; dim = '2d'
                    minX = $e.x - $e.c2d.hx; maxX = $e.x + $e.c2d.hx
                    minY = $e.y - $e.c2d.hy; maxY = $e.y + $e.c2d.hy
                })
            }
            if ($null -ne $e.c3d) {
                $entities.Add([pscustomobject][ordered]@{
                    scene = $SceneAbs; name = $display; dim = '3d'
                    minX = $e.x - $e.c3d.hx; maxX = $e.x + $e.c3d.hx
                    minY = $e.y - $e.c3d.hy; maxY = $e.y + $e.c3d.hy
                    minZ = $e.z - $e.c3d.hz; maxZ = $e.z + $e.c3d.hz
                })
            }
        }
    }

    foreach ($line in [System.IO.File]::ReadLines($SceneAbs)) {
        if ($line -match '^\s*prefab\s+(.+?)\s*$') {
            & $flushBlock
            $prefabName = $matches[1].Trim('"').Trim("'")
            $byId = @{}
            continue
        }

        if ($null -eq $byId) {
            # 没有 prefab 头的扁平场景：惰性开一个块。
            $byId = @{}
            $prefabName = ''
        }

        if ($line -match '^\s*node\s+(\d+)\s+("([^"]*)"|''([^'']*)''|(\S+))\s+kind\b') {
            $id = [int]$matches[1]
            $nm = if ($matches[3]) { $matches[3] } elseif ($matches[4]) { $matches[4] } else { $matches[5] }
            if (-not $byId.ContainsKey($id)) {
                $byId[$id] = [pscustomobject]@{ id = $id; name = ''; x = 0.0; y = 0.0; z = 0.0; c2d = $null; c3d = $null }
            }
            if ($nm) { $byId[$id].name = [string]$nm }
            continue
        }

        if ($line -match '^\s*component\s+(\d+)\s+([A-Za-z_]\w*)\b(.*)$') {
            $id = [int]$matches[1]
            $kind = $matches[2]
            $rest = $matches[3]
            if (-not $byId.ContainsKey($id)) {
                $byId[$id] = [pscustomobject]@{ id = $id; name = ''; x = 0.0; y = 0.0; z = 0.0; c2d = $null; c3d = $null }
            }
            $node = $byId[$id]

            if ($kind -eq 'Transform') {
                $p = Get-BecfVec3Pos $rest
                if ($p) { $node.x = $p.x; $node.y = $p.y; $node.z = $p.z }
                continue
            }

            if ($kind -eq 'Collider2D') {
                # 缺省 1.0/1.0（引擎 COLLIDER2D_FIELDS 同口径）；offset_* 按需求忽略。
                $sx = Get-BecfFieldNumber $rest 'size_x'
                $sy = Get-BecfFieldNumber $rest 'size_y'
                if ($null -eq $sx) { $sx = 1.0 }
                if ($null -eq $sy) { $sy = 1.0 }
                $node.c2d = @{ hx = $sx / 2.0; hy = $sy / 2.0 }
                continue
            }

            if ($kind -in @('Collider', 'BoxCollider', 'SphereCollider', 'CapsuleCollider')) {
                $hx = $null; $hy = $null; $hz = $null
                # 1) radius（球）优先：半径即三轴半宽。
                $radius = Get-BecfFieldNumber $rest 'radius'
                if ($null -ne $radius) {
                    $hx = $radius; $hy = $radius; $hz = $radius
                }
                else {
                    # 2) 引擎真实写法：size x,y,z（Vec3 三元组）。
                    $sz = [regex]::Match($rest, '(?<![A-Za-z0-9_])size\s+([-+]?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)\s*,\s*([-+]?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)\s*,\s*([-+]?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)')
                    if ($sz.Success) {
                        $hx = [double]$sz.Groups[1].Value / 2.0
                        $hy = [double]$sz.Groups[2].Value / 2.0
                        $hz = [double]$sz.Groups[3].Value / 2.0
                    }
                    else {
                        # 3) 任务口径：size_x/size_y/size_z（部分缺省轴按 1.0 补；全缺则跳过）。
                        $sx = Get-BecfFieldNumber $rest 'size_x'
                        $sy = Get-BecfFieldNumber $rest 'size_y'
                        $sz3 = Get-BecfFieldNumber $rest 'size_z'
                        if ($null -ne $sx -or $null -ne $sy -or $null -ne $sz3) {
                            if ($null -eq $sx) { $sx = 1.0 }
                            if ($null -eq $sy) { $sy = 1.0 }
                            if ($null -eq $sz3) { $sz3 = 1.0 }
                            $hx = $sx / 2.0; $hy = $sy / 2.0; $hz = $sz3 / 2.0
                        }
                    }
                }
                # 拿不到任何显式尺寸（如裸 `Collider`）→ 跳过，不猜默认值。
                if ($null -ne $hx -and $null -ne $hy -and $null -ne $hz) {
                    $node.c3d = @{ hx = $hx; hy = $hy; hz = $hz }
                }
                continue
            }
        }
    }

    & $flushBlock
    # 用 ToArray() 而非 @($entities)：部分宿主对 List[object] 走 @() 展开会报
    # “Argument types do not match”；ToArray 在所有宿主下都稳定。
    return $entities.ToArray()
}

# 收集主场景 + 闭包内 scenes/*.bscene，逐场景、逐维度两两求交。
# 返回 warning 记录数组（OVERLAP 最多 $MaxWarnings 条，超出追加一条 OVERLAP_TRUNCATED）。
function Invoke-BecfOverlapCheck {
    param(
        [Parameter(Mandatory)][string]$ProjectFull,
        [string]$MainSceneRel,
        $Closure,
        [int]$MaxWarnings = 50
    )

    $sceneAbs = New-Object System.Collections.Generic.List[string]
    $seenScene = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
    $addScene = {
        param([string]$Rel)
        if (-not $Rel) { return }
        $abs = [System.IO.Path]::GetFullPath((Join-Path $ProjectFull ($Rel -replace '/', '\')))
        if ($seenScene.Add($abs) -and (Test-Path -LiteralPath $abs -PathType Leaf)) {
            $sceneAbs.Add($abs)
        }
    }

    & $addScene $MainSceneRel
    if ($Closure) {
        # $Closure.kept 是 List[object]：直接 foreach，不用 @(...) 包裹（宿主展开坑）。
        foreach ($k in $Closure.kept) {
            if ($k.rel -match '(?i)\.bscene$') { & $addScene $k.rel }
        }
    }

    $findings = New-Object System.Collections.Generic.List[object]
    foreach ($scene in $sceneAbs) {
        $ents = @(Get-BecfSceneColliderEntities -SceneAbs $scene)
        foreach ($dim in @('2d', '3d')) {
            $group = @($ents | Where-Object { $_.dim -eq $dim })
            for ($i = 0; $i -lt $group.Count; $i++) {
                for ($j = $i + 1; $j -lt $group.Count; $j++) {
                    $a = $group[$i]
                    $b = $group[$j]
                    $axes = if ($dim -eq '2d') { @('X', 'Y') } else { @('X', 'Y', 'Z') }
                    $minOverlap = [double]::PositiveInfinity
                    $intersects = $true
                    foreach ($ax in $axes) {
                        $ov = [math]::Min($a."max$ax", $b."max$ax") - [math]::Max($a."min$ax", $b."min$ax")
                        if ($ov -le 0.0) { $intersects = $false; break }
                        if ($ov -lt $minOverlap) { $minOverlap = $ov }
                    }
                    if (-not $intersects) { continue }

                    $overlapRounded = [math]::Round($minOverlap, 2, [System.MidpointRounding]::AwayFromZero)
                    $overlapText = '{0:F2}' -f $overlapRounded
                    # 严格格式：overlap=0.32m（m 前无空格）；${overlapText} 防止变量名吞掉 m。
                    $detail = "实体 $($a.name) 与 $($b.name) 穿模 overlap=${overlapText}m"
                    $findings.Add([pscustomobject][ordered]@{
                        code       = 'OVERLAP'
                        entities   = @($a.name, $b.name)
                        overlap_m  = $overlapRounded
                        detail     = $detail
                    })
                }
            }
        }
    }

    $warnings = New-Object System.Collections.Generic.List[object]
    $shown = @($findings | Select-Object -First $MaxWarnings)
    foreach ($f in $shown) {
        # 严格格式：WARN 实体 A 与 B 穿模 overlap=0.32m（不带 [WARN] 前缀，便于 grep）。
        Write-Host ("WARN {0}" -f $f.detail) -ForegroundColor Yellow
        $warnings.Add($f)
    }
    if ($findings.Count -gt $MaxWarnings) {
        $truncDetail = "穿模警告共 $($findings.Count) 对，超过上限 $MaxWarnings，仅保留前 $MaxWarnings 条"
        $trunc = [pscustomobject][ordered]@{
            code       = 'OVERLAP_TRUNCATED'
            entities   = @()
            overlap_m  = $null
            detail     = $truncDetail
        }
        $warnings.Add($trunc)
        Write-Host "[WARN] OVERLAP_TRUNCATED $truncDetail" -ForegroundColor Yellow
    }

    # ToArray() 避免 @(泛型 List) 在部分宿主上的展开异常；调用侧再包 @() 也安全。
    return $warnings.ToArray()
}

# ── 最小信息暴露（MINIMAL_EXPOSURE）───────────────────────────────────────
# 正式包不带构建机路径、用户名、临时目录、调试文件、逐文件报告。二进制里
# 的 panic location / registry 路径用等长替换抹掉（不改 PE 结构、不改偏移）。
$script:SensitiveLiterals = @(
    'E:\becf', 'E:/becf', 'E:\cargo', 'E:/cargo', 'E:\rustup', 'E:/rustup',
    'C:\Users', 'C:/Users', 'Administrator', '__becf_tmp_',
    'target\release', 'target/debug', 'target/release', '/rustc/', '/home/',
    'becf-smoke-', 'cargo\registry', 'rustc\library'
)
$script:ForbiddenNamePatterns = @(
    '*.pdb', '*.lib', '*.exp', '*.map', '*.d', '*.obj', '*.ilk', '*.idb',
    '*.ipdb', '*.pyc', '*.pyo', '*.rlib', '*.rmeta', '*.dSYM',
    'pack_report*.json', 'assets_manifest*.json', '*pack_report.failed.json',
    '*strip-project*.json', '*.dep-info', '*.fingerprint'
)
$script:RedactPairs = @(
    @('C:\Users\Administrator', '<user>'),
    @('C:\Users', '<user>'),
    @('Administrator', '<user>'),
    @('E:\becf', '<root>'),
    @('E:/becf', '<root>'),
    @('E:\cargo', '<cargo>'),
    @('E:/cargo', '<cargo>'),
    @('E:\rustup', '<rustup>'),
    @('E:/rustup', '<rustup>'),
    @('target\release', 'build'),
    @('target/release', 'build'),
    @('target/debug', 'build'),
    @('AppData', '<data>'),
    @('__becf_tmp_', '_tmp_'),
    @('/rustc/', '/<std>/'),
    @('/home/', '/<home>/'),
    # 2026-12-15：`cargo\registry` / `rustc\library` 是 Rust 标准库 panic 文案里的**相对**字面量
    # （不含盘符/用户名），但仍在 SensitiveLiterals 里要求 0 命中。以前只列进清单、
    # 没给等长替换，导致任何 Rust 构建的 mainstream.dll 都被 MINIMAL_EXPOSURE 拦死
    # （2D 项目因此永远打不出包）。这里补等长替换（只改末位字母，不改变长度/偏移）：
    #   cargo\registry → cargo\registrx ；rustc\library → rustc\librarx
    @('cargo\registry', 'cargo\registrx'),
    @('rustc\library', 'rustc\librarx')
)

function Replace-FixedLength([string]$text, [string]$needle, [string]$replacement) {
    if ([string]::IsNullOrEmpty($text) -or [string]::IsNullOrEmpty($needle)) { return $text }
    if ($text.IndexOf($needle, [StringComparison]::OrdinalIgnoreCase) -lt 0) { return $text }
    $r = $replacement
    if ($r.Length -lt $needle.Length) { $r = $r + (' ' * ($needle.Length - $r.Length)) }
    elseif ($r.Length -gt $needle.Length) { $r = $r.Substring(0, $needle.Length) }
    $sb = New-Object System.Text.StringBuilder
    $at = 0
    while ($at -lt $text.Length) {
        $i = $text.IndexOf($needle, $at, [StringComparison]::OrdinalIgnoreCase)
        if ($i -lt 0) { [void]$sb.Append($text, $at, $text.Length - $at); break }
        [void]$sb.Append($text, $at, $i - $at)
        [void]$sb.Append($r)
        $at = $i + $needle.Length
    }
    return $sb.ToString()
}

function Remove-SensitiveBuildPaths([string]$root) {
    $changed = @()
    $latin1 = [Text.Encoding]::GetEncoding(28591)
    foreach ($f in @(Get-ChildItem -LiteralPath $root -Recurse -File -Force -ErrorAction SilentlyContinue)) {
        # level / assets 有内部 CRC，不能改字节；它们只参与扫描。
        if ($f.Name -eq 'assets' -or $f.Extension -eq '.level') { continue }
        $bytes = [IO.File]::ReadAllBytes($f.FullName)
        $origLen = $bytes.Length
        $did = $false

        $ascii = $latin1.GetString($bytes)
        $newAscii = $ascii
        foreach ($pair in $script:RedactPairs) {
            $needle = [string]$pair[0]
            $r = [string]$pair[1]
            if ($r.Length -lt $needle.Length) { $r = $r + (' ' * ($needle.Length - $r.Length)) }
            elseif ($r.Length -gt $needle.Length) { $r = $r.Substring(0, $needle.Length) }
            if ($newAscii.IndexOf($needle, [StringComparison]::Ordinal) -ge 0) {
                $newAscii = $newAscii.Replace($needle, $r)
                $did = $true
            }
        }
        if ($newAscii -ne $ascii) { $bytes = $latin1.GetBytes($newAscii) }

        if (($bytes.Length % 2) -eq 0) {
            $uni = [Text.Encoding]::Unicode.GetString($bytes)
            $newUni = $uni
            foreach ($pair in $script:RedactPairs) {
                $needle = [string]$pair[0]
                $r = [string]$pair[1]
                if ($r.Length -lt $needle.Length) { $r = $r + (' ' * ($needle.Length - $r.Length)) }
                elseif ($r.Length -gt $needle.Length) { $r = $r.Substring(0, $needle.Length) }
                if ($newUni.IndexOf($needle, [StringComparison]::Ordinal) -ge 0) {
                    $newUni = $newUni.Replace($needle, $r)
                    $did = $true
                }
            }
            if ($newUni -ne $uni) {
                $ub = [Text.Encoding]::Unicode.GetBytes($newUni)
                if ($ub.Length -eq $bytes.Length) { $bytes = $ub }
            }
        }
        if ($did -and $bytes.Length -eq $origLen) {
            [IO.File]::WriteAllBytes($f.FullName, $bytes)
            $changed += $f.Name
        }
    }
    return $changed
}

function Invoke-MinimalExposureScan([string]$root) {
    $hits = New-Object System.Collections.Generic.List[object]
    $forbidden = New-Object System.Collections.Generic.List[string]
    $files = @(Get-ChildItem -LiteralPath $root -Recurse -File -Force -ErrorAction SilentlyContinue)
    foreach ($f in $files) {
        foreach ($pat in $script:ForbiddenNamePatterns) {
            if ($f.Name -like $pat -or $f.FullName -like "*$pat") {
                $forbidden.Add($f.FullName.Substring($root.Length).TrimStart('\'))
                break
            }
        }
        if ($f.Length -gt 32MB) { continue }
        $bytes = [IO.File]::ReadAllBytes($f.FullName)
        $ascii = [Text.Encoding]::GetEncoding(28591).GetString($bytes)
        $uni = if (($bytes.Length % 2) -eq 0) { [Text.Encoding]::Unicode.GetString($bytes) } else { '' }
        foreach ($lit in $script:SensitiveLiterals) {
            if ($ascii.IndexOf($lit, [StringComparison]::OrdinalIgnoreCase) -ge 0 -or
                ($uni -ne '' -and $uni.IndexOf($lit, [StringComparison]::OrdinalIgnoreCase) -ge 0)) {
                $hits.Add([ordered]@{ file = $f.FullName.Substring($root.Length).TrimStart('\'); literal = $lit })
            }
        }
    }
    $ok = ($hits.Count -eq 0 -and $forbidden.Count -eq 0)
    $scanStatus = 'failed'
    if ($ok) { $scanStatus = 'ok' }
    return [ordered]@{
        status    = $scanStatus
        scanned   = @($files).Count
        hits      = $hits.ToArray()
        hit_count = $hits.Count
        forbidden = $forbidden.ToArray()
        forbidden_count = $forbidden.Count
        patterns  = @($script:SensitiveLiterals)
        retained  = @('game.release', 'backend.txt', 'main_scene', 'scripts/plane.cs（逻辑键，非绝对路径）')
        removed   = @('pack_report.json', 'assets_manifest.json', '绝对路径/用户名/临时目录字面量', '*.pdb/*.lib/*.exp/*.map/*.d/*.obj/*.pyc')
    }
}

function Fail([string]$msg, [string]$code = 'PACK_FAIL') {
    $caller = (Get-PSCallStack)[1]
    # throw 字符串时 catch 拿到的是 RuntimeException；调用点信息存脚本作用域供报告使用。
    $script:failCode = $code
    $script:failFile = if ($caller -and $caller.ScriptName) { $caller.ScriptName } else { $PSCommandPath }
    $script:failLine = if ($caller) { $caller.ScriptLineNumber } else { 0 }
    throw $msg
}

function Read-TextAuto([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return '' }
    $bytes = [System.IO.File]::ReadAllBytes($path)
    try {
        return [System.Text.UTF8Encoding]::new($false, $true).GetString($bytes)
    }
    catch {
        try { return [System.Text.Encoding]::GetEncoding(936).GetString($bytes) }
        catch { return [System.Text.Encoding]::UTF8.GetString($bytes) }
    }
}

function Get-Sha256([string]$path) {
    return (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
}

try {
    $root = Split-Path -Parent $PSScriptRoot
    Set-Location $root

    # 构建目录：默认独立 target_pack，正式编译不碰开发版 target\release。
    if (-not [System.IO.Path]::IsPathRooted($TargetDir)) { $TargetDir = Join-Path $root $TargetDir }
    $targetDirFull = [System.IO.Path]::GetFullPath($TargetDir).TrimEnd('\')
    $relDir = Join-Path $targetDirFull 'release'
    $packReport.build_dir = $targetDirFull
    Write-Host "[INFO] 构建目录：$targetDirFull" -ForegroundColor DarkGray

    # 兼容调用方未设 [Environment]::CurrentDirectory：相对 -Project 相对脚本根解析。
    if (-not [System.IO.Path]::IsPathRooted($Project)) {
        $Project = Join-Path $root $Project
    }
    $projFull = [System.IO.Path]::GetFullPath($Project).TrimEnd('\')
    if (-not (Test-Path -LiteralPath $projFull)) { Fail "项目目录不存在：$projFull" }
    if (-not (Test-Path -LiteralPath (Join-Path $projFull 'project.json'))) {
        Fail "$projFull 没有 project.json，不是有效 BECF 项目"
    }
    $packReport.project = $projFull

    # ---- 1. 读项目清单 + 构建配置 ----
    Set-Stage 'read-config'
    $projFile = Join-Path $projFull 'project.json'
    try { $projMeta = Get-Content -LiteralPath $projFile -Raw -Encoding UTF8 | ConvertFrom-Json }
    catch { Fail "project.json 解析失败：$($_.Exception.Message)" 'CONFIG_JSON' }
    $mainScene = if ($projMeta.main_scene) { ([string]$projMeta.main_scene).Replace('\', '/') } else { '' }
    $packReport.main_scene = $mainScene

    $buildFile = Join-Path $projFull 'build.json'
    if (Test-Path -LiteralPath $buildFile) {
        try { $b = Get-Content -LiteralPath $buildFile -Raw -Encoding UTF8 | ConvertFrom-Json }
        catch { Fail "build.json 解析失败：$($_.Exception.Message)" 'CONFIG_JSON' }
    }
    else {
        Write-Host '[WARN] 项目没有 build.json，按 project.json 兜底（name/template/backend）' -ForegroundColor Yellow
        $b = [pscustomobject]@{
            name = $projMeta.name; game = $projMeta.template; backend = $projMeta.backend
            profile = 'full'; dlls = @('mainstream.dll', 'Secondaryflow.dll', 'modelflowpoint.dll', 'renderflow.dll'); out = 'dist'
        }
    }

    # 尽早解析输出目录，使 read-config 阶段的失败也能把 pack_report.json 写进目标。
    if (-not $OutDir) {
        $rel = if ($b.out) { $b.out } else { 'dist' }
        # build.json 的 out 允许是绝对路径（如 E:\becf\dist\xxx）；
        # 只有相对路径才拼到项目根，避免 Join-Path 把盘符当目录段拼出非法路径。
        $OutDir = if ([System.IO.Path]::IsPathRooted($rel)) { $rel } else { Join-Path $projFull $rel }
    }
    $targetFull = [System.IO.Path]::GetFullPath($OutDir).TrimEnd('\')

    $name = if ($b.name) { $b.name.Trim() } else { Split-Path -Leaf $projFull }
    $gameId = if ($b.game) { $b.game.Trim().ToLower() } else { 'empty' }
    $backend = if ($PSBoundParameters.ContainsKey('Backend')) { $Backend.Trim().ToLower() }
               elseif ($b.backend) { $b.backend.Trim().ToLower() }
               else { 'gl' }
    if ($backend -notin @('gl', 'vk')) { Fail "正式包后端只能是 gl/vk（默认 gl），实际：$backend" 'BACKEND' }
    $profile = if ($b.profile) { $b.profile.Trim().ToLower() } else { 'release' }
    if ($FullBuild) { $profile = 'full' }
    $dlls = if ($b.dlls) { @($b.dlls) } else { @('mainstream.dll', 'Secondaryflow.dll', 'modelflowpoint.dll', 'renderflow.dll') }
    # build.json 声明的资源（相对项目根）。闭包模式仅用于顶层白名单/清理；
    # -AllAssets 时按这些声明整目录复制。
    $assets = if ($b.assets) { @($b.assets) } else { @() }
    if ($profile -notin @('release', 'full')) { Fail "build.json profile 只能是 release/full，实际：$profile" 'CONFIG' }

    # ---- C# 编译方式（IL 默认；native 实验，开发包强制 IL）----
    $csRequested = 'il'
    if ($PSBoundParameters.ContainsKey('CSharpMode') -and $CSharpMode -and $CSharpMode.Trim().ToLower() -ne 'auto') {
        $csRequested = $CSharpMode.Trim().ToLower()
    }
    elseif ($b.csharp -and $b.csharp.mode) {
        $csRequested = ([string]$b.csharp.mode).Trim().ToLower()
    }
    if ($csRequested -in @('aot', 'nativeaot', '机器码')) { $csRequested = 'native' }
    if ($csRequested -notin @('il', 'native')) {
        Fail "C# 编译方式只能是 il/native（build.json csharp.mode 或 -CSharpMode），实际：$csRequested" 'CSHARP_MODE'
    }
    $csEffective = $csRequested
    $csFallback = $false
    $csFallbackReason = $null
    if ($profile -eq 'full' -and $csRequested -eq 'native') {
        $csEffective = 'il'
        $csFallback = $true
        $csFallbackReason = '开发包固定 IL：编辑器/热重载依赖 Assembly.Load 动态加载'
    }
    elseif ($csRequested -eq 'native') {
        # PoC 阶段的独立原生 DLL 尚未嵌入 mainstream.dll；不允许用 sidecar 冒充正式包。
        $csEffective = 'il'
        $csFallback = $true
        $csFallbackReason = 'NativeAOT PoC 尚未接入 mainstream.dll 内嵌管线，本次回退 IL（独立 PoC 见 docs/验收/csharp-nativeaot-poc-20261213）'
    }
    $packReport.csharp.requested = $csRequested
    $packReport.csharp.mode = $csEffective
    $packReport.csharp.fallback = $csFallback
    $packReport.csharp.fallback_reason = $csFallbackReason
    $packReport.csharp.toolchain = if ($csEffective -eq 'native') { 'nativeaot' } else { 'csc-il' }
    if ($csFallback) {
        Write-Host "[WARN] C# 方式 requested=$csRequested → effective=$csEffective：$csFallbackReason" -ForegroundColor Yellow
    }
    else {
        Write-Host "[INFO] C# 编译方式：$csEffective" -ForegroundColor DarkGray
    }

    # ---- BECF 编译方式（bytecode 默认；native=Cranelift AOT 实验，开发包强制 bytecode）----
    $becfRequested = 'bytecode'
    if ($PSBoundParameters.ContainsKey('BecfMode') -and $BecfMode -and $BecfMode.Trim().ToLower() -ne 'auto') {
        $becfRequested = $BecfMode.Trim().ToLower()
    }
    elseif ($b.becf -and $b.becf.mode) {
        $becfRequested = ([string]$b.becf.mode).Trim().ToLower()
    }
    if ($becfRequested -in @('aot', 'nativeaot', '机器码')) { $becfRequested = 'native' }
    if ($becfRequested -notin @('bytecode', 'native')) {
        Fail "BECF 编译方式只能是 bytecode/native（build.json becf.mode 或 -BecfMode），实际：$becfRequested" 'BECF_MODE'
    }
    $becfEffective = $becfRequested
    $becfFallback = $false
    $becfFallbackReason = $null
    if ($profile -eq 'full' -and $becfRequested -eq 'native') {
        $becfEffective = 'bytecode'
        $becfFallback = $true
        $becfFallbackReason = '开发包固定字节码：编辑器热重载/动态脚本依赖字节码加载'
    }
    elseif ($becfRequested -eq 'native') {
        $becfEffective = 'bytecode'
        $becfFallback = $true
        $becfFallbackReason = 'Cranelift AOT 尚未接入 BECF 正式包管线，本次回退字节码（PoC 独立里程碑）'
    }
    $packReport.becf.requested = $becfRequested
    $packReport.becf.mode = $becfEffective
    $packReport.becf.fallback = $becfFallback
    $packReport.becf.fallback_reason = $becfFallbackReason
    $packReport.becf.toolchain = if ($becfEffective -eq 'native') { 'cranelift-aot' } else { 'bytecode' }
    if ($becfFallback) {
        Write-Host "[WARN] BECF 方式 requested=$becfRequested → effective=$becfEffective：$becfFallbackReason" -ForegroundColor Yellow
    }
    else {
        Write-Host "[INFO] BECF 编译方式：$becfEffective" -ForegroundColor DarkGray
    }

    $exeName = "$name.exe"
    Write-Host "[0/6] 项目=$projFull  产物=$exeName  game=$gameId  backend=$backend  profile=$profile" -ForegroundColor Cyan

    # ---- 1.5 闭包收集（默认）或旧整目录模式（-AllAssets 逃生口） ----
    Set-Stage 'closure'
    $closure = $null
    $closureTops = @()
    $manifestKept = @()
    $manifestExcluded = @()
    if (-not $AllAssets) {
        if (-not $mainScene) {
            Fail "project.json 缺少 main_scene，无法按引用闭包收集（或显式加 -AllAssets 走旧整目录复制）" 'NO_MAIN_SCENE'
        }
        Write-Host "[INFO] 闭包收集：main_scene=$mainScene" -ForegroundColor DarkGray
        try {
            $closure = Get-BecfSceneClosure -ProjectFull $projFull -MainSceneRel $mainScene -IncludeTestOnly:$IncludeTestOnly
        }
        catch { Fail "闭包解析异常：$($_.Exception.Message)" 'CLOSURE' }

        if ($closure.missing.Count -gt 0) {
            foreach ($m in $closure.missing) { Write-Host "  [MISSING] $m" -ForegroundColor Red }
            Fail "main_scene 闭包不完整（见上方 MISSING）；确认资源已导入，或加 -AllAssets 走旧整目录复制" 'CLOSURE_MISSING'
        }

        foreach ($e in $closure.excluded) {
            Write-Host ("  [EXCLUDE] {0}  {1}  {2:N0} B（{3}）" -f $e.id, $e.rel, $e.bytes, $e.reason) -ForegroundColor Yellow
            $manifestExcluded += [pscustomobject][ordered]@{
                id = $e.id; rel = $e.rel; bytes = [int64]$e.bytes; reason = $e.reason
            }
        }
        foreach ($w in $closure.warnings) { Write-Host "  [WARN] $w" -ForegroundColor Yellow }

        # 未知组件（新 ComponentKind）策略：不带资源引用的只告警并记账；带资源引用
        # （字段里出现 assets/ 或已知资产扩展名）一律硬失败并给 文件:行:字段。
        if ($closure.unknown_components.Count -gt 0) {
            foreach ($u in $closure.unknown_components) {
                Write-Host ("  [UNKNOWN-COMP] {0}" -f $u) -ForegroundColor Yellow
            }
            $packReport.closure.unknown_components = @($closure.unknown_components)
        }
        if ($closure.unknown_asset_refs.Count -gt 0) {
            foreach ($u in $closure.unknown_asset_refs) { Write-Host "  [UNKNOWN-REF] $u" -ForegroundColor Red }
            Fail ("场景里出现闭包不认识的组件资源引用（拒绝静默丢弃）：" + ($closure.unknown_asset_refs -join '；')) 'UNKNOWN_COMPONENT_ASSET'
        }

        $packReport.closure.policy = [string]$closure.closure_policy
        $packReport.closure.kept = $closure.kept.Count
        $packReport.closure.excluded = $closure.excluded.Count
        if ($closure.closure_policy -eq 'runtime-spawn') {
            Write-Host ("  [POLICY] 运行期 spawn/set_mesh 兜底：assets/models 全量纳入（{0} 个模型条目）" -f ($closure.kept | Where-Object { $_.rel -like 'assets/models/*' }).Count) -ForegroundColor Cyan
        }

        $closureTops = @($closure.kept | ForEach-Object { ($_.rel -split '[\\/]')[0] } | Select-Object -Unique)
        $keptBytes = ($closure.kept | Measure-Object -Property bytes -Sum).Sum
        Write-Host ("  [OK] 闭包 {0} 项，合计 {1:N1} KiB；排除 {2} 项" -f $closure.kept.Count, ($keptBytes / 1KB), $closure.excluded.Count) -ForegroundColor Green

        # 清单条目：kind / id / rel / bytes；音频额外记 sha256（包内可行 sha 校验）。
        $manifestKept = @($closure.kept | ForEach-Object {
            $entry = [ordered]@{ kind = $_.kind; id = $_.id; rel = $_.rel; bytes = [int64]$_.bytes }
            if ($_.kind -eq 'audio-file') {
                $entry.sha256 = Get-Sha256 $_.src
            }
            elseif ($_.kind -eq 'audio') {
                $srcRel = $_.source
                if ($srcRel) {
                    $abs = Join-Path $projFull ($srcRel -replace '/', '\')
                    if (Test-Path -LiteralPath $abs -PathType Leaf) { $entry.sha256 = Get-Sha256 $abs }
                    else { Fail "音频资产 $($_.id) 的源文件缺失：$srcRel" 'AUDIO_MISSING' }
                }
                else { Fail "音频资产 $($_.id) 的 asset.json 没记录 source.file" 'AUDIO_MISSING' }
            }
            [pscustomobject]$entry
        })
    }
    else {
        Write-Host '[WARN] -AllAssets：恢复 build.json.assets 整目录复制（旧行为）；test_only 不做过滤' -ForegroundColor Yellow
    }

    # ---- 1.55 打包前穿模（AABB 相交）警告：只记录/打印，绝不阻断打包 ----
    # 闭包/场景解析已完成、staging 尚未装配；主场景与闭包内 scenes/*.bscene 都扫。
    Set-Stage 'overlap-check'
    Write-Host '[INFO] 穿模检查：按实体自身 Transform.pos 与碰撞尺寸求 AABB（不做父子位移/缩放累积）' -ForegroundColor DarkGray
    $packReport.warnings = @(Invoke-BecfOverlapCheck -ProjectFull $projFull -MainSceneRel $mainScene -Closure $closure)
    if ($packReport.warnings.Count -gt 0) {
        Write-Host ("  [WARN] 穿模检查：{0} 条告警（仅记录到 packReport.warnings，不阻断打包）" -f $packReport.warnings.Count) -ForegroundColor Yellow
    }
    else {
        Write-Host '  [OK] 穿模检查：未发现 AABB 相交的碰撞体' -ForegroundColor DarkGray
    }

    # ---- 1.6 宿主 dll 解析（-HostDll 优先，其次 build.json host_dll） ----
    Set-Stage 'host-resolve'
    $hostDllSrc = ''
    if ($HostDll) {
        if (-not [System.IO.Path]::IsPathRooted($HostDll)) { $HostDll = Join-Path $root $HostDll }
        $hostDllSrc = [System.IO.Path]::GetFullPath($HostDll)
        if (-not (Test-Path -LiteralPath $hostDllSrc -PathType Leaf)) { Fail "-HostDll 不存在：$hostDllSrc" 'HOST_DLL' }
    }
    elseif ($b.host_dll) {
        $hostRel = [string]$b.host_dll
        $hostDllSrc = Join-Path $projFull ($hostRel -replace '/', '\')
        if (-not (Test-Path -LiteralPath $hostDllSrc -PathType Leaf)) {
            Fail "build.json host_dll 指向的文件不存在：$hostRel" 'HOST_DLL'
        }
    }
    if ($hostDllSrc) {
        Write-Host "[INFO] 宿主 dll：$hostDllSrc（复制引擎产物后覆盖 mainstream.dll）" -ForegroundColor DarkGray
        # 旧宿主门槛（反例 2026-12-13）：飞机大战包内宿主 16:44 构建、引擎 17:09 才加
        # `AudioSource` C# 类；pack 时 csc 预检用新引擎（通过），运行期用包内旧宿主
        # （CS0246 失败）→ 出现「ok=true 但包不可运行」。
        # 判据 1（粗）：宿主比本轮引擎 dll 旧 10 分钟以上 → 明显不是同一轮构建。
        # 判据 2（准）：宿主缺了引擎已有的 C# API 标记（例如新加的 AudioSource 类）→
        #   预检用新引擎能过、运行期用旧宿主编译失败（2026-12-13 飞机大战反例）。
        # 判据 2 与源码时间无关，不会被并发编辑误伤。
        $engineMs = Join-Path $relDir 'mainstream.dll'
        if (Test-Path -LiteralPath $engineMs) {
            $engineTime = (Get-Item -LiteralPath $engineMs).LastWriteTime
            $hostTime = (Get-Item -LiteralPath $hostDllSrc).LastWriteTime
            if ($hostTime -lt $engineTime.AddMinutes(-10)) {
                Fail ("宿主 dll 明显早于本轮引擎 dll：宿主 {0}（{1}），引擎 {2}（{3}）。先在项目 art/host 重建宿主再打包" -f `
                        $hostDllSrc, $hostTime.ToString('yyyy-MM-dd HH:mm:ss'), $engineMs, $engineTime.ToString('yyyy-MM-dd HH:mm:ss')) 'HOST_STALE'
            }
            $apiMarkers = @(
                'class GameObject', 'class ComponentRef', 'class AudioSource', 'class AudioListener',
                'class Rigidbody', 'class BoxCollider', 'audio_play_oneshot', 'physics_character_move'
            )
            $engineText = [System.Text.Encoding]::UTF8.GetString([System.IO.File]::ReadAllBytes($engineMs))
            $hostText = [System.Text.Encoding]::UTF8.GetString([System.IO.File]::ReadAllBytes($hostDllSrc))
            $apiMissing = @($apiMarkers | Where-Object { $engineText.Contains($_) -and -not $hostText.Contains($_) })
            if ($apiMissing.Count -gt 0) {
                Fail ("宿主 dll 的 C# 脚本 API 落后于引擎（缺标记：{0}）。预检用引擎能过、运行期用宿主会编译失败，先在项目 art/host 重建宿主" -f ($apiMissing -join '、')) 'HOST_STALE'
            }
        }
    }
    else {
        Write-Host '[WARN] 未注入宿主 dll，本包不可玩（既未传 -HostDll，build.json 也无 host_dll）' -ForegroundColor Yellow
    }

    # ---- 2. 编译 ----
    Set-Stage 'build'
    if (-not $SkipBuild) {
        Write-Host '[1/6] cargo +nightly build --release（含指纹剥离口径）' -ForegroundColor Cyan
        $remapArgs = @(
            "--remap-path-prefix=$root=src",
            "--remap-path-prefix=$($root.Replace('\','/'))=src"
        )
        $env:RUSTFLAGS = (@($env:RUSTFLAGS) + $remapArgs + @('-Zlocation-detail=none') |
            Where-Object { $_ }) -join ' '
        $nv = (& rustc +nightly -V 2>&1) -join ' '
        if ($nv -notmatch 'nightly') { Fail "要求 nightly 工具链，请先执行 rustup toolchain install nightly；实际：$nv" 'TOOLCHAIN' }
        Write-Host "[INFO] $nv" -ForegroundColor DarkGray

        & cargo +nightly build --release --target-dir $targetDirFull -p becf -p secondaryflow -p modelflowpoint -p renderflow -p becf-assets -p becf-script
        if ($LASTEXITCODE -ne 0) { Fail 'cargo build（loader/模块 dll/打包工具）失败' 'BUILD' }
        if ($profile -eq 'release') {
            $feat = if ($Features.Trim()) { $Features.Trim() } else { 'game_only' }
            Write-Host "[INFO] mainstream 特性：$feat" -ForegroundColor DarkGray
            & cargo +nightly build --release --target-dir $targetDirFull -p mainstream --no-default-features --features $feat
            if ($LASTEXITCODE -ne 0) { Fail 'cargo build（mainstream game_only）失败' 'BUILD' }
        }
        else {
            & cargo +nightly build --release --target-dir $targetDirFull -p mainstream
            if ($LASTEXITCODE -ne 0) { Fail 'cargo build（mainstream）失败' 'BUILD' }
        }
    }
    else {
        Write-Host '[1/6] -SkipBuild：跳过编译' -ForegroundColor Yellow
    }

    $required = @('becf.exe', 'mainstream.dll', 'Secondaryflow.dll', 'modelflowpoint.dll', 'renderflow.dll', 'bfasset.exe', 'bfpack.exe') |
        ForEach-Object { Join-Path $relDir $_ }
    foreach ($f in $required) { if (-not (Test-Path -LiteralPath $f)) { Fail "缺少产物 $f" 'ARTIFACT' } }

    # ---- 2.1 pyflow.dll：独立 workspace 的固定预编译件（正式包必须带，不随本轮 cargo 图） ----
    # crates\pyflow 是 `[workspace]` 独立子工程（静态 CPython 3.11 + 冻结 stdlib），
    # 不在仓库根 workspace 的 -p 列表里，因此 target_pack 里不会有；按固定位置取预编译件。
    if (@($dlls) -contains 'pyflow.dll') {
        $pyDst = Join-Path $relDir 'pyflow.dll'
        # 固定使用 crates\pyflow 的预编译自包含件。target 目录里可能被旧的
        # 代理版 pyflow.dll 污染（只做转发、运行时另找 python311.dll），
        # 正式包不能带那种；预编译件内嵌解释器，按用户固定口径单独携带。
        $pyPre = Join-Path $root 'crates\pyflow\target\release\pyflow.dll'
        if (Test-Path -LiteralPath $pyPre) {
            Copy-Item -LiteralPath $pyPre -Destination $pyDst -Force
            $pySrc = $pyPre
            Write-Host "[PYFLOW] 预编译自包含件 → $pyDst（不依赖 target 内的代理版）" -ForegroundColor DarkGray
        }
        elseif (Test-Path -LiteralPath $pyDst) {
            $pySrc = $pyDst
            Write-Host "[PYFLOW] 使用构建目录内的 pyflow.dll：$pyDst" -ForegroundColor DarkGray
        }
        else {
            Fail "缺少 pyflow.dll：既不在 $relDir，也没有预编译件 $pyPre（正式包固定带 pyflow.dll）" 'PYFLOW'
        }
        $packReport.pyflow = [ordered]@{
            source = $pySrc
            sha256 = (Get-Sha256 $pySrc)
            bytes  = (Get-Item -LiteralPath $pySrc).Length
        }
    }

    # 正式版必须确认 mainstream 不含编辑器界面字样。
    if ($profile -eq 'release') {
        $msDll = Join-Path $relDir 'mainstream.dll'
        $bytes = [System.IO.File]::ReadAllBytes($msDll)
        $u8 = [System.Text.Encoding]::UTF8.GetString($bytes)
        $u16 = [System.Text.Encoding]::Unicode.GetString($bytes)
        if ($u8.Contains('项目中心') -or $u16.Contains('项目中心')) {
            Fail "$msDll 是开发版（含项目中心代码）。去掉 -SkipBuild 重新编译。" 'EDITOR_DLL'
        }
    }

    # ---- 2.5 打包前 C# 预检（引擎 harness，与运行时同一套 csc/缓存） ----
    Set-Stage 'script-check'
    $becfExe = Join-Path $relDir 'becf.exe'
    $scStatus = 'ok'
    $scChecked = 0
    $scFailed = 0
    $scDiag = New-Object System.Collections.Generic.List[string]
    $scReason = $null
    $csErrors = New-Object System.Collections.Generic.List[object]
    $precheckFail = $null

    $csRelFiles = @()
    if (-not $AllAssets -and $closure) {
        $csRelFiles = @($closure.scripts | Where-Object { $_ -match '\.cs$' })
    }

    if (-not (Test-Path -LiteralPath $becfExe -PathType Leaf)) {
        $scStatus = 'skipped(no-engine-binary)'
        $scReason = "$relDir\becf.exe 不存在（-SkipBuild 且未编过）；仅做存在性/扩展名检查，未做真实编译。"
        Write-Host "[WARN] $scReason" -ForegroundColor Yellow
        foreach ($rel in $csRelFiles) {
            $abs = Join-Path $projFull ($rel -replace '/', '\')
            $scChecked++
            if (-not (Test-Path -LiteralPath $abs -PathType Leaf)) {
                $scFailed++
                $line = "[csharp-precheck] ERR  $abs : 脚本不存在（闭包引用悬空）"
                $scDiag.Add($line)
                Write-Host "  $line" -ForegroundColor Red
                $csErrors.Add([pscustomobject]@{ file = $rel; line = 0; col = 0; code = 'MISSING'; message = '脚本不存在（闭包引用悬空）' })
            }
        }
        if ($scFailed -gt 0) {
            $precheckFail = @{ msg = "预检降级模式下发现 $scFailed 个缺失脚本（见诊断）"; code = 'CS_MISSING' }
        }
    }
    else {
        $tmpDir = Join-Path $env:TEMP ("becf-cscheck-{0}-{1}" -f $PID, (Get-Random))
        New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
        $listJson = Join-Path $tmpDir 'list.json'
        $outFile = Join-Path $tmpDir 'stdout.txt'
        $errFile = Join-Path $tmpDir 'stderr.txt'
        try {
            $argList = @()
            if ($AllAssets) {
                # 全项目加严闸：引擎在“一个 .cs 都没有”时会 exit 2，先判空避免误伤。
                $hasAnyCs = $false
                try {
                    $hasAnyCs = [bool](Get-ChildItem -LiteralPath $projFull -Recurse -File -Filter '*.cs' -ErrorAction SilentlyContinue |
                        Where-Object { $_.FullName -notmatch '\\(target|dist[^\\]*|\.git)(\\|$)' } | Select-Object -First 1)
                }
                catch { $hasAnyCs = $false }
                if ($hasAnyCs) {
                    $argList = @('--precompile-csharp', $projFull)
                }
                else {
                    $scDiag.Add('[csharp-precheck] 通过：0 个 C# 脚本（全项目无 .cs，跳过加严闸）')
                }
            }
            else {
                $manifest = [ordered]@{ project = $projFull; files = @($csRelFiles) }
                ($manifest | ConvertTo-Json -Compress) | Set-Content -LiteralPath $listJson -Encoding UTF8
                $argList = @('--precompile-csharp-list', $listJson)
            }

            if ($argList.Count -gt 0) {
                Write-Host "[INFO] C# 预检：$($argList -join ' ')" -ForegroundColor DarkGray
                # becf.exe 是 GUI 子系统，直接 & 捕获不到输出；用 Start-Process 重定向到文件。
                $proc = Start-Process -FilePath $becfExe -ArgumentList $argList -NoNewWindow -Wait -PassThru `
                    -RedirectStandardOutput $outFile -RedirectStandardError $errFile
                $code = $proc.ExitCode
                $stdoutText = Read-TextAuto $outFile
                $stderrText = Read-TextAuto $errFile

                foreach ($raw in (@($stdoutText -split "`r?`n") + @($stderrText -split "`r?`n"))) {
                    if ($raw -notmatch '^\[csharp-precheck\]') { continue }
                    $scDiag.Add($raw)
                    $color = if ($raw -match 'ERR|失败') { 'Red' } else { 'DarkGray' }
                    Write-Host "  $raw" -ForegroundColor $color
                    if ($raw -match '^\[csharp-precheck\]\s*ERR\s+(.+?):(\d+):(\d+)\s+\[([^\]]+)\]\s*(.*)$') {
                        # 先固化捕获组；下面对 message 再做 -match 会覆盖 $matches。
                        $errFile = ($matches[1] -replace '/', '\')
                        $errLine = [int]$matches[2]
                        $errCol = [int]$matches[3]
                        $msg = $matches[5]
                        $csCode = ''
                        if ($msg -match '(CS\d+)') { $csCode = $matches[1] }
                        $csErrors.Add([pscustomobject]@{
                            file = $errFile; line = $errLine; col = $errCol
                            code = $csCode; message = $msg
                        })
                    }
                }

                $summary = @($scDiag | Where-Object { $_ -match '通过：|失败：' } | Select-Object -Last 1)
                if ($summary -and $summary[0] -match '失败：(\d+)/(\d+)') {
                    $scFailed = [int]$matches[1]; $scChecked = [int]$matches[2]
                }
                elseif ($summary -and $summary[0] -match '通过：(\d+)') {
                    $scChecked = [int]$matches[1]
                }
                elseif ($csRelFiles.Count -gt 0) {
                    $scChecked = $csRelFiles.Count
                }

                if ($code -eq 2) {
                    $scStatus = 'failed'
                    $precheckFail = @{ msg = "C# 预检失败：$scFailed/$scChecked 个脚本编译不通过（见上方 file:line: error）"; code = 'CS_COMPILE' }
                }
                elseif ($code -ne 0) {
                    $scStatus = 'error'
                    $precheckFail = @{ msg = "C# 预检进程退出码 $code（见上方诊断）"; code = 'CS_CHECK_EXIT' }
                }
                else {
                    $scStatus = 'ok'
                }
            }
        }
        finally {
            if (Test-Path -LiteralPath $tmpDir) {
                Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
                Add-Cleanup "csharp-check temp removed: $tmpDir"
            }
        }
    }

    # 先把预检结果（含结构化错误）落进报告，再决定是否 Fail，保证失败时报告也完整。
    $packReport.script_check = [ordered]@{
        status      = $scStatus
        checked     = $scChecked
        failed      = $scFailed
        diagnostics = $scDiag.ToArray()
        reason      = $scReason
    }
    foreach ($ce in $csErrors) {
        $packReport.errors += [ordered]@{
            file = $ce.file; line = $ce.line; code = $ce.code; message = $ce.message
        }
    }
    if ($precheckFail) {
        Fail $precheckFail.msg $precheckFail.code
    }

    # ---- 3. staging（同盘临时目录）+ 旧目标改名回滚位 ----
    Set-Stage 'staging'
    $parentDir = Split-Path $targetFull -Parent
    if (-not (Test-Path -LiteralPath $parentDir)) {
        New-Item -ItemType Directory -Force -Path $parentDir | Out-Null
    }
    $targetLeaf = Split-Path $targetFull -Leaf
    $stageFull = Join-Path $parentDir ("{0}.__becf_tmp_{1}" -f $targetLeaf, $PID)
    $backupFull = Join-Path $parentDir ("{0}.__becf_bak_{1}" -f $targetLeaf, $PID)
    $packReport.staging = $stageFull

    if (Test-Path -LiteralPath $stageFull) {
        Remove-Item -LiteralPath $stageFull -Recurse -Force
        Add-Cleanup "removed stale staging: $stageFull"
    }

    $hadBackup = $false
    if (Test-Path -LiteralPath $targetFull) {
        $hadBackup = $true
        $exePath = Join-Path $targetFull $exeName
        if (Test-Path -LiteralPath $exePath) {
            try {
                $fs = [System.IO.File]::Open($exePath, 'Open', 'ReadWrite', 'None'); $fs.Close()
            }
            catch { Fail "$exePath 被占用，请先关闭正在运行的游戏（taskkill /F /IM `"$exeName`"）" 'LOCKED' }
        }
        Rename-Item -LiteralPath $targetFull -NewName (Split-Path $backupFull -Leaf)
        $packReport.rollback = [ordered]@{ action = 'renamed-to-backup'; backup = $backupFull }
        Add-Cleanup "old target renamed to rollback backup: $backupFull"
        Write-Host "[INFO] 旧产物已改名回滚位：$backupFull" -ForegroundColor DarkGray
    }

    New-Item -ItemType Directory -Force -Path $stageFull | Out-Null
    $outFull = $stageFull

    # 替换前清理 staging 内已知陈旧文件（全新 staging 通常为空；保留机制供异常残留）。
    foreach ($d in @('assets', 'scenes', 'scripts')) {
        $p = Join-Path $outFull $d
        if (Test-Path -LiteralPath $p) {
            Remove-Item -LiteralPath $p -Recurse -Force
            Add-Cleanup "purged stale dir before copy: $d"
        }
    }
    foreach ($pat in @('*.pdb', '*.tmp', '*.obj.tmp*', 'assets_manifest.json', 'pack_report.json')) {
        Get-ChildItem -LiteralPath $outFull -Recurse -File -Filter $pat -ErrorAction SilentlyContinue | ForEach-Object {
            Remove-Item -LiteralPath $_.FullName -Force
            Add-Cleanup ("purged stale file: " + $_.FullName.Substring($outFull.Length).TrimStart('\'))
        }
    }

    # 顶层资源目录白名单：build.json 显式声明 + 闭包实际收集到的顶层目录。
    $assetTops = @($assets | ForEach-Object { ($_ -split '[\\/]')[0] } | Select-Object -Unique)
    $allowedTops = @($assetTops + $closureTops | Select-Object -Unique)
    $manifestName = 'assets_manifest.json'
    $reportName = 'pack_report.json'

    $generated = @($exeName, 'becf.exe') + $dlls + @('game.release', 'backend.txt', '说明.txt', $manifestName, $reportName) + $allowedTops
    foreach ($n in $generated) {
        $p = Join-Path $outFull $n
        if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Recurse -Force }
    }

    $copyNames = @($exeName) + $dlls
    foreach ($n in $copyNames) {
        $p = Join-Path $outFull $n
        if (Test-Path -LiteralPath $p) {
            try {
                $fs = [System.IO.File]::Open($p, 'Open', 'ReadWrite', 'None'); $fs.Close()
            }
            catch { Fail "$p 被占用，请先关闭正在运行的游戏（taskkill /F /IM `"$exeName`"）" 'LOCKED' }
        }
    }

    # ---- 4. 复制 + 标记 ----
    Set-Stage 'copy'
    Write-Host '[2/6] 复制引擎产物' -ForegroundColor Cyan
    Copy-Item (Join-Path $relDir 'becf.exe') (Join-Path $outFull $exeName) -Force
    foreach ($f in $dlls) {
        $src = Join-Path $relDir $f
        if ($f -eq 'pyflow.dll') {
            $pyCanonical = Join-Path $root 'crates\pyflow\target\release\pyflow.dll'
            if (Test-Path -LiteralPath $pyCanonical) {
                $src = $pyCanonical
            }
        }
        if (Test-Path -LiteralPath $src) {
            Copy-Item $src (Join-Path $outFull $f) -Force
        }
        else {
            Write-Host "  [WARN] 缺 $f，跳过（游戏若依赖它会启动失败）" -ForegroundColor Yellow
        }
    }

    if ($AllAssets) {
        foreach ($a in $assets) {
            $src = Join-Path $projFull $a
            if (-not (Test-Path -LiteralPath $src)) { Fail "build.json 声明的资源不存在：$src" 'ASSET_MISSING' }
            $dst = Join-Path $outFull $a
            $dstParent = Split-Path -Parent $dst
            if ($dstParent -and -not (Test-Path -LiteralPath $dstParent)) {
                New-Item -ItemType Directory -Force -Path $dstParent | Out-Null
            }
            Copy-Item -LiteralPath $src -Destination $dst -Recurse -Force
            Write-Host "  [OK] 资源 $a → $a" -ForegroundColor DarkGray

            $manifestKept += [pscustomobject][ordered]@{
                kind = 'asset-root'; id = (Split-Path $a -Leaf); rel = ($a -replace '\\', '/')
                bytes = [int64](Get-BecfDirSize $src)
            }
        }
    }
    else {
        foreach ($k in $closure.kept) {
            $dst = Join-Path $outFull ($k.rel -replace '/', '\')
            $dstParent = Split-Path -Parent $dst
            if ($dstParent -and -not (Test-Path -LiteralPath $dstParent)) {
                New-Item -ItemType Directory -Force -Path $dstParent | Out-Null
            }
            if ($k.kind -in @('asset', 'audio')) {
                Copy-Item -LiteralPath $k.src -Destination $dst -Recurse -Force
                # 运行期不需要的子目录（source/ 导入源副本）不进正式包。
                foreach ($ex in @($k.exclude)) {
                    if ($ex) {
                        $exPath = Join-Path $dst $ex
                        if (Test-Path -LiteralPath $exPath) {
                            Remove-Item -LiteralPath $exPath -Recurse -Force
                            Write-Host "  [CUT] $($k.rel)/$ex（导入源副本，运行期不需要）" -ForegroundColor DarkGray
                        }
                    }
                }
            }
            else {
                Copy-Item -LiteralPath $k.src -Destination $dst -Force
            }
            Write-Host ("  [OK] {0,-10} {1} ({2:N0} B)" -f $k.kind, $k.rel, $k.bytes) -ForegroundColor DarkGray
        }
    }

    # ---- 4.5 C# 预编译产物：正式包只带 DLL，不带 .cs 源码 ----
    # 运行期 C# 后端支持 `.dll` 直装（harness 反射事件名）；场景里的
    # `component ... Script path scripts/x.cs` 在这一步改成 `scripts/x.dll`。
    Set-Stage 'csharp-package'
    $csharpDllRels = @()
    $csInStage = @(Get-ChildItem -LiteralPath $outFull -Recurse -File -Filter '*.cs' -Force -ErrorAction SilentlyContinue)
    if (-not $EmbedScripts -and $csInStage.Count -gt 0) {
        if (-not (Test-Path -LiteralPath $becfExe -PathType Leaf)) {
            Fail "包内有 C# 源码但找不到预编译引擎：$becfExe" 'CS_PACK_NO_ENGINE'
        }
        $csRels = @($csInStage | ForEach-Object {
            $_.FullName.Substring($outFull.Length).TrimStart('\') -replace '\\', '/'
        })
        $tmpDir = Join-Path $env:TEMP ("becf-cspack-{0}-{1}" -f $PID, (Get-Random))
        New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
        $listJson = Join-Path $tmpDir 'pack-list.json'
        $outFile = Join-Path $tmpDir 'stdout.txt'
        $errFile = Join-Path $tmpDir 'stderr.txt'
        try {
            $manifest = [ordered]@{ project = $projFull; out = $outFull; files = @($csRels) }
            ($manifest | ConvertTo-Json -Compress) | Set-Content -LiteralPath $listJson -Encoding UTF8
            Write-Host "[INFO] C# 预编译：$($csRels.Count) 个 .cs → 包内 .dll" -ForegroundColor DarkGray
            $proc = Start-Process -FilePath $becfExe -ArgumentList @('--pack-csharp-list', $listJson) `
                -NoNewWindow -Wait -PassThru -RedirectStandardOutput $outFile -RedirectStandardError $errFile
            $code = $proc.ExitCode
            $stdoutText = Read-TextAuto $outFile
            $stderrText = Read-TextAuto $errFile
            foreach ($raw in (@($stdoutText -split "`r?`n") + @($stderrText -split "`r?`n"))) {
                if ($raw -match '^\[csharp-pack\]') {
                    $color = if ($raw -match 'ERR|失败') { 'Red' } else { 'DarkGray' }
                    Write-Host "  $raw" -ForegroundColor $color
                }
            }
            if ($code -ne 0) {
                Fail "C# 预编译打包失败（退出码 $code；见上方 [csharp-pack] ERR）" 'CS_PACK'
            }
            foreach ($rel in $csRels) {
                $dllRel = $rel -replace '\.cs$', '.dll'
                $dllAbs = Join-Path $outFull ($dllRel -replace '/', '\')
                if (-not (Test-Path -LiteralPath $dllAbs -PathType Leaf)) {
                    Fail "C# 预编译未产出：$dllRel" 'CS_PACK_MISSING'
                }
                $csharpDllRels += $dllRel
            }

            # 场景脚本引用同步改成 DLL；只替换 `path ...cs`，不碰其它文本。
            $sceneFiles = @(Get-ChildItem -LiteralPath $outFull -Recurse -File -Filter '*.bscene' -ErrorAction SilentlyContinue)
            foreach ($sf in $sceneFiles) {
                $text = Read-TextAuto $sf.FullName
                $newText = [regex]::Replace($text, '(?m)(\bpath\s+\S+)\.cs\b', '$1.dll')
                if ($newText -ne $text) {
                    [System.IO.File]::WriteAllText($sf.FullName, $newText, [System.Text.UTF8Encoding]::new($false))
                    Add-Cleanup "scene script path -> dll: $($sf.FullName.Substring($outFull.Length).TrimStart('\'))"
                }
            }

            foreach ($f in $csInStage) {
                Remove-Item -LiteralPath $f.FullName -Force
            }
            $packReport.csharp_pack = [ordered]@{
                status          = 'ok'
                compiled        = $csRels.Count
                dlls            = @($csharpDllRels)
                sources_removed = $csInStage.Count
                reason          = $null
            }
            # 清单中的脚本条目改成实际交付的 DLL，避免清单仍记录源码路径。
            foreach ($entry in @($manifestKept)) {
                if ($entry.kind -eq 'script' -and $entry.rel -match '\.cs$') {
                    $entry.rel = $entry.rel -replace '\.cs$', '.dll'
                    $absDll = Join-Path $outFull ($entry.rel -replace '/', '\')
                    if (Test-Path -LiteralPath $absDll) { $entry.bytes = [int64](Get-Item -LiteralPath $absDll).Length }
                }
                elseif ($entry.kind -eq 'asset-root' -and $entry.rel -eq 'scripts') {
                    # -AllAssets 的 scripts 是目录级条目：按实际 DLL 重算字节数。
                    $entry.bytes = [int64](($csharpDllRels | ForEach-Object {
                        $abs = Join-Path $outFull ($_ -replace '/', '\')
                        if (Test-Path -LiteralPath $abs) { (Get-Item -LiteralPath $abs).Length } else { 0 }
                    } | Measure-Object -Sum).Sum)
                }
            }
            Write-Host ("  [CS-PACK] {0} 个 .cs → {1} 个 .dll，源码已从包内移除" -f $csRels.Count, $csharpDllRels.Count) -ForegroundColor Green
            Add-Cleanup "csharp pack temp removed: $tmpDir"
        }
        finally {
            if (Test-Path -LiteralPath $tmpDir) {
                Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
            }
        }
    }
    else {
        $packReport.csharp_pack.status = 'skipped-no-cs'
        Write-Host '  [CS-PACK] 包内没有 .cs（无需预编译）' -ForegroundColor DarkGray
    }

    # ---- 4.55 脚本源码暂存：编译产物在宿主注入后统一内嵌 mainstream.dll ----
    # 全局规则：正式包不留 scripts/（源码与独立脚本 DLL 都不留）。
    # 这里只收集源码相对路径并清掉 staging 里的源码/旧 DLL；场景里的 `.cs` 引用不
    # 再改写（运行期按源码键从尾块查找，`.dll` 旧引用有别名兼容）。
    Set-Stage 'script-stage'
    if ($closure) {
        $scriptSourceRels = @($closure.scripts | Where-Object { $_ -match '\.(cs|lua|py|becf)$' })
    }
    else {
        $scriptSourceRels = @(Get-ChildItem -LiteralPath $outFull -Recurse -File -Force -ErrorAction SilentlyContinue |
            Where-Object { $_.Extension -in @('.cs', '.lua', '.py', '.becf') } |
            ForEach-Object { $_.FullName.Substring($outFull.Length).TrimStart('\') -replace '\\', '/' })
    }
    $scriptSourceRels = @($scriptSourceRels | ForEach-Object { ($_ -replace '\\', '/') } | Select-Object -Unique)
    $removedSrc = 0
    if (Test-Path -LiteralPath (Join-Path $outFull 'scripts')) {
        foreach ($f in @(Get-ChildItem -LiteralPath (Join-Path $outFull 'scripts') -Recurse -File -Force -ErrorAction SilentlyContinue)) {
            if ($f.Extension -in @('.cs', '.lua', '.py', '.becf', '.dll', '.pdb')) {
                Remove-Item -LiteralPath $f.FullName -Force
                if ($f.Extension -in @('.cs', '.lua', '.py', '.becf')) { $removedSrc++ }
            }
        }
    }
    # 任意位置的 .cs 也不允许残留（C# 统一内嵌）。
    foreach ($f in @(Get-ChildItem -LiteralPath $outFull -Recurse -File -Filter '*.cs' -Force -ErrorAction SilentlyContinue)) {
        Remove-Item -LiteralPath $f.FullName -Force
        $removedSrc++
    }
    $packReport.scripts_pack.status = 'staged'
    $packReport.scripts_pack.embedded = $scriptSourceRels.Count
    $packReport.scripts_pack.scripts_removed = $removedSrc
    $packReport.csharp_pack.status = 'replaced-by-embed'
    Write-Host ("  [SCRIPT-STAGE] 待内嵌 {0} 个源码；已移除 staging 源码/旧 DLL {1} 个" -f $scriptSourceRels.Count, $removedSrc) -ForegroundColor DarkGray

    # ---- 4.6 [2.5/6] 编译关卡：全部模型（网格/材质/骨骼/动画）进 scenes/<stem>.level ----
    # 全局规则（规范 §7）：正式包不再散放 assets/models/**/*.obj|*.mtl，也不走 .bf；
    # 运行时只从 .level 取网格。脚本内嵌 / 音频单文件由并行组在各自插入点接线，
    # 本阶段只负责 level（scripts/ 与 assets/audio 复制保持现状）。
    Set-Stage 'level-compile'
    $levelInfo = $null
    if ($mainScene) {
        Write-Host '[2.5/6] 编译关卡 .level（模型/材质/骨骼/动画）' -ForegroundColor Cyan
        $stem = [System.IO.Path]::GetFileNameWithoutExtension($mainScene)
        $levelRel = "scenes/$stem.level"
        $levelPath = Join-Path $outFull ($levelRel -replace '/', '\')
        $levelDir = Split-Path -Parent $levelPath
        if ($levelDir -and -not (Test-Path -LiteralPath $levelDir)) {
            New-Item -ItemType Directory -Force -Path $levelDir | Out-Null
        }

        # 源模型计数（与 becf.exe --build-level 的 discover_models 同口径）：
        # models_expected = 合格模型 **id** 数（按 id 去重：目录式资产 `assets/models/<id>/<id>.obj`
        # 优先于平铺 `<id>.obj`；id = asset.json.asset_id > 目录名 > 文件主干）。
        # *.mtl 仅作附属文件记 model_files_expected。
        # 2026-12-16：之前这里直接数 *.obj 文件个数，项目里同时有 `cube.obj` 与 `cube/cube.obj`
        # 时 expected=2 而 .level 去重后只有 1 → 误报 LEVEL_MODEL_MISSING（真实水面/海岸场景）。
        $modelsExpected = 0
        $modelFilesExpected = 0
        $modelIds = @{}
        $modelRoot = Join-Path $projFull 'assets\models'
        if (Test-Path -LiteralPath $modelRoot) {
            $allModelFiles = @(Get-ChildItem -LiteralPath $modelRoot -Recurse -File -Force -ErrorAction SilentlyContinue)
            foreach ($f in $allModelFiles) {
                $rel = $f.FullName.Substring($projFull.TrimEnd('\').Length).TrimStart('\') -replace '\\', '/'
                if ($rel -notlike 'assets/models/*') { continue }
                if ($rel -like '*/source/*') { continue }
                $bad = $false
                if (-not $IncludeTestOnly) {
                    foreach ($p in ($rel -split '/')) {
                        $pl = $p.ToLowerInvariant()
                        if ($pl.StartsWith('unnamed_obj') -or $pl.StartsWith('unnamed_glb') -or $pl.StartsWith('p0i_obj_')) { $bad = $true; break }
                    }
                    if (-not $bad) {
                        $aj = Join-Path $f.DirectoryName 'asset.json'
                        if (Test-Path -LiteralPath $aj) {
                            try {
                                $j = Get-Content -LiteralPath $aj -Raw -Encoding UTF8 | ConvertFrom-Json
                                if ($j.test_only -eq $true) { $bad = $true }
                            } catch { }
                        }
                    }
                }
                if ($bad) { continue }
                if ($f.Extension -ieq '.obj') {
                    $parentName = Split-Path -Parent $f.FullName | Split-Path -Leaf
                    $dirAsset = ($parentName -ne 'models' -and $parentName)
                    $mid = if ($dirAsset) { $parentName } else { [System.IO.Path]::GetFileNameWithoutExtension($f.Name) }
                    $aj2 = Join-Path $f.DirectoryName 'asset.json'
                    if (Test-Path -LiteralPath $aj2) {
                        try {
                            $j2 = Get-Content -LiteralPath $aj2 -Raw -Encoding UTF8 | ConvertFrom-Json
                            if ($j2.asset_id) { $mid = [string]$j2.asset_id }
                        } catch { }
                    }
                    if (-not $modelIds.ContainsKey($mid)) { $modelIds[$mid] = [bool]$dirAsset }
                    elseif ($dirAsset -and -not $modelIds[$mid]) { $modelIds[$mid] = $true }
                }
                if ($f.Extension -in @('.obj', '.mtl')) { $modelFilesExpected++ }
            }
            $modelsExpected = $modelIds.Count
        }

        # 复制阶段落盘的 obj/mtl 一律删除（正式包唯一模型来源是 .level）。
        $looseModels = @(Get-ChildItem -LiteralPath (Join-Path $outFull 'assets\models') -Recurse -File -Force -ErrorAction SilentlyContinue |
            Where-Object { $_.Extension -in @('.obj', '.mtl') })
        foreach ($lf in $looseModels) { Remove-Item -LiteralPath $lf.FullName -Force -ErrorAction SilentlyContinue }
        $modelsOutDir = Join-Path $outFull 'assets\models'
        if (Test-Path -LiteralPath $modelsOutDir) {
            $leftAny = @(Get-ChildItem -LiteralPath $modelsOutDir -Recurse -Force -ErrorAction SilentlyContinue)
            if ($leftAny.Count -eq 0) { Remove-Item -LiteralPath $modelsOutDir -Recurse -Force -ErrorAction SilentlyContinue }
        }

        # 场景用 C# 改写后的 staging 文本覆盖嵌入（.cs→.dll）；manifest 仍记源 main_scene。
        $levelArgs = @('--build-level', '--project', $projFull, '--scene', $mainScene, '--out', $levelPath)
        $stagedScene = Join-Path $outFull ($mainScene -replace '/', '\')
        if (Test-Path -LiteralPath $stagedScene) {
            $levelArgs += @('--scene-override', $stagedScene)
        }
        if ($IncludeTestOnly) { $levelArgs += '--include-test-only' }

        $levelOut = @(& $becfExe @levelArgs 2>&1 | ForEach-Object { $_.ToString() })
        $levelOut | ForEach-Object { Write-Host "  $_" -ForegroundColor DarkGray }
        $levelExit = $LASTEXITCODE
        if ($levelExit -ne 0 -or -not (Test-Path -LiteralPath $levelPath)) {
            Fail "关卡编译失败（exit=$levelExit）：$($levelOut -join ' | ')" 'LEVEL_MISSING'
        }

        $modelsInLevel = 0; $levelMeshes = 0; $levelTris = 0
        $levelBytes = [int64](Get-Item -LiteralPath $levelPath).Length
        $okLine = $levelOut | Where-Object { $_ -match '\[level\] ok=true' } | Select-Object -First 1
        if ($okLine -match 'models=(\d+)') { $modelsInLevel = [int]$Matches[1] }
        if ($okLine -match 'meshes=(\d+)') { $levelMeshes = [int]$Matches[1] }
        if ($okLine -match 'triangles=(\d+)') { $levelTris = [int]$Matches[1] }

        # inspect 只读校验：打不开 / schema 不符 → LEVEL_INVALID。
        $inspectOut = @(& $becfExe --inspect-level $levelPath 2>&1 | ForEach-Object { $_.ToString() })
        $inspectExit = $LASTEXITCODE
        if ($inspectExit -ne 0 -or -not ($inspectOut -match 'schema=becf\.level/v1')) {
            Fail "关卡 inspect 失败（LEVEL_INVALID）：$($inspectOut -join ' | ')" 'LEVEL_INVALID'
        }

        # 计数口径（§7.1 修正）：models_expected=源 obj 数；models_in_level=清单 models 数；
        # 二者必须相等。*.mtl 仅作附属文件记 model_files_expected，不参与比较。
        if ($modelsInLevel -ne $modelsExpected) {
            Fail "关卡模型数不一致：models_in_level=$modelsInLevel != models_expected=$modelsExpected（mtl 仅附属，不参与比较）" 'LEVEL_MODEL_MISSING'
        }

        # MODEL_LOOSE：包内任何位置都不允许残留 obj/mtl。
        $looseAfter = @(Get-ChildItem -LiteralPath (Join-Path $outFull 'assets') -Recurse -File -Force -ErrorAction SilentlyContinue |
            Where-Object { $_.Extension -in @('.obj', '.mtl') })
        if ($looseAfter.Count -gt 0) {
            foreach ($x in $looseAfter) {
                Write-Host ("  [LOOSE-MODEL] {0}" -f $x.FullName.Substring($outFull.Length).TrimStart('\')) -ForegroundColor Red
            }
            Fail "正式包仍有散放 obj/mtl（应全部编译进 scenes/$stem.level）" 'MODEL_LOOSE'
        }

        $levelInfo = [pscustomobject][ordered]@{
            rel       = $levelRel
            path      = $levelPath
            bytes     = $levelBytes
            models    = $modelsInLevel
            meshes    = $levelMeshes
            triangles = $levelTris
        }
        $packReport.closure.level_file = $levelRel
        $packReport.closure.level_bytes = $levelBytes
        $packReport.closure.level_models = $modelsInLevel
        $packReport.closure.level_meshes = $levelMeshes
        $packReport.closure.level_triangles = $levelTris
        $packReport.closure.models_in_level = $modelsInLevel
        $packReport.closure.models_expected = $modelsExpected
        $packReport.closure.model_files_expected = $modelFilesExpected
        $packReport.closure.models_in_pkg = 0
        $packReport.closure.models_in_pkg_obj = 0
        Write-Host ("  [OK] {0} models={1}/{2} meshes={3} tris={4} bytes={5:N0}" -f `
            $levelRel, $modelsInLevel, $modelsExpected, $levelMeshes, $levelTris, $levelBytes) -ForegroundColor Green
    }

    # ---- 4.7 音频单文件：assets（BECFAST1）----
    # 全局规则：音频不再以 assets/audio/** 散落，打包期统一解码为 PCM 写进一个 `assets` 文件。
    Set-Stage 'audio-bundle'
    $bfassetExe = Join-Path $relDir 'bfasset.exe'
    $audioFiles = @()
    $audioDir = Join-Path $outFull 'assets\audio'
    if (Test-Path -LiteralPath $audioDir) {
        $audioFiles = @(Get-ChildItem -LiteralPath $audioDir -Recurse -File -Force -ErrorAction SilentlyContinue |
            Where-Object { $_.Extension -in @('.wav', '.ogg', '.opus', '.mp3') })
    }
    if ($audioFiles.Count -gt 0) {
        if (-not (Test-Path -LiteralPath $bfassetExe -PathType Leaf)) {
            Fail "缺少 bfasset.exe（音频单文件打包器）：$bfassetExe" 'AUDIO_BUNDLE_NO_TOOL'
        }
        $tmpAudio = Join-Path $env:TEMP ("becf-audiobundle-{0}-{1}" -f $PID, (Get-Random))
        New-Item -ItemType Directory -Force -Path $tmpAudio | Out-Null
        $listPath = Join-Path $tmpAudio 'audio-list.json'
        $bundleTmp = Join-Path $tmpAudio 'assets'
        $entries = @($audioFiles | ForEach-Object {
            $rel = $_.FullName.Substring($outFull.Length).TrimStart('\') -replace '\\', '/'
            [ordered]@{ path = $rel }
        })
        ($entries | ConvertTo-Json -Compress -AsArray) | Set-Content -LiteralPath $listPath -Encoding UTF8
        $aOut = Join-Path $tmpAudio 'stdout.txt'
        $aErr = Join-Path $tmpAudio 'stderr.txt'
        $ap = Start-Process -FilePath $bfassetExe -ArgumentList @('bundle-audio', '--project', $outFull, '--files', $listPath, '--out', $bundleTmp) `
            -NoNewWindow -Wait -PassThru -RedirectStandardOutput $aOut -RedirectStandardError $aErr
        $aText = (Read-TextAuto $aOut) + "`n" + (Read-TextAuto $aErr)
        foreach ($raw in ($aText -split "`r?`n")) {
            if ($raw -match '^\[audio\]') { Write-Host "  $raw" -ForegroundColor DarkGray }
        }
        if ($ap.ExitCode -ne 0 -or -not (Test-Path -LiteralPath $bundleTmp -PathType Leaf)) {
            Fail "音频单文件打包失败（退出码 $($ap.ExitCode)）" 'AUDIO_BUNDLE'
        }
        $mAudio = [regex]::Match($aText, '\[audio\]\s+bundle=assets\s+clips=(\d+)\s+bytes=(\d+)')
        if (-not $mAudio.Success) { Fail '音频打包器未输出契约行 [audio] bundle=assets clips=N bytes=B' 'AUDIO_BUNDLE_CONTRACT' }
        $audioClips = [int]$mAudio.Groups[1].Value
        $audioBytes = [int64]$mAudio.Groups[2].Value
        Remove-Item -LiteralPath $audioDir -Recurse -Force
        $assetsDir = Join-Path $outFull 'assets'
        $assetsEmpty = -not (Test-Path -LiteralPath $assetsDir) -or -not (Get-ChildItem -LiteralPath $assetsDir -Force -ErrorAction SilentlyContinue)
        if ($assetsEmpty) {
            if (Test-Path -LiteralPath $assetsDir) { Remove-Item -LiteralPath $assetsDir -Recurse -Force }
            Move-Item -LiteralPath $bundleTmp -Destination (Join-Path $outFull 'assets') -Force
            $audioRel = 'assets'
        }
        else {
            # 仍有 assets/ 目录（例如 -AllAssets）：按运行期约定放 assets/assets。
            Move-Item -LiteralPath $bundleTmp -Destination (Join-Path $outFull 'assets\assets') -Force
            $audioRel = 'assets/assets'
        }
        $packReport.audio_bundle.status = 'ok'
        $packReport.audio_bundle.rel = $audioRel
        $packReport.audio_bundle.clips = $audioClips
        $packReport.audio_bundle.bytes = $audioBytes
        $packReport.audio_bundle.sha256 = (Get-Sha256 (Join-Path $outFull ($audioRel -replace '/', '\')))
        $packReport.audio_bundle.sources_removed = $audioFiles.Count
        Write-Host ("  [OK] 音频单文件 {0} clips={1} bytes={2:N0}（移除散文件 {3} 个）" -f $audioRel, $audioClips, $audioBytes, $audioFiles.Count) -ForegroundColor Green
        Remove-Item -LiteralPath $tmpAudio -Recurse -Force -ErrorAction SilentlyContinue
    }
    else {
        $packReport.audio_bundle.status = 'no-audio'
        Write-Host '  [AUDIO] 无音频资产（跳过单文件）' -ForegroundColor DarkGray
    }

    # 禁名兜底：最终 stage 里不允许出现测试资产名，除非显式 -IncludeTestOnly。
    if (-not $IncludeTestOnly) {
        $forbiddenPatterns = @('unnamed_obj', 'unnamed_glb', 'p0i_obj_')
        $hits = New-Object System.Collections.Generic.List[string]
        Get-ChildItem -LiteralPath $outFull -Recurse -Force -ErrorAction SilentlyContinue | ForEach-Object {
            $rel = $_.FullName.Substring($outFull.Length).TrimStart('\') -replace '\\', '/'
            foreach ($bad in $forbiddenPatterns) {
                if ($rel -match [regex]::Escape($bad)) { $hits.Add($rel); break }
            }
        }
        if ($hits.Count -gt 0) {
            foreach ($h in $hits) { Write-Host "  [FORBID] $h" -ForegroundColor Red }
            Fail "dist 中出现禁名测试资产（unnamed_obj/unnamed_glb/p0i_obj_）；确认要带测试内容时加 -IncludeTestOnly" 'FORBIDDEN_NAME'
        }
    }

    Set-Content -LiteralPath (Join-Path $outFull 'game.release') -Value $gameId -Encoding UTF8
    Set-Content -LiteralPath (Join-Path $outFull 'backend.txt') -Value $backend -Encoding UTF8

    $readme = @"
BECF 项目包：$name
==================

双击「$exeName」直接进入游戏。本目录只包含运行所需文件，不含编辑器与项目中心。

game.release 里写着游戏 id「$gameId」，请勿删除或改写。
后端：$backend    构建档：$profile
"@
    $readme | Set-Content -LiteralPath (Join-Path $outFull '说明.txt') -Encoding UTF8

    # ---- 5. 断言 ----
    Set-Stage 'assert'
    Write-Host '[3/6] 断言产物完整性' -ForegroundColor Cyan
    foreach ($n in @($exeName, 'mainstream.dll', 'game.release')) {
        if (-not (Test-Path -LiteralPath (Join-Path $outFull $n))) { Fail "缺少 $n" 'ASSERT' }
    }
    foreach ($bad in @('config', 'games', 'assets', 'scripts', 'docs')) {
        if ($bad -in $allowedTops) { continue }
        $badPath = Join-Path $outFull $bad
        # `assets` 允许是单文件音频包（BECFAST1）；只要不是目录即可。
        if (Test-Path -LiteralPath $badPath -PathType Container) { Fail "$outFull 里出现了开发期目录 $bad" 'DEV_DIR' }
    }
    $bf = @(Get-ChildItem -LiteralPath $outFull -Filter '*.bf' -File -Force -ErrorAction SilentlyContinue)
    if ($bf.Count -gt 0) { Fail "$outFull 里出现了 .bf 资产卷" 'ASSERT' }

    # 交付物禁止项：运行期/构建期产物混进包（target/、logs/、*.tmp、csharp_cache、
    # 临时 staging）。这些都说明包不是「干净交付物」，直接判失败。
    $junk = New-Object System.Collections.Generic.List[string]
    foreach ($jf in @(Get-ChildItem -LiteralPath $outFull -Recurse -Force -ErrorAction SilentlyContinue)) {
        $rel = $jf.FullName.Substring($outFull.Length).TrimStart('\') -replace '\\', '/'
        $leaf = $jf.Name
        $isJunk = $false
        if ($jf.PSIsContainer) {
            if ($leaf -in @('target', 'logs', 'csharp_cache') -or $leaf -like '*.tmp*' -or $leaf -like '*.__becf_tmp_*' -or $leaf -like '*.pack_report.failed*') { $isJunk = $true }
        }
        else {
            if ($leaf -like '*.tmp' -or $leaf -like '*.tmp.*' -or $leaf -like '*.pack_report.failed.json') { $isJunk = $true }
        }
        if ($isJunk -and -not $junk.Contains($rel)) { $junk.Add($rel) }
    }
    if ($junk.Count -gt 0) {
        foreach ($j in $junk) { Write-Host "  [JUNK] $j" -ForegroundColor Red }
        Fail ("包内混入非交付物：{0}（target/ 与 logs/ 是运行期缓存/日志；打包时不得带入）" -f ($junk -join '、')) 'JUNK_IN_PACKAGE'
    }

    # 正式包必须是编译产物：不允许任何 .cs 源码残留（C# 已在 csharp-package 阶段编译成 .dll）。
    $leftCs = @(Get-ChildItem -LiteralPath $outFull -Recurse -File -Filter '*.cs' -Force -ErrorAction SilentlyContinue)
    if ($leftCs.Count -gt 0) {
        foreach ($f in $leftCs) { Write-Host ("  [CS-SOURCE] {0}" -f $f.FullName.Substring($outFull.Length).TrimStart('\')) -ForegroundColor Red }
        Fail ("正式包内仍有 {0} 个 .cs 源码；只允许交付预编译 .dll" -f $leftCs.Count) 'CS_SOURCE_IN_PACKAGE'
    }

    # 模型完整性：有 main_scene 时模型已在 [2.5/6] 全部编译进 .level（计数/断言在那里），
    # 这里只统计包内残留 obj/mtl（应为 0）。无 main_scene 的旧 -AllAssets 逃生口保留
    # runtime-spawn 文件级兜底比较。
    $expectedModels = 0
    $pkgModels = @(Get-ChildItem -LiteralPath (Join-Path $outFull 'assets\models') -Recurse -File -Force -ErrorAction SilentlyContinue |
        Where-Object { $_.Extension -in @('.obj', '.mtl') })
    # 修正口径：obj 才是模型计数；mtl 仅附属文件。
    $pkgObj = @($pkgModels | Where-Object { $_.Extension -ieq '.obj' })
    if (-not $mainScene -and $closure -and $closure.closure_policy -eq 'runtime-spawn') {
        $projModels = @(Get-ChildItem -LiteralPath (Join-Path $projFull 'assets\models') -Recurse -File -Force -ErrorAction SilentlyContinue | Where-Object {
                $rel = $_.FullName.Substring($projFull.TrimEnd('\').Length).TrimStart('\') -replace '\\', '/'
                $skip = $false
                if (-not $IncludeTestOnly) {
                    foreach ($badDir in @('unnamed_obj', 'unnamed_glb')) {
                        if ($rel.StartsWith("assets/models/$badDir/")) { $skip = $true }
                    }
                }
                if ($rel -like '*/source/*') { $skip = $true }
                -not $skip
            })
        $expectedModels = $projModels.Count
        if ($pkgModels.Count -lt $projModels.Count) {
            $missingModel = @($projModels | Where-Object {
                    $rel = ($_.FullName.Substring($projFull.TrimEnd('\').Length).TrimStart('\') -replace '\\', '/')
                    -not (Test-Path -LiteralPath (Join-Path $outFull ($rel -replace '/', '\')))
                } | ForEach-Object { $_.Name })
            Fail ("运行期 spawn 闭包不全：项目 assets/models 有 {0} 个文件，包内只有 {1} 个；缺：{2}" -f $projModels.Count, $pkgModels.Count, ($missingModel -join '、')) 'CLOSURE_MODEL_MISSING'
        }
        # §7.1：models_expected 只数 obj；obj+mtl 总数记 model_files_expected。
        $expectedObj = @($projModels | Where-Object { $_.Extension -ieq '.obj' }).Count
        $expectedModels = $expectedObj
        $packReport.closure.models_expected = $expectedObj
        $packReport.closure.model_files_expected = $projModels.Count
        $packReport.closure.models_in_level = 0
        $packReport.closure.models_in_pkg_obj = $pkgObj.Count
    }
    # models_in_pkg 保留为 obj+mtl 原始文件数（仅诊断，不再与 models_expected 直接比较）。
    $packReport.closure.models_in_pkg = $pkgModels.Count

    $landed = (Get-Content -LiteralPath (Join-Path $outFull 'game.release') -Raw -Encoding UTF8).Trim()
    if ($landed -ne $gameId) { Fail "game.release 内容不符：期望 $gameId 实际 $landed" 'ASSERT' }

    $landedBackend = (Get-Content -LiteralPath (Join-Path $outFull 'backend.txt') -Raw -Encoding UTF8).Trim()
    if ($landedBackend -ne $backend) { Fail "backend.txt 内容不符：期望 $backend 实际 $landedBackend" 'ASSERT' }
    if ($landedBackend -notin @('gl', 'vk')) { Fail "正式包后端非法：$landedBackend（只允许 gl/vk，默认 gl）" 'BACKEND' }
    if ($backend -ne 'gl' -and -not $PSBoundParameters.ContainsKey('Backend')) {
        Fail "默认包后端必须为 gl，实际 $backend（CPU 后端不得作为正式包）" 'BACKEND'
    }
    Write-Host "  [OK] 后端断言通过：backend=$landedBackend（GPU 直显默认路径）" -ForegroundColor Green

    # ---- 6. 指纹剥离（正式包默认做） ----
    Set-Stage 'strip'
    function Clear-RustFileNames([string]$path) {
        $bytes = [System.IO.File]::ReadAllBytes($path)
        $enc = [System.Text.Encoding]::GetEncoding(28591)
        $s = $enc.GetString($bytes)
        $rx = [regex]'[A-Za-z0-9_\-]{1,40}\.rs'
        # 路径形状标记：命中串里出现这些，就从标记处（而不是从串首）擦除，
        # 这样 `game.releasecrates\mainstream\src\lib.rs` 只擦掉 `crates\...lib.rs`，
        # 相邻的业务字样（game.release）保持原样。
        $markers = @('crates\', 'projects\', 'src\')
        $n = 0
        foreach ($m in $rx.Matches($s)) {
            $i = $m.Index
            $L = $m.Length
            $next = if (($i + $L) -lt $bytes.Length) { $bytes[$i + $L] } else { 0 }
            # 后一字节只要不是标识符字符就视为串尾（实测有 0x01/0x02 这类长度/分隔字节，
            # 只看 NUL/空格会漏掉一半）。
            if (($next -ge 0x30 -and $next -le 0x39) -or ($next -ge 0x41 -and $next -le 0x5A) -or
                ($next -ge 0x61 -and $next -le 0x7A) -or $next -eq 0x5F) { continue }
            $start = -1
            foreach ($mk in $markers) {
                $idx = $m.Value.LastIndexOf($mk)
                if ($idx -ge 0 -and ($start -lt 0 -or $idx -lt $start)) { $start = $idx }
            }
            if ($start -ge 0) {
                $from = $i + $start
            }
            else {
                # 裸文件名（lib.rs / class.rs）：仍要求前一字节不是标识符字符，避免误伤随机字节。
                $prev = if ($i -gt 0) { $bytes[$i - 1] } else { 0 }
                $identPrev = (($prev -ge 0x30 -and $prev -le 0x39) -or ($prev -ge 0x41 -and $prev -le 0x5A) -or
                    ($prev -ge 0x61 -and $prev -le 0x7A) -or $prev -eq 0x5F)
                if ($identPrev) { continue }
                $from = $i
            }
            for ($k = $from; $k -lt ($i + $L); $k++) { $bytes[$k] = 0 }
            $n++
        }
        if ($n -gt 0) { [System.IO.File]::WriteAllBytes($path, $bytes) }
        return $n
    }

    # 同一节的字符串可能是 UTF-16LE（宽字符），ASCII 视角里带 \0 隔断，必须单独再擦一遍。
    function Clear-RustFileNamesUtf16([string]$path) {
        $bytes = [System.IO.File]::ReadAllBytes($path)
        if ($bytes.Length -lt 4) { return 0 }
        $s = [System.Text.Encoding]::Unicode.GetString($bytes)
        $rx = [regex]'[A-Za-z0-9_\-]{1,40}\.rs'
        $markers = @('crates\', 'projects\', 'src\')
        $n = 0
        foreach ($m in $rx.Matches($s)) {
            $i = $m.Index
            $L = $m.Length
            $next = if (($i + $L) -lt $s.Length) { $s[$i + $L] } else { [char]0 }
            if ([char]::IsLetterOrDigit($next) -or $next -eq '_') { continue }
            $start = -1
            foreach ($mk in $markers) {
                $idx = $m.Value.LastIndexOf($mk)
                if ($idx -ge 0 -and ($start -lt 0 -or $idx -lt $start)) { $start = $idx }
            }
            if ($start -ge 0) { $from = $i + $start }
            else {
                $prev = if ($i -gt 0) { $s[$i - 1] } else { [char]0 }
                if ([char]::IsLetterOrDigit($prev) -or $prev -eq '_') { continue }
                $from = $i
            }
            for ($k = $from; $k -lt ($i + $L); $k++) {
                $b = $k * 2
                if (($b + 1) -lt $bytes.Length) { $bytes[$b] = 0; $bytes[$b + 1] = 0 }
            }
            $n++
        }
        if ($n -gt 0) { [System.IO.File]::WriteAllBytes($path, $bytes) }
        return $n
    }

    # 去掉 PE 可选头里的 IMAGE_DIRECTORY_ENTRY_DEBUG，避免正式包仍挂 CodeView
    # （即使 .pdb 路径已清零，RSDS 记录仍是调试段指纹）。
    function Clear-PeDebugDirectory([string]$path) {
        if (-not (Test-Path -LiteralPath $path)) { return $false }
        $b = [System.IO.File]::ReadAllBytes($path)
        if ($b.Length -lt 0x40) { return $false }
        $pe = [BitConverter]::ToInt32($b, 0x3C)
        if ($pe -le 0 -or ($pe + 24) -ge $b.Length) { return $false }
        if ($b[$pe] -ne 0x50 -or $b[$pe + 1] -ne 0x45) { return $false }
        $opt = $pe + 24
        if ($opt + 2 -gt $b.Length) { return $false }
        $magic = [BitConverter]::ToUInt16($b, $opt)
        $dd = if ($magic -eq 0x20B) { $opt + 112 } elseif ($magic -eq 0x10B) { $opt + 96 } else { return $false }
        $off = $dd + 6 * 8
        if (($off + 8) -gt $b.Length) { return $false }
        $rva = [BitConverter]::ToUInt32($b, $off)
        $size = [BitConverter]::ToUInt32($b, $off + 4)
        if ($rva -eq 0 -and $size -eq 0) { return $false }
        [Array]::Clear($b, $off, 8)
        [System.IO.File]::WriteAllBytes($path, $b)
        return $true
    }

    # 等长清零构建机/调试指纹字面量（不改 PE 偏移，不影响导出表/代码）。
    # -Narrow 供 pyflow.dll：只擦明确的构建路径/registry，不碰 `.pdb` 这类
    # 过短模式，避免误伤 CPython 自包含归档。
    function Clear-BuildFingerprints([string]$path, [switch]$Narrow) {
        if (-not (Test-Path -LiteralPath $path)) { return 0 }
        $bytes = [System.IO.File]::ReadAllBytes($path)
        if ($Narrow) {
            $needles = @(
                'cargo\registry', 'cargo/registry', 'rustc-demangle',
                'target\release', 'target/release', 'target\debug', 'target/debug',
                'E:\becf', 'E:/becf'
            )
        } else {
            $needles = @(
                'cargo\registry', 'cargo/registry', 'rustc-demangle',
                'mainstream.pdb', '.pdb', 'target\release', 'target/release',
                'target\debug', 'target/debug', 'E:\becf', 'E:/becf',
                'rustc\\', 'rustc', 'RSDS'
            )
        }
        $needles = $needles | Select-Object -Unique
        $n = 0
        foreach ($needle in $needles) {
            $pat = [System.Text.Encoding]::Latin1.GetBytes($needle)
            if ($pat.Length -eq 0) { continue }
            $limit = $bytes.Length - $pat.Length
            for ($i = 0; $i -le $limit; $i++) {
                $ok = $true
                for ($j = 0; $j -lt $pat.Length; $j++) {
                    if ($bytes[$i + $j] -ne $pat[$j]) { $ok = $false; break }
                }
                if ($ok) {
                    for ($j = 0; $j -lt $pat.Length; $j++) { $bytes[$i + $j] = 0 }
                    $n++
                    $i += $pat.Length - 1
                }
            }
        }
        if ($n -gt 0) { [System.IO.File]::WriteAllBytes($path, $bytes) }
        return $n
    }

    if (-not $NoStrip -and $profile -eq 'release') {
        Write-Host '[4/6] 擦除 .rs 文件名串 + 剥离 Rust/MIR/LLVM 指纹并扫描' -ForegroundColor Cyan
        foreach ($f in @($exeName) + $dlls) {
            # pyflow.dll 是 CPython 自包含包，内部有已压缩/已校验的 stdlib 归档；
            # 清零 .rs 串会破坏归档（表现为运行时又去找 python311.dll）。只对它做
            # 窄口径构建路径擦除，不做 .rs 清零。
            if ($f -ieq 'pyflow.dll') { continue }
            $p = Join-Path $outFull $f
            if (Test-Path -LiteralPath $p) {
                $c = Clear-RustFileNames $p
                $c16 = Clear-RustFileNamesUtf16 $p
                if (($c + $c16) -gt 0) { Write-Host "  $f 擦除 $c 处 ASCII + $c16 处 UTF-16 .rs 文件名串" -ForegroundColor DarkGray }
            }
        }
        # 公共 dll/exe 也带 cargo registry / rustc-demangle 路径；pyflow 用窄口径，
        # 其余用完整口径。必须在 script-embed 之前做，否则会改尾包。
        foreach ($f in @($exeName) + $dlls) {
            $p = Join-Path $outFull $f
            if (Test-Path -LiteralPath $p) {
                $bn = if ($f -ieq 'pyflow.dll') { Clear-BuildFingerprints $p -Narrow } else { Clear-BuildFingerprints $p }
                if ($bn -gt 0) { Write-Host "  $f 构建指纹等长清零 $bn 处" -ForegroundColor DarkGray }
                if (Clear-PeDebugDirectory $p) { Write-Host "  $f 已移除 PE Debug Directory" -ForegroundColor DarkGray }
            }
        }
        $stripScript = Join-Path $PSScriptRoot 'strip-rust-fingerprints.ps1'
        if (-not (Test-Path -LiteralPath $stripScript)) { Fail "缺少 $stripScript" 'STRIP' }
        $stripDir = Join-Path $root 'docs\验收'
        New-Item -ItemType Directory -Force -Path $stripDir | Out-Null
        $stripReport = Join-Path $stripDir ("strip-project-{0}.json" -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
        # 子进程输出落到独立日志文件，再由本脚本回显尾部：
        # 直接让 strip 子进程继承本脚本的 stdout（外层已重定向）会互相等管道，实测会永久挂住。
        $stripLog = [System.IO.Path]::ChangeExtension($stripReport, '.log')
        # strip-rust 以整个目录为输入，会顺带改写 pyflow.dll 与 mainstream.dll：
        # pyflow 是 CPython 自包含归档，mainstream 是 Python 宿主入口；objcopy 重写 PE
        # 会让 pyflow 初始化退回“找 python311.dll”。两者都先移出目录，剥离完再移回。
        # 二者的 A 类判据本就是 0（链接器已 strip=symbols+debug=0，无段可删），
        # 只做后面的等长路径擦除。
        $holdNames = @('pyflow.dll', 'mainstream.dll')
        $held = @{}
        foreach ($hn in $holdNames) {
            $hp = Join-Path $outFull $hn
            if (Test-Path -LiteralPath $hp) {
                $keep = Join-Path (Split-Path $outFull -Parent) ("{0}_hold_{1}.bin" -f ($hn -replace '\.dll$', ''), $PID)
                Move-Item -LiteralPath $hp -Destination $keep -Force
                $held[$hn] = $keep
            }
        }
        try {
            & "$PSHOME\pwsh.exe" -NoProfile -File $stripScript -Input $outFull -ReportJson $stripReport *> $stripLog
            $stripCode = $LASTEXITCODE
        }
        finally {
            foreach ($hn in $held.Keys) {
                if (Test-Path -LiteralPath $held[$hn]) {
                    Move-Item -LiteralPath $held[$hn] -Destination (Join-Path $outFull $hn) -Force
                }
            }
        }
        if (Test-Path -LiteralPath $stripLog) {
            Get-Content -LiteralPath $stripLog -Tail 40 | ForEach-Object { Write-Host "  $_" }
        }
        if ($stripCode -ne 0) { Fail "指纹剥离判据 A 未通过，报告：$stripReport（日志：$stripLog）" 'STRIP' }
        Write-Host "[OK] 指纹剥离通过：$stripReport" -ForegroundColor Green
    }
    else {
        Write-Host '[4/6] 跳过指纹剥离（-NoStrip 或 profile=full）' -ForegroundColor Yellow
    }

    # ---- 7. 宿主 dll 注入 + dll 哈希 ----
    Set-Stage 'host-inject'
    $dllManifest = New-Object System.Collections.Generic.List[object]
    $mainEngineHash = $null
    $mainEngineBytes = 0
    $mainOut = Join-Path $outFull 'mainstream.dll'

    foreach ($d in $dlls) {
        $p = Join-Path $outFull $d
        if (-not (Test-Path -LiteralPath $p)) { continue }
        $h = Get-Sha256 $p
        $len = (Get-Item -LiteralPath $p).Length
        if ($d -ieq 'mainstream.dll') {
            $mainEngineHash = $h
            $mainEngineBytes = $len
        }
        $dllManifest.Add([pscustomobject][ordered]@{ name = $d; sha256 = $h; bytes = [int64]$len; role = 'engine' })
    }

    if ($hostDllSrc) {
        if (-not (Test-Path -LiteralPath $mainOut)) { Fail '复制后缺少 mainstream.dll，无法注入宿主' 'HOST_DLL' }
        Copy-Item -LiteralPath $hostDllSrc -Destination $mainOut -Force
        $hostHash = Get-Sha256 $mainOut
        $hostBytes = (Get-Item -LiteralPath $mainOut).Length
        $dllManifest.Add([pscustomobject][ordered]@{ name = 'mainstream.dll'; sha256 = $hostHash; bytes = [int64]$hostBytes; role = 'host' })
        Write-Host ("[HOST] 引擎 mainstream.dll sha256={0}… ({1:N0} B)" -f $mainEngineHash.Substring(0, 16), $mainEngineBytes) -ForegroundColor Cyan
        Write-Host ("[HOST] 宿主 mainstream.dll sha256={0}… ({1:N0} B)" -f $hostHash.Substring(0, 16), $hostBytes) -ForegroundColor Cyan

        if ($profile -eq 'release') {
            $hb = [System.IO.File]::ReadAllBytes($mainOut)
            if ([System.Text.Encoding]::UTF8.GetString($hb).Contains('项目中心') -or
                [System.Text.Encoding]::Unicode.GetString($hb).Contains('项目中心')) {
                Fail '注入的宿主 mainstream.dll 含「项目中心」编辑器字样，拒绝出正式包。' 'EDITOR_DLL'
            }
        }
    }
    else {
        Write-Host '[WARN] 未注入宿主 dll，本包不可玩' -ForegroundColor Yellow
    }

    # ---- 7.4 去除构建机绝对路径/用户名（等长字节替换，不改 PE/偏移）----
    # 必须在脚本内嵌前做：BECFSCR1 尾块有 CRC，内嵌后不能再改 mainstream.dll。
    Set-Stage 'path-scrub'
    if (Test-Path -LiteralPath $mainOut) {
        $rn = Clear-RustFileNames $mainOut
        $r16 = Clear-RustFileNamesUtf16 $mainOut
        $bn = Clear-BuildFingerprints $mainOut
        if (($rn + $r16 + $bn) -gt 0) {
            Write-Host ("[STRIP] mainstream .rs 清零 {0}+{1} 处，构建指纹等长清零 {2} 处" -f $rn, $r16, $bn) -ForegroundColor Cyan
        }
    }
    # strip-rust / 宿主复制可能把公共 dll 或 mainstream 的 CodeView 又带回来；
    # 在脚本内嵌前对整包公共件做最后一次指纹/调试段清理。
    foreach ($f in @($exeName) + $dlls) {
        $p = Join-Path $outFull $f
        if (-not (Test-Path -LiteralPath $p)) { continue }
        $bn = if ($f -ieq 'pyflow.dll') { Clear-BuildFingerprints $p -Narrow } else { Clear-BuildFingerprints $p }
        $dbg = Clear-PeDebugDirectory $p
        if ($bn -gt 0 -or $dbg) { Write-Host ("  {0} 指纹={1} 调试目录={2}" -f $f, $bn, $dbg) -ForegroundColor DarkGray }
    }
    $scrubbedFiles = Remove-SensitiveBuildPaths $outFull
    if ($scrubbedFiles.Count -gt 0) {
        Write-Host ("[MINIMAL] 已等长擦除构建路径：{0} 个文件" -f $scrubbedFiles.Count) -ForegroundColor Cyan
    }

    # ---- 7.5 脚本编译产物内嵌 mainstream.dll（BECFSCR1 尾块）----
    # 必须是 mainstream.dll 的最后一次二进制修改：strip 与宿主注入都已完成。
    Set-Stage 'script-embed'
    if ($scriptSourceRels.Count -gt 0) {
        $bfpackExe = Join-Path $relDir 'bfpack.exe'
        if (-not (Test-Path -LiteralPath $bfpackExe -PathType Leaf)) {
            Fail "缺少 bfpack.exe（脚本内嵌器）：$bfpackExe" 'SCRIPT_EMBED_NO_TOOL'
        }
        $tmpSc = Join-Path $env:TEMP ("becf-scriptembed-{0}-{1}" -f $PID, (Get-Random))
        New-Item -ItemType Directory -Force -Path $tmpSc | Out-Null
        $scList = Join-Path $tmpSc 'scripts.json'
        (@($scriptSourceRels) | ConvertTo-Json -Compress -AsArray) | Set-Content -LiteralPath $scList -Encoding UTF8
        $scOut = Join-Path $tmpSc 'stdout.txt'
        $scErr = Join-Path $tmpSc 'stderr.txt'
        Write-Host ("[SCRIPT-EMBED] {0} 个脚本 → {1}" -f $scriptSourceRels.Count, $mainOut) -ForegroundColor DarkGray
        $sp = Start-Process -FilePath $bfpackExe -ArgumentList @('embed-scripts', '--project', $projFull, '--files', $scList, '--dll', $mainOut) `
            -NoNewWindow -Wait -PassThru -RedirectStandardOutput $scOut -RedirectStandardError $scErr
        $scText = (Read-TextAuto $scOut) + "`n" + (Read-TextAuto $scErr)
        foreach ($raw in ($scText -split "`r?`n")) {
            if ($raw -match '^\[scripts\]') { Write-Host "  $raw" -ForegroundColor DarkGray }
        }
        if ($sp.ExitCode -ne 0) {
            Fail "脚本内嵌失败（退出码 $($sp.ExitCode)）" 'SCRIPT_EMBED'
        }
        $mSc = [regex]::Match($scText, '\[scripts\]\s+embedded=(\d+)\s+bytes=(\d+)')
        if (-not $mSc.Success) { Fail '脚本内嵌器未输出契约行 [scripts] embedded=N bytes=B' 'SCRIPT_EMBED_CONTRACT' }
        $embeddedN = [int]$mSc.Groups[1].Value
        $embeddedB = [int64]$mSc.Groups[2].Value
        if ($embeddedN -ne $scriptSourceRels.Count) {
            Fail "脚本内嵌数不一致：embedded=$embeddedN != 闭包脚本数=$($scriptSourceRels.Count)" 'SCRIPT_EMBED_COUNT'
        }
        # inspect 复核清单条目
        $insOut = Join-Path $tmpSc 'inspect.txt'
        $insErr = Join-Path $tmpSc 'inspect.err.txt'
        $ip = Start-Process -FilePath $bfpackExe -ArgumentList @('inspect-scripts', $mainOut) `
            -NoNewWindow -Wait -PassThru -RedirectStandardOutput $insOut -RedirectStandardError $insErr
        $insText = (Read-TextAuto $insOut) + "`n" + (Read-TextAuto $insErr)
        $mIn = [regex]::Match($insText, '\[scripts\]\s+inspect\s+dll=.*?entries=(\d+)')
        if ($ip.ExitCode -ne 0 -or -not $mIn.Success -or [int]$mIn.Groups[1].Value -ne $embeddedN) {
            Fail "脚本尾块 inspect 校验失败（exit=$($ip.ExitCode)）" 'SCRIPT_EMBED_INSPECT'
        }
        $packReport.scripts_pack.status = 'ok'
        $packReport.scripts_pack.embedded = $embeddedN
        $packReport.scripts_pack.bytes = $embeddedB
        $packReport.scripts_pack.dll = 'mainstream.dll'
        $packReport.scripts_pack.entries = @($scriptSourceRels)
    }
    else {
        $packReport.scripts_pack.status = 'no-scripts'
    }
    # 包内彻底移除 scripts/（源码与独立 DLL 都不允许）
    if (Test-Path -LiteralPath (Join-Path $outFull 'scripts')) {
        Remove-Item -LiteralPath (Join-Path $outFull 'scripts') -Recurse -Force
    }
    # mainstream.dll 已被尾块改写：重算哈希并更新 dll 清单（去掉旧的同名条目）。
    if (Test-Path -LiteralPath $mainOut -PathType Leaf) {
        $newMainHash = Get-Sha256 $mainOut
        $newMainBytes = (Get-Item -LiteralPath $mainOut).Length
        for ($i = $dllManifest.Count - 1; $i -ge 0; $i--) {
            if ($dllManifest[$i].name -ieq 'mainstream.dll') { $dllManifest.RemoveAt($i) }
        }
        $dllManifest.Add([pscustomobject][ordered]@{ name = 'mainstream.dll'; sha256 = $newMainHash; bytes = [int64]$newMainBytes; role = 'host' })
        $hostHash = $newMainHash
        $hostBytes = $newMainBytes
    }

    # ---- 8. assets_manifest.json（becf.dist-manifest/v1） ----
    Set-Stage 'manifest'
    # 模型已编译进 .level：清单不再把 assets/models 散文件列为 kept（§7.4）。
    $keptForManifest = @($manifestKept)
    if ($levelInfo) {
        $keptForManifest = @($keptForManifest | Where-Object { $_.rel -notlike 'assets/models*' })
    }
    # 脚本已内嵌、音频已单文件：清单不再列 scripts/* 与 assets/audio* 的散文件条目。
    $keptForManifest = @($keptForManifest | Where-Object {
        $_.rel -notlike 'scripts/*' -and $_.rel -ne 'scripts' -and $_.rel -notlike 'assets/audio*'
    })
    if ($packReport.audio_bundle.status -eq 'ok') {
        $keptForManifest += [pscustomobject][ordered]@{
            kind   = 'audio-bundle'
            id     = 'assets'
            rel    = $packReport.audio_bundle.rel
            bytes  = $packReport.audio_bundle.bytes
            sha256 = $packReport.audio_bundle.sha256
            clips  = $packReport.audio_bundle.clips
        }
    }
    if ($levelInfo) {
        $levelSha = Get-Sha256 $levelInfo.path
        $levelEntry = [pscustomobject][ordered]@{
            kind      = 'level'
            id        = (Split-Path $levelInfo.rel -Leaf)
            rel       = $levelInfo.rel
            bytes     = $levelInfo.bytes
            sha256    = $levelSha
            models    = $levelInfo.models
            meshes    = $levelInfo.meshes
            triangles = $levelInfo.triangles
        }
        $keptForManifest += $levelEntry
    }
    $distManifest = [ordered]@{
        schema      = 'becf.dist-manifest/v1'
        project     = $projFull
        main_scene  = $mainScene
        csharp      = [ordered]@{
            compiled        = $packReport.csharp_pack.compiled
            dlls            = @($packReport.csharp_pack.dlls)
            sources_removed = $packReport.csharp_pack.sources_removed
        }
        scripts_bundle = [ordered]@{
            status   = $packReport.scripts_pack.status
            embedded = $packReport.scripts_pack.embedded
            bytes    = $packReport.scripts_pack.bytes
            dll      = 'mainstream.dll'
            entries  = @($packReport.scripts_pack.entries)
        }
        audio_bundle = [ordered]@{
            status = $packReport.audio_bundle.status
            rel    = $packReport.audio_bundle.rel
            clips  = $packReport.audio_bundle.clips
            bytes  = $packReport.audio_bundle.bytes
            sha256 = $packReport.audio_bundle.sha256
        }
        level       = if ($levelInfo) {
            [ordered]@{
                rel       = $levelInfo.rel
                bytes     = $levelInfo.bytes
                sha256    = (Get-Sha256 $levelInfo.path)
                models    = $levelInfo.models
                meshes    = $levelInfo.meshes
                triangles = $levelInfo.triangles
            }
        } else { $null }
        kept        = @($keptForManifest)
        excluded    = @($manifestExcluded)
        dlls        = $dllManifest.ToArray()
        generated_at = (Get-Date).ToString('yyyy-MM-ddTHH:mm:sszzz')
    }
    $distManifest | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $reportDir $manifestName) -Encoding UTF8

    # ---- 9. 递归自检：stage 里只允许本次生成的文件 ----
    Set-Stage 'selfcheck'
    $allowed = New-Object 'System.Collections.Generic.HashSet[string]'
    foreach ($n in @($exeName, 'becf.exe') + $dlls + @('game.release', 'backend.txt', '说明.txt')) {
        [void]$allowed.Add($n)
    }
    # 预编译 C# DLL 是新增的包内文件；源码 .cs 已在上一步删除。
    foreach ($d in @($csharpDllRels)) { [void]$allowed.Add($d) }
    if ($AllAssets) {
        foreach ($a in $assets) {
            $src = Join-Path $projFull $a
            if (-not (Test-Path -LiteralPath $src)) { continue }
            $aNorm = ($a.TrimEnd('/\') -replace '\\', '/')
            Get-ChildItem -LiteralPath $src -Recurse -File -Force | ForEach-Object {
                $rel = $aNorm + '/' + ($_.FullName.Substring($src.Length).TrimStart('\') -replace '\\', '/')
                [void]$allowed.Add($rel)
            }
        }
    }
    else {
        foreach ($k in $closure.kept) {
            if ($k.kind -in @('asset', 'audio')) {
                $exSet = @($k.exclude)
                Get-ChildItem -LiteralPath $k.src -Recurse -File -Force | ForEach-Object {
                    $rel = ($k.rel.TrimEnd('/') + '/' + ($_.FullName.Substring($k.src.Length).TrimStart('\') -replace '\\', '/'))
                    $skip = $false
                    foreach ($ex in $exSet) {
                        if ($ex -and $rel.StartsWith(($k.rel.TrimEnd('/') + '/' + $ex + '/'))) { $skip = $true }
                    }
                    if (-not $skip) { [void]$allowed.Add($rel) }
                }
            }
            else {
                [void]$allowed.Add($k.rel)
            }
        }
    }

    # [2.5/6] 生成的关卡文件不在闭包清单里，显式加入白名单。
    if ($levelInfo) { [void]$allowed.Add($levelInfo.rel) }
    # [2.5b] 关卡构建会把 MTL `map_Kd` 的贴图另存成 `scenes/textures/<asset>/<file>`
    # （引擎 level.rs 的"落盘副本"口径，贴图同时内嵌进 .level 的 tex/<id> 段）。
    # 这些文件属于关卡产物，和白名单里的 .level 一起算包内合法文件；
    # 不列白名单会被 9.1 的自检判成"清单外文件"而整包失败。
    $levelTexDir = Join-Path $outFull 'scenes\textures'
    if (Test-Path -LiteralPath $levelTexDir) {
        $texCount = 0
        Get-ChildItem -LiteralPath $levelTexDir -Recurse -File -Force -ErrorAction SilentlyContinue | ForEach-Object {
            $rel = $_.FullName.Substring($outFull.Length).TrimStart('\') -replace '\\', '/'
            if (-not $allowed.Contains($rel)) { [void]$allowed.Add($rel) }
            $texCount++
        }
        if ($texCount -gt 0) { Write-Host ("  [OK] 关卡贴图副本 {0} 个（scenes/textures/**，已列入白名单）" -f $texCount) -ForegroundColor DarkGray }
    }
    # [4.7] 音频单文件（可能是包根的 `assets`，也可能是 assets/assets）。
    if ($packReport.audio_bundle.status -eq 'ok') { [void]$allowed.Add($packReport.audio_bundle.rel) }

    $extraFiles = New-Object System.Collections.Generic.List[string]
    Get-ChildItem -LiteralPath $outFull -Recurse -File -Force | ForEach-Object {
        $rel = $_.FullName.Substring($outFull.Length).TrimStart('\') -replace '\\', '/'
        if (-not $allowed.Contains($rel)) { $extraFiles.Add($rel) }
    }
    if ($extraFiles.Count -gt 0) {
        foreach ($f in $extraFiles) { Write-Host "  [EXTRA] $f" -ForegroundColor Red }
        Fail "stage 中存在清单外文件（多一个都不允许）：$($extraFiles -join '、')" 'EXTRA_FILES'
    }

    # ---- 9.2 最小信息暴露断言（包内扫描，0 命中才过）----
    Set-Stage 'minimal-exposure'
    try { $packReport.minimal_exposure = Invoke-MinimalExposureScan $outFull }
    catch {
        Write-Host ("  [MINIMAL][EXC] {0}: {1}" -f $_.Exception.GetType().FullName, $_.Exception.Message) -ForegroundColor Red
        Write-Host $_.ScriptStackTrace -ForegroundColor Red
        throw
    }
    $me = $packReport.minimal_exposure
    if ($me.status -ne 'ok') {
        foreach ($h in @($me.hits)) { Write-Host ("  [LEAK] {0} :: {1}" -f $h.file, $h.literal) -ForegroundColor Red }
        foreach ($f in @($me.forbidden)) { Write-Host ("  [DEBUG-FILE] {0}" -f $f) -ForegroundColor Red }
        Fail ("最小信息暴露断言失败：字面量命中 {0}，禁止文件 {1}" -f $me.hit_count, $me.forbidden_count) 'MINIMAL_EXPOSURE'
    }
    Write-Host ("  [MINIMAL_EXPOSURE] ok scanned={0} hits=0 forbidden=0" -f $me.scanned) -ForegroundColor Green

    # ---- 9.5 运行冒烟（用包内宿主 + 包内资产真跑 300 帧） ----
    # 反例（2026-12-13 飞机大战）：pack 时 csc 预检用新引擎通过，包内却是 16:44 旧宿主，
    # 运行期 C# 编译 CS0246 → 玩家/HUD 全无，但 pack_report 仍 ok=true。冒烟把
    # 「打包成功但包不可运行」判成失败。
    Set-Stage 'run-smoke'
    # language / scripts_checked：包内脚本的语言集合与个数（四语言项目 gate 用；
    # 无宿主的包也照记，方便 gate 断言「四个语言都进包」）。
    $langs = New-Object 'System.Collections.Generic.HashSet[string]'
    $scriptCount = 0
    if ($closure) {
        foreach ($s in @($closure.scripts)) {
            $scriptCount++
            switch -Regex ($s) {
                '\.cs$' { [void]$langs.Add('cs') }
                '\.becf$' { [void]$langs.Add('becf') }
                '\.lua$' { [void]$langs.Add('lua') }
                '\.py$' { [void]$langs.Add('py') }
                default { [void]$langs.Add('other') }
            }
        }
    }
    $langList = @($langs | Sort-Object)
    if ($csharpDllRels.Count -gt 0 -and -not $closure) {
        # -AllAssets 没有 closure 的脚本清单；预编译 DLL 就是实际运行的 C# 脚本。
        $scriptCount += $csharpDllRels.Count
        [void]$langs.Add('cs')
        $langList = @($langs | Sort-Object)
    }
    $packReport.run_smoke.language = ($langList -join ',')
    $packReport.run_smoke.scripts_checked = $scriptCount
    # 2026-12-15：正式包（release + 本次真编译）里 mainstream.dll 就是 game_only 玩法宿主，
    # 它本身可玩 —— 以前只认 `-HostDll`/build.json host_dll，导致「没有额外宿主 dll」的
    # 2D 项目被标 skipped-no-host、跑不出冒烟，打包=不可验收。现在：本次真编译出的
    # 正式包也做冒烟（-SkipBuild 且未注入宿主时仍跳过，因为 dll 来源不明）。
    $smokeable = [bool]$hostDllSrc -or (($profile -eq 'release') -and (-not $SkipBuild))
    if (-not $smokeable) {
        # 没有玩法宿主的包不是可玩包：不做运行冒烟，但明确记录（不伪装成通过）。
        $packReport.run_smoke.status = 'skipped-no-host'
        $packReport.run_smoke.detail = '未注入宿主 dll 且未做本次正式编译（-SkipBuild）：本包只做结构门禁，不可玩'
        Write-Host "  [WARN] $($packReport.run_smoke.detail)" -ForegroundColor Yellow
        $smokeDir = $null
    }
    else {
    $smokeDir = Join-Path ([System.IO.Path]::GetTempPath()) ("becf-smoke-{0}-{1}" -f $PID, (Get-Random -Maximum 99999))
    New-Item -ItemType Directory -Force -Path $smokeDir | Out-Null
    # 冒烟必须在独立副本里跑：不能以 OutDir 为 cwd，否则 release 即使在
    # --runlog 下也可能把 logs/run 写进正式包；副本跑完随 smokeDir 一起删。
    $smokeRun = Join-Path $smokeDir 'run'
    New-Item -ItemType Directory -Force -Path $smokeRun | Out-Null
    Get-ChildItem -LiteralPath $outFull -Force |
        Where-Object { $_.Name -notin @('logs', 'target', 'pack_report.json', 'assets_manifest.json') } |
        ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination $smokeRun -Recurse -Force }
    $smokeFrames = 300
    $smokePngArg = Join-Path $smokeDir 'smoke.png'
    $smokeOut = Join-Path $smokeDir 'run.out.txt'
    $smokeErr = Join-Path $smokeDir 'run.err.txt'
    $prevCache = $env:BECF_CSHARP_CACHE
    $smokeExit = -1
    $smokeDetail = ''
    try {
        # 运行期 C# 缓存默认落 <cwd>\target\csharp_cache；冒烟时改到临时目录，
        # 否则包内会被塞进 target/（交付物禁止项）。
        $env:BECF_CSHARP_CACHE = Join-Path $smokeDir 'csharp_cache'
        $smokeArgs = @('--play', '--capture', $smokePngArg, '--capture-after', "$smokeFrames")
        $proc = Start-Process -FilePath (Join-Path $smokeRun $exeName) -ArgumentList $smokeArgs `
            -WorkingDirectory $smokeRun -PassThru -RedirectStandardOutput $smokeOut -RedirectStandardError $smokeErr
        $finished = $proc.WaitForExit(180000)
        if ($finished) { $smokeExit = $proc.ExitCode }
        else {
            try { $proc.Kill() } catch {}
            $smokeDetail = '运行超时 180s 未退出'
        }
    }
    finally {
        if ($null -eq $prevCache) { Remove-Item Env:\BECF_CSHARP_CACHE -ErrorAction SilentlyContinue }
        else { $env:BECF_CSHARP_CACHE = $prevCache }
    }

    $smokeErrText = if (Test-Path -LiteralPath $smokeErr) { Get-Content -LiteralPath $smokeErr -Raw -Encoding UTF8 } else { '' }
    $smokePngFile = @(Get-ChildItem -LiteralPath $smokeDir -Filter '*.png' -File -ErrorAction SilentlyContinue | Sort-Object Length -Descending)
    $smokeJsonFile = @(Get-ChildItem -LiteralPath $smokeDir -Filter '*.json' -File -ErrorAction SilentlyContinue)
    $scriptStarted = 0
    $scriptFailed = 0
    $scriptSkippedDisabled = 0
    $scriptSkippedInactive = 0
    $scriptFailedReason = ''
    # 优先抓引擎在“真实启动脚本”处输出的稳定机器可读行（单行 stderr）：
    #   [scripts] play started=3 skipped_disabled=0 skipped_inactive=0 failed=0
    # 多次 play/重开时取最后一条；键边界用负向回顾，避免 script_started= 误匹配。
    $playLineMatches = [regex]::Matches($smokeErrText, '(?m)^\[scripts\] play\b[^\r\n]*')
    if ($playLineMatches.Count -gt 0) {
        $playLine = $playLineMatches[$playLineMatches.Count - 1].Value
        $mm = [regex]::Match($playLine, '(?<![A-Za-z0-9_])started=(\d+)')
        if ($mm.Success) { $scriptStarted = [int]$mm.Groups[1].Value }
        $mm = [regex]::Match($playLine, '(?<![A-Za-z0-9_])failed=(\d+)')
        if ($mm.Success) { $scriptFailed = [int]$mm.Groups[1].Value }
        $mm = [regex]::Match($playLine, 'skipped_disabled=(\d+)')
        if ($mm.Success) { $scriptSkippedDisabled = [int]$mm.Groups[1].Value }
        $mm = [regex]::Match($playLine, 'skipped_inactive=(\d+)')
        if ($mm.Success) { $scriptSkippedInactive = [int]$mm.Groups[1].Value }
        $rm = [regex]::Match($playLine, 'failed_reason="([^"]*)"')
        if ($rm.Success) { $scriptFailedReason = $rm.Groups[1].Value }
    }
    else {
        # 兜底：旧引擎没有稳定行时，仍按最后一个 started=/failed= 数字匹配。
        $m = [regex]::Matches($smokeErrText, 'started=(\d+)')
        if ($m.Count -gt 0) { $scriptStarted = [int]$m[$m.Count - 1].Groups[1].Value }
        $m = [regex]::Matches($smokeErrText, 'failed=(\d+)')
        if ($m.Count -gt 0) { $scriptFailed = [int]$m[$m.Count - 1].Groups[1].Value }
    }
    $csExecOk = ($smokeErrText -match '\[script-lang\] language=cs exec=ok')
    $langOkCount = ([regex]::Matches($smokeErrText, '\[script-lang\] language=\w+ exec=ok')).Count
    # 各项目宿主日志口径不同：HUD 文本被脚本写过（`hud.xxx → "..."`）或显式
    # 「脚本已加载/已启动」同样证明脚本真跑起来了。
    $hudWriteCount = ([regex]::Matches($smokeErrText, 'hud\.[\w.]+\s*→\s*"')).Count
    $scriptAliveHint = ($smokeErrText -match '脚本已加载|脚本已启动|Play 开始')
    $scriptFailLine = ($smokeErrText -match '脚本失败')
    $modelsLoaded = 0
    $mm = [regex]::Matches($smokeErrText, '模型\s+(\d+)')
    if ($mm.Count -gt 0) { $modelsLoaded = [int]$mm[$mm.Count - 1].Groups[1].Value }
    # 2026-12-15：`LevelGame` 宿主只打英文口径 `[level] mounted path=main.level … models=N`，
    # 没有「模型 N」这一行。不认它的话纯 2D 包永远 models_loaded=0 被判不可玩。
    if ($modelsLoaded -eq 0) {
        $lm = [regex]::Matches($smokeErrText, '\[level\] mounted[^\r\n]*models=(\d+)')
        if ($lm.Count -gt 0) { $modelsLoaded = [int]$lm[$lm.Count - 1].Groups[1].Value }
    }
    # 纯 2D 项目本来就没有模型：`models_in_level==0` 时改用「首帧可绘制节点/asset segment」计数，
    # 否则纯 2D 包会被"models_loaded<1"判死（3D 项目仍走上面 level/models 口径）。
    $modelsInLevelForSmoke = 0
    if ($levelInfo) { $modelsInLevelForSmoke = [int]$levelInfo.models }
    if ($modelsInLevelForSmoke -eq 0) {
        $mm2 = [regex]::Matches($smokeErrText, '\[editor-render\] 首帧：可绘制节点=(\d+)')
        if ($mm2.Count -gt 0) { $modelsLoaded = [int]$mm2[$mm2.Count - 1].Groups[1].Value }
        else { $modelsLoaded = ([regex]::Matches($smokeErrText, '\[asset\] (?:level=\S+ )?segment=')).Count }
        if ($modelsLoaded -lt 1) {
            # 最后一道：游戏宿主里精灵/瓦片实际提交了 quad 也算"加载了东西"。
            $mm3 = [regex]::Matches($smokeErrText, '\[sprite\] quads=(\d+)')
            if ($mm3.Count -gt 0) { $modelsLoaded = [int]$mm3[$mm3.Count - 1].Groups[1].Value }
        }
    }
    $levelMounted = [bool]($smokeErrText -match '\[level\] mounted')

    $packReport.run_smoke.status = 'run'
    $packReport.run_smoke.exit = [int]$smokeExit
    $packReport.run_smoke.frame_png = if ($smokePngFile.Count -gt 0) { $smokePngFile[0].Name } else { $null }
    $packReport.run_smoke.frame_json = if ($smokeJsonFile.Count -gt 0) { $smokeJsonFile[0].Name } else { $null }
    $packReport.run_smoke.script_started = $scriptStarted
    $packReport.run_smoke.script_failed = $scriptFailed
    $packReport.run_smoke.script_skipped_disabled = $scriptSkippedDisabled
    $packReport.run_smoke.script_skipped_inactive = $scriptSkippedInactive
    $packReport.run_smoke.script_failed_reason = $scriptFailedReason
    $packReport.run_smoke.language_cs_exec_ok = [bool]$csExecOk
    $packReport.run_smoke.models_loaded = $modelsLoaded
    $packReport.run_smoke.level_mounted = $levelMounted
    if ($levelInfo) { $packReport.run_smoke.models_in_level = $levelInfo.models }

    $smokeProblems = New-Object System.Collections.Generic.List[string]
    if ($smokeExit -ne 0) { $smokeProblems.Add("退出码 $smokeExit（期望 0）$smokeDetail") }
    if ($smokePngFile.Count -eq 0 -or $smokePngFile[0].Length -le 1024) { $smokeProblems.Add("没有出帧（$smokeFrames 帧后应写 PNG/JSON）") }
    if ($smokeJsonFile.Count -eq 0) { $smokeProblems.Add("缺少抓帧 JSON") }
    $scriptKept = @()
    if ($closure) { $scriptKept = @($closure.kept | Where-Object { $_.kind -eq 'script' }) }
    $sourceCs = @()
    if ($closure) { $sourceCs = @($closure.scripts | Where-Object { $_ -match '\.cs$' }) }
    $hasScripts = ($scriptKept.Count -gt 0) -or ($csharpDllRels.Count -gt 0)
    $scriptProof = ($scriptStarted -ge 1 -and $scriptFailed -eq 0) -or ($langOkCount -ge 1) -or ($hudWriteCount -ge 1) -or $scriptAliveHint
    if ($hasScripts -and ($scriptFailLine -or $scriptFailed -gt 0 -or -not $scriptProof)) {
        $reasonPart = if ($scriptFailedReason) { " failed_reason=$scriptFailedReason" } else { '' }
        $smokeProblems.Add("脚本未跑起来（started=$scriptStarted failed=$scriptFailed lang_ok=$langOkCount hud_write=$hudWriteCount 脚本失败行=$scriptFailLine$reasonPart）")
    }
    $hasCs = ($sourceCs.Count -gt 0) -or ($csharpDllRels.Count -gt 0)
    if ($hasCs -and -not $csExecOk) { $smokeProblems.Add('缺 [script-lang] language=cs exec=ok（包内宿主 C# 编译/执行没通过）') }
    if ($levelInfo -and $levelInfo.models -gt 0) {
        # 规范 §7.7：关卡包冒烟必须挂载且 models_loaded>=1。
        if (-not $levelMounted) {
            $smokeProblems.Add('冒烟日志缺少 [level] mounted（关卡未被宿主挂载或挂载失败）')
        }
        if ($modelsLoaded -lt 1) {
            $smokeProblems.Add("models_loaded=$modelsLoaded < 1（关卡内模型未被宿主加载）")
        }
    }
    elseif ($closure -and $closure.closure_policy -eq 'runtime-spawn' -and $pkgModels.Count -gt 0 -and $modelsLoaded -lt 1) {
        # 无 main_scene 的旧逃生口：runtime-spawn 项目仍按散放模型计数判罚。
        $smokeProblems.Add('运行期没有加载到任何模型（runtime-spawn 项目的模型加载计数 0）')
    }
    if ($smokeProblems.Count -gt 0) {
        $packReport.run_smoke.status = 'failed'
        $packReport.run_smoke.detail = ($smokeProblems -join '；')
        # 冒烟证据留档（rollback 后仍可查）。
        $keepDir = Join-Path $projFull 'logs'
        New-Item -ItemType Directory -Force -Path $keepDir | Out-Null
        $evidence = New-Object System.Collections.Generic.List[object]
        foreach ($p in @($smokeOut, $smokeErr)) { if ($p -and (Test-Path -LiteralPath $p)) { $evidence.Add((Get-Item -LiteralPath $p)) } }
        foreach ($p in @($smokePngFile) + @($smokeJsonFile)) { if ($p) { $evidence.Add($p) } }
        foreach ($x in $evidence) {
            Copy-Item -LiteralPath $x.FullName -Destination (Join-Path $keepDir ("pack_smoke_" + $x.Name)) -Force
        }
        # 失败也要把独立冒烟目录清掉；证据已复制到项目 logs。
        Add-Cleanup "smoke temp removed: $smokeDir"
        Remove-Item -LiteralPath $smokeDir -Recurse -Force -ErrorAction SilentlyContinue
        Fail ("运行冒烟失败：" + $packReport.run_smoke.detail + "（宿主/包内 dll 版本、工作目录、抓帧参数任一不符都会到这里；证据见 logs\pack_smoke_*）") 'RUN_SMOKE'
    }
    $packReport.run_smoke.status = 'ok'
    # 成功也留一份冒烟证据（帧 + 日志），否则 temp 一删就只剩文件名。
    $keepDir = Join-Path $projFull 'logs'
    New-Item -ItemType Directory -Force -Path $keepDir | Out-Null
    foreach ($x in @(Get-Item -LiteralPath $smokeOut, $smokeErr -ErrorAction SilentlyContinue) + @($smokePngFile) + @($smokeJsonFile)) {
        if ($x) { Copy-Item -LiteralPath $x.FullName -Destination (Join-Path $keepDir ("pack_smoke_" + $x.Name)) -Force -ErrorAction SilentlyContinue }
    }
    Write-Host ("  [SMOKE] exit={0} frame={1} started={2} failed={3} cs_exec_ok={4} models={5} level_mounted={6} language={7} scripts={8}" -f `
            $smokeExit, $packReport.run_smoke.frame_png, $scriptStarted, $scriptFailed, $csExecOk, $modelsLoaded, $levelMounted, $packReport.run_smoke.language, $scriptCount) -ForegroundColor Green
    Add-Cleanup "smoke temp removed: $smokeDir"
    Remove-Item -LiteralPath $smokeDir -Recurse -Force -ErrorAction SilentlyContinue
    # 正式包白名单门禁：smoke 已移到独立副本，但仍要把 staging 里任何 logs/调试件清掉并断言。
    $junkLogs = Join-Path $outFull 'logs'
    if (Test-Path -LiteralPath $junkLogs) { Remove-Item -LiteralPath $junkLogs -Recurse -Force }
    $topAllowed = @($exeName, 'mainstream.dll', 'pyflow.dll', 'Secondaryflow.dll',
        'renderflow.dll', 'modelflowpoint.dll', 'scenes', 'assets', '说明.txt', 'backend.txt', 'game.release')
    $deliveryViolations = New-Object System.Collections.Generic.List[string]
    Get-ChildItem -LiteralPath $outFull -Force | ForEach-Object {
        if ($_.Name -notin $topAllowed) { $deliveryViolations.Add($_.Name) }
    }
    Get-ChildItem -LiteralPath $outFull -Recurse -Force -Directory -ErrorAction SilentlyContinue | ForEach-Object {
        if ($_.Name -in @('logs', 'target', 'scripts', 'csharp_cache') -or $_.Name -like '__becf_tmp_*' -or $_.Name -like 'becf-smoke-*') {
            $deliveryViolations.Add(($_.FullName.Substring($outFull.Length).TrimStart('\')))
        }
    }
    Get-ChildItem -LiteralPath $outFull -Recurse -File -Force -ErrorAction SilentlyContinue | ForEach-Object {
        if ($_.Name -match '\.(pdb|rlib|d|o|obj|lib|exp|map)$' -or
            $_.Name -in @('pack_report.json', 'assets_manifest.json') -or
            $_.Name -like '__becf_tmp_*' -or $_.Name -like 'becf-smoke-*') {
            $deliveryViolations.Add(($_.FullName.Substring($outFull.Length).TrimStart('\')))
        }
    }
    if ($deliveryViolations.Count -gt 0) {
        foreach ($v in $deliveryViolations) { Write-Host "  [DELIVERY] $v" -ForegroundColor Red }
        Fail ("正式包白名单门禁失败：" + ($deliveryViolations -join '、')) 'DELIVERY_WHITELIST'
    }
    if (Test-Path -LiteralPath (Join-Path $outFull 'target')) {
        Fail '冒烟运行在包内创建了 target/（运行期 C# 缓存没被 BECF_CSHARP_CACHE 重定向）' 'JUNK_IN_PACKAGE'
    }
    }

    # ---- 10. pack_report.json（成功态） ----
    Set-Stage 'finalize'
    $packReport.ok = $true
    $packReport.kept = @($manifestKept)
    $packReport.excluded = @($manifestExcluded)
    $packReport.dlls = $dllManifest.ToArray()
    $packReport.staging = $stageFull
    $packReport.cleanup = $cleanupLog.ToArray()
    $packReport.elapsed_ms = [int]$sw.ElapsedMilliseconds
    $allFiles = @(Get-ChildItem -LiteralPath $outFull -Recurse -File -Force -ErrorAction SilentlyContinue)
    $packReport.files = [ordered]@{
        count = $allFiles.Count
        bytes = [int64](($allFiles | Measure-Object -Property Length -Sum).Sum)
    }
    if ($levelInfo) {
        $packReport.level = [ordered]@{
            rel       = $levelInfo.rel
            bytes     = $levelInfo.bytes
            sha256    = Get-Sha256 $levelInfo.path
            models    = $levelInfo.models
            meshes    = $levelInfo.meshes
            triangles = $levelInfo.triangles
        }
    }

    Get-ChildItem -LiteralPath $outFull -File -Force |
        Select-Object Name, @{n = 'KB'; e = { [math]::Round($_.Length / 1KB, 1) } }, LastWriteTime |
        Format-Table -AutoSize | Out-Host

    # ---- 11. 原子替换目标 + 删除回滚位 ----
    Set-Stage 'swap'
    if (Test-Path -LiteralPath $targetFull) {
        Fail "替换前目标仍存在（预期已改名备份）：$targetFull" 'SWAP'
    }
    Move-Item -LiteralPath $stageFull -Destination $targetFull
    $stageFull = $null
    if ($hadBackup -and $backupFull -and (Test-Path -LiteralPath $backupFull)) {
        Remove-Item -LiteralPath $backupFull -Recurse -Force
        Add-Cleanup "rollback backup removed after successful swap: $backupFull"
        $packReport.rollback = [ordered]@{ action = 'committed'; backup = $backupFull; removed = $true }
    }
    else {
        $packReport.rollback = $null
    }
    $packReport.staging = $null
    $packReport.stage = 'done'
    $packReport.cleanup = $cleanupLog.ToArray()
    $packReport.elapsed_ms = [int]$sw.ElapsedMilliseconds
    # 路径擦除会改变 dll 哈希；报告必须给落盘实际值，不能只写构建源值。
    $actualPy = Join-Path $targetFull 'pyflow.dll'
    if (Test-Path -LiteralPath $actualPy) {
        $actualPyHash = Get-Sha256 $actualPy
        $actualPyBytes = (Get-Item -LiteralPath $actualPy).Length
        if ($packReport.pyflow) {
            $packReport.pyflow['actual_sha256'] = $actualPyHash
            $packReport.pyflow['actual_bytes'] = [int64]$actualPyBytes
        }
    }
    foreach ($d in $packReport.dlls) {
        $df = Join-Path $targetFull $d.name
        if (Test-Path -LiteralPath $df) {
            $d.sha256 = Get-Sha256 $df
            $d.bytes = [int64](Get-Item -LiteralPath $df).Length
        }
    }
    # dist-manifest 也必须回填落盘哈希；它在 staging 阶段先写过一次，路径擦除后会过期。
    if ($distManifest) {
        foreach ($d in $distManifest.dlls) {
            $df = Join-Path $targetFull $d.name
            if (Test-Path -LiteralPath $df) {
                $d.sha256 = Get-Sha256 $df
                $d.bytes = [int64](Get-Item -LiteralPath $df).Length
            }
        }
        $distManifest.generated_at = (Get-Date).ToString('yyyy-MM-ddTHH:mm:sszzz')
        $distManifest | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $reportDir $manifestName) -Encoding UTF8
    }
    # 包内不再有报告文件，files 统计就是纯交付物；报告只写包外。
    $allAfter = @(Get-ChildItem -LiteralPath $targetFull -Recurse -File -Force -ErrorAction SilentlyContinue)
    $packReport.files = [ordered]@{
        count = $allAfter.Count
        bytes = [int64](($allAfter | Measure-Object -Property Length -Sum).Sum)
    }

    # 仅当本轮直接构建到仓库 target\release 时，才需要恢复开发版 mainstream.dll。
    # 默认 -TargetDir=E:\becf\target_pack，开发版 target\release 从未被覆盖，无需恢复。
    $repoTarget = Join-Path $root 'target'
    if (-not $SkipBuild -and $profile -eq 'release' -and ($targetDirFull -eq $repoTarget)) {
        Write-Host '[5/6] 恢复开发版 mainstream.dll（target\release）' -ForegroundColor Cyan
        & cargo +nightly build --release -p mainstream | Out-Null
        if ($LASTEXITCODE -ne 0) { Write-Host '[WARN] 开发版 mainstream 恢复失败（包已完成，不影响交付）' -ForegroundColor Yellow }
    }

    Write-Host "`n[OK] 项目包已输出：$targetFull" -ForegroundColor Green
    Emit-PackJson
    exit 0
}
catch {
    # ---- 失败：记录错误、清理 staging、回滚旧目标 ----
    $errObj = $_.Exception
    $file = $PSCommandPath
    $line = 0
    $code = 'PACK_FAIL'
    $message = $errObj.Message
    # Fail 记录的调用点（throw 字符串不会保留原 pscustomobject）。
    if ($script:failCode) { $code = $script:failCode }
    if ($script:failFile) { $file = $script:failFile }
    if ($script:failLine) { $line = [int]$script:failLine }
    else {
        try { $line = $_.InvocationInfo.ScriptLineNumber; $file = $_.InvocationInfo.ScriptName } catch {}
    }
    $packReport.ok = $false
    # 错误归因到具体步骤：默认 PACK_FAIL 换成 FAIL@<stage>（如 FAIL@run-smoke、
    # FAIL@strip），并在 0xE9（对端管道已断，通常是父进程被结束）时点明不是规则失败。
    if ($code -eq 'PACK_FAIL') { $code = "FAIL@$($packReport.stage)" }
    if ($message -match '0xE9|管道的另一端上无任何进程') {
        $message = "$message（控制台/管道已断开：通常是外层 pwsh 被强制结束导致，不是打包规则失败；staging 已按回滚流程恢复）"
    }
    $packReport.stage = "failed:$($packReport.stage)"
    $packReport.errors += [ordered]@{ file = $file; line = [int]$line; code = $code; message = $message }
    $packReport.elapsed_ms = [int]$sw.ElapsedMilliseconds

    if ($stageFull -and (Test-Path -LiteralPath $stageFull)) {
        Remove-Item -LiteralPath $stageFull -Recurse -Force -ErrorAction SilentlyContinue
        Add-Cleanup "failed staging removed: $stageFull"
        $stageFull = $null
    }

    if ($backupFull -and (Test-Path -LiteralPath $backupFull)) {
        if (Test-Path -LiteralPath $targetFull) {
            Remove-Item -LiteralPath $targetFull -Recurse -Force -ErrorAction SilentlyContinue
        }
        Rename-Item -LiteralPath $backupFull -NewName (Split-Path $targetFull -Leaf) -ErrorAction SilentlyContinue
        $packReport.rollback = [ordered]@{ action = 'restored-from-backup'; backup = $backupFull }
        Add-Cleanup "rollback backup restored: $targetFull"
    }
    $packReport.cleanup = $cleanupLog.ToArray()

    # 失败报告只落包外 reportDir；目标目录不写任何报告，避免污染旧包。
    try {
        $packReport | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $reportDir $reportName) -Encoding UTF8
    }
    catch { Write-Host "[WARN] 失败报告写入异常：$($_.Exception.Message)" -ForegroundColor Yellow }

    Write-Host "[FAIL] $message" -ForegroundColor Red
    Emit-PackJson
    exit 1
}
