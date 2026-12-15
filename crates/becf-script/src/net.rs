//! Python（及未来其它脚本后端）网络与写盘安全边界。
//!
//! 口径（docs/port/00 第 12.1 节）：
//! * 网络域名走 config `net.allow_hosts` 白名单，越界返回 `net_denied: <host>`；
//! * 所有网络调用必须带超时（默认 5s）与取消句柄，实际请求在工作线程执行，
//!   结果回投帧循环事件队列，主线程不阻塞；
//! * 脚本写盘仅限用户数据目录（exe 同目录 `userdata/`、`%LOCALAPPDATA%\becf\`），
//!   打开包内路径写入直接拒绝。
//!
//! 本模块只提供**可单测的策略判定与取消句柄**；真实 HTTP 客户端由引擎侧接入
//! （reqwest/ureq 等），并在工作线程里调用 [`NetPolicy::check_host`]。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// 默认网络超时。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// 网络/文件策略。
#[derive(Clone, Debug, Default)]
pub struct NetPolicy {
    /// 允许的主机名（精确匹配；以 `.` 开头表示域名后缀，如 `.example.com`）。
    pub allow_hosts: HashSet<String>,
    /// 允许写入的用户数据根目录（已规范化为绝对路径）。
    pub user_data_roots: Vec<PathBuf>,
    /// 包内/只读根目录（脚本写入这些路径一律拒绝）。
    pub package_roots: Vec<PathBuf>,
    /// 单次网络调用超时。
    pub timeout: Duration,
}

impl NetPolicy {
    pub fn new() -> Self {
        Self {
            allow_hosts: HashSet::new(),
            user_data_roots: Vec::new(),
            package_roots: Vec::new(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// 从 config `net.allow_hosts` 构造（逗号/空白分隔）。
    pub fn with_allow_hosts(mut self, hosts: impl IntoIterator<Item = impl Into<String>>) -> Self {
        for h in hosts {
            self.allow_hosts.insert(normalize_host(&h.into()));
        }
        self
    }

    pub fn add_user_data_root(&mut self, p: impl Into<PathBuf>) {
        self.user_data_roots.push(normalize_path(&p.into()));
    }

    pub fn add_package_root(&mut self, p: impl Into<PathBuf>) {
        self.package_roots.push(normalize_path(&p.into()));
    }

    /// 主机白名单校验。`host` 可带端口（`example.com:443`）。
    pub fn check_host(&self, host: &str) -> Result<(), String> {
        let h = normalize_host(host);
        let host_only = h.split(':').next().unwrap_or(&h);
        if self.allow_hosts.is_empty() {
            // 未配置白名单：默认拒绝所有外网（安全默认）。
            return Err(format!("net_denied: {host_only}（未配置 net.allow_hosts）"));
        }
        for allowed in &self.allow_hosts {
            if allowed.starts_with('.') {
                // 后缀匹配：`.example.com` 匹配 `a.example.com` 与 `example.com`。
                let base = &allowed[1..];
                if host_only == base || host_only.ends_with(allowed.as_str()) {
                    return Ok(());
                }
            } else if host_only == allowed.as_str() {
                return Ok(());
            }
        }
        Err(format!("net_denied: {host_only}"))
    }

    /// 写盘路径校验：必须落在用户数据目录，且不得落在包内目录。
    pub fn check_write_path(&self, path: &Path) -> Result<(), String> {
        let norm = normalize_path(path);

        // 包内路径优先拒绝（即使碰巧在 userdata 下也不允许，除非显式配置）。
        for root in &self.package_roots {
            if is_within(&norm, root) {
                return Err(format!(
                    "write_denied: 禁止写入包内/只读路径 {}",
                    norm.display()
                ));
            }
        }

        if self.user_data_roots.is_empty() {
            return Err(format!(
                "write_denied: 未配置用户数据目录，拒绝写入 {}",
                norm.display()
            ));
        }
        for root in &self.user_data_roots {
            if is_within(&norm, root) {
                return Ok(());
            }
        }
        Err(format!(
            "write_denied: 路径不在用户数据目录内：{}",
            norm.display()
        ))
    }
}

/// 取消句柄：工作线程在网络循环/分片读取中轮询。
#[derive(Debug)]
pub struct CancelToken {
    cancelled: AtomicBool,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        CancelToken {
            cancelled: AtomicBool::new(false),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// 规范化主机名：小写、去 scheme、去路径、去末尾斜杠。
fn normalize_host(raw: &str) -> String {
    let mut h = raw.trim().to_lowercase();
    if let Some(pos) = h.find("://") {
        h = h[pos + 3..].to_string();
    }
    if let Some(pos) = h.find('/') {
        h.truncate(pos);
    }
    h.trim_end_matches('/').to_string()
}

/// 词法规范化路径（不要求文件存在，避免文件系统副作用）。
fn normalize_path(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        use std::path::Component;
        match comp {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

/// 判断 `path` 是否在 `root` 内（词法前缀比较）。
fn is_within(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> NetPolicy {
        let mut p = NetPolicy::new();
        p.allow_hosts = ["api.example.com".into(), ".cdn.test".into()]
            .into_iter()
            .collect();
        p.add_user_data_root("userdata");
        p.add_package_root("dist");
        p
    }

    #[test]
    fn host_whitelist_exact_and_suffix() {
        let p = policy();
        assert!(p.check_host("api.example.com").is_ok());
        assert!(p.check_host("https://api.example.com/v1/x").is_ok());
        assert!(p.check_host("img.cdn.test:8443").is_ok());
        assert!(p.check_host("evil.com").is_err());
        let err = p.check_host("evil.com").unwrap_err();
        assert!(err.contains("net_denied: evil.com"));
    }

    #[test]
    fn empty_whitelist_denies_all() {
        let p = NetPolicy::new();
        assert!(p.check_host("anything").is_err());
    }

    #[test]
    fn write_path_userdata_allowed_package_denied() {
        let p = policy();
        assert!(p
            .check_write_path(Path::new("userdata/save.json"))
            .is_ok());
        assert!(p
            .check_write_path(Path::new("dist/scripts/a.lua"))
            .is_err());
        // 越出 userdata
        assert!(p.check_write_path(Path::new("C:/Windows/x")).is_err());
    }

    #[test]
    fn cancel_token() {
        let t = CancelToken::new();
        assert!(!t.is_cancelled());
        t.cancel();
        assert!(t.is_cancelled());
    }
}
