//! C# 内存加载引导器的 Rust 侧：
//! * 把构建期编译好的 `becf_memloader.dll`（见 `build.rs` / `memloader.cs`）
//!   通过 `include_bytes!` 内嵌进 mainstream.dll；
//! * 首次使用时按 sha256 释放到系统临时目录（原子写），供
//!   `ICLRRuntimeHost::ExecuteInDefaultAppDomain` 以文件路径加载；
//! * 提供标准 base64 编码，把脚本程序集字节作为参数传给引导器，
//!   引导器内部 `Assembly.Load(byte[])`，全程不写脚本 DLL。
//!
//! 注意：释放到 `%TEMP%` 的是**引擎运行时引导器**（非游戏脚本、不在
//! `scripts/` 下），正式包内不会出现任何独立脚本程序集。

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::container::sha256_hex;

/// 构建期嵌入的引导器 PE（build.rs 优先用 csc 重编，否则复制已提交 DLL）。
static MEMLOADER_DLL: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/becf_memloader.dll"));

static CACHED_PATH: OnceLock<PathBuf> = OnceLock::new();

/// 引导器 PE 字节（测试/校验用）。
pub fn bytes() -> &'static [u8] {
    MEMLOADER_DLL
}

/// 释放引导器到临时目录并返回其路径；按内容哈希命名，重复调用不重写。
pub fn ensure_dll() -> Result<PathBuf, String> {
    if let Some(p) = CACHED_PATH.get() {
        if p.is_file() {
            return Ok(p.clone());
        }
    }

    let hash = sha256_hex(MEMLOADER_DLL);
    let dir = std::env::temp_dir().join("becf_memloader");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建引导器临时目录 {} 失败：{e}", dir.display()))?;
    let path = dir.join(format!("{}.dll", &hash[..16]));

    if !path.is_file() {
        // 复用尾块模块的原子写（同目录临时文件 + rename），避免半文件被 CLR 加载。
        crate::scripttail::atomic_write(&path, MEMLOADER_DLL)
            .map_err(|e| format!("释放 C# 内存引导器失败：{}", e.message))?;
    }

    let _ = CACHED_PATH.set(path.clone());
    Ok(path)
}

/// 标准 base64 编码（RFC 4648，带 `=` 填充）。脚本程序集可能较大，
/// 用预分配缓冲避免反复扩容。
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let out_len = input.len().div_ceil(3) * 4;
    let mut out = Vec::with_capacity(out_len);
    let mut i = 0;
    while i + 3 <= input.len() {
        let b0 = input[i] as u32;
        let b1 = input[i + 1] as u32;
        let b2 = input[i + 2] as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize]);
        out.push(TABLE[((n >> 12) & 0x3F) as usize]);
        out.push(TABLE[((n >> 6) & 0x3F) as usize]);
        out.push(TABLE[(n & 0x3F) as usize]);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let b0 = input[i] as u32;
        let n = b0 << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize]);
        out.push(TABLE[((n >> 12) & 0x3F) as usize]);
        out.push(b'=');
        out.push(b'=');
    } else if rem == 2 {
        let b0 = input[i] as u32;
        let b1 = input[i + 1] as u32;
        let n = (b0 << 16) | (b1 << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize]);
        out.push(TABLE[((n >> 12) & 0x3F) as usize]);
        out.push(TABLE[((n >> 6) & 0x3F) as usize]);
        out.push(b'=');
    }
    // SAFETY: 全部输出均为 ASCII 字母/数字/+/=/。
    unsafe { String::from_utf8_unchecked(out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"hello world"), "aGVsbG8gd29ybGQ=");
    }

    #[test]
    fn loader_pe_is_embedded_and_writable() {
        // 引导器必须是合法 PE（MZ 头），且能释放到临时目录。
        assert!(MEMLOADER_DLL.starts_with(b"MZ"), "引导器不是 PE");
        let p = ensure_dll().unwrap();
        assert!(p.is_file());
        assert_eq!(std::fs::read(&p).unwrap(), MEMLOADER_DLL);
    }
}
