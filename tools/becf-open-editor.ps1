<#
.SYNOPSIS
  becf 编辑器统一入口（按项目打开 / 按场景打开 / 完全无头）。

.DESCRIPTION
  引擎仓库只含引擎本体；用户项目默认位于项目的 projects 目录，可用 -Project 指定。

    # 1) 打开编辑器（有窗口）
    pwsh -File tools\becf-open-editor.ps1 -Project .\projects\MyProject

    # 2) 完全无头（离屏抓帧，写 PNG 后退出）
    pwsh -File tools\becf-open-editor.ps1 -Project .\projects\MyProject -Headless -Out logs\gui\frame.png

  无头模式走引擎的 `--capture` 离屏会话：不绑定可见 HWND、不 swap，
  帧号到点写 PNG/JSON 后进程退出，是自动化视觉验收的标准方式。

.PARAMETER Project
  项目目录（含 project.json）。给了它就用项目里的主场景，忽略 -Scene。

.PARAMETER Scene
  场景名（裸名或完整路径）；-Project 模式下为项目内相对路径。

.PARAMETER Game
  运行时入口名，默认 empty（空白游戏，编辑器加载项目场景）。

.PARAMETER Headless
  完全无头：离屏抓帧，不显示窗口。

.PARAMETER Out
  无头模式的 PNG 输出路径，默认 logs\gui\headless.png。

.PARAMETER After
  抓第几帧（无头默认 200）。

.PARAMETER Pose
  机位 JSON 路径（pos/yaw/pitch/pivot），复用 editor-cam 存档格式。

.PARAMETER ExtraEnv
  额外环境变量，形如 @{ 'BECF_GPU_TEX_DIAG' = '1' }。
#>
[CmdletBinding()]
param(
  [string]$Project = '',
  [string]$Scene = '',
  [string]$Game = 'empty',
  [switch]$Headless,
  [string]$Out = 'logs\gui\headless.png',
  [int]$After = 200,
  [string]$Pose = '',
  [hashtable]$ExtraEnv = @{},
  [string]$GamesRoot = ''
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot          # 仓库根
$exe  = Join-Path $root 'target\debug\becf.exe'
$dll  = Join-Path $root 'target\debug\mainstream.dll'

if (-not (Test-Path $exe)) { throw "找不到 $exe —— 先 cargo build -p mainstream -p launcher" }
if (-not (Test-Path $dll)) { throw "找不到 $dll —— mainstream 未构建" }

# 项目根：引擎所有场景/脚本解析都经 becf_engine::games_root，按此变量优先。
if (-not $GamesRoot) { $GamesRoot = Join-Path $root 'projects' }
$env:BECF_GAMES_ROOT = $GamesRoot
$env:BECF_EDITOR_ENTITY_MODEL = '1'
if ($Pose) {
  if (-not (Test-Path $Pose)) { throw "机位文件不存在: $Pose" }
  $env:BECF_EDITOR_CAM_JSON = (Resolve-Path $Pose).Path
} else {
  Remove-Item Env:BECF_EDITOR_CAM_JSON -ErrorAction SilentlyContinue
}
foreach ($k in $ExtraEnv.Keys) { Set-Item -Path "Env:$k" -Value $ExtraEnv[$k] }

# 运行期不抢真实鼠标/键盘（自动化必须）。
$env:BECF_EDITOR_NO_CURSOR_LOCK = '1'

$scenePath = ''
if ($Project) {
  $proj = (Resolve-Path $Project).Path
  if (-not (Test-Path (Join-Path $proj 'project.json'))) {
    throw "不是项目目录（缺 project.json）：$proj"
  }
  $env:BECF_PROJECT_ROOT = $proj
  # 主场景：project.json 的 main_scene > scenes 下第一个 .bscene > 第一个 .scene
  $manifest = Get-Content -LiteralPath (Join-Path $proj 'project.json') -Raw -Encoding UTF8 | ConvertFrom-Json
  $mainScene = $manifest.main_scene
  if ($Scene) { $mainScene = $Scene }
  if (-not $mainScene) {
    $pick = Get-ChildItem -LiteralPath (Join-Path $proj 'scenes') -Filter '*.bscene' -ErrorAction SilentlyContinue |
            Sort-Object Name | Select-Object -First 1
    if (-not $pick) {
      $pick = Get-ChildItem -LiteralPath (Join-Path $proj 'scenes') -Filter '*.scene' -ErrorAction SilentlyContinue |
              Sort-Object Name | Select-Object -First 1
    }
    if (-not $pick) { throw "项目 scenes 下没有 .bscene/.scene：$proj" }
    $mainScene = 'scenes\' + $pick.Name
  }
  $scenePath = if ([System.IO.Path]::IsPathRooted($mainScene)) { $mainScene } else { Join-Path $proj $mainScene }
  if (-not (Test-Path -LiteralPath $scenePath)) { throw "主场景不存在：$scenePath" }
  Remove-Item Env:BECF_SCENE -ErrorAction SilentlyContinue
} else {
  Remove-Item Env:BECF_PROJECT_ROOT -ErrorAction SilentlyContinue
  if (-not $Scene) { throw '未指定 -Project 时必须给 -Scene' }
  $scenePath = $Scene
  if ($Scene -notmatch '[\\/]') {
    $cand = Get-ChildItem -Path (Join-Path $GamesRoot 'projects') -Directory -ErrorAction SilentlyContinue |
            ForEach-Object { Join-Path $_.FullName (Join-Path 'scenes' $Scene) } |
            Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $cand) { throw "在 $GamesRoot\projects\*\scenes 下找不到场景 $Scene" }
    $scenePath = $cand
  }
  $env:BECF_SCENE = $Scene
}

$env:BECF_EDITOR_OPEN_SCENE = $scenePath

$cli = @('--game', $Game, '--dll', $dll, '--aa', 'msaa4', '--res', '1600x900')
if ($Headless) {
  $outPath = if ([System.IO.Path]::IsPathRooted($Out)) { $Out } else { Join-Path $root $Out }
  $dir = Split-Path -Parent $outPath
  if ($dir -and -not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
  # 引擎参数名是 --capture-after（不是 --after）；帧号到点写 PNG 后进程自退。
  $cli += @('--capture', $outPath, '--capture-after', "$After")
  $env:BECF_CAPTURE_EXIT = '1'
  Write-Host "[becf] 无头抓帧 scene=$scenePath -> $outPath (frame=$After)"
  $logPath = [System.IO.Path]::ChangeExtension($outPath, '.log.txt')
  & $exe @cli *>&1 | Tee-Object -FilePath $logPath | Out-Null
  $code = $LASTEXITCODE
  # 引擎会在文件名后追加 _gl_fNNNN 后缀，按日志里的真实路径回报。
  $real = (Get-Content $logPath -ErrorAction SilentlyContinue |
           Select-String -Pattern 'png=(\S+\.png)' |
           Select-Object -Last 1).Matches.Groups[1].Value
  if ($real -and (Test-Path $real)) {
    Write-Host "[becf] OK 输出 $real（$((Get-Item $real).Length) 字节），exit=$code"
    Write-Host "[becf] 日志 $logPath"
    exit 0
  }
  throw "无头抓帧未产出 PNG（exit=$code，日志 $logPath）"
}

Write-Host "[becf] 打开编辑器 scene=$scenePath game=$Game"
& $exe @cli
