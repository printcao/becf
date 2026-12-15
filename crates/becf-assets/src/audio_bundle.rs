//! 全部音频编译进**单个无扩展名文件 `assets`**（容器魔数 `BECFAST1`）。
//!
//! 设计口径（2026-12-13，用户硬要求：不是 `assets/` 文件夹，也不是散落 wav/bf）：
//!
//! ```text
//! 偏移      字段
//! 0         char[8]  magic = "BECFAST1"
//! 8         u32      version = 1
//! 12        u32      flags（保留，0）
//! 16        u32      clip_count
//! 20        u32      data_off（数据区起点，恒为 48，16B 对齐）
//! 24        u32      table_off（段表起点，16B 对齐）
//! 28        u32      table_len（entries + 表尾 CRC）
//! 32        u32      header_crc32（CRC32 覆盖字节 0..32）
//! 36        12B      reserved（0）
//! 48        数据区：每个 clip 一段，段间补 0 到 16B 对齐
//!           段 = 64B clip 头 + PCM s16le（interleaved）
//! table_off 段表：entries 连续排列，末尾 u32 table_crc32（覆盖全部 entries）
//! ```
//!
//! 段表 entry（小端，变长）：
//! ```text
//! u32 key_len + key UTF-8（主段键，形如 audio/<相对音频根路径>）
//! u32 id_len  + asset_id UTF-8（第二键；可为空串）
//! u64 offset（clip 头在文件中的绝对偏移）
//! u64 seg_len（64B 头 + PCM 字节数，不含段间对齐填充）
//! u32 crc32（覆盖整个段：64B 头 + PCM）
//! ```
//!
//! clip 头（64B，16B 对齐）：
//! ```text
//! 0   char[4] "AUDH"
//! 4   u8      version=1
//! 5   u8      codec_id（0=pcm_s16le 源 WAV，1=Opus，2=Vorbis）
//! 6   u16     channels
//! 8   u32     sample_rate
//! 12  u16     bits（统一 16）
//! 14  u8      looping
//! 15  u8      reserved=0
//! 16  u64     frames（每声道样本数）
//! 24  u32     duration_ms
//! 28  f32     volume（资产默认音量；场景组件音量仍在混音时叠加）
//! 32  u64     pcm_bytes
//! 40  char[16] codec_name（NUL 填充，如 "pcm_s16le"）
//! 56  u64     source_bytes（原始源文件字节数，仅审计用）
//! 64
//! ```
//!
//! 运行期 [`AudioBundle::lookup`] 同时接受：主段键、项目相对路径、去掉
//! `assets/`/`audio/` 前缀的相对路径、文件 stem、asset_id（大小写不敏感）。
//! 命中后直接把 s16le 转成 f32 片段，**运行时不再解码 wav/ogg/opus**。

use std::collections::HashMap;
use std::path::Path;

use crc32fast::Hasher;

use crate::audio::{decode_any_audio, DecodedAudio};

/// 容器魔数（8 字节）。
pub const BUNDLE_MAGIC: &[u8; 8] = b"BECFAST1";
/// 容器版本。
pub const BUNDLE_VERSION: u32 = 1;
/// 全局头长度（48B，本身 16B 对齐）。
pub const BUNDLE_HEADER_LEN: usize = 48;
/// clip 头长度（64B，16B 对齐）。
pub const CLIP_HEADER_LEN: usize = 64;
/// 段表尾部 CRC 长度。
pub const TABLE_CRC_LEN: usize = 4;
/// 数据区/段表对齐粒度。
pub const ALIGN: usize = 16;

/// 源编码 ID（仅记录打包前编码；落盘 PCM 恒为 s16le）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceCodec {
    Pcm = 0,
    Opus = 1,
    Vorbis = 2,
    Unknown = 255,
}

impl SourceCodec {
    pub fn from_audio(codec: u8) -> Self {
        match codec {
            crate::audio::AUDIO_CODEC_PCM => SourceCodec::Pcm,
            crate::audio::AUDIO_CODEC_OPUS => SourceCodec::Opus,
            crate::audio::AUDIO_CODEC_VORBIS => SourceCodec::Vorbis,
            _ => SourceCodec::Unknown,
        }
    }
    pub fn as_u8(self) -> u8 {
        self as u8
    }
    pub fn name(self) -> &'static str {
        match self {
            SourceCodec::Pcm => "pcm_s16le",
            SourceCodec::Opus => "opus",
            SourceCodec::Vorbis => "vorbis",
            SourceCodec::Unknown => "unknown",
        }
    }
}

/// 一个 clip 的打包输入。
#[derive(Debug, Clone)]
pub struct BundleInput {
    /// 项目相对路径（正斜杠），如 `assets/audio/sfx_shoot/sfx_shoot.wav`。
    pub project_rel: String,
    /// 资产 id（第二键）；`None` 时按 `<id>/<id>.<ext>` 目录约定或 stem 推导。
    pub asset_id: Option<String>,
    /// 资产默认循环（来自 asset.json importer.settings，可被 CLI 覆盖）。
    pub looping: bool,
    /// 资产默认音量（0..=4；场景组件音量仍会叠加）。
    pub volume: f32,
    /// 原始文件字节（wav/ogg/opus）。
    pub source: Vec<u8>,
}

impl BundleInput {
    pub fn new(project_rel: impl Into<String>, source: Vec<u8>) -> Self {
        BundleInput {
            project_rel: project_rel.into(),
            asset_id: None,
            looping: false,
            volume: 1.0,
            source,
        }
    }
}

/// 段表中一个 clip 的元数据（偏移指向文件内 clip 头）。
#[derive(Debug, Clone)]
pub struct ClipMeta {
    /// 主段键：`audio/<相对音频根路径>`。
    pub path_key: String,
    /// 第二键：asset_id（可能为空）。
    pub asset_id: String,
    pub codec: u8,
    pub codec_name: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits: u16,
    pub frames: u64,
    pub duration_ms: u32,
    pub looping: bool,
    pub volume: f32,
    pub pcm_bytes: u64,
    pub source_bytes: u64,
    /// clip 头绝对偏移。
    pub offset: u64,
    /// 64B 头 + PCM 长度（不含对齐填充）。
    pub seg_len: u64,
    /// 段 CRC32（头+PCM）。
    pub crc32: u32,
}

impl ClipMeta {
    /// 时长（秒，由 frames/sample_rate 计算）。
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frames as f64 / self.sample_rate as f64
        }
    }
}

/// 已打开的音频包（持有全部字节，按偏移切片，零拷贝取 PCM）。
#[derive(Debug)]
pub struct AudioBundle {
    data: Vec<u8>,
    clips: Vec<ClipMeta>,
    /// 归一化别名（主段键/项目相对路径/stem/asset_id）→ clips 下标。
    index: HashMap<String, usize>,
}

impl AudioBundle {
    /// 解析并校验整个容器（magic/版本/头 CRC/段表 CRC/每段 CRC/边界）。
    pub fn open(bytes: Vec<u8>) -> Result<Self, String> {
        if bytes.len() < BUNDLE_HEADER_LEN {
            return Err(format!(
                "音频包太短：{} < {BUNDLE_HEADER_LEN}",
                bytes.len()
            ));
        }
        if &bytes[0..8] != BUNDLE_MAGIC {
            return Err(format!(
                "音频包魔数不符：{:02X?}（应为 BECFAST1）",
                &bytes[0..8]
            ));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != BUNDLE_VERSION {
            return Err(format!("音频包版本 {version} 不受支持（当前 {BUNDLE_VERSION}）"));
        }
        let count = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        let data_off = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
        let table_off = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize;
        let table_len = u32::from_le_bytes(bytes[28..32].try_into().unwrap()) as usize;
        let header_crc = u32::from_le_bytes(bytes[32..36].try_into().unwrap());

        // 头 CRC 覆盖 0..32（不含 CRC 自身与保留区）。
        let mut h = Hasher::new();
        h.update(&bytes[0..32]);
        if h.finalize() != header_crc {
            return Err("音频包头 CRC32 校验失败（文件损坏或被截断）".into());
        }
        if data_off != BUNDLE_HEADER_LEN {
            return Err(format!("data_off={data_off} 非法（应为 {BUNDLE_HEADER_LEN}）"));
        }
        if table_off < data_off || table_off > bytes.len() {
            return Err(format!("table_off={table_off} 越界（文件 {}B）", bytes.len()));
        }
        let table_end = table_off
            .checked_add(table_len)
            .ok_or_else(|| "table_len 溢出".to_string())?;
        if table_end > bytes.len() {
            return Err(format!(
                "段表越界：table_off={table_off} table_len={table_len} 文件 {}B（可能被截断）",
                bytes.len()
            ));
        }
        if table_len < TABLE_CRC_LEN {
            return Err("段表长度不足（缺 CRC）".into());
        }

        // 段表 CRC：覆盖 entries（table_off .. table_end-4）。
        let entries_end = table_end - TABLE_CRC_LEN;
        let mut t = Hasher::new();
        t.update(&bytes[table_off..entries_end]);
        let table_crc = u32::from_le_bytes(bytes[entries_end..table_end].try_into().unwrap());
        if t.finalize() != table_crc {
            return Err("段表 CRC32 校验失败（段表损坏或被截断）".into());
        }

        // 解析 entries。
        let mut clips = Vec::with_capacity(count);
        let mut p = table_off;
        for i in 0..count {
            let (key, np) = read_lp_str(&bytes, p, "段键", i)?;
            p = np;
            let (asset_id, np) = read_lp_str(&bytes, p, "asset_id", i)?;
            p = np;
            let offset = read_u64(&bytes, p, "offset", i)?;
            p += 8;
            let seg_len = read_u64(&bytes, p, "seg_len", i)?;
            p += 8;
            let crc32 = read_u32(&bytes, p, "crc", i)?;
            p += 4;

            let off = offset as usize;
            let len = seg_len as usize;
            if off.checked_add(len).map(|e| e > bytes.len()).unwrap_or(true) {
                return Err(format!(
                    "clip[{i}]「{key}」数据越界：offset={off} len={len} 文件 {}B（截断）",
                    bytes.len()
                ));
            }
            if off % ALIGN != 0 {
                return Err(format!("clip[{i}]「{key}」offset={off} 未按 {ALIGN}B 对齐"));
            }
            if len < CLIP_HEADER_LEN {
                return Err(format!("clip[{i}]「{key}」段长 {len} < 头 {CLIP_HEADER_LEN}"));
            }
            // 段 CRC（头+PCM）。
            let mut c = Hasher::new();
            c.update(&bytes[off..off + len]);
            let actual_crc = c.finalize();
            if actual_crc != crc32 {
                return Err(format!(
                    "clip[{i}]「{key}」CRC32 不符（期望 {crc32:08x}，实际 {actual_crc:08x}；数据损坏）"
                ));
            }
            let hb = &bytes[off..off + CLIP_HEADER_LEN];
            if &hb[0..4] != b"AUDH" {
                return Err(format!("clip[{i}]「{key}」clip 头魔数不符（应为 AUDH）"));
            }
            if hb[4] != 1 {
                return Err(format!("clip[{i}]「{key}」clip 头版本 {} 不受支持", hb[4]));
            }
            let codec = hb[5];
            let channels = u16::from_le_bytes([hb[6], hb[7]]);
            let sample_rate = u32::from_le_bytes([hb[8], hb[9], hb[10], hb[11]]);
            let bits = u16::from_le_bytes([hb[12], hb[13]]);
            let looping = hb[14] != 0;
            let frames = u64::from_le_bytes(hb[16..24].try_into().unwrap());
            let duration_ms = u32::from_le_bytes(hb[24..28].try_into().unwrap());
            let volume = f32::from_le_bytes(hb[28..32].try_into().unwrap());
            let pcm_bytes = u64::from_le_bytes(hb[32..40].try_into().unwrap());
            let codec_name = String::from_utf8_lossy(&hb[40..56])
                .trim_end_matches('\0')
                .to_string();
            let source_bytes = u64::from_le_bytes(hb[56..64].try_into().unwrap());

            if channels == 0 || sample_rate == 0 {
                return Err(format!("clip[{i}]「{key}」ch={channels} sr={sample_rate} 非法"));
            }
            if bits != 16 {
                return Err(format!("clip[{i}]「{key}」bits={bits}（bundle 只存 s16le=16）"));
            }
            if pcm_bytes as usize + CLIP_HEADER_LEN != len {
                return Err(format!(
                    "clip[{i}]「{key}」pcm_bytes={pcm_bytes} 与 seg_len={len} 不一致"
                ));
            }
            let expect_ms = if sample_rate > 0 {
                ((frames as f64) * 1000.0 / sample_rate as f64).round() as u32
            } else {
                0
            };
            if duration_ms != expect_ms {
                return Err(format!(
                    "clip[{i}]「{key}」duration_ms={duration_ms} 与 frames/sr 推算 {expect_ms} 不符"
                ));
            }

            clips.push(ClipMeta {
                path_key: key,
                asset_id,
                codec,
                codec_name,
                channels,
                sample_rate,
                bits,
                frames,
                duration_ms,
                looping,
                volume,
                pcm_bytes,
                source_bytes,
                offset,
                seg_len,
                crc32,
            });
        }
        if p != entries_end {
            let leftover = entries_end - p;
            return Err(format!(
                "段表解析后剩余 {leftover} 字节（entries 长度与 count 不符）"
            ));
        }

        let mut index = HashMap::new();
        for (i, m) in clips.iter().enumerate() {
            for alias in path_aliases(&m.path_key, &m.asset_id) {
                let k = normalize_key(&alias);
                index.entry(k).or_insert(i);
            }
            if !m.asset_id.is_empty() {
                index
                    .entry(normalize_key(&m.asset_id))
                    .or_insert(i);
            }
        }

        Ok(AudioBundle { data: bytes, clips, index })
    }

    pub fn clips(&self) -> &[ClipMeta] {
        &self.clips
    }

    /// 按任意查询串（主段键 / 项目相对路径 / 去前缀路径 / stem / asset_id）找下标。
    pub fn resolve_index(&self, query: &str) -> Option<usize> {
        for cand in query_candidates(query) {
            if let Some(i) = self.index.get(&cand) {
                return Some(*i);
            }
        }
        None
    }

    pub fn meta(&self, i: usize) -> &ClipMeta {
        &self.clips[i]
    }

    /// 取某 clip 的 s16le PCM 字节（零拷贝切片）。
    pub fn pcm_bytes(&self, i: usize) -> &[u8] {
        let m = &self.clips[i];
        let start = m.offset as usize + CLIP_HEADER_LEN;
        let end = start + m.pcm_bytes as usize;
        &self.data[start..end]
    }

    /// 命中后直接转 f32 片段（运行期不再解码）。
    pub fn clip_f32(&self, i: usize) -> Result<DecodedAudio, String> {
        let m = &self.clips[i];
        let pcm = self.pcm_bytes(i);
        DecodedAudio::from_pcm_s16le(
            pcm,
            m.channels,
            m.sample_rate,
            m.frames,
            m.codec,
        )
    }

    /// 一步查询：返回元数据 + PCM 字节。
    pub fn lookup(&self, query: &str) -> Option<(&ClipMeta, &[u8])> {
        let i = self.resolve_index(query)?;
        let pcm = self.pcm_bytes(i);
        Some((&self.clips[i], pcm))
    }
}

fn read_u32(b: &[u8], p: usize, field: &str, i: usize) -> Result<u32, String> {
    b.get(p..p + 4)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| format!("clip[{i}] 段表 {field} 越界/截断"))
}

fn read_u64(b: &[u8], p: usize, field: &str, i: usize) -> Result<u64, String> {
    b.get(p..p + 8)
        .and_then(|s| s.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or_else(|| format!("clip[{i}] 段表 {field} 越界/截断"))
}

fn read_lp_str(b: &[u8], p: usize, field: &str, i: usize) -> Result<(String, usize), String> {
    let len = read_u32(b, p, &format!("{field}_len"), i)? as usize;
    let start = p + 4;
    let end = start + len;
    let raw = b
        .get(start..end)
        .ok_or_else(|| format!("clip[{i}] 段表 {field} 字符串越界/截断"))?;
    let s = String::from_utf8(raw.to_vec())
        .map_err(|e| format!("clip[{i}] {field} 不是 UTF-8：{e}"))?;
    Ok((s, end))
}

/// 归一化键：反斜杠→正斜杠、去 `./`、小写（Windows 路径大小写不敏感）。
pub fn normalize_key(s: &str) -> String {
    let mut s = s.replace('\\', "/");
    while s.starts_with("./") {
        s = s[2..].to_string();
    }
    s.to_ascii_lowercase()
}

/// 从项目相对路径推导音频根相对路径：
/// `assets/audio/sfx_shoot/sfx_shoot.wav` → `sfx_shoot/sfx_shoot.wav`。
pub fn audio_relative(project_rel: &str) -> String {
    let p = project_rel.replace('\\', "/");
    let lower = p.to_ascii_lowercase();
    if lower.starts_with("assets/audio/") {
        return p["assets/audio/".len()..].to_string();
    }
    if lower.starts_with("audio/") {
        return p["audio/".len()..].to_string();
    }
    p
}

/// 推导 asset_id：`<id>/<id>.<ext>` 布局取目录名；否则取文件 stem。
pub fn derive_asset_id(project_rel: &str) -> String {
    let p = project_rel.replace('\\', "/");
    let path = Path::new(&p);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("audio")
        .to_string();
    if let Some(parent) = path.parent().and_then(|d| d.file_name()) {
        let parent = parent.to_string_lossy();
        if parent.eq_ignore_ascii_case(&stem) {
            return parent.to_string();
        }
    }
    stem
}

/// 一个 clip 写入索引的全部别名（主段键 + 项目相对路径 + 去前缀形式 + stem）。
fn path_aliases(path_key: &str, asset_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    out.push(path_key.to_string());
    // path_key 形如 audio/<audio_rel>；同时登记不带 audio/ 前缀的相对路径。
    if let Some(rel) = path_key.strip_prefix("audio/") {
        out.push(rel.to_string());
    }
    if !asset_id.is_empty() {
        out.push(asset_id.to_string());
    }
    // stem（最后一段去扩展名；注意不能用 rsplit('.').next()，那会取到扩展名）。
    if let Some(stem) = Path::new(&path_key)
        .file_stem()
        .and_then(|s| s.to_str())
    {
        if !stem.is_empty() {
            out.push(stem.to_string());
        }
    }
    out
}

/// 运行期查询串的候选键（与写入侧别名对称）。
pub fn query_candidates(query: &str) -> Vec<String> {
    let q = normalize_key(query);
    let mut out = vec![q.clone()];
    // 去掉开头的 assets/ 与 audio/ 前缀，得到音频根相对形式。
    let mut cur = q.as_str();
    loop {
        if let Some(r) = cur.strip_prefix("assets/") {
            cur = r;
            out.push(cur.to_string());
        } else if let Some(r) = cur.strip_prefix("audio/") {
            cur = r;
            out.push(cur.to_string());
        } else {
            break;
        }
    }
    // 补 audio/ 前缀形式（查询可能只给了相对音频根的路径）。
    if !q.starts_with("audio/") {
        out.push(format!("audio/{q}"));
    }
    // stem（最后一段去扩展名；不能用 rsplit('.').next()，那会取到扩展名）。
    if let Some(stem) = Path::new(q.as_str())
        .file_stem()
        .and_then(|s| s.to_str())
    {
        if !stem.is_empty() {
            out.push(stem.to_string());
        }
    }
    out
}

/// 编码全部输入为 BECFAST1 字节。任一文件解码失败即整体 Err（不静默跳过）。
pub fn encode_bundle(inputs: &[BundleInput]) -> Result<Vec<u8>, String> {
    if inputs.is_empty() {
        return Err("没有任何音频可打包（拒绝生成空 bundle）".into());
    }

    // 先全部解码 + 组段，避免写了一半才发现坏文件。
    struct Prepared {
        path_key: String,
        asset_id: String,
        header: [u8; CLIP_HEADER_LEN],
        pcm: Vec<u8>,
        seg_len: usize,
        crc: u32,
    }
    let mut prepared: Vec<Prepared> = Vec::with_capacity(inputs.len());

    for (i, inp) in inputs.iter().enumerate() {
        let decoded = decode_any_audio(&inp.source).map_err(|e| {
            format!("音频[{i}] {} 解码失败：{e}", inp.project_rel)
        })?;
        if decoded.frames == 0 || decoded.samples.is_empty() {
            return Err(format!(
                "音频[{i}] {} 解码得到 0 样本，拒绝打包",
                inp.project_rel
            ));
        }
        let pcm = decoded.to_pcm_s16le();
        let audio_rel = audio_relative(&inp.project_rel);
        let path_key = format!("audio/{audio_rel}");
        let asset_id = inp
            .asset_id
            .clone()
            .unwrap_or_else(|| derive_asset_id(&inp.project_rel));
        let codec = SourceCodec::from_audio(decoded.codec);
        let duration_ms = ((decoded.frames as f64) * 1000.0
            / decoded.sample_rate.max(1) as f64)
            .round() as u32;

        let mut h = [0u8; CLIP_HEADER_LEN];
        h[0..4].copy_from_slice(b"AUDH");
        h[4] = 1;
        h[5] = codec.as_u8();
        h[6..8].copy_from_slice(&decoded.channels.to_le_bytes());
        h[8..12].copy_from_slice(&decoded.sample_rate.to_le_bytes());
        h[12..14].copy_from_slice(&16u16.to_le_bytes());
        h[14] = if inp.looping { 1 } else { 0 };
        h[15] = 0;
        h[16..24].copy_from_slice(&decoded.frames.to_le_bytes());
        h[24..28].copy_from_slice(&duration_ms.to_le_bytes());
        h[28..32].copy_from_slice(&inp.volume.clamp(0.0, 4.0).to_le_bytes());
        h[32..40].copy_from_slice(&(pcm.len() as u64).to_le_bytes());
        let name = codec.name();
        let nb = name.as_bytes();
        h[40..40 + nb.len()].copy_from_slice(nb);
        h[56..64].copy_from_slice(&(inp.source.len() as u64).to_le_bytes());

        let mut crc = Hasher::new();
        crc.update(&h);
        crc.update(&pcm);
        let crc32 = crc.finalize();

        prepared.push(Prepared {
            path_key,
            asset_id,
            header: h,
            seg_len: CLIP_HEADER_LEN + pcm.len(),
            pcm,
            crc: crc32,
        });
    }

    // 数据区：每段 16B 对齐。
    let mut data: Vec<u8> = Vec::new();
    data.resize(BUNDLE_HEADER_LEN, 0);
    let mut offsets: Vec<u64> = Vec::with_capacity(prepared.len());
    for p in &prepared {
        let off = data.len();
        debug_assert_eq!(off % ALIGN, 0);
        offsets.push(off as u64);
        data.extend_from_slice(&p.header);
        data.extend_from_slice(&p.pcm);
        let padded = (p.seg_len + ALIGN - 1) & !(ALIGN - 1);
        data.resize(off + padded, 0);
    }
    let table_off = data.len();

    // 段表 entries。
    let mut entries: Vec<u8> = Vec::new();
    for (i, p) in prepared.iter().enumerate() {
        let key = p.path_key.as_bytes();
        let id = p.asset_id.as_bytes();
        entries.extend_from_slice(&(key.len() as u32).to_le_bytes());
        entries.extend_from_slice(key);
        entries.extend_from_slice(&(id.len() as u32).to_le_bytes());
        entries.extend_from_slice(id);
        entries.extend_from_slice(&offsets[i].to_le_bytes());
        entries.extend_from_slice(&(p.seg_len as u64).to_le_bytes());
        entries.extend_from_slice(&p.crc.to_le_bytes());
    }
    let mut table_hasher = Hasher::new();
    table_hasher.update(&entries);
    let table_crc = table_hasher.finalize();
    let table_len = entries.len() + TABLE_CRC_LEN;

    // 全局头（CRC 覆盖 0..32，36..48 保留为 0）。
    let mut header = [0u8; BUNDLE_HEADER_LEN];
    header[0..8].copy_from_slice(BUNDLE_MAGIC);
    header[8..12].copy_from_slice(&BUNDLE_VERSION.to_le_bytes());
    header[12..16].copy_from_slice(&0u32.to_le_bytes());
    header[16..20].copy_from_slice(&(prepared.len() as u32).to_le_bytes());
    header[20..24].copy_from_slice(&(BUNDLE_HEADER_LEN as u32).to_le_bytes());
    header[24..28].copy_from_slice(&(table_off as u32).to_le_bytes());
    header[28..32].copy_from_slice(&(table_len as u32).to_le_bytes());
    let mut hc = Hasher::new();
    hc.update(&header[0..32]);
    let header_crc = hc.finalize();
    header[32..36].copy_from_slice(&header_crc.to_le_bytes());

    let mut out = Vec::with_capacity(table_off + table_len);
    out.extend_from_slice(&header);
    // data 前 BUNDLE_HEADER_LEN 字节是占位零，跳过（已由 header 覆盖）。
    out.extend_from_slice(&data[BUNDLE_HEADER_LEN..]);
    out.extend_from_slice(&entries);
    out.extend_from_slice(&table_crc.to_le_bytes());
    Ok(out)
}

/// 便捷：从项目根 + 项目相对路径列表打包（CLI 用）。
pub fn encode_project_files(
    project_root: &Path,
    files: &[BundleInput],
) -> Result<Vec<u8>, String> {
    let mut with_bytes = Vec::with_capacity(files.len());
    for f in files {
        // Path::join 在 Windows 上直接接受正斜杠。
        let abs = project_root.join(&f.project_rel);
        let bytes = std::fs::read(&abs)
            .map_err(|e| format!("读取 {} 失败: {e}", abs.display()))?;
        let mut f = f.clone();
        f.source = bytes;
        with_bytes.push(f);
    }
    encode_bundle(&with_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成 0.1s 440Hz 单声道 16bit WAV。
    fn tone_wav(sr: u32, ms: u32, amp: f32) -> Vec<u8> {
        let frames = (sr as f32 * ms as f32 / 1000.0) as usize;
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / sr as f32;
            let s = if (t * 440.0).fract() < 0.5 { amp } else { -amp };
            pcm.extend_from_slice(&((s * 32767.0) as i16).to_le_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + pcm.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&sr.to_le_bytes());
        out.extend_from_slice(&(sr * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        out.extend_from_slice(&pcm);
        out
    }

    fn sample_input(rel: &str, id: Option<&str>, loop_: bool, vol: f32) -> BundleInput {
        let mut b = BundleInput::new(rel, tone_wav(48_000, 100, 0.5));
        b.asset_id = id.map(|s| s.to_string());
        b.looping = loop_;
        b.volume = vol;
        b
    }

    #[test]
    fn encode_open_roundtrip_and_dual_keys() {
        let inputs = vec![
            sample_input("assets/audio/sfx_shoot/sfx_shoot.wav", Some("sfx_shoot"), false, 0.5),
            sample_input("assets/audio/beep.wav", None, true, 0.8),
        ];
        let bytes = encode_bundle(&inputs).unwrap();
        assert_eq!(&bytes[0..8], BUNDLE_MAGIC);
        let bundle = AudioBundle::open(bytes.clone()).unwrap();
        assert_eq!(bundle.clips().len(), 2);

        let c0 = &bundle.clips()[0];
        assert_eq!(c0.path_key, "audio/sfx_shoot/sfx_shoot.wav");
        assert_eq!(c0.asset_id, "sfx_shoot");
        assert_eq!(c0.channels, 1);
        assert_eq!(c0.sample_rate, 48_000);
        assert_eq!(c0.bits, 16);
        assert_eq!(c0.frames, 4800);
        assert_eq!(c0.duration_ms, 100);
        assert!(!c0.looping);
        assert!((c0.volume - 0.5).abs() < 1e-6);
        assert_eq!(c0.codec_name, "pcm_s16le");
        assert_eq!(c0.pcm_bytes, 4800 * 2);
        assert_eq!(c0.offset % ALIGN as u64, 0);

        // 双键 + 多种查询形式。
        for q in [
            "audio/sfx_shoot/sfx_shoot.wav",
            "assets/audio/sfx_shoot/sfx_shoot.wav",
            "audio/sfx_shoot/sfx_shoot.wav",
            "sfx_shoot/sfx_shoot.wav",
            "sfx_shoot",
            "SFX_SHOOT",
            "sfx_shoot.wav",
        ] {
            let (m, pcm) = bundle.lookup(q).unwrap_or_else(|| panic!("应命中 {q}"));
            assert_eq!(m.asset_id, "sfx_shoot", "query={q}");
            assert_eq!(pcm.len(), 4800 * 2);
        }

        // 第二个 clip：无显式 id，按 stem 推导；循环/音量保留。
        let c1 = &bundle.clips()[1];
        assert_eq!(c1.asset_id, "beep");
        assert!(c1.looping);
        assert!((c1.volume - 0.8).abs() < 1e-6);
        assert!(bundle.resolve_index("beep").is_some());

        // 不存在的查询（含同目录不同文件名）不得模糊命中。
        assert!(bundle.resolve_index("assets/audio/missing.wav").is_none());
        assert!(bundle.resolve_index("sfx_shoot/other.wav").is_none());
        assert!(bundle.resolve_index("nope").is_none());

        // PCM 能还原成 f32。
        let clip = bundle.clip_f32(0).unwrap();
        assert_eq!(clip.frames, 4800);
        assert!(clip.peak > 0.4);
    }

    #[test]
    fn truncation_and_crc_are_rejected() {
        let bytes = encode_bundle(&[sample_input(
            "assets/audio/x/x.wav",
            Some("x"),
            false,
            1.0,
        )])
        .unwrap();

        // 截断最后一字节 → 段 CRC/边界或表 CRC 失败。
        assert!(AudioBundle::open(bytes[..bytes.len() - 1].to_vec()).is_err());
        // 截断头部。
        assert!(AudioBundle::open(bytes[..20].to_vec()).is_err());
        // 魔数错误。
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert!(AudioBundle::open(bad).is_err());

        // 翻转 PCM 数据字节（位于 clip 头之后）→ 段 CRC 失败。
        let mut corrupt = bytes.clone();
        let off = u32::from_le_bytes(corrupt[20..24].try_into().unwrap()) as usize;
        corrupt[off + CLIP_HEADER_LEN + 10] ^= 0xFF;
        let err = AudioBundle::open(corrupt).unwrap_err();
        assert!(err.contains("CRC"), "应报 CRC：{err}");
    }

    #[test]
    fn empty_input_rejected() {
        assert!(encode_bundle(&[]).is_err());
    }

    #[test]
    fn audio_relative_and_id_derivation() {
        assert_eq!(
            audio_relative("assets/audio/sfx_shoot/sfx_shoot.wav"),
            "sfx_shoot/sfx_shoot.wav"
        );
        assert_eq!(audio_relative("audio/beep.wav"), "beep.wav");
        assert_eq!(derive_asset_id("assets/audio/sfx_shoot/sfx_shoot.wav"), "sfx_shoot");
        assert_eq!(derive_asset_id("assets/audio/ambience/rain.ogg"), "rain");
    }
}
