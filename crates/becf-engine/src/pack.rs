//! # 打包管线（编辑器弹窗 / 项目面板 / 无头 `--build` 共用同一套）
//!
//! 目标：打包这一件事只有**一份**实现，三个入口都调这里，避免各写一套参数解析、
//! 各写一套 stdout 解析、各写一套 C# 预检查。
//!
//! 组成：
//! * [`PackOptions`]：一次打包的输入（项目根 / 输出目录 / 档位 / 后端 / 跳过编译）。
//! * [`PackSink`]：进度 + 日志回调。编辑器把它接到弹窗进度条与控制台面板；
//!   无头模式用 [`ConsoleSink`]；测试用 [`VecSink`] 断言顺序与错误行。
//! * [`run_pack`]：真正干活 —— 调 `cargo`（release/game-only，可跳过）→ 流式回显
//!   stdout/stderr → 调 `tools/pack-project.ps1 -SkipBuild` 装配产物。
//! * [`check_csharp`]：C# 预编译检查（csc），把诊断还原成 `file:line:col CSxxxx: msg`。
//! * [`pick_folder`]：原生「选择导出文件夹」对话框（Win32 FolderBrowserDialog，STA）。
//! * [`build_cli`]：无头 CLI `--build` 的**唯一**入口，launcher 只做转发。
//!
//! 约束：
//! * 不碰 GPU、无 CPU 渲染回退问题（本模块不出帧）。
//! * 任何外部进程失败都带退出码与最后若干行输出，不吞错、不假成功。
//! * 子进程输出**逐行**转发（长编译不会憋到结束才显示）。

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

/// 报告 schema（无头 `--build` 的 stdout 摘要行 / JSON 共用）。
pub const SCHEMA: &str = "becf.pack/v1";
/// 进度总步数：1=C# 预检，2..=7 = 打包脚本的 6 段（编译/复制/断言/剥离/清理/校验）。
pub const STAGE_TOTAL: usize = 7;

/// 打包档位。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackProfile {
    /// 正式包：`game-only`，产物里不存在编辑器代码。
    Release,
    /// 开发版外壳（含编辑器/项目中心），用于自测。
    Full,
}

impl PackProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            PackProfile::Release => "release",
            PackProfile::Full => "full",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "release" | "正式" => Some(PackProfile::Release),
            "full" | "dev" | "开发" => Some(PackProfile::Full),
            _ => None,
        }
    }
}

/// C# 脚本编译方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CSharpMode {
    /// .NET Framework csc → IL DLL，运行期 Assembly.Load；兼容/热重载默认。
    Il,
    /// NativeAOT → 原生机器码（实验，可选，不设默认）。
    Native,
}

impl CSharpMode {
    pub fn as_str(self) -> &'static str {
        match self {
            CSharpMode::Il => "il",
            CSharpMode::Native => "native",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "il" | "cli" | "compat" | "兼容" | "默认" => Some(CSharpMode::Il),
            "native" | "aot" | "nativeaot" | "机器码" | "原生" => Some(CSharpMode::Native),
            _ => None,
        }
    }
}

/// BECF 自有脚本（`.becf`/Lua/Python 等经 BECF 字节码 VM）的编译方式。
///
/// * [`BecfMode::Bytecode`]：编译成 BECFBC 字节码，运行期解释执行；兼容/热重载默认。
/// * [`BecfMode::Native`]：Cranelift AOT 原生机器码（**实验项，当前未接入**）。
///
/// 与 C# 侧不同：BECF 脚本的“兼容模式”是字节码，不是 IL。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BecfMode {
    /// BECFBC 字节码（默认，兼容/热重载）。
    Bytecode,
    /// Cranelift AOT 原生机器码（实验；未接入时必须显式回退，不能假成功）。
    Native,
}

impl BecfMode {
    pub fn as_str(self) -> &'static str {
        match self {
            BecfMode::Bytecode => "bytecode",
            BecfMode::Native => "native",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bytecode" | "bc" | "vm" | "compat" | "兼容" | "字节码" | "默认" => {
                Some(BecfMode::Bytecode)
            }
            "native" | "aot" | "cranelift" | "机器码" | "原生" => Some(BecfMode::Native),
            _ => None,
        }
    }
}

/// 一次打包的输入。
#[derive(Clone, Debug)]
pub struct PackOptions {
    /// 项目根（绝对或相对，最终都会绝对化）。
    pub project_root: PathBuf,
    /// 输出目录；`None` = 由 `build.json` 的 `out` 决定（脚本自己算）。
    pub out_dir: Option<PathBuf>,
    pub profile: PackProfile,
    /// `gl`（默认）/ `vk`（实验）。
    pub backend: String,
    /// 强制 game id；`None` = 用 `build.json` 的 `game`。
    pub game: Option<String>,
    /// 跳过 cargo 编译（产物已在 `target\release`）。
    pub skip_build: bool,
    /// 跳过指纹剥离。
    pub no_strip: bool,
    /// cargo 构建目标目录（脚本 `-TargetDir`）。
    /// `None` = 脚本默认 `<repo>/target_pack`（与 `pack-project.ps1` 一致）；
    /// 也可用环境变量 `BECF_PACK_TARGET_DIR` 覆盖。
    pub target_dir: Option<PathBuf>,
    /// 覆盖打包脚本路径（默认 `<repo>/tools/pack-project.ps1`）。
    pub script: Option<PathBuf>,
    /// C# 编译方式：IL（默认）/ NativeAOT（实验）。
    pub csharp_mode: CSharpMode,
    /// BECF 脚本编译方式：字节码（默认）/ Cranelift AOT（实验）。
    /// `None` = CLI/UI 未显式指定，运行时读 `build.json` 的 `becf.mode`，再缺省字节码。
    pub becf_mode: Option<BecfMode>,
}

impl PackOptions {
    pub fn new(project_root: impl Into<PathBuf>) -> Self {
        PackOptions {
            project_root: project_root.into(),
            out_dir: None,
            profile: PackProfile::Release,
            backend: "gl".to_string(),
            game: None,
            skip_build: false,
            no_strip: false,
            target_dir: None,
            script: None,
            csharp_mode: CSharpMode::Il,
            becf_mode: None,
        }
    }

    pub fn with_out_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.out_dir = Some(dir.into());
        self
    }

    pub fn with_profile(mut self, p: PackProfile) -> Self {
        self.profile = p;
        self
    }

    pub fn with_game(mut self, g: impl Into<String>) -> Self {
        self.game = Some(g.into());
        self
    }

    /// 仓库根：`tools/pack-project.ps1` 所在目录的上级；也可由 `BECF_REPO_ROOT` 覆盖。
    pub fn repo_root(&self) -> PathBuf {
        if let Some(script) = &self.script {
            if let Some(dir) = script.parent().and_then(|p| p.parent()) {
                return dir.to_path_buf();
            }
        }
        if let Ok(r) = std::env::var("BECF_REPO_ROOT") {
            if !r.trim().is_empty() {
                return PathBuf::from(r);
            }
        }
        // 默认：当前工作目录（launcher 从仓库根启动）。
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    pub fn script_path(&self) -> PathBuf {
        if let Some(s) = &self.script {
            return s.clone();
        }
        // 1) 仓库根（BECF_REPO_ROOT / cwd）
        let by_root = self.repo_root().join("tools").join("pack-project.ps1");
        if by_root.is_file() {
            return by_root;
        }
        // 2) 可执行文件祖先（target/release/becf.exe → 仓库根）：从任意 cwd 调
        //    `--build` 也能找到唯一实现，不需要往每个项目里拷一份脚本。
        if let Ok(exe) = std::env::current_exe() {
            let mut cur = exe.parent().map(|p| p.to_path_buf());
            while let Some(dir) = cur {
                let cand = dir.join("tools").join("pack-project.ps1");
                if cand.is_file() {
                    return cand;
                }
                cur = dir.parent().map(|p| p.to_path_buf());
            }
        }
        by_root
    }

    /// 脚本实际使用的 cargo 目标目录（`-TargetDir`）。
    ///
    /// 优先级：显式 [`PackOptions::target_dir`] → `BECF_PACK_TARGET_DIR`
    /// → `<repo>/target_pack`（`pack-project.ps1` 的硬编码默认值）。
    /// 注意：脚本始终显式传 `--target-dir`，所以 `CARGO_TARGET_DIR` 不会改变
    /// 脚本的构建位置；这里只用于报告/工具定位，避免再误报成 `target\release`。
    pub fn effective_target_dir(&self) -> PathBuf {
        if let Some(t) = &self.target_dir {
            return absolutize(t);
        }
        if let Ok(e) = std::env::var("BECF_PACK_TARGET_DIR") {
            if !e.trim().is_empty() {
                return absolutize(&PathBuf::from(e));
            }
        }
        self.repo_root().join("target_pack")
    }

    /// 构建产物目录 `<target_dir>/release`。
    pub fn release_dir(&self) -> PathBuf {
        self.effective_target_dir().join("release")
    }
}

/// 正式包必需的构建产物（与 `pack-project.ps1` 的 `$required` 保持一致）。
pub const REQUIRED_RELEASE_TOOLS: &[&str] = &[
    "becf.exe",
    "mainstream.dll",
    "Secondaryflow.dll",
    "modelflowpoint.dll",
    "renderflow.dll",
    "bfasset.exe",
    "bfpack.exe",
];

/// 在 `target_pack/release` 与 `target/release` 中定位**完整**的构建产物目录。
///
/// 优先 `target_pack`（脚本默认构建目录），其次开发版 `target`。
/// 两个目录都缺件时返回 `None`，由调用方给出明确报错——禁止在工具缺失时
/// 仍报告打包成功（“假成功”）。
pub fn locate_release_dir(repo: &Path, explicit_target: Option<&Path>) -> Option<PathBuf> {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(t) = explicit_target {
        cands.push(absolutize(t).join("release"));
    }
    cands.push(repo.join("target_pack").join("release"));
    cands.push(repo.join("target").join("release"));
    cands.into_iter().find(|d| {
        REQUIRED_RELEASE_TOOLS
            .iter()
            .all(|f| d.join(f).is_file())
    })
}

/// 列出某 release 目录中缺失的必需文件名（用于错误信息）。
pub fn missing_release_tools(dir: &Path) -> Vec<String> {
    REQUIRED_RELEASE_TOOLS
        .iter()
        .map(|f| (*f).to_string())
        .filter(|f| !dir.join(f).is_file())
        .collect()
}

/// 跳过编译（`-SkipBuild`）时的工具预检：两个候选目录都不完整就明确失败。
///
/// 完整构建（`skip_build=false`）不在编译前做此检查——干净工作树里工具本来就
/// 还没生成；脚本在 cargo 构建后会做同样的 `$required` 断言并以非零退出码失败。
pub fn ensure_release_tools_for_skip_build(
    repo: &Path,
    explicit_target: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(dir) = locate_release_dir(repo, explicit_target) {
        return Ok(dir);
    }
    let mut searched: Vec<PathBuf> = Vec::new();
    if let Some(t) = explicit_target {
        searched.push(absolutize(t).join("release"));
    }
    searched.push(repo.join("target_pack").join("release"));
    searched.push(repo.join("target").join("release"));
    let detail = searched
        .iter()
        .map(|d| {
            let missing = missing_release_tools(d);
            if d.is_dir() {
                format!("{}（缺：{}）", d.display(), missing.join(", "))
            } else {
                format!(
                    "{}（目录不存在；缺：{}）",
                    d.display(),
                    missing.join(", ")
                )
            }
        })
        .collect::<Vec<_>>()
        .join("；");
    Err(format!(
        "已指定 -SkipBuild 但在 target_pack/release 与 target/release 都找不到完整构建产物：{detail}。\n\
         请先不带 -SkipBuild 完整构建一次（编辑器正式打包默认就是完整构建），或用 -TargetDir 指定正确的 cargo 目标目录。"
    ))
}

/// 进度/日志回调。默认实现打印到控制台。
pub trait PackSink {
    /// 进入第 `index`（1 起）步，共 `total` 步。
    fn stage(&mut self, index: usize, total: usize, label: &str);
    /// 子进程的一行输出；`is_err` 表示来自 stderr。
    fn log(&mut self, line: &str, is_err: bool);
    /// 细进度：`fraction` 在 `0.0..=1.0` 表示整体完成度；**负值表示不确定态**
    /// （cargo 编译没有真实百分比，UI 应画无限/循环进度条，不要显示伪造的精确数字）。
    /// `label` 是当前正在做的事，可直接显示在进度条下方。
    ///
    /// 默认空实现：已有 sink（含编辑器里的自定义实现）不加代码也能编译；
    /// 新 UI 只需覆写本方法即可拿到进度。
    fn progress(&mut self, fraction: f32, label: &str) {
        let _ = (fraction, label);
    }
}

/// 控制台 sink：无头 `--build` 用这个。
#[derive(Default)]
pub struct ConsoleSink;

impl PackSink for ConsoleSink {
    fn stage(&mut self, index: usize, total: usize, label: &str) {
        println!("[pack {index}/{total}] {label}");
    }
    fn log(&mut self, line: &str, is_err: bool) {
        if is_err {
            eprintln!("  {line}");
        } else {
            println!("  {line}");
        }
    }
    fn progress(&mut self, fraction: f32, label: &str) {
        if fraction < 0.0 {
            println!("[pack  ..] {label}");
        } else {
            let pct = (fraction * 100.0).clamp(0.0, 100.0);
            println!("[pack {pct:>3.0}%] {label}");
        }
    }
}

/// 记录型 sink：编辑器/测试把它接到进度条与日志面板。
#[derive(Default)]
pub struct VecSink {
    pub stages: Vec<String>,
    pub lines: Vec<(bool, String)>,
    /// `(fraction, label)`；`fraction < 0.0` = 不确定态。
    pub progress: Vec<(f32, String)>,
}

impl PackSink for VecSink {
    fn stage(&mut self, index: usize, total: usize, label: &str) {
        self.stages.push(format!("{index}/{total} {label}"));
    }
    fn log(&mut self, line: &str, is_err: bool) {
        self.lines.push((is_err, line.to_string()));
    }
    fn progress(&mut self, fraction: f32, label: &str) {
        self.progress.push((fraction, label.to_string()));
    }
}

/// 把打包脚本的 `[k/6] 说明` 段标记翻译成细进度，并把每一行原样转发。
struct ScriptTap<'a> {
    inner: &'a mut dyn PackSink,
    lines: usize,
    /// 最后一行 `[pack-json] {...}`（脚本结构化终态）。
    last_pack_json: Option<String>,
}

impl ScriptTap<'_> {
    /// 阶段起点：C# 预检占 8%，其余 92% 平均分给脚本各段（段内不再细分）。
    fn phase_fraction(k: usize, total: usize) -> f32 {
        let done = k.saturating_sub(1) as f32;
        let span = total.max(1) as f32;
        0.08 + 0.92 * (done / span)
    }
}

impl PackSink for ScriptTap<'_> {
    fn stage(&mut self, index: usize, total: usize, label: &str) {
        self.inner.stage(index, total, label);
    }
    fn progress(&mut self, fraction: f32, label: &str) {
        self.inner.progress(fraction, label);
    }
    fn log(&mut self, line: &str, is_err: bool) {
        self.lines += 1;
        if line.trim_start().starts_with("[pack-json]") {
            self.last_pack_json = Some(line.to_string());
        }
        self.inner.log(line, is_err);
        if let Some((k, total, label)) = parse_stage_marker(line) {
            // 脚本第 k 段 == 整体第 k+1 步（第 1 步是 C# 预检）。
            self.inner.stage(k + 1, total + 1, label);
            self.inner
                .progress(Self::phase_fraction(k, total), label);
        }
    }
}

/// 解析 `[1/6] cargo +nightly build ...` 这类段标记。
fn parse_stage_marker(line: &str) -> Option<(usize, usize, &str)> {
    let rest = line.trim_start().strip_prefix('[')?;
    let (num, rest) = rest.split_once(']')?;
    let (k, total) = num.split_once('/')?;
    let k: usize = k.trim().parse().ok()?;
    let total: usize = total.trim().parse().ok()?;
    if k == 0 || total == 0 || k > total {
        return None;
    }
    Some((k, total, rest.trim()))
}

/// 一条 C# 编译诊断（`file:line:col CSxxxx: message`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CsDiag {
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for CsDiag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 口径：`file:line: error CSxxxx: msg`（col 只在有值时附在 line 后面）。
        if self.col > 0 {
            write!(
                f,
                "{}:{}:{}: error {}: {}",
                self.file, self.line, self.col, self.code, self.message
            )
        } else {
            write!(
                f,
                "{}:{}: error {}: {}",
                self.file, self.line, self.code, self.message
            )
        }
    }
}

/// C# 预检查结果。
#[derive(Clone, Debug, Default)]
pub struct CsharpCheck {
    /// 找到的 csc 路径；`None` = 本机没有 C# 编译器（调用方要明说“未检查”，不能当通过）。
    pub compiler: Option<PathBuf>,
    /// 检查过的 `.cs` 文件数。
    pub files: usize,
    pub diags: Vec<CsDiag>,
}

impl CsharpCheck {
    /// 只有「真的检查过」且无诊断才算通过。
    pub fn ok(&self) -> bool {
        self.compiler.is_some() && self.diags.is_empty()
    }
    pub fn summary(&self) -> String {
        match &self.compiler {
            None => "C# 预检查：未执行（本机没有 csc/dotnet，未知≠通过）".to_string(),
            Some(c) => format!(
                "C# 预检查：{} 个文件，{} 条诊断（{}）",
                self.files,
                self.diags.len(),
                c.display()
            ),
        }
    }
}

/// 脚本 `run_smoke` 段的关键字段（300 帧冒烟）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackSmoke {
    /// `ok` / `failed` / `skipped-no-host` / `pending`。
    pub status: String,
    pub exit: i64,
    pub started: u64,
    pub failed: u64,
    pub models_loaded: u64,
    pub level_mounted: bool,
}

/// 脚本末尾 `[pack-json]` 报告里我们关心的摘要。
#[derive(Clone, Debug, Default)]
pub struct PackScriptSummary {
    /// 脚本自报的成功标志；`None` = 旧版脚本没有该字段（只看退出码）。
    pub ok: Option<bool>,
    pub files: u64,
    pub bytes: u64,
    pub smoke: Option<PackSmoke>,
    /// MINIMAL_EXPOSURE 命中数（`None` = 脚本未报告）。
    pub minimal_exposure_hits: Option<u64>,
    /// 脚本 `errors[]` 里的错误信息（失败时用于把原因带进编辑器日志）。
    pub errors: Vec<String>,
    /// 脚本报告的 C# 方式（`csharp.mode`）。
    pub csharp_mode: Option<String>,
    /// 脚本报告的 AOT 产物字节数（`csharp.aot_bytes`）。
    pub csharp_aot_bytes: Option<u64>,
    /// 脚本是否发生 native→IL fallback。
    pub csharp_fallback: Option<bool>,
    /// 脚本报告的 BECF 方式（`becf.mode`）；旧脚本无此块时为 `None`。
    pub becf_mode: Option<String>,
    /// 脚本报告的 BECF 请求方式（`becf.requested`）。
    pub becf_requested: Option<String>,
    /// 脚本是否发生 native→字节码 fallback（`becf.fallback`）。
    pub becf_fallback: Option<bool>,
    /// 脚本报告的 BECF 回退原因（`becf.fallback_reason`）。
    pub becf_fallback_reason: Option<String>,
    /// 脚本报告的 BECF native 产物字节数（`becf.native_bytes`）。
    pub becf_native_bytes: Option<u64>,
}

impl PackScriptSummary {
    /// 脚本退出码为 0 但 JSON 明确 `ok=false` 时，视为失败（不能假成功）。
    pub fn reported_failure(&self) -> Option<String> {
        if self.ok == Some(false) {
            let errs = self.errors.join("；");
            Some(if errs.is_empty() {
                "打包脚本报告 ok=false（未给出 errors 明细，见完整日志/包外 pack_report）".to_string()
            } else {
                format!("打包脚本报告 ok=false：{errs}")
            })
        } else {
            None
        }
    }
}

/// 解析脚本 stdout 末尾的 `[pack-json] {...}` 单行报告。
///
/// 只取编辑器摘要需要的标量/数组；任何字段缺失都降级为 `None`，
/// 不因报告 schema 微调而让打包本身失败（退出码仍是第一判据）。
pub fn parse_pack_json(line: &str) -> Option<PackScriptSummary> {
    let body = line.trim().strip_prefix("[pack-json]")?.trim();
    if body.is_empty() || !body.starts_with('{') {
        return None;
    }
    let j = becf_json::parse(body).ok()?;
    let mut out = PackScriptSummary::default();
    out.ok = j.get("ok").and_then(|v| v.as_bool());
    if let Some(files) = j.get("files") {
        out.files = files.get("count").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as u64;
        out.bytes = files.get("bytes").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as u64;
    }
    if let Some(sm) = j.get("run_smoke") {
        out.smoke = Some(PackSmoke {
            status: sm
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            exit: sm.get("exit").and_then(|v| v.as_f64()).unwrap_or(-1.0) as i64,
            started: sm.get("script_started").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as u64,
            failed: sm.get("script_failed").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as u64,
            models_loaded: sm.get("models_loaded").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0) as u64,
            level_mounted: sm.get("level_mounted").and_then(|v| v.as_bool()).unwrap_or(false),
        });
    }
    if let Some(me) = j.get("minimal_exposure") {
        out.minimal_exposure_hits = me
            .get("hit_count")
            .and_then(|v| v.as_f64())
            .map(|n| n.max(0.0) as u64);
    }
    if let Some(cs) = j.get("csharp") {
        out.csharp_mode = cs
            .get("mode")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string());
        out.csharp_aot_bytes = cs
            .get("aot_bytes")
            .and_then(|v| v.as_f64())
            .map(|n| n.max(0.0) as u64);
        out.csharp_fallback = cs.get("fallback").and_then(|v| v.as_bool());
    }
    if let Some(bc) = j.get("becf") {
        out.becf_requested = bc
            .get("requested")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string());
        out.becf_mode = bc
            .get("mode")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string());
        out.becf_fallback = bc.get("fallback").and_then(|v| v.as_bool());
        out.becf_fallback_reason = bc
            .get("fallback_reason")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        out.becf_native_bytes = bc
            .get("native_bytes")
            .and_then(|v| v.as_f64())
            .map(|n| n.max(0.0) as u64);
    }
    if let Some(errs) = j.get("errors").and_then(|v| v.as_arr()) {
        for e in errs {
            if let Some(msg) = e.get("message").and_then(|v| v.as_str()) {
                if !msg.trim().is_empty() {
                    out.errors.push(msg.trim().to_string());
                }
            }
        }
    }
    Some(out)
}

/// C# 编译方式在本次打包里的最终状态。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackCSharpMode {
    /// 用户请求的 `il` / `native`。
    pub requested: String,
    /// 实际使用的 `il` / `native`。
    pub effective: String,
    /// 是否从 native 回退到 IL。
    pub fallback: bool,
    pub fallback_reason: Option<String>,
    /// NativeAOT 产物字节数（native 模式）。
    pub aot_bytes: Option<u64>,
    /// NativeAOT 产物相对包内路径（仅为 `mainstream.dll` 内嵌时为空）。
    pub aot_artifact: Option<String>,
}

/// BECF 脚本编译方式在本次打包里的最终状态。
///
/// Rust 字段与 C# 侧同构（`effective`）；序列化到 `[becf-report]` / 脚本
/// `pack_report.json` 的 `becf{...}` 时，实际生效键名为 `mode`。脚本尚未输出该块时，
/// 由 pack.rs 按“native 未接入即显式回退字节码”的同一口径计算，绝不假成功。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackBecfMode {
    /// 用户/CLI/build.json 请求的 `bytecode` / `native`。
    pub requested: String,
    /// 实际生效的 `bytecode` / `native`（JSON 键 `mode`）。
    pub effective: String,
    /// 是否从 native 回退到字节码（开发包强制字节码、或 AOT 未接入）。
    pub fallback: bool,
    pub fallback_reason: Option<String>,
    /// native 产物字节数；当前 Cranelift AOT 未接入，为 `Some(0)`；脚本未报告时为 `None`。
    pub native_bytes: Option<u64>,
}

/// 打包结果。
#[derive(Clone, Debug)]
pub struct PackReport {
    pub ok: bool,
    pub schema: &'static str,
    pub project_root: PathBuf,
    /// 输出目录（脚本打印后由调用方回填；`None` = 脚本没报告，需看日志）。
    pub out_dir: Option<PathBuf>,
    pub profile: PackProfile,
    pub backend: String,
    pub cs: CsharpCheck,
    /// 子进程输出行数（进度/日志完整性）。
    pub lines: usize,
    /// cargo 编译产物的目录（`<target_dir>/release`，默认 `target_pack/release`）。
    pub release_dir: PathBuf,
    /// 脚本报告的产物文件数/总字节（`files.count/bytes`）。
    pub files: u64,
    pub bytes: u64,
    /// 300 帧冒烟摘要（脚本 `run_smoke`）。
    pub smoke: Option<PackSmoke>,
    /// MINIMAL_EXPOSURE 命中数（脚本 `minimal_exposure.hit_count`）。
    pub minimal_exposure_hits: Option<u64>,
    /// C# 编译方式与 native/AOT 摘要。
    pub csharp_mode: PackCSharpMode,
    /// BECF 脚本编译方式与 Cranelift AOT 回退摘要。
    pub becf_mode: PackBecfMode,
}

/// 找 csc：优先 Framework64 v4，其次 dotnet SDK 里的 Roslyn。
pub fn find_csc() -> Option<PathBuf> {
    let mut cands: Vec<PathBuf> = Vec::new();
    for root in [
        r"C:\Windows\Microsoft.NET\Framework64",
        r"C:\Windows\Microsoft.NET\Framework",
    ] {
        if let Ok(rd) = std::fs::read_dir(root) {
            let mut versions: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            versions.sort();
            versions.reverse();
            for v in versions {
                let c = v.join("csc.exe");
                if c.is_file() {
                    cands.push(c);
                }
            }
        }
    }
    if let Ok(p) = std::env::var("BECF_CSC") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    cands.into_iter().next()
}

/// 扫描项目里的 `.cs` 并做编译检查（不执行）。
///
/// 口径（2026-12-13 统一，用户要求）：**不再维护第二套 shim**。C# 预检直接复用
/// 运行期的 [`crate::csharp_precheck`]——同一套 HARNESS_SHIM、引用集、语言版本和
/// csc 缓存。以前这里自带一份简化 shim，缺 `Becf.GameObject`/新组件类时会误杀
/// 合法脚本（`demo_headless_p0` 反例：运行期能编，`--build` 预检 exit 1）。
pub fn check_csharp(project_root: &Path) -> CsharpCheck {
    let mut out = CsharpCheck::default();
    // 找不到编译器就保持 `compiler=None`（未知≠通过）。
    let Some(csc) = find_csc() else {
        return out;
    };
    out.compiler = Some(csc);

    match crate::csharp_precheck::check_project(project_root) {
        Ok(list) => {
            out.files = list.len();
            for c in list {
                for line in &c.errors {
                    out.diags.push(parse_precheck_error(line));
                }
            }
        }
        Err(e) => {
            // 项目里没有 .cs 不算法失败（0 个文件）。
            if e.contains("没有 .cs 脚本") {
                return out;
            }
            out.diags.push(CsDiag {
                file: project_root.display().to_string(),
                line: 0,
                col: 0,
                code: "PRE".into(),
                message: e,
            });
        }
    }
    out
}

/// 解析 `csharp_precheck` 的错误行：`path:12:5 [csharp] CS0246: msg` → [`CsDiag`]。
pub fn parse_precheck_error(line: &str) -> CsDiag {
    let (head, rest) = match line.find(" [") {
        Some(i) => (&line[..i], &line[i + 2..]),
        None => (line, ""),
    };
    let body = rest.strip_prefix("csharp] ").unwrap_or(rest);
    let (code, message) = match body.find(':') {
        Some(i) => (body[..i].trim().to_string(), body[i + 1..].trim().to_string()),
        None => ("CS".to_string(), body.trim().to_string()),
    };
    let mut it = head.rsplitn(3, ':');
    let col = it.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let ln = it.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let file = it.next().unwrap_or(head).to_string();
    CsDiag {
        file,
        line: ln,
        col,
        code,
        message,
    }
}

/// 解析一行 csc 诊断：`C:\p\a.cs(12,5): error CS0103: 名称不存在`。
pub fn parse_cs_diag(line: &str) -> Option<CsDiag> {
    let idx = line.find("): ")?;
    let head = &line[..idx];
    let open = head.rfind('(')?;
    let file = head[..open].trim().to_string();
    let pos = &head[open + 1..];
    let mut it = pos.split(',');
    let ln: u32 = it.next()?.trim().parse().ok()?;
    let col: u32 = it.next().and_then(|c| c.trim().parse().ok()).unwrap_or(0);
    // csc 原文是 `…(12,5): error CS0103: msg`：先剥掉 error/warning 前缀再取代码。
    let mut rest = line[idx + 3..].trim();
    for p in ["error ", "warning ", "错误 ", "警告 "] {
        if let Some(r) = rest.strip_prefix(p) {
            rest = r;
            break;
        }
    }
    let (code, message) = match rest.find(':') {
        Some(i) => (rest[..i].trim().to_string(), rest[i + 1..].trim().to_string()),
        None => ("CS".to_string(), rest.trim().to_string()),
    };
    // csc 的行是 `…(12,5): error CS0103: msg`，severity 在 code 前面，先剥掉。
    let code = code
        .trim_start_matches("error ")
        .trim_start_matches("warning ")
        .to_string();
    // 只收错误/警告，避免把 csc 的版权行当诊断。
    if !(code.starts_with("CS") || code.starts_with("csc")) {
        return None;
    }
    Some(CsDiag {
        file,
        line: ln,
        col,
        code,
        message,
    })
}

#[allow(dead_code)]
fn collect_cs(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if depth > 8 {
        return out;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "target" || name == "becf_cache" || name == "dist" {
            continue;
        }
        let Ok(m) = e.metadata() else { continue };
        if m.is_dir() {
            out.extend(collect_cs(&p, depth + 1));
        } else if p.extension().and_then(|x| x.to_str()) == Some("cs") {
            out.push(p);
        }
    }
    out.sort();
    out
}

/// 原生「选择导出文件夹」对话框。
///
/// Windows 下走 WinForms `FolderBrowserDialog`（STA 线程，系统原生窗口）。
/// 用户取消返回 `Ok(None)`；没有 PowerShell/被策略拦截返回 `Err(原因)`。
pub fn pick_folder(title: &str, initial: Option<&Path>) -> Result<Option<PathBuf>, String> {
    if !cfg!(windows) {
        return Err("当前平台没有实现原生目录选择对话框（Windows 用 FolderBrowserDialog）".into());
    }
    let init = initial
        .map(|p| p.display().to_string().replace('\'', "''"))
        .unwrap_or_default();
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms | Out-Null; \
         $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
         $d.Description = '{}'; \
         if ('{}' -ne '') {{ $d.SelectedPath = '{}' }}; \
         $d.ShowNewFolderButton = $true; \
         if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{ [Console]::Out.Write($d.SelectedPath) }}",
        title.replace('\'', "''"),
        init,
        init
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-Command", &script])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("启动对话框失败：{e}"))?;
    if !out.status.success() {
        return Err(format!(
            "对话框进程退出码 {:?}：{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path.is_empty() {
        Ok(None)
    } else {
        Ok(Some(PathBuf::from(path)))
    }
}

/// 把 `Command` 还原成可读命令行（日志里要能照抄重跑）。
fn cmd_line(cmd: &Command) -> String {
    let mut s = cmd.get_program().to_string_lossy().into_owned();
    for a in cmd.get_args() {
        let a = a.to_string_lossy();
        s.push(' ');
        if a.contains(' ') || a.is_empty() {
            s.push('"');
            s.push_str(&a);
            s.push('"');
        } else {
            s.push_str(&a);
        }
    }
    s
}

/// 流式跑一个子进程：stdout/stderr 逐行交给 sink，返回退出码。
/// 命令行、退出码也走 `log`，保证 UI 明细日志能独立复现一次打包。
fn stream(mut cmd: Command, sink: &mut dyn PackSink) -> Result<i32, String> {
    sink.log(&format!("$ {}", cmd_line(&cmd)), false);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("启动子进程失败：{e}"))?;
    let (tx, rx) = mpsc::channel::<(bool, String)>();
    let mut handles = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send((false, line));
            }
        }));
    }
    if let Some(stderr) = child.stderr.take() {
        let tx = tx.clone();
        handles.push(std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let _ = tx.send((true, line));
            }
        }));
    }
    drop(tx);
    for (is_err, line) in rx {
        sink.log(&line, is_err);
    }
    for h in handles {
        let _ = h.join();
    }
    let status = child.wait().map_err(|e| format!("等待子进程失败：{e}"))?;
    let code = status.code().unwrap_or(-1);
    sink.log(&format!("[exit] {code}"), code != 0);
    Ok(code)
}

/// 读项目 `build.json` 的 `becf.mode`。
///
/// 支持两种写法：`"becf": {"mode": "bytecode"}` 或 `"becf": "bytecode"`。
/// 无 `build.json` / 无 `becf` 键 / 空值都返回 `Ok(None)`（交给脚本与其它校验）；
/// 但 `becf.mode` 是无法识别的枚举值时返回 `Err`——配置错误必须显式失败，不能静默当默认。
pub fn read_build_becf_mode(project_root: &Path) -> Result<Option<BecfMode>, String> {
    let p = project_root.join("build.json");
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(_) => return Ok(None),
    };
    let j = becf_json::parse(&text)
        .map_err(|e| format!("build.json 不是合法 JSON：{e}"))?;
    let Some(becf) = j.get("becf") else { return Ok(None) };
    let raw = if let Some(s) = becf.as_str() {
        Some(s)
    } else {
        becf.get("mode").and_then(|v| v.as_str())
    };
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    BecfMode::parse(raw)
        .map(Some)
        .ok_or_else(|| format!("build.json becf.mode 只能是 bytecode|native（实际：{raw}）"))
}

/// Cranelift AOT 是否已接入 BECF 脚本的编译/打包管线。
///
/// 当前（2026-12-13）**未接入**：请求 native 时必须显式回退字节码并在报告里写明原因，
/// 绝不允许把“请求了 native”当成“已经 native 出包”。接入后把此常量置 true，
/// 并由脚本 `becf` 块回报真实 `native_bytes`。
pub const BECF_NATIVE_WIRED: bool = false;

/// 按档位 / 显式参数 / build.json 解析 BECF 编译方式，并在 native 不可用时显式回退。
///
/// 优先级：CLI/UI 显式 `explicit` > `build.json` 的 `becf.mode` > 默认字节码。
/// 开发包（[`PackProfile::Full`]）固定字节码；正式版请求 native 但 AOT 未接入时回退。
pub fn resolve_becf_mode(
    profile: PackProfile,
    explicit: Option<BecfMode>,
    build_json: Option<BecfMode>,
) -> PackBecfMode {
    let requested = explicit.or(build_json).unwrap_or(BecfMode::Bytecode);
    let requested_str = requested.as_str().to_string();

    if profile == PackProfile::Full && requested == BecfMode::Native {
        return PackBecfMode {
            requested: requested_str,
            effective: BecfMode::Bytecode.as_str().to_string(),
            fallback: true,
            fallback_reason: Some(
                "开发包固定字节码（编辑器/热重载需要动态加载，Cranelift AOT 不适用）".to_string(),
            ),
            native_bytes: Some(0),
        };
    }

    if requested == BecfMode::Native && !BECF_NATIVE_WIRED {
        return PackBecfMode {
            requested: requested_str,
            effective: BecfMode::Bytecode.as_str().to_string(),
            fallback: true,
            fallback_reason: Some(
                "Cranelift AOT 尚未接入 BECF 脚本编译/打包管线，本次回退字节码（native_bytes=0）"
                    .to_string(),
            ),
            native_bytes: Some(0),
        };
    }

    PackBecfMode {
        requested: requested_str,
        effective: requested.as_str().to_string(),
        fallback: false,
        fallback_reason: None,
        native_bytes: None,
    }
}

/// 把 BECF 方式报告序列化成单行 JSON（CLI/编辑器日志可直接抓取，字段与脚本 `becf{}` 对齐）。
/// 注意 Rust 字段叫 `effective`，JSON 键按任务契约输出为 `mode`。
pub fn becf_report_json(r: &PackBecfMode) -> String {
    becf_json::Json::Obj(vec![
        ("requested".to_string(), becf_json::Json::Str(r.requested.clone())),
        ("mode".to_string(), becf_json::Json::Str(r.effective.clone())),
        ("fallback".to_string(), becf_json::Json::Bool(r.fallback)),
        (
            "fallback_reason".to_string(),
            r.fallback_reason
                .clone()
                .map(becf_json::Json::Str)
                .unwrap_or(becf_json::Json::Null),
        ),
        (
            "native_bytes".to_string(),
            r.native_bytes
                .map(|n| becf_json::Json::Num(n as f64))
                .unwrap_or(becf_json::Json::Null),
        ),
    ])
    .dump()
}

/// 终态归一化：保证“请求 native 但没有真正 native 生效”时一定显式 fallback，绝不假成功。
///
/// - Cranelift AOT 未接入（[`BECF_NATIVE_WIRED`] = false）时，任何 `effective=native`
///   都被纠正为 `bytecode` 并标记回退；
/// - `requested=native` 而 `effective!=native` 时，强制 `fallback=true`，原因缺失则补默认文案；
/// - 回退且 `native_bytes` 未知时补 `Some(0)`。
pub fn normalize_becf_report(mut r: PackBecfMode) -> PackBecfMode {
    if r.effective == BecfMode::Native.as_str() && !BECF_NATIVE_WIRED {
        r.effective = BecfMode::Bytecode.as_str().to_string();
        r.fallback = true;
        if r.fallback_reason.is_none() {
            r.fallback_reason = Some(
                "Cranelift AOT 尚未接入 BECF 脚本编译/打包管线，本次回退字节码".to_string(),
            );
        }
        // 未接入就不可能产出真实 native 产物：强制 0，避免旧报告里的非零字节数造成假成功。
        r.native_bytes = Some(0);
    }
    if r.requested == BecfMode::Native.as_str()
        && r.effective != BecfMode::Native.as_str()
    {
        r.fallback = true;
        if r.fallback_reason.is_none() {
            r.fallback_reason = Some(
                "请求 native 但未以 native 生效（AOT 未接入或开发包固定字节码），已回退字节码"
                    .to_string(),
            );
        }
        if r.native_bytes.is_none() {
            r.native_bytes = Some(0);
        }
    }
    r
}

/// 完整打包：可选 cargo 编译 → 脚本装配。返回报告或带原因的错误。
pub fn run_pack(opts: &PackOptions, sink: &mut dyn PackSink) -> Result<PackReport, String> {
    let project_root = absolutize(&opts.project_root);
    if !project_root.join("project.json").is_file() {
        return Err(format!(
            "{} 不是 BECF 项目（缺 project.json）",
            project_root.display()
        ));
    }
    let repo = opts.repo_root();
    // 报告字段沿用既有口径：CARGO_TARGET_DIR 优先，否则开发版 target。
    // 注意：脚本自身默认把产物构建到 <repo>/target_pack（显式 --target-dir），
    // 实际构建目录由 effective_target_dir()/`-TargetDir` 决定，二者用途不同。
    let release_dir = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| repo.join("target"))
        .join("release");

    // BECF 脚本编译方式：CLI/UI 显式优先，否则读 build.json 的 becf.mode；
    // build.json 里写了无法识别的值直接失败（不静默回退成默认）。
    let build_becf = read_build_becf_mode(&project_root)?;

    // 1. C# 预检查（先查，编译一次都别浪费）
    sink.stage(1, STAGE_TOTAL, "C# 脚本预检查");
    sink.progress(-1.0, "C# 脚本预检查（逐文件编译 .cs）");
    let cs = check_csharp(&project_root);
    sink.log(&cs.summary(), false);
    for d in &cs.diags {
        // 口径：`文件:行:列: error CSxxxx: 消息`，UI 可直接跳转。
        sink.log(&format!("[C# ] {d}"), true);
    }
    if !cs.diags.is_empty() {
        return Err(format!(
            "C# 预检查失败：{} 条诊断（首条 {}）",
            cs.diags.len(),
            cs.diags[0]
        ));
    }
    sink.progress(0.08, "C# 预检查完成");

    // 2. 编译 + 3. 装配 + 4. 清理/校验：全部在 pack-project.ps1 内完成。
    // 这里**不**再自己起一次 cargo：进程内的 becf_pack_cli 是从 mainstream.dll 里执行的，
    // 同目录重链会把已映射的 dll 换掉，实测会让整个进程以 -1 直接死掉。
    // 阶段进度由 ScriptTap 依据脚本打印的 `[k/6] 说明` 段标记推进（见 parse_stage_marker），
    // cargo 阶段没有真实百分比，ScriptTap 只发阶段进度（不确定态用负 fraction 表达）。
    let script = opts.script_path();
    if !script.is_file() {
        return Err(format!("打包脚本不存在：{}", script.display()));
    }
    // 脚本侧是否已声明 `-BecfMode` 参数。旧脚本没有该参数时，PowerShell 严格参数绑定会
    // 直接让整包失败，因此只在磁盘脚本确实支持时才透传；否则退化为环境变量钩子（脚本忽略）。
    let script_supports_becf_mode = std::fs::read_to_string(&script)
        .map(|text| text.contains("BecfMode"))
        .unwrap_or(false);
    // -SkipBuild 时不会再编译：先在 target_pack/target 两个候选目录定位工具，
    // 都缺件就明确报错（脚本自身也会断言，这里把“找哪个目录、缺哪些文件”说清楚）。
    if opts.skip_build {
        let found = ensure_release_tools_for_skip_build(&repo, opts.target_dir.as_deref())?;
        sink.log(
            &format!("[preflight] -SkipBuild 工具定位：{}", found.display()),
            false,
        );
    }
    // PATH 上的 `pwsh` 在部分机器上是 5.1 包装器（脚本要 7），优先用真 7。
    // 开发包（含编辑器/项目中心）固定 IL：NativeAOT 无热重载/动态加载。
    let requested_mode = opts.csharp_mode.as_str();
    let effective_mode = if opts.profile == PackProfile::Full {
        CSharpMode::Il
    } else {
        opts.csharp_mode
    };
    if requested_mode != effective_mode.as_str() {
        sink.log(
            "[csharp] 开发包固定 IL，已忽略 native 请求（编辑器/热重载需要动态加载）",
            true,
        );
    }
    // BECF 字节码/Cranelift AOT：开发包固定字节码；正式版请求 native 但 AOT 未接入时
    // 显式回退（resolve_becf_mode 内给原因）。环境变量留给脚本侧读取（脚本当前忽略未知变量）。
    let becf_default = resolve_becf_mode(opts.profile, opts.becf_mode, build_becf);
    std::env::set_var("BECF_PACK_BECF_REQUESTED", &becf_default.requested);
    std::env::set_var("BECF_PACK_BECF_MODE", &becf_default.effective);
    if becf_default.fallback {
        sink.log(
            &format!(
                "[becf] requested={} effective={} fallback=true：{}",
                becf_default.requested,
                becf_default.effective,
                becf_default.fallback_reason.as_deref().unwrap_or("")
            ),
            false,
        );
    }
    let mut cmd = Command::new(pwsh7());
    // 脚本内部按**相对路径** `target\release\*` 取引擎产物，所以 cwd 必须是仓库根
    // （脚本所在 `tools` 的上级）——否则从任意项目目录 `--build` 都会找不到 dll。
    if let Some(root) = script.parent().and_then(|p| p.parent()) {
        cmd.current_dir(root);
    }
    cmd.arg("-NoProfile")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-File")
        .arg(&script)
        .arg("-Project")
        .arg(&project_root)
        .arg("-Backend")
        .arg(&opts.backend)
        .arg("-CSharpMode")
        .arg(effective_mode.as_str());
    // 透传“用户请求”的 BECF 方式（不是回退后的 effective），让脚本侧独立计算开发包强制/
    // AOT 未接入回退并写进它自己的 pack_report.json；脚本不支持该参数时跳过（见上探测）。
    if script_supports_becf_mode {
        cmd.arg("-BecfMode").arg(&becf_default.requested);
    }
    if let Some(out) = &opts.out_dir {
        cmd.arg("-OutDir").arg(out);
    }
    if opts.skip_build {
        cmd.arg("-SkipBuild");
    }
    if opts.no_strip {
        cmd.arg("-NoStrip");
    }
    // 显式指定 cargo 目标目录时透传给脚本；未指定则脚本用其默认 target_pack。
    if let Some(td) = &opts.target_dir {
        cmd.arg("-TargetDir").arg(td);
    }
    if let Some(g) = &opts.game {
        // 脚本的 game 来自 build.json；显式覆盖通过环境变量传给脚本（脚本侧读取）。
        std::env::set_var("BECF_PACK_GAME", g);
    }
    sink.progress(-1.0, "启动打包脚本（编译/装配/剥离/清理）");
    let mut tap = ScriptTap {
        inner: sink,
        lines: 0,
        last_pack_json: None,
    };
    let code = stream(cmd, &mut tap)?;
    let lines = tap.lines;
    // 先解析结构化终态：即使退出码为 0，脚本 JSON 明确 ok=false 也不能当成功。
    let summary = tap
        .last_pack_json
        .as_deref()
        .and_then(parse_pack_json);
    if code != 0 {
        let mut msg = format!("打包脚本失败（退出码 {code}）");
        if let Some(s) = &summary {
            if let Some(e) = s.reported_failure() {
                msg.push_str(&format!("：{e}"));
            }
        }
        return Err(msg);
    }
    if let Some(s) = &summary {
        if let Some(e) = s.reported_failure() {
            return Err(e);
        }
        if let Some(sm) = &s.smoke {
            sink.log(
                &format!(
                    "[smoke] status={} exit={} started={} failed={} models={} level_mounted={}",
                    sm.status, sm.exit, sm.started, sm.failed, sm.models_loaded, sm.level_mounted
                ),
                sm.status == "failed",
            );
        }
        if let Some(hits) = s.minimal_exposure_hits {
            sink.log(
                &format!("[minimal-exposure] hit_count={hits}"),
                hits != 0,
            );
            if hits != 0 {
                return Err(format!(
                    "MINIMAL_EXPOSURE 命中 {hits} 处（脚本应已失败；请查包外 pack_report）"
                ));
            }
        }
        if let Some(mode) = &s.csharp_mode {
            sink.log(
                &format!(
                    "[csharp] mode={} fallback={} aot_bytes={}",
                    mode,
                    s.csharp_fallback.unwrap_or(false),
                    s.csharp_aot_bytes.unwrap_or(0)
                ),
                false,
            );
        }
    }
    sink.progress(1.0, "打包完成");
    sink.stage(STAGE_TOTAL, STAGE_TOTAL, "完成");

    let script_cs_mode = summary.as_ref().and_then(|s| s.csharp_mode.clone());
    let script_aot_bytes = summary.as_ref().and_then(|s| s.csharp_aot_bytes);
    let script_fallback = summary.as_ref().and_then(|s| s.csharp_fallback);
    // 脚本若已输出 becf 块则以脚本为准（未来脚本侧接入后）；否则用 Rust 侧解析结果。
    let becf = match &summary {
        Some(s) if s.becf_mode.is_some() || s.becf_requested.is_some() => PackBecfMode {
            requested: s
                .becf_requested
                .clone()
                .unwrap_or_else(|| becf_default.requested.clone()),
            effective: s
                .becf_mode
                .clone()
                .unwrap_or_else(|| becf_default.effective.clone()),
            fallback: s.becf_fallback.unwrap_or(becf_default.fallback),
            fallback_reason: s
                .becf_fallback_reason
                .clone()
                .or_else(|| becf_default.fallback_reason.clone()),
            native_bytes: s.becf_native_bytes.or(becf_default.native_bytes),
        },
        _ => becf_default.clone(),
    };
    // 防假成功不变量（见 normalize_becf_report）：即使脚本/旧报告把 fallback 写成 false，
    // Rust 侧终态也不会在 native 未接入时谎报成功。
    let becf = normalize_becf_report(becf);
    // 流式日志用简洁人类行（与 [csharp] mode=... 对齐）；机器可读 JSON 由 CLI
    // 在 [build] OK 后统一打印（becf_report_json），避免同一份报告在 stdout 重复。
    sink.log(
        &format!(
            "[becf] requested={} effective={} fallback={} native_bytes={}",
            becf.requested,
            becf.effective,
            becf.fallback,
            becf.native_bytes.unwrap_or(0)
        ),
        becf.fallback,
    );
    let (files, bytes, smoke, me_hits) = match summary {
        Some(s) => (s.files, s.bytes, s.smoke, s.minimal_exposure_hits),
        None => (0, 0, None, None),
    };
    let effective_str = script_cs_mode
        .clone()
        .unwrap_or_else(|| effective_mode.as_str().to_string());
    let fallback = script_fallback.unwrap_or(requested_mode != effective_str);
    Ok(PackReport {
        ok: true,
        schema: SCHEMA,
        project_root,
        out_dir: opts.out_dir.clone(),
        profile: opts.profile,
        backend: opts.backend.clone(),
        cs,
        lines,
        release_dir,
        files,
        bytes,
        smoke,
        minimal_exposure_hits: me_hits,
        csharp_mode: PackCSharpMode {
            requested: requested_mode.to_string(),
            effective: effective_str.clone(),
            fallback,
            fallback_reason: if fallback {
                Some(if opts.profile == PackProfile::Full {
                    "开发包固定 IL（需动态加载/热重载）".to_string()
                } else {
                    "native 工具链不可用或编译失败，已回退 IL（见包外报告）".to_string()
                })
            } else {
                None
            },
            aot_bytes: script_aot_bytes,
            aot_artifact: None,
        },
        becf_mode: becf,
    })
}

fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    }
}

/// 无头 CLI：`becf.exe --build --project <P> [--out <D>] [--profile release|full]
/// [--backend gl|vk] [--game <id>] [--skip-build] [--no-strip] [--check-cs]`。
///
/// 返回进程退出码。`--check-cs` 只做 C# 预检查（编辑器「检查脚本」按钮同源）。
/// 真实 PowerShell 7 的可执行路径；找不到就退回 PATH 上的 `pwsh`。
///
/// `pwsh` 在部分机器上是 5.1 包装器或商店别名，`pack-project.ps1` 要求 7，
/// 所以先按常见安装位置找真 7，最后才回落 PATH。
fn pwsh7() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("BECF_PWSH") {
        let p = std::path::PathBuf::from(p);
        if p.is_file() {
            return p;
        }
    }
    let mut cands: Vec<std::path::PathBuf> = Vec::new();
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        cands.push(std::path::PathBuf::from(pf).join("PowerShell").join("7").join("pwsh.exe"));
    }
    if let Some(pf) = std::env::var_os("ProgramW6432") {
        cands.push(std::path::PathBuf::from(pf).join("PowerShell").join("7").join("pwsh.exe"));
    }
    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        cands.push(
            std::path::PathBuf::from(la)
                .join("Microsoft")
                .join("WindowsApps")
                .join("pwsh.exe"),
        );
    }
    for c in cands {
        if c.is_file() {
            return c;
        }
    }
    std::path::PathBuf::from("pwsh")
}

/// `becf.exe --help` 中关卡容器相关用法（规范 §5）。
pub fn level_cli_help() -> &'static str {
    "关卡容器 .level（BECFLV01）：\n\
     \x20 becf.exe --build-level --project <P> --scene <相对 main_scene> --out <文件.level> [--include-test-only]\n\
     \x20 becf.exe --inspect-level <文件.level>\n\
     \x20 becf.exe --help"
}

/// `becf.exe --help` 中「诊断 / 无头」小节（2026-12-15 补）。
///
/// 只做**文本增补**：下列开关/环境变量均为代码里真实解析的项（作用/取值/默认
/// 见各条注释与对应解析点），不改变任何解析逻辑；原有「仅供诊断」等限定词
/// 原样保留。新增条目必须与解析代码同步，禁止只写 help 不实现。
pub fn diagnostic_cli_help() -> &'static str {
    "诊断 / 无头（抓帧、渲染、编辑器 dump；除特别注明外均为诊断/验收用途，不改变正常发布路径）：\n\
     \x20 becf.exe --play [--dll <mainstream.dll>] [--res WxH] [--aa off|msaa4|msaa8|ssaa2]\n\
     \x20 becf.exe --capture <png> [--capture-after N] [--capture-view scene|game|both]\n\
     \x20              [--capture-cam x,y,z,tx,ty,tz] [--res WxH] [--aa <档位>]\n\
     \x20 --play                  直接进入 Play 模式（默认进编辑器；等价 -p）。\n\
     \x20 --dll <路径>            覆盖加载的 mainstream.dll（默认同目录 mainstream.dll）；\n\
     \x20                          --build/--guide/--help 等转发路径同样使用该 dll（launcher）。\n\
     \x20 --res WxH               窗口/抓帧分辨率，WxH（x/X/× 分隔），正整数；默认取项目配置/内置尺寸。\n\
     \x20 --aa <档位>             抗锯齿：off|msaa4|msaa8|ssaa2；优先级 CLI > BECF_AA > 引擎配置 > msaa4。\n\
     \x20 --capture <png>         抓帧并写 PNG（出现即启用，必须给输出路径）。\n\
     \x20 --capture-after N       跑到第 N 帧再抓（非负整数）；默认 30。\n\
     \x20 --capture-view <视图>   抓哪个视图：scene|game|both；默认 scene；\n\
     \x20                          环境变量 BECF_EDITOR_DUMP_VIEW 为别名（CLI 优先）。\n\
     \x20 --capture-cam <6 浮点>  覆盖相机：eye xyz + target xyz，逗号分隔（如 0,0,10,0,0,0）；\n\
     \x20                          环境变量 BECF_CAPTURE_CAMERA 同口径（CLI 优先）。\n\
     \x20 --exit-after <N>        跑满 N 帧后干净退出（退出码 0，runlog reason=max-frames）；\n\
     \x20                          等价 BECF_MAX_FRAMES=N，支持 --exit-after=N；0 视为未设、非法值忽略；\n\
     \x20                          两者同设时 BECF_MAX_FRAMES 优先（env 先解析，CLI 仅在未设 env 时生效）；\n\
     \x20                          无人值守/抓图诊断用，建议配 30s 外部超时兜底。\n\
     \x20 --sdf-bench <目录>      SDF 文字验收台：三档截图 + 像素对比 + 面板耗时，输出到指定目录。\n\
     环境变量（未设置即默认；布尔项除注明外，1/true 为开）：\n\
     \x20 BECF_FRAME_SECTIONS     设置即启用帧内分段耗时/计数诊断（runlog，任意值含 0 都算开），并强制逐帧写 [frame]；默认关。\n\
     \x20 BECF_PRESENT_LOG        设置即打印呈现路径/直显门控日志（present、直显回退、HUD 回贴等）；默认关。\n\
     \x20 BECF_SOFTBUFFER_CPU_UI=0/false  仅 A/B 用：关闭 softbuffer 回退下 chrome/UI 的 CPU 光栅优化，\n\
     \x20                          回退旧 GPU 交错绘制路径；默认非直显开启，direct=1（GPU 直显）不受影响。\n\
     \x20 BECF_STALL_MS=<毫秒>    卡死看门狗阈值：距上次帧心跳超过该值即写 [stall] 行；默认 2000，0/非法值回退默认。\n\
     \x20 BECF_PLAY_TRACE         设置即向 stderr 输出 Play 阶段 [play-bracket] 细粒度夹逼（前 8 帧与 start_rt 各步）；默认关。\n\
     \x20 BECF_DIRECT_PRESENT=0   【仅供诊断】关闭 GPU 直显、改走 CPU 回读 + softbuffer，\n\
     \x20                          不是支持的发布路径；gl/vk 默认开直显，rust/cpp 离线诊断后端默认关。\n\
     \x20 BECF_UI_SDF=1           启用 SDF 文字批渲染（48px 场缩放）；默认 0=关，仅 1/true 开。\n\
     \x20 BECF_UI_HALO=1          HUD 文字光晕（三层暗色副本）；默认关；非空且不为 0 即开。\n\
     \x20 BECF_EDITOR_DUMP_DIR=<目录>  编辑器连续帧 PNG dump 输出目录（HUD 回贴后、present 前写盘）；\n\
     \x20                          默认不设置=零开销；需配合 BECF_EDITOR_DUMP_FRAMES=\"a-b,c\" 选帧，\n\
     \x20                          或 BECF_EDITOR_DUMP_ELAPSED / BECF_EDITOR_DUMP_PAUSED_FRAMES /\n\
     \x20                          BECF_EDITOR_DUMP_STEP_FRAMES 等条件；只设目录不选帧不产生 PNG。\n\
     \x20 BECF_EDITOR_DUMP_VIEW=scene|game|both  编辑器 dump 视图；默认 scene；CLI --capture-view 优先。\n\
     \x20 BECF_EDITOR_COLLIDER_GIZMO=0  关闭 Scene 碰撞线框；0/off/false/no 关，其余值及未设置=开。\n\
     \x20 BECF_GIZMO_DEBUG=1      每帧输出一条 [gizmo-debug] 碰撞线框链路诊断；默认关。\n\
     \x20 BECF_RENDER_BACKEND=<gl|rust|cpp>  渲染后端；默认 gl；游戏路径仅 rust/cpp 会切到离线诊断后端\n\
     \x20                          （无 swap 直显），其它值不覆盖默认。\n\
     \x20 BECF_AA=<档位>          抗锯齿档位（off|msaa4|msaa8|ssaa2）；优先级低于 --aa、高于引擎配置。\n\
     \x20 BECF_PROJECT_ROOT=<目录> 项目根覆盖（日志目录、.level 宿主查找等）；未设置时按 exe 所在目录解析。\n\
     \x20 BECF_SCENE_GPU=0      关闭 3D 视图的 GPU 场景通道（阴影贴图/贴图 albedo/IBL/水面），\n\
     \x20                          回退旧的 CPU 顶点着色路径；默认开（Scene 与 Game/Play 的 3D 透视视图\n\
     \x20                          均走 GPU 场景通道；正交相机/2D 视图不走）。\n\
     \x20 BECF_SHADOW_QUALITY=<档>  方向光阴影图档位：off|low(1024)|mid(2048，默认)|high(4096)；\n\
     \x20                          off = 不建阴影图也不跑阴影 pass（阴影对比图的\"关\"档）。\n\
     \x20 BECF_WATER=0/1        关闭/开启水面 pass（默认由场景里名为 Water 或\"水面\"的实体决定）。\n\
     \x20 BECF_WATER_REFLECT=<0..1> 平面反射强度；0 = 跳过整个反射 pass（省一半 3D 开销）。\n\
     \x20 BECF_WATER_CAUSTIC=<0..4> 水底焦散强度；0 = 完全没有光斑。\n\
     \x20 BECF_WATER_SPEED=<倍率>  波纹流速倍率（0 = 静止水面，便于对比）。\n\
     \x20 BECF_WATER_ABSORB=<系数> 水体吸收系数（每米；越大越快变暗偏青）。\n\
     \x20 BECF_WATER_WAVE=<0..2>  波纹法线强度（0 = 镜面平面）。\n\
     \x20 BECF_WATER_TIME=<秒>    固定水面时间 t（覆盖引擎时钟）：t / t+0.5 两帧对比与逐像素复现用。\n\
     \x20 BECF_ENV_STRENGTH=<0..4> 环境 IBL 强度（默认 1）。"
}

/// `--build-level`：只编译关卡，不编译 cargo、不碰 dist（规范 §4/§5）。
fn run_build_level(args: &[String]) -> i32 {
    let mut project: Option<String> = None;
    let mut scene: Option<String> = None;
    let mut out: Option<String> = None;
    let mut scene_override: Option<String> = None;
    let mut include_test_only = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--build-level" => {}
            "--project" => {
                i += 1;
                project = args.get(i).cloned();
            }
            "--scene" => {
                i += 1;
                scene = args.get(i).cloned();
            }
            "--out" => {
                i += 1;
                out = args.get(i).cloned();
            }
            // 打包脚本在 C# 改写 .cs→.dll 后，用改写后的场景字节覆盖嵌入；
            // manifest 的 scene/scene_segment 仍以 --scene 为准。
            "--scene-override" => {
                i += 1;
                scene_override = args.get(i).cloned();
            }
            "--include-test-only" => include_test_only = true,
            other => {
                eprintln!("[level] ok=false error=LEVEL_ARGS detail=未知参数：{other}");
                return 2;
            }
        }
        i += 1;
    }

    let (Some(project), Some(scene), Some(out)) = (project, scene, out) else {
        eprintln!(
            "[level] ok=false error=LEVEL_ARGS detail=用法：--build-level --project <P> --scene <rel> --out <file.level> [--include-test-only]"
        );
        return 2;
    };

    let req = becf_assets::level::CompileRequest {
        project: PathBuf::from(&project),
        scene_rel: scene,
        out: PathBuf::from(&out),
        include_test_only,
        scene_override: scene_override.map(PathBuf::from),
    };

    match becf_assets::level::compile_level(&req) {
        Ok(r) => {
            let abs = std::fs::canonicalize(&r.path)
                .unwrap_or_else(|_| r.path.clone())
                .display()
                .to_string();
            println!(
                "[level] ok=true path={abs} bytes={} models={} meshes={} triangles={} scene={}",
                r.bytes,
                r.models.len(),
                r.meshes,
                r.triangles,
                r.scene_rel
            );
            for m in &r.models {
                println!(
                    "[level] model id={} segment={} meshes={} tris={} bytes={} src={}",
                    m.id, m.segment, m.meshes, m.triangles, m.bytes, m.source_rel
                );
            }
            0
        }
        Err(e) => {
            eprintln!("[level] ok=false error={} detail={}", e.code, e.detail);
            2
        }
    }
}

/// `--inspect-level`：只读打印 manifest 摘要与逐段表（规范 §5）。
fn run_inspect_level(path: &str) -> i32 {
    if path.trim().is_empty() {
        eprintln!("[level] ok=false error=LEVEL_ARGS detail=缺少关卡路径");
        return 2;
    }
    let file = match becf_assets::level::LevelFile::open(path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[level] ok=false error=LEVEL_INVALID detail={e}");
            return 2;
        }
    };
    if let Err(e) = file.validate_manifest() {
        eprintln!("[level] ok=false error=LEVEL_INVALID detail={e}");
        return 2;
    }
    let manifest = match file.manifest() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[level] ok=false error=LEVEL_INVALID detail={e}");
            return 2;
        }
    };
    let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    println!(
        "[level] schema={} name={} models={} bytes={}",
        manifest.schema,
        manifest.name,
        manifest.models.len(),
        bytes
    );
    for seg in &file.segments {
        let kind = becf_assets::level::LevelKind::from_u32(seg.kind)
            .map(|k| k.as_str().to_string())
            .unwrap_or_else(|| format!("Unknown({})", seg.kind));
        println!(
            "[level] segment name={} kind={} bytes={} crc={:08X}",
            seg.name, kind, seg.len, seg.crc32
        );
    }
    0
}

pub fn build_cli(args: &[String]) -> i32 {
    // 关卡容器 CLI（规范 §5）：独立分派，不进入打包参数解析。
    if args.iter().any(|a| a == "--build-level") {
        return run_build_level(args);
    }
    if let Some(idx) = args.iter().position(|a| a == "--inspect-level") {
        let path = args.get(idx + 1).map(String::as_str).unwrap_or("");
        return run_inspect_level(path);
    }
    // 教程（2026-12-14）：`--guide <id>` 打正文 / `--guide list` 只打清单 /
    // `--guide <id> --out <文件>` 写 UTF-8 无 BOM 文件。必须先于 `--help` 判定，
    // 否则 `--help --guide x` 会走错分支。
    if let Some(code) = crate::guides::cli(args) {
        return code;
    }
    if args
        .iter()
        .any(|a| a == "--help" || a == "-h" || a == "-help" || a == "/?")
    {
        // Windows 控制台默认 GBK，先切 UTF-8 代码页再打中文（重定向到文件时不受影响，
        // Rust 写出去的本来就是 UTF-8 无 BOM）。
        crate::guides::ensure_utf8_stdout();
        println!("{}", level_cli_help());
        println!("打包：becf.exe --build --project <P> --out <dir> [--skip-build] [--profile release|full] [--csharp-mode il|native] [--becf-mode bytecode|native] [--target-dir <cargo target 目录>]");
        println!("{}", diagnostic_cli_help());
        print!("{}", crate::guides::help_block());
        return 0;
    }

    let mut opts: Option<PackOptions> = None;
    let mut check_only = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--build" => {}
            "--check-cs" => check_only = true,
            "--project" => {
                i += 1;
                let v = args.get(i).cloned().unwrap_or_default();
                opts.get_or_insert_with(|| PackOptions::new(v.clone()));
                if let Some(o) = opts.as_mut() {
                    o.project_root = PathBuf::from(v);
                }
            }
            "--out" => {
                i += 1;
                let v = args.get(i).cloned().unwrap_or_default();
                if let Some(o) = opts.as_mut() {
                    o.out_dir = Some(PathBuf::from(v));
                }
            }
            "--profile" => {
                i += 1;
                let v = args.get(i).cloned().unwrap_or_default();
                if let Some(p) = PackProfile::parse(&v) {
                    if let Some(o) = opts.as_mut() {
                        o.profile = p;
                    }
                }
            }
            "--backend" => {
                i += 1;
                let v = args.get(i).cloned().unwrap_or_default();
                if let Some(o) = opts.as_mut() {
                    o.backend = v;
                }
            }
            "--game" => {
                i += 1;
                let v = args.get(i).cloned().unwrap_or_default();
                if let Some(o) = opts.as_mut() {
                    o.game = Some(v);
                }
            }
            "--csharp-mode" => {
                i += 1;
                let v = args.get(i).cloned().unwrap_or_default();
                match CSharpMode::parse(&v) {
                    Some(m) => {
                        if let Some(o) = opts.as_mut() {
                            o.csharp_mode = m;
                        }
                    }
                    None => {
                        eprintln!("[build] --csharp-mode 只能是 il|native，实际：{v}");
                        return 2;
                    }
                }
            }
            "--csharp-native" | "-CSharpNative" => {
                if let Some(o) = opts.as_mut() {
                    o.csharp_mode = CSharpMode::Native;
                }
            }
            "--csharp-il" | "-CSharpIl" => {
                if let Some(o) = opts.as_mut() {
                    o.csharp_mode = CSharpMode::Il;
                }
            }
            "--becf-mode" => {
                i += 1;
                let v = args.get(i).cloned().unwrap_or_default();
                match BecfMode::parse(&v) {
                    Some(m) => {
                        if let Some(o) = opts.as_mut() {
                            o.becf_mode = Some(m);
                        }
                    }
                    None => {
                        eprintln!("[build] --becf-mode 只能是 bytecode|native，实际：{v}");
                        return 2;
                    }
                }
            }
            "--becf-native" | "-BecfNative" => {
                if let Some(o) = opts.as_mut() {
                    o.becf_mode = Some(BecfMode::Native);
                }
            }
            "--becf-bytecode" | "-BecfBytecode" => {
                if let Some(o) = opts.as_mut() {
                    o.becf_mode = Some(BecfMode::Bytecode);
                }
            }
            // 兼容 ps 脚本的口径（PowerShell 风格开关）：`-SkipBuild` / `-NoStrip`
            // 与 `--skip-build` / `--no-strip` 等价，否则调用方按脚本参数写就被静默忽略，
            // 接着脚本自己起 cargo → 进程内 dll 被重链，进程 -1 死掉（2026-12-13 实测）。
            "--skip-build" | "-SkipBuild" => {
                if let Some(o) = opts.as_mut() {
                    o.skip_build = true;
                }
            }
            "--no-strip" | "-NoStrip" => {
                if let Some(o) = opts.as_mut() {
                    o.no_strip = true;
                }
            }
            // cargo 构建目录（透传给 pack-project.ps1 的 -TargetDir）。不传时脚本默认
            // target_pack（避免覆盖开发版 target\release）；要求复用仓库 target 时显式传
            // `--target-dir E:\becf\target`（2026-12-16：海岸场景正式包只允许用 target）。
            "--target-dir" | "-TargetDir" => {
                i += 1;
                let v = args.get(i).cloned().unwrap_or_default();
                if v.is_empty() {
                    eprintln!("[build] --target-dir 缺目录");
                    return 2;
                }
                opts.get_or_insert_with(|| PackOptions::new(String::new()));
                if let Some(o) = opts.as_mut() {
                    o.target_dir = Some(PathBuf::from(v));
                }
            }
            other => {
                if other.starts_with("--") {
                    eprintln!("[build] 未知参数：{other}");
                    return 2;
                }
            }
        }
        i += 1;
    }
    let Some(opts) = opts else {
        eprintln!("[build] 缺少 --project <项目目录>");
        return 2;
    };
    if check_only {
        let root = absolutize(&opts.project_root);
        let cs = check_csharp(&root);
        println!("{}", cs.summary());
        for d in &cs.diags {
            println!("{d}");
        }
        return if cs.diags.is_empty() { 0 } else { 1 };
    }
    if opts.profile == PackProfile::Release && opts.backend != "gl" {
        eprintln!(
            "[build] 正式包默认 GL；显式 backend={} 会出实验包（不阻断）",
            opts.backend
        );
    }
    let mut sink = ConsoleSink;
    match run_pack(&opts, &mut sink) {
        Ok(r) => {
            println!(
                "[build] OK {} project={} out={} profile={} backend={} csharp={} becf={}{} csfiles={} diags={}",
                r.schema,
                r.project_root.display(),
                r.out_dir
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<build.json out>".into()),
                r.profile.as_str(),
                r.backend,
                r.csharp_mode.effective,
                r.becf_mode.effective,
                if r.becf_mode.fallback {
                    format!("(fallback: {})", r.becf_mode.fallback_reason.as_deref().unwrap_or(""))
                } else {
                    String::new()
                },
                r.cs.files,
                r.cs.diags.len()
            );
            // 机器可读的 BECF 方式报告（字段与脚本 becf{} 对齐），便于验收抓取。
            println!("[becf-report] {}", becf_report_json(&r.becf_mode));
            0
        }
        Err(e) => {
            eprintln!("[build] FAIL {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_csc_diagnostics() {
        let d = parse_cs_diag(r"C:\p\scripts\a.cs(12,5): error CS0103: name does not exist")
            .expect("应解析");
        assert_eq!(d.line, 12);
        assert_eq!(d.col, 5);
        assert_eq!(d.code, "CS0103");
        assert!(d.file.ends_with("a.cs"));
        assert!(parse_cs_diag("Microsoft (R) Visual C# Compiler").is_none());
    }

    #[test]
    fn missing_csc_is_not_a_pass() {
        // 无编译器时 summary 必须写“未执行”，ok() 必须 false。
        let c = CsharpCheck::default();
        assert!(!c.ok());
        assert!(c.summary().contains("未执行"));
    }

    #[test]
    fn cli_requires_project() {
        let args: Vec<String> = vec!["--build".into()];
        assert_eq!(build_cli(&args), 2);
    }

    #[test]
    fn parses_script_stage_markers() {
        let (k, total, label) = parse_stage_marker("[1/6] cargo +nightly build --release").expect("应解析");
        assert_eq!((k, total), (1, 6));
        assert!(label.starts_with("cargo"));
        // 非段标记不误判：普通日志、越界编号、带方括号的路径都不算。
        assert!(parse_stage_marker("  [OK] 闭包 14 项").is_none());
        assert!(parse_stage_marker("[0/6] x").is_none());
        assert!(parse_stage_marker("[7/6] x").is_none());
        assert!(parse_stage_marker("[C# ] file.cs:1:2: error CS1: x").is_none());
    }

    #[test]
    fn script_tap_forwards_progress_and_logs() {
        // 默认 progress 空实现不破坏老 sink；ScriptTap 只把段标记翻译成 stage+progress。
        struct OnlyStage(Vec<String>);
        impl PackSink for OnlyStage {
            fn stage(&mut self, i: usize, t: usize, l: &str) {
                self.0.push(format!("{i}/{t} {l}"));
            }
            fn log(&mut self, _line: &str, _is_err: bool) {}
        }
        let mut inner = OnlyStage(Vec::new());
        {
            let mut tap = ScriptTap {
                inner: &mut inner as &mut dyn PackSink,
                lines: 0,
                last_pack_json: None,
            };
            tap.log("hello", false);
            tap.log("[2/6] 复制引擎产物", false);
        }
        assert_eq!(inner.0, vec!["3/7 复制引擎产物".to_string()]);
    }

    #[test]
    fn repo_root_honours_script_location() {
        let mut o = PackOptions::new(".");
        o.script = Some(PathBuf::from(r"E:\becf\tools\pack-project.ps1"));
        assert_eq!(o.repo_root(), PathBuf::from(r"E:\becf"));
        assert_eq!(o.script_path(), PathBuf::from(r"E:\becf\tools\pack-project.ps1"));
    }

    #[test]
    fn parses_precheck_error_lines() {
        let d = parse_precheck_error(
            r"E:\p\scripts\a.cs:80:12 [csharp] CS0246: 未能找到类型或命名空间名称“AudioSource”",
        );
        assert_eq!((d.line, d.col), (80, 12), "{d:?}");
        assert_eq!(d.code, "CS0246");
        assert!(d.file.ends_with("a.cs"));
    }

    #[test]
    fn csharp_check_uses_runtime_harness_shim() {
        // 反例回归（demo_headless_p0）：脚本用 `Becf.GameObject` 时预检必须能编过。
        // 预检与运行期共用 csharp_precheck 的 HARNESS_SHIM，不允许再出现第二套 shim。
        let dir = std::env::temp_dir().join(format!("becf_cs_shim_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(
            dir.join("scripts/gameobject.cs"),
            "using Becf;\npublic static class Demo {\n    public static string on_start(string a) {\n        GameObject go = GameObject.Self();\n        return go == null ? \"no\" : \"ok\";\n    }\n}\n",
        )
        .unwrap();
        let c = check_csharp(&dir);
        if c.compiler.is_none() {
            eprintln!("跳过：本机没有 csc");
        } else {
            assert!(c.diags.is_empty(), "Becf.GameObject 必须由预检 shim 提供：{:?}", c.diags);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn csharp_check_reports_line_numbers() {
        let dir = std::env::temp_dir().join(format!("becf_cs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(
            dir.join("scripts/bad.cs"),
            "public static class Bad { static void on_update() { int x = ; } }\n",
        )
        .unwrap();
        let c = check_csharp(&dir);
        if c.compiler.is_none() {
            eprintln!("跳过：本机没有 csc");
        } else {
            assert_eq!(c.files, 1);
            assert!(!c.diags.is_empty(), "坏语法必须报诊断");
            assert_eq!(c.diags[0].line, 1, "行号必须指回用户文件");
            assert!(c.diags[0].code.starts_with("CS"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn unique_tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "becf_pack_{tag}_{}_{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch_required(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        for f in REQUIRED_RELEASE_TOOLS {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
    }

    #[test]
    fn locate_release_dir_prefers_target_pack_then_target() {
        let root = unique_tmp("locate");
        assert!(locate_release_dir(&root, None).is_none());

        let target_rel = root.join("target").join("release");
        touch_required(&target_rel);
        assert_eq!(
            locate_release_dir(&root, None).as_deref(),
            Some(target_rel.as_path())
        );

        let pack_rel = root.join("target_pack").join("release");
        touch_required(&pack_rel);
        assert_eq!(
            locate_release_dir(&root, None).as_deref(),
            Some(pack_rel.as_path())
        );

        let explicit = root.join("custom").join("release");
        touch_required(&explicit);
        assert_eq!(
            locate_release_dir(&root, Some(&root.join("custom"))).as_deref(),
            Some(explicit.as_path())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_release_tools_lists_absent_files() {
        let dir = unique_tmp("missing");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("becf.exe"), b"x").unwrap();
        let missing = missing_release_tools(&dir);
        assert!(missing.contains(&"mainstream.dll".to_string()));
        assert!(missing.contains(&"bfasset.exe".to_string()));
        assert!(!missing.contains(&"becf.exe".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skip_build_preflight_errors_when_both_dirs_empty() {
        let root = unique_tmp("skipempty");
        let err = ensure_release_tools_for_skip_build(&root, None).unwrap_err();
        assert!(err.contains("target_pack"), "错误要列出 target_pack：{err}");
        assert!(err.contains("target"), "错误要列出 target：{err}");
        assert!(err.contains("bfasset.exe"), "要说明缺哪个工具：{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_pack_json_smoke_and_exposure() {
        let line = r#"[pack-json] {"ok":true,"stage":"done","files":{"count":12,"bytes":15332838},"run_smoke":{"status":"ok","exit":0,"script_started":1,"script_failed":0,"models_loaded":8,"level_mounted":true},"minimal_exposure":{"hit_count":0,"forbidden_count":0},"errors":[]}"#;
        let s = parse_pack_json(line).expect("应解析");
        assert_eq!(s.ok, Some(true));
        assert_eq!(s.files, 12);
        assert_eq!(s.bytes, 15332838);
        let sm = s.smoke.as_ref().expect("smoke");
        assert_eq!(sm.status, "ok");
        assert_eq!(sm.exit, 0);
        assert_eq!(sm.started, 1);
        assert_eq!(sm.failed, 0);
        assert_eq!(sm.models_loaded, 8);
        assert!(sm.level_mounted);
        assert_eq!(s.minimal_exposure_hits, Some(0));
        assert!(s.errors.is_empty());
        assert!(s.reported_failure().is_none());
    }

    #[test]
    fn pack_json_ok_false_is_reported_failure() {
        let line = r#"[pack-json] {"ok":false,"stage":"failed:run-smoke","errors":[{"code":"RUN_SMOKE","message":"退出码 1（期望 0）"}]}"#;
        let s = parse_pack_json(line).expect("应解析");
        assert_eq!(s.ok, Some(false));
        let msg = s.reported_failure().expect("必须判失败");
        assert!(msg.contains("退出码 1"), "{msg}");
    }

    #[test]
    fn pack_json_ignores_non_json_and_missing_fields() {
        assert!(parse_pack_json("[1/6] cargo build").is_none());
        assert!(parse_pack_json("[pack-json] not-json").is_none());
        let s = parse_pack_json("[pack-json] {}").expect("空对象也能解析");
        assert_eq!(s.ok, None);
        assert!(s.smoke.is_none());
        assert_eq!(s.minimal_exposure_hits, None);
        assert!(s.reported_failure().is_none());
    }

    #[test]
    fn effective_target_dir_defaults_to_target_pack() {
        let mut o = PackOptions::new("E:\\becf");
        o.script = Some(PathBuf::from(r"E:\becf\tools\pack-project.ps1"));
        o.target_dir = Some(PathBuf::from(r"E:\becf\_tmp_gate\custom_target"));
        assert_eq!(
            o.effective_target_dir(),
            PathBuf::from(r"E:\becf\_tmp_gate\custom_target")
        );
        o.target_dir = None;
        assert_eq!(
            o.effective_target_dir(),
            PathBuf::from(r"E:\becf\target_pack")
        );
        assert_eq!(
            o.release_dir(),
            PathBuf::from(r"E:\becf\target_pack\release")
        );
    }

    #[test]
    fn becf_mode_parse_aliases() {
        assert_eq!(BecfMode::parse("bytecode"), Some(BecfMode::Bytecode));
        assert_eq!(BecfMode::parse("字节码"), Some(BecfMode::Bytecode));
        assert_eq!(BecfMode::parse("native"), Some(BecfMode::Native));
        assert_eq!(BecfMode::parse("cranelift"), Some(BecfMode::Native));
        assert_eq!(BecfMode::parse("机器码"), Some(BecfMode::Native));
        assert_eq!(BecfMode::parse("il"), None, "BECF 没有 IL 概念，不能误当字节码");
        assert_eq!(BecfMode::parse("bogus"), None);
        assert_eq!(BecfMode::Bytecode.as_str(), "bytecode");
        assert_eq!(BecfMode::Native.as_str(), "native");
    }

    #[test]
    fn resolve_becf_release_native_falls_back_to_bytecode() {
        // Cranelift AOT 未接入：正式版请求 native 也必须显式回退，不能假成功。
        let r = resolve_becf_mode(PackProfile::Release, Some(BecfMode::Native), None);
        assert_eq!(r.requested, "native");
        assert_eq!(r.effective, "bytecode");
        assert!(r.fallback);
        assert_eq!(r.native_bytes, Some(0));
        assert!(r.fallback_reason.as_deref().unwrap_or("").contains("Cranelift"));
    }

    #[test]
    fn resolve_becf_release_bytecode_no_fallback() {
        let r = resolve_becf_mode(PackProfile::Release, Some(BecfMode::Bytecode), None);
        assert_eq!(r.effective, "bytecode");
        assert!(!r.fallback);
        assert_eq!(r.fallback_reason, None);
    }

    #[test]
    fn resolve_becf_dev_forces_bytecode_even_if_native_requested() {
        let r = resolve_becf_mode(PackProfile::Full, Some(BecfMode::Native), None);
        assert_eq!(r.requested, "native");
        assert_eq!(r.effective, "bytecode");
        assert!(r.fallback);
        assert!(r.fallback_reason.as_deref().unwrap_or("").contains("开发包"));
    }

    #[test]
    fn resolve_becf_build_json_used_when_no_explicit() {
        let r = resolve_becf_mode(
            PackProfile::Release,
            None,
            Some(BecfMode::Native),
        );
        assert_eq!(r.requested, "native");
        assert!(r.fallback);
        // 显式优先于 build.json。
        let r2 = resolve_becf_mode(
            PackProfile::Release,
            Some(BecfMode::Bytecode),
            Some(BecfMode::Native),
        );
        assert_eq!(r2.requested, "bytecode");
        assert!(!r2.fallback);
    }

    #[test]
    fn read_build_becf_mode_object_and_string() {
        let dir = unique_tmp("becfbuild");
        std::fs::write(
            dir.join("build.json"),
            r#"{"name":"P","becf":{"mode":"native"}}"#,
        )
        .unwrap();
        assert_eq!(
            read_build_becf_mode(&dir).unwrap(),
            Some(BecfMode::Native)
        );

        std::fs::write(dir.join("build.json"), r#"{"becf":"bytecode"}"#).unwrap();
        assert_eq!(
            read_build_becf_mode(&dir).unwrap(),
            Some(BecfMode::Bytecode)
        );

        std::fs::write(dir.join("build.json"), r#"{"name":"P"}"#).unwrap();
        assert_eq!(read_build_becf_mode(&dir).unwrap(), None);

        std::fs::write(dir.join("build.json"), r#"{"becf":{"mode":"wat"}}"#).unwrap();
        assert!(
            read_build_becf_mode(&dir).is_err(),
            "非法 becf.mode 必须报错"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_pack_json_becf_block() {
        let line = r#"[pack-json] {"ok":true,"stage":"done","becf":{"requested":"native","mode":"bytecode","fallback":true,"fallback_reason":"Cranelift 未接入","native_bytes":0}}"#;
        let s = parse_pack_json(line).expect("应解析");
        assert_eq!(s.becf_requested.as_deref(), Some("native"));
        assert_eq!(s.becf_mode.as_deref(), Some("bytecode"));
        assert_eq!(s.becf_fallback, Some(true));
        assert_eq!(s.becf_fallback_reason.as_deref(), Some("Cranelift 未接入"));
        assert_eq!(s.becf_native_bytes, Some(0));
    }

    #[test]
    fn becf_report_json_shape() {
        let r = PackBecfMode {
            requested: "native".into(),
            effective: "bytecode".into(),
            fallback: true,
            fallback_reason: Some("原因".into()),
            native_bytes: Some(0),
        };
        let j = becf_report_json(&r);
        assert!(j.contains("\"requested\":\"native\""), "{j}");
        assert!(j.contains("\"mode\":\"bytecode\""), "{j}");
        assert!(j.contains("\"fallback\":true"), "{j}");
        assert!(j.contains("\"native_bytes\":0"), "{j}");
    }

    #[test]
    fn normalize_forces_fallback_when_native_requested_but_bytecode_effective() {
        // 脚本/旧报告若把 fallback 写成 false，Rust 终态也必须纠正，不能假成功。
        let r = PackBecfMode {
            requested: "native".into(),
            effective: "bytecode".into(),
            fallback: false,
            fallback_reason: None,
            native_bytes: None,
        };
        let n = normalize_becf_report(r);
        assert!(n.fallback);
        assert_eq!(n.effective, "bytecode");
        assert_eq!(n.native_bytes, Some(0));
        assert!(n.fallback_reason.as_deref().unwrap_or("").contains("native"));
    }

    #[test]
    fn normalize_downgrades_spurious_native_effective_when_aot_unwired() {
        let r = PackBecfMode {
            requested: "native".into(),
            effective: "native".into(),
            fallback: false,
            fallback_reason: None,
            native_bytes: Some(1234),
        };
        let n = normalize_becf_report(r);
        assert_eq!(n.effective, "bytecode");
        assert!(n.fallback);
        // AOT 未接入时即使旧报告给了非零字节数，也必须纠正为 0（不存在真实 native 产物）。
        assert_eq!(n.native_bytes, Some(0));
    }

    #[test]
    fn normalize_keeps_plain_bytecode_without_fallback() {
        let r = PackBecfMode {
            requested: "bytecode".into(),
            effective: "bytecode".into(),
            fallback: false,
            fallback_reason: None,
            native_bytes: None,
        };
        let n = normalize_becf_report(r);
        assert!(!n.fallback);
        assert_eq!(n.effective, "bytecode");
        assert_eq!(n.native_bytes, None);
    }

    #[test]
    fn cli_rejects_unknown_becf_mode_before_project() {
        let code = build_cli(&["--build".into(), "--project".into(), "P".into(), "--becf-mode".into(), "bogus".into()]);
        assert_eq!(code, 2);
    }
}
