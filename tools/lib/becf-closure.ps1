# BECF 打包闭包收集辅助（只读取/计算，不复制、不删除任何文件）。
#
# 口径（与 projects/_asset_pipeline/pack-closure.ps1 对齐）：
#   1. 以 project.json.main_scene 为唯一根场景；
#   2. 扫场景文本：
#        component <n> Mesh   volume <vol> segment <asset_id>
#        component <n> Script event <ev> path <scripts/xxx>
#        component <n> Sprite texture <assets/...> cell_w <w> region <x,y,w,h>
#        component <n> SpriteAnimation sequence <a.png,b.png,...> fps <n>
#   3. 资产解析：assets/models/<id>/asset.json（目录资产）优先，
#      其次历史平铺 assets/models/<id>.obj + <id>.mtl；
#   4. 目录资产 asset.json.test_only == true 时默认排除（-IncludeTestOnly 可强制保留）；
#   5. 收集结果命中禁名（unnamed_obj / unnamed_glb / p0i_obj_）时由调用方决定 Fail；
#   6. 解析不到的资产 / 脚本、main_scene 缺失等通过返回值的 missing 列出，由调用方 Fail。
#
# 本文件被 tools/pack-project.ps1 dot-source，不单独执行。

function Get-BecfDirSize {
    param([Parameter(Mandatory)][string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) { return 0 }
    $item = Get-Item -LiteralPath $Path -Force
    if (-not $item.PSIsContainer) { return [int64]$item.Length }
    $sum = (Get-ChildItem -LiteralPath $Path -Recurse -File -Force -ErrorAction SilentlyContinue |
        Measure-Object -Property Length -Sum).Sum
    if ($null -eq $sum) { return [int64]0 }
    return [int64]$sum
}

function ConvertTo-BecfRelPath {
    # 统一成正斜杠的项目相对路径（manifest / 日志口径）。
    param([Parameter(Mandatory)][string]$Path)
    return ($Path -replace '\\', '/')
}

function Test-BecfPathInside {
    # 防止场景里的 segment/path 用 ../ 跳出项目根。
    param(
        [Parameter(Mandatory)][string]$FullPath,
        [Parameter(Mandatory)][string]$RootFull
    )
    $root = $RootFull.TrimEnd('\') + '\'
    $full = [System.IO.Path]::GetFullPath($FullPath)
    return $full.StartsWith($root, [System.StringComparison]::OrdinalIgnoreCase)
}

function Get-BecfSceneClosure {
    param(
        [Parameter(Mandatory)][string]$ProjectFull,
        [Parameter(Mandatory)][string]$MainSceneRel,
        [switch]$IncludeTestOnly,
        [string[]]$ForbiddenNames = @('unnamed_obj', 'unnamed_glb', 'p0i_obj_')
    )

    $projRoot = $ProjectFull.TrimEnd('\')
    $sceneRel = ConvertTo-BecfRelPath $MainSceneRel
    $sceneAbs = Join-Path $projRoot ($sceneRel -replace '/', '\')

    $result = [ordered]@{
        main_scene      = $sceneRel
        scene_abs       = $sceneAbs
        segments        = New-Object System.Collections.Generic.List[string]
        scripts         = New-Object System.Collections.Generic.List[string]
        audio_clips     = New-Object System.Collections.Generic.List[string]
        kept            = New-Object System.Collections.Generic.List[object]
        excluded        = New-Object System.Collections.Generic.List[object]
        missing         = New-Object System.Collections.Generic.List[string]
        warnings        = New-Object System.Collections.Generic.List[string]
        forbidden_hits  = New-Object System.Collections.Generic.List[string]
        # 未知组件（新 ComponentKind）与「未知组件里的资源引用」分开记：
        # 前者只告警，后者由调用方硬失败（禁止静默丢弃资源）。
        unknown_components = New-Object System.Collections.Generic.List[string]
        unknown_asset_refs = New-Object System.Collections.Generic.List[string]
        # Sprite.texture / SpriteAnimation.sequence 收集到的项目相对路径引用
        # （对象含 where/field/rel；存在才进 kept，缺失进 unknown_asset_refs）。
        sprite_refs        = New-Object System.Collections.Generic.List[object]
        # static = 只用场景引用；runtime-spawn = 脚本会 spawn/set_mesh，模型全量兜底。
        closure_policy  = 'static'
    }

    if (-not (Test-Path -LiteralPath $sceneAbs -PathType Leaf)) {
        $result.missing.Add("main_scene 不存在：$sceneRel")
        return [pscustomobject]$result
    }

    # ── 1. 解析场景引用（去重、保序） ────────────────────────────────
    $lineNo = 0
    # 精灵引用按项目相对路径去重（Windows 文件系统不区分大小写）。
    $spriteRefSeen = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
    $knownKinds = @(
        'Transform', 'Mesh', 'Script', 'Audio', 'AudioListener', 'Camera', 'Light',
        'Rigidbody', 'Collider', 'BoxCollider', 'SphereCollider', 'CapsuleCollider',
        'Ui', 'Canvas', 'Text', 'Image', 'Button', 'Particle', 'Terrain', 'VolumeCloud',
        # 2D 精灵/瓦片/状态机：texture / sequence 走下方专用引用收集分支，不再落入未知组件兜底。
        # Collider2D / Rigidbody2D / SpriteMask 是纯数值组件（无可引用资产），只需列进 knownKinds。
        'Sprite', 'SpriteAnimation', 'Tilemap', 'Animator2D', 'Collider2D', 'Rigidbody2D', 'SpriteMask'
    )
    foreach ($line in [System.IO.File]::ReadLines($sceneAbs)) {
        $lineNo++
        if ($line -match '^\s*component\s+\d+\s+Mesh\b') {
            if ($line -match 'segment\s+("([^"]*)"|''([^'']*)''|(\S+))') {
                $seg = if ($matches[2]) { $matches[2] }
                       elseif ($matches[3]) { $matches[3] }
                       else { $matches[4] }
                if ($seg -and -not $result.segments.Contains($seg)) {
                    $result.segments.Add($seg)
                }
            }
        }
        elseif ($line -match '^\s*component\s+\d+\s+Script\b') {
            if ($line -match 'path\s+("([^"]*)"|''([^'']*)''|(\S+))') {
                $sp = if ($matches[2]) { $matches[2] }
                      elseif ($matches[3]) { $matches[3] }
                      else { $matches[4] }
                if ($sp -and -not $result.scripts.Contains($sp)) {
                    $result.scripts.Add($sp)
                }
            }
        }
        elseif ($line -match '^\s*component\s+\d+\s+Audio\b') {
            # AudioSource.clip 只存项目相对路径或裸 asset_id（引擎同口径）。
            if ($line -match 'clip\s+("([^"]*)"|''([^'']*)''|(\S+))') {
                $clip = if ($matches[2]) { $matches[2] }
                        elseif ($matches[3]) { $matches[3] }
                        else { $matches[4] }
                if ($clip -and -not $result.audio_clips.Contains($clip)) {
                    $result.audio_clips.Add($clip)
                }
            }
        }
        elseif ($line -match '^\s*component\s+\d+\s+Sprite\b') {
            # texture 是项目相对路径（如 assets/art/chars/adv_a.png）；
            # region 是矩形参数（cell_w/cell_h 等同理），不是资产引用，忽略。
            if ($line -match 'texture\s+("([^"]*)"|''([^'']*)''|(\S+))') {
                $tex = if ($matches[2]) { $matches[2] }
                       elseif ($matches[3]) { $matches[3] }
                       else { $matches[4] }
                if ($tex) {
                    $texRel = ConvertTo-BecfRelPath $tex
                    if ($spriteRefSeen.Add($texRel)) {
                        $result.sprite_refs.Add([pscustomobject][ordered]@{
                            where = ("{0}:{1}:Sprite" -f $sceneRel, $lineNo)
                            field = 'texture'
                            rel   = $texRel
                        })
                    }
                }
            }
        }
        elseif ($line -match '^\s*component\s+\d+\s+SpriteAnimation\b') {
            # sequence 是逗号分隔的项目相对路径列表（逐帧文件）；
            # clip/fps/loop 等其余字段不是序列资产引用，忽略。
            if ($line -match 'sequence\s+("([^"]*)"|''([^'']*)''|(\S+))') {
                $seqRaw = if ($matches[2]) { $matches[2] }
                          elseif ($matches[3]) { $matches[3] }
                          else { $matches[4] }
                foreach ($item in ($seqRaw -split ',')) {
                    $seqRel = ConvertTo-BecfRelPath ($item.Trim().Trim('"').Trim("'"))
                    if (-not $seqRel) { continue }
                    if ($spriteRefSeen.Add($seqRel)) {
                        $result.sprite_refs.Add([pscustomobject][ordered]@{
                            where = ("{0}:{1}:SpriteAnimation" -f $sceneRel, $lineNo)
                            field = 'sequence'
                            rel   = $seqRel
                        })
                    }
                }
            }
        }
        elseif ($line -match '^\s*component\s+\d+\s+Tilemap\b') {
            # Tilemap.texture 与 Sprite 同口径：整张图集一次引用，UV 由 tile_w/tile_h/columns/rows 推导。
            # origin_x/origin_y/pixels_per_unit 是数值，不是资产引用。
            if ($line -match 'texture\s+("([^"]*)"|''([^'']*)''|(\S+))') {
                $ttex = if ($matches[2]) { $matches[2] }
                        elseif ($matches[3]) { $matches[3] }
                        else { $matches[4] }
                if ($ttex) {
                    $tRel = ConvertTo-BecfRelPath $ttex
                    if ($spriteRefSeen.Add($tRel)) {
                        $result.sprite_refs.Add([pscustomobject][ordered]@{
                            where = ("{0}:{1}:Tilemap" -f $sceneRel, $lineNo)
                            field = 'texture'
                            rel   = $tRel
                        })
                    }
                }
            }
        }
        elseif ($line -match '^\s*component\s+\d+\s+(\w+)\b') {
            $kind = $matches[1]
            if ($kind -notin $knownKinds) {
                $where = "{0}:{1}:{2}" -f $sceneRel, $lineNo, $kind
                if (-not $result.unknown_components.Contains($where)) { $result.unknown_components.Add($where) }
                # 未知组件字段里出现资产引用（assets/ 或已知资产扩展名）→ 记硬失败项。
                if ($line -match '(\S*(assets[\\/]\S+|\.(obj|mtl|glb|fbx|png|jpg|jpeg|wav|ogg|opus|oga|bscene|cs|lua|py|becf)\b)\S*)') {
                    $ref = $matches[1]
                    $result.unknown_asset_refs.Add(("{0} 字段引用 {1}（闭包不认识这个组件，无法安全打包）" -f $where, $ref))
                }
            }
        }
    }

    # ── 2. 资产解析 + test_only 过滤 ────────────────────────────────
    $modelsRoot = Join-Path $projRoot 'assets\models'
    foreach ($seg in $result.segments) {
        $segNorm = $seg -replace '/', '\'

        # 编辑器写入的 segment 可能是项目相对路径（assets/models/<id>.obj /
        # assets/models/<id>/asset.json），也可能仍是旧的裸 asset id。两种都按
        # 项目根解析，避免二次拼成 assets/models/assets/models/...。
        if ($segNorm -match '^(?i)assets\\models\\') {
            $segAbs = Join-Path $projRoot $segNorm
            if (-not (Test-BecfPathInside -FullPath $segAbs -RootFull $projRoot)) {
                $result.missing.Add("资产路径越界（含 ../）：$seg")
                continue
            }
            if (Test-Path -LiteralPath $segAbs -PathType Leaf) {
                $id = [System.IO.Path]::GetFileNameWithoutExtension($segAbs)
                $result.kept.Add([pscustomobject][ordered]@{
                    kind  = 'asset-file'
                    id    = $id
                    rel   = (ConvertTo-BecfRelPath $seg)
                    src   = $segAbs
                    bytes = (Get-Item -LiteralPath $segAbs).Length
                })
                # 同名 mtl 是 OBJ 的材质依赖，存在就一并收。
                if ($segNorm -match '(?i)\.obj$') {
                    $mtlAbs = [System.IO.Path]::ChangeExtension($segAbs, '.mtl')
                    if (Test-Path -LiteralPath $mtlAbs -PathType Leaf) {
                        $result.kept.Add([pscustomobject][ordered]@{
                            kind  = 'asset-file'
                            id    = $id
                            rel   = (ConvertTo-BecfRelPath ([System.IO.Path]::ChangeExtension($seg, '.mtl')))
                            src   = $mtlAbs
                            bytes = (Get-Item -LiteralPath $mtlAbs).Length
                        })
                    }
                }
                continue
            }
            if (Test-Path -LiteralPath $segAbs -PathType Container) {
                $assetJson = Join-Path $segAbs 'asset.json'
                if (Test-Path -LiteralPath $assetJson -PathType Leaf) {
                    $id = [System.IO.Path]::GetFileName($segAbs)
                    $result.kept.Add([pscustomobject][ordered]@{
                        kind    = 'asset'
                        id      = $id
                        rel     = (ConvertTo-BecfRelPath $seg)
                        src     = $segAbs
                        bytes   = (Get-BecfDirSize $segAbs)
                        exclude = @()
                    })
                    continue
                }
            }
            $result.missing.Add("main_scene 引用的资产路径不存在：$seg（按项目根解析：$segAbs）")
            continue
        }

        $segDir = Join-Path $modelsRoot $segNorm
        $segObj = Join-Path $modelsRoot ($segNorm + '.obj')
        $segMtl = Join-Path $modelsRoot ($segNorm + '.mtl')
        $segRel = ConvertTo-BecfRelPath ("assets/models/$seg")

        if (-not (Test-BecfPathInside -FullPath $segDir -RootFull $projRoot)) {
            $result.missing.Add("资产 id 越界（含 ../）：$seg")
            continue
        }

        $assetJson = Join-Path $segDir 'asset.json'
        if (Test-Path -LiteralPath $assetJson -PathType Leaf) {
            # 目录资产：整目录复制（含 asset.json / source 等）。
            $meta = $null
            try {
                $meta = Get-Content -LiteralPath $assetJson -Raw -Encoding UTF8 | ConvertFrom-Json
            }
            catch {
                $result.missing.Add("asset.json 解析失败：$segRel/asset.json（$($_.Exception.Message)）")
                continue
            }
            $isTestOnly = ($meta.test_only -eq $true)
            # 运行期不需要的子目录：`source/`（导入源副本，只在导入/重导时用）。
            # 正式包按「引用闭包 = 运行期文件」口径排除它们。
            $excludeDirs = @()
            if (Test-Path -LiteralPath (Join-Path $segDir 'source') -PathType Container) {
                $excludeDirs += 'source'
            }
            $bytes = Get-BecfDirSize $segDir
            foreach ($ex in $excludeDirs) {
                $bytes -= Get-BecfDirSize (Join-Path $segDir $ex)
            }
            if ($isTestOnly -and -not $IncludeTestOnly) {
                $result.excluded.Add([pscustomobject][ordered]@{
                    kind   = 'asset'
                    id     = $seg
                    rel    = $segRel
                    bytes  = $bytes
                    reason = 'test_only'
                })
                $result.warnings.Add("main_scene 引用了 test_only 资产 $segRel，已默认排除；若运行期缺模型，加 -IncludeTestOnly 重打。")
            }
            else {
                $result.kept.Add([pscustomobject][ordered]@{
                    kind    = 'asset'
                    id      = $seg
                    rel     = $segRel
                    src     = $segDir
                    bytes   = $bytes
                    exclude = $excludeDirs
                })
            }
        }
        elseif (Test-Path -LiteralPath $segObj -PathType Leaf) {
            # 历史平铺资产：obj + 同名 mtl（mtl 可选）。
            foreach ($ext in @('.obj', '.mtl')) {
                $f = Join-Path $modelsRoot ($segNorm + $ext)
                if (Test-Path -LiteralPath $f -PathType Leaf) {
                    $rel = ConvertTo-BecfRelPath ("assets/models/$seg$ext")
                    $result.kept.Add([pscustomobject][ordered]@{
                        kind  = 'asset-file'
                        id    = $seg
                        rel   = $rel
                        src   = $f
                        bytes = (Get-Item -LiteralPath $f).Length
                    })
                }
            }
        }
        else {
            $result.missing.Add("main_scene 引用的资产无法解析：$seg（既无 assets/models/$seg/asset.json，也无 assets/models/$seg.obj）")
        }
    }

    # ── 2.5 音频（AudioSource.clip）：相对文件 或 assets/audio/<id>/ 资产 ──
    $audioRoot = Join-Path $projRoot 'assets\audio'
    foreach ($clip in $result.audio_clips) {
        $clipNorm = $clip -replace '/', '\'
        if ($clip -match '[\\/]') {
            $abs = Join-Path $projRoot $clipNorm
            if (-not (Test-BecfPathInside -FullPath $abs -RootFull $projRoot)) {
                $result.missing.Add("音频路径越界（含 ../）：$clip")
                continue
            }
            if (-not (Test-Path -LiteralPath $abs -PathType Leaf)) {
                $result.missing.Add("main_scene 的 AudioSource.clip 指向的文件不存在：$clip")
                continue
            }
            $result.kept.Add([pscustomobject][ordered]@{
                kind  = 'audio-file'
                id    = Split-Path $clip -Leaf
                rel   = (ConvertTo-BecfRelPath $clip)
                src   = $abs
                bytes = (Get-Item -LiteralPath $abs).Length
            })
            continue
        }
        # 裸 asset_id：assets/audio/<id>/asset.json（v2 音频资产）
        $id = $clip
        $dir = Join-Path $audioRoot $id
        $assetJson = Join-Path $dir 'asset.json'
        if (-not (Test-BecfPathInside -FullPath $dir -RootFull $projRoot)) {
            $result.missing.Add("音频资产 id 越界（含 ../）：$id")
            continue
        }
        if (Test-Path -LiteralPath $assetJson -PathType Leaf) {
            $meta = $null
            try {
                $meta = Get-Content -LiteralPath $assetJson -Raw -Encoding UTF8 | ConvertFrom-Json
            }
            catch {
                $result.missing.Add("音频 asset.json 解析失败：assets/audio/$id/asset.json（$($_.Exception.Message)）")
                continue
            }
            $rel = "assets/audio/$id"
            $bytes = Get-BecfDirSize $dir
            if ($meta.test_only -eq $true -and -not $IncludeTestOnly) {
                $result.excluded.Add([pscustomobject][ordered]@{
                    kind = 'audio'; id = $id; rel = $rel; bytes = $bytes; reason = 'test_only'
                })
                $result.warnings.Add("main_scene 引用了 test_only 音频 $rel，已默认排除。")
                continue
            }
            $srcFile = $meta.source.file
            if (-not $srcFile) {
                $result.missing.Add("音频资产 $id 的 asset.json 缺 source.file")
                continue
            }
            $result.kept.Add([pscustomobject][ordered]@{
                kind    = 'audio'
                id      = $id
                rel     = $rel
                src     = $dir
                bytes   = $bytes
                exclude = @()
                source  = $srcFile
            })
            continue
        }
        # 平铺文件：assets/audio/<id>.wav|ogg|opus|oga
        $flat = $null
        foreach ($ext in @('.wav', '.ogg', '.opus', '.oga')) {
            $f = Join-Path $audioRoot ($id + $ext)
            if (Test-Path -LiteralPath $f -PathType Leaf) { $flat = $f; break }
        }
        if ($flat) {
            $result.kept.Add([pscustomobject][ordered]@{
                kind  = 'audio-file'
                id    = $id
                rel   = (ConvertTo-BecfRelPath ("assets/audio/" + (Split-Path $flat -Leaf)))
                src   = $flat
                bytes = (Get-Item -LiteralPath $flat).Length
            })
            continue
        }
        $result.missing.Add("main_scene 的 AudioSource.clip 无法解析：$clip（既不是文件，也没有 assets/audio/$id/asset.json）")
    }

    # ── 2.6 精灵纹理 / 动画序列（Sprite.texture、SpriteAnimation.sequence） ──
    # 路径一律是项目相对路径（如 assets/art/chars/adv_a.png）。存在才进 kept；
    # 越界或文件不存在都记 unknown_asset_refs（pack-project 硬失败，拒绝静默丢帧）。
    foreach ($ref in $result.sprite_refs) {
        $spriteNorm = $ref.rel -replace '/', '\'
        $spriteAbs = Join-Path $projRoot $spriteNorm
        if (-not (Test-BecfPathInside -FullPath $spriteAbs -RootFull $projRoot)) {
            $result.unknown_asset_refs.Add(("{0} {1} 路径越界（含 ../）：{2}" -f $ref.where, $ref.field, $ref.rel))
            continue
        }
        if (-not (Test-Path -LiteralPath $spriteAbs -PathType Leaf)) {
            $result.unknown_asset_refs.Add(("{0} {1} 引用的资产不存在：{2}（按项目根解析：{3}）" -f $ref.where, $ref.field, $ref.rel, $spriteAbs))
            continue
        }
        $result.kept.Add([pscustomobject][ordered]@{
            kind  = 'asset-file'
            id    = Split-Path $ref.rel -Leaf
            rel   = $ref.rel
            src   = $spriteAbs
            bytes = (Get-Item -LiteralPath $spriteAbs).Length
        })
    }

    # ── 3. 脚本（按相对路径复制，缺失即失败） ───────────────────────
    foreach ($scriptRel in $result.scripts) {
        $scriptNorm = $scriptRel -replace '/', '\'
        $scriptAbs = Join-Path $projRoot $scriptNorm
        if (-not (Test-BecfPathInside -FullPath $scriptAbs -RootFull $projRoot)) {
            $result.missing.Add("脚本路径越界（含 ../）：$scriptRel")
            continue
        }
        if (-not (Test-Path -LiteralPath $scriptAbs -PathType Leaf)) {
            $result.missing.Add("main_scene 引用的脚本不存在：$scriptRel")
            continue
        }
        $result.kept.Add([pscustomobject][ordered]@{
            kind  = 'script'
            id    = Split-Path $scriptRel -Leaf
            rel   = (ConvertTo-BecfRelPath $scriptRel)
            src   = $scriptAbs
            bytes = (Get-Item -LiteralPath $scriptAbs).Length
        })
    }

    # ── 3.5 运行期生成实体（spawn / set_mesh）→ assets/models 全量兜底 ──────
    # 反例（2026-12-13 飞机大战）：player/enemy/bullet/orb/boom 由脚本 spawn +
    # set_mesh 生成，场景里没有 Mesh.segment 行；只按静态闭包收会漏 5 个模型，
    # 出「模型消失」的包。判定：闭包内任一脚本出现 spawn_empty / set_mesh /
    # SetMesh / spawn( 调用（C#/Lua/Python 宿主调用同名），就把 assets/models
    # 全量纳入（test_only 仍按 -IncludeTestOnly 过滤），并在报告记 policy。
    $spawnScripts = New-Object System.Collections.Generic.List[string]
    foreach ($k in @($result.kept | Where-Object { $_.kind -eq 'script' })) {
        $txt = Get-Content -LiteralPath $k.src -Raw -Encoding UTF8
        if ($txt -match 'spawn_empty|set_mesh|SetMesh|"spawn"|[^A-Za-z_]spawn\(') {
            $spawnScripts.Add($k.rel)
        }
    }
    if ($spawnScripts.Count -gt 0) {
        $result.closure_policy = 'runtime-spawn'
        $result.warnings.Add("脚本 $($spawnScripts -join ', ') 运行期会 spawn/set_mesh 实体：闭包按 assets/models 全量兜底（不做静态漏收）。")

        $already = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
        foreach ($k in $result.kept) { [void]$already.Add($k.rel) }

        foreach ($entry in @(Get-ChildItem -LiteralPath $modelsRoot -Force -ErrorAction SilentlyContinue)) {
            $relTop = ConvertTo-BecfRelPath ("assets/models/" + $entry.Name)
            if ($already.Contains($relTop)) { continue }

            if ($entry.PSIsContainer) {
                $assetJson = Join-Path $entry.FullName 'asset.json'
                $excludeDirs = @()
                if (Test-Path -LiteralPath (Join-Path $entry.FullName 'source') -PathType Container) { $excludeDirs += 'source' }
                $bytes = Get-BecfDirSize $entry.FullName
                foreach ($ex in $excludeDirs) { $bytes -= Get-BecfDirSize (Join-Path $entry.FullName $ex) }
                $testOnly = $false
                if (Test-Path -LiteralPath $assetJson -PathType Leaf) {
                    try {
                        $meta = Get-Content -LiteralPath $assetJson -Raw -Encoding UTF8 | ConvertFrom-Json
                        $testOnly = ($meta.test_only -eq $true)
                    }
                    catch {
                        $result.missing.Add("asset.json 解析失败：$relTop/asset.json（$($_.Exception.Message)）")
                        continue
                    }
                }
                if ($testOnly -and -not $IncludeTestOnly) {
                    $result.excluded.Add([pscustomobject][ordered]@{
                        kind = 'asset'; id = $entry.Name; rel = $relTop; bytes = $bytes; reason = 'test_only'
                    })
                    continue
                }
                $result.kept.Add([pscustomobject][ordered]@{
                    kind    = 'asset'
                    id      = $entry.Name
                    rel     = $relTop
                    src     = $entry.FullName
                    bytes   = $bytes
                    exclude = $excludeDirs
                    policy  = 'runtime-spawn'
                })
            }
            else {
                # 平铺模型文件（obj/mtl/glb/fbx/png…）：运行期 set_mesh 可能直接点它。
                $ext = $entry.Extension.ToLowerInvariant()
                if ($ext -notin @('.obj', '.mtl', '.glb', '.fbx', '.png', '.jpg', '.jpeg')) { continue }
                $result.kept.Add([pscustomobject][ordered]@{
                    kind   = 'asset-file'
                    id     = $entry.Name
                    rel    = $relTop
                    src    = $entry.FullName
                    bytes  = $entry.Length
                    policy = 'runtime-spawn'
                })
            }
        }
    }

    # ── 4. 主场景本体 ──────────────────────────────────────────────
    $result.kept.Add([pscustomobject][ordered]@{
        kind  = 'scene'
        id    = Split-Path $sceneRel -Leaf
        rel   = $sceneRel
        src   = $sceneAbs
        bytes = (Get-Item -LiteralPath $sceneAbs).Length
    })

    # ── 5. 禁名断言（只看最终保留集；-IncludeTestOnly 时由调用方跳过 Fail） ──
    foreach ($k in $result.kept) {
        foreach ($bad in $ForbiddenNames) {
            if ($k.rel -match [regex]::Escape($bad) -or $k.id -match [regex]::Escape($bad)) {
                $result.forbidden_hits.Add("$($k.rel) 命中禁名 $bad")
            }
        }
    }

    return [pscustomobject]$result
}
