//! `.bf` 私有资产容器 v1（BECF 自有格式，禁止 zip/pk 结构）。
//!
//! # 磁盘布局（小端）
//!
//! ```text
//! 偏移 0   magic      8B   "BECFBF01"
//!          version    u32  1
//!          flags      u32  bit0=加密（占位，当前不支持置位）, bit1=混淆（保留）
//!          seg_count  u32
//!          table_off  u64  段表起始（固定 32）
//!          reserved   u32  0
//! ---------------- 段表（每项 32B，共 seg_count 项） ----------------
//!   kind      u32   0=Model 1=Texture 2=Audio 3=Anim 4=Text 5=Meta
//!   name_off  u32   相对名称表起始
//!   name_len  u32
//!   off       u64   相对文件头，16 字节对齐
//!   len       u64
//!   crc32     u32   数据区 CRC32-IEEE
//! ---------------- 名称表（UTF-8 名称顺序拼接，无分隔符） ----------------
//! ---------------- 数据区（每段 off 16B 对齐，段间零填充） ----------------
//! ```
//!
//! 名称表紧跟段表，其偏移 = `table_off + seg_count * 32`。
//!
//! # 加密现状（重要）
//!
//! `flags` bit0 是**开关占位**：v1 只支持明文（`flags=0`）。
//! - 写入侧若请求置位 bit0，`BfWriter::finish` 返回 [`AssetError::Unsupported`]；
//! - 读取侧遇到 bit0 置位同样返回 Unsupported（不会把密文当明文解析）。
//! 后续实现分段流加密（延续 boxhay/boxvtr 思路）时，只需在数据区读写两处加变换，
//! 段表与名称表保持明文可枚举。

use crate::{AssetError, Result};
use std::collections::HashMap;
use std::path::Path;

pub const MAGIC: &[u8; 8] = b"BECFBF01";
pub const VERSION: u32 = 1;
pub const HEADER_SIZE: usize = 32;
pub const ENTRY_SIZE: usize = 32;
pub const NAME_TABLE_OFFSET: u64 = HEADER_SIZE as u64;
pub const DATA_ALIGN: u64 = 16;

/// flags bit0：数据区加密（v1 占位，未实现）。
pub const FLAG_ENCRYPTED: u32 = 0x1;
/// flags bit1：混淆（保留，未实现）。
pub const FLAG_OBFUSCATED: u32 = 0x2;

/// 段类型。数值与 `docs/port/00-资产与产物架构.md` 第 2 节一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum SegKind {
    Model = 0,
    Texture = 1,
    Audio = 2,
    Anim = 3,
    Text = 4,
    Meta = 5,
    /// 未知 kind（读取时保留原始数值，不报错）。
    Unknown = 0xFFFF_FFFF,
}

impl SegKind {
    pub fn from_u32(v: u32) -> Self {
        match v {
            0 => SegKind::Model,
            1 => SegKind::Texture,
            2 => SegKind::Audio,
            3 => SegKind::Anim,
            4 => SegKind::Text,
            5 => SegKind::Meta,
            _ => SegKind::Unknown,
        }
    }

    pub fn to_u32(self) -> u32 {
        match self {
            SegKind::Model => 0,
            SegKind::Texture => 1,
            SegKind::Audio => 2,
            SegKind::Anim => 3,
            SegKind::Text => 4,
            SegKind::Meta => 5,
            SegKind::Unknown => 0xFFFF_FFFF,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SegKind::Model => "Model",
            SegKind::Texture => "Texture",
            SegKind::Audio => "Audio",
            SegKind::Anim => "Anim",
            SegKind::Text => "Text",
            SegKind::Meta => "Meta",
            SegKind::Unknown => "Unknown",
        }
    }
}

/// 段表项（元数据，不含数据）。
#[derive(Clone, Debug)]
pub struct SegmentMeta {
    pub kind: SegKind,
    pub kind_raw: u32,
    pub name: String,
    pub name_off: u32,
    pub offset: u64,
    pub len: u64,
    pub crc32: u32,
}

impl SegmentMeta {
    /// 段数据在文件中的字节范围。
    pub fn range(&self) -> std::ops::Range<usize> {
        let start = self.offset as usize;
        start..start + self.len as usize
    }
}

/// 已打开的 `.bf` 卷。数据整体读入内存（单卷目标 ≤30MB，可接受）。
#[derive(Debug)]
pub struct BfVolume {
    pub path: String,
    pub version: u32,
    pub flags: u32,
    pub table_off: u64,
    pub segments: Vec<SegmentMeta>,
    data: Vec<u8>,
    /// 名称 → 段索引，便于按名查找。
    by_name: HashMap<String, usize>,
}

impl BfVolume {
    /// 从文件路径打开并解析段表（不校验数据 CRC，CRC 在取段时校验）。
    pub fn open(path: &str) -> Result<Self> {
        let data = std::fs::read(path).map_err(|e| AssetError::Io(format!("{path}: {e}")))?;
        Self::open_from_bytes(path, data)
    }

    /// 从内存字节解析（测试 / 内存加载用）。
    pub fn open_from_bytes(path: impl Into<String>, data: Vec<u8>) -> Result<Self> {
        let path = path.into();
        if data.len() < HEADER_SIZE {
            return Err(AssetError::Format(format!(
                "{path}: 文件过短（{}B < {HEADER_SIZE}B 头）",
                data.len()
            )));
        }
        if &data[0..8] != MAGIC {
            return Err(AssetError::Format(format!("{path}: 魔数不是 BECFBF01")));
        }
        let version = read_u32(&data, 8)?;
        if version != VERSION {
            return Err(AssetError::Format(format!(
                "{path}: 不支持的 .bf 版本 {version}（本实现仅支持 {VERSION}）"
            )));
        }
        let flags = read_u32(&data, 12)?;
        if flags & FLAG_ENCRYPTED != 0 {
            return Err(AssetError::Unsupported(format!(
                "{path}: flags bit0=加密，v1 尚未实现解密（请用明文卷）"
            )));
        }
        let seg_count = read_u32(&data, 16)? as usize;
        let table_off = read_u64(&data, 20)?;
        let _reserved = read_u32(&data, 28)?;

        let table_end = table_off
            .checked_add(seg_count as u64 * ENTRY_SIZE as u64)
            .ok_or_else(|| AssetError::Format("段表偏移溢出".into()))?;
        if table_end as usize > data.len() {
            return Err(AssetError::Format(format!(
                "{path}: 段表越界（table_off={table_off}, count={seg_count}）"
            )));
        }
        let name_table_off = table_end;

        let mut segments = Vec::with_capacity(seg_count);
        let mut by_name = HashMap::with_capacity(seg_count);
        for i in 0..seg_count {
            let e = table_off as usize + i * ENTRY_SIZE;
            let kind_raw = read_u32(&data, e)?;
            let name_off = read_u32(&data, e + 4)?;
            let name_len = read_u32(&data, e + 8)? as usize;
            let offset = read_u64(&data, e + 12)?;
            let len = read_u64(&data, e + 20)?;
            let crc32 = read_u32(&data, e + 28)?;

            let name_start = name_table_off as usize + name_off as usize;
            let name_end = name_start.checked_add(name_len).ok_or_else(|| {
                AssetError::Format(format!("段 {i} 名称偏移溢出"))
            })?;
            if name_end > data.len() {
                return Err(AssetError::Format(format!(
                    "{path}: 段 {i} 名称越界（name_off={name_off}, len={name_len}）"
                )));
            }
            let name = String::from_utf8_lossy(&data[name_start..name_end]).into_owned();

            // 数据范围边界检查（不做 CRC，取数据时再校验）。
            let d_start = offset as usize;
            let d_end = d_start.checked_add(len as usize).ok_or_else(|| {
                AssetError::Format(format!("段 {i} 数据偏移溢出"))
            })?;
            if d_end > data.len() {
                return Err(AssetError::Format(format!(
                    "{path}: 段 {i} 数据越界（off={offset}, len={len}, 文件 {}B）",
                    data.len()
                )));
            }

            let idx = segments.len();
            if !name.is_empty() {
                by_name.insert(name.clone(), idx);
            }
            segments.push(SegmentMeta {
                kind: SegKind::from_u32(kind_raw),
                kind_raw,
                name,
                name_off,
                offset,
                len,
                crc32,
            });
        }

        Ok(BfVolume {
            path,
            version,
            flags,
            table_off,
            segments,
            data,
            by_name,
        })
    }

    pub fn seg_count(&self) -> usize {
        self.segments.len()
    }

    pub fn segment(&self, idx: usize) -> Option<&SegmentMeta> {
        self.segments.get(idx)
    }

    pub fn segment_index_by_name(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    pub fn segment_by_name(&self, name: &str) -> Option<&SegmentMeta> {
        self.segment(self.segment_index_by_name(name)?)
    }

    /// 取段数据并校验 CRC32。CRC 不匹配返回 [`AssetError::Format`]。
    pub fn segment_bytes(&self, idx: usize) -> Result<&[u8]> {
        let meta = self
            .segments
            .get(idx)
            .ok_or_else(|| AssetError::Format(format!("段索引 {idx} 越界")))?;
        let range = meta.range();
        let bytes = &self.data[range];
        let actual = crc32fast::hash(bytes);
        if actual != meta.crc32 {
            return Err(AssetError::Format(format!(
                "段 {}（{}）CRC32 不匹配：表内 {:08X}，实际 {:08X}",
                idx, meta.name, meta.crc32, actual
            )));
        }
        Ok(bytes)
    }

    /// 取段数据但跳过 CRC 校验（损坏卷调试用）。
    pub fn segment_bytes_unchecked(&self, idx: usize) -> Result<&[u8]> {
        let meta = self
            .segments
            .get(idx)
            .ok_or_else(|| AssetError::Format(format!("段索引 {idx} 越界")))?;
        Ok(&self.data[meta.range()])
    }

    /// 按名取段数据（含 CRC 校验）。
    pub fn segment_named(&self, name: &str) -> Result<&[u8]> {
        let idx = self
            .segment_index_by_name(name)
            .ok_or_else(|| AssetError::Format(format!("卷内不存在段 {name:?}")))?;
        self.segment_bytes(idx)
    }

    /// Meta 段文本（UTF-8）。
    pub fn meta_text(&self, idx: usize) -> Result<String> {
        let bytes = self.segment_bytes(idx)?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    /// 解析全部 Meta 段中的 `dep=<volume name>` 依赖声明。
    ///
    /// 行格式宽松：`dep=foo`、`dep = foo`、`dep: foo` 均可；
    /// 以 `#` 开头的注释行与空行忽略。
    pub fn dependencies(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (i, seg) in self.segments.iter().enumerate() {
            if seg.kind != SegKind::Meta {
                continue;
            }
            let Ok(text) = self.meta_text(i) else { continue };
            for raw in text.lines() {
                let line = raw.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let value = line
                    .strip_prefix("dep")
                    .map(str::trim_start)
                    .and_then(|s| s.strip_prefix('=').or_else(|| s.strip_prefix(':')))
                    .map(|s| s.trim().trim_matches('"').trim_matches('\''));
                if let Some(v) = value {
                    if !v.is_empty() {
                        out.push(v.to_string());
                    }
                }
            }
        }
        out
    }

    /// 原始整卷字节（调试 / 转发用）。
    pub fn raw(&self) -> &[u8] {
        &self.data
    }
}

/// 写入器：收集段 → 计算布局 → 落盘。
#[derive(Debug)]
pub struct BfWriter {
    flags: u32,
    entries: Vec<WriteEntry>,
}

#[derive(Debug)]
struct WriteEntry {
    kind: SegKind,
    name: String,
    bytes: Vec<u8>,
}

impl BfWriter {
    /// 新建明文写入器（flags=0）。
    pub fn new() -> Self {
        Self::with_flags(0)
    }

    /// 新建写入器。当前仅接受 flags=0；置位加密/混淆会在 `finish` 报错。
    pub fn with_flags(flags: u32) -> Self {
        BfWriter {
            flags,
            entries: Vec::new(),
        }
    }

    pub fn flags(&self) -> u32 {
        self.flags
    }

    /// 追加一个段。同名段允许重复（读取侧按名取第一个），但建议唯一。
    pub fn add_segment(
        &mut self,
        kind: SegKind,
        name: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    ) {
        self.entries.push(WriteEntry {
            kind,
            name: name.into(),
            bytes: bytes.into(),
        });
    }

    /// 追加 Meta 段（文本）。
    pub fn add_meta_text(&mut self, name: impl Into<String>, text: &str) {
        self.add_segment(SegKind::Meta, name, text.as_bytes().to_vec());
    }

    /// 声明依赖卷（写入 Meta 段 `dep=<name>`）。
    ///
    /// 若已存在名为 `meta` 的 Meta 段则追加一行，否则新建。
    pub fn add_dependency(&mut self, volume_name: &str) {
        let line = format!("dep={volume_name}\n");
        if let Some(e) = self
            .entries
            .iter_mut()
            .find(|e| e.kind == SegKind::Meta && e.name == "meta")
        {
            e.bytes.extend_from_slice(line.as_bytes());
        } else {
            self.add_meta_text("meta", &line);
        }
    }

    pub fn segment_count(&self) -> usize {
        self.entries.len()
    }

    /// 序列化为内存字节（不写文件）。
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        if self.flags & (FLAG_ENCRYPTED | FLAG_OBFUSCATED) != 0 {
            return Err(AssetError::Unsupported(
                "flags bit0/bit1（加密/混淆）v1 仅占位，写入器当前只产出明文卷".into(),
            ));
        }
        let n = self.entries.len();
        let table_size = n * ENTRY_SIZE;

        // 名称表
        let mut names = Vec::new();
        let mut name_offsets = Vec::with_capacity(n);
        for e in &self.entries {
            name_offsets.push(names.len() as u32);
            names.extend_from_slice(e.name.as_bytes());
        }

        // 数据区起始（16B 对齐）
        let mut cursor = align_up(
            HEADER_SIZE as u64 + table_size as u64 + names.len() as u64,
            DATA_ALIGN,
        );

        let mut out = Vec::new();
        out.resize(HEADER_SIZE, 0u8);
        // 段表占位
        out.resize(HEADER_SIZE + table_size, 0u8);
        // 名称表
        out.extend_from_slice(&names);
        // 对齐填充
        let data_start = cursor as usize;
        if out.len() < data_start {
            out.resize(data_start, 0);
        }

        // 先写数据，记录每项 (off,len,crc)
        let mut layouts = Vec::with_capacity(n);
        for e in &self.entries {
            let off = cursor;
            let len = e.bytes.len() as u64;
            let crc = crc32fast::hash(&e.bytes);
            out.extend_from_slice(&e.bytes);
            cursor = align_up(cursor + len, DATA_ALIGN);
            let target = cursor as usize;
            if out.len() < target {
                out.resize(target, 0);
            }
            layouts.push((off, len, crc));
        }

        // 回头写段表
        for (i, e) in self.entries.iter().enumerate() {
            let (off, len, crc) = layouts[i];
            let base = HEADER_SIZE + i * ENTRY_SIZE;
            write_u32(&mut out, base, e.kind.to_u32());
            write_u32(&mut out, base + 4, name_offsets[i]);
            write_u32(&mut out, base + 8, e.name.len() as u32);
            write_u64(&mut out, base + 12, off);
            write_u64(&mut out, base + 20, len);
            write_u32(&mut out, base + 28, crc);
        }

        // 头
        out[0..8].copy_from_slice(MAGIC);
        write_u32(&mut out, 8, VERSION);
        write_u32(&mut out, 12, self.flags);
        write_u32(&mut out, 16, n as u32);
        write_u64(&mut out, 20, NAME_TABLE_OFFSET);
        write_u32(&mut out, 28, 0);

        Ok(out)
    }

    /// 写入文件（自动建父目录）。
    pub fn finish<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        let bytes = self.to_bytes()?;
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    AssetError::Io(format!("创建目录 {} 失败: {e}", parent.display()))
                })?;
            }
        }
        std::fs::write(path, bytes)
            .map_err(|e| AssetError::Io(format!("写 {} 失败: {e}", path.display())))
    }
}

impl Default for BfWriter {
    fn default() -> Self {
        Self::new()
    }
}

fn align_up(v: u64, a: u64) -> u64 {
    (v + a - 1) & !(a - 1)
}

fn read_u32(buf: &[u8], at: usize) -> Result<u32> {
    buf.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| AssetError::Format(format!("读取 u32@{at} 越界")))
}

fn read_u64(buf: &[u8], at: usize) -> Result<u64> {
    buf.get(at..at + 8)
        .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
        .ok_or_else(|| AssetError::Format(format!("读取 u64@{at} 越界")))
}

fn write_u32(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn write_u64(buf: &mut [u8], at: usize, v: u64) {
    buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_segments_and_crc() {
        let mut w = BfWriter::new();
        w.add_segment(SegKind::Model, "model/room", vec![1u8, 2, 3, 4]);
        w.add_segment(SegKind::Texture, "tex/wall", vec![9u8; 100]);
        w.add_dependency("engine_common");
        let bytes = w.to_bytes().unwrap();

        let vol = BfVolume::open_from_bytes("mem.bf", bytes).unwrap();
        assert_eq!(vol.version, VERSION);
        assert_eq!(vol.flags, 0);
        assert_eq!(vol.seg_count(), 3);
        assert_eq!(vol.segments[0].kind, SegKind::Model);
        assert_eq!(vol.segments[0].name, "model/room");
        assert_eq!(vol.segments[1].kind, SegKind::Texture);
        assert_eq!(vol.segments[2].kind, SegKind::Meta);

        assert_eq!(vol.segment_bytes(0).unwrap(), &[1, 2, 3, 4]);
        assert_eq!(vol.segment_bytes(1).unwrap().len(), 100);
        assert_eq!(vol.dependencies(), vec!["engine_common".to_string()]);
        assert_eq!(
            vol.segment_named("model/room").unwrap(),
            &[1u8, 2, 3, 4]
        );

        // 数据 16B 对齐
        for s in &vol.segments {
            assert_eq!(s.offset % 16, 0, "{} offset 未对齐", s.name);
        }
    }

    #[test]
    fn crc_detects_corruption() {
        let mut w = BfWriter::new();
        w.add_segment(SegKind::Text, "t", b"hello".to_vec());
        let mut bytes = w.to_bytes().unwrap();
        // 找到数据区并翻转一个字节
        let off = 32 + 32 + "t".len();
        let data_off = align_up(off as u64, 16) as usize;
        bytes[data_off] ^= 0xFF;
        let vol = BfVolume::open_from_bytes("x.bf", bytes).unwrap();
        assert!(vol.segment_bytes(0).is_err());
    }

    #[test]
    fn rejects_bad_magic_and_encrypted_flag() {
        let mut bad = vec![0u8; 64];
        bad[0..8].copy_from_slice(b"NOTBF000");
        assert!(BfVolume::open_from_bytes("x", bad).is_err());

        let mut w = BfWriter::with_flags(FLAG_ENCRYPTED);
        w.add_segment(SegKind::Text, "t", b"x".to_vec());
        assert!(w.to_bytes().is_err());
    }

    #[test]
    fn meta_dep_parses_loose_formats() {
        let mut w = BfWriter::new();
        w.add_meta_text("meta", "# comment\ndep = common\ndep: other\n");
        let vol = BfVolume::open_from_bytes("x", w.to_bytes().unwrap()).unwrap();
        assert_eq!(vol.dependencies(), vec!["common", "other"]);
    }
}
