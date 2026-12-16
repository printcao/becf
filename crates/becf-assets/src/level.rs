//! `.level` 关卡容器 v1（BECF 自有格式，独立于 `.bf`）。
//!
//! 规范：`docs/port/level关卡容器-规范-20261213.md`（§2 / §2.2 / §3 / §4）。
//!
//! # 磁盘布局（小端）
//!
//! ```text
//! 偏移 0   magic       8B   "BECFLV01"
//!          version     u32  1
//!          flags       u32  0（bit0 加密占位，当前禁止置位）
//!          seg_count   u32
//!          table_off   u64  32
//!          reserved    u32  0
//! ---------------- 段表（每项 32B，共 seg_count 项） ----------------
//!   kind      u32   0=Model 1=Texture 2=Audio 3=Anim 4=Text 5=Meta
//!   name_off  u32   相对名称表起始
//!   name_len  u32
//!   off       u64   相对文件头，16B 对齐
//!   len       u64
//!   crc32     u32   数据区 CRC32-IEEE
//! ---------------- 名称表（UTF-8 顺序拼接，无分隔符） ----------------
//! ---------------- 数据区（每段 16B 对齐，段间 0 填充） ----------------
//! ```
//!
//! 必备段：`level/manifest`(Meta)、`scene/<stem>`(Text)、
//! `model/<id>`(Model, MFP1 v2)；可选 `mat/<id>`(Text)、
//! `skin/<id>`(Anim, SKN1)、`anim/<id>/<clip>`(Anim, ANM1 单条)。
//!
//! 读取侧在 `open` 时校验 magic/version/flags/段范围/名称范围/全部 CRC，
//! 任何截断、越界、CRC 不符都返回错误，绝不 panic。

use crate::bf::BfVolume;
use crate::import::obj::load_obj_with_mtl;
use crate::model::{decode_models, encode_models};
use crate::rig::{decode_clips, decode_rig, encode_clips, encode_rig, AnimClip, Rig};
use crate::{AssetError, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const LEVEL_MAGIC: &[u8; 8] = b"BECFLV01";
pub const LEVEL_VERSION: u32 = 1;
pub const HEADER_SIZE: usize = 32;
pub const ENTRY_SIZE: usize = 32;
pub const DATA_ALIGN: u64 = 16;

/// 段类型（数值与 `.bf` 一致，但容器独立）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum LevelKind {
    Model = 0,
    Texture = 1,
    Audio = 2,
    Anim = 3,
    Text = 4,
    Meta = 5,
}

impl LevelKind {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(LevelKind::Model),
            1 => Some(LevelKind::Texture),
            2 => Some(LevelKind::Audio),
            3 => Some(LevelKind::Anim),
            4 => Some(LevelKind::Text),
            5 => Some(LevelKind::Meta),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            LevelKind::Model => "Model",
            LevelKind::Texture => "Texture",
            LevelKind::Audio => "Audio",
            LevelKind::Anim => "Anim",
            LevelKind::Text => "Text",
            LevelKind::Meta => "Meta",
        }
    }
}

/// 段表项。
#[derive(Clone, Debug)]
pub struct LevelSegment {
    pub kind: u32,
    pub name: String,
    pub name_off: u32,
    pub offset: u64,
    pub len: u64,
    pub crc32: u32,
}

impl LevelSegment {
    pub fn range(&self) -> std::ops::Range<usize> {
        let start = self.offset as usize;
        start..start + self.len as usize
    }
}

// ───────────────────────── 清单 JSON（§3 / §2.2） ─────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LevelClipMeta {
    pub name: String,
    pub duration: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LevelModelMeta {
    pub id: String,
    pub segment: String,
    pub meshes: u32,
    pub vertices: u64,
    pub triangles: u64,
    pub bytes: u64,
    pub source: String,
    pub source_sha256: String,
    /// 关节数；无骨骼时省略（§2.2）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joints: Option<u32>,
    /// 动画剪辑摘要；无动画时省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clips: Option<Vec<LevelClipMeta>>,
    /// SKN1 段名（`skin/<id>`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skin_segment: Option<String>,
    /// ANM1 段名列表（`anim/<id>/<clip>`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anim_segments: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LevelTotals {
    pub models: u32,
    pub meshes: u32,
    pub vertices: u64,
    pub triangles: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LevelManifest {
    pub schema: String,
    pub name: String,
    pub scene: String,
    pub scene_segment: String,
    pub models: Vec<LevelModelMeta>,
    pub totals: LevelTotals,
    /// 纹理段与外部拷贝文件的引用。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub textures: Vec<LevelTextureMeta>,
    /// 离线可复现：固定 0。
    pub compiled_at: u64,
}

impl LevelManifest {
    pub const SCHEMA: &'static str = "becf.level/v1";

    pub fn model(&self, id: &str) -> Option<&LevelModelMeta> {
        self.models.iter().find(|m| m.id == id || m.segment == id)
    }
}

/// `mat/<id>` 段（§3.2）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LevelMat {
    pub schema: String,
    pub meshes: Vec<LevelMatMesh>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LevelMatMesh {
    /// OBJ 内的 `o/g/usemtl` 分组名。
    pub mesh: String,
    /// 对应 MTL 的 `Kd r g b`（线性值，运行时按 editor_render 同口径转 sRGB）。
    pub kd: [f32; 3],
    /// albedo 贴图相对 `.level` 输出目录的路径（MTL `map_Kd`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map_kd: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LevelTextureMeta {
    pub id: String,
    pub segment: String,
    pub file: String,
    pub bytes: u64,
    pub sha256: String,
}

impl LevelMat {
    pub const SCHEMA: &'static str = "becf.level-mat/v1";
}

// ───────────────────────── 读取侧 ─────────────────────────

/// 已打开的 `.level` 容器（整文件读入内存，单关卡目标 ≤ 数十 MB）。
#[derive(Debug)]
pub struct LevelFile {
    pub path: String,
    pub version: u32,
    pub flags: u32,
    pub table_off: u64,
    pub segments: Vec<LevelSegment>,
    data: Vec<u8>,
    by_name: HashMap<String, usize>,
}

impl LevelFile {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        let data = std::fs::read(p)
            .map_err(|e| AssetError::Io(format!("读关卡 {} 失败: {e}", p.display())))?;
        Self::open_from_bytes(p.display().to_string(), data)
    }

    /// 从内存字节解析；校验 magic/version/flags/段范围/名称范围/全部 CRC。
    pub fn open_from_bytes(path: impl Into<String>, data: Vec<u8>) -> Result<Self> {
        let path = path.into();
        if data.len() < HEADER_SIZE {
            return Err(AssetError::Format(format!(
                "{path}: 文件过短（{}B < {HEADER_SIZE}B 头）",
                data.len()
            )));
        }
        if &data[0..8] != LEVEL_MAGIC {
            return Err(AssetError::Format(format!(
                "{path}: 魔数不是 BECFLV01（不是合法 .level）"
            )));
        }
        let version = read_u32(&data, 8)?;
        if version != LEVEL_VERSION {
            return Err(AssetError::Format(format!(
                "{path}: 不支持的 level 版本 {version}（本实现仅支持 {LEVEL_VERSION}）"
            )));
        }
        let flags = read_u32(&data, 12)?;
        if flags & 0x1 != 0 {
            return Err(AssetError::Unsupported(format!(
                "{path}: flags bit0=加密，v1 尚未实现解密"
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

            // 读取侧强制 CRC 校验（§2：CRC 不符返回错误）。
            let actual = crc32fast::hash(&data[d_start..d_end]);
            if actual != crc32 {
                return Err(AssetError::Format(format!(
                    "{path}: 段 {i}（{name}）CRC32 不匹配：表内 {crc32:08X}，实际 {actual:08X}"
                )));
            }

            let idx = segments.len();
            if !name.is_empty() {
                by_name.insert(name.clone(), idx);
            }
            segments.push(LevelSegment {
                kind: kind_raw,
                name,
                name_off,
                offset,
                len,
                crc32,
            });
        }

        Ok(LevelFile {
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

    pub fn segment_index(&self, name: &str) -> Option<usize> {
        self.by_name.get(name).copied()
    }

    pub fn segment(&self, idx: usize) -> Option<&LevelSegment> {
        self.segments.get(idx)
    }

    pub fn segment_bytes(&self, name: &str) -> Result<&[u8]> {
        let idx = self
            .segment_index(name)
            .ok_or_else(|| AssetError::Format(format!("关卡内不存在段 {name:?}")))?;
        let meta = &self.segments[idx];
        Ok(&self.data[meta.range()])
    }

    pub fn has_segment(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// 按前缀枚举段名（如 `anim/elaina/`）。
    pub fn segment_names_with_prefix(&self, prefix: &str) -> Vec<String> {
        self.segments
            .iter()
            .filter(|s| s.name.starts_with(prefix))
            .map(|s| s.name.clone())
            .collect()
    }

    /// 解析 `level/manifest`；schema 不符返回错误。
    pub fn manifest(&self) -> Result<LevelManifest> {
        let bytes = self.segment_bytes("level/manifest")?;
        let m: LevelManifest = serde_json::from_slice(bytes)
            .map_err(|e| AssetError::Format(format!("level/manifest JSON 解析失败: {e}")))?;
        if m.schema != LevelManifest::SCHEMA {
            return Err(AssetError::Format(format!(
                "manifest schema 不符：期望 {}，实际 {}",
                LevelManifest::SCHEMA,
                m.schema
            )));
        }
        Ok(m)
    }

    /// 场景文本（`scene/<stem>`），UTF-8 宽松解码（场景本身是 UTF-8 文本）。
    pub fn scene_text(&self, scene_segment: &str) -> Result<String> {
        let bytes = self.segment_bytes(scene_segment)?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    /// 模型 MFP1 负载（`model/<id>`）。
    pub fn model_payload(&self, id: &str) -> Result<&[u8]> {
        self.segment_bytes(&format!("model/{id}"))
    }

    /// 材质段（`mat/<id>`）；不存在返回 `Ok(None)`。
    pub fn mat(&self, id: &str) -> Result<Option<LevelMat>> {
        let name = format!("mat/{id}");
        if !self.has_segment(&name) {
            return Ok(None);
        }
        let bytes = self.segment_bytes(&name)?;
        let m: LevelMat = serde_json::from_slice(bytes)
            .map_err(|e| AssetError::Format(format!("{name} JSON 解析失败: {e}")))?;
        if m.schema != LevelMat::SCHEMA {
            return Err(AssetError::Format(format!(
                "{name} schema 不符：期望 {}，实际 {}",
                LevelMat::SCHEMA,
                m.schema
            )));
        }
        Ok(Some(m))
    }

    /// 骨骼（`skin/<id>`，SKN1）；不存在返回 `Ok(None)`。
    pub fn skin(&self, id: &str) -> Result<Option<Rig>> {
        let name = format!("skin/{id}");
        if !self.has_segment(&name) {
            return Ok(None);
        }
        let bytes = self.segment_bytes(&name)?;
        decode_rig(bytes).map(Some)
    }

    /// 动画剪辑（`anim/<id>/<clip>`，每段一条 ANM1）；无段返回空 Vec。
    pub fn clips(&self, id: &str) -> Result<Vec<AnimClip>> {
        let prefix = format!("anim/{id}/");
        let mut out = Vec::new();
        for name in self.segment_names_with_prefix(&prefix) {
            let bytes = self.segment_bytes(&name)?;
            let clips = decode_clips(bytes)?;
            out.extend(clips);
        }
        Ok(out)
    }

    /// 清单与段一致性校验（§2.2）：
    /// - 声明 joints>0 必须有 `skin/<id>`；
    /// - 声明的每个 clip 名必须有对应 `anim/<id>/<name>` 段；
    /// - 有 skin/anim 段但清单未声明也算不一致（防止漏写）。
    pub fn validate_manifest(&self) -> Result<()> {
        let m = self.manifest()?;
        for model in &m.models {
            let id = &model.id;
            let has_skin = self.has_segment(&format!("skin/{id}"));
            let anim_prefix = format!("anim/{id}/");
            let anim_names: HashSet<String> = self
                .segment_names_with_prefix(&anim_prefix)
                .into_iter()
                .map(|n| n.trim_start_matches(&anim_prefix).to_string())
                .collect();

            match model.joints {
                Some(j) if j > 0 && !has_skin => {
                    return Err(AssetError::Format(format!(
                        "LEVEL_INVALID: 模型 {id} 声明 joints={j} 但缺少 skin/{id} 段"
                    )));
                }
                _ => {}
            }
            if has_skin && model.joints.unwrap_or(0) == 0 {
                return Err(AssetError::Format(format!(
                    "LEVEL_INVALID: 模型 {id} 有 skin/{id} 段但清单未声明 joints"
                )));
            }

            if let Some(clips) = &model.clips {
                for c in clips {
                    if !anim_names.contains(&c.name) {
                        return Err(AssetError::Format(format!(
                            "LEVEL_INVALID: 模型 {id} 清单声明动画 {} 但缺少 anim/{id}/{} 段",
                            c.name, c.name
                        )));
                    }
                }
            }
            for seg_name in &anim_names {
                let declared = model
                    .clips
                    .as_ref()
                    .map(|cs| cs.iter().any(|c| c.name == *seg_name))
                    .unwrap_or(false);
                if !declared {
                    return Err(AssetError::Format(format!(
                        "LEVEL_INVALID: 模型 {id} 有动画段 {seg_name} 但清单未声明"
                    )));
                }
            }
        }
        Ok(())
    }
}

// ───────────────────────── 写入侧 ─────────────────────────

#[derive(Debug)]
struct WriteEntry {
    kind: u32,
    name: String,
    bytes: Vec<u8>,
}

/// 关卡写入器：收集段 → 布局 → 原子落盘。
#[derive(Debug, Default)]
pub struct LevelWriter {
    entries: Vec<WriteEntry>,
}

impl LevelWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_segment(
        &mut self,
        kind: LevelKind,
        name: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    ) {
        self.entries.push(WriteEntry {
            kind: kind as u32,
            name: name.into(),
            bytes: bytes.into(),
        });
    }

    pub fn add_text(&mut self, kind: LevelKind, name: impl Into<String>, text: &str) {
        self.add_segment(kind, name, text.as_bytes().to_vec());
    }

    pub fn segment_count(&self) -> usize {
        self.entries.len()
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let n = self.entries.len();
        let table_size = n * ENTRY_SIZE;

        let mut names = Vec::new();
        let mut name_offsets = Vec::with_capacity(n);
        for e in &self.entries {
            name_offsets.push(names.len() as u32);
            names.extend_from_slice(e.name.as_bytes());
        }

        let mut cursor = align_up(
            HEADER_SIZE as u64 + table_size as u64 + names.len() as u64,
            DATA_ALIGN,
        );

        let mut out = Vec::new();
        out.resize(HEADER_SIZE, 0u8);
        out.resize(HEADER_SIZE + table_size, 0u8);
        out.extend_from_slice(&names);
        let data_start = cursor as usize;
        if out.len() < data_start {
            out.resize(data_start, 0);
        }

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

        for (i, e) in self.entries.iter().enumerate() {
            let (off, len, crc) = layouts[i];
            let base = HEADER_SIZE + i * ENTRY_SIZE;
            write_u32(&mut out, base, e.kind);
            write_u32(&mut out, base + 4, name_offsets[i]);
            write_u32(&mut out, base + 8, e.name.len() as u32);
            write_u64(&mut out, base + 12, off);
            write_u64(&mut out, base + 20, len);
            write_u32(&mut out, base + 28, crc);
        }

        out[0..8].copy_from_slice(LEVEL_MAGIC);
        write_u32(&mut out, 8, LEVEL_VERSION);
        write_u32(&mut out, 12, 0);
        write_u32(&mut out, 16, n as u32);
        write_u64(&mut out, 20, HEADER_SIZE as u64);
        write_u32(&mut out, 28, 0);

        Ok(out)
    }

    /// 原子写：同目录临时文件 + rename；失败清理临时文件，不留下半个 `.level`。
    pub fn write_atomic(&self, path: &Path) -> Result<()> {
        let bytes = self.to_bytes()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    AssetError::Io(format!("创建目录 {} 失败: {e}", parent.display()))
                })?;
            }
        }
        let tmp = path.with_file_name(format!(
            ".{}.tmp-{}",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("level"),
            std::process::id()
        ));
        let write_result = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(AssetError::Io(format!(
                "原子写关卡 {} 失败: {e}",
                path.display()
            )));
        }
        Ok(())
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
        .map(|b| {
            u64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ])
        })
        .ok_or_else(|| AssetError::Format(format!("读取 u64@{at} 越界")))
}

fn write_u32(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn write_u64(buf: &mut [u8], at: usize, v: u64) {
    buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

// ───────────────────────── 编译侧（§4 / §2.2） ─────────────────────────

/// 编译失败错误：`code` 为规范固定错误码，`detail` 为单行人类可读原因。
#[derive(Debug)]
pub struct LevelCompileError {
    pub code: &'static str,
    pub detail: String,
}

impl LevelCompileError {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for LevelCompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for LevelCompileError {}

/// 单个模型的编译结果（对应 manifest.models[]）。
#[derive(Clone, Debug)]
pub struct ModelCompileInfo {
    pub id: String,
    pub segment: String,
    pub meshes: usize,
    pub vertices: usize,
    pub triangles: usize,
    pub bytes: usize,
    pub source_rel: String,
    pub source_sha256: String,
    pub joints: Option<u32>,
    pub clips: Vec<LevelClipMeta>,
}

/// 关卡编译结果。
#[derive(Clone, Debug)]
pub struct LevelCompileResult {
    pub path: PathBuf,
    pub bytes: u64,
    pub name: String,
    pub scene_rel: String,
    pub models: Vec<ModelCompileInfo>,
    pub meshes: usize,
    pub vertices: usize,
    pub triangles: usize,
}

/// 编译请求。
pub struct CompileRequest {
    pub project: PathBuf,
    /// 相对 project 的主场景，如 `scenes/plane.bscene`。
    pub scene_rel: String,
    pub out: PathBuf,
    pub include_test_only: bool,
    /// 可选：用已改写（如 .cs→.dll）的场景字节覆盖源场景；
    /// manifest 的 scene/scene_segment 仍以 `scene_rel` 为准。
    pub scene_override: Option<PathBuf>,
}

/// 发现的一个 OBJ 资产。
struct DiscoveredObj {
    id: String,
    obj_abs: PathBuf,
    /// 相对 project 的正斜杠路径。
    source_rel: String,
    /// 目录式资产（`assets/models/<id>/<id>.obj`），同名时优先于平铺。
    dir_asset: bool,
}

/// 编译 `<project>/assets/models` 全部模型 + 主场景为一个 `.level`。
pub fn compile_level(
    req: &CompileRequest,
) -> std::result::Result<LevelCompileResult, LevelCompileError> {
    let project = req.project.clone();
    let scene_rel = req.scene_rel.replace('\\', "/");
    if scene_rel.is_empty() {
        return Err(LevelCompileError::new("LEVEL_ARGS", "缺少 --scene"));
    }
    let stem = Path::new(&scene_rel)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("scene")
        .to_string();

    // 1) 场景文本（源路径必须存在；override 仅替换字节）。
    let scene_abs = project.join(&scene_rel);
    if !scene_abs.is_file() {
        return Err(LevelCompileError::new(
            "LEVEL_SCENE_MISSING",
            format!("场景不存在：{}", scene_abs.display()),
        ));
    }
    let scene_bytes = if let Some(ov) = &req.scene_override {
        std::fs::read(ov).map_err(|e| {
            LevelCompileError::new(
                "LEVEL_SCENE_MISSING",
                format!("读取覆盖场景 {} 失败: {e}", ov.display()),
            )
        })?
    } else {
        std::fs::read(&scene_abs).map_err(|e| {
            LevelCompileError::new(
                "LEVEL_SCENE_MISSING",
                format!("读场景 {} 失败: {e}", scene_abs.display()),
            )
        })?
    };
    if scene_bytes.is_empty() {
        return Err(LevelCompileError::new(
            "LEVEL_SCENE_MISSING",
            "场景文件为空",
        ));
    }

    // 2) 发现模型（OBJ 为计数基准；同名目录资产优先）。
    let models_root = project.join("assets").join("models");
    let discovered = discover_models(&models_root, req.include_test_only)?;

    let mut infos: Vec<ModelCompileInfo> = Vec::new();
    // 段按 manifest → scene → model/mat/skin/anim 的顺序写入。
    let mut model_segments: Vec<(String, Vec<u8>)> = Vec::new();
    let mut mat_segments: Vec<(String, Vec<u8>)> = Vec::new();
    let mut skin_segments: Vec<(String, Vec<u8>)> = Vec::new();
    let mut anim_segments: Vec<(String, Vec<u8>)> = Vec::new();
    // M-D：OBJ/MTL 的 `map_Kd` → 复制 PNG → 内嵌 `Texture` 段（与 FBX 同一条落盘口径）。
    let mut texture_segments: Vec<(String, Vec<u8>)> = Vec::new();
    let mut texture_metas: Vec<LevelTextureMeta> = Vec::new();
    let out_dir = req
        .out
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut texture_count = 0usize;

    for d in &discovered {
        let obj_bytes = std::fs::read(&d.obj_abs).map_err(|e| {
            LevelCompileError::new(
                "LEVEL_MODEL_MISSING",
                format!("读 OBJ {} 失败: {e}", d.obj_abs.display()),
            )
        })?;
        if obj_bytes.is_empty() {
            return Err(LevelCompileError::new(
                "LEVEL_MODEL_PARSE",
                format!("OBJ 为空：{}", d.obj_abs.display()),
            ));
        }
        let obj_text = String::from_utf8_lossy(&obj_bytes);
        let mtl_abs = d.obj_abs.with_extension("mtl");
        let mtl_text = std::fs::read_to_string(&mtl_abs).ok();

        // 骨骼/动画来源：同目录 GLB 优先，其次已烘焙 BF；OBJ 无骨骼。
        let asset_dir = d.obj_abs.parent().unwrap_or_else(|| Path::new("."));
        let glb_abs = find_sibling_glb(asset_dir, &d.id);
        let bf_abs = find_sibling_bf(asset_dir, &d.id);

        let (meshes, joints, clips) = if let Some(glb) = &glb_abs {
            let bytes = std::fs::read(glb).map_err(|e| {
                LevelCompileError::new(
                    "LEVEL_MODEL_MISSING",
                    format!("读 GLB {} 失败: {e}", glb.display()),
                )
            })?;
            let imported = crate::import::load_glb_full(&bytes).map_err(|e| {
                LevelCompileError::new(
                    "LEVEL_MODEL_PARSE",
                    format!("解析 GLB {} 失败: {e}", glb.display()),
                )
            })?;
            let rig = crate::import::parse_glb_rig(&bytes).map_err(|e| {
                LevelCompileError::new(
                    "LEVEL_MODEL_PARSE",
                    format!("解析 GLB 骨架 {} 失败: {e}", glb.display()),
                )
            })?;
            let name_to_joint: HashMap<String, u32> = rig
                .joints
                .iter()
                .enumerate()
                .map(|(i, j)| (j.name.clone(), i as u32))
                .collect();
            let anim_clips =
                crate::import::parse_glb_clips_mapped(&bytes, &name_to_joint, None).map_err(
                    |e| {
                        LevelCompileError::new(
                            "LEVEL_MODEL_PARSE",
                            format!("解析 GLB 动画 {} 失败: {e}", glb.display()),
                        )
                    },
                )?;
            (imported.meshes, Some(rig), anim_clips)
        } else if let Some(bf) = &bf_abs {
            extract_from_bf(bf, &d.id)?
        } else {
            let meshes = load_obj_with_mtl(&obj_text, mtl_text.as_deref()).map_err(|e| {
                LevelCompileError::new(
                    "LEVEL_MODEL_PARSE",
                    format!("解析 {} 失败: {e}", d.obj_abs.display()),
                )
            })?;
            (meshes, None, Vec::new())
        };

        if meshes.is_empty() {
            return Err(LevelCompileError::new(
                "LEVEL_MODEL_PARSE",
                format!("没有可解析网格：{}", d.obj_abs.display()),
            ));
        }

        let mut vertices = 0usize;
        let mut triangles = 0usize;
        let mut mat_entries: Vec<LevelMatMesh> = Vec::new();
        let mut seen_names = HashSet::new();

        if glb_abs.is_none() && bf_abs.is_none() {
            // 仅 OBJ 源才有 MTL Kd 颜色与 map_Kd 贴图（§3.2）。
            let mtl_colors = parse_mtl_kd(mtl_text.as_deref());
            let mtl_maps = parse_mtl_map_kd(mtl_text.as_deref());

            // M-D：把 MTL 引用的贴图复制到 `textures/<id>/` 并内嵌 Texture 段。
            // 只复制**存在且能读**的文件；缺图不报错（材质色兜底），但会打印原因。
            let obj_dir = d.obj_abs.parent().unwrap_or_else(|| Path::new("."));
            let mut material_map: HashMap<String, String> = HashMap::new();
            for (mat_name, map_path) in &mtl_maps {
                let raw = Path::new(map_path);
                let src = if raw.is_absolute() {
                    raw.to_path_buf()
                } else {
                    obj_dir.join(raw)
                };
                if !src.is_file() {
                    eprintln!(
                        "[level] 贴图缺失：材质 {} 的 map_Kd={} 解析为 {}（不存在，跳过）",
                        mat_name,
                        map_path,
                        src.display()
                    );
                    continue;
                }
                let file_name = src
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("albedo.png")
                    .to_string();
                let rel_path = format!("textures/{}/{file_name}", d.id);
                let dest = out_dir.join(&rel_path);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        LevelCompileError::new("LEVEL_WRITE", format!("创建贴图目录失败: {e}"))
                    })?;
                }
                let bytes = std::fs::read(&src).map_err(|e| {
                    LevelCompileError::new(
                        "LEVEL_MODEL_MISSING",
                        format!("读贴图 {} 失败: {e}", src.display()),
                    )
                })?;
                std::fs::write(&dest, &bytes).map_err(|e| {
                    LevelCompileError::new("LEVEL_WRITE", format!("复制贴图失败: {e}"))
                })?;
                let segment = format!("tex/{}/{file_name}", d.id);
                texture_metas.push(LevelTextureMeta {
                    id: d.id.clone(),
                    segment: segment.clone(),
                    file: rel_path.clone(),
                    bytes: bytes.len() as u64,
                    sha256: sha256_hex(&bytes),
                });
                texture_segments.push((segment, bytes));
                material_map.insert(mat_name.clone(), rel_path);
                texture_count += 1;
            }

            for m in &meshes {
                vertices += m.positions.len();
                triangles += m.indices.len() / 3;
                let group = if m.name.is_empty() {
                    m.material.clone()
                } else {
                    m.name.clone()
                };
                let kd = mtl_colors.get(&m.material).copied();
                let map_kd = material_map.get(&m.material).cloned();
                if kd.is_some() || map_kd.is_some() {
                    if seen_names.insert(group.clone()) {
                        mat_entries.push(LevelMatMesh {
                            mesh: group,
                            kd: kd.unwrap_or([0.8, 0.8, 0.8]),
                            map_kd,
                        });
                    }
                }
            }
        } else {
            for m in &meshes {
                vertices += m.positions.len();
                triangles += m.indices.len() / 3;
            }
        }

        let payload = encode_models(&meshes);
        let bytes = payload.len();
        let sha = sha256_hex(&obj_bytes);

        model_segments.push((format!("model/{}", d.id), payload));

        if !mat_entries.is_empty() {
            let mat = LevelMat {
                schema: LevelMat::SCHEMA.to_string(),
                meshes: mat_entries,
            };
            let mat_json = serde_json::to_vec(&mat).map_err(|e| {
                LevelCompileError::new("LEVEL_WRITE", format!("mat JSON 序列化失败: {e}"))
            })?;
            mat_segments.push((format!("mat/{}", d.id), mat_json));
        }

        let mut clip_metas: Vec<LevelClipMeta> = Vec::new();
        if let Some(rig) = &joints {
            if !rig.joints.is_empty() {
                let skin_bytes = encode_rig(rig);
                skin_segments.push((format!("skin/{}", d.id), skin_bytes));
            }
        }
        for clip in &clips {
            clip_metas.push(LevelClipMeta {
                name: clip.name.clone(),
                duration: clip.duration,
            });
            // ANM1 单条段（§2.2）：每个 clip 独立编码。
            let anm = encode_clips(std::slice::from_ref(clip));
            anim_segments.push((format!("anim/{}/{}", d.id, clip.name), anm));
        }

        infos.push(ModelCompileInfo {
            id: d.id.clone(),
            segment: d.id.clone(),
            meshes: meshes.len(),
            vertices,
            triangles,
            bytes,
            source_rel: d.source_rel.clone(),
            source_sha256: sha,
            joints: joints.as_ref().map(|r| r.joints.len() as u32),
            clips: clip_metas,
        });
    }

    let totals = LevelTotals {
        models: infos.len() as u32,
        meshes: infos.iter().map(|m| m.meshes as u32).sum(),
        vertices: infos.iter().map(|m| m.vertices as u64).sum(),
        triangles: infos.iter().map(|m| m.triangles as u64).sum(),
    };

    let manifest = LevelManifest {
        schema: LevelManifest::SCHEMA.to_string(),
        name: stem.clone(),
        scene: scene_rel.clone(),
        scene_segment: format!("scene/{stem}"),
        models: infos
            .iter()
            .map(|m| LevelModelMeta {
                id: m.id.clone(),
                segment: m.segment.clone(),
                meshes: m.meshes as u32,
                vertices: m.vertices as u64,
                triangles: m.triangles as u64,
                bytes: m.bytes as u64,
                source: m.source_rel.clone(),
                source_sha256: m.source_sha256.clone(),
                joints: m.joints,
                clips: if m.clips.is_empty() {
                    None
                } else {
                    Some(m.clips.clone())
                },
                skin_segment: m.joints.map(|_| format!("skin/{}", m.id)),
                anim_segments: m
                    .clips
                    .iter()
                    .map(|c| format!("anim/{}/{}", m.id, c.name))
                    .collect(),
            })
            .collect(),
        totals: totals.clone(),
        textures: texture_metas.clone(),
        compiled_at: 0,
    };
    let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(|e| {
        LevelCompileError::new("LEVEL_WRITE", format!("manifest JSON 序列化失败: {e}"))
    })?;

    // 3) 组装段（manifest → scene → model/mat/skin/anim）。
    let mut writer = LevelWriter::new();
    writer.add_segment(LevelKind::Meta, "level/manifest", manifest_json);
    writer.add_segment(LevelKind::Text, format!("scene/{stem}"), scene_bytes);
    for (name, bytes) in model_segments {
        writer.add_segment(LevelKind::Model, name, bytes);
    }
    for (name, bytes) in mat_segments {
        writer.add_segment(LevelKind::Text, name, bytes);
    }
    for (name, bytes) in texture_segments {
        writer.add_segment(LevelKind::Texture, name, bytes);
    }
    for (name, bytes) in skin_segments {
        writer.add_segment(LevelKind::Anim, name, bytes);
    }
    for (name, bytes) in anim_segments {
        writer.add_segment(LevelKind::Anim, name, bytes);
    }

    // 4) 原子写。
    writer.write_atomic(&req.out).map_err(|e| {
        LevelCompileError::new("LEVEL_WRITE", format!("写 {} 失败: {e}", req.out.display()))
    })?;

    // 5) 回读校验（magic/CRC/manifest/段一致性）。
    let verify = LevelFile::open(&req.out).map_err(|e| {
        LevelCompileError::new("LEVEL_VERIFY", format!("回读失败: {e}"))
    })?;
    verify.validate_manifest().map_err(|e| {
        LevelCompileError::new("LEVEL_VERIFY", format!("清单/段不一致: {e}"))
    })?;
    let written_bytes = std::fs::metadata(&req.out).map(|m| m.len()).unwrap_or(0);

    Ok(LevelCompileResult {
        path: req.out.clone(),
        bytes: written_bytes,
        name: stem,
        scene_rel,
        models: infos,
        meshes: totals.meshes as usize,
        vertices: totals.vertices as usize,
        triangles: totals.triangles as usize,
    })
}

/// 直接把真实 FBX（几何 + Rig/IBM + AnimationCurve + albedo）烘焙为 `.level`。
///
/// 同时在 `.level` 同级写出可直接检查的 `skin/<id>`、`anim/<id>/<clip>`、
/// `<id>.mtl` 与 `textures/<id>/*`；`.level` 内也嵌入同名段并在 manifest 引用。
pub struct FbxLevelRequest {
    pub fbx: PathBuf,
    pub out: PathBuf,
    pub id: String,
}

#[derive(Clone, Debug)]
pub struct FbxLevelCompileResult {
    pub path: PathBuf,
    pub bytes: u64,
    pub id: String,
    pub meshes: usize,
    pub vertices: usize,
    pub triangles: usize,
    pub joints: usize,
    pub clips: usize,
    pub textures: usize,
    pub skin_path: PathBuf,
    pub mtl_path: PathBuf,
    pub anim_paths: Vec<PathBuf>,
    pub max_bind_displacement: f32,
    pub weighted_vertices: usize,
}

/// 按 FBX 原始包围盒选择米制缩放和默认相机；仅用于让无头截图/编辑器开箱可见。
fn fit_fbx_scene(meshes: &[crate::import::CpuMesh]) -> (f32, [f32; 3]) {
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for mesh in meshes {
        for p in &mesh.positions {
            for axis in 0..3 {
                min[axis] = min[axis].min(p[axis]);
                max[axis] = max[axis].max(p[axis]);
            }
        }
    }
    if !min[0].is_finite() {
        return (1.0, [0.0, 1.2, -3.2]);
    }

    let center = [
        (min[0] + max[0]) * 0.5,
        (min[1] + max[1]) * 0.5,
        (min[2] + max[2]) * 0.5,
    ];
    let dimensions = [
        (max[0] - min[0]).max(1e-6),
        (max[1] - min[1]).max(1e-6),
        (max[2] - min[2]).max(1e-6),
    ];
    let raw_height = dimensions[1];
    let scale = if raw_height > 5.0 || raw_height < 0.5 {
        1.8 / raw_height
    } else {
        1.0
    };
    let target = [
        center[0] * scale,
        center[1] * scale,
        center[2] * scale,
    ];
    let radius = dimensions.iter().copied().fold(0.0f32, f32::max) * scale;
    let eye = [
        target[0],
        target[1] + radius * 0.10,
        target[2] - radius * 2.7,
    ];
    (scale, eye)
}

pub fn compile_fbx_level(
    req: &FbxLevelRequest,
) -> std::result::Result<FbxLevelCompileResult, LevelCompileError> {
    let fbx_bytes = std::fs::read(&req.fbx).map_err(|e| {
        LevelCompileError::new(
            "LEVEL_MODEL_MISSING",
            format!("读 FBX {} 失败: {e}", req.fbx.display()),
        )
    })?;
    let meshes = crate::import::load_fbx(&fbx_bytes).map_err(|e| {
        LevelCompileError::new("LEVEL_MODEL_PARSE", format!("解析 FBX 几何失败: {e}"))
    })?;
    let rig_anim = crate::import::load_fbx_rig_anim(&fbx_bytes).map_err(|e| {
        LevelCompileError::new("LEVEL_MODEL_PARSE", format!("解析 FBX Rig/动画失败: {e}"))
    })?;
    if meshes.is_empty() {
        return Err(LevelCompileError::new(
            "LEVEL_MODEL_PARSE",
            "FBX 没有可烘焙网格",
        ));
    }

    let out_dir = req
        .out
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&out_dir).map_err(|e| {
        LevelCompileError::new("LEVEL_WRITE", format!("创建输出目录失败: {e}"))
    })?;
    let id = req.id.trim().to_string();
    if id.is_empty() {
        return Err(LevelCompileError::new("LEVEL_ARGS", "FBX level id 为空"));
    }

    let mut vertices = 0usize;
    let mut triangles = 0usize;
    for mesh in &meshes {
        vertices += mesh.positions.len();
        triangles += mesh.indices.len() / 3;
    }
    let model_payload = encode_models(&meshes);
    let source_sha = sha256_hex(&fbx_bytes);

    // 贴图：复制外部 PNG/JPG，并生成 MTL map_Kd。
    let fbx_dir = req
        .fbx
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut texture_segments: Vec<(String, Vec<u8>)> = Vec::new();
    let mut texture_metas: Vec<LevelTextureMeta> = Vec::new();
    let mut material_map: HashMap<String, String> = HashMap::new();
    let mut mtl_text = String::new();
    let mut seen_mtl = HashSet::new();

    for material in &rig_anim.materials {
        let Some(file) = &material.diffuse_texture else {
            continue;
        };
        let source = Path::new(file);
        let source_abs = if source.is_absolute() {
            source.to_path_buf()
        } else {
            fbx_dir.join(source)
        };
        if !source_abs.is_file() {
            continue;
        }
        let file_name = source_abs
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("albedo.png")
            .to_string();
        let rel_dir = format!("textures/{id}");
        let rel_path = format!("{rel_dir}/{file_name}");
        let dest = out_dir.join(&rel_path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                LevelCompileError::new("LEVEL_WRITE", format!("创建贴图目录失败: {e}"))
            })?;
        }
        let texture_bytes = std::fs::read(&source_abs).map_err(|e| {
            LevelCompileError::new(
                "LEVEL_MODEL_MISSING",
                format!("读贴图 {} 失败: {e}", source_abs.display()),
            )
        })?;
        std::fs::write(&dest, &texture_bytes).map_err(|e| {
            LevelCompileError::new("LEVEL_WRITE", format!("复制贴图失败: {e}"))
        })?;
        let sha = sha256_hex(&texture_bytes);
        let segment = format!("tex/{id}/{file_name}");
        texture_segments.push((segment.clone(), texture_bytes.clone()));
        texture_metas.push(LevelTextureMeta {
            id: id.clone(),
            segment,
            file: rel_path.clone(),
            bytes: texture_bytes.len() as u64,
            sha256: sha,
        });
        material_map.insert(material.name.clone(), rel_path.clone());

        if seen_mtl.insert(material.name.clone()) {
            mtl_text.push_str(&format!("newmtl {}\n", material.name));
            mtl_text.push_str("Kd 0.800000 0.800000 0.800000\n");
            mtl_text.push_str(&format!("map_Kd {rel_path}\n\n"));
        }
    }

    // 即使没有解析到 FBX 材质连接，也按网格材质名生成 MTL 占位/引用。
    for mesh in &meshes {
        let material_name = if mesh.material.is_empty() {
            mesh.name.clone()
        } else {
            mesh.material.clone()
        };
        if material_name.is_empty() || !seen_mtl.insert(material_name.clone()) {
            continue;
        }
        mtl_text.push_str(&format!("newmtl {material_name}\n"));
        mtl_text.push_str("Kd 0.800000 0.800000 0.800000\n");
        if let Some(map) = material_map.get(&material_name) {
            mtl_text.push_str(&format!("map_Kd {map}\n"));
        }
        mtl_text.push('\n');
    }
    let mtl_path = out_dir.join(format!("{id}.mtl"));
    if !mtl_text.is_empty() {
        std::fs::write(&mtl_path, mtl_text).map_err(|e| {
            LevelCompileError::new("LEVEL_WRITE", format!("写 MTL 失败: {e}"))
        })?;
    }

    // mat/<id> JSON：每个网格分组一条，map_kd 指向已复制贴图。
    let mut mat_entries = Vec::new();
    let mut seen_groups = HashSet::new();
    for mesh in &meshes {
        let group = if mesh.name.is_empty() {
            mesh.material.clone()
        } else {
            mesh.name.clone()
        };
        if !seen_groups.insert(group.clone()) {
            continue;
        }
        let map_kd = material_map
            .get(&mesh.material)
            .or_else(|| material_map.get(&mesh.name))
            .cloned();
        mat_entries.push(LevelMatMesh {
            mesh: group,
            kd: [0.8, 0.8, 0.8],
            map_kd,
        });
    }
    let mat_json = serde_json::to_vec(&LevelMat {
        schema: LevelMat::SCHEMA.to_string(),
        meshes: mat_entries,
    })
    .map_err(|e| LevelCompileError::new("LEVEL_WRITE", format!("mat JSON 失败: {e}")))?;

    // SKN1 与 ANM1：既写容器段，也写同级真实文件。
    let mut skin_segment: Option<String> = None;
    let skin_path = out_dir.join("skin").join(&id);
    if !rig_anim.rig.joints.is_empty() {
        let skin_bytes = encode_rig(&rig_anim.rig);
        std::fs::create_dir_all(out_dir.join("skin")).map_err(|e| {
            LevelCompileError::new("LEVEL_WRITE", format!("创建 skin 目录失败: {e}"))
        })?;
        std::fs::write(&skin_path, &skin_bytes).map_err(|e| {
            LevelCompileError::new("LEVEL_WRITE", format!("写 skin 文件失败: {e}"))
        })?;
        skin_segment = Some(format!("skin/{id}"));
    }

    let mut clip_metas = Vec::new();
    let mut anim_segments = Vec::new();
    let mut anim_paths = Vec::new();
    for clip in &rig_anim.clips {
        let bytes = encode_clips(std::slice::from_ref(clip));
        let segment = format!("anim/{id}/{}", clip.name);
        let path = out_dir.join("anim").join(&id).join(&clip.name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                LevelCompileError::new("LEVEL_WRITE", format!("创建 anim 目录失败: {e}"))
            })?;
        }
        std::fs::write(&path, &bytes).map_err(|e| {
            LevelCompileError::new("LEVEL_WRITE", format!("写 ANM 文件失败: {e}"))
        })?;
        clip_metas.push(LevelClipMeta {
            name: clip.name.clone(),
            duration: clip.duration,
        });
        anim_segments.push(segment);
        anim_paths.push(path);
    }

    // bind pose 回读：G_bind·IBM 应近似单位矩阵，变形后包围盒/顶点不飞散。
    let mut max_bind_displacement = 0.0f32;
    let mut weighted_vertices = 0usize;
    if !rig_anim.rig.joints.is_empty() {
        let skin_mats =
            crate::skin::pose_skin_matrices(&rig_anim.rig, None, 0.0);
        for mesh in &meshes {
            if !mesh.skins.iter().any(|s| s.weights.iter().sum::<f32>() > 1e-6) {
                continue;
            }
            let deformed =
                crate::skin::deform_positions(&mesh.positions, &mesh.skins, &skin_mats);
            for (a, b) in mesh.positions.iter().zip(deformed.iter()) {
                weighted_vertices += 1;
                let d = ((a[0] - b[0]).powi(2)
                    + (a[1] - b[1]).powi(2)
                    + (a[2] - b[2]).powi(2))
                .sqrt();
                max_bind_displacement = max_bind_displacement.max(d);
            }
        }
    }

    let scene_name = format!("{id}_bind");
    let scene_segment = format!("scene/{scene_name}");
    let (fit_scale, camera_eye) = fit_fbx_scene(&meshes);
    let scene_bytes = format!(
        "# becf scene v1\n\
         scene {scene_name}\n\
         \n\
         # becf prefab v1\n\
         prefab \"{id}\"\n\
         node 0 \"{id}\" kind Mesh parent -\n\
         component 0 Transform pos 0,0,0 scale {fit_scale:.6}\n\
         component 0 Mesh volume model segment {id}\n\
         \n\
         # becf prefab v1\n\
         prefab \"Main Camera\"\n\
         node 0 \"Main Camera\" kind Group parent -\n\
         component 0 Transform pos {cx:.6},{cy:.6},{cz:.6}\n\
         component 0 Camera main true fov 55\n",
        id = id,
        scene_name = scene_name,
        fit_scale = fit_scale,
        cx = camera_eye[0],
        cy = camera_eye[1],
        cz = camera_eye[2],
    );
    let manifest = LevelManifest {
        schema: LevelManifest::SCHEMA.to_string(),
        name: id.clone(),
        scene: format!("generated/{id}.bscene"),
        scene_segment: scene_segment.clone(),
        models: vec![LevelModelMeta {
            id: id.clone(),
            segment: id.clone(),
            meshes: meshes.len() as u32,
            vertices: vertices as u64,
            triangles: triangles as u64,
            bytes: model_payload.len() as u64,
            source: req
                .fbx
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("source.fbx")
                .to_string(),
            source_sha256: source_sha,
            joints: if rig_anim.rig.joints.is_empty() {
                None
            } else {
                Some(rig_anim.rig.joints.len() as u32)
            },
            clips: if clip_metas.is_empty() {
                None
            } else {
                Some(clip_metas)
            },
            skin_segment: skin_segment.clone(),
            anim_segments: anim_segments.clone(),
        }],
        totals: LevelTotals {
            models: 1,
            meshes: meshes.len() as u32,
            vertices: vertices as u64,
            triangles: triangles as u64,
        },
        textures: texture_metas,
        compiled_at: 0,
    };
    let manifest_json = serde_json::to_vec_pretty(&manifest).map_err(|e| {
        LevelCompileError::new("LEVEL_WRITE", format!("manifest JSON 失败: {e}"))
    })?;

    let mut writer = LevelWriter::new();
    writer.add_segment(LevelKind::Meta, "level/manifest", manifest_json);
    writer.add_text(LevelKind::Text, scene_segment, &scene_bytes);
    writer.add_segment(LevelKind::Model, format!("model/{id}"), model_payload);
    writer.add_segment(LevelKind::Text, format!("mat/{id}"), mat_json);
    for (name, bytes) in texture_segments {
        writer.add_segment(LevelKind::Texture, name, bytes);
    }
    if let Some(name) = skin_segment {
        let bytes = std::fs::read(&skin_path).map_err(|e| {
            LevelCompileError::new("LEVEL_WRITE", format!("回读 skin 文件失败: {e}"))
        })?;
        writer.add_segment(LevelKind::Anim, name, bytes);
    }
    for (name, path) in anim_segments.iter().zip(anim_paths.iter()) {
        let bytes = std::fs::read(path).map_err(|e| {
            LevelCompileError::new("LEVEL_WRITE", format!("回读 ANM 文件失败: {e}"))
        })?;
        writer.add_segment(LevelKind::Anim, name.clone(), bytes);
    }
    writer.write_atomic(&req.out).map_err(|e| {
        LevelCompileError::new("LEVEL_WRITE", format!("写 .level 失败: {e}"))
    })?;

    let verify = LevelFile::open(&req.out).map_err(|e| {
        LevelCompileError::new("LEVEL_VERIFY", format!("回读 .level 失败: {e}"))
    })?;
    verify.validate_manifest().map_err(|e| {
        LevelCompileError::new("LEVEL_VERIFY", format!("manifest 校验失败: {e}"))
    })?;
    let bytes = std::fs::metadata(&req.out).map(|m| m.len()).unwrap_or(0);

    Ok(FbxLevelCompileResult {
        path: req.out.clone(),
        bytes,
        id,
        meshes: meshes.len(),
        vertices,
        triangles,
        joints: rig_anim.rig.joints.len(),
        clips: rig_anim.clips.len(),
        textures: material_map.len(),
        skin_path,
        mtl_path,
        anim_paths,
        max_bind_displacement,
        weighted_vertices,
    })
}

/// 递归发现 `assets/models` 下的 OBJ；应用 test_only / 禁名 / source 排除 /
/// 目录优先规则。
fn discover_models(root: &Path, include_test_only: bool) -> std::result::Result<Vec<DiscoveredObj>, LevelCompileError> {
    let mut out: Vec<DiscoveredObj> = Vec::new();
    if !root.is_dir() {
        return Ok(out);
    }
    walk_obj_dir(root, root, include_test_only, &mut out)?;

    // 同 id 去重：目录资产优先于平铺。
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut dedup: Vec<DiscoveredObj> = Vec::new();
    for d in out {
        if let Some(&idx) = by_id.get(&d.id) {
            if d.dir_asset && !dedup[idx].dir_asset {
                dedup[idx] = d;
            }
            // 否则保留先出现的（平铺优先于后到的平铺）。
        } else {
            by_id.insert(d.id.clone(), dedup.len());
            dedup.push(d);
        }
    }
    dedup.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(dedup)
}

fn walk_obj_dir(
    root: &Path,
    dir: &Path,
    include_test_only: bool,
    out: &mut Vec<DiscoveredObj>,
) -> std::result::Result<(), LevelCompileError> {
    let entries = std::fs::read_dir(dir).map_err(|e| {
        LevelCompileError::new(
            "LEVEL_MODEL_MISSING",
            format!("读目录 {} 失败: {e}", dir.display()),
        )
    })?;
    for ent in entries.flatten() {
        let path = ent.path();
        let name = ent.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            // 导入源副本目录不参与运行期模型计数（与闭包口径一致）。
            if name == "source" {
                continue;
            }
            walk_obj_dir(root, &path, include_test_only, out)?;
            continue;
        }
        let is_obj = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("obj"))
            .unwrap_or(false);
        if !is_obj {
            continue;
        }

        let rel = path
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| name.clone());

        // 禁名：路径任一段命中前缀（§4）。
        if !include_test_only && forbidden_name(&rel) {
            continue;
        }

        // asset.json：test_only / asset_id / files.obj|mesh.obj。
        let asset_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let asset_json = read_asset_json(asset_dir);
        let test_only = asset_json
            .as_ref()
            .and_then(|v| v.get("test_only").and_then(|t| t.as_bool()))
            .unwrap_or(false);
        if test_only && !include_test_only {
            continue;
        }

        let file_stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let parent_name = asset_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let dir_asset = parent_name != "models" && !parent_name.is_empty();

        // id：asset.json.asset_id > 目录名（目录式）> 文件主干（平铺）。
        let mut id = if dir_asset {
            parent_name.clone()
        } else {
            file_stem.clone()
        };
        if let Some(aid) = asset_json
            .as_ref()
            .and_then(|v| v.get("asset_id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            id = aid.to_string();
        }

        out.push(DiscoveredObj {
            id,
            obj_abs: path,
            source_rel: format!("assets/models/{rel}"),
            dir_asset,
        });
    }
    Ok(())
}

fn forbidden_name(rel_posix: &str) -> bool {
    const PREFIXES: [&str; 3] = ["unnamed_obj", "unnamed_glb", "p0i_obj_"];
    rel_posix.split('/').any(|part| {
        let lower = part.to_ascii_lowercase();
        PREFIXES.iter().any(|p| lower.starts_with(p))
    })
}

fn read_asset_json(dir: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(dir.join("asset.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// 在资产目录找 `<id>.glb`（或 asset.json 声明的 glb）。
fn find_sibling_glb(dir: &Path, id: &str) -> Option<PathBuf> {
    if let Some(v) = read_asset_json(dir) {
        for key in ["glb", "files", "mesh"] {
            // files/mesh 是对象时取其 glb 字段；顶层 glb 直接是字符串。
            if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                if s.to_ascii_lowercase().ends_with(".glb") {
                    let p = dir.join(s.rsplit(['/', '\\']).next().unwrap_or(s));
                    if p.is_file() {
                        return Some(p);
                    }
                }
            } else if let Some(obj) = v.get(key).and_then(|x| x.as_object()) {
                if let Some(s) = obj.get("glb").and_then(|x| x.as_str()) {
                    let p = dir.join(s.rsplit(['/', '\\']).next().unwrap_or(s));
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
    }
    let direct = dir.join(format!("{id}.glb"));
    if direct.is_file() {
        return Some(direct);
    }
    // 目录内唯一 glb（兼容文件名与 id 不同）。
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()).map(|x| x.eq_ignore_ascii_case("glb")).unwrap_or(false) {
                return Some(p);
            }
        }
    }
    None
}

/// 在资产目录找已烘焙 `<id>.bf`。
fn find_sibling_bf(dir: &Path, id: &str) -> Option<PathBuf> {
    let direct = dir.join(format!("{id}.bf"));
    if direct.is_file() {
        return Some(direct);
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()).map(|x| x.eq_ignore_ascii_case("bf")).unwrap_or(false) {
                return Some(p);
            }
        }
    }
    None
}

/// 从已烘焙 BF 提取几何（所有 Model 段合并重编码）、骨架与动画。
fn extract_from_bf(
    bf: &Path,
    id: &str,
) -> std::result::Result<(Vec<crate::import::CpuMesh>, Option<Rig>, Vec<AnimClip>), LevelCompileError> {
    let vol = BfVolume::open(bf.to_str().unwrap_or(""))
        .map_err(|e| LevelCompileError::new("LEVEL_MODEL_PARSE", format!("打开 BF {} 失败: {e}", bf.display())))?;

    let mut meshes = Vec::new();
    for (i, seg) in vol.segments.iter().enumerate() {
        if seg.kind_raw != 0 {
            continue;
        }
        let bytes = vol.segment_bytes(i).map_err(|e| {
            LevelCompileError::new("LEVEL_MODEL_PARSE", format!("BF 模型段 {i} CRC 失败: {e}"))
        })?;
        let mut decoded = decode_models(bytes).map_err(|e| {
            LevelCompileError::new("LEVEL_MODEL_PARSE", format!("BF 模型段 {i} 解码失败: {e}"))
        })?;
        meshes.append(&mut decoded);
    }

    // skin：优先 skin/<id>，否则取唯一/第一个 skin 段。
    let mut rig: Option<Rig> = None;
    let mut skin_names: Vec<&str> = Vec::new();
    for seg in &vol.segments {
        if seg.kind_raw == 3 && seg.name.starts_with("skin/") {
            skin_names.push(&seg.name);
        }
    }
    let chosen_skin = skin_names
        .iter()
        .find(|n| n.trim_start_matches("skin/") == id)
        .copied()
        .or_else(|| skin_names.first().copied());
    if let Some(name) = chosen_skin {
        if let Ok(bytes) = vol.segment_named(name) {
            rig = Some(decode_rig(bytes).map_err(|e| {
                LevelCompileError::new("LEVEL_MODEL_PARSE", format!("BF skin {name} 解码失败: {e}"))
            })?);
        }
    }

    // anim：按 anim/<group>/<clip> 收集；优先 group==id，否则唯一 group。
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for seg in &vol.segments {
        if seg.kind_raw == 3 && seg.name.starts_with("anim/") {
            let rest = seg.name.trim_start_matches("anim/");
            if let Some(slash) = rest.find('/') {
                let group = rest[..slash].to_string();
                groups.entry(group).or_default().push(seg.name.clone());
            }
        }
    }
    let chosen_group = if groups.contains_key(id) {
        Some(id.to_string())
    } else if groups.len() == 1 {
        groups.keys().next().cloned()
    } else {
        None
    };
    let mut clips = Vec::new();
    if let Some(group) = chosen_group {
        if let Some(names) = groups.get(&group) {
            for name in names {
                if let Ok(bytes) = vol.segment_named(name) {
                    if let Ok(mut cs) = decode_clips(bytes) {
                        clips.append(&mut cs);
                    }
                }
            }
        }
    }

    Ok((meshes, rig, clips))
}

/// 解析 MTL 的 `newmtl`/`Kd`（线性值，不做 sRGB 转换；运行时统一转）。
fn parse_mtl_kd(mtl: Option<&str>) -> HashMap<String, [f32; 3]> {
    let mut out = HashMap::new();
    let Some(text) = mtl else { return out };
    let mut cur = String::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(name) = t.strip_prefix("newmtl") {
            cur = name.trim().to_string();
        } else if let Some(rest) = t.strip_prefix("Kd") {
            if cur.is_empty() {
                continue;
            }
            let v: Vec<f32> = rest
                .split_whitespace()
                .filter_map(|x| x.parse::<f32>().ok())
                .collect();
            if v.len() >= 3 {
                out.insert(cur.clone(), [v[0], v[1], v[2]]);
            }
        }
    }
    out
}

/// 解析 MTL 的 `map_Kd`：材质名 → 贴图路径（原样，未解析成绝对路径）。
///
/// MTL 允许 `map_Kd -o 0 0 0 tex.png` 这类选项前缀，这里取**最后一个非选项 token**
/// 作为路径（与 Blender/Assimp 的常见写法一致）。
pub fn parse_mtl_map_kd(mtl: Option<&str>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(text) = mtl else { return out };
    let mut cur = String::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(name) = t.strip_prefix("newmtl") {
            cur = name.trim().to_string();
        } else if let Some(rest) = t.strip_prefix("map_Kd") {
            if cur.is_empty() {
                continue;
            }
            let path = rest
                .split_whitespace()
                .filter(|tok| !tok.starts_with('-'))
                .filter(|tok| tok.parse::<f32>().is_err())
                .last()
                .map(|s| s.trim_matches('"').to_string());
            if let Some(p) = path {
                if !p.is_empty() {
                    out.insert(cur.clone(), p);
                }
            }
        }
    }
    out
}

/// SHA-256 大写 HEX（无外部依赖，离线可编译）。
fn sha256_hex(data: &[u8]) -> String {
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
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut hh = h[7];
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

    h.iter().map(|x| format!("{x:08X}")).collect()
}

// ───────────────────────── 测试 ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::CpuMesh;
    use crate::rig::{AnimChannel, AnimPath, Interpolation, Joint};

    fn test_tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        // 临时产物统一落 E:（用户红线），测试结束清理。
        let base = Path::new("E:\\becf\\_tmp_level_test");
        let dir = base.join(format!("{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_mesh() -> CpuMesh {
        CpuMesh {
            name: "ocean".into(),
            material: "water".into(),
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
            indices: vec![0, 1, 2],
            skins: Vec::new(),
            extra_skin_sets: Vec::new(),
        }
    }

    fn write_obj_project(root: &Path) {
        let models = root.join("assets").join("models");
        std::fs::create_dir_all(&models).unwrap();
        std::fs::write(
            models.join("ocean.obj"),
            "o water\nusemtl water\nv 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n",
        )
        .unwrap();
        std::fs::write(models.join("ocean.mtl"), "newmtl water\nKd 0.1 0.2 0.3\n").unwrap();
        std::fs::create_dir_all(root.join("scenes")).unwrap();
        std::fs::write(root.join("scenes/plane.bscene"), "scene plane\n").unwrap();
    }

    #[test]
    fn level_compile_roundtrip_obj() {
        let tmp = test_tmp("roundtrip");
        write_obj_project(&tmp);
        let out = tmp.join("scenes").join("plane.level");

        let res = compile_level(&CompileRequest {
            project: tmp.clone(),
            scene_rel: "scenes/plane.bscene".into(),
            out: out.clone(),
            include_test_only: false,
            scene_override: None,
        })
        .unwrap();
        assert_eq!(res.models.len(), 1);
        assert_eq!(res.triangles, 1);
        assert!(res.bytes > 0);

        let f = LevelFile::open(&out).unwrap();
        assert_eq!(f.seg_count(), 4); // manifest/scene/model/mat
        assert!(f.has_segment("level/manifest"));
        assert!(f.has_segment("scene/plane"));
        assert!(f.has_segment("model/ocean"));
        assert!(f.has_segment("mat/ocean"));
        f.validate_manifest().unwrap();

        let manifest = f.manifest().unwrap();
        assert_eq!(manifest.name, "plane");
        assert_eq!(manifest.scene, "scenes/plane.bscene");
        assert_eq!(manifest.scene_segment, "scene/plane");
        assert_eq!(manifest.models[0].source_sha256.len(), 64);
        assert!(manifest.models[0].joints.is_none());

        let mat = f.mat("ocean").unwrap().unwrap();
        assert_eq!(mat.meshes[0].kd, [0.1, 0.2, 0.3]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// M-D 验收：OBJ 的 `map_Kd` → 复制 PNG + 内嵌 `Texture` 段 + manifest 引用 + mat.map_kd。
    #[test]
    fn level_compile_embeds_obj_map_kd_texture() {
        // 最小合法 1x1 RGBA PNG（不参与解码，只验证字节搬运与段/清单接线）。
        const PNG_1X1: [u8; 70] = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0xda, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x56, 0xc7,
            0x2f, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let tmp = test_tmp("map_kd");
        write_obj_project(&tmp);
        let models = tmp.join("assets").join("models");
        // 带 vt 的 OBJ + 引用贴图的 MTL（-o 选项前缀也要被跳过）。
        std::fs::write(
            models.join("ocean.obj"),
            "o water\nusemtl water\nv 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\n\
             f 1/1 2/2 3/3\n",
        )
        .unwrap();
        std::fs::write(
            models.join("ocean.mtl"),
            "newmtl water\nKd 0.1 0.2 0.3\nmap_Kd -o 0 0 0 floor.png\n",
        )
        .unwrap();
        std::fs::write(models.join("floor.png"), PNG_1X1).unwrap();
        let out = tmp.join("scenes").join("plane.level");

        compile_level(&CompileRequest {
            project: tmp.clone(),
            scene_rel: "scenes/plane.bscene".into(),
            out: out.clone(),
            include_test_only: false,
            scene_override: None,
        })
        .unwrap();

        // 1) 内嵌段：`tex/<id>/<file>` 必须存在，字节与源文件一致。
        let f = LevelFile::open(&out).unwrap();
        assert!(f.has_segment("tex/ocean/floor.png"), "缺内嵌 Texture 段");
        let bytes = f.segment_bytes("tex/ocean/floor.png").unwrap();
        assert_eq!(bytes, &PNG_1X1[..], "内嵌贴图字节必须与源 PNG 一致");
        // 2) manifest.textures 引用该段 + 记录 sha/bytes。
        let manifest = f.manifest().unwrap();
        let meta = manifest
            .textures
            .iter()
            .find(|t| t.file == "textures/ocean/floor.png")
            .expect("manifest.textures 缺条目");
        assert_eq!(meta.segment, "tex/ocean/floor.png");
        assert_eq!(meta.bytes, PNG_1X1.len() as u64);
        assert_eq!(meta.sha256.len(), 64);
        // 3) mat/<id> 的 LevelMatMesh 带上 map_kd（渲染侧按它取贴图）。
        let mat = f.mat("ocean").unwrap().unwrap();
        assert_eq!(mat.meshes[0].map_kd.as_deref(), Some("textures/ocean/floor.png"));
        // 4) `.level` 旁边落一份可检查副本。
        assert!(out
            .parent()
            .unwrap()
            .join("textures/ocean/floor.png")
            .is_file());
        f.validate_manifest().unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn level_rejects_corrupt_crc_and_bad_magic() {
        let tmp = test_tmp("crc");
        write_obj_project(&tmp);
        let out = tmp.join("plane.level");
        compile_level(&CompileRequest {
            project: tmp.clone(),
            scene_rel: "scenes/plane.bscene".into(),
            out: out.clone(),
            include_test_only: false,
            scene_override: None,
        })
        .unwrap();

        let mut bytes = std::fs::read(&out).unwrap();
        let data_off = 32 + 32 + "level/manifest".len();
        bytes[data_off] ^= 0xFF;
        let bad = tmp.join("bad.level");
        std::fs::write(&bad, bytes).unwrap();
        assert!(LevelFile::open(&bad).is_err());

        let mut magic_bad = std::fs::read(&out).unwrap();
        magic_bad[0..8].copy_from_slice(b"NOTLV000");
        let magic_path = tmp.join("magic.level");
        std::fs::write(&magic_path, magic_bad).unwrap();
        assert!(LevelFile::open(&magic_path).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn level_skin_anim_segments_complete() {
        // 合成骨架 + 单条动画，验证 SKN1/ANM1 段与清单 joints/clips 一致。
        let rig = Rig {
            joints: vec![Joint {
                name: "root".into(),
                parent: -1,
                ..Default::default()
            }],
        };
        let clip = AnimClip {
            name: "Idle".into(),
            duration: 1.5,
            channels: vec![AnimChannel {
                joint: 0,
                path: AnimPath::Translation,
                interpolation: Interpolation::Linear,
                times: vec![0.0, 1.0],
                values: vec![0.0, 0.0, 0.0, 0.0, 0.1, 0.0],
            }],
        };

        let mut w = LevelWriter::new();
        let manifest = LevelManifest {
            schema: LevelManifest::SCHEMA.into(),
            name: "rig".into(),
            scene: "scenes/rig.bscene".into(),
            scene_segment: "scene/rig".into(),
            models: vec![LevelModelMeta {
                id: "char".into(),
                segment: "char".into(),
                meshes: 1,
                vertices: 3,
                triangles: 1,
                bytes: 10,
                source: "assets/models/char/char.obj".into(),
                source_sha256: "A".repeat(64),
                joints: Some(1),
                clips: Some(vec![LevelClipMeta {
                    name: "Idle".into(),
                    duration: 1.5,
                }]),
                skin_segment: Some("skin/char".into()),
                anim_segments: vec!["anim/char/Idle".into()],
            }],
            totals: LevelTotals {
                models: 1,
                meshes: 1,
                vertices: 3,
                triangles: 1,
            },
            textures: Vec::new(),
            compiled_at: 0,
        };
        w.add_segment(
            LevelKind::Meta,
            "level/manifest",
            serde_json::to_vec(&manifest).unwrap(),
        );
        w.add_text(LevelKind::Text, "scene/rig", "scene rig\n");
        w.add_segment(LevelKind::Model, "model/char", encode_models(&[sample_mesh()]));
        w.add_segment(LevelKind::Anim, "skin/char", encode_rig(&rig));
        w.add_segment(
            LevelKind::Anim,
            "anim/char/Idle",
            encode_clips(std::slice::from_ref(&clip)),
        );

        let tmp = test_tmp("rig");
        let out = tmp.join("rig.level");
        w.write_atomic(&out).unwrap();

        let f = LevelFile::open(&out).unwrap();
        f.validate_manifest().unwrap();
        let decoded_rig = f.skin("char").unwrap().expect("skin 段");
        assert_eq!(decoded_rig.joints.len(), 1);
        let clips = f.clips("char").unwrap();
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].name, "Idle");
        assert!((clips[0].duration - 1.5).abs() < 1e-6);

        // 清单声明 joints 但缺 skin → 必须 LEVEL_INVALID。
        let mut bad_manifest = manifest.clone();
        bad_manifest.models[0].joints = Some(3);
        let mut w2 = LevelWriter::new();
        w2.add_segment(
            LevelKind::Meta,
            "level/manifest",
            serde_json::to_vec(&bad_manifest).unwrap(),
        );
        w2.add_text(LevelKind::Text, "scene/rig", "scene rig\n");
        w2.add_segment(LevelKind::Model, "model/char", encode_models(&[sample_mesh()]));
        let bad_path = tmp.join("bad.level");
        w2.write_atomic(&bad_path).unwrap();
        assert!(LevelFile::open(&bad_path)
            .unwrap()
            .validate_manifest()
            .is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn level_real_elaina_bf_skin_anim_extract() {
        // 真实魔女烘焙卷（若存在）：验证 skin/anim 提取与段齐全；
        // 不存在时跳过（CI/其他机器没有该大文件）。
        let candidates = [
            "E:\\becf\\docs\\验收\\elaina_apprentice_rig_test.bf",
            "E:\\becf\\docs\\port\\资产验收-20261211\\bake\\elaina_rig.bf",
        ];
        let Some(bf_path) = candidates.iter().map(Path::new).find(|p| p.is_file()) else {
            eprintln!("[level-test] 跳过 elaina 真实卷测试（文件不存在）");
            return;
        };
        let (meshes, rig, clips) = extract_from_bf(bf_path, "elaina").unwrap();
        assert!(!meshes.is_empty(), "elaina bf 应含模型段");
        let rig = rig.expect("elaina bf 应含 skin 段");
        assert!(rig.joints.len() > 0, "关节数应 > 0");
        assert!(!clips.is_empty(), "elaina bf 应含动画段");
        eprintln!(
            "[level-test] elaina: meshes={} joints={} clips={}",
            meshes.len(),
            rig.joints.len(),
            clips.len()
        );
    }

    #[test]
    fn sha256_known_vector() {
        // 空串的 SHA-256 标准值。
        assert_eq!(
            sha256_hex(b""),
            "E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855"
        );
    }

    #[test]
    fn real_fbx_level_acceptance_when_env_set() {
        let Ok(fbx) = std::env::var("BECF_FBX_ACCEPTANCE") else {
            eprintln!("[level-test] 跳过真实 FBX 烘焙（未设置 BECF_FBX_ACCEPTANCE）");
            return;
        };
        let out = PathBuf::from(
            std::env::var("BECF_LEVEL_OUT").expect("BECF_LEVEL_OUT must be set with BECF_FBX_ACCEPTANCE"),
        );
        let id = std::env::var("BECF_LEVEL_ID").unwrap_or_else(|_| "asset".into());
        let expect_clips = std::env::var("BECF_EXPECT_CLIPS")
            .map(|v| v == "1")
            .unwrap_or(false);

        let result = compile_fbx_level(&FbxLevelRequest {
            fbx: PathBuf::from(fbx),
            out: out.clone(),
            id: id.clone(),
        })
        .unwrap();
        eprintln!(
            "[FBX_LEVEL] id={} bytes={} meshes={} vertices={} triangles={} joints={} clips={} textures={} bind_disp={:.6} weighted={}",
            result.id,
            result.bytes,
            result.meshes,
            result.vertices,
            result.triangles,
            result.joints,
            result.clips,
            result.textures,
            result.max_bind_displacement,
            result.weighted_vertices
        );
        assert!(result.meshes > 0);
        assert!(result.joints > 0);
        assert!(result.weighted_vertices > 0);
        assert!(result.max_bind_displacement < 0.05);
        if expect_clips {
            assert!(result.clips > 0);
            assert!(!result.anim_paths.is_empty());
            for path in &result.anim_paths {
                assert!(path.is_file(), "missing ANM file {}", path.display());
            }
        }
        assert!(result.skin_path.is_file());
        assert!(result.mtl_path.is_file());

        let level = LevelFile::open(&out).unwrap();
        level.validate_manifest().unwrap();
        assert!(level.has_segment(&format!("skin/{id}")));

        let skin = level.skin(&id).unwrap().expect("SKN1 segment");
        assert!(skin.joints.iter().any(|j| j.ibm != crate::skin::identity4()));
        assert!(skin
            .joints
            .iter()
            .any(|j| j.translation != [0.0; 3] || j.rotation != [0.0, 0.0, 0.0, 1.0]));

        let mat_bytes = level
            .segment_bytes(&format!("mat/{id}"))
            .expect("mat segment");
        let mat: LevelMat = serde_json::from_slice(&mat_bytes).unwrap();
        assert!(mat.meshes.iter().any(|m| m.map_kd.is_some()));
        assert!(level
            .manifest()
            .unwrap()
            .textures
            .iter()
            .any(|t| t.file.starts_with("textures/")));

        for clip in level.clips(&id).unwrap() {
            assert!(!clip.channels.is_empty());
        }
    }
}
