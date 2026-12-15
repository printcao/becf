//! 音频资产层：Ogg/Opus 解码 + `.bf` 音频段编解码（唯一实现，引擎与烘焙工具共用）。
//!
//! 背景（2026-12-11 实测）：源 `refs\engine-main\assets\audio` 的 195 个 `.ogg`
//! **全部是 Ogg/Opus**（首包 `OpusHead`，RFC 7845），不是 Vorbis。因此解码器用
//! `opus-pure`（纯 Rust、零依赖），而不是 `lewton`（Vorbis 专用，实测直接报
//! `BadHeader(NotVorbisHeader)`）。
//!
//! 段格式（`SegKind::Audio`，`AUD1`）：
//! ```text
//! off  size  字段
//! 0    4     magic "AUD1"
//! 4    1     version = 1
//! 5    1     codec  1=Ogg/Opus（当前唯一）
//! 6    1     channels
//! 7    1     reserved = 0
//! 8    2     pre_skip（u16 LE）
//! 10   4     input_sample_rate（u32 LE，源头里声明的原始采样率）
//! 14   8     frames（u64 LE，48 kHz 每声道有效样本数，已扣 pre_skip、已按 granule 截断）
//! 22   4     packets（u32 LE，Opus 包数）
//! 26   4     payload_len（u32 LE）
//! 30   n     payload：**原始 Ogg 字节**（无损，运行期用同一解码器解）
//! ```
//! 存压缩字节而不是解成 PCM：省 10 倍体积，且烘焙阶段已经完整解码校验过，
//! 不可能"存了个坏文件还以为成功"。

use std::io::Cursor;

/// 段头魔数。
pub const AUDIO_SEG_MAGIC: &[u8; 4] = b"AUD1";
/// 当前段版本。
pub const AUDIO_SEG_VERSION: u8 = 1;
/// 编码 ID：Ogg/Opus。
pub const AUDIO_CODEC_OPUS: u8 = 1;
/// 编码 ID：Ogg/Vorbis（源资产里有 1 个真 Vorbis，必须支持）。
pub const AUDIO_CODEC_VORBIS: u8 = 2;
/// 编码 ID：WAV/PCM（打包进 `BECFAST1` 时统一转成 s16le，此 ID 仅记录源编码）。
pub const AUDIO_CODEC_PCM: u8 = 0;
/// 段头固定长度。
pub const AUDIO_HEADER_LEN: usize = 30;

/// 解码结果（f32 interleaved）。
#[derive(Clone)]
pub struct DecodedAudio {
    /// 编码：`AUDIO_CODEC_OPUS` / `AUDIO_CODEC_VORBIS`。
    pub codec: u8,
    /// 解码输出采样率（Opus 恒 48 kHz；Vorbis 为流内原生采样率）。
    pub sample_rate: u32,
    pub channels: u16,
    pub source_rate: u32,
    pub pre_skip: u16,
    pub frames: u64,
    pub granule_frames: Option<u64>,
    pub packets: u32,
    pub peak: f32,
    pub rms: f32,
    pub samples: Vec<f32>,
}

impl DecodedAudio {
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frames as f64 / self.sample_rate as f64
        }
    }
}

/// 按首包标识分派：`OpusHead` → opus-pure；`\x01vorbis` → lewton。
/// 其它编码明确报错，绝不返回静音。
pub fn decode_ogg_bytes(bytes: &[u8]) -> Result<DecodedAudio, String> {
    if bytes.len() < 28 || &bytes[..4] != b"OggS" {
        return Err("不是 Ogg 容器（缺 OggS 魔数）".into());
    }
    // 首包载荷起点：27 字节页头 + 段表长度
    let segs = *bytes.get(26).ok_or("Ogg 页头不完整")? as usize;
    let payload = 27 + segs;
    let id = bytes.get(payload..payload + 8).unwrap_or(&[]);
    if id.starts_with(b"OpusHead") {
        decode_opus(bytes)
    } else if id.starts_with(b"\x01vorbis") {
        decode_vorbis(bytes)
    } else {
        Err(format!(
            "未知 Ogg 编码（首包标识 {:02X?}）：只接 Opus/Vorbis",
            id
        ))
    }
}

/// 统一音频分派：RIFF/WAVE → WAV；OggS → Opus/Vorbis；其它明确报错（绝不返回静音）。
///
/// 打包期 `bundle-audio` 与运行期旧路径都走这里，避免"工具能解、引擎不能解"的漂移。
pub fn decode_any_audio(bytes: &[u8]) -> Result<DecodedAudio, String> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return decode_wav_bytes(bytes);
    }
    if bytes.len() >= 4 && &bytes[0..4] == b"OggS" {
        return decode_ogg_bytes(bytes);
    }
    Err(format!(
        "无法识别的音频容器（前 12 字节 {:02X?}）：只支持 WAV/PCM 与 Ogg(Opus/Vorbis)",
        bytes.get(0..12).unwrap_or(&[])
    ))
}

/// 最小 WAV 解码：PCM u8 / PCM i16 / IEEE float32。
///
/// 不支持的编码（24/32bit PCM、EXTENSIBLE）返回 Err 并说明原因，**不当静音**。
/// 与引擎旧实现同源（2026-12-13 下沉到 becf-assets，供打包器与运行期共用）。
pub fn decode_wav_bytes(bytes: &[u8]) -> Result<DecodedAudio, String> {
    if bytes.len() < 44 {
        return Err("WAV 太短（<44 字节）".to_string());
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("不是 RIFF/WAVE".to_string());
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    let mut data: Option<&[u8]> = None;
    while pos + 8 <= bytes.len() {
        let id = [bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let body = pos + 8;
        let end = body.saturating_add(size).min(bytes.len());
        if &id == b"fmt " && end >= body + 16 {
            let format = u16::from_le_bytes([bytes[body], bytes[body + 1]]);
            let channels = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
            let rate = u32::from_le_bytes([
                bytes[body + 4],
                bytes[body + 5],
                bytes[body + 6],
                bytes[body + 7],
            ]);
            let bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
            fmt = Some((format, channels, rate, bits));
        } else if &id == b"data" {
            data = Some(&bytes[body..end]);
        }
        pos = end + (size & 1);
    }
    let (format, channels, rate, bits) = fmt.ok_or_else(|| "WAV 缺 fmt 块".to_string())?;
    let data = data.ok_or_else(|| "WAV 缺 data 块".to_string())?;
    if channels == 0 || rate == 0 {
        return Err(format!("WAV 参数非法 ch={channels} sr={rate}"));
    }
    let ch = channels as usize;
    let mut samples: Vec<f32> = Vec::new();
    match (format, bits) {
        (1, 8) => {
            for b in data {
                samples.push((*b as f32 - 128.0) / 128.0);
            }
        }
        (1, 16) => {
            for c in data.chunks_exact(2) {
                let v = i16::from_le_bytes([c[0], c[1]]);
                samples.push(v as f32 / 32768.0);
            }
        }
        (3, 32) => {
            for c in data.chunks_exact(4) {
                let v = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                samples.push(v.clamp(-1.0, 1.0));
            }
        }
        (f, b) => {
            return Err(format!(
                "WAV 不支持的编码 format={f} bits={b}（支持 PCM8/PCM16/F32）"
            ))
        }
    }
    if samples.is_empty() {
        return Err("WAV data 为空".to_string());
    }
    let frames = (samples.len() / ch) as u64;
    let (peak, rms) = peak_rms(&samples);
    Ok(DecodedAudio {
        codec: AUDIO_CODEC_PCM,
        sample_rate: rate,
        channels,
        source_rate: rate,
        pre_skip: 0,
        frames,
        granule_frames: Some(frames),
        packets: 1,
        peak,
        rms,
        samples,
    })
}

impl DecodedAudio {
    /// 转成打包用的 16-bit little-endian PCM（interleaved）。
    /// 采样先 clamp 到 [-1,1]，避免削波溢出成噪声。
    pub fn to_pcm_s16le(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.samples.len() * 2);
        for s in &self.samples {
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    /// 由 bundle 里的 s16le PCM 重建 f32 片段（运行期不再解码）。
    pub fn from_pcm_s16le(
        pcm: &[u8],
        channels: u16,
        sample_rate: u32,
        frames: u64,
        codec: u8,
    ) -> Result<DecodedAudio, String> {
        if channels == 0 || sample_rate == 0 {
            return Err(format!(
                "PCM 头非法 ch={channels} sr={sample_rate}"
            ));
        }
        if pcm.len() % 2 != 0 {
            return Err(format!("PCM 字节数 {} 不是偶数（s16le 截断）", pcm.len()));
        }
        let mut samples = Vec::with_capacity(pcm.len() / 2);
        for c in pcm.chunks_exact(2) {
            samples.push(i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0);
        }
        let expect_frames = samples.len() / channels as usize;
        if frames != 0 && expect_frames as u64 != frames {
            return Err(format!(
                "PCM 帧数不符：头里 {frames}，实际 {expect_frames}"
            ));
        }
        let (peak, rms) = peak_rms(&samples);
        Ok(DecodedAudio {
            codec,
            sample_rate,
            channels,
            source_rate: sample_rate,
            pre_skip: 0,
            frames: expect_frames as u64,
            granule_frames: Some(expect_frames as u64),
            packets: 1,
            peak,
            rms,
            samples,
        })
    }
}

fn decode_vorbis(bytes: &[u8]) -> Result<DecodedAudio, String> {
    let mut rdr = lewton::inside_ogg::OggStreamReader::new(Cursor::new(bytes))
        .map_err(|e| format!("Ogg/Vorbis 头解析失败: {e:?}"))?;
    let rate = rdr.ident_hdr.audio_sample_rate;
    let channels = rdr.ident_hdr.audio_channels as u16;
    if rate == 0 || channels == 0 {
        return Err(format!("Vorbis ident 头非法：rate={rate} ch={channels}"));
    }
    let ch = channels as usize;
    let mut samples: Vec<f32> = Vec::new();
    let mut packets: u32 = 0;
    loop {
        match rdr.read_dec_packet_itl() {
            Ok(Some(pkt)) => {
                packets += 1;
                samples.reserve(pkt.len());
                for s in pkt {
                    samples.push(s as f32 / 32768.0);
                }
            }
            Ok(None) => break,
            Err(e) => {
                return Err(format!("Vorbis 解码失败（已解 {packets} 包）: {e:?}"));
            }
        }
    }
    let mut frames = (samples.len() / ch) as u64;
    if frames == 0 {
        return Err("Vorbis 解码得到 0 样本".into());
    }
    // Vorbis 的 granule 就是每声道总样本数，不含 pre-skip；末包填充按 granule 截断。
    let granule_frames = rdr.get_last_absgp();
    if let Some(g) = granule_frames {
        if g > 0 && g < frames {
            samples.truncate((g as usize) * ch);
            frames = g;
        } else if g > frames {
            return Err(format!("Vorbis 解码帧数 {frames} 少于 granule {g}（丢包）"));
        }
    }
    let (peak, rms) = peak_rms(&samples);
    Ok(DecodedAudio {
        codec: AUDIO_CODEC_VORBIS,
        sample_rate: rate,
        channels,
        source_rate: rate,
        pre_skip: 0,
        frames,
        granule_frames,
        packets,
        peak,
        rms,
        samples,
    })
}

fn peak_rms(samples: &[f32]) -> (f32, f32) {
    let mut peak = 0f32;
    let mut sum_sq = 0f64;
    for s in samples {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        sum_sq += (*s as f64) * (*s as f64);
    }
    let rms = if samples.is_empty() {
        0.0
    } else {
        (sum_sq / samples.len() as f64).sqrt() as f32
    };
    (peak, rms)
}

/// Opus 解码。失败返回中文原因（含阶段与包号）。
fn decode_opus(bytes: &[u8]) -> Result<DecodedAudio, String> {
    let mut rdr = opus_pure::OggOpusReader::new(Cursor::new(bytes))
        .map_err(|e| format!("Ogg/Opus 头解析失败: {e}"))?;
    let head = rdr.head().clone();
    let channels = head.channel_count as u16;
    if channels == 0 {
        return Err("OpusHead.channel_count=0".into());
    }
    if head.mapping_family != 0 || channels > 2 {
        return Err(format!(
            "只实现 mapping_family=0 的 1/2 声道；该文件 family={} ch={}",
            head.mapping_family, channels
        ));
    }
    let ch = channels as usize;
    let pre_skip = head.pre_skip as u64;
    let mut dec = opus_pure::OpusDecoder::new(48_000, ch)
        .map_err(|e| format!("Opus 解码器初始化失败: {e}"))?;
    // RFC 7845：播放端必须叠加 OpusHead.output_gain_q8，否则响度不对。
    dec.gain_q8 = head.output_gain_q8 as i32;

    let mut samples: Vec<f32> = Vec::new();
    let mut decoded: u64 = 0;
    let mut packets: u32 = 0;
    let mut last_granule: Option<u64> = None;
    let mut scratch = vec![0f32; opus_pure::packet::MAX_PACKET_SAMPLES * ch];

    loop {
        let Some(pkt) = rdr
            .read_packet()
            .map_err(|e| format!("Ogg 页读取失败（已解 {packets} 包）: {e}"))?
        else {
            break;
        };
        let want = opus_pure::packet::samples_48k(&pkt.data)
            .map_err(|e| format!("TOC 时长解析失败（第 {} 包）: {e}", packets + 1))?;
        if want == 0 || want > opus_pure::packet::MAX_PACKET_SAMPLES {
            return Err(format!("第 {} 包时长 {want} 样本越界", packets + 1));
        }
        let need = want * ch;
        if scratch.len() < need {
            scratch.resize(need, 0.0);
        }
        let got = dec
            .decode(&pkt.data, want, &mut scratch[..need])
            .map_err(|e| format!("Opus 解码失败（第 {} 包）: {e}", packets + 1))?;
        let got = got.min(want);
        let skip_from = if decoded < pre_skip {
            ((pre_skip - decoded) as usize).min(got)
        } else {
            0
        };
        for i in skip_from..got {
            samples.extend_from_slice(&scratch[i * ch..i * ch + ch]);
        }
        decoded += got as u64;
        packets += 1;
        if pkt.page_granule >= 0 {
            last_granule = Some(pkt.page_granule as u64);
        }
    }

    let mut frames = (samples.len() / ch) as u64;
    if frames == 0 {
        return Err(format!(
            "解码得到 0 样本（包数={packets}，pre_skip={pre_skip}，decoded={decoded}）"
        ));
    }
    let mut granule_frames = last_granule.map(|g| g.saturating_sub(pre_skip));
    if let Some(g) = granule_frames {
        if g > 0 && g < frames {
            // RFC 7845 §4.4：末包多出 granule 的是填充，必须裁掉，否则时长偏长。
            samples.truncate((g as usize) * ch);
            frames = g;
        } else if g > frames {
            return Err(format!(
                "解码帧数 {frames} 少于 granule {g}（丢包/截断），拒绝输出"
            ));
        }
    } else {
        granule_frames = None;
    }

    let (peak, rms) = peak_rms(&samples);

    Ok(DecodedAudio {
        codec: AUDIO_CODEC_OPUS,
        sample_rate: 48_000,
        channels,
        source_rate: head.input_sample_rate,
        pre_skip: head.pre_skip,
        frames,
        granule_frames,
        packets,
        peak,
        rms,
        samples,
    })
}

/// 一个音频段的头部（解析结果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    pub codec: u8,
    pub channels: u8,
    pub pre_skip: u16,
    pub input_rate: u32,
    pub frames: u64,
    pub packets: u32,
    pub payload_len: u32,
}

impl AudioHeader {
    pub fn duration_secs(&self) -> f64 {
        // 段头里的 frames 一律是 48 kHz 每声道样本数（Opus 解码输出恒为 48 kHz）。
        self.frames as f64 / 48_000.0
    }
    pub fn codec_name(&self) -> &'static str {
        match self.codec {
            AUDIO_CODEC_OPUS => "Opus",
            AUDIO_CODEC_VORBIS => "Vorbis",
            _ => "?",
        }
    }
}

/// 烘焙结果：段字节 + 头部 + 解码统计（供 CSV/日志）。
pub struct BakedAudio {
    pub segment: Vec<u8>,
    pub header: AudioHeader,
    pub peak: f32,
    pub rms: f32,
    pub source_rate: u32,
    pub granule_frames: Option<u64>,
}

/// 把 `.ogg` 字节烘成 `AUD1` 段：**先完整解码校验**，再原样保存压缩载荷。
pub fn bake_ogg_segment(ogg: &[u8]) -> Result<BakedAudio, String> {
    if ogg.len() < 4 || &ogg[..4] != b"OggS" {
        return Err("不是 Ogg 容器（缺 OggS 魔数）".into());
    }
    let d = decode_ogg_bytes(ogg)?;
    if d.peak <= 0.0001 {
        return Err(format!(
            "解码成功但全静音（peak={:.6}, rms={:.6}），拒绝烘成静音资产",
            d.peak, d.rms
        ));
    }
    let header = AudioHeader {
        codec: d.codec,
        channels: d.channels as u8,
        pre_skip: d.pre_skip,
        input_rate: d.source_rate,
        frames: d.frames,
        packets: d.packets,
        payload_len: ogg.len() as u32,
    };
    let mut segment = Vec::with_capacity(AUDIO_HEADER_LEN + ogg.len());
    segment.extend_from_slice(AUDIO_SEG_MAGIC);
    segment.push(AUDIO_SEG_VERSION);
    segment.push(header.codec);
    segment.push(header.channels);
    segment.push(0);
    segment.extend_from_slice(&header.pre_skip.to_le_bytes());
    segment.extend_from_slice(&header.input_rate.to_le_bytes());
    segment.extend_from_slice(&header.frames.to_le_bytes());
    segment.extend_from_slice(&header.packets.to_le_bytes());
    segment.extend_from_slice(&header.payload_len.to_le_bytes());
    segment.extend_from_slice(ogg);
    Ok(BakedAudio {
        header,
        peak: d.peak,
        rms: d.rms,
        source_rate: d.source_rate,
        granule_frames: d.granule_frames,
        segment,
    })
}

/// 解析音频段字节 → (头, 载荷)。校验魔数/版本/长度，不做解码。
pub fn parse_audio_segment(bytes: &[u8]) -> Result<(AudioHeader, &[u8]), String> {
    if bytes.len() < AUDIO_HEADER_LEN {
        return Err(format!(
            "音频段太短：{} < {AUDIO_HEADER_LEN}",
            bytes.len()
        ));
    }
    if &bytes[..4] != AUDIO_SEG_MAGIC {
        return Err(format!(
            "音频段魔数不符：{:02X?}（应为 AUD1）",
            &bytes[..4]
        ));
    }
    let version = bytes[4];
    if version != AUDIO_SEG_VERSION {
        return Err(format!("音频段版本 {version} 不受支持（当前 {AUDIO_SEG_VERSION}）"));
    }
    let header = AudioHeader {
        codec: bytes[5],
        channels: bytes[6],
        pre_skip: u16::from_le_bytes([bytes[8], bytes[9]]),
        input_rate: u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]),
        frames: u64::from_le_bytes([
            bytes[14], bytes[15], bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21],
        ]),
        packets: u32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]),
        payload_len: u32::from_le_bytes([bytes[26], bytes[27], bytes[28], bytes[29]]),
    };
    let payload = &bytes[AUDIO_HEADER_LEN..];
    if payload.len() != header.payload_len as usize {
        return Err(format!(
            "载荷长度不符：实际 {} ≠ 头里 {}",
            payload.len(),
            header.payload_len
        ));
    }
    if header.codec != AUDIO_CODEC_OPUS && header.codec != AUDIO_CODEC_VORBIS {
        return Err(format!(
            "编码 {} 不受支持（当前接 Opus=1 / Vorbis=2）",
            header.codec
        ));
    }
    Ok((header, payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip_rejects_truncation() {
        let hdr = AudioHeader {
            codec: AUDIO_CODEC_OPUS,
            channels: 2,
            pre_skip: 312,
            input_rate: 48_000,
            frames: 1000,
            packets: 3,
            payload_len: 4,
        };
        let mut seg = Vec::new();
        seg.extend_from_slice(AUDIO_SEG_MAGIC);
        seg.push(AUDIO_SEG_VERSION);
        seg.push(hdr.codec);
        seg.push(hdr.channels);
        seg.push(0);
        seg.extend_from_slice(&hdr.pre_skip.to_le_bytes());
        seg.extend_from_slice(&hdr.input_rate.to_le_bytes());
        seg.extend_from_slice(&hdr.frames.to_le_bytes());
        seg.extend_from_slice(&hdr.packets.to_le_bytes());
        seg.extend_from_slice(&hdr.payload_len.to_le_bytes());
        seg.extend_from_slice(b"OggS");
        let (got, payload) = parse_audio_segment(&seg).unwrap();
        assert_eq!(got, hdr);
        assert_eq!(payload, b"OggS");
        assert!(parse_audio_segment(&seg[..AUDIO_HEADER_LEN - 1]).is_err());
        assert!(parse_audio_segment(&seg[..seg.len() - 1]).is_err());
    }
}
