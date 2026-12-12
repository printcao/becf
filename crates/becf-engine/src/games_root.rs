//! 项目资源根目录解析。
//!
//! 引擎只交付本体；场景/脚本/模型等项目内容位于用户项目目录下。
//! 所有"打开场景""发现脚本目录"都经本模块解析，避免各处以 CWD 硬拼路径。
//!
//! 解析顺序：
//! 1. 环境变量 `BECF_GAMES_ROOT`（可指向项目根，或直接指向其下的 `projects/`）；
//! 2. 工作目录及其 `projects/` 子目录；
//! 3. exe 目录及其上两级（兼容 `target/debug/becf.exe` 布局）。

use std::path::{Path, PathBuf};

/// 候选游戏根（未去重，按优先级排列）。
pub fn roots() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    if let Ok(root) = std::env::var("BECF_GAMES_ROOT") {
        if !root.is_empty() {
            let p = PathBuf::from(root);
            // 允许直接给 games/ 或给它的父目录
            v.push(if p.join("games").is_dir() { p } else { p });
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        v.push(cwd.join("projects"));
        v.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            v.push(dir.to_path_buf());
            v.push(dir.join(".."));
            v.push(dir.join("../.."));
        }
    }
    v
}

/// 把场景/资源引用解析成真实存在的路径。
///
/// - 绝对路径或相对路径直接命中 → 原样返回；
/// - 裸名（如 `home_models.scene`）→ 在 `<root>/games/<游戏>/scenes/` 下按名字查找；
/// - 含 `games/` 前缀（如 `games/engine/scenes/home.scene`）→ 在各游戏根下拼接查找。
///
/// 全部失败返回 `None`，由调用方报"找不到场景"而不是拼一个错路径去读盘。
pub fn resolve(entry: impl AsRef<Path>) -> Option<PathBuf> {
    let entry = entry.as_ref();
    // 绝对路径且真实存在：直接用（用户显式指定的文件）。
    if entry.is_file() {
        return Some(entry.to_path_buf());
    }
    let s = entry.to_string_lossy().replace('\\', "/");
    let is_bare = !s.contains('/');

    // 绝对路径（或旧布局路径）里可能带着 `games/...` 尾巴：把尾巴当相对引用，
    // 在各游戏根下重找。这样引擎仓库搬到别处、游戏根换盘都不会读错盘。
    let mut rels: Vec<String> = Vec::new();
    if !entry.is_absolute() {
        rels.push(s.clone());
    }
    if let Some(i) = s.find("games/") {
        rels.push(s[i..].to_string());
    }
    // 去重，保持优先级
    let mut seen = std::collections::HashSet::new();
    rels.retain(|r| seen.insert(r.clone()));

    for root in roots() {
        for rel in &rels {
            let p = root.join(rel);
            if p.is_file() {
                return Some(p);
            }
        }
        // 裸名：遍历 games/*/scenes/ 或 games/*/（脚本等）
        if is_bare {
            if let Ok(rd) = std::fs::read_dir(root.join("games")) {
                for g in rd.flatten() {
                    let cand = g.path().join("scenes").join(&s);
                    if cand.is_file() {
                        return Some(cand);
                    }
                    let cand = g.path().join(&s);
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
        }
        // 游戏根直接就是 games/ 的情况
        if let Some(stripped) = s.strip_prefix("games/") {
            let cand = root.join(stripped);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// 在游戏根下查找脚本目录 `<root>/games/<游戏>/scripts`（供脚本宿主自动发现）。
pub fn game_script_dirs(game: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in roots() {
        let dir = root.join("games").join(game).join("scripts");
        if dir.is_dir() {
            out.push(dir);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_name_resolves_under_first_root() {
        // 不依赖真实磁盘内容：只验证不 panic 且未命中时返回 None。
        let r = resolve("__becf_no_such_scene__.scene");
        assert!(r.is_none());
    }

    #[test]
    fn roots_never_empty() {
        assert!(!roots().is_empty());
    }
}
