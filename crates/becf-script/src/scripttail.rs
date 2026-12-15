//! BECFSCR1：mainstream.dll 尾部脚本块（追加 / 剥离 / 校验）。
//!
//! 布局（小端，全部定长）：
//!
//! ```text
//! [原始 DLL 字节][BECFPKG1 包][payload_len u64][crc32(payload) u32]["BECFSCR1" 8B]
//! ```
//!
//! * 魔数固定在文件最后 8 字节，运行期从 EOF 反向定位；
//! * `payload_len` 是 BECFPKG1 包长度，`crc32` 覆盖整个包；
//! * 追加前先剥离旧块，因此重复执行 `embed-scripts` 幂等；
//! * 写文件一律「同目录临时文件 + flush/sync + rename」，避免写一半的 DLL。
//!
//! 尾块不影响 PE 加载：Windows 加载器只按 PE 头/节表映射，文件尾部附加数据
//! （overlay）会被忽略；mainstream.dll 已加载时 rename 会因共享违例失败，
//! 这是预期行为（打包期 DLL 未运行）。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::container::crc32;

/// 尾块魔数（EOF 最后 8 字节）。
pub const TAIL_MAGIC: &[u8; 8] = b"BECFSCR1";
/// 尾部元数据长度：len u64 + crc u32 + magic 8。
pub const FOOTER_LEN: usize = 8 + 4 + 8;

/// 尾块操作错误（人话，不 panic）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailError {
    pub message: String,
}

impl TailError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for TailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for TailError {}

/// 从 DLL 字节中读取尾块 payload。
///
/// * 无尾块（末尾不是魔数）→ `Ok(None)`；
/// * 有魔数但长度/CRC/截断异常 → `Err`（不静默当无块，避免坏包被当成干净 DLL）。
pub fn read_tail(dll: &[u8]) -> Result<Option<Vec<u8>>, TailError> {
    if dll.len() < FOOTER_LEN || &dll[dll.len() - 8..] != TAIL_MAGIC {
        return Ok(None);
    }
    let footer_start = dll.len() - FOOTER_LEN;
    let len_bytes: [u8; 8] = dll[footer_start..footer_start + 8].try_into().unwrap();
    let crc_bytes: [u8; 4] = dll[footer_start + 8..footer_start + 12].try_into().unwrap();
    let payload_len = u64::from_le_bytes(len_bytes) as usize;
    let stored_crc = u32::from_le_bytes(crc_bytes);

    let payload_start = footer_start
        .checked_sub(payload_len)
        .ok_or_else(|| TailError::new("BECFSCR1 长度字段越界（payload_len 过大）"))?;
    let payload_end = footer_start;
    if payload_end <= payload_start {
        return Err(TailError::new("BECFSCR1 payload 长度为 0 或非法"));
    }
    let payload = &dll[payload_start..payload_end];
    if crc32(payload) != stored_crc {
        return Err(TailError::new(
            "BECFSCR1 CRC32 校验失败（尾块损坏或被截断）",
        ));
    }
    Ok(Some(payload.to_vec()))
}

/// 剥离尾块，返回去掉尾部 overlay 的 DLL 字节。
///
/// 无尾块时原样返回（幂等）；尾块损坏时返回错误，不做截断。
pub fn strip_tail(dll: &[u8]) -> Result<Vec<u8>, TailError> {
    match read_tail(dll)? {
        None => Ok(dll.to_vec()),
        Some(payload) => {
            let payload_len = payload.len();
            let cut = dll.len() - FOOTER_LEN - payload_len;
            Ok(dll[..cut].to_vec())
        }
    }
}

/// 在（已剥离旧块的）DLL 后追加新尾块。
pub fn append_tail(dll: &[u8], package: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dll.len() + package.len() + FOOTER_LEN);
    out.extend_from_slice(dll);
    out.extend_from_slice(package);
    out.extend_from_slice(&(package.len() as u64).to_le_bytes());
    out.extend_from_slice(&crc32(package).to_le_bytes());
    out.extend_from_slice(TAIL_MAGIC);
    out
}

/// 读取文件并返回 `(剥离后的 DLL 字节, 旧尾块是否存在)`。
pub fn read_dll_stripped(path: &Path) -> Result<(Vec<u8>, bool), TailError> {
    let data = fs::read(path)
        .map_err(|e| TailError::new(format!("读取 DLL {} 失败：{e}", path.display())))?;
    let had = read_tail(&data)?.is_some();
    let stripped = strip_tail(&data)?;
    Ok((stripped, had))
}

/// 原子写文件：同目录临时文件 → flush → sync → rename 覆盖目标。
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), TailError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| TailError::new(format!("创建目录 {} 失败：{e}", parent.display())))?;

    let tmp_name = format!(
        ".{}.becf-tmp-{}-{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("dll"),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let tmp_path: PathBuf = parent.join(tmp_name);

    let write_result = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(TailError::new(format!(
            "写临时文件 {} 失败：{e}",
            tmp_path.display()
        )));
    }

    // Windows 上 std::fs::rename 使用 MoveFileExW + MOVEFILE_REPLACE_EXISTING，
    // 可覆盖已存在文件；目标 DLL 被占用时会失败（打包期不应发生）。
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(TailError::new(format!(
            "原子替换 {} 失败（DLL 可能正在运行/被占用）：{e}",
            path.display()
        )));
    }
    Ok(())
}

/// 幂等嵌入：读 DLL → 剥旧块 → 追加新包 → 原子写回。
///
/// 返回 `(写入后文件总字节, 旧块是否被替换)`。
pub fn embed_package_file(
    dll_path: &Path,
    package: &[u8],
) -> Result<(u64, bool), TailError> {
    let (stripped, had_old) = read_dll_stripped(dll_path)?;
    let merged = append_tail(&stripped, package);
    let total = merged.len() as u64;
    atomic_write(dll_path, &merged)?;
    Ok((total, had_old))
}

/// 剥离文件尾块并原子写回；无块时不写盘（返回 false）。
pub fn strip_package_file(dll_path: &Path) -> Result<bool, TailError> {
    let data = fs::read(dll_path)
        .map_err(|e| TailError::new(format!("读取 DLL {} 失败：{e}", dll_path.display())))?;
    let Some(_) = read_tail(&data)? else {
        return Ok(false);
    };
    let stripped = strip_tail(&data)?;
    atomic_write(dll_path, &stripped)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_read_strip_roundtrip() {
        let dll = b"MZ\x90\x00fake-pe-body".repeat(10);
        let pkg = b"BECFPKG1-payload".repeat(5);
        let appended = append_tail(&dll, &pkg);
        assert_eq!(appended.len(), dll.len() + pkg.len() + FOOTER_LEN);

        let got = read_tail(&appended).unwrap().expect("应有尾块");
        assert_eq!(got, pkg);

        let stripped = strip_tail(&appended).unwrap();
        assert_eq!(stripped, dll);
        // 剥离后再读为 None。
        assert!(read_tail(&stripped).unwrap().is_none());
    }

    #[test]
    fn idempotent_reappend() {
        let dll = b"original";
        let p1 = b"package-one";
        let p2 = b"package-two-longer";
        let once = append_tail(dll, p1);
        let twice = append_tail(&strip_tail(&once).unwrap(), p2);
        assert_eq!(read_tail(&twice).unwrap().unwrap(), p2);
        // 旧包字节不应残留。
        assert!(!twice.windows(p1.len()).any(|w| w == p1));
    }

    #[test]
    fn corrupt_crc_and_truncation() {
        let dll = b"MZbody";
        let pkg = b"payload";
        let mut bad = append_tail(dll, pkg);
        // 篡改 payload 一个字节 → CRC 失败。
        let payload_pos = dll.len() + 1;
        bad[payload_pos] ^= 0xFF;
        assert!(read_tail(&bad).is_err());

        // 截断整个文件（尾部元数据不全）→ None（不是合法尾块）。
        let truncated = append_tail(dll, pkg);
        let short = &truncated[..truncated.len() - 5];
        assert!(read_tail(short).unwrap().is_none());

        // 魔数在但长度字段越界 → Err。
        let mut bogus = dll.to_vec();
        bogus.extend_from_slice(&0xFFFF_FFFFu64.to_le_bytes());
        bogus.extend_from_slice(&0u32.to_le_bytes());
        bogus.extend_from_slice(TAIL_MAGIC);
        assert!(read_tail(&bogus).is_err());
    }

    #[test]
    fn atomic_file_embed_and_strip() {
        let dir = std::env::temp_dir().join(format!("becf_tail_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dll = dir.join("mainstream.dll");
        std::fs::write(&dll, b"MZ-original").unwrap();

        let pkg = b"PKG".repeat(20);
        let (total, replaced) = embed_package_file(&dll, &pkg).unwrap();
        assert!(!replaced);
        assert_eq!(total, std::fs::metadata(&dll).unwrap().len());

        // 第二次：替换旧块。
        let pkg2 = b"PKG2".repeat(30);
        let (_, replaced) = embed_package_file(&dll, &pkg2).unwrap();
        assert!(replaced);
        let data = std::fs::read(&dll).unwrap();
        assert_eq!(read_tail(&data).unwrap().unwrap(), pkg2);

        // 剥离。
        assert!(strip_package_file(&dll).unwrap());
        let after = std::fs::read(&dll).unwrap();
        assert_eq!(after, b"MZ-original");
        // 再剥一次：无块、不报错。
        assert!(!strip_package_file(&dll).unwrap());

        std::fs::remove_dir_all(&dir).ok();
    }
}
