//! `.luabe` / `.pybe` 发布容器（零第三方依赖）。
//!
//! 布局见 `docs/port/00-资产与产物架构.md` 第 12 / 12.1 节：
//!
//! ```text
//! LUABE: magic(8) "LUABE01" | version u32 | flags u32 | sha256[32] | body_len u64 | body | crc32(body)
//! PYBE:  magic(8) "PYBE01" | version u32 | abi[16] | sha256[32] | body_len u64 | body | crc32(body)
//! ```
//!
//! 所有解析都做边界检查，错误是人话且不 panic。
//!
//! 成熟度：容器编解码 / CRC / SHA / ABI 校验为 **Stable**；
//! body 目前在纯 Rust 回退路径里存放"子集源码载荷"并置 `flags bit1`，
//! 真正的 Lua string.dump / CPython marshal 字节码需接入对应运行时后替换。

use std::fmt;

// 文档写 magic(8B)：7 字符标识 + 1 个 NUL 填充。
pub const LUABE_MAGIC: &[u8; 8] = b"LUABE01\x00";
pub const PYBE_MAGIC: &[u8; 8] = b"PYBE01\x00\x00";
pub const CONTAINER_VERSION: u32 = 1;

/// LUABE flags。
pub mod luabe_flags {
    /// bit0：已剥离调试信息。
    pub const STRIPPED: u32 = 1 << 0;
    /// bit1：纯 Rust 子集回退字节码（非标准 Lua 5.4 字节码）。
    pub const SUBSET: u32 = 1 << 1;
}

/// 解析错误（带文件名与字节偏移，Display 即人话）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerError {
    pub file: String,
    pub message: String,
}

impl ContainerError {
    pub fn new(file: impl Into<String>, message: impl Into<String>) -> Self {
        ContainerError {
            file: file.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ContainerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.file, self.message)
    }
}

impl std::error::Error for ContainerError {}

/// 解码后的容器。
#[derive(Clone, Debug)]
pub struct Chunk {
    pub version: u32,
    pub flags: u32,
    pub abi: Option<[u8; 16]>,
    pub source_sha256: [u8; 32],
    pub body: Vec<u8>,
}

impl Chunk {
    /// 校验原始源码 SHA（dev 热重载时用）。
    pub fn verify_source(&self, source: &[u8]) -> Result<(), ContainerError> {
        let actual = sha256(source);
        if actual != self.source_sha256 {
            return Err(ContainerError::new(
                "<source>",
                "校验失败（源 SHA 不匹配）",
            ));
        }
        Ok(())
    }

    pub fn is_stripped(&self) -> bool {
        self.flags & luabe_flags::STRIPPED != 0
    }

    pub fn is_subset(&self) -> bool {
        self.flags & luabe_flags::SUBSET != 0
    }

    pub fn abi_str(&self) -> Option<String> {
        self.abi.map(|a| {
            let end = a.iter().position(|&b| b == 0).unwrap_or(a.len());
            String::from_utf8_lossy(&a[..end]).into_owned()
        })
    }
}

fn read_u32(buf: &[u8], at: &mut usize, file: &str, what: &str) -> Result<u32, ContainerError> {
    if *at + 4 > buf.len() {
        return Err(ContainerError::new(
            file,
            format!("字节码损坏：{what} 处第 {} 字节越界", *at),
        ));
    }
    let v = u32::from_le_bytes(buf[*at..*at + 4].try_into().unwrap());
    *at += 4;
    Ok(v)
}

fn read_u64(buf: &[u8], at: &mut usize, file: &str, what: &str) -> Result<u64, ContainerError> {
    if *at + 8 > buf.len() {
        return Err(ContainerError::new(
            file,
            format!("字节码损坏：{what} 处第 {} 字节越界", *at),
        ));
    }
    let v = u64::from_le_bytes(buf[*at..*at + 8].try_into().unwrap());
    *at += 8;
    Ok(v)
}

fn read_bytes<'a>(
    buf: &'a [u8],
    at: &mut usize,
    len: usize,
    file: &str,
    what: &str,
) -> Result<&'a [u8], ContainerError> {
    if *at + len > buf.len() {
        return Err(ContainerError::new(
            file,
            format!("字节码损坏：{what} 处第 {} 字节越界", *at),
        ));
    }
    let s = &buf[*at..*at + len];
    *at += len;
    Ok(s)
}

/// 解析 LUABE。`expected_version` 通常为 1。
pub fn load_luabe(bytes: &[u8], file: &str) -> Result<Chunk, ContainerError> {
    load_inner(bytes, file, LUABE_MAGIC, "LUABE", None)
}

/// 解析 PYBE，并校验 ABI 标签（如 `cp310-x64`）。
pub fn load_pybe(
    bytes: &[u8],
    file: &str,
    expected_abi: &str,
) -> Result<Chunk, ContainerError> {
    let chunk = load_inner(bytes, file, PYBE_MAGIC, "PYBE", Some(expected_abi))?;
    if let Some(abi) = &chunk.abi {
        let actual = String::from_utf8_lossy(
            &abi[..abi.iter().position(|&b| b == 0).unwrap_or(16)],
        )
        .into_owned();
        if actual != expected_abi {
            return Err(ContainerError::new(
                file,
                format!(
                    "PYBE ABI 不符：期望 {expected_abi} 实际 {actual}（请用匹配的 CPython 重新打包）"
                ),
            ));
        }
    }
    Ok(chunk)
}

fn load_inner(
    bytes: &[u8],
    file: &str,
    magic: &[u8; 8],
    kind: &str,
    expected_abi: Option<&str>,
) -> Result<Chunk, ContainerError> {
    if bytes.len() < 8 || &bytes[..8] != magic {
        return Err(ContainerError::new(
            file,
            format!("{kind} 魔数错误（不是合法的发布容器）"),
        ));
    }
    let mut at = 8;
    let version = read_u32(bytes, &mut at, file, "版本")?;
    if version != CONTAINER_VERSION {
        return Err(ContainerError::new(
            file,
            format!("{kind} 版本不符：期望 {CONTAINER_VERSION} 实际 {version}"),
        ));
    }

    let (flags, abi) = if kind == "LUABE" {
        let flags = read_u32(bytes, &mut at, file, "flags")?;
        (flags, None)
    } else {
        // PYBE：u32 flags 不存在，紧跟 16B ABI。
        let mut abi = [0u8; 16];
        let raw = read_bytes(bytes, &mut at, 16, file, "ABI")?;
        abi.copy_from_slice(raw);
        (0u32, Some(abi))
    };

    let sha_raw = read_bytes(bytes, &mut at, 32, file, "source_sha256")?;
    let mut source_sha256 = [0u8; 32];
    source_sha256.copy_from_slice(sha_raw);

    let body_len = read_u64(bytes, &mut at, file, "body_len")? as usize;
    let body = read_bytes(bytes, &mut at, body_len, file, "body")?.to_vec();

    // 末尾 crc32(body)
    let crc_at = at;
    let stored_crc = read_u32(bytes, &mut at, file, "crc32")?;
    if at != bytes.len() {
        return Err(ContainerError::new(
            file,
            format!("字节码损坏：尾部多余 {} 字节", bytes.len() - at),
        ));
    }
    let actual_crc = crc32(&body);
    if actual_crc != stored_crc {
        return Err(ContainerError::new(
            file,
            format!("校验失败（crc 损坏，body 第 {crc_at} 字节附近）"),
        ));
    }

    if let Some(expected) = expected_abi {
        if let Some(a) = &abi {
            let actual = String::from_utf8_lossy(
                &a[..a.iter().position(|&b| b == 0).unwrap_or(16)],
            );
            if actual != expected {
                // 提前返回 ABI 错误（load_pybe 也会再判一次，这里保留统一入口）。
                return Err(ContainerError::new(
                    file,
                    format!("PYBE ABI 不符：期望 {expected} 实际 {actual}"),
                ));
            }
        }
    }

    Ok(Chunk {
        version,
        flags,
        abi,
        source_sha256,
        body,
    })
}

/// 构建 LUABE。`body` 为已编译字节码（回退方案可传子集源码载荷并置 SUBSET）。
pub fn build_luabe(source: &[u8], body: &[u8], flags: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + 4 + 4 + 32 + 8 + body.len() + 4);
    out.extend_from_slice(LUABE_MAGIC);
    out.extend_from_slice(&CONTAINER_VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&sha256(source));
    out.extend_from_slice(&(body.len() as u64).to_le_bytes());
    out.extend_from_slice(body);
    out.extend_from_slice(&crc32(body).to_le_bytes());
    out
}

/// 构建 PYBE。`abi` 最长 15 字节（第 16 字节为 0 终止）。
pub fn build_pybe(source: &[u8], body: &[u8], abi: &str) -> Vec<u8> {
    let mut abi_buf = [0u8; 16];
    let bytes = abi.as_bytes();
    let n = bytes.len().min(15);
    abi_buf[..n].copy_from_slice(&bytes[..n]);

    let mut out = Vec::with_capacity(8 + 4 + 16 + 32 + 8 + body.len() + 4);
    out.extend_from_slice(PYBE_MAGIC);
    out.extend_from_slice(&CONTAINER_VERSION.to_le_bytes());
    out.extend_from_slice(&abi_buf);
    out.extend_from_slice(&sha256(source));
    out.extend_from_slice(&(body.len() as u64).to_le_bytes());
    out.extend_from_slice(body);
    out.extend_from_slice(&crc32(body).to_le_bytes());
    out
}

// ───────────────────────── CRC32（IEEE 802.3） ─────────────────────────

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// SHA-256 的小写十六进制（供 BFPK manifest 完整性校验）。
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = sha256(data);
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

// ───────────────────────── SHA-256（FIPS 180-4） ─────────────────────────

pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    // 填充
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector() {
        // 空串
        assert_eq!(
            sha256(b""),
            [
                0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99,
                0x6f, 0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95,
                0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55
            ]
        );
        // "abc"
        assert_eq!(
            sha256(b"abc"),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d,
                0xae, 0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10,
                0xff, 0x61, 0xf2, 0x00, 0x15, 0xad
            ]
        );
    }

    #[test]
    fn crc32_known() {
        assert_eq!(crc32(b"123456789"), 0xCBF43926);
    }

    #[test]
    fn luabe_roundtrip_and_tamper() {
        let src = b"local x = 1\n";
        let body = b"subset-payload";
        let bytes = build_luabe(src, body, luabe_flags::SUBSET);
        let chunk = load_luabe(&bytes, "test.luabe").unwrap();
        assert_eq!(chunk.body, body);
        assert!(chunk.is_subset());
        chunk.verify_source(src).unwrap();

        // 篡改 body 1 字节 → crc 失败
        let mut bad = bytes.clone();
        let last = bad.len() - 5; // body 内
        bad[last] ^= 0xFF;
        let err = load_luabe(&bad, "test.luabe").unwrap_err();
        assert!(err.to_string().contains("crc"), "实际: {err}");
    }

    #[test]
    fn pybe_abi_mismatch() {
        let bytes = build_pybe(b"print(1)", b"code", "cp310-x64");
        let ok = load_pybe(&bytes, "a.pybe", "cp310-x64");
        assert!(ok.is_ok());
        let err = load_pybe(&bytes, "a.pybe", "cp312-x64").unwrap_err();
        assert!(err.to_string().contains("ABI 不符"));
        assert!(err.to_string().contains("cp310-x64"));
    }

    #[test]
    fn bad_magic_and_version() {
        let err = load_luabe(b"XXXXXXXX", "x").unwrap_err();
        assert!(err.to_string().contains("魔数"));
        let mut v = build_luabe(b"a", b"b", 0);
        v[8..12].copy_from_slice(&99u32.to_le_bytes());
        let err = load_luabe(&v, "x").unwrap_err();
        assert!(err.to_string().contains("版本不符"));
    }
}
