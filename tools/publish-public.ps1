# publish-public.ps1 — 把当前工作树中的“纯净引擎”白名单内容发布到公开仓 origin (printcao/becf-engine)
#
# 用法：
#   .\tools\publish-public.ps1 -DryRun
#       只枚举/过滤/统计并打印将要提交的文件清单；不切分支、不 add/commit/push、不写临时目录。
#   .\tools\publish-public.ps1 -Topic <name>
#       实际从 origin/main 建 public/<date>-<topic> 分支，提交白名单内容（默认不 push）。
#   .\tools\publish-public.ps1 -Topic <name> -Push
#       提交后推送到 origin（本任务约束：未显式 -Push 不会推送）。
#
# 安全约束：
#   * 只拷贝显式白名单路径；必需路径缺失立即 fail（可选 LICENSE/COPYING 缺失只告警）。
#   * 任何 git 步骤失败（$LASTEXITCODE != 0）立即 exit 1 并打印失败步骤。
#   * 提交前校验白名单暂存内容不含被拒路径；没有任何变更时 fail，不创建空提交。
#   * 内部资料（docs/projects/user/logs/state/acceptance/tmp、构建产物、二进制、超大文件等）
#     由目录/扩展名/大小规则过滤；公开仓 pre-push 钩子（.githooks/pre-push）二次拦截。

[CmdletBinding()]
param(
    [string]$Remote = 'origin',
    [string]$Topic = 'engine-update',
    [switch]$DryRun,
    [switch]$Push,
    [int]$MaxFileMB = 8
)

$ErrorActionPreference = 'Stop'
# 原生 git 写 stderr 不应被当成终止异常；统一用 $LASTEXITCODE 判定。
$PSNativeCommandUseErrorActionPreference = $false

$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo

function Fail([string]$msg) {
    Write-Host "[publish] FAIL: $msg" -ForegroundColor Red
    exit 1
}

function Invoke-Git {
    param([string[]]$GitArgs, [string]$Step)
    & git @GitArgs
    if ($LASTEXITCODE -ne 0) {
        Fail "git $Step 失败（exit $LASTEXITCODE）。已中止，未做后续提交/推送。"
    }
}

# ---------------------------------------------------------------------------
# 1. 显式白名单（相对仓库根；目录递归）。与 PUBLIC-REPO-POLICY.md 的允许面一致。
# ---------------------------------------------------------------------------
$RequiredPaths = @(
    'Cargo.toml',
    'Cargo.lock',
    'rust-toolchain.toml',
    'README.md',
    'BUILDING.md',
    'MAINTAINING.md',
    'crates',
    'config',
    'manual',
    'tools'
)

# 可选根：存在才纳入（LICENSE 在本仓可能缺失或叫 COPYING）。
$OptionalPathGlobs = @('LICENSE*', 'COPYING*')

# ---------------------------------------------------------------------------
# 2. 黑名单（与 PUBLIC-REPO-POLICY.md 对齐；任意深度匹配）。
# ---------------------------------------------------------------------------
$DenyDirRegex = '(^|/)(docs|tmp|logs|projects|user|state|acceptance|dist[^/]*|target[^/]*|_tmp[^/]*|_legacy[^/]*)(/|$)'
$DenyFileRegex = '\.(bak-.*|orig|rej|swp|dll|lib|exe|pdb|obj|pch|ilk)$'
# 白名单目录下仍属内部资料的精确文件（例如 tools 里的双仓政策含事故记录/内部 SHA）。
$DenyExact = @(
    'tools/PUBLIC-REPO-POLICY.md'
)
# 唯一允许的二进制例外（构建必需的预编译库）。
$AllowExact = @(
    'crates/secondaryflow/libs/libs.bin'
)
$MaxBytes = [int64]$MaxFileMB * 1MB

# ---------------------------------------------------------------------------
# 3. 存在性检查（必需路径缺一个就 fail）。
# ---------------------------------------------------------------------------
$missing = @()
foreach ($p in $RequiredPaths) {
    if (-not (Test-Path -LiteralPath (Join-Path $repo $p))) {
        $missing += $p
    }
}
if ($missing.Count -gt 0) {
    Fail ("白名单必需路径缺失：" + ($missing -join ', '))
}

$optionalRoots = @()
foreach ($g in $OptionalPathGlobs) {
    $found = Get-ChildItem -LiteralPath $repo -Filter $g -File -ErrorAction SilentlyContinue
    foreach ($f in $found) { $optionalRoots += $f.Name }
}
if ($optionalRoots.Count -eq 0) {
    Write-Host "[publish] WARN: 未找到 LICENSE*/COPYING*（可选，跳过）。" -ForegroundColor Yellow
}

$allRoots = @($RequiredPaths) + $optionalRoots

# ---------------------------------------------------------------------------
# 4. 枚举白名单文件并过滤。
# ---------------------------------------------------------------------------
$kept = New-Object System.Collections.Generic.List[string]
$dropped = New-Object System.Collections.Generic.List[object]

foreach ($root in $allRoots) {
    $full = Join-Path $repo $root
    if (Test-Path -LiteralPath $full -PathType Leaf) {
        $files = @(Get-Item -LiteralPath $full)
    }
    else {
        $files = @(Get-ChildItem -LiteralPath $full -Recurse -File)
    }

    foreach ($fi in $files) {
        $rel = $fi.FullName.Substring($repo.Length + 1).Replace('\', '/')

        if ($AllowExact -contains $rel) {
            $kept.Add($rel)
            continue
        }

        $reason = $null
        if ($DenyExact -contains $rel) {
            $reason = 'internal-exact'
        }
        elseif ($rel -match $DenyDirRegex) {
            $reason = 'deny-dir'
        }
        elseif ($rel -match $DenyFileRegex) {
            $reason = 'deny-ext'
        }
        elseif ($fi.Length -gt $MaxBytes) {
            $reason = ("too-large({0:N2}MB)" -f ($fi.Length / 1MB))
        }

        if ($reason) {
            $dropped.Add([pscustomobject]@{ Path = $rel; Reason = $reason; Bytes = [int64]$fi.Length })
        }
        else {
            $kept.Add($rel)
        }
    }
}

$kept = @($kept | Sort-Object -Unique)
$keptBytes = [int64]0
foreach ($rel in $kept) {
    $keptBytes += (Get-Item -LiteralPath (Join-Path $repo ($rel -replace '/', '\'))).Length
}

# ---------------------------------------------------------------------------
# 5. DryRun：只打印清单，不落盘、不切分支。
# ---------------------------------------------------------------------------
if ($DryRun) {
    Write-Host "================ publish-public DRY RUN ================" -ForegroundColor Cyan
    Write-Host "repo        : $repo"
    Write-Host "remote      : $Remote (仅枚举，不联网)"
    Write-Host ("whitelist   : {0}" -f ($allRoots -join ', '))
    Write-Host ("will publish: {0} files, {1:N2} MB" -f $kept.Count, ($keptBytes / 1MB))
    Write-Host ("filtered out: {0} files" -f $dropped.Count)
    Write-Host ""
    Write-Host "---- dropped by reason ----"
    $dropped | Group-Object Reason | Sort-Object Name | ForEach-Object {
        "{0,-28} {1,5} files" -f $_.Name, $_.Count
    }
    Write-Host ""
    Write-Host "---- files to publish (relative paths) ----"
    $i = 0
    foreach ($rel in $kept) {
        $i++
        "{0,4}. {1}" -f $i, $rel
    }
    Write-Host "=======================================================" -ForegroundColor Cyan
    exit 0
}

# ---------------------------------------------------------------------------
# 6. 非 DryRun：git 前置检查。
# ---------------------------------------------------------------------------
Invoke-Git @('rev-parse', '--is-inside-work-tree') 'rev-parse' | Out-Null

$remotes = @(git remote)
if ($LASTEXITCODE -ne 0) { Fail 'git remote 读取失败。' }
if ($remotes -notcontains $Remote) {
    Fail "远端 '$Remote' 不存在；现有远端：$($remotes -join ', ')"
}

$origBranch = (git rev-parse --abbrev-ref HEAD).Trim()
if ($LASTEXITCODE -ne 0) { Fail '无法读取当前分支（可能处于 detached HEAD）。' }
Write-Host "[publish] 当前分支：$origBranch（提交后尽量切回）"

Invoke-Git @('fetch', $Remote, 'main') 'fetch origin main' | Out-Null
$originMain = (git rev-parse --verify "$Remote/main" 2>$null)
if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($originMain)) {
    Fail "$Remote/main 不存在或无法解析，无法基于它建公开分支。"
}

$branch = "public/$(Get-Date -Format 'yyyyMMdd-HHmm')-$Topic"
if ($LASTEXITCODE -eq 0 -and (git rev-parse --verify --quiet $branch)) {
    Fail "分支 $branch 已存在；请换 -Topic 或先删除旧分支。"
}

# ---------------------------------------------------------------------------
# 7. 切换前把白名单快照到临时目录（修复旧版“源==目标，复制空转”）。
# ---------------------------------------------------------------------------
$stage = Join-Path $env:TEMP ("becf-publish-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stage -Force | Out-Null

try {
    foreach ($rel in $kept) {
        $src = Join-Path $repo ($rel -replace '/', '\')
        $dst = Join-Path $stage ($rel -replace '/', '\')
        New-Item -ItemType Directory -Path (Split-Path $dst -Parent) -Force | Out-Null
        Copy-Item -LiteralPath $src -Destination $dst -Force
    }

    # 8. 基于 origin/main 建分支（脏工作树若冲突会在此失败，明确报错而非继续）。
    Invoke-Git @('switch', '-c', $branch, "$Remote/main") 'switch -c' | Out-Null

    # 9. 用快照覆盖工作树中的白名单文件。
    foreach ($rel in $kept) {
        $src = Join-Path $stage ($rel -replace '/', '\')
        $dst = Join-Path $repo ($rel -replace '/', '\')
        New-Item -ItemType Directory -Path (Split-Path $dst -Parent) -Force | Out-Null
        Copy-Item -LiteralPath $src -Destination $dst -Force
    }

    # 10. 只暂存白名单路径。
    Invoke-Git (@('add', '--') + $kept) 'git add' | Out-Null

    # 11. 校验白名单暂存内容：非空、无被拒路径。
    $staged = @(git diff --cached --name-only -- @kept)
    if ($LASTEXITCODE -ne 0) { Fail '读取暂存区失败。' }
    if ($staged.Count -eq 0) {
        Fail '白名单内容与 origin/main 完全一致，没有可提交变更；不创建空提交。'
    }

    $badStaged = @()
    foreach ($f in $staged) {
        if ($f -match $DenyDirRegex -or $f -match $DenyFileRegex -or $DenyExact -contains $f) {
            $badStaged += $f
        }
    }
    if ($badStaged.Count -gt 0) {
        Fail ("暂存区出现被拒文件，已中止：`n  " + ($badStaged -join "`n  "))
    }

    # 12. 提交（pathspec 限定，避免把其它已暂存内容带进公开提交）。
    $msg = "becf engine: $Topic ($(Get-Date -Format 'yyyy-MM-dd'))"
    Invoke-Git (@('commit', '-m', $msg, '--') + $kept) 'git commit' | Out-Null

    $head = (git rev-parse HEAD).Trim()
    Write-Host "[publish] 已提交 $head 到 $branch（$($staged.Count) 个文件）。" -ForegroundColor Green

    # 13. 可选推送；默认只打印命令。
    if ($Push) {
        Invoke-Git @('push', $Remote, $branch) 'git push'
        Write-Host "[publish] 已推送到 $Remote/$branch。" -ForegroundColor Green
    }
    else {
        Write-Host "[publish] 未推送。人工复核后执行：git push $Remote $branch" -ForegroundColor Yellow
    }

    # 14. 尽量切回原分支（失败仅告警，不影响已完成的提交）。
    if ($origBranch -and $origBranch -ne $branch) {
        git switch $origBranch 2>$null | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Write-Host "[publish] WARN: 未能自动切回 $origBranch（可能有未提交改动冲突）；请手动 git switch $origBranch。" -ForegroundColor Yellow
        }
    }
}
finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
