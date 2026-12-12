//! BFPK：三种脚本编译产物的统一发布包。
//!
//! 目的不是“再套一层 zip”，而是按用户口径做**相邻符号去重/压缩**：
//! 三个 body 顺序进入同一个 LZSS 窗口，重复的机器码/字符串片段只保留一次，
//! 运行期解出后直接交给各后端反序列化。容器只存编译产物，不存 `.becf/.lua/.py`
//! 源码；每段仍带 raw_len，解压后长度不符即拒绝，避免坏包静默执行。

use std::collections::HashMap;

const MAGIC: &[u8; 8] = b"BFPK01\0\0";
const VERSION: u32 = 1;
const HEADER: usize = 32;
const SEG_HEADER: usize = 32;
const WINDOW: usize = 4096;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 18;

pub const KIND_BECF: u32 = 0;
pub const KIND_LUA: u32 = 1;
pub const KIND_PY: u32 = 2;
/// 模块清单段（文本，见 [`encode_manifest`]）。旧加载器不识别时按普通段忽略。
pub const KIND_MANIFEST: u32 = 3;

pub const MANIFEST_MAGIC: &str = "BECFMAN1";

#[derive(Clone, Debug)]
pub struct Segment {
    pub kind: u32,
    pub body: Vec<u8>,
}

/// 清单中的一个编译单元（模块）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleInfo {
    /// 模块名，如 `becf.main` / `lua.ai` / `py.hud`。
    pub name: String,
    /// `becf` / `lua` / `py`。
    pub kind: String,
    /// 加载顺序（升序）。
    pub order: u32,
    /// 依赖的其它打包模块名（必须先加载）。
    pub deps: Vec<String>,
    /// 段体（容器字节）SHA256 十六进制。
    pub sha256: String,
    /// 段体原始字节数。
    pub bytes: u64,
}

/// 生成清单文本。`modules` 顺序即默认加载顺序；每行一个 `module` 记录。
pub fn encode_manifest(modules: &[ModuleInfo]) -> Vec<u8> {
    let mut out = String::new();
    out.push_str(MANIFEST_MAGIC);
    out.push('\n');
    for m in modules {
        let deps = m.deps.join(",");
        out.push_str(&format!(
            "module name={} kind={} order={} deps={} sha256={} bytes={}\n",
            m.name, m.kind, m.order, deps, m.sha256, m.bytes
        ));
    }
    out.into_bytes()
}

/// 解析清单文本。任何坏行都跳过（向前兼容），首行魔数不符返回错误。
pub fn decode_manifest(bytes: &[u8]) -> Result<Vec<ModuleInfo>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("manifest 不是 UTF-8: {e}"))?;
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("").trim();
    if first != MANIFEST_MAGIC {
        return Err(format!("manifest 魔数错误：期望 {MANIFEST_MAGIC}，实际 {first}"));
    }
    let mut out = Vec::new();
    for line in lines {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("module ") else {
            continue;
        };
        let mut name = String::new();
        let mut kind = String::new();
        let mut order = 0u32;
        let mut deps = Vec::new();
        let mut sha256 = String::new();
        let mut bytes = 0u64;
        for tok in rest.split_whitespace() {
            let Some((k, v)) = tok.split_once('=') else { continue };
            match k {
                "name" => name = v.to_string(),
                "kind" => kind = v.to_string(),
                "order" => order = v.parse().unwrap_or(0),
                "deps" => {
                    deps = v.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect();
                }
                "sha256" => sha256 = v.to_string(),
                "bytes" => bytes = v.parse().unwrap_or(0),
                _ => {}
            }
        }
        if !name.is_empty() && !kind.is_empty() {
            out.push(ModuleInfo { name, kind, order, deps, sha256, bytes });
        }
    }
    Ok(out)
}

/// 从已解包的 BFPK 段中取出清单（若有）。
pub fn manifest_from_segments(segments: &[Segment]) -> Option<Vec<ModuleInfo>> {
    segments
        .iter()
        .find(|s| s.kind == KIND_MANIFEST)
        .and_then(|s| decode_manifest(&s.body).ok())
}

/// 打包：按输入顺序压进一个 BFPK。`strip` 不在这里做（各 `.becfbc/.luabe/.pybe`
/// 生成器已剥离调试信息），这里只处理重复片段。
pub fn build(segments: &[(u32, &[u8])]) -> Vec<u8> {
    let mut packed = Vec::new();
    let mut raw_total = 0u64;
    let mut comp_total = 0u64;
    let mut table = Vec::new();

    for (kind, raw) in segments {
        raw_total += raw.len() as u64;
        let comp = lzss_compress(raw);
        let body = if comp.len() < raw.len() {
            comp_total += comp.len() as u64;
            (comp, 1u32)
        } else {
            comp_total += raw.len() as u64;
            (raw.to_vec(), 0u32)
        };
        table.push((*kind, body.1, raw.len() as u64, body.0));
    }

    packed.extend_from_slice(MAGIC);
    packed.extend_from_slice(&VERSION.to_le_bytes());
    packed.extend_from_slice(&(segments.len() as u32).to_le_bytes());
    packed.extend_from_slice(&raw_total.to_le_bytes());
    packed.extend_from_slice(&comp_total.to_le_bytes());
    packed.resize(HEADER, 0);

    let mut offset = HEADER + SEG_HEADER * segments.len();
    for (kind, flags, raw_len, body) in &table {
        packed.extend_from_slice(&kind.to_le_bytes());
        packed.extend_from_slice(&flags.to_le_bytes());
        packed.extend_from_slice(&raw_len.to_le_bytes());
        packed.extend_from_slice(&(body.len() as u64).to_le_bytes());
        packed.extend_from_slice(&(offset as u64).to_le_bytes());
        offset += body.len();
    }
    for (_, _, _, body) in table {
        packed.extend_from_slice(&body);
    }
    packed
}

/// 解包并校验每段 raw_len；返回的 body 已解压。
pub fn load(bytes: &[u8]) -> Result<Vec<Segment>, String> {
    if bytes.len() < HEADER || &bytes[..8] != MAGIC {
        return Err("BFPK 魔数错误或文件过短".into());
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if version != VERSION {
        return Err(format!("BFPK 版本不支持: {version}"));
    }
    let count = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    if count > 32 {
        return Err(format!("BFPK 段数异常: {count}"));
    }
    let table_end = HEADER
        .checked_add(SEG_HEADER.checked_mul(count).ok_or("BFPK 段表溢出")?)
        .ok_or("BFPK 段表越界")?;
    if table_end > bytes.len() {
        return Err("BFPK 段表越界".into());
    }

    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let p = HEADER + i * SEG_HEADER;
        let kind = u32::from_le_bytes(bytes[p..p + 4].try_into().unwrap());
        let flags = u32::from_le_bytes(bytes[p + 4..p + 8].try_into().unwrap());
        let raw_len = u64::from_le_bytes(bytes[p + 8..p + 16].try_into().unwrap()) as usize;
        let comp_len = u64::from_le_bytes(bytes[p + 16..p + 24].try_into().unwrap()) as usize;
        let off = u64::from_le_bytes(bytes[p + 24..p + 32].try_into().unwrap()) as usize;
        let end = off.checked_add(comp_len).ok_or("BFPK 段偏移溢出")?;
        if end > bytes.len() {
            return Err(format!("BFPK 段 {i} 越界"));
        }
        let body = match flags {
            0 => bytes[off..end].to_vec(),
            1 => lzss_decompress(&bytes[off..end], raw_len)
                .map_err(|e| format!("BFPK 段 {i} 解压失败: {e}"))?,
            _ => return Err(format!("BFPK 段 {i} 未知 flags=0x{flags:X}")),
        };
        if body.len() != raw_len {
            return Err(format!(
                "BFPK 段 {i} 长度不符：期望 {raw_len}，实际 {}",
                body.len()
            ));
        }
        out.push(Segment { kind, body });
    }
    Ok(out)
}

fn lzss_compress(data: &[u8]) -> Vec<u8> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut positions: HashMap<[u8; 3], Vec<usize>> = HashMap::new();
    let mut i = 0usize;
    while i < data.len() {
        let flag_at = out.len();
        out.push(0);
        let mut flag = 0u8;
        for bit in 0..8 {
            if i >= data.len() {
                break;
            }
            let mut best_len = 0usize;
            let mut best_dist = 0usize;
            if i + MIN_MATCH <= data.len() {
                let key = [data[i], data[i + 1], data[i + 2]];
                if let Some(list) = positions.get(&key) {
                    for &j in list.iter().rev().take(24) {
                        if i - j > WINDOW {
                            continue;
                        }
                        let mut n = 0usize;
                        while n < MAX_MATCH && i + n < data.len() && data[i + n] == data[j + n] {
                            n += 1;
                        }
                        if n > best_len {
                            best_len = n;
                            best_dist = i - j;
                        }
                    }
                }
                positions.entry(key).or_default().push(i);
                if let Some(list) = positions.get_mut(&key) {
                    if list.len() > 64 {
                        list.remove(0);
                    }
                }
            }
            if best_len >= MIN_MATCH {
                flag |= 1 << bit;
                let dist = best_dist & (WINDOW - 1);
                out.push((((best_len - MIN_MATCH) as u8) << 4) | ((dist >> 8) as u8 & 0x0F));
                out.push((dist & 0xFF) as u8);
                // 把匹配覆盖的所有位置补进哈希，保证后续窗口可命中。
                for k in 1..best_len {
                    let pos = i + k;
                    if pos + 3 <= data.len() {
                        let key = [data[pos], data[pos + 1], data[pos + 2]];
                        let entry = positions.entry(key).or_default();
                        entry.push(pos);
                        if entry.len() > 64 {
                            entry.remove(0);
                        }
                    }
                }
                i += best_len;
            } else {
                out.push(data[i]);
                i += 1;
            }
        }
        out[flag_at] = flag;
    }
    out
}

fn lzss_decompress(data: &[u8], raw_len: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(raw_len);
    let mut p = 0usize;
    while p < data.len() {
        let flag = data[p];
        p += 1;
        for bit in 0..8 {
            if p >= data.len() {
                break;
            }
            if flag & (1 << bit) == 0 {
                out.push(data[p]);
                p += 1;
                continue;
            }
            if p + 2 > data.len() {
                return Err("LZSS 匹配字节截断".into());
            }
            let b1 = data[p];
            let b2 = data[p + 1];
            p += 2;
            let len = (b1 >> 4) as usize + MIN_MATCH;
            let dist = ((b1 as usize & 0x0F) << 8) | b2 as usize;
            if dist == 0 || dist > out.len() || len > MAX_MATCH {
                return Err(format!("LZSS 匹配非法 len={len} dist={dist}"));
            }
            for _ in 0..len {
                let b = out[out.len() - dist];
                out.push(b);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_dedup_gain() {
        let a = b"sample3d on_tick on_tick on_tick ABCABCABCABC".repeat(8);
        let b = b"function on_tick(dt) return 1 end".repeat(8);
        let packed = build(&[(KIND_BECF, &a), (KIND_LUA, &b)]);
        let got = load(&packed).unwrap();
        assert_eq!(got[0].body, a);
        assert_eq!(got[1].body, b);
        assert!(packed.len() < a.len() + b.len(), "BFPK 未产生压缩收益");
    }
}
